//! OpenAI Responses API (`POST /v1/responses`) wire dialect.
//!
//! Covers automatic prefix caching via `prompt_cache_key`, stateless (`store: false`)
//! execution, encrypted reasoning round-tripping (`reasoning.encrypted_content`),
//! and SSE incremental decoding.

use std::collections::HashMap;
use std::time::Instant;

use futures::StreamExt;
use agd_core::pricing::UsageReport;
use agd_core::resolve::PromptPlan;
use agd_core::schema::{
    ContentBlock, MessageRole, ProviderId, ReasoningBlob, ReasoningKind,
};
use serde::{Deserialize, Serialize};
use agd_core::tool_args::{schema_map, tool_call_from_raw};
use serde_json::{Map, Value, json};

use crate::types::{
    DialectResponse, GenerateOptions, HttpRequest, HttpTransport, ProviderDialect, ProviderError,
    ProviderFuture, Result, SseFrame, SseParser, StopReason, StreamEvent, classify_http_error,
    elapsed_ms,
};

pub const DEFAULT_OPENAI_RESPONSES_URL: &str = "https://api.openai.com/v1/responses";

/// Configuration for [`OpenAiResponsesDialect`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenAiResponsesConfig {
    pub base_url: String,
    pub api_key: String,
    pub organization: Option<String>,
}

impl std::fmt::Debug for OpenAiResponsesConfig {
    /// The API key is never printed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiResponsesConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .field("organization", &self.organization)
            .finish()
    }
}

impl OpenAiResponsesConfig {
    /// Construct a standard OpenAI Responses API configuration using `api_key`.
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            base_url: DEFAULT_OPENAI_RESPONSES_URL.to_string(),
            api_key: api_key.into(),
            organization: None,
        }
    }
}

/// Wire dialect for OpenAI's `/v1/responses` streaming API.
#[derive(Debug, Clone)]
pub struct OpenAiResponsesDialect {
    config: OpenAiResponsesConfig,
}

impl OpenAiResponsesDialect {
    /// Create a dialect instance from `config`.
    pub fn new(config: OpenAiResponsesConfig) -> Self {
        Self { config }
    }

    /// Inspect the underlying configuration.
    pub fn config(&self) -> &OpenAiResponsesConfig {
        &self.config
    }

    fn endpoint_url(&self) -> Result<String> {
        let trimmed = self.config.base_url.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return Err(ProviderError::InvalidConfig(
                "OpenAiResponsesConfig.base_url cannot be empty".into(),
            ));
        }
        if trimmed.ends_with("/responses") {
            Ok(trimmed.to_string())
        } else {
            Ok(format!("{trimmed}/responses"))
        }
    }
}

impl ProviderDialect for OpenAiResponsesDialect {
    fn build_request(
        &self,
        model: &str,
        plan: &PromptPlan,
        opts: &GenerateOptions,
    ) -> Result<HttpRequest> {
        let url = self.endpoint_url()?;

        let mut body = Map::new();
        body.insert("model".into(), json!(model));
        body.insert("stream".into(), json!(true));
        body.insert("store".into(), json!(false));
        body.insert("max_output_tokens".into(), json!(opts.max_output_tokens));

        if let Some(temp) = opts.temperature {
            body.insert("temperature".into(), json!(temp));
        }
        if let Some(cache_key) = &opts.prompt_cache_key
            && !cache_key.is_empty()
        {
            body.insert("prompt_cache_key".into(), json!(cache_key));
        }
        if let Some(effort) = &opts.reasoning_effort {
            body.insert(
                "reasoning".into(),
                json!({
                    "effort": effort,
                    "summary": "auto",
                }),
            );
            body.insert("include".into(), json!(["reasoning.encrypted_content"]));
        }

        let instructions = join_non_empty(plan.system_blocks.iter().map(|b| b.text.as_str()));
        if !instructions.is_empty() {
            body.insert("instructions".into(), json!(instructions));
        }

        if !plan.tools.is_empty() {
            let tools: Vec<Value> = plan
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.input_schema,
                    })
                })
                .collect();
            body.insert("tools".into(), Value::Array(tools));
        }

        let input = encode_input_items(model, &plan.messages)?;
        body.insert("input".into(), Value::Array(input));

        let body_bytes = serde_json::to_vec(&Value::Object(body))?;

        let mut headers = vec![
            ("Content-Type".into(), "application/json".into()),
            ("Accept".into(), "text/event-stream".into()),
        ];
        if !self.config.api_key.trim().is_empty() {
            headers.push((
                "Authorization".into(),
                format!("Bearer {}", self.config.api_key),
            ));
        }
        if let Some(org) = &self.config.organization
            && !org.trim().is_empty()
        {
            headers.push(("OpenAI-Organization".into(), org.clone()));
        }

        Ok(HttpRequest {
            url,
            headers,
            body: body_bytes,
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
            let mut state = ResponsesStreamState::new(model, started, schema_map(&plan.tools));

            while let Some(chunk_res) = stream.next().await {
                let chunk = chunk_res?;
                let frames = parser.push(&chunk)?;
                for frame in frames {
                    state.process_frame(&frame, on_event)?;
                }
            }

            if let Some(trailing) = parser.finish() {
                state.process_frame(&trailing, on_event)?;
            }

            state.into_response(on_event)
        })
    }
}

