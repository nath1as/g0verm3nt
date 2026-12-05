//! Anthropic (`/v1/messages`) and Synthetic Anthropic-compatible (`/anthropic/v1/messages`)
//! streaming HTTP/SSE wire dialect.

use std::collections::{BTreeMap, HashMap};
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

const DEFAULT_ANTHROPIC_URL: &str = "https://api.anthropic.com/v1/messages";
const DEFAULT_SYNTHETIC_ANTHROPIC_URL: &str = "https://api.synthetic.new/anthropic/v1/messages";
const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";

/// Configuration for the Anthropic `/v1/messages` wire dialect (including Synthetic Anthropic-compatible).
#[derive(Clone, PartialEq, Eq)]
pub struct AnthropicConfig {
    pub base_url: String,
    pub api_key: String,
    pub anthropic_version: String,
    /// When `false`, sends `x-api-key: <key>`; when `true`, sends `Authorization: Bearer <key>` (Synthetic).
    pub use_bearer_auth: bool,
    pub supports_cache_control: bool,
    pub supports_thinking: bool,
    pub extra_headers: Vec<(String, String)>,
}

impl std::fmt::Debug for AnthropicConfig {
    /// The API key and the extra header values are never printed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnthropicConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .field("anthropic_version", &self.anthropic_version)
            .field("use_bearer_auth", &self.use_bearer_auth)
            .field("supports_cache_control", &self.supports_cache_control)
            .field("supports_thinking", &self.supports_thinking)
            .field("extra_header_names", &self.extra_headers.iter().map(|(k, _)| k).collect::<Vec<_>>())
            .finish()
    }
}

impl AnthropicConfig {
    /// Standard Anthropic Messages API configuration (`https://api.anthropic.com/v1/messages`).
    pub fn anthropic(api_key: impl Into<String>) -> Self {
        Self {
            base_url: DEFAULT_ANTHROPIC_URL.to_string(),
            api_key: api_key.into(),
            anthropic_version: DEFAULT_ANTHROPIC_VERSION.to_string(),
            use_bearer_auth: false,
            supports_cache_control: true,
            supports_thinking: true,
            extra_headers: Vec::new(),
        }
    }

    /// Synthetic Anthropic-compatible endpoint configuration (`https://api.synthetic.new/anthropic/v1/messages`).
    pub fn synthetic(api_key: impl Into<String>) -> Self {
        Self {
            base_url: DEFAULT_SYNTHETIC_ANTHROPIC_URL.to_string(),
            api_key: api_key.into(),
            anthropic_version: DEFAULT_ANTHROPIC_VERSION.to_string(),
            use_bearer_auth: true,
            supports_cache_control: true,
            supports_thinking: true,
            extra_headers: Vec::new(),
        }
    }
}

/// Wire dialect for Anthropic `/v1/messages` and Synthetic `/anthropic/v1/messages`.
#[derive(Debug, Clone)]
pub struct AnthropicDialect {
    config: AnthropicConfig,
}

impl AnthropicDialect {
    pub fn new(config: AnthropicConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &AnthropicConfig {
        &self.config
    }

    fn endpoint_url(&self) -> Result<String> {
        let trimmed = self.config.base_url.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return Err(ProviderError::InvalidConfig(
                "anthropic base_url must not be empty".into(),
            ));
        }
        if trimmed.ends_with("/messages") {
            Ok(trimmed.to_string())
        } else if trimmed.ends_with("/v1") {
            Ok(format!("{trimmed}/messages"))
        } else {
            Ok(format!("{trimmed}/v1/messages"))
        }
    }

    fn provider_id(&self) -> ProviderId {
        if self.config.use_bearer_auth
            || self.config.base_url.to_ascii_lowercase().contains("synthetic")
        {
            ProviderId::Synthetic
        } else {
            ProviderId::Anthropic
        }
    }

