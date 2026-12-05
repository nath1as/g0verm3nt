//! Google Gemini (`streamGenerateContent?alt=sse`, implicit caching only) HTTP/SSE wire dialect.

use std::collections::HashMap;
use std::time::Instant;

use futures::StreamExt;
use agd_core::pricing::UsageReport;
use agd_core::resolve::PromptPlan;
use agd_core::schema::{
    ContentBlock, MessageRole, ProviderId, ReasoningBlob, ReasoningKind,
};
use agd_core::tool_args::{schema_map, tool_call_from_raw};
use serde_json::{Map, Value, json};

use crate::types::{
    DialectResponse, GenerateOptions, HttpRequest, HttpTransport, ProviderDialect, ProviderError,
    ProviderFuture, Result, SseFrame, SseParser, StopReason, StreamEvent, classify_http_error,
    elapsed_ms,
};

const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com";

/// Configuration for the Gemini `streamGenerateContent?alt=sse` dialect (implicit caching only).
#[derive(Clone, PartialEq, Eq)]
pub struct GeminiConfig {
    pub base_url: String,
    pub api_key: String,
}

impl std::fmt::Debug for GeminiConfig {
    /// The API key is never printed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeminiConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .finish()
    }
}

impl GeminiConfig {
    /// Construct a Gemini config targeting `https://generativelanguage.googleapis.com`.
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            base_url: DEFAULT_GEMINI_BASE_URL.to_string(),
            api_key: api_key.into(),
        }
    }
}

/// Wire dialect for Gemini `v1beta/models/{model}:streamGenerateContent?alt=sse`.
#[derive(Debug, Clone)]
pub struct GeminiDialect {
    config: GeminiConfig,
}

impl GeminiDialect {
    pub fn new(config: GeminiConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &GeminiConfig {
        &self.config
    }

    fn endpoint_url(&self, model: &str) -> Result<String> {
        let base = self.config.base_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err(ProviderError::InvalidConfig(
                "gemini base_url must not be empty".into(),
            ));
        }
        let model_name = model.trim().strip_prefix("models/").unwrap_or(model.trim());
        if model_name.is_empty() {
            return Err(ProviderError::InvalidConfig(
                "gemini model must not be empty".into(),
            ));
        }

        if base.contains(":streamGenerateContent") {
            if base.contains("alt=sse") {
                Ok(base.to_string())
            } else if base.contains('?') {
                Ok(format!("{base}&alt=sse"))
            } else {
                Ok(format!("{base}?alt=sse"))
            }
        } else if base.ends_with("/models") {
            Ok(format!("{base}/{model_name}:streamGenerateContent?alt=sse"))
        } else if base.ends_with("/v1beta") || base.ends_with("/v1") || base.ends_with("/v1alpha") {
            Ok(format!(
                "{base}/models/{model_name}:streamGenerateContent?alt=sse"
            ))
        } else {
            Ok(format!(
                "{base}/v1beta/models/{model_name}:streamGenerateContent?alt=sse"
            ))
        }
    }
}

impl ProviderDialect for GeminiDialect {
    fn build_request(
        &self,
        model: &str,
        plan: &PromptPlan,
        opts: &GenerateOptions,
    ) -> Result<HttpRequest> {
        let url = self.endpoint_url(model)?;

        let mut headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("accept".to_string(), "text/event-stream".to_string()),
        ];
        if !self.config.api_key.is_empty() {
            // Pass API key strictly via header — never in query URL.
            headers.push(("x-goog-api-key".to_string(), self.config.api_key.clone()));
        }

        let mut payload = Map::new();

        if !plan.system_blocks.is_empty() {
            let sys_parts: Vec<Value> = plan
                .system_blocks
                .iter()
                .filter(|b| !b.text.is_empty())
                .map(|b| json!({ "text": b.text }))
                .collect();
            if !sys_parts.is_empty() {
                payload.insert("systemInstruction".into(), json!({ "parts": sys_parts }));
            }
        }