fn encode_input_items(
    model: &str,
    messages: &[agd_core::wire::WireMessage],
) -> Result<Vec<Value>> {
    let mut input = Vec::new();

    for msg in messages {
        match msg.role {
            MessageRole::System => {
                let parts = encode_user_like_content(&msg.blocks)?;
                if !parts.is_empty() {
                    input.push(json!({
                        "type": "message",
                        "role": "system",
                        "content": parts,
                    }));
                }
            }
            MessageRole::User => {
                let mut pending_content: Vec<Value> = Vec::new();
                for block in &msg.blocks {
                    match block {
                        ContentBlock::Text { text } => {
                            if !text.is_empty() {
                                pending_content.push(json!({
                                    "type": "input_text",
                                    "text": text,
                                }));
                            }
                        }
                        ContentBlock::Image(img) => {
                            pending_content.push(encode_input_image(img));
                        }
                        ContentBlock::ToolResult(res) => {
                            flush_user_message(&mut input, "user", &mut pending_content);
                            input.push(json!({
                                "type": "function_call_output",
                                "call_id": res.tool_call_id,
                                "output": res.content,
                            }));
                        }
                        ContentBlock::ToolUse(_) | ContentBlock::Reasoning(_) => {
                            return Err(ProviderError::InvalidConfig(
                                "assistant block cannot appear inside User message".into(),
                            ));
                        }
                    }
                }
                flush_user_message(&mut input, "user", &mut pending_content);
            }
            MessageRole::Assistant => {
                let mut pending_text: Vec<Value> = Vec::new();
                for block in &msg.blocks {
                    match block {
                        ContentBlock::Reasoning(blob) => {
                            if blob.kind == ReasoningKind::OpenAiEncrypted
                                && blob.provider == ProviderId::OpenAi
                                && blob.model == model
                            {
                                flush_assistant_message(&mut input, &mut pending_text);
                                let summary = match &blob.signature {
                                    Some(s) if !s.is_empty() => vec![json!({
                                        "type": "summary_text",
                                        "text": s,
                                    })],
                                    _ => Vec::new(),
                                };
                                input.push(json!({
                                    "type": "reasoning",
                                    "encrypted_content": blob.payload,
                                    "summary": summary,
                                }));
                            }
                        }
                        ContentBlock::Text { text } => {
                            if !text.is_empty() {
                                pending_text.push(json!({
                                    "type": "output_text",
                                    "text": text,
                                }));
                            }
                        }
                        ContentBlock::Image(img) => {
                            pending_text.push(json!({
                                "type": "output_text",
                                "text": format_image_fallback(img),
                            }));
                        }
                        ContentBlock::ToolUse(call) => {
                            flush_assistant_message(&mut input, &mut pending_text);
                            input.push(json!({
                                "type": "function_call",
                                "call_id": call.id,
                                "name": call.name,
                                "arguments": call.arguments.to_string(),
                            }));
                        }
                        ContentBlock::ToolResult(_) => {
                            return Err(ProviderError::InvalidConfig(
                                "tool_result block cannot appear inside Assistant message".into(),
                            ));
                        }
                    }
                }
                flush_assistant_message(&mut input, &mut pending_text);
            }
            MessageRole::Tool => {
                return Err(ProviderError::InvalidConfig(
                    "raw MessageRole::Tool is not expected in PromptPlan".into(),
                ));
            }
        }
    }

    Ok(input)
}