    fn encode_block(block: &ContentBlock) -> Option<Value> {
        match block {
            ContentBlock::Text { text } => Some(json!({
                "type": "text",
                "text": text,
            })),
            ContentBlock::Image(img) => {
                if let Some(data) = &img.data_base64 {
                    Some(json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": img.media_type,
                            "data": data,
                        }
                    }))
                } else {
                    Some(json!({
                        "type": "text",
                        "text": format!(
                            "[image:{} {}x{} ({}): {}]",
                            img.id, img.width, img.height, img.media_type, img.caption
                        ),
                    }))
                }
            }
            ContentBlock::Reasoning(blob) => match blob.kind {
                ReasoningKind::AnthropicThinking => {
                    let mut obj = Map::new();
                    obj.insert("type".into(), Value::String("thinking".into()));
                    obj.insert("thinking".into(), Value::String(blob.payload.clone()));
                    if let Some(sig) = &blob.signature {
                        obj.insert("signature".into(), Value::String(sig.clone()));
                    }
                    Some(Value::Object(obj))
                }
                ReasoningKind::AnthropicRedacted => Some(json!({
                    "type": "redacted_thinking",
                    "data": blob.payload,
                })),
                _ => None,
            },
            ContentBlock::ToolUse(call) => {
                let input = if call.arguments.is_null() {
                    json!({})
                } else {
                    call.arguments.clone()
                };
                Some(json!({
                    "type": "tool_use",
                    "id": call.id,
                    "name": call.name,
                    "input": input,
                }))
            }
            ContentBlock::ToolResult(tr) => Some(json!({
                "type": "tool_result",
                "tool_use_id": tr.tool_call_id,
                "content": tr.content,
                "is_error": tr.is_error,
            })),
        }
    }
}

impl ProviderDialect for AnthropicDialect {
    fn build_request(
        &self,
        model: &str,
        plan: &PromptPlan,
        opts: &GenerateOptions,
    ) -> Result<HttpRequest> {
        let url = self.endpoint_url()?;
        if model.trim().is_empty() {
            return Err(ProviderError::InvalidConfig(
                "anthropic model must not be empty".into(),
            ));
        }

        let mut headers = Vec::with_capacity(4 + self.config.extra_headers.len());
        headers.push(("content-type".to_string(), "application/json".to_string()));
        headers.push(("accept".to_string(), "text/event-stream".to_string()));
        headers.push((
            "anthropic-version".to_string(),
            self.config.anthropic_version.clone(),
        ));
        if !self.config.api_key.is_empty() {
            if self.config.use_bearer_auth {
                headers.push((
                    "authorization".to_string(),
                    format!("Bearer {}", self.config.api_key),
                ));
            } else {
                headers.push(("x-api-key".to_string(), self.config.api_key.clone()));
            }
        }
        headers.extend(self.config.extra_headers.iter().cloned());

        let mut payload = Map::new();
        payload.insert("model".into(), Value::String(model.to_string()));
        payload.insert("stream".into(), Value::Bool(true));
        payload.insert("max_tokens".into(), Value::from(opts.max_output_tokens));

        let thinking_budget = if self.config.supports_thinking {
            opts.thinking_budget_tokens
        } else {
            None
        };
        if let Some(budget) = thinking_budget {
            payload.insert(
                "thinking".into(),
                json!({
                    "type": "enabled",
                    "budget_tokens": budget,
                }),
            );
        } else if let Some(temp) = opts.temperature {
            payload.insert("temperature".into(), json!(temp));
        }

        if !plan.tools.is_empty() {
            let tools: Vec<Value> = plan
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "input_schema": t.input_schema,
                    })
                })
                .collect();
            payload.insert("tools".into(), Value::Array(tools));
        }

        if !plan.system_blocks.is_empty() {
            let system: Vec<Value> = plan
                .system_blocks
                .iter()
                .map(|block| {
                    let mut obj = Map::new();
                    obj.insert("type".into(), Value::String("text".into()));
                    obj.insert("text".into(), Value::String(block.text.clone()));
                    if self.config.supports_cache_control && block.cache_breakpoint.is_some() {
                        obj.insert("cache_control".into(), json!({ "type": "ephemeral" }));
                    }
                    Value::Object(obj)
                })
                .collect();
            payload.insert("system".into(), Value::Array(system));
        }

        let mut messages = Vec::with_capacity(plan.messages.len());
        for msg in &plan.messages {
            // Anthropic Messages API only permits "user" and "assistant" inside `messages[]`.
            // Tier 1 (`MessageRole::System`) maps to `"user"` so it remains an independent prefix
            // segment carrying BP 2 on its final content block.
            let role = match msg.role {
                MessageRole::System | MessageRole::User | MessageRole::Tool => "user",
                MessageRole::Assistant => "assistant",
            };

            let mut content: Vec<Value> = msg.blocks.iter().filter_map(Self::encode_block).collect();
            if content.is_empty() {
                continue;
            }

            if self.config.supports_cache_control
                && msg.cache_breakpoint.is_some()
                && let Some(Value::Object(last_obj)) = content.last_mut()
            {
                last_obj.insert("cache_control".into(), json!({ "type": "ephemeral" }));
            }

            messages.push(json!({
                "role": role,
                "content": content,
            }));
        }
        payload.insert("messages".into(), Value::Array(messages));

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
            let mut state = AnthropicStreamState::new(self.provider_id(), model, schema_map(&plan.tools));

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

