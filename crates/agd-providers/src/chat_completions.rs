//! OpenAI Chat Completions wire dialect covering Local (`llama.cpp`, `vLLM`, `SGLang`,
//! `Ollama`, `Exo`) and Synthetic (`https://api.synthetic.new/openai/v1/chat/completions`) endpoints.
//!
//! Preserves byte-identical `[tools[]] -> system -> Tier 1 -> Tier 2` prefix ordering,
//! supports `llama.cpp` `cache_prompt` + `id_slot` pinning, decodes `reasoning_content`
//! (`ReasoningKind::PlainText`), and accumulates streamed `delta.tool_calls`.

use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

use futures::StreamExt;
use agd_core::pricing::UsageReport;
use agd_core::resolve::PromptPlan;
use agd_core::schema::{
    ContentBlock, ImageAttachment, MessageRole, ProviderId, ReasoningBlob, ReasoningKind,
};
use serde::{Deserialize, Serialize};
use agd_core::tool_args::{schema_map, tool_call_from_raw};
use serde_json::{Map, Value, json};

use crate::types::{
    DialectResponse, GenerateOptions, HttpRequest, HttpTransport, ProviderDialect, ProviderError,
    ProviderFuture, Result, SseFrame, SseParser, StopReason, StreamEvent, classify_http_error,
    elapsed_ms,
};

pub const DEFAULT_SYNTHETIC_CHAT_URL: &str =
    "https://api.synthetic.new/openai/v1/chat/completions";

/// Configuration for [`ChatCompletionsDialect`].
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatCompletionsConfig {
    pub base_url: String,
    pub api_key: Option<String>,
    pub enable_llama_cpp_cache_prompt: bool,
    pub extra_body: Map<String, Value>,
}

impl std::fmt::Debug for ChatCompletionsConfig {
    /// The API key is never printed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatCompletionsConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("enable_llama_cpp_cache_prompt", &self.enable_llama_cpp_cache_prompt)
            .field("extra_body", &self.extra_body)
            .finish()
    }
}

impl ChatCompletionsConfig {
    /// Configure a local OpenAI-compatible server (`vLLM`, `SGLang`, `Ollama`, `Exo`).
    pub fn local(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: None,
            enable_llama_cpp_cache_prompt: false,
            extra_body: Map::new(),
        }
    }

    /// Configure a `llama.cpp` server with `cache_prompt` and optional `id_slot` enabled.
    pub fn llama_cpp(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: None,
            enable_llama_cpp_cache_prompt: true,
            extra_body: Map::new(),
        }
    }

    /// Configure the Synthetic OpenAI-compatible endpoint (`syn:*`, Kimi, DeepSeek, GLM).
    pub fn synthetic(api_key: impl Into<String>) -> Self {
        Self {
            base_url: DEFAULT_SYNTHETIC_CHAT_URL.to_string(),
            api_key: Some(api_key.into()),
            enable_llama_cpp_cache_prompt: false,
            extra_body: Map::new(),
        }
    }
}

/// Wire dialect for OpenAI Chat Completions-compatible local and Synthetic endpoints.
#[derive(Debug, Clone)]
pub struct ChatCompletionsDialect {
    config: ChatCompletionsConfig,
}

impl ChatCompletionsDialect {
    /// Create a dialect instance from `config`.
    pub fn new(config: ChatCompletionsConfig) -> Self {
        Self { config }
    }

    /// Inspect the underlying configuration.
    pub fn config(&self) -> &ChatCompletionsConfig {
        &self.config
    }

    fn endpoint_url(&self) -> Result<String> {
        let trimmed = self.config.base_url.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return Err(ProviderError::InvalidConfig(
                "ChatCompletionsConfig.base_url cannot be empty".into(),
            ));
        }
        if trimmed.ends_with("/chat/completions") {
            Ok(trimmed.to_string())
        } else if trimmed.ends_with("/v1") {
            Ok(format!("{trimmed}/chat/completions"))
        } else {
            Ok(format!("{trimmed}/v1/chat/completions"))
        }
    }

    fn inferred_provider(&self) -> ProviderId {
        if self
            .config
            .base_url
            .to_ascii_lowercase()
            .contains("synthetic")
        {
            ProviderId::Synthetic
        } else {
            ProviderId::Local
        }
    }
}