fn encode_user_like_content(blocks: &[ContentBlock]) -> Result<Vec<Value>> {
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text } => {
                if !text.is_empty() {
                    parts.push(json!({
                        "type": "input_text",
                        "text": text,
                    }));
                }
            }
            ContentBlock::Image(img) => {
                parts.push(encode_input_image(img));
            }
            ContentBlock::ToolUse(_)
            | ContentBlock::ToolResult(_)
            | ContentBlock::Reasoning(_) => {
                return Err(ProviderError::InvalidConfig(
                    "invalid block inside System message".into(),
                ));
            }
        }
    }
    Ok(parts)
}

fn encode_input_image(img: &agd_core::schema::ImageAttachment) -> Value {
    if let Some(b64) = &img.data_base64 {
        json!({
            "type": "input_image",
            "image_url": format!("data:{};base64,{}", img.media_type, b64),
        })
    } else {
        json!({
            "type": "input_text",
            "text": format_image_fallback(img),
        })
    }
}

fn format_image_fallback(img: &agd_core::schema::ImageAttachment) -> String {
    format!(
        "[image:{} {}x{} ({}): {}]",
        img.id, img.width, img.height, img.media_type, img.caption
    )
}

fn flush_user_message(out: &mut Vec<Value>, role: &str, pending: &mut Vec<Value>) {
    if !pending.is_empty() {
        out.push(json!({
            "type": "message",
            "role": role,
            "content": std::mem::take(pending),
        }));
    }
}

fn flush_assistant_message(out: &mut Vec<Value>, pending: &mut Vec<Value>) {
    if !pending.is_empty() {
        out.push(json!({
            "type": "message",
            "role": "assistant",
            "content": std::mem::take(pending),
        }));
    }
}