enum PendingBlock {
    Text {
        text: String,
    },
    Thinking {
        thinking: String,
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
        input_json: String,
        initial_input: Option<Value>,
    },
}

struct AnthropicStreamState {
    provider: ProviderId,
    model: String,
    pending: BTreeMap<usize, PendingBlock>,
    blocks: Vec<ContentBlock>,
    stop_reason: Option<StopReason>,
    usage: UsageReport,
    saw_tool_use: bool,
    schemas: HashMap<String, Value>,
}

impl AnthropicStreamState {
    fn new(provider: ProviderId, model: &str, schemas: HashMap<String, Value>) -> Self {
        Self {
            schemas,
            provider,
            model: model.to_string(),
            pending: BTreeMap::new(),
            blocks: Vec::new(),
            stop_reason: None,
            usage: UsageReport::default(),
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
            ProviderError::Decode(format!("invalid JSON in Anthropic SSE frame: {e}"))
        })?;
        let event_kind = frame
            .event
            .as_deref()
            .or_else(|| val.get("type").and_then(|v| v.as_str()))
            .unwrap_or("");

        match event_kind {
            "ping" | "message_stop" => {}
            "message_start" => {
                if let Some(usage_val) = val.pointer("/message/usage") {
                    self.apply_usage(usage_val);
                    on_event(StreamEvent::Usage { usage: self.usage });
                }
            }
            "content_block_start" => {
                let index = val
                    .get("index")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize)
                    .ok_or_else(|| {
                        ProviderError::Decode("missing index in content_block_start".into())
                    })?;
                let cb = val.get("content_block").ok_or_else(|| {
                    ProviderError::Decode("missing content_block in content_block_start".into())
                })?;
                let cb_type = cb.get("type").and_then(|v| v.as_str()).unwrap_or("");
                match cb_type {
                    "text" => {
                        let text = cb
                            .get("text")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        if !text.is_empty() {
                            on_event(StreamEvent::TextDelta { text: text.clone() });
                        }
                        self.pending.insert(index, PendingBlock::Text { text });
                    }
                    "thinking" => {
                        let thinking = cb
                            .get("thinking")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let signature = cb
                            .get("signature")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        if !thinking.is_empty() {
                            on_event(StreamEvent::ReasoningDelta {
                                text: thinking.clone(),
                            });
                        }
                        self.pending.insert(
                            index,
                            PendingBlock::Thinking {
                                thinking,
                                signature,
                            },
                        );
                    }
                    "redacted_thinking" => {
                        let data = cb
                            .get("data")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        self.pending
                            .insert(index, PendingBlock::RedactedThinking { data });
                    }
                    "tool_use" => {
                        let id = cb
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let name = cb
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let initial_input = cb.get("input").cloned();
                        self.pending.insert(
                            index,
                            PendingBlock::ToolUse {
                                id,
                                name,
                                input_json: String::new(),
                                initial_input,
                            },
                        );
                    }
                    other => {
                        return Err(ProviderError::Decode(format!(
                            "unsupported Anthropic content_block type: {other}"
                        )));
                    }
                }
            }
            "content_block_delta" => {
                let index = val
                    .get("index")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize)
                    .ok_or_else(|| {
                        ProviderError::Decode("missing index in content_block_delta".into())
                    })?;
                let delta = val.get("delta").ok_or_else(|| {
                    ProviderError::Decode("missing delta in content_block_delta".into())
                })?;
                let delta_type = delta.get("type").and_then(|v| v.as_str()).unwrap_or("");
                let pending = self.pending.get_mut(&index).ok_or_else(|| {
                    ProviderError::Decode(format!(
                        "content_block_delta for unknown block index {index}"
                    ))
                })?;