        if !plan.tools.is_empty() {
            let declarations: Vec<Value> = plan
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema,
                    })
                })
                .collect();
            payload.insert(
                "tools".into(),
                json!([{ "functionDeclarations": declarations }]),
            );
        }

        // Index ToolUse IDs -> function names so ToolResult blocks resolve `functionResponse.name`.
        let mut tool_names: HashMap<&str, &str> = HashMap::new();
        for msg in &plan.messages {
            for block in &msg.blocks {
                if let ContentBlock::ToolUse(call) = block {
                    tool_names.insert(call.id.as_str(), call.name.as_str());
                }
            }
        }

        let mut contents = Vec::with_capacity(plan.messages.len());
        for msg in &plan.messages {
            let role = match msg.role {
                MessageRole::System | MessageRole::User | MessageRole::Tool => "user",
                MessageRole::Assistant => "model",
            };

            let mut parts = Vec::new();
            let mut pending_thought_sig: Option<String> = None;

            for (idx, block) in msg.blocks.iter().enumerate() {
                match block {
                    ContentBlock::Text { text } => {
                        pending_thought_sig = None;
                        parts.push(json!({ "text": text }));
                    }
                    ContentBlock::Reasoning(blob) => {
                        if blob.kind != ReasoningKind::GeminiThought {
                            continue;
                        }
                        let next_is_tool_use = matches!(
                            msg.blocks.get(idx + 1),
                            Some(ContentBlock::ToolUse(_))
                        );
                        // If a Gemini signature-only carrier precedes a ToolUse, attach it directly
                        // to the functionCall part without emitting an empty thought text part.
                        if blob.payload.is_empty() && next_is_tool_use {
                            pending_thought_sig = blob.signature.clone();
                            continue;
                        }
                        let mut part = Map::new();
                        part.insert("text".into(), Value::String(blob.payload.clone()));
                        part.insert("thought".into(), Value::Bool(true));
                        if let Some(sig) = &blob.signature {
                            part.insert("thoughtSignature".into(), Value::String(sig.clone()));
                        }
                        if next_is_tool_use {
                            pending_thought_sig = blob.signature.clone();
                        }
                        parts.push(Value::Object(part));
                    }
                    ContentBlock::ToolUse(call) => {
                        let args = if call.arguments.is_null() {
                            json!({})
                        } else {
                            call.arguments.clone()
                        };
                        let mut part = Map::new();
                        part.insert(
                            "functionCall".into(),
                            json!({
                                "name": call.name,
                                "args": args,
                            }),
                        );
                        if let Some(sig) = pending_thought_sig.take() {
                            part.insert("thoughtSignature".into(), Value::String(sig));
                        }
                        parts.push(Value::Object(part));
                    }
                    ContentBlock::ToolResult(tr) => {
                        pending_thought_sig = None;
                        let fn_name = tool_names
                            .get(tr.tool_call_id.as_str())
                            .copied()
                            .unwrap_or(tr.tool_call_id.as_str());
                        parts.push(json!({
                            "functionResponse": {
                                "name": fn_name,
                                "response": {
                                    "result": tr.content,
                                    "is_error": tr.is_error,
                                }
                            }
                        }));
                    }
                    ContentBlock::Image(img) => {
                        pending_thought_sig = None;
                        if let Some(data) = &img.data_base64 {
                            parts.push(json!({
                                "inlineData": {
                                    "mimeType": img.media_type,
                                    "data": data,
                                }
                            }));
                        } else {
                            parts.push(json!({
                                "text": format!(
                                    "[image:{} {}x{} ({}): {}]",
                                    img.id, img.width, img.height, img.media_type, img.caption
                                ),
                            }));
                        }
                    }
                }
            }

            if !parts.is_empty() {
                contents.push(json!({
                    "role": role,
                    "parts": parts,
                }));
            }
        }
        payload.insert("contents".into(), Value::Array(contents));

        let mut gen_cfg = Map::new();
        gen_cfg.insert("maxOutputTokens".into(), Value::from(opts.max_output_tokens));
        if let Some(temp) = opts.temperature {
            gen_cfg.insert("temperature".into(), json!(temp));
        }
        if let Some(budget) = opts.thinking_budget_tokens {
            gen_cfg.insert(
                "thinkingConfig".into(),
                json!({
                    "includeThoughts": true,
                    "thinkingBudget": budget,
                }),
            );
        }
        payload.insert("generationConfig".into(), Value::Object(gen_cfg));

        let body = serde_json::to_vec(&Value::Object(payload))?;
        Ok(HttpRequest {
            url,
            headers,
            body,
            timeout_ms: opts.timeout_ms,
            method: Default::default(),
        })
    }

    fn generate<'a>(
        &'a self,
        transport: &'a dyn HttpTransport,
        model: &'a str,
        plan: &'a PromptPlan,
        opts: &'a GenerateOptions,
        on_event: &'a mut (dyn FnMut(StreamEvent) + Send),
    ) -> ProviderFuture<'a, Result<DialectResponse>> {
        Box::pin(async move {
            let started = Instant::now();
            let req = self.build_request(model, plan, opts)?;
            let mut stream = transport.post_stream(req).await?;

            let mut parser = SseParser::new();
            let mut state = GeminiStreamState::new(model, schema_map(&plan.tools));

            while let Some(chunk_res) = stream.next().await {
                let chunk = chunk_res?;
                let frames = parser.push(&chunk)?;
                for frame in frames {
                    state.handle_frame(&frame, on_event)?;
                }
            }

            if let Some(frame) = parser.finish() {
                state.handle_frame(&frame, on_event)?;
            }

            Ok(state.into_response(started, on_event))
        })
    }
}