fn join_non_empty<'a>(items: impl Iterator<Item = &'a str>) -> String {
    items
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

struct ResponsesStreamState {
    model: String,
    started: Instant,
    blocks: Vec<ContentBlock>,
    pending_text: String,
    pending_reasoning_summary: String,
    usage: Option<UsageReport>,
    stop_reason: Option<StopReason>,
    saw_refusal: bool,
    saw_any_event: bool,
    finished_emitted: bool,
    schemas: HashMap<String, Value>,
}

impl ResponsesStreamState {
    fn new(model: &str, started: Instant, schemas: HashMap<String, Value>) -> Self {
        Self {
            schemas,
            model: model.to_string(),
            started,
            blocks: Vec::new(),
            pending_text: String::new(),
            pending_reasoning_summary: String::new(),
            usage: None,
            stop_reason: None,
            saw_refusal: false,
            saw_any_event: false,
            finished_emitted: false,
        }
    }

    fn flush_pending_text(&mut self) {
        if !self.pending_text.is_empty() {
            self.blocks.push(ContentBlock::Text {
                text: std::mem::take(&mut self.pending_text),
            });
        }
    }

    fn process_frame(
        &mut self,
        frame: &SseFrame,
        on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<()> {
        let data = frame.data.trim();
        if data.is_empty() || data == "[DONE]" {
            return Ok(());
        }

        let value: Value = serde_json::from_str(data)?;
        self.saw_any_event = true;

        let event_type = value
            .get("type")
            .and_then(Value::as_str)
            .or(frame.event.as_deref())
            .unwrap_or("");

        match event_type {
            "response.output_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.pending_text.push_str(delta);
                    on_event(StreamEvent::TextDelta {
                        text: delta.to_string(),
                    });
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.pending_reasoning_summary.push_str(delta);
                    on_event(StreamEvent::ReasoningDelta {
                        text: delta.to_string(),
                    });
                }
            }
            "response.output_item.done" => {
                if let Some(item) = value.get("item") {
                    self.handle_output_item_done(item, on_event)?;
                }
            }
            "response.completed" | "response.incomplete" | "response.done" => {
                self.flush_pending_text();
                let resp = value.get("response").unwrap_or(&value);
                if let Some(usage_val) = resp.get("usage").filter(|u| !u.is_null()) {
                    let report = parse_responses_usage(usage_val, elapsed_ms(self.started));
                    self.usage = Some(report);
                    on_event(StreamEvent::Usage { usage: report });
                }
                let stop_reason = derive_stop_reason(resp, &self.blocks, self.saw_refusal);
                self.stop_reason = Some(stop_reason.clone());
                if !self.finished_emitted {
                    self.finished_emitted = true;
                    on_event(StreamEvent::Finished { stop_reason });
                }
            }
            "response.failed" => {
                self.flush_pending_text();
                let resp = value.get("response").unwrap_or(&value);
                if let Some(usage_val) = resp.get("usage").filter(|u| !u.is_null()) {
                    let report = parse_responses_usage(usage_val, elapsed_ms(self.started));
                    self.usage = Some(report);
                    on_event(StreamEvent::Usage { usage: report });
                }
                let err_obj = resp.get("error").or_else(|| value.get("error"));
                let body = err_obj
                    .filter(|e| !e.is_null())
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| data.to_string());
                return Err(classify_http_error(400, body));
            }
            "error" => {
                return Err(classify_http_error(400, data.to_string()));
            }
            _ => {}
        }

        Ok(())
    }

    fn handle_output_item_done(
        &mut self,
        item: &Value,
        on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<()> {
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
        match item_type {
            "reasoning" => {
                self.flush_pending_text();
                let summary_from_item = item
                    .get("summary")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|part| part.get("text").and_then(Value::as_str))
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
                let streamed_summary = std::mem::take(&mut self.pending_reasoning_summary);
                let summary_text = if !summary_from_item.is_empty() {
                    summary_from_item
                } else {
                    streamed_summary
                };

                if let Some(enc) = item.get("encrypted_content").and_then(Value::as_str)
                    && !enc.is_empty()
                {
                    let blob = ReasoningBlob {
                        provider: ProviderId::OpenAi,
                        model: self.model.clone(),
                        kind: ReasoningKind::OpenAiEncrypted,
                        payload: enc.to_string(),
                        signature: if summary_text.is_empty() {
                            None
                        } else {
                            Some(summary_text)
                        },
                    };
                    on_event(StreamEvent::ReasoningCompleted { blob: blob.clone() });
                    self.blocks.push(ContentBlock::Reasoning(blob));
                }
            }
            "message" => {
                if !self.pending_text.is_empty() {
                    self.flush_pending_text();
                } else if let Some(parts) = item.get("content").and_then(Value::as_array) {
                    let mut text_parts = Vec::new();
                    for part in parts {
                        match part.get("type").and_then(Value::as_str) {
                            Some("output_text") => {
                                if let Some(t) = part.get("text").and_then(Value::as_str)
                                    && !t.is_empty()
                                {
                                    text_parts.push(t.to_string());
                                }
                            }
                            Some("refusal") => {
                                self.saw_refusal = true;
                                if let Some(t) = part.get("refusal").and_then(Value::as_str)
                                    && !t.is_empty()
                                {
                                    text_parts.push(t.to_string());
                                }
                            }
                            _ => {}
                        }
                    }
                    let joined = text_parts.join("");
                    if !joined.is_empty() {
                        self.blocks.push(ContentBlock::Text { text: joined });
                    }
                }
            }
            "function_call" => {
                self.flush_pending_text();
                let id = item
                    .get("call_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ProviderError::Decode("OpenAI function_call item missing call_id".into())
                    })?
                    .to_string();
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ProviderError::Decode("OpenAI function_call item missing name".into())
                    })?
                    .to_string();
                let raw = match item.get("arguments") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Null) | None => String::new(),
                    Some(other) => other.to_string(),
                };
                let call = tool_call_from_raw(id, name.clone(), &raw, self.schemas.get(&name));
                on_event(StreamEvent::ToolUseCompleted { call: call.clone() });
                self.blocks.push(ContentBlock::ToolUse(call));
            }
            _ => {}
        }
        Ok(())
    }

    fn into_response(
        mut self,
        on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<DialectResponse> {
        self.flush_pending_text();
        if !self.saw_any_event {
            return Err(ProviderError::Decode(
                "empty SSE stream from OpenAI Responses API".into(),
            ));
        }

        let stop_reason = self.stop_reason.unwrap_or_else(|| {
            if self
                .blocks
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolUse(_)))
            {
                StopReason::ToolUse
            } else if self.saw_refusal {
                StopReason::SafetyOrRefusal
            } else {
                StopReason::EndTurn
            }
        });

        if !self.finished_emitted {
            on_event(StreamEvent::Finished {
                stop_reason: stop_reason.clone(),
            });
        }

        let mut usage = self.usage.unwrap_or_default();
        if usage.latency_ms == 0 {
            usage.latency_ms = elapsed_ms(self.started);
        }

        Ok(DialectResponse {
            blocks: self.blocks,
            stop_reason,
            usage,
        })
    }
}