                match (pending, delta_type) {
                    (PendingBlock::Text { text }, "text_delta") => {
                        if let Some(chunk) = delta.get("text").and_then(|v| v.as_str()) {
                            text.push_str(chunk);
                            if !chunk.is_empty() {
                                on_event(StreamEvent::TextDelta {
                                    text: chunk.to_string(),
                                });
                            }
                        }
                    }
                    (PendingBlock::Thinking { thinking, .. }, "thinking_delta") => {
                        if let Some(chunk) = delta.get("thinking").and_then(|v| v.as_str()) {
                            thinking.push_str(chunk);
                            if !chunk.is_empty() {
                                on_event(StreamEvent::ReasoningDelta {
                                    text: chunk.to_string(),
                                });
                            }
                        }
                    }
                    (PendingBlock::Thinking { signature, .. }, "signature_delta") => {
                        if let Some(chunk) = delta.get("signature").and_then(|v| v.as_str()) {
                            signature.push_str(chunk);
                        }
                    }
                    (PendingBlock::ToolUse { input_json, .. }, "input_json_delta") => {
                        if let Some(chunk) = delta.get("partial_json").and_then(|v| v.as_str()) {
                            input_json.push_str(chunk);
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let index = val
                    .get("index")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize)
                    .ok_or_else(|| {
                        ProviderError::Decode("missing index in content_block_stop".into())
                    })?;
                if let Some(block) = self.pending.remove(&index) {
                    self.finalize_block(block, on_event)?;
                }
            }
            "message_delta" => {
                if let Some(reason_str) = val.pointer("/delta/stop_reason").and_then(|v| v.as_str())
                {
                    self.stop_reason = Some(map_anthropic_stop_reason(reason_str));
                }
                if let Some(usage_val) = val.get("usage") {
                    self.apply_usage(usage_val);
                    on_event(StreamEvent::Usage { usage: self.usage });
                }
            }
            "error" => {
                let err_type = val
                    .pointer("/error/type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let status = if err_type == "request_too_large" {
                    413
                } else {
                    400
                };
                return Err(classify_http_error(status, frame.data.clone()));
            }
            _ => {}
        }