enum ActivePart {
    Text(String),
    Thought {
        payload: String,
        signature: Option<String>,
    },
}

struct GeminiStreamState {
    model: String,
    active: Option<ActivePart>,
    blocks: Vec<ContentBlock>,
    stop_reason: Option<StopReason>,
    usage: UsageReport,
    call_counter: usize,
    saw_tool_use: bool,
    schemas: HashMap<String, Value>,
}

impl GeminiStreamState {
    fn new(model: &str, schemas: HashMap<String, Value>) -> Self {
        Self {
            schemas,
            model: model.to_string(),
            active: None,
            blocks: Vec::new(),
            stop_reason: None,
            usage: UsageReport::default(),
            call_counter: 0,
            saw_tool_use: false,
        }
    }

    fn handle_frame(
        &mut self,
        frame: &SseFrame,
        on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<()> {
        let trimmed = frame.data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return Ok(());
        }

        let val: Value = serde_json::from_str(trimmed).map_err(|e| {
            ProviderError::Decode(format!("invalid JSON in Gemini SSE frame: {e}"))
        })?;

        if let Some(err_obj) = val.get("error") {
            let status = err_obj
                .get("code")
                .and_then(|v| v.as_u64())
                .and_then(|n| u16::try_from(n).ok())
                .unwrap_or(400);
            return Err(classify_http_error(status, frame.data.clone()));
        }

        if let Some(candidates) = val.get("candidates").and_then(|v| v.as_array())
            && let Some(cand) = candidates.first()
        {
            if let Some(parts) = cand.pointer("/content/parts").and_then(|v| v.as_array()) {
                for part in parts {
                    self.handle_part(part, on_event)?;
                }
            }
            if let Some(reason) = cand.get("finishReason").and_then(|v| v.as_str()) {
                self.stop_reason = Some(map_gemini_finish_reason(reason, self.saw_tool_use));
            }
        }

        if let Some(usage_val) = val.get("usageMetadata") {
            self.apply_usage(usage_val);
            on_event(StreamEvent::Usage { usage: self.usage });
        }

        Ok(())
    }