fn parse_responses_usage(usage: &Value, latency_ms: u64) -> UsageReport {
    let total_in = usage
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached = usage
        .get("input_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = usage
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning_tokens = usage
        .get("output_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);

    UsageReport {
        input_tokens: total_in.saturating_sub(cached),
        cached_input_tokens: cached,
        cache_write_tokens: 0,
        output_tokens,
        reasoning_tokens,
        latency_ms,
    }
}

fn derive_stop_reason(
    resp: &Value,
    blocks: &[ContentBlock],
    saw_refusal: bool,
) -> StopReason {
    let status = resp.get("status").and_then(Value::as_str).unwrap_or("");
    if status == "incomplete" {
        let reason = resp
            .get("incomplete_details")
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or("");
        return match reason {
            "max_output_tokens" => StopReason::MaxTokens,
            "content_filter" => StopReason::SafetyOrRefusal,
            other if !other.is_empty() => StopReason::Unknown(other.to_string()),
            _ => StopReason::MaxTokens,
        };
    }

    if blocks.iter().any(|b| matches!(b, ContentBlock::ToolUse(_))) {
        StopReason::ToolUse
    } else if saw_refusal {
        StopReason::SafetyOrRefusal
    } else {
        StopReason::EndTurn
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_core::schema::ToolCall;
    use crate::types::MockTransport;
    use agd_core::resolve::SystemBlock;
    use agd_core::schema::{ImageAttachment, TaintLevel, ToolDef, ToolResult};
    use agd_core::wire::WireMessage;

    fn sample_plan() -> PromptPlan {
        PromptPlan {
            tools: vec![ToolDef {
                name: "bash".into(),
                description: "Run shell command".into(),
                input_schema: json!({"type": "object", "properties": {"cmd": {"type": "string"}}}),
            }],
            system_blocks: vec![SystemBlock {
                text: "You are Continuum.".into(),
                cache_breakpoint: None,
            }],
            messages: vec![
                WireMessage::new(
                    MessageRole::System,
                    vec![ContentBlock::Text {
                        text: "[mount:repo] summary".into(),
                    }],
                ),
                WireMessage::new(
                    MessageRole::User,
                    vec![
                        ContentBlock::Text {
                            text: "Inspect screenshot".into(),
                        },
                        ContentBlock::Image(ImageAttachment {
                            id: "img1".into(),
                            media_type: "image/png".into(),
                            width: 100,
                            height: 100,
                            bytes_len: 12,
                            caption: "desktop".into(),
                            data_base64: Some("QUJD".into()),
                        }),
                    ],
                ),
                WireMessage::new(
                    MessageRole::Assistant,
                    vec![
                        ContentBlock::Reasoning(ReasoningBlob {
                            provider: ProviderId::OpenAi,
                            model: "gpt-5".into(),
                            kind: ReasoningKind::OpenAiEncrypted,
                            payload: "enc_blob_1".into(),
                            signature: Some("Checking files".into()),
                        }),
                        ContentBlock::Reasoning(ReasoningBlob {
                            provider: ProviderId::Anthropic,
                            model: "claude-sonnet-4-6".into(),
                            kind: ReasoningKind::AnthropicThinking,
                            payload: "foreign".into(),
                            signature: Some("sig".into()),
                        }),
                        ContentBlock::Text {
                            text: "Running ls.".into(),
                        },
                        ContentBlock::ToolUse(ToolCall {
                            id: "call_1".into(),
                            name: "bash".into(),
                            arguments: json!({"cmd": "ls"}),
                            malformed: None,
                            repaired: false,
                        }),
                    ],
                ),
                WireMessage::new(
                    MessageRole::User,
                    vec![
                        ContentBlock::ToolResult(ToolResult {
                            tool_call_id: "call_1".into(),
                            content: "Cargo.toml\nsrc".into(),
                            is_error: false,
                            taint: TaintLevel::LocalRepo,
                        }),
                        ContentBlock::Text {
                            text: "[turn_diff] clean".into(),
                        },
                    ],
                ),
            ],
            estimated_tokens: 500,
            effective_taint: TaintLevel::LocalRepo,
            rebase_trigger: agd_core::resolve::RebaseTrigger::None,
            manifest: String::new(),
            bp1_active: false,
            bp2_active: false,
            bp3_message_index: None,
        }
    }

    #[test]
    fn build_request_encodes_responses_wire_format_and_encrypted_reasoning() {
        let dialect = OpenAiResponsesDialect::new(OpenAiResponsesConfig {
            base_url: "https://api.openai.com/v1".into(),
            api_key: "sk-openai-test".into(),
            organization: Some("org-123".into()),
        });
        let opts = GenerateOptions {
            max_output_tokens: 4096,
            temperature: Some(0.25),
            reasoning_effort: Some("high".into()),
            prompt_cache_key: Some("continuum-epoch-42".into()),
            ..GenerateOptions::default()
        };

        let req = dialect.build_request("gpt-5", &sample_plan(), &opts).unwrap();
        assert_eq!(req.url, "https://api.openai.com/v1/responses");
        assert!(
            req.headers
                .iter()
                .any(|(k, v)| k == "Authorization" && v == "Bearer sk-openai-test")
        );
        assert!(
            req.headers
                .iter()
                .any(|(k, v)| k == "OpenAI-Organization" && v == "org-123")
        );

        let body: Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(body["model"], "gpt-5");
        assert_eq!(body["stream"], true);
        assert_eq!(body["store"], false);
        assert_eq!(body["max_output_tokens"], 4096);
        assert_eq!(body["temperature"], 0.25);
        assert_eq!(body["prompt_cache_key"], "continuum-epoch-42");
        assert_eq!(
            body["reasoning"],
            json!({"effort": "high", "summary": "auto"})
        );
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(body["instructions"], "You are Continuum.");
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["name"], "bash");

        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 7);
        assert_eq!(input[0]["role"], "system");
        assert_eq!(input[0]["content"][0]["type"], "input_text");

        assert_eq!(input[1]["role"], "user");
        assert_eq!(input[1]["content"][0]["type"], "input_text");
        assert_eq!(input[1]["content"][1]["type"], "input_image");
        assert_eq!(
            input[1]["content"][1]["image_url"],
            "data:image/png;base64,QUJD"
        );

        // Foreign Anthropic reasoning was skipped; OpenAiEncrypted reasoning emitted.
        assert_eq!(input[2]["type"], "reasoning");
        assert_eq!(input[2]["encrypted_content"], "enc_blob_1");
        assert_eq!(
            input[2]["summary"],
            json!([{"type": "summary_text", "text": "Checking files"}])
        );

        assert_eq!(input[3]["type"], "message");
        assert_eq!(input[3]["role"], "assistant");
        assert_eq!(input[3]["content"][0]["type"], "output_text");
        assert_eq!(input[3]["content"][0]["text"], "Running ls.");

        assert_eq!(input[4]["type"], "function_call");
        assert_eq!(input[4]["call_id"], "call_1");
        assert_eq!(input[4]["name"], "bash");
        assert_eq!(input[4]["arguments"], r#"{"cmd":"ls"}"#);

        assert_eq!(input[5]["type"], "function_call_output");
        assert_eq!(input[5]["call_id"], "call_1");
        assert_eq!(input[5]["output"], "Cargo.toml\nsrc");

        assert_eq!(input[6]["type"], "message");
        assert_eq!(input[6]["role"], "user");
        assert_eq!(input[6]["content"][0]["text"], "[turn_diff] clean");
    }

    #[tokio::test]
    async fn generate_decodes_sse_reasoning_text_tool_calls_and_usage() {
        let transport = MockTransport::new();
        transport.push_sse_chunks([
            "event: response.reasoning_summary_text.delta\ndata: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"Plan \"}\n\n",
            "event: response.reasoning_summary_text.delta\ndata: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"step\"}\n\n",
            "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\",\"encrypted_content\":\"gAAA_enc\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"Plan step\"}]}}\n\n",
            "event: response.output_text.del",
            "ta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Hello \"}\n\n",
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"world\"}\n\n",
            "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Hello world\"}]}}\n\n",
            "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_42\",\"name\":\"bash\",\"arguments\":\"{\\\"cmd\\\":\\\"pwd\\\"}\"}}\n\n",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":1000,\"input_tokens_details\":{\"cached_tokens\":750},\"output_tokens\":120,\"output_tokens_details\":{\"reasoning_tokens\":40}}}}\n\n",
        ]);

        let dialect = OpenAiResponsesDialect::new(OpenAiResponsesConfig::new("sk-test"));
        let mut events = Vec::new();
        let resp = dialect
            .generate(
                &transport,
                "gpt-5",
                &sample_plan(),
                &GenerateOptions::default(),
                &mut |ev| events.push(ev),
            )
            .await
            .unwrap();

        assert_eq!(resp.stop_reason, StopReason::ToolUse);
        assert_eq!(resp.usage.input_tokens, 250);
        assert_eq!(resp.usage.cached_input_tokens, 750);
        assert_eq!(resp.usage.cache_write_tokens, 0);
        assert_eq!(resp.usage.output_tokens, 120);
        assert_eq!(resp.usage.reasoning_tokens, 40);

        assert_eq!(resp.blocks.len(), 3);
        assert_eq!(
            resp.blocks[0],
            ContentBlock::Reasoning(ReasoningBlob {
                provider: ProviderId::OpenAi,
                model: "gpt-5".into(),
                kind: ReasoningKind::OpenAiEncrypted,
                payload: "gAAA_enc".into(),
                signature: Some("Plan step".into()),
            })
        );
        assert_eq!(
            resp.blocks[1],
            ContentBlock::Text {
                text: "Hello world".into()
            }
        );
        assert_eq!(
            resp.blocks[2],
            ContentBlock::ToolUse(ToolCall {
                id: "call_42".into(),
                name: "bash".into(),
                arguments: json!({"cmd": "pwd"}),
                malformed: None,
                repaired: false,
            })
        );

        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::ReasoningCompleted { blob } if blob.payload == "gAAA_enc"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::ToolUseCompleted { call } if call.id == "call_42"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::Usage { usage } if usage.input_tokens == 250 && usage.cached_input_tokens == 750
        )));
        assert!(matches!(
            events.last(),
            Some(StreamEvent::Finished {
                stop_reason: StopReason::ToolUse
            })
        ));
    }

    #[tokio::test]
    async fn generate_surfaces_response_failed_context_overflow_and_usage() {
        let transport = MockTransport::new();
        transport.push_sse_chunks([
            "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"context_length_exceeded\",\"message\":\"Your input exceeds the maximum context length: 140000 tokens\"},\"usage\":{\"input_tokens\":140000,\"input_tokens_details\":{\"cached_tokens\":20000},\"output_tokens\":0,\"output_tokens_details\":{\"reasoning_tokens\":0}}}}\n\n",
        ]);

        let dialect = OpenAiResponsesDialect::new(OpenAiResponsesConfig::new("sk-test"));
        let mut events = Vec::new();
        let err = dialect
            .generate(
                &transport,
                "gpt-5",
                &sample_plan(),
                &GenerateOptions::default(),
                &mut |ev| events.push(ev),
            )
            .await
            .unwrap_err();

        assert!(matches!(
            err,
            ProviderError::ContextOverflow {
                actual_tokens: Some(140_000),
                ..
            }
        ));
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::Usage { usage } if usage.input_tokens == 120_000 && usage.cached_input_tokens == 20_000
        )));
    }

    #[tokio::test]
    async fn malformed_tool_arguments_become_marked_calls_not_decode_errors() {
        use crate::types::arg_cases::{CASES, check, tool};
        for strict in [true, false] {
            for (raw, repairable) in CASES {
                let transport = MockTransport::new();
                let item = json!({"type":"response.output_item.done","item":{"type":"function_call","id":"fc_1","call_id":"call_42","name":"read_file","arguments":raw}});
                transport.push_sse_chunks([
                    format!("event: response.output_item.done\ndata: {item}\n\n"),
                    "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\n".to_string(),
                ]);
                let mut plan = sample_plan();
                plan.tools = vec![tool(strict)];
                let dialect = OpenAiResponsesDialect::new(OpenAiResponsesConfig::new("sk"));
                let resp = dialect
                    .generate(&transport, "gpt-5", &plan, &GenerateOptions::default(), &mut |_| {})
                    .await
                    .unwrap();
                let call = resp
                    .blocks
                    .iter()
                    .find_map(|b| match b {
                        ContentBlock::ToolUse(c) => Some(c),
                        _ => None,
                    })
                    .unwrap();
                assert_eq!(call.id, "call_42");
                check(call, raw, strict, *repairable);
            }
        }
    }
}