        Ok(())
    }

    fn apply_usage(&mut self, usage_val: &Value) {
        if let Some(n) = usage_val.get("input_tokens").and_then(|v| v.as_u64()) {
            self.usage.input_tokens = n;
        }
        if let Some(n) = usage_val
            .get("cache_read_input_tokens")
            .and_then(|v| v.as_u64())
        {
            self.usage.cached_input_tokens = n;
        }
        if let Some(n) = usage_val
            .get("cache_creation_input_tokens")
            .and_then(|v| v.as_u64())
        {
            self.usage.cache_write_tokens = n;
        }
        if let Some(n) = usage_val.get("output_tokens").and_then(|v| v.as_u64()) {
            self.usage.output_tokens = n;
        }
    }

    fn finalize_block(
        &mut self,
        block: PendingBlock,
        on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<()> {
        match block {
            PendingBlock::Text { text } => {
                if !text.is_empty() {
                    self.blocks.push(ContentBlock::Text { text });
                }
            }
            PendingBlock::Thinking {
                thinking,
                signature,
            } => {
                let blob = ReasoningBlob {
                    provider: self.provider,
                    model: self.model.clone(),
                    kind: ReasoningKind::AnthropicThinking,
                    payload: thinking,
                    signature: (!signature.is_empty()).then_some(signature),
                };
                on_event(StreamEvent::ReasoningCompleted { blob: blob.clone() });
                self.blocks.push(ContentBlock::Reasoning(blob));
            }
            PendingBlock::RedactedThinking { data } => {
                let blob = ReasoningBlob {
                    provider: self.provider,
                    model: self.model.clone(),
                    kind: ReasoningKind::AnthropicRedacted,
                    payload: data,
                    signature: None,
                };
                on_event(StreamEvent::ReasoningCompleted { blob: blob.clone() });
                self.blocks.push(ContentBlock::Reasoning(blob));
            }
            PendingBlock::ToolUse {
                id,
                name,
                input_json,
                initial_input,
            } => {
                // Per the Anthropic streaming spec the accumulated `input_json_delta` text is
                // authoritative whenever it is non-empty. The `input` in `content_block_start` is
                // `{}` by spec and only used when no deltas arrived (some compatible providers
                // send the whole input up front); an empty-object initial input is a no-op.
                let raw = if input_json.trim().is_empty() {
                    match initial_input {
                        None | Some(Value::Null) => String::new(),
                        Some(v) => v.to_string(),
                    }
                } else {
                    input_json
                };
                let call = tool_call_from_raw(id, name.clone(), &raw, self.schemas.get(&name));
                self.saw_tool_use = true;
                on_event(StreamEvent::ToolUseCompleted { call: call.clone() });
                self.blocks.push(ContentBlock::ToolUse(call));
            }
        }
        Ok(())
    }

    fn into_response(
        mut self,
        started: Instant,
        on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> DialectResponse {
        self.usage.latency_ms = elapsed_ms(started);
        let stop_reason = self.stop_reason.unwrap_or(if self.saw_tool_use {
            StopReason::ToolUse
        } else {
            StopReason::EndTurn
        });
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

fn map_anthropic_stop_reason(reason: &str) -> StopReason {
    match reason {
        "end_turn" => StopReason::EndTurn,
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::MaxTokens,
        "stop_sequence" => StopReason::StopSequence,
        "refusal" => StopReason::SafetyOrRefusal,
        other => StopReason::Unknown(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_core::schema::ToolCall;
    use agd_core::resolve::{CachePolicy, MaterializeInput, Resolve};
    use agd_core::schema::{
        AssistantStep, InputSource, ModelId, MountedShardView, Prop, ShardEntry, ShardId,
        StreamExchange, TaintLevel, ToolDef, ToolResult, TurnOutcome,
    };

    use crate::types::MockTransport;

    fn sonnet() -> ModelId {
        ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-6")
    }

    fn sample_plan_with_three_breakpoints() -> PromptPlan {
        let resolve = Resolve::new(CachePolicy {
            min_tier0_tokens: 10,
            min_tier1_tokens: 10,
            ..CachePolicy::default()
        });
        let input = MaterializeInput {
            tier1_preface: None,
            now_ms: 100_000,
            last_turn_ms: Some(95_000),
            target_model: sonnet(),
            last_model: Some(sonnet()),
            supports_vision: true,
            budget_tokens: 100_000,
            chars_per_token: 4.0,
            frozen_tools: vec![ToolDef {
                name: "read_file".into(),
                description: "Read a file from workspace".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": { "path": { "type": "string" } },
                    "required": ["path"]
                }),
            }],
            tier0_core: vec![("identity".into(), "You are a helpful kernel.".repeat(4))],
            tier1_mounts: vec![MountedShardView {
                mount_name: "repo".into(),
                shard: ShardId::Project("abc".into()),
                pinned_time: 10,
                pinned: false,
                taint: TaintLevel::LocalRepo,
                stale: false,
                entries: vec![ShardEntry {
                    key: "notes/arch".into(),
                    prop: Prop::Text,
                    content: "Architecture overview content.".repeat(4),
                    blake3_hex: None,
                }],
            }],
            tier1_stale_tokens: 0,
            max_single_file_diffs: None,
            security_ejection_pending: false,
            wake_pending: false,
            focus_switched: false,
            clean_requested: false,
            tier2_exchanges: vec![
                StreamExchange {
                    node: None,
                    seq: 1,
                    source: InputSource::InteractiveUser,
                    user_text: "First question".into(),
                    pre_turn_context: None,
                    images: Vec::new(),
                    taint: TaintLevel::TrustedUser,
                    steps: vec![AssistantStep {
                        model: sonnet(),
                        blocks: vec![ContentBlock::Text {
                            text: "First answer".into(),
                        }],
                        tool_results: Vec::new(),
                        post_tool_notices: Vec::new(),
                    }],
                    outcome: TurnOutcome::Completed,
                    timestamp_ms: 90_000,
                },
                StreamExchange {
                    node: None,
                    seq: 2,
                    source: InputSource::InteractiveUser,
                    user_text: "Second question".into(),
                    pre_turn_context: None,
                    images: Vec::new(),
                    taint: TaintLevel::TrustedUser,
                    steps: Vec::new(),
                    outcome: TurnOutcome::Completed,
                    timestamp_ms: 91_000,
                },
            ],
            unmount_tombstones: Vec::new(),
            partial_gaps: Vec::new(),
            absent_gaps: Vec::new(),
        };

        let plan = resolve.materialize(&input).unwrap();
        assert!(plan.bp1_active);
        assert!(plan.bp2_active);
        assert_eq!(plan.bp3_message_index, Some(2));
        plan
    }

    #[tokio::test]
    async fn outbound_json_encodes_bp1_bp2_rolling_bp3_and_synthetic_bearer_auth() {
        let plan = sample_plan_with_three_breakpoints();
        let opts = GenerateOptions {
            max_output_tokens: 4096,
            temperature: Some(0.2),
            thinking_budget_tokens: Some(2048),
            ..GenerateOptions::default()
        };

        // 1. Anthropic config: x-api-key + temperature omitted when thinking enabled.
        let ant = AnthropicDialect::new(AnthropicConfig::anthropic("sk-ant-secret"));
        let req_ant = ant.build_request("claude-sonnet-4-6", &plan, &opts).unwrap();
        assert_eq!(req_ant.url, "https://api.anthropic.com/v1/messages");
        assert!(
            req_ant
                .headers
                .iter()
                .any(|(k, v)| k == "x-api-key" && v == "sk-ant-secret")
        );
        assert!(
            req_ant
                .headers
                .iter()
                .any(|(k, v)| k == "anthropic-version" && v == "2023-06-01")
        );
        assert!(!req_ant.headers.iter().any(|(k, _)| k == "authorization"));

        let body: Value = serde_json::from_slice(&req_ant.body).unwrap();
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["max_tokens"], json!(4096));
        assert_eq!(
            body["thinking"],
            json!({ "type": "enabled", "budget_tokens": 2048 })
        );
        assert!(
            body.get("temperature").is_none(),
            "temperature must be omitted when thinking is enabled"
        );
        assert_eq!(body["tools"][0]["name"], json!("read_file"));

        // BP 1 on system block
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({ "type": "ephemeral" })
        );
        // BP 2 on Tier 1 message (index 0)
        assert_eq!(
            body["messages"][0]["content"][0]["cache_control"],
            json!({ "type": "ephemeral" })
        );
        // Index 1 (U1) has no cache_control
        assert!(body["messages"][1]["content"][0].get("cache_control").is_none());
        // Rolling BP 3 on penultimate Tier 2 message (index 2: A1)
        assert_eq!(
            body["messages"][2]["content"][0]["cache_control"],
            json!({ "type": "ephemeral" })
        );
        // Final message (index 3: U2) has no cache_control
        assert!(body["messages"][3]["content"][0].get("cache_control").is_none());

        // 2. Synthetic config: Authorization: Bearer + synthetic endpoint.
        let syn = AnthropicDialect::new(AnthropicConfig::synthetic("syn-secret"));
        let req_syn = syn
            .build_request("hf:anthropic/claude-sonnet-4-6", &plan, &opts)
            .unwrap();
        assert_eq!(
            req_syn.url,
            "https://api.synthetic.new/anthropic/v1/messages"
        );
        assert!(
            req_syn
                .headers
                .iter()
                .any(|(k, v)| k == "authorization" && v == "Bearer syn-secret")
        );
        assert!(!req_syn.headers.iter().any(|(k, _)| k == "x-api-key"));
    }

    #[tokio::test]
    async fn streams_signed_thinking_tool_use_and_cache_usage_then_round_trips() {
        let transport = MockTransport::new();
        let sse = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude-sonnet-4-6\",\"role\":\"assistant\",\"usage\":{\"input_tokens\":120,\"cache_creation_input_tokens\":300,\"cache_read_input_tokens\":900,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Check file \"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"first.\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_part1_\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"part2\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_01\",\"name\":\"read_file\",\"input\":{}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"src/lib.rs\\\"}\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":45}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        // Split awkwardly across UTF-8 / SSE boundaries to test incremental parsing.
        let bytes = sse.as_bytes();
        transport.push_sse_chunks([
            bytes[..77].to_vec(),
            bytes[77..311].to_vec(),
            bytes[311..620].to_vec(),
            bytes[620..].to_vec(),
        ]);

        let dialect = AnthropicDialect::new(AnthropicConfig::anthropic("sk-ant-test"));
        let resolve = Resolve::default();
        let initial_input = MaterializeInput {
            tier1_preface: None,
            now_ms: 10_000,
            last_turn_ms: None,
            target_model: sonnet(),
            last_model: None,
            supports_vision: true,
            budget_tokens: 100_000,
            chars_per_token: 4.0,
            frozen_tools: vec![ToolDef {
                name: "read_file".into(),
                description: "Read file".into(),
                input_schema: json!({"type":"object"}),
            }],
            tier0_core: vec![("sys".into(), "be concise".into())],
            tier1_mounts: Vec::new(),
            tier1_stale_tokens: 0,
            max_single_file_diffs: None,
            security_ejection_pending: false,
            wake_pending: false,
            focus_switched: false,
            clean_requested: false,
            tier2_exchanges: vec![StreamExchange {
                node: None,
                seq: 1,
                source: InputSource::InteractiveUser,
                user_text: "read src/lib.rs".into(),
                pre_turn_context: None,
                images: Vec::new(),
                taint: TaintLevel::TrustedUser,
                steps: Vec::new(),
                outcome: TurnOutcome::Completed,
                timestamp_ms: 10_000,
            }],
            unmount_tombstones: Vec::new(),
            partial_gaps: Vec::new(),
            absent_gaps: Vec::new(),
        };
        let plan = resolve.materialize(&initial_input).unwrap();
        let opts = GenerateOptions {
            thinking_budget_tokens: Some(1024),
            ..GenerateOptions::default()
        };

        let mut events = Vec::new();
        let resp = dialect
            .generate(&transport, "claude-sonnet-4-6", &plan, &opts, &mut |ev| {
                events.push(ev);
            })
            .await
            .unwrap();

        assert_eq!(resp.stop_reason, StopReason::ToolUse);
        assert_eq!(resp.usage.input_tokens, 120);
        assert_eq!(resp.usage.cached_input_tokens, 900);
        assert_eq!(resp.usage.cache_write_tokens, 300);
        assert_eq!(resp.usage.output_tokens, 45);
        assert_eq!(resp.blocks.len(), 2);

        match &resp.blocks[0] {
            ContentBlock::Reasoning(blob) => {
                assert_eq!(blob.provider, ProviderId::Anthropic);
                assert_eq!(blob.kind, ReasoningKind::AnthropicThinking);
                assert_eq!(blob.payload, "Check file first.");
                assert_eq!(blob.signature.as_deref(), Some("sig_part1_part2"));
            }
            other => panic!("expected Reasoning block, got {other:?}"),
        }
        match &resp.blocks[1] {
            ContentBlock::ToolUse(call) => {
                assert_eq!(call.id, "toolu_01");
                assert_eq!(call.name, "read_file");
                assert_eq!(call.arguments, json!({ "path": "src/lib.rs" }));
            }
            other => panic!("expected ToolUse block, got {other:?}"),
        }

        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::ReasoningDelta { text } if text == "Check file "))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::ToolUseCompleted { call } if call.id == "toolu_01"))
        );

        // Round-trip into a follow-up request with ToolResult.
        let mut next_input = initial_input;
        next_input.tier2_exchanges[0].steps.push(AssistantStep {
            model: sonnet(),
            blocks: resp.blocks.clone(),
            tool_results: vec![ToolResult {
                tool_call_id: "toolu_01".into(),
                content: "pub fn ok() {}".into(),
                is_error: false,
                taint: TaintLevel::LocalRepo,
            }],
            post_tool_notices: Vec::new(),
        });
        let next_plan = resolve.materialize(&next_input).unwrap();
        let next_req = dialect
            .build_request("claude-sonnet-4-6", &next_plan, &opts)
            .unwrap();
        let next_body: Value = serde_json::from_slice(&next_req.body).unwrap();

        assert_eq!(
            next_body["messages"][1]["content"][0],
            json!({
                "type": "thinking",
                "thinking": "Check file first.",
                "signature": "sig_part1_part2",
            })
        );
        assert_eq!(
            next_body["messages"][1]["content"][1],
            json!({
                "type": "tool_use",
                "id": "toolu_01",
                "name": "read_file",
                "input": { "path": "src/lib.rs" },
                "cache_control": { "type": "ephemeral" },
            })
        );
        assert_eq!(
            next_body["messages"][2]["content"][0],
            json!({
                "type": "tool_result",
                "tool_use_id": "toolu_01",
                "content": "pub fn ok() {}",
                "is_error": false,
            })
        );
    }

    #[tokio::test]
    async fn sse_error_overflow_maps_to_context_overflow() {
        let transport = MockTransport::new();
        transport.push_sse_chunks([
            "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"prompt is too long: 215000 tokens > 200000 maximum\"}}\n\n",
        ]);

        let dialect = AnthropicDialect::new(AnthropicConfig::anthropic("sk-ant-test"));
        let plan = sample_plan_with_three_breakpoints();
        let opts = GenerateOptions::default();

        let err = dialect
            .generate(&transport, "claude-sonnet-4-6", &plan, &opts, &mut |_| {})
            .await
            .unwrap_err();
        match err {
            ProviderError::ContextOverflow { actual_tokens, .. } => {
                assert_eq!(actual_tokens, Some(215_000));
            }
            other => panic!("expected ContextOverflow, got {other:?}"),
        }
    }

    fn tool_use_sse(initial: &str, deltas: &[&str]) -> Vec<String> {
        let mut v = vec![
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n".to_string(),
            format!("event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read_file\",\"input\":{initial}}}}}\n\n"),
        ];
        for d in deltas {
            let delta = json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":d}});
            v.push(format!("event: content_block_delta\ndata: {delta}\n\n"));
        }
        v.push("event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n".to_string());
        v.push("event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":3}}\n\n".to_string());
        v.push("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_string());
        v
    }

    async fn anthropic_call(initial: &str, deltas: &[&str], strict: bool) -> ToolCall {
        let transport = MockTransport::new();
        transport.push_sse_chunks(tool_use_sse(initial, deltas));
        let mut plan = sample_plan_with_three_breakpoints();
        plan.tools = vec![crate::types::arg_cases::tool(strict)];
        let dialect = AnthropicDialect::new(AnthropicConfig::anthropic("sk-ant-test"));
        let resp = dialect
            .generate(&transport, "claude-sonnet-4-6", &plan, &GenerateOptions::default(), &mut |_| {})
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
                // Streamed in two pieces, as a real provider would.
                let (a, b) = raw.split_at(raw.len() / 2);
                let call = anthropic_call("{}", &[a, b], strict).await;
                assert_eq!(call.id, "toolu_1");
                check(&call, raw, strict, *repairable);
            }
        }
    }

    #[tokio::test]
    async fn initial_input_and_delta_combinations_follow_the_streaming_spec() {
        // Spec shape: `input: {}` then deltas. The deltas are the input.
        let c = anthropic_call("{}", &["{\"path\":", "\"a\"}"], true).await;
        assert_eq!(c.arguments, json!({"path":"a"}));
        // Whole input up front, no deltas: used as is.
        let c = anthropic_call("{\"path\":\"b\"}", &[], true).await;
        assert_eq!(c.arguments, json!({"path":"b"}));
        // Both: deltas are authoritative, the initial input is ignored (not merged, not appended).
        let c = anthropic_call("{\"path\":\"up-front\"}", &["{\"path\":\"delta\"}"], true).await;
        assert_eq!(c.arguments, json!({"path":"delta"}));
        assert!(c.malformed.is_none());
        // Neither: no arguments.
        let c = anthropic_call("{}", &[], false).await;
        assert_eq!(c.arguments, json!({}));
        assert!(c.malformed.is_none());
        // Empty-string deltas count as no deltas.
        let c = anthropic_call("{\"path\":\"c\"}", &["", ""], true).await;
        assert_eq!(c.arguments, json!({"path":"c"}));
        // A non-object initial input is malformed, not a decode error.
        let c = anthropic_call("[1]", &[], false).await;
        assert!(c.malformed.is_some());
        // Bad deltas are malformed even when a valid initial input exists (deltas win).
        let c = anthropic_call("{\"path\":\"up-front\"}", &["{\"path\": /x"], true).await;
        assert!(c.malformed.is_some());
    }
}