    fn handle_part(
        &mut self,
        part: &Value,
        on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<()> {
        let part_sig = part
            .get("thoughtSignature")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);

        if let Some(fc) = part.get("functionCall") {
            self.flush_active(on_event);
            if let Some(sig) = part_sig {
                let attach_to_existing = matches!(
                    self.blocks.last(),
                    Some(ContentBlock::Reasoning(blob))
                        if blob.kind == ReasoningKind::GeminiThought && blob.signature.is_none()
                );
                if attach_to_existing {
                    if let Some(ContentBlock::Reasoning(blob)) = self.blocks.last_mut() {
                        blob.signature = Some(sig);
                        on_event(StreamEvent::ReasoningCompleted { blob: blob.clone() });
                    }
                } else {
                    let blob = ReasoningBlob {
                        provider: ProviderId::Gemini,
                        model: self.model.clone(),
                        kind: ReasoningKind::GeminiThought,
                        payload: String::new(),
                        signature: Some(sig),
                    };
                    on_event(StreamEvent::ReasoningCompleted { blob: blob.clone() });
                    self.blocks.push(ContentBlock::Reasoning(blob));
                }
            }

            let name = fc
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ProviderError::Decode("missing name in Gemini functionCall".into()))?
                .to_string();
            let raw = match fc.get("args") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Null) | None => String::new(),
                Some(other) => other.to_string(),
            };
            let id = fc
                .get("id")
                .and_then(|v| v.as_str())
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    let id = format!("gemini_call_{}", self.call_counter);
                    self.call_counter += 1;
                    id
                });

            let call = tool_call_from_raw(id, name.clone(), &raw, self.schemas.get(&name));
            self.saw_tool_use = true;
            on_event(StreamEvent::ToolUseCompleted { call: call.clone() });
            self.blocks.push(ContentBlock::ToolUse(call));
            return Ok(());
        }

        let is_thought = part
            .get("thought")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let text = part.get("text").and_then(|v| v.as_str()).unwrap_or("");

        if is_thought {
            if !text.is_empty() {
                on_event(StreamEvent::ReasoningDelta {
                    text: text.to_string(),
                });
            }
            match &mut self.active {
                Some(ActivePart::Thought { payload, signature }) => {
                    payload.push_str(text);
                    if let Some(sig) = part_sig {
                        *signature = Some(sig);
                    }
                }
                _ => {
                    self.flush_active(on_event);
                    self.active = Some(ActivePart::Thought {
                        payload: text.to_string(),
                        signature: part_sig,
                    });
                }
            }
        } else if !text.is_empty() || part_sig.is_some() {
            if !text.is_empty() {
                on_event(StreamEvent::TextDelta {
                    text: text.to_string(),
                });
                match &mut self.active {
                    Some(ActivePart::Text(buf)) => buf.push_str(text),
                    _ => {
                        self.flush_active(on_event);
                        self.active = Some(ActivePart::Text(text.to_string()));
                    }
                }
            }
            if let Some(sig) = part_sig {
                self.flush_active(on_event);
                let blob = ReasoningBlob {
                    provider: ProviderId::Gemini,
                    model: self.model.clone(),
                    kind: ReasoningKind::GeminiThought,
                    payload: String::new(),
                    signature: Some(sig),
                };
                on_event(StreamEvent::ReasoningCompleted { blob: blob.clone() });
                self.blocks.push(ContentBlock::Reasoning(blob));
            }
        }

        Ok(())
    }

    fn flush_active(&mut self, on_event: &mut (dyn FnMut(StreamEvent) + Send)) {
        let Some(active) = self.active.take() else {
            return;
        };
        match active {
            ActivePart::Text(text) => {
                if !text.is_empty() {
                    self.blocks.push(ContentBlock::Text { text });
                }
            }
            ActivePart::Thought { payload, signature } => {
                if !payload.is_empty() || signature.is_some() {
                    let blob = ReasoningBlob {
                        provider: ProviderId::Gemini,
                        model: self.model.clone(),
                        kind: ReasoningKind::GeminiThought,
                        payload,
                        signature,
                    };
                    on_event(StreamEvent::ReasoningCompleted { blob: blob.clone() });
                    self.blocks.push(ContentBlock::Reasoning(blob));
                }
            }
        }
    }

    fn apply_usage(&mut self, usage_val: &Value) {
        let prompt = usage_val
            .get("promptTokenCount")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let cached = usage_val
            .get("cachedContentTokenCount")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        self.usage.cached_input_tokens = cached;
        self.usage.input_tokens = prompt.saturating_sub(cached);
        self.usage.cache_write_tokens = 0;

        if let Some(n) = usage_val
            .get("candidatesTokenCount")
            .and_then(|v| v.as_u64())
        {
            self.usage.output_tokens = n;
        }
        if let Some(n) = usage_val.get("thoughtsTokenCount").and_then(|v| v.as_u64()) {
            self.usage.reasoning_tokens = n;
        }
    }

    fn into_response(
        mut self,
        started: Instant,
        on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> DialectResponse {
        self.flush_active(on_event);
        self.usage.latency_ms = elapsed_ms(started);
        let stop_reason = match self.stop_reason {
            Some(StopReason::EndTurn) if self.saw_tool_use => StopReason::ToolUse,
            Some(reason) => reason,
            None if self.saw_tool_use => StopReason::ToolUse,
            None => StopReason::EndTurn,
        };
        on_event(StreamEvent::Finished {
            stop_reason: stop_reason.clone(),
        });
        DialectResponse {
            blocks: self.blocks,
            stop_reason,
            usage: self.usage,
        }
    }
}