impl ProviderDialect for ChatCompletionsDialect {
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
        body.insert("stream_options".into(), json!({ "include_usage": true }));
        body.insert("max_tokens".into(), json!(opts.max_output_tokens));

        if let Some(temp) = opts.temperature {
            body.insert("temperature".into(), json!(temp));
        }
        let suppress_llama_thinking = self.config.enable_llama_cpp_cache_prompt
            && opts.reasoning_effort.as_deref() == Some("none");
        if let Some(effort) = &opts.reasoning_effort
            && !suppress_llama_thinking
        {
            body.insert("reasoning_effort".into(), json!(effort));
        }

        if self.config.enable_llama_cpp_cache_prompt {
            body.insert("cache_prompt".into(), json!(true));
            if suppress_llama_thinking {
                body.insert(
                    "chat_template_kwargs".into(),
                    json!({ "enable_thinking": false }),
                );
            }
            if let Some(slot) = opts.local_slot_id {
                body.insert("id_slot".into(), json!(slot));
            }
            if let Some(g) = &opts.grammar {
                body.insert("grammar".into(), json!(g));
            }
        }

        if !plan.tools.is_empty() {
            if let Some(tc) = &opts.tool_choice {
                body.insert("tool_choice".into(), json!(tc));
            }
            let tools: Vec<Value> = plan
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": tool.name,
                            "description": tool.description,
                            "parameters": tool.input_schema,
                        }
                    })
                })
                .collect();
            body.insert("tools".into(), Value::Array(tools));
        }

        let messages = encode_chat_messages(model, plan)?;
        body.insert("messages".into(), Value::Array(messages));

        for (k, v) in &self.config.extra_body {
            body.insert(k.clone(), v.clone());
        }

        let body_bytes = serde_json::to_vec(&Value::Object(body))?;

        let mut headers = vec![
            ("Content-Type".into(), "application/json".into()),
            ("Accept".into(), "text/event-stream".into()),
        ];
        if let Some(key) = &self.config.api_key
            && !key.trim().is_empty()
        {
            headers.push(("Authorization".into(), format!("Bearer {key}")));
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
            let mut state = ChatStreamState::new(
                self.inferred_provider(),
                model,
                started,
                schema_map(&plan.tools),
            );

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

fn encode_chat_messages(model: &str, plan: &PromptPlan) -> Result<Vec<Value>> {
    let mut messages = Vec::new();

    // 1. Tier 0 system prompt (kept separate from Tier 1 so `(tools[], Tier 0)` prefix stays
    // byte-identical for vLLM/SGLang global prefix caching).
    let tier0 = plan
        .system_blocks
        .iter()
        .map(|b| b.text.as_str())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    if !tier0.is_empty() {
        messages.push(json!({
            "role": "system",
            "content": tier0,
        }));
    }

    // 2. Tier 1 (`MessageRole::System`) followed by Tier 2 (`User` / `Assistant` / split `tool`).
    for msg in &plan.messages {
        match msg.role {
            MessageRole::System => {
                let mut text_parts = Vec::new();
                for block in &msg.blocks {
                    match block {
                        ContentBlock::Text { text } => {
                            if !text.is_empty() {
                                text_parts.push(text.clone());
                            }
                        }
                        ContentBlock::Image(img) => {
                            text_parts.push(format_image_fallback(img));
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
                let joined = text_parts.join("\n\n");
                if !joined.is_empty() {
                    messages.push(json!({
                        "role": "system",
                        "content": joined,
                    }));
                }
            }
            MessageRole::User => {
                let mut pending: Vec<&ContentBlock> = Vec::new();
                for block in &msg.blocks {
                    match block {
                        ContentBlock::ToolResult(res) => {
                            flush_user_blocks(&mut messages, &mut pending);
                            messages.push(json!({
                                "role": "tool",
                                "tool_call_id": res.tool_call_id,
                                "content": res.content,
                            }));
                        }
                        ContentBlock::Text { .. } | ContentBlock::Image(_) => {
                            pending.push(block);
                        }
                        ContentBlock::ToolUse(_) | ContentBlock::Reasoning(_) => {
                            return Err(ProviderError::InvalidConfig(
                                "assistant block cannot appear inside User message".into(),
                            ));
                        }
                    }
                }
                flush_user_blocks(&mut messages, &mut pending);
            }
            MessageRole::Assistant => {
                let mut text_parts: Vec<String> = Vec::new();
                let mut reasoning_parts: Vec<String> = Vec::new();
                let mut tool_calls: Vec<Value> = Vec::new();

                for block in &msg.blocks {
                    match block {
                        ContentBlock::Text { text } => {
                            if !text.is_empty() {
                                text_parts.push(text.clone());
                            }
                        }
                        ContentBlock::Reasoning(blob) => {
                            if blob.kind == ReasoningKind::PlainText
                                && blob.model == model
                                && matches!(blob.provider, ProviderId::Local | ProviderId::Synthetic)
                                && !blob.payload.is_empty()
                            {
                                reasoning_parts.push(blob.payload.clone());
                            }
                        }
                        ContentBlock::ToolUse(call) => {
                            tool_calls.push(json!({
                                "id": call.id,
                                "type": "function",
                                "function": {
                                    "name": call.name,
                                    "arguments": call.arguments.to_string(),
                                }
                            }));
                        }
                        ContentBlock::Image(img) => {
                            text_parts.push(format_image_fallback(img));
                        }
                        ContentBlock::ToolResult(_) => {
                            return Err(ProviderError::InvalidConfig(
                                "tool_result block cannot appear inside Assistant message".into(),
                            ));
                        }
                    }
                }

                let mut assistant_obj = Map::new();
                assistant_obj.insert("role".into(), json!("assistant"));

                let joined_text = text_parts.join("\n\n");
                if !joined_text.is_empty() {
                    assistant_obj.insert("content".into(), json!(joined_text));
                } else if !tool_calls.is_empty() {
                    assistant_obj.insert("content".into(), Value::Null);
                } else {
                    assistant_obj.insert("content".into(), json!(""));
                }

                if !reasoning_parts.is_empty() {
                    assistant_obj
                        .insert("reasoning_content".into(), json!(reasoning_parts.join("\n")));
                }
                if !tool_calls.is_empty() {
                    assistant_obj.insert("tool_calls".into(), Value::Array(tool_calls));
                }

                messages.push(Value::Object(assistant_obj));
            }
            MessageRole::Tool => {
                return Err(ProviderError::InvalidConfig(
                    "raw MessageRole::Tool is not expected in PromptPlan".into(),
                ));
            }
        }
    }

    Ok(messages)
}

fn flush_user_blocks(messages: &mut Vec<Value>, pending: &mut Vec<&ContentBlock>) {
    if pending.is_empty() {
        return;
    }

    let has_raw_image = pending
        .iter()
        .any(|b| matches!(b, ContentBlock::Image(img) if img.data_base64.is_some()));

    if !has_raw_image {
        let mut texts = Vec::new();
        for block in pending.drain(..) {
            match block {
                ContentBlock::Text { text } if !text.is_empty() => texts.push(text.clone()),
                ContentBlock::Image(img) => texts.push(format_image_fallback(img)),
                _ => {}
            }
        }
        let joined = texts.join("\n\n");
        if !joined.is_empty() {
            messages.push(json!({
                "role": "user",
                "content": joined,
            }));
        }
        return;
    }

    let mut parts = Vec::new();
    for block in pending.drain(..) {
        match block {
            ContentBlock::Text { text } if !text.is_empty() => {
                parts.push(json!({
                    "type": "text",
                    "text": text,
                }));
            }
            ContentBlock::Image(img) => {
                if let Some(b64) = &img.data_base64 {
                    parts.push(json!({
                        "type": "image_url",
                        "image_url": {
                            "url": format!("data:{};base64,{}", img.media_type, b64),
                        }
                    }));
                } else {
                    parts.push(json!({
                        "type": "text",
                        "text": format_image_fallback(img),
                    }));
                }
            }
            _ => {}
        }
    }

    if !parts.is_empty() {
        messages.push(json!({
            "role": "user",
            "content": parts,
        }));
    }
}

fn format_image_fallback(img: &ImageAttachment) -> String {
    format!(
        "[image:{} {}x{} ({}): {}]",
        img.id, img.width, img.height, img.media_type, img.caption
    )
}

#[derive(Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments_buf: String,
}

struct ChatStreamState {
    provider: ProviderId,
    model: String,
    started: Instant,
    text_buf: String,
    reasoning_buf: String,
    tool_calls: BTreeMap<usize, PartialToolCall>,
    finish_reason: Option<String>,
    usage: Option<UsageReport>,
    saw_done: bool,
    saw_any_frame: bool,
    schemas: HashMap<String, Value>,
}

impl ChatStreamState {
    fn new(
        provider: ProviderId,
        model: &str,
        started: Instant,
        schemas: HashMap<String, Value>,
    ) -> Self {
        Self {
            schemas,
            provider,
            model: model.to_string(),
            started,
            text_buf: String::new(),
            reasoning_buf: String::new(),
            tool_calls: BTreeMap::new(),
            finish_reason: None,
            usage: None,
            saw_done: false,
            saw_any_frame: false,
        }
    }

    fn process_frame(
        &mut self,
        frame: &SseFrame,
        on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<()> {
        if self.saw_done {
            return Ok(());
        }
        let data = frame.data.trim();
        if data.is_empty() {
            return Ok(());
        }
        self.saw_any_frame = true;

        if data == "[DONE]" {
            self.saw_done = true;
            return Ok(());
        }

        let value: Value = serde_json::from_str(data)?;

        if let Some(err_val) = value.get("error").filter(|v| !v.is_null()) {
            return Err(classify_http_error(400, err_val.to_string()));
        }

        if let Some(usage_val) = value.get("usage").filter(|v| !v.is_null()) {
            let report = parse_chat_usage(usage_val, elapsed_ms(self.started));
            self.usage = Some(report);
        }

        let Some(choices) = value.get("choices").and_then(Value::as_array) else {
            return Ok(());
        };
        let Some(choice0) = choices.first() else {
            return Ok(());
        };

        if let Some(reason) = choice0.get("finish_reason").and_then(Value::as_str)
            && !reason.is_empty()
        {
            self.finish_reason = Some(reason.to_string());
        }

        let delta = choice0.get("delta").or_else(|| choice0.get("message"));
        if let Some(delta) = delta {
            if let Some(reasoning) = delta
                .get("reasoning_content")
                .or_else(|| delta.get("reasoning"))
                .and_then(Value::as_str)
                && !reasoning.is_empty()
            {
                self.reasoning_buf.push_str(reasoning);
                on_event(StreamEvent::ReasoningDelta {
                    text: reasoning.to_string(),
                });
            }

            if let Some(content) = delta.get("content").and_then(Value::as_str)
                && !content.is_empty()
            {
                self.text_buf.push_str(content);
                on_event(StreamEvent::TextDelta {
                    text: content.to_string(),
                });
            }

            if let Some(tc_arr) = delta.get("tool_calls").and_then(Value::as_array) {
                for (pos, tc) in tc_arr.iter().enumerate() {
                    let idx = tc
                        .get("index")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize)
                        .unwrap_or(pos);
                    let entry = self.tool_calls.entry(idx).or_default();

                    if let Some(id) = tc.get("id").and_then(Value::as_str)
                        && !id.is_empty()
                        && entry.id.is_empty()
                    {
                        entry.id = id.to_string();
                    }

                    if let Some(func) = tc.get("function") {
                        if let Some(name) = func.get("name").and_then(Value::as_str)
                            && !name.is_empty()
                            && entry.name.is_empty()
                        {
                            entry.name = name.to_string();
                        }
                        if let Some(args) = func.get("arguments").and_then(Value::as_str) {
                            entry.arguments_buf.push_str(args);
                        }
                    }
                }
            }
        }

        Ok(())
    }

    fn into_response(
        self,
        on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<DialectResponse> {
        if !self.saw_any_frame {
            return Err(ProviderError::Decode(
                "empty SSE stream from Chat Completions endpoint".into(),
            ));
        }

        let mut blocks = Vec::new();

        if !self.reasoning_buf.is_empty() {
            let blob = ReasoningBlob {
                provider: self.provider,
                model: self.model,
                kind: ReasoningKind::PlainText,
                payload: self.reasoning_buf,
                signature: None,
            };
            on_event(StreamEvent::ReasoningCompleted { blob: blob.clone() });
            blocks.push(ContentBlock::Reasoning(blob));
        }

        if !self.text_buf.is_empty() {
            blocks.push(ContentBlock::Text {
                text: self.text_buf,
            });
        }

        let mut has_tools = false;
        for (idx, partial) in self.tool_calls {
            if partial.name.is_empty() {
                return Err(ProviderError::Decode(format!(
                    "streamed tool_call at index {idx} missing function name"
                )));
            }
            let id = if partial.id.is_empty() {
                format!("call_{idx}")
            } else {
                partial.id
            };
            let call = tool_call_from_raw(
                id,
                partial.name.clone(),
                &partial.arguments_buf,
                self.schemas.get(&partial.name),
            );
            has_tools = true;
            on_event(StreamEvent::ToolUseCompleted { call: call.clone() });
            blocks.push(ContentBlock::ToolUse(call));
        }

        let stop_reason = match self.finish_reason.as_deref() {
            Some("tool_calls") | Some("function_call") => StopReason::ToolUse,
            Some("length") => StopReason::MaxTokens,
            Some("content_filter") => StopReason::SafetyOrRefusal,
            Some("stop") | None => {
                if has_tools {
                    StopReason::ToolUse
                } else {
                    StopReason::EndTurn
                }
            }
            Some(other) => StopReason::Unknown(other.to_string()),
        };

        let mut usage = if let Some(u) = self.usage {
            on_event(StreamEvent::Usage { usage: u });
            u
        } else {
            UsageReport::default()
        };
        if usage.latency_ms == 0 {
            usage.latency_ms = elapsed_ms(self.started);
        }

        on_event(StreamEvent::Finished {
            stop_reason: stop_reason.clone(),
        });

        Ok(DialectResponse {
            blocks,
            stop_reason,
            usage,
        })
    }
}

fn parse_chat_usage(usage: &Value, latency_ms: u64) -> UsageReport {
    let total_prompt = usage
        .get("prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached = usage
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| usage.get("cache_read_input_tokens").and_then(Value::as_u64))
        .unwrap_or(0);
    let output_tokens = usage
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning_tokens = usage
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);

    UsageReport {
        input_tokens: total_prompt.saturating_sub(cached),
        cached_input_tokens: cached,
        cache_write_tokens: 0,
        output_tokens,
        reasoning_tokens,
        latency_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_core::schema::ToolCall;
    use crate::types::MockTransport;
    use agd_core::resolve::SystemBlock;
    use agd_core::schema::{TaintLevel, ToolDef, ToolResult};
    use agd_core::wire::WireMessage;

    fn plan_for_turns(include_second_turn: bool) -> PromptPlan {
        let mut messages = vec![
            WireMessage::new(
                MessageRole::System,
                vec![ContentBlock::Text {
                    text: "[mount:repo] Tier 1 context".into(),
                }],
            ),
            WireMessage::new(
                MessageRole::User,
                vec![ContentBlock::Text {
                    text: "List files".into(),
                }],
            ),
            WireMessage::new(
                MessageRole::Assistant,
                vec![
                    ContentBlock::Reasoning(ReasoningBlob {
                        provider: ProviderId::Local,
                        model: "qwen3-32b".into(),
                        kind: ReasoningKind::PlainText,
                        payload: "I should run ls".into(),
                        signature: None,
                    }),
                    ContentBlock::ToolUse(ToolCall {
                        id: "tc_1".into(),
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
                        tool_call_id: "tc_1".into(),
                        content: "Cargo.toml".into(),
                        is_error: false,
                        taint: TaintLevel::LocalRepo,
                    }),
                    ContentBlock::Text {
                        text: "[turn_diff] none".into(),
                    },
                ],
            ),
        ];

        if include_second_turn {
            messages.push(WireMessage::new(
                MessageRole::Assistant,
                vec![ContentBlock::Text {
                    text: "Found Cargo.toml.".into(),
                }],
            ));
            messages.push(WireMessage::new(
                MessageRole::User,
                vec![ContentBlock::Text {
                    text: "Now run tests".into(),
                }],
            ));
        }

        PromptPlan {
            tools: vec![ToolDef {
                name: "bash".into(),
                description: "Run bash command".into(),
                input_schema: json!({"type": "object", "properties": {"cmd": {"type": "string"}}}),
            }],
            system_blocks: vec![SystemBlock {
                text: "Tier 0 identity".into(),
                cache_breakpoint: None,
            }],
            messages,
            estimated_tokens: 400,
            effective_taint: TaintLevel::LocalRepo,
            rebase_trigger: agd_core::resolve::RebaseTrigger::None,
            manifest: String::new(),
            bp1_active: false,
            bp2_active: false,
            bp3_message_index: None,
        }
    }

    #[test]
    fn build_request_llama_cpp_sets_cache_prompt_slot_and_preserves_prefix() {
        let dialect = ChatCompletionsDialect::new(ChatCompletionsConfig::llama_cpp(
            "http://127.0.0.1:8080",
        ));
        let opts = GenerateOptions {
            local_slot_id: Some(0),
            max_output_tokens: 2048,
            ..GenerateOptions::default()
        };

        let req1 = dialect
            .build_request("qwen3-32b", &plan_for_turns(false), &opts)
            .unwrap();
        let req2 = dialect
            .build_request("qwen3-32b", &plan_for_turns(true), &opts)
            .unwrap();

        assert_eq!(req1.url, "http://127.0.0.1:8080/v1/chat/completions");
        assert!(!req1.headers.iter().any(|(k, _)| k == "Authorization"));

        let b1: Value = serde_json::from_slice(&req1.body).unwrap();
        let b2: Value = serde_json::from_slice(&req2.body).unwrap();

        assert_eq!(b1["cache_prompt"], true);
        assert_eq!(b1["id_slot"], 0);
        assert_eq!(b1["stream"], true);
        assert_eq!(b1["stream_options"], json!({"include_usage": true}));

        // Byte-identical [tools[]] -> system (Tier 0) -> Tier 1 -> Tier 2 prefix across turns.
        assert_eq!(
            serde_json::to_vec(&b1["tools"]).unwrap(),
            serde_json::to_vec(&b2["tools"]).unwrap()
        );
        let m1 = b1["messages"].as_array().unwrap();
        let m2 = b2["messages"].as_array().unwrap();
        assert_eq!(m1[0]["role"], "system");
        assert_eq!(m1[0]["content"], "Tier 0 identity");
        assert_eq!(m1[1]["role"], "system");
        assert_eq!(m1[1]["content"], "[mount:repo] Tier 1 context");
        assert_eq!(m1[2]["role"], "user");
        assert_eq!(m1[3]["role"], "assistant");
        assert_eq!(m1[3]["reasoning_content"], "I should run ls");
        assert_eq!(m1[3]["tool_calls"][0]["id"], "tc_1");
        assert_eq!(m1[4]["role"], "tool");
        assert_eq!(m1[4]["tool_call_id"], "tc_1");
        assert_eq!(m1[5]["role"], "user");
        assert_eq!(m1[5]["content"], "[turn_diff] none");

        for i in 0..m1.len() {
            assert_eq!(
                serde_json::to_vec(&m1[i]).unwrap(),
                serde_json::to_vec(&m2[i]).unwrap()
            );
        }
    }

    #[test]
    fn build_request_synthetic_sends_bearer_multimodal_and_skips_llama_cpp_fields() {
        let mut cfg = ChatCompletionsConfig::synthetic("syn-secret-123");
        cfg.extra_body.insert("top_p".into(), json!(0.95));
        let dialect = ChatCompletionsDialect::new(cfg);

        let mut plan = plan_for_turns(false);
        plan.messages[1].blocks.push(ContentBlock::Image(ImageAttachment {
            id: "scr1".into(),
            media_type: "image/png".into(),
            width: 64,
            height: 64,
            bytes_len: 4,
            caption: "screen".into(),
            data_base64: Some("AAAA".into()),
        }));

        let opts = GenerateOptions {
            local_slot_id: Some(2),
            ..GenerateOptions::default()
        };

        let req = dialect.build_request("kimi-k3.1-pro", &plan, &opts).unwrap();
        assert_eq!(req.url, DEFAULT_SYNTHETIC_CHAT_URL);
        assert!(
            req.headers
                .iter()
                .any(|(k, v)| k == "Authorization" && v == "Bearer syn-secret-123")
        );

        let body: Value = serde_json::from_slice(&req.body).unwrap();
        assert!(body.get("cache_prompt").is_none());
        assert!(body.get("id_slot").is_none());
        assert_eq!(body["top_p"], 0.95);

        // User message with image encodes as OpenAI multimodal array.
        let user_content = body["messages"][2]["content"].as_array().unwrap();
        assert_eq!(user_content[0]["type"], "text");
        assert_eq!(user_content[1]["type"], "image_url");
        assert_eq!(
            user_content[1]["image_url"]["url"],
            "data:image/png;base64,AAAA"
        );
    }

    #[tokio::test]
    async fn generate_decodes_reasoning_text_streamed_tool_calls_usage_and_done() {
        let transport = MockTransport::new();
        transport.push_sse_chunks([
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"Think \"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"deeply\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Running \"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"tools.\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",\"type\":\"function\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"cmd\\\":\"}},{\"index\":1,\"id\":\"call_b\",\"type\":\"function\",\"function\":{\"name\":\"rg\",\"arguments\":\"{\\\"pat\\\":\\\"main\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"pwd\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":2000,\"prompt_tokens_details\":{\"cached_tokens\":1500},\"completion_tokens\":180,\"completion_tokens_details\":{\"reasoning_tokens\":60}}}\n\n",
            "data: [DONE]\n\n",
        ]);

        let dialect = ChatCompletionsDialect::new(ChatCompletionsConfig::synthetic("syn-key"));
        let mut events = Vec::new();
        let resp = dialect
            .generate(
                &transport,
                "deepseek-r1",
                &plan_for_turns(false),
                &GenerateOptions::default(),
                &mut |ev| events.push(ev),
            )
            .await
            .unwrap();

        assert_eq!(resp.stop_reason, StopReason::ToolUse);
        assert_eq!(resp.usage.input_tokens, 500);
        assert_eq!(resp.usage.cached_input_tokens, 1500);
        assert_eq!(resp.usage.output_tokens, 180);
        assert_eq!(resp.usage.reasoning_tokens, 60);

        assert_eq!(resp.blocks.len(), 4);
        assert_eq!(
            resp.blocks[0],
            ContentBlock::Reasoning(ReasoningBlob {
                provider: ProviderId::Synthetic,
                model: "deepseek-r1".into(),
                kind: ReasoningKind::PlainText,
                payload: "Think deeply".into(),
                signature: None,
            })
        );
        assert_eq!(
            resp.blocks[1],
            ContentBlock::Text {
                text: "Running tools.".into()
            }
        );
        assert_eq!(
            resp.blocks[2],
            ContentBlock::ToolUse(ToolCall {
                id: "call_a".into(),
                name: "bash".into(),
                arguments: json!({"cmd": "pwd"}),
                malformed: None,
                repaired: false,
            })
        );
        assert_eq!(
            resp.blocks[3],
            ContentBlock::ToolUse(ToolCall {
                id: "call_b".into(),
                name: "rg".into(),
                arguments: json!({"pat": "main"}),
                malformed: None,
                repaired: false,
            })
        );

        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::ReasoningDelta { text } if text == "Think "
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::Usage { usage } if usage.input_tokens == 500 && usage.cached_input_tokens == 1500
        )));
        assert!(matches!(
            events.last(),
            Some(StreamEvent::Finished {
                stop_reason: StopReason::ToolUse
            })
        ));
    }

    #[tokio::test]
    async fn generate_supports_cache_read_input_tokens_and_finish_reasons() {
        for (reason, expected) in [
            ("stop", StopReason::EndTurn),
            ("length", StopReason::MaxTokens),
            ("content_filter", StopReason::SafetyOrRefusal),
        ] {
            let transport = MockTransport::new();
            let chunk1 = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n".to_string();
            let chunk2 = format!(
                "data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"{reason}\"}}],\"usage\":{{\"prompt_tokens\":300,\"cache_read_input_tokens\":200,\"completion_tokens\":10}}}}\n\ndata: [DONE]\n\n"
            );
            transport.push_sse_chunks([chunk1, chunk2]);

            let dialect = ChatCompletionsDialect::new(ChatCompletionsConfig::local(
                "http://127.0.0.1:11434/v1",
            ));
            let resp = dialect
                .generate(
                    &transport,
                    "qwen3",
                    &plan_for_turns(false),
                    &GenerateOptions::default(),
                    &mut |_| {},
                )
                .await
                .unwrap();

            assert_eq!(resp.stop_reason, expected);
            assert_eq!(resp.usage.input_tokens, 100);
            assert_eq!(resp.usage.cached_input_tokens, 200);
            assert_eq!(resp.usage.output_tokens, 10);
        }
    }

    #[tokio::test]
    async fn malformed_tool_arguments_become_marked_calls_not_decode_errors() {
        use crate::types::arg_cases::{CASES, check, tool};
        for strict in [true, false] {
            for (raw, repairable) in CASES {
                let transport = MockTransport::new();
                let args = serde_json::to_string(raw).unwrap();
                transport.push_sse_chunks([
                    format!("data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"call_a\",\"function\":{{\"name\":\"read_file\",\"arguments\":{args}}}}}]}},\"finish_reason\":\"tool_calls\"}}]}}\n\n"),
                    "data: [DONE]\n\n".to_string(),
                ]);
                let mut plan = plan_for_turns(false);
                plan.tools = vec![tool(strict)];
                let dialect = ChatCompletionsDialect::new(ChatCompletionsConfig::synthetic("k"));
                let resp = dialect
                    .generate(&transport, "m", &plan, &GenerateOptions::default(), &mut |_| {})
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
                assert_eq!(call.id, "call_a");
                check(call, raw, strict, *repairable);
            }
        }
    }

    #[test]
    fn llama_cpp_reasoning_effort_none_emits_enable_thinking_false() {
        let dialect =
            ChatCompletionsDialect::new(ChatCompletionsConfig::llama_cpp("http://127.0.0.1:8080/v1"));
        let opts = GenerateOptions {
            max_output_tokens: 64,
            temperature: Some(0.0),
            reasoning_effort: Some("none".to_string()),
            ..GenerateOptions::default()
        };
        let req = dialect
            .build_request("default", &plan_for_turns(false), &opts)
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        assert!(body.get("reasoning_effort").is_none());
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], json!(false));
        assert_eq!(body["cache_prompt"], json!(true));

        let low_opts = GenerateOptions {
            reasoning_effort: Some("low".to_string()),
            ..opts
        };
        let low_req = dialect
            .build_request("default", &plan_for_turns(false), &low_opts)
            .unwrap();
        let low_body: serde_json::Value = serde_json::from_slice(&low_req.body).unwrap();
        assert_eq!(low_body["reasoning_effort"], json!("low"));
        assert!(low_body.get("chat_template_kwargs").is_none());
    }

    #[test]
    fn tool_choice_serializes_when_tools_present_and_omits_when_none() {
        let dialect =
            ChatCompletionsDialect::new(ChatCompletionsConfig::llama_cpp("http://127.0.0.1:8080/v1"));
        let mut plan = plan_for_turns(false);
        plan.tools.push(agd_core::schema::ToolDef {
            name: "fs_edit_hashline".into(),
            description: "edit".into(),
            input_schema: json!({"type":"object"}),
        });
        let req_default = dialect
            .build_request("default", &plan, &GenerateOptions::default())
            .unwrap();
        let body_default: serde_json::Value = serde_json::from_slice(&req_default.body).unwrap();
        assert!(body_default.get("tool_choice").is_none());

        let req_opt = GenerateOptions {
            tool_choice: Some("required".into()),
            ..GenerateOptions::default()
        };
        let req_req = dialect.build_request("default", &plan, &req_opt).unwrap();
        let body_req: serde_json::Value = serde_json::from_slice(&req_req.body).unwrap();
        assert_eq!(body_req["tool_choice"], json!("required"));
    }

    #[test]
    fn llama_cpp_grammar_serializes_when_set_and_omits_when_none() {
        let dialect =
            ChatCompletionsDialect::new(ChatCompletionsConfig::llama_cpp("http://127.0.0.1:8080/v1"));
        let plan = plan_for_turns(false);
        let req_none = dialect
            .build_request("default", &plan, &GenerateOptions::default())
            .unwrap();
        let body_none: serde_json::Value = serde_json::from_slice(&req_none.body).unwrap();
        assert!(body_none.get("grammar").is_none());

        let opts = GenerateOptions {
            grammar: Some("root ::= \"OK\"".to_string()),
            ..GenerateOptions::default()
        };
        let req_g = dialect.build_request("default", &plan, &opts).unwrap();
        let body_g: serde_json::Value = serde_json::from_slice(&req_g.body).unwrap();
        assert_eq!(body_g["grammar"], json!("root ::= \"OK\""));
    }
}