fn map_gemini_finish_reason(reason: &str, saw_tool_use: bool) -> StopReason {
    match reason {
        "STOP" => {
            if saw_tool_use {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            }
        }
        "MAX_TOKENS" => StopReason::MaxTokens,
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII"
        | "MALFORMED_FUNCTION_CALL" => StopReason::SafetyOrRefusal,
        other => StopReason::Unknown(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_core::schema::ToolCall;
    use agd_core::resolve::{CachePolicy, MaterializeInput, Resolve};
    use agd_core::schema::{
        AssistantStep, ImageAttachment, InputSource, ModelId, StreamExchange, TaintLevel,
        ToolDef, ToolResult, TurnOutcome,
    };

    use crate::types::MockTransport;

    fn gemini_pro() -> ModelId {
        ModelId::new(ProviderId::Gemini, "gemini-2.5-pro")
    }

    fn base_plan(exchanges: Vec<StreamExchange>) -> PromptPlan {
        let resolve = Resolve::new(CachePolicy {
            supports_explicit_breakpoints: false,
            supports_rolling_bp3: false,
            ..CachePolicy::default()
        });
        let input = MaterializeInput {
            tier1_preface: None,
            now_ms: 50_000,
            last_turn_ms: None,
            target_model: gemini_pro(),
            last_model: None,
            supports_vision: true,
            budget_tokens: 100_000,
            chars_per_token: 4.0,
            frozen_tools: vec![ToolDef {
                name: "run_query".into(),
                description: "Execute read-only SQL query".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": { "sql": { "type": "string" } },
                    "required": ["sql"]
                }),
            }],
            tier0_core: vec![("role".into(), "You are a data analyst.".into())],
            tier1_mounts: Vec::new(),
            tier1_stale_tokens: 0,
            max_single_file_diffs: None,
            security_ejection_pending: false,
            wake_pending: false,
            focus_switched: false,
            clean_requested: false,
            tier2_exchanges: exchanges,
            unmount_tombstones: Vec::new(),
            partial_gaps: Vec::new(),
            absent_gaps: Vec::new(),
        };
        resolve.materialize(&input).unwrap()
    }

    #[tokio::test]
    async fn api_key_sent_via_header_never_url_and_encodes_system_tools_image_thinking() {
        let dialect = GeminiDialect::new(GeminiConfig::new("AIza-secret-key"));
        let plan = base_plan(vec![StreamExchange {
            node: None,
            seq: 1,
            source: InputSource::InteractiveUser,
            user_text: "Inspect this chart".into(),
            pre_turn_context: None,
            images: vec![ImageAttachment {
                id: "img1".into(),
                media_type: "image/png".into(),
                width: 640,
                height: 480,
                bytes_len: 12,
                caption: "chart".into(),
                data_base64: Some("AQID".into()),
            }],
            taint: TaintLevel::TrustedUser,
            steps: Vec::new(),
            outcome: TurnOutcome::Completed,
            timestamp_ms: 50_000,
        }]);
        let opts = GenerateOptions {
            max_output_tokens: 2048,
            temperature: Some(0.1),
            thinking_budget_tokens: Some(1024),
            ..GenerateOptions::default()
        };

        let req = dialect.build_request("gemini-2.5-pro", &plan, &opts).unwrap();
        assert_eq!(
            req.url,
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
        );
        assert!(
            !req.url.contains("key="),
            "API key must NEVER appear in query URL"
        );
        assert!(
            req.headers
                .iter()
                .any(|(k, v)| k == "x-goog-api-key" && v == "AIza-secret-key")
        );

        let body: Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(
            body["systemInstruction"]["parts"][0]["text"],
            json!("[role]\nYou are a data analyst.")
        );
        assert_eq!(
            body["tools"][0]["functionDeclarations"][0]["name"],
            json!("run_query")
        );
        assert_eq!(body["contents"][0]["role"], json!("user"));
        assert_eq!(
            body["contents"][0]["parts"][0],
            json!({ "text": "Inspect this chart" })
        );
        assert_eq!(
            body["contents"][0]["parts"][1],
            json!({ "inlineData": { "mimeType": "image/png", "data": "AQID" } })
        );
        assert_eq!(body["generationConfig"]["maxOutputTokens"], json!(2048));
        assert!(
            (body["generationConfig"]["temperature"].as_f64().unwrap() - 0.1).abs() < 1e-6
        );
        assert_eq!(
            body["generationConfig"]["thinkingConfig"],
            json!({ "includeThoughts": true, "thinkingBudget": 1024 })
        );
        // Implicit caching only — no cachedContent reference.
        assert!(body.get("cachedContent").is_none());
    }

    #[tokio::test]
    async fn streams_thought_signature_function_call_and_cached_tokens_then_round_trips() {
        let transport = MockTransport::new();
        let chunk1 = concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[",
            "{\"text\":\"Planning query...\",\"thought\":true,\"thoughtSignature\":\"sig_thought_1\"}",
            "]}}],\"usageMetadata\":{\"promptTokenCount\":5000,\"cachedContentTokenCount\":4096,\"candidatesTokenCount\":10,\"thoughtsTokenCount\":8}}\n\n"
        );
        let chunk2 = concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[",
            "{\"functionCall\":{\"name\":\"run_query\",\"args\":{\"sql\":\"SELECT 1\"}}}",
            "]},\"finishReason\":\"STOP\"}],",
            "\"usageMetadata\":{\"promptTokenCount\":5000,\"cachedContentTokenCount\":4096,\"candidatesTokenCount\":32,\"thoughtsTokenCount\":14}}\n\n"
        );
        transport.push_sse_chunks([chunk1, chunk2]);

        let dialect = GeminiDialect::new(GeminiConfig::new("AIza-test"));
        let plan = base_plan(vec![StreamExchange {
            node: None,
            seq: 1,
            source: InputSource::InteractiveUser,
            user_text: "Run SELECT 1".into(),
            pre_turn_context: None,
            images: Vec::new(),
            taint: TaintLevel::TrustedUser,
            steps: Vec::new(),
            outcome: TurnOutcome::Completed,
            timestamp_ms: 50_000,
        }]);
        let opts = GenerateOptions::default();

        let mut events = Vec::new();
        let resp = dialect
            .generate(&transport, "gemini-2.5-pro", &plan, &opts, &mut |ev| {
                events.push(ev);
            })
            .await
            .unwrap();

        assert_eq!(resp.stop_reason, StopReason::ToolUse);
        assert_eq!(resp.usage.cached_input_tokens, 4096);
        assert_eq!(resp.usage.input_tokens, 904); // 5000 - 4096
        assert_eq!(resp.usage.cache_write_tokens, 0);
        assert_eq!(resp.usage.output_tokens, 32);
        assert_eq!(resp.usage.reasoning_tokens, 14);

        assert_eq!(resp.blocks.len(), 2);
        match &resp.blocks[0] {
            ContentBlock::Reasoning(blob) => {
                assert_eq!(blob.provider, ProviderId::Gemini);
                assert_eq!(blob.kind, ReasoningKind::GeminiThought);
                assert_eq!(blob.payload, "Planning query...");
                assert_eq!(blob.signature.as_deref(), Some("sig_thought_1"));
            }
            other => panic!("expected Reasoning block, got {other:?}"),
        }
        let call_id = match &resp.blocks[1] {
            ContentBlock::ToolUse(call) => {
                assert_eq!(call.id, "gemini_call_0");
                assert_eq!(call.name, "run_query");
                assert_eq!(call.arguments, json!({ "sql": "SELECT 1" }));
                call.id.clone()
            }
            other => panic!("expected ToolUse block, got {other:?}"),
        };

        // Round-trip into a follow-up request with ToolResult -> verifies thoughtSignature & functionResponse.name.
        let follow_plan = base_plan(vec![StreamExchange {
            node: None,
            seq: 1,
            source: InputSource::InteractiveUser,
            user_text: "Run SELECT 1".into(),
            pre_turn_context: None,
            images: Vec::new(),
            taint: TaintLevel::TrustedUser,
            steps: vec![AssistantStep {
                model: gemini_pro(),
                blocks: resp.blocks.clone(),
                tool_results: vec![ToolResult {
                    tool_call_id: call_id,
                    content: "1".into(),
                    is_error: false,
                    taint: TaintLevel::LocalRepo,
                }],
                post_tool_notices: Vec::new(),
            }],
            outcome: TurnOutcome::Completed,
            timestamp_ms: 50_000,
        }]);
        let follow_req = dialect
            .build_request("gemini-2.5-pro", &follow_plan, &opts)
            .unwrap();
        let follow_body: Value = serde_json::from_slice(&follow_req.body).unwrap();

        assert_eq!(follow_body["contents"][1]["role"], json!("model"));
        assert_eq!(
            follow_body["contents"][1]["parts"][0],
            json!({
                "text": "Planning query...",
                "thought": true,
                "thoughtSignature": "sig_thought_1",
            })
        );
        assert_eq!(
            follow_body["contents"][1]["parts"][1],
            json!({
                "functionCall": {
                    "name": "run_query",
                    "args": { "sql": "SELECT 1" },
                },
                "thoughtSignature": "sig_thought_1",
            })
        );
        assert_eq!(follow_body["contents"][2]["role"], json!("user"));
        assert_eq!(
            follow_body["contents"][2]["parts"][0],
            json!({
                "functionResponse": {
                    "name": "run_query",
                    "response": {
                        "result": "1",
                        "is_error": false,
                    }
                }
            })
        );
    }

    #[tokio::test]
    async fn function_call_direct_thought_signature_round_trips_and_safety_finish_maps() {
        let transport = MockTransport::new();
        transport.push_sse_chunks([
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"run_query\",\"args\":{\"sql\":\"DROP TABLE\"}},\"thoughtSignature\":\"sig_fc_only\"}]},\"finishReason\":\"SAFETY\"}]}\n\n",
        ]);

        let dialect = GeminiDialect::new(GeminiConfig::new("AIza-test"));
        let plan = base_plan(vec![StreamExchange {
            node: None,
            seq: 1,
            source: InputSource::InteractiveUser,
            user_text: "test".into(),
            pre_turn_context: None,
            images: Vec::new(),
            taint: TaintLevel::TrustedUser,
            steps: Vec::new(),
            outcome: TurnOutcome::Completed,
            timestamp_ms: 50_000,
        }]);
        let opts = GenerateOptions::default();

        let resp = dialect
            .generate(&transport, "gemini-2.5-pro", &plan, &opts, &mut |_| {})
            .await
            .unwrap();
        assert_eq!(resp.stop_reason, StopReason::SafetyOrRefusal);
        assert_eq!(resp.blocks.len(), 2);

        let follow_plan = base_plan(vec![StreamExchange {
            node: None,
            seq: 1,
            source: InputSource::InteractiveUser,
            user_text: "test".into(),
            pre_turn_context: None,
            images: Vec::new(),
            taint: TaintLevel::TrustedUser,
            steps: vec![AssistantStep {
                model: gemini_pro(),
                blocks: resp.blocks,
                tool_results: vec![ToolResult {
                    tool_call_id: "gemini_call_0".into(),
                    content: "blocked".into(),
                    is_error: true,
                    taint: TaintLevel::TrustedUser,
                }],
                post_tool_notices: Vec::new(),
            }],
            outcome: TurnOutcome::Completed,
            timestamp_ms: 50_000,
        }]);
        let follow_req = dialect
            .build_request("gemini-2.5-pro", &follow_plan, &opts)
            .unwrap();
        let follow_body: Value = serde_json::from_slice(&follow_req.body).unwrap();

        // Empty-payload carrier attaches thoughtSignature directly onto functionCall part.
        assert_eq!(follow_body["contents"][1]["parts"].as_array().unwrap().len(), 1);
        assert_eq!(
            follow_body["contents"][1]["parts"][0],
            json!({
                "functionCall": {
                    "name": "run_query",
                    "args": { "sql": "DROP TABLE" },
                },
                "thoughtSignature": "sig_fc_only",
            })
        );
    }

    async fn gemini_call(args: Value, strict: bool) -> ToolCall {
        use crate::types::arg_cases::tool;
        let transport = MockTransport::new();
        let frame = json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"read_file","args":args}}]},"finishReason":"STOP"}]});
        transport.push_sse_chunks([format!("data: {frame}\n\n")]);
        let mut plan = base_plan(Vec::new());
        plan.tools = vec![tool(strict)];
        let dialect = GeminiDialect::new(GeminiConfig::new("AIza-test"));
        let resp = dialect
            .generate(&transport, "gemini-2.5-pro", &plan, &GenerateOptions::default(), &mut |_| {})
            .await
            .unwrap();
        resp.blocks
            .iter()
            .find_map(|b| match b {
                ContentBlock::ToolUse(c) => Some(c.clone()),
                _ => None,
            })
            .unwrap()
    }

    #[tokio::test]
    async fn malformed_tool_arguments_become_marked_calls_not_decode_errors() {
        use crate::types::arg_cases::{CASES, check};
        for strict in [true, false] {
            for (raw, repairable) in CASES {
                let call = gemini_call(Value::String((*raw).to_string()), strict).await;
                check(&call, raw, strict, *repairable);
            }
        }
        // Real (non-string) values that are not objects.
        let call = gemini_call(json!(["src/lib.rs"]), true).await;
        crate::types::arg_cases::check(&call, r#"["src/lib.rs"]"#, true, false);
        // Absent args and a proper object are untouched.
        let call = gemini_call(json!({"path":"a"}), true).await;
        assert_eq!(call.arguments, json!({"path":"a"}));
        assert!(call.malformed.is_none() && !call.repaired);
    }
}
