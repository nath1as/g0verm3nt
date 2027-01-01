//! Drop-in RAM-only ZDR proxies for **Anthropic Messages (`POST /v1/messages`)** (Claude Code)
//! and **OpenAI Responses (`POST /v1/responses`)** (Codex CLI).
//!
//! Shares [`crate::openai_proxy::ToolCompactState`] (forward-only KV-cache-safe deduplication,
//! near-duplicate file-read delta diffing, ANSI/progress stripping, retry diffing, and elision)
//! and lossless MCP schema compaction. Strictly volatile RAM (`Zeroizing`), zero disk writes,
//! zero training, and opaque `X-Agd-Route` headers.

use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::openai_proxy::{
    BROAD_MIGRATION_HINT, CONCISE_DIRECTIVE, PrivacyPolicy, ProxyBody, ProxyError,
    ProxyRequestMeta, ProxyResponse, ToolCompactState, UpstreamOpenAiConfig, UsageDialect, compact_schema_value_pub, extract_usage_counts_for_dialect,
    post_upstream_json_with_headers, post_upstream_json_with_headers_retry,
    post_upstream_sse_stream_with_headers_retry, to_hex_pub,
};

const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_ANTHROPIC_MODEL: &str = "claude-sonnet-4-5";

/// Configuration for forwarding Anthropic `POST /v1/messages` requests upstream.
#[derive(Clone)]
pub struct UpstreamAnthropicConfig {
    pub endpoint_url: Option<String>,
    pub api_key: Option<Zeroizing<String>>,
    pub anthropic_version: String,
    pub default_model: String,
    pub fast_model: Option<String>,
    pub fast_endpoint_url: Option<String>,
    pub fast_api_key: Option<Zeroizing<String>>,
    pub upstream_providers: Vec<crate::jepa_router::UpstreamProviderEntry>,
    pub enable_speculative_cascade: bool,
    pub allow_loopback: bool,
    pub inject_cache_breakpoints: bool,
}

impl Default for UpstreamAnthropicConfig {
    fn default() -> Self {
        Self {
            endpoint_url: None,
            api_key: None,
            anthropic_version: DEFAULT_ANTHROPIC_VERSION.to_string(),
            default_model: DEFAULT_ANTHROPIC_MODEL.to_string(),
            fast_model: None,
            fast_endpoint_url: None,
            fast_api_key: None,
            upstream_providers: Vec::new(),
            enable_speculative_cascade: true,
            allow_loopback: false,
            inject_cache_breakpoints: true,
        }
    }
}

impl std::fmt::Debug for UpstreamAnthropicConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpstreamAnthropicConfig")
            .field("endpoint_url", &self.endpoint_url)
            .field("has_api_key", &self.api_key.is_some())
            .field("anthropic_version", &self.anthropic_version)
            .field("default_model", &self.default_model)
            .field("allow_loopback", &self.allow_loopback)
            .finish()
    }
}

fn value_contains_cache_control(v: &Value) -> bool {
    match v {
        Value::Object(map) => {
            map.contains_key("cache_control") || map.values().any(value_contains_cache_control)
        }
        Value::Array(arr) => arr.iter().any(value_contains_cache_control),
        _ => false,
    }
}

fn json_text_len(v: &Value) -> usize {
    match v {
        Value::String(s) => s.len(),
        Value::Array(arr) => arr.iter().map(json_text_len).sum(),
        Value::Object(map) => {
            map.get("text").and_then(Value::as_str).map_or(0, str::len)
                + map.get("content").map_or(0, json_text_len)
        }
        _ => 0,
    }
}

fn mark_message_ephemeral(msg: &mut Value, cc: &Value) -> bool {
    let Some(content) = msg.get_mut("content") else {
        return false;
    };
    match content {
        Value::String(s) if !s.is_empty() => {
            let text = s.clone();
            *content = json!([{
                "type": "text",
                "text": text,
                "cache_control": cc.clone()
            }]);
            true
        }
        Value::Array(arr) => {
            if let Some(Value::Object(last)) = arr.last_mut() {
                last.insert("cache_control".to_string(), cc.clone());
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

/// Automatically inject up to 4 rolling Anthropic `cache_control` breakpoints
/// (`tools[-1]`, `system[-1]`, `messages[len - 2]`, and for long sessions `messages[len - 4]`)
/// with an optional `ttl` (e.g. `Some("1h")` for human-paced sessions).
pub fn inject_anthropic_cache_breakpoints_with_ttl(
    req_json: &mut Value,
    ttl: Option<&str>,
) -> usize {
    if value_contains_cache_control(req_json) {
        return 0;
    }
    let mut injected = 0usize;
    let cc = if let Some(t) = ttl {
        json!({ "type": "ephemeral", "ttl": t })
    } else {
        json!({ "type": "ephemeral" })
    };

    if let Some(Value::Array(tools)) = req_json.get_mut("tools")
        && let Some(Value::Object(last)) = tools.last_mut()
    {
        last.insert("cache_control".to_string(), cc.clone());
        injected += 1;
    }

    if let Some(sys) = req_json.get_mut("system") {
        match sys {
            Value::String(s) if !s.is_empty() => {
                let text = s.clone();
                *sys = json!([{
                    "type": "text",
                    "text": text,
                    "cache_control": cc.clone()
                }]);
                injected += 1;
            }
            Value::Array(arr) => {
                if let Some(Value::Object(last)) = arr.last_mut() {
                    last.insert("cache_control".to_string(), cc.clone());
                    injected += 1;
                }
            }
            _ => {}
        }
    }

    if let Some(Value::Array(msgs)) = req_json.get_mut("messages")
        && msgs.len() >= 2
    {
        let total_chars: usize = msgs.iter().map(json_text_len).sum();
        if msgs.len() >= 6 && total_chars >= 16_000 {
            let earlier = msgs.len() - 4;
            if mark_message_ephemeral(&mut msgs[earlier], &cc) {
                injected += 1;
            }
        }
        let idx = msgs.len() - 2;
        if mark_message_ephemeral(&mut msgs[idx], &cc) {
            injected += 1;
        }
    }

    injected
}

/// Automatically inject up to 4 rolling Anthropic 5-minute ephemeral breakpoints.
pub fn inject_anthropic_cache_breakpoints(req_json: &mut Value) -> usize {
    inject_anthropic_cache_breakpoints_with_ttl(req_json, None)
}

/// Forward-only KV-cache-safe compaction of Anthropic `messages`.
/// Leaves `system`, plain user text, and ALL `cache_control` markers untouched verbatim.
pub fn compact_anthropic_messages(messages: &mut [Value]) -> usize {
    let mut state = ToolCompactState::new();
    let mut saved = 0usize;
    for (msg_idx, msg) in messages.iter_mut().enumerate() {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "user" {
            continue;
        }
        if let Some(Value::String(s)) = msg.get("content") {
            state.note_query_text(s);
            continue;
        }
        if let Some(Value::Array(blocks)) = msg.get_mut("content") {
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = block.get("text").and_then(Value::as_str) {
                            state.note_query_text(t);
                        }
                    }
                    Some("tool_result") => {
                        if let Some(content_val) = block.get_mut("content") {
                            saved = saved
                                .saturating_add(state.compact_content_value(content_val, msg_idx));
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    saved = saved.saturating_add(crate::api_limits_v7::strip_historical_reasoning(
        messages,
        UsageDialect::Anthropic,
    ));
    saved = saved.saturating_add(crate::api_limits::distill_assistant_tool_narration(
        messages,
        UsageDialect::Anthropic,
    ));
    saved
}

/// Lossless schema compaction for Anthropic `tools` (preserves `cache_control`, names, types, enums, `required`).
pub fn compact_anthropic_tools(req_json: &mut Value) -> usize {
    let Some(tools) = req_json.get_mut("tools").and_then(Value::as_array_mut) else {
        return 0;
    };
    let mut saved = 0usize;
    for tool in tools {
        saved = saved.saturating_add(compact_schema_value_pub(tool));
    }
    saved
}

/// Forward-only KV-cache-safe compaction of OpenAI Responses `input` items.
/// Leaves `instructions` and `system`/`developer`/plain `user` items untouched verbatim.
pub fn compact_responses_input(input: &mut [Value]) -> usize {
    let mut state = ToolCompactState::new();
    let mut saved = 0usize;
    for (idx, item) in input.iter_mut().enumerate() {
        if item.get("role").and_then(Value::as_str) == Some("user")
            && let Some(s) = item.get("content").and_then(Value::as_str)
        {
            state.note_query_text(s);
            continue;
        }
        if item.get("type").and_then(Value::as_str) == Some("function_call_output")
            && let Some(Value::String(raw)) = item.get_mut("output")
            && let (Some(replacement), delta) = state.compact_text(raw, idx)
        {
            *raw = replacement;
            saved = saved.saturating_add(delta);
        }
    }
    saved = saved.saturating_add(crate::api_limits_v7::strip_historical_reasoning(
        input,
        UsageDialect::OpenAiResponses,
    ));
    saved = saved.saturating_add(crate::api_limits::distill_assistant_tool_narration(
        input,
        UsageDialect::OpenAiResponses,
    ));
    saved
}

/// Content-free tenant-isolated `prompt_cache_key` for OpenAI Responses requests.
pub fn compute_responses_cache_key(tenant_id: &str, req_json: &Value) -> String {
    let mut t_hasher = blake3::Hasher::new();
    t_hasher.update(b"agd-resp-tenant-v1:");
    t_hasher.update(tenant_id.as_bytes());
    let t_hex = to_hex_pub(&t_hasher.finalize().as_bytes()[..8]);

    let mut p_hasher = blake3::Hasher::new();
    p_hasher.update(b"agd-resp-prefix-v1:");
    p_hasher.update(tenant_id.as_bytes());
    p_hasher.update(b"\0");
    for field in ["model", "instructions", "tools"] {
        if let Some(v) = req_json.get(field)
            && let Ok(bytes) = serde_json::to_vec(v)
        {
            p_hasher.update(&bytes);
            p_hasher.update(b"\0");
        }
    }
    if let Some(Value::Array(items)) = req_json.get("input") {
        for item in items {
            let role = item.get("role").and_then(Value::as_str).unwrap_or("");
            if role == "user"
                && let Ok(bytes) = serde_json::to_vec(item)
            {
                p_hasher.update(&bytes);
                break;
            }
        }
    }
    let p_hex = to_hex_pub(&p_hasher.finalize().as_bytes()[..12]);
    format!("agd-{t_hex}-{p_hex}")
}

/// Derive the `/v1/responses` endpoint URL from explicit config or from `endpoint_url`.
pub fn resolve_responses_endpoint(cfg: &UpstreamOpenAiConfig) -> Option<String> {
    if let Some(url) = cfg.responses_endpoint_url.as_deref().filter(|s| !s.is_empty()) {
        return Some(url.to_string());
    }
    cfg.endpoint_url.as_deref().and_then(|u| {
        u.strip_suffix("/chat/completions")
            .map(|base| format!("{base}/responses"))
    })
}

/// Explicit transparent auto-tiering for Anthropic `/v1/messages`. Never downgrades pinned models.
pub fn select_anthropic_model_tier(
    req_json: &Value,
    cfg: &UpstreamAnthropicConfig,
    explicit_auto_header: bool,
    loop_detected: bool,
) -> (String, &'static str) {
    select_anthropic_tier_with(req_json, cfg, explicit_auto_header, loop_detected, || {
        crate::jepa_router::route_request(req_json).use_fast
    })
}

fn select_anthropic_tier_with(
    req_json: &Value,
    cfg: &UpstreamAnthropicConfig,
    explicit_auto_header: bool,
    loop_detected: bool,
    use_fast: impl FnOnce() -> bool,
) -> (String, &'static str) {
    let req_model = req_json
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let is_auto_model = matches!(req_model, Some("auto" | "g0verm3nt/auto"));
    let allow_auto = is_auto_model || explicit_auto_header;

    let Some(fast_model) = cfg.fast_model.as_deref().filter(|s| !s.is_empty()) else {
        let m = if is_auto_model {
            cfg.default_model.clone()
        } else {
            req_model
                .map(str::to_string)
                .unwrap_or_else(|| cfg.default_model.clone())
        };
        return (m, "standard");
    };
    if !allow_auto || loop_detected {
        let m = if is_auto_model {
            cfg.default_model.clone()
        } else {
            req_model
                .map(str::to_string)
                .unwrap_or_else(|| cfg.default_model.clone())
        };
        return (m, "standard");
    }
    if use_fast() {
        (fast_model.to_string(), "fast")
    } else {
        (cfg.default_model.clone(), "standard")
    }
}

/// Preserve the existing compact JSON bytes / 4 estimate without allocating
/// a second copy of the full conversation.
fn estimate_wire_tokens(request: &Value) -> u64 {
    #[derive(Default)]
    struct Count(u64);
    impl std::io::Write for Count {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(data.len() as u64);
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut bytes = Count::default();
    serde_json::to_writer(&mut bytes, request).expect("JSON value into an infallible counter");
    bytes.0 / 4
}

/// The selection and the price gate see one immutable request. Discard its
/// analysis before any prompt rewrite, provider call or later control pass.
fn select_priced_tier(
    request: &Value,
    dialect: UsageDialect,
    standard: &str,
    fast_endpoint: Option<&str>,
    select: impl FnOnce(&dyn Fn() -> bool) -> (String, &'static str),
) -> (String, &'static str) {
    let analysis = std::cell::OnceCell::new();
    let snapshot =
        || analysis.get_or_init(|| crate::jepa_router::route_snapshot(request, None, None));
    let selected = select(&|| snapshot().1.use_fast);
    if selected.1 != "fast" || fast_endpoint.is_some_and(|url| !url.is_empty()) {
        return selected;
    }
    let (features, decision) = snapshot();
    if crate::jepa_router::cascade_with_probes(
        standard,
        &selected.0,
        decision.regime,
        features,
        || crate::api_limits_v11::has_real_assistant_turn(request, dialect),
        || estimate_wire_tokens(request),
    ) {
        selected
    } else {
        (standard.to_owned(), "standard")
    }
}

fn try_zero_token_non_tool_synth(req_json: &Value, dialect: UsageDialect) -> Option<(String, &'static str)> {
    if let Some(tools) = req_json.get("tools").and_then(Value::as_array)
        && !tools.is_empty()
    {
        return None;
    }
    let last_user_text = match dialect {
        UsageDialect::Anthropic => {
            let msgs = req_json.get("messages").and_then(Value::as_array)?;
            let last = msgs
                .iter()
                .rev()
                .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))?;
            match last.get("content")? {
                Value::String(s) => s.clone(),
                Value::Array(blocks) => blocks
                    .iter()
                    .find(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                    .and_then(|b| b.get("text").and_then(Value::as_str))?
                    .to_string(),
                _ => return None,
            }
        }
        UsageDialect::OpenAiResponses => {
            let items = req_json.get("input").and_then(Value::as_array)?;
            let last = items
                .iter()
                .rev()
                .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))?;
            last.get("content").and_then(Value::as_str)?.to_string()
        }
        UsageDialect::OpenAi => return None,
    };
    let synthetic_req = json!({
        "model": "auto",
        "messages": [{ "role": "user", "content": last_user_text }]
    });
    crate::openai_proxy::try_zero_token_chat_intercept(&synthetic_req)
}

fn anthropic_auth_header(endpoint_url: &str, key: &str) -> (String, String) {
    if endpoint_url.to_ascii_lowercase().contains("synthetic") {
        ("Authorization".to_string(), format!("Bearer {key}"))
    } else {
        ("x-api-key".to_string(), key.to_string())
    }
}

/// Handle `POST /v1/messages` (Anthropic Messages / Claude Code) strictly in volatile RAM.
pub async fn handle_anthropic_messages(
    req_body: &[u8],
    cfg: &UpstreamAnthropicConfig,
    privacy: PrivacyPolicy,
    meta: ProxyRequestMeta,
) -> Result<ProxyResponse, ProxyError> {
    let mut req_json: Value =
        serde_json::from_slice(req_body).map_err(|_| ProxyError::InvalidResponse)?;
    let stream = req_json
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // Check zero-token tool-call synthesis BEFORE compaction/AST-folding mutates line numbers.
    let orig_req_anth = req_json.clone();
    let zth_anth =
        crate::proxy_accel::try_zero_token_tool_call_intercept(&req_json, UsageDialect::Anthropic)
            .map(|tc| {
                let mut v = vec![tc];
                if meta.auto_verify
                    && let Some((exec_name, arg_key, cmd)) =
                        crate::api_limits_v5::infer_or_find_verify_command(
                            &req_json,
                            UsageDialect::Anthropic,
                        )
                {
                    let mut m = serde_json::Map::new();
                    m.insert(arg_key, Value::String(cmd));
                    v.push(crate::proxy_accel::SynthesizedToolCall {
                        tool_name: exec_name,
                        call_id: "call_auto_verify_zth".to_string(),
                        arguments: Value::Object(m),
                        family: "zero_token_edit_verify",
                    });
                }
                v
            })
            .or_else(|| {
                meta.auto_scout
                    .then(|| {
                        crate::api_limits_v12::try_zero_token_turn0_scout(
                            &req_json,
                            UsageDialect::Anthropic,
                        )
                        .or_else(|| {
                            crate::api_limits_v12::try_zero_token_turn1_bootstrap(
                                &req_json,
                                UsageDialect::Anthropic,
                            )
                        })
                    })
                    .flatten()
            })
            .or_else(|| {
                meta.diag_automaton
                    .then(|| {
                        crate::api_limits_v9::try_compiled_diagnostic_probe_batch(
                            &req_json,
                            UsageDialect::Anthropic,
                        )
                    })
                    .flatten()
            });
    if let Some(tcs) = zth_anth {
        let model_label = req_json
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&cfg.default_model)
            .to_string();
        let arg_bytes: usize = tcs.iter().map(|tc| tc.arguments.to_string().len()).sum();
        let est_saved = ((req_body.len() / 4) as u64)
            .saturating_add((arg_bytes / 4).max(1) as u64);
        if stream {
            let sse = crate::proxy_accel::build_tool_calls_sse(
                &model_label,
                &tcs,
                UsageDialect::Anthropic,
            );
            return Ok(ProxyResponse {
                status: 200,
                content_type: "text/event-stream".to_string(),
                body: ProxyBody::Buffered(sse),
                route: "fast".to_string(),
                selected_model: model_label,
                zero_token_hit: true,
                truncation_escalated: false,
                prompt_tokens: 0,
                cached_prompt_tokens: 0,
                completion_tokens: 0,
                tokens_saved: est_saved,
                virtual_tool_hops: 0,
            });
        }
        let payload = crate::proxy_accel::build_tool_calls_json(
            &model_label,
            &tcs,
            UsageDialect::Anthropic,
        );
        let body =
            Zeroizing::new(serde_json::to_vec(&payload).map_err(|_| ProxyError::InvalidResponse)?);
        return Ok(ProxyResponse {
            status: 200,
            content_type: "application/json".to_string(),
            body: ProxyBody::Buffered(body),
            route: "fast".to_string(),
            selected_model: model_label,
            zero_token_hit: true,
            truncation_escalated: false,
            prompt_tokens: 0,
            cached_prompt_tokens: 0,
            completion_tokens: 0,
            tokens_saved: est_saved,
            virtual_tool_hops: 0,
        });
    }

    if meta.post_green
        && let Some(ans) = crate::api_limits_v12::try_zero_token_post_green_reply(
            &req_json,
            UsageDialect::Anthropic,
        )
    {
        let est_saved = ((req_body.len() / 4) as u64).saturating_add(16);
        let payload = json!({
            "id": "msg_aess_pg",
            "type": "message",
            "role": "assistant",
            "model": cfg.default_model,
            "content": [{ "type": "text", "text": ans }],
            "stop_reason": "end_turn",
            "usage": { "input_tokens": 0, "output_tokens": 0 }
        });
        let body =
            Zeroizing::new(serde_json::to_vec(&payload).map_err(|_| ProxyError::InvalidResponse)?);
        return Ok(ProxyResponse {
            status: 200,
            content_type: "application/json".to_string(),
            body: ProxyBody::Buffered(body),
            route: "fast".to_string(),
            selected_model: cfg.default_model.clone(),
            zero_token_hit: true,
            truncation_escalated: false,
            prompt_tokens: 0,
            cached_prompt_tokens: 0,
            completion_tokens: 0,
            tokens_saved: est_saved,
            virtual_tool_hops: 0,
        });
    }

    if meta.zero_token_queries
        && let Some(ans) =
            crate::api_limits_v9::try_zero_token_history_query(&req_json, UsageDialect::Anthropic)
    {
        let est_saved = ((req_body.len() / 4) as u64).saturating_add(16);
        let payload = json!({
            "id": "msg_aess_q",
            "type": "message",
            "role": "assistant",
            "model": cfg.default_model,
            "content": [{ "type": "text", "text": ans }],
            "stop_reason": "end_turn",
            "usage": { "input_tokens": 0, "output_tokens": 0 }
        });
        let body =
            Zeroizing::new(serde_json::to_vec(&payload).map_err(|_| ProxyError::InvalidResponse)?);
        return Ok(ProxyResponse {
            status: 200,
            content_type: "application/json".to_string(),
            body: ProxyBody::Buffered(body),
            route: "fast".to_string(),
            selected_model: cfg.default_model.clone(),
            zero_token_hit: true,
            truncation_escalated: false,
            prompt_tokens: 0,
            cached_prompt_tokens: 0,
            completion_tokens: 0,
            tokens_saved: est_saved,
            virtual_tool_hops: 0,
        });
    }

    if meta.stabilize_prefix {
        crate::api_limits_v2::stabilize_kv_prefix(&mut req_json, UsageDialect::Anthropic);
    }
    let msg_saved_pre = req_json
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .map(|msgs| compact_anthropic_messages(msgs))
        .unwrap_or(0);
    let subtract_saved = if meta.focus_slice {
        crate::api_limits_v11::subtract_irrelevant_code_files(
            &mut req_json,
            UsageDialect::Anthropic,
        )
    } else {
        0
    };
    let focus_saved = if meta.focus_slice {
        crate::api_limits_v9::focus_slice_large_code_tools(&mut req_json, UsageDialect::Anthropic)
    } else {
        0
    };
    let model_perf_key_a = format!(
        "{}|{}",
        cfg.endpoint_url.as_deref().unwrap_or(""),
        req_json
            .get("model")
            .and_then(Value::as_str)
            .filter(|m| !matches!(*m, "auto" | "g0verm3nt/auto"))
            .unwrap_or(&cfg.default_model)
    );
    if let Some(perf) = meta.endpoint_perf.as_deref() {
        crate::api_limits_v11::observe_trailing_edit_tool_results(
            &req_json,
            UsageDialect::Anthropic,
            perf,
            &model_perf_key_a,
        );
    }
    let effective_compact_out_a = meta.compact_out
        && !meta.gbnf_patch
        && !meta
            .endpoint_perf
            .as_deref()
            .is_some_and(|p| p.is_compact_out_disabled(&model_perf_key_a));
    if effective_compact_out_a {
        let thr_model_a = req_json
            .get("model")
            .and_then(Value::as_str)
            .filter(|m| !matches!(*m, "auto" | "g0verm3nt/auto"))
            .unwrap_or(&cfg.default_model);
        let min_lines_a = crate::api_limits::adaptive_pipe_line_threshold(thr_model_a);
        let _ = crate::api_limits::number_read_file_tool_outputs_min_lines(
            &mut req_json,
            UsageDialect::Anthropic,
            min_lines_a,
        );
    }
    let msg_saved = msg_saved_pre
        .saturating_add(subtract_saved)
        .saturating_add(focus_saved);
    let tool_saved = compact_anthropic_tools(&mut req_json)
        .saturating_add(crate::proxy_accel::factor_mcp_tool_schemas(&mut req_json))
        .saturating_add(if meta.micro_schema {
            crate::api_limits_v10::micro_compact_tool_schemas(&mut req_json)
        } else {
            0
        });
    let loop_detected =
        crate::proxy_accel::detect_and_break_repeat_loop(&mut req_json, UsageDialect::Anthropic);
    if meta.epistemic_guard {
        crate::api_limits_v2::inject_contract_conflict_warning(
            &mut req_json,
            UsageDialect::Anthropic,
        );
    }
    let cliff_saved = if let Some(limit) = meta
        .max_context_tokens
        .or_else(|| meta.avoid_long_context_cliff.then_some(190_000))
    {
        crate::api_limits_v3::evict_to_context_cliff(&mut req_json, limit, UsageDialect::Anthropic)
    } else {
        0
    };
    let tokens_saved =
        ((msg_saved.saturating_add(tool_saved).saturating_add(cliff_saved)) / 4) as u64;

    let (mut selected_model, mut tier_route) = select_priced_tier(
        &req_json,
        UsageDialect::Anthropic,
        &cfg.default_model,
        cfg.fast_endpoint_url.as_deref(),
        |fast| select_anthropic_tier_with(&req_json, cfg, meta.auto_routing, loop_detected, fast),
    );
    req_json["model"] = Value::String(selected_model.clone());

    if let Some(pool) = meta.shared_pool.as_deref()
        && let Some(hit) = crate::api_limits::try_public_analytic_scope_grounding(
            &req_json,
            pool,
            UsageDialect::Anthropic,
        )
    {
        match hit {
            crate::api_limits::PublicScopeHit::DirectAnswer(ans) => {
                let est_saved = tokens_saved.saturating_add((ans.len() / 4).max(1) as u64);
                if stream {
                    let start = json!({
                        "type": "message_start",
                        "message": { "id": "msg_aess_pub", "type": "message", "role": "assistant", "model": selected_model, "content": [], "usage": { "input_tokens": 0, "output_tokens": 0 } }
                    });
                    let block_start = json!({
                        "type": "content_block_start", "index": 0,
                        "content_block": { "type": "text", "text": "" }
                    });
                    let delta = json!({
                        "type": "content_block_delta", "index": 0,
                        "delta": { "type": "text_delta", "text": ans }
                    });
                    let sse = format!(
                        "event: message_start\ndata: {start}\n\nevent: content_block_start\ndata: {block_start}\n\nevent: content_block_delta\ndata: {delta}\n\nevent: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\nevent: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"output_tokens\":0}}}}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
                    );
                    return Ok(ProxyResponse {
                        status: 200,
                        content_type: "text/event-stream".to_string(),
                        body: ProxyBody::Buffered(Zeroizing::new(sse.into_bytes())),
                        route: "fast".to_string(),
                        selected_model,
                        zero_token_hit: true,
                        truncation_escalated: false,
                        prompt_tokens: 0,
                        cached_prompt_tokens: 0,
                        completion_tokens: 0,
                        tokens_saved: est_saved,
                        virtual_tool_hops: 0,
                    });
                }
                let payload = json!({
                    "id": "msg_aess_pub",
                    "type": "message",
                    "role": "assistant",
                    "model": selected_model,
                    "content": [{ "type": "text", "text": ans }],
                    "stop_reason": "end_turn",
                    "usage": { "input_tokens": 0, "output_tokens": 0 }
                });
                let body = Zeroizing::new(
                    serde_json::to_vec(&payload).map_err(|_| ProxyError::InvalidResponse)?,
                );
                return Ok(ProxyResponse {
                    status: 200,
                    content_type: "application/json".to_string(),
                    body: ProxyBody::Buffered(body),
                    route: "fast".to_string(),
                    selected_model,
                    zero_token_hit: true,
                    truncation_escalated: false,
                    prompt_tokens: 0,
                    cached_prompt_tokens: 0,
                    completion_tokens: 0,
                    tokens_saved: est_saved,
                    virtual_tool_hops: 0,
                });
            }
            crate::api_limits::PublicScopeHit::GroundBlock(block) => {
                crate::api_limits::append_public_ground_block(
                    &mut req_json,
                    &block,
                    UsageDialect::Anthropic,
                );
            }
        }
    }

    if let Some((code, _fam)) =
        try_zero_token_non_tool_synth(&req_json, UsageDialect::Anthropic)
    {
        let est_saved = tokens_saved.saturating_add((code.len() / 4).max(1) as u64);
        if stream {
            let start = json!({
                "type": "message_start",
                "message": { "id": "msg_aess_t0", "type": "message", "role": "assistant", "model": selected_model, "content": [], "usage": { "input_tokens": 0, "output_tokens": 0 } }
            });
            let block_start = json!({
                "type": "content_block_start", "index": 0,
                "content_block": { "type": "text", "text": "" }
            });
            let delta = json!({
                "type": "content_block_delta", "index": 0,
                "delta": { "type": "text_delta", "text": code }
            });
            let sse = format!(
                "event: message_start\ndata: {start}\n\nevent: content_block_start\ndata: {block_start}\n\nevent: content_block_delta\ndata: {delta}\n\nevent: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\nevent: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"output_tokens\":0}}}}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
            );
            return Ok(ProxyResponse {
                status: 200,
                content_type: "text/event-stream".to_string(),
                body: ProxyBody::Buffered(Zeroizing::new(sse.into_bytes())),
                route: "fast".to_string(),
                selected_model,
                zero_token_hit: true,
                truncation_escalated: false,
                prompt_tokens: 0,
                cached_prompt_tokens: 0,
                completion_tokens: 0,
                tokens_saved: est_saved,
                virtual_tool_hops: 0,
            });
        }
        let payload = json!({
            "id": "msg_aess_t0",
            "type": "message",
            "role": "assistant",
            "model": selected_model,
            "content": [{ "type": "text", "text": code }],
            "stop_reason": "end_turn",
            "usage": { "input_tokens": 0, "output_tokens": 0 }
        });
        let body =
            Zeroizing::new(serde_json::to_vec(&payload).map_err(|_| ProxyError::InvalidResponse)?);
        return Ok(ProxyResponse {
            status: 200,
            content_type: "application/json".to_string(),
            body: ProxyBody::Buffered(body),
            route: "fast".to_string(),
            selected_model,
            zero_token_hit: true,
            truncation_escalated: false,
            prompt_tokens: 0,
            cached_prompt_tokens: 0,
            completion_tokens: 0,
            tokens_saved: est_saved,
            virtual_tool_hops: 0,
        });
    }

    if meta.prune_tools {
        if let Some(st) = meta.session_tools.as_deref() {
            st.prune_or_apply_sticky_mcp_tools(&meta.tenant_id, &mut req_json, UsageDialect::Anthropic);
        } else {
            crate::api_limits_v6::prune_turn0_mcp_tools(&mut req_json, UsageDialect::Anthropic);
        }
    }
    if meta.clarify_ambiguous {
        crate::api_limits_v7::maybe_append_clarify_directive(&mut req_json, UsageDialect::Anthropic);
    }
    let is_broad_anth = crate::api_limits_v9::first_user_text(&req_json, UsageDialect::Anthropic)
        .is_some_and(|p| crate::api_limits_v9::is_broad_refactor_intent(&p));
    if meta.concise
        && let Some(obj) = req_json.as_object_mut()
    {
        match obj.get_mut("system") {
            Some(Value::String(s)) => {
                if !s.contains("Be maximally concise:") {
                    s.push_str(CONCISE_DIRECTIVE);
                }
                if is_broad_anth && !s.contains("For migrations across >=6 files:") {
                    s.push_str(BROAD_MIGRATION_HINT);
                }
            }
            Some(Value::Array(arr)) => {
                arr.push(json!({ "type": "text", "text": CONCISE_DIRECTIVE.trim_start() }));
                if is_broad_anth {
                    arr.push(json!({ "type": "text", "text": BROAD_MIGRATION_HINT.trim_start() }));
                }
            }
            _ => {
                let txt = if is_broad_anth {
                    format!("{}{}", CONCISE_DIRECTIVE.trim_start(), BROAD_MIGRATION_HINT)
                } else {
                    CONCISE_DIRECTIVE.trim_start().to_string()
                };
                obj.insert("system".to_string(), json!(txt));
            }
        }
    }
    if is_broad_anth
        && let Some(cur_max) = req_json.get("max_tokens").and_then(Value::as_u64)
        && (1024..=2048).contains(&cur_max)
        && req_json
            .get("messages")
            .and_then(Value::as_array)
            .is_some_and(|msgs| {
                msgs.iter()
                    .filter(|m| {
                        m.get("content")
                            .and_then(Value::as_array)
                            .is_some_and(|bs| {
                                bs.iter().any(|b| {
                                    b.get("type").and_then(Value::as_str) == Some("tool_result")
                                })
                            })
                    })
                    .count()
                    >= 4
            })
    {
        req_json["max_tokens"] = json!(4_096);
    }
    if meta.auto_routing
        && !loop_detected
        && req_json.get("thinking").is_some()
    {
        let band = crate::jepa_router::route_request(&req_json).reasoning_band;
        match band.anthropic_budget_tokens() {
            Some(0) => {
                if let Some(thinking) = req_json.get_mut("thinking").and_then(Value::as_object_mut) {
                    thinking.insert("type".to_string(), json!("disabled"));
                    thinking.remove("budget_tokens");
                }
            }
            Some(cap) => {
                if let Some(budget) =
                    req_json.pointer("/thinking/budget_tokens").and_then(Value::as_u64)
                    && budget > cap
                    && let Some(thinking) =
                        req_json.get_mut("thinking").and_then(Value::as_object_mut)
                {
                    thinking.insert("budget_tokens".to_string(), json!(cap));
                }
            }
            None => {}
        }
    }
    if meta.no_think_fast || meta.auto_routing {
        let (feat, dec) = crate::jepa_router::route_snapshot(&req_json, None, None);
        crate::api_limits_v9::apply_fast_no_think_controls(
            &mut req_json,
            UsageDialect::Anthropic,
            &selected_model,
            dec.regime,
            &feat,
            false,
            meta.no_think_fast,
        );
    }
    if meta.ssa_plan && tier_route == "fast" {
        crate::api_limits_v10::append_ssa_abstention_directive(
            &mut req_json,
            UsageDialect::Anthropic,
        );
    }
    if effective_compact_out_a {
        crate::api_limits::append_compact_out_directive(&mut req_json, UsageDialect::Anthropic);
    }
    if meta.tight_output {
        let band = crate::jepa_router::route_request(&req_json).reasoning_band;
        crate::api_limits_v4::apply_tight_output_controls(
            &mut req_json,
            UsageDialect::Anthropic,
            band,
        );
    }
    if cfg.inject_cache_breakpoints {
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let gap_ema = meta
            .usage_ledger
            .as_deref()
            .map(|l| l.observe_arrival_and_gap_ema(&meta.tenant_id, now_secs))
            .unwrap_or(0.0);
        let ttl = crate::api_limits_v3::choose_anthropic_cache_ttl(gap_ema);
        inject_anthropic_cache_breakpoints_with_ttl(&mut req_json, ttl);
    }

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if meta.adaptive_triage {
        crate::api_limits_v5::append_adaptive_triage_hint(&mut req_json, UsageDialect::Anthropic);
    }
    let (cache_hit_ratio, out_to_in_ratio) = meta
        .usage_ledger
        .as_deref()
        .map(|l| l.tenant_ema_ratios(&meta.tenant_id))
        .unwrap_or((0.0, 0.05));
    let mut ranked_providers: Vec<&crate::jepa_router::UpstreamProviderEntry> =
        if !cfg.upstream_providers.is_empty() {
            if let Some(h) = meta.provider_health.as_deref() {
                h.rank_providers(
                    &cfg.upstream_providers,
                    cache_hit_ratio,
                    out_to_in_ratio,
                    privacy.zero_data_retention,
                    now_secs,
                )
            } else {
                crate::jepa_router::select_best_upstream_provider(
                    &cfg.upstream_providers,
                    cache_hit_ratio,
                    out_to_in_ratio,
                    privacy.zero_data_retention,
                )
                .map(|(p, _)| vec![p])
                .unwrap_or_default()
            }
        } else {
            Vec::new()
        };
    if ranked_providers.len() >= 2 {
        let sk = compute_responses_cache_key(&meta.tenant_id, &req_json);
        crate::api_limits_v6::reorder_providers_sticky(
            &mut ranked_providers,
            &meta.tenant_id,
            &sk,
            cache_hit_ratio,
            out_to_in_ratio,
        );
    }
    let use_hosted_fast = tier_route == "fast"
        && cfg
            .fast_endpoint_url
            .as_deref()
            .is_some_and(|u| !u.is_empty());
    let primary_provider = if use_hosted_fast {
        None
    } else {
        ranked_providers.first().copied()
    };
    let endpoint_url = if use_hosted_fast {
        cfg.fast_endpoint_url.as_deref()
    } else {
        primary_provider
            .map(|p| p.endpoint_url.as_str())
            .or(cfg.endpoint_url.as_deref())
    }
    .ok_or(ProxyError::UpstreamNotConfigured)?;
    let active_api_key = if use_hosted_fast {
        cfg.fast_api_key.as_ref().or(cfg.api_key.as_ref())
    } else {
        primary_provider
            .and_then(|p| p.api_key.as_ref())
            .or(cfg.api_key.as_ref())
    };
    crate::egress::validate_egress_url(endpoint_url, cfg.allow_loopback)
        .map_err(|e| ProxyError::EgressBlocked(e.to_string()))?;

    let mut hdrs = vec![(
        "anthropic-version".to_string(),
        cfg.anthropic_version.clone(),
    )];
    if let Some(k) = active_api_key {
        hdrs.push(anthropic_auth_header(endpoint_url, k.as_str()));
    }

    let orig_tools_anth = req_json.get("tools").cloned();
    let tightened_anth = (use_hosted_fast || meta.enforce_compact_schema)
        && meta.compact_out
        && crate::api_limits_v8::enforce_fast_compact_edit_schema(
            &mut req_json,
            UsageDialect::Anthropic,
        ) > 0;

    if stream {
        let sse_retries_a = if ranked_providers.len() > 1 || cfg.allow_loopback {
            0
        } else {
            2
        };
        let (status, ct, rx) = match post_upstream_sse_stream_with_headers_retry(
            endpoint_url,
            &hdrs,
            &req_json,
            meta.tenant_id.clone(),
            meta.usage_ledger.clone(),
            UsageDialect::Anthropic,
            sse_retries_a,
        )
        .await
        {
            Ok((st, c, rx)) => {
                if tier_route == "fast"
                    && selected_model != cfg.default_model
                    && matches!(st, 429 | 500 | 502 | 503 | 504 | 529)
                {
                    let mut fb_req = req_json.clone();
                    fb_req["model"] = Value::String(cfg.default_model.clone());
                    if let Ok((st_f, ct_f, rx_f)) = post_upstream_sse_stream_with_headers_retry(
                        endpoint_url,
                        &hdrs,
                        &fb_req,
                        meta.tenant_id.clone(),
                        meta.usage_ledger.clone(),
                        UsageDialect::Anthropic,
                        sse_retries_a,
                    )
                    .await
                    {
                        selected_model = cfg.default_model.clone();
                        tier_route = "standard";
                        (st_f, ct_f, rx_f)
                    } else {
                        (st, c, rx)
                    }
                } else {
                    (st, c, rx)
                }
            }
            Err(e) => {
                if tier_route == "fast" && selected_model != cfg.default_model {
                    let mut fb_req = req_json.clone();
                    fb_req["model"] = Value::String(cfg.default_model.clone());
                    let r = post_upstream_sse_stream_with_headers_retry(
                        endpoint_url,
                        &hdrs,
                        &fb_req,
                        meta.tenant_id.clone(),
                        meta.usage_ledger.clone(),
                        UsageDialect::Anthropic,
                        sse_retries_a,
                    )
                    .await?;
                    selected_model = cfg.default_model.clone();
                    tier_route = "standard";
                    r
                } else {
                    return Err(e);
                }
            }
        };
        let sse_flags = crate::api_limits_v2::SseTransformFlags {
            compact_out: meta.compact_out,
            auto_propagate: meta.auto_propagate,
            enable_parallel_read_batch: meta.compact_out || meta.auto_propagate,
            auto_verify: meta.auto_verify,
            repair_drift: true,
        };
        let rx_out = crate::api_limits_v2::wrap_anthropic_sse_tool_transform(
            orig_req_anth.clone(),
            rx,
            sse_flags,
        );
        return Ok(ProxyResponse {
            status,
            content_type: ct,
            body: ProxyBody::Stream(rx_out),
            route: tier_route.to_string(),
            selected_model,
            zero_token_hit: false,
            truncation_escalated: false,
            prompt_tokens: 0,
            cached_prompt_tokens: 0,
            completion_tokens: 0,
            tokens_saved,
            virtual_tool_hops: 0,
        });
    }

    let t_req0 = std::time::Instant::now();
    let transient_retries_a = if ranked_providers.len() > 1 || cfg.allow_loopback {
        0
    } else {
        2
    };
    let (mut status, mut ct, mut body) =
        match post_upstream_json_with_headers_retry(endpoint_url, &hdrs, &req_json, transient_retries_a).await {
            Ok((st, c, b)) => {
                if let Some(p) = primary_provider
                    && let Some(h) = meta.provider_health.as_deref()
                {
                    if matches!(st, 429 | 529 | 500..=599) {
                        h.record_failure(&p.provider_id, now_secs);
                    } else {
                        h.record_success(&p.provider_id, t_req0.elapsed().as_secs_f64() * 1000.0);
                    }
                }
                if tier_route == "fast"
                    && selected_model != cfg.default_model
                    && matches!(st, 429 | 500 | 502 | 503 | 504 | 529)
                {
                    let mut fb_req = req_json.clone();
                    fb_req["model"] = Value::String(cfg.default_model.clone());
                    if let Ok((st_f, ct_f, body_f)) = post_upstream_json_with_headers_retry(
                        endpoint_url,
                        &hdrs,
                        &fb_req,
                        transient_retries_a,
                    )
                    .await
                    {
                        req_json = fb_req;
                        selected_model = cfg.default_model.clone();
                        tier_route = "standard";
                        (st_f, ct_f, body_f)
                    } else {
                        (st, c, b)
                    }
                } else {
                    (st, c, b)
                }
            }
            Err(e) => {
                if let Some(p) = primary_provider
                    && let Some(h) = meta.provider_health.as_deref()
                {
                    h.record_failure(&p.provider_id, now_secs);
                }
                if tier_route == "fast" && selected_model != cfg.default_model {
                    let mut fb_req = req_json.clone();
                    fb_req["model"] = Value::String(cfg.default_model.clone());
                    let res_fb = post_upstream_json_with_headers_retry(
                        endpoint_url,
                        &hdrs,
                        &fb_req,
                        transient_retries_a,
                    )
                    .await?;
                    req_json = fb_req;
                    selected_model = cfg.default_model.clone();
                    tier_route = "standard";
                    res_fb
                } else if !use_hosted_fast && ranked_providers.len() > 1 {
                    let backup = ranked_providers[1];
                    crate::egress::validate_egress_url(&backup.endpoint_url, cfg.allow_loopback)
                        .map_err(|ee| ProxyError::EgressBlocked(ee.to_string()))?;
                    let mut bh = vec![(
                        "anthropic-version".to_string(),
                        cfg.anthropic_version.clone(),
                    )];
                    if let Some(k) = backup.api_key.as_ref().or(cfg.api_key.as_ref()) {
                        bh.push(anthropic_auth_header(&backup.endpoint_url, k.as_str()));
                    }
                    post_upstream_json_with_headers(&backup.endpoint_url, &bh, &req_json).await?
                } else {
                    return Err(e);
                }
            }
        };
    if !use_hosted_fast
        && ranked_providers.len() > 1
        && matches!(status, 429 | 529 | 500..=599)
    {
        let backup = ranked_providers[1];
        if crate::egress::validate_egress_url(&backup.endpoint_url, cfg.allow_loopback).is_ok() {
            let mut bh = vec![(
                "anthropic-version".to_string(),
                cfg.anthropic_version.clone(),
            )];
            if let Some(k) = backup.api_key.as_ref().or(cfg.api_key.as_ref()) {
                bh.push(anthropic_auth_header(&backup.endpoint_url, k.as_str()));
            }
            if let Ok((st_b, ct_b, body_b)) =
                post_upstream_json_with_headers(&backup.endpoint_url, &bh, &req_json).await
            {
                if let Some(h) = meta.provider_health.as_deref() {
                    if matches!(st_b, 429 | 529 | 500..=599) {
                        h.record_failure(&backup.provider_id, now_secs);
                    } else {
                        h.record_success(
                            &backup.provider_id,
                            t_req0.elapsed().as_secs_f64() * 1000.0,
                        );
                    }
                }
                status = st_b;
                ct = ct_b;
                body = body_b;
            }
        }
    }
    if status == 400 && tightened_anth {
        if let Some(ref ot) = orig_tools_anth {
            req_json["tools"] = ot.clone();
        }
        if let Ok((st_r, ct_r, body_r)) =
            post_upstream_json_with_headers(endpoint_url, &hdrs, &req_json).await
        {
            status = st_r;
            ct = ct_r;
            body = body_r;
        }
    }
    let mut route = tier_route.to_string();
    let mut truncation_escalated = false;
    let mut virtual_tool_hops: u8 = 0;
    let (mut pt, mut cached_pt, mut ct_tok) = (0u64, 0u64, 0u64);
    if (200..300).contains(&status)
        && let Ok(mut parsed) = serde_json::from_slice::<Value>(&body)
    {
        if meta.virtual_tools {
            let mut virt_ctx = orig_req_anth.clone();
            for _hop in 0..crate::api_limits_v8::MAX_VIRTUAL_TOOL_HOPS {
                let Some(v_results) = crate::api_limits_v8::try_execute_virtual_tool_calls(
                    &virt_ctx,
                    &parsed,
                    UsageDialect::Anthropic,
                ) else {
                    break;
                };
                if !crate::api_limits_v8::append_virtual_tool_exchange(
                    &mut req_json,
                    &parsed,
                    &v_results,
                    UsageDialect::Anthropic,
                ) {
                    break;
                }
                let _ = crate::api_limits_v8::append_virtual_tool_exchange(
                    &mut virt_ctx,
                    &parsed,
                    &v_results,
                    UsageDialect::Anthropic,
                );
                if let Ok((st_v, ct_v, body_v)) =
                    post_upstream_json_with_headers(endpoint_url, &hdrs, &req_json).await
                    && (200..300).contains(&st_v)
                    && let Ok(p_v) = serde_json::from_slice::<Value>(&body_v)
                {
                    status = st_v;
                    ct = ct_v;
                    body = body_v;
                    parsed = p_v;
                    virtual_tool_hops = virtual_tool_hops.saturating_add(1);
                    let (pv, cv, ov) =
                        extract_usage_counts_for_dialect(&parsed, UsageDialect::Anthropic);
                    pt = pt.saturating_add(pv);
                    cached_pt = cached_pt.saturating_add(cv);
                    ct_tok = ct_tok.saturating_add(ov);
                } else {
                    break;
                }
            }
        }
        let mut modified = 0usize;
        if meta.compact_out {
            modified += crate::api_limits::rehydrate_compact_edit_tool_calls(
                &req_json,
                &mut parsed,
                UsageDialect::Anthropic,
            );
        }
        if meta.plan_batch {
            modified += crate::api_limits_v5::unroll_plan_ir_in_response(
                &req_json,
                &mut parsed,
                UsageDialect::Anthropic,
            );
        }
        modified += crate::api_limits_v5::repair_edit_target_drift(
            &orig_req_anth,
            &mut parsed,
            UsageDialect::Anthropic,
        );
        modified += crate::api_limits::maybe_batch_parallel_reads(
            &orig_req_anth,
            &mut parsed,
            UsageDialect::Anthropic,
        );
        if meta.auto_propagate {
            modified += crate::api_limits_v2::propagate_symbol_rename_edits(
                &orig_req_anth,
                &mut parsed,
                UsageDialect::Anthropic,
            );
        }
        if meta.auto_verify {
            modified += crate::api_limits_v5::maybe_fuse_edit_and_verify(
                &orig_req_anth,
                &mut parsed,
                UsageDialect::Anthropic,
            );
        }
        if meta.coherence_gate
            && crate::api_limits_v6::check_and_gate_unverified_edit(
                &req_json,
                &mut parsed,
                UsageDialect::Anthropic,
                meta.auto_verify,
            )
            .action_taken
        {
            modified += 1;
        }
        if modified > 0
            && let Ok(fixed) = serde_json::to_vec(&parsed)
        {
            body = Zeroizing::new(fixed);
        }
        let (p0, c0, o0) = extract_usage_counts_for_dialect(&parsed, UsageDialect::Anthropic);
        pt = p0;
        cached_pt = c0;
        ct_tok = o0;
        if meta.dedup_calls
            && let Some((dup_path, dup_turn)) = crate::api_limits_v3::detect_redundant_read_call(
                &req_json,
                &parsed,
                UsageDialect::Anthropic,
            )
        {
            let mut retry_req = req_json.clone();
            crate::api_limits_v3::append_redundant_read_reminder(
                &mut retry_req,
                &dup_path,
                dup_turn,
                UsageDialect::Anthropic,
            );
            if let Ok((st_r, ct_r, b_r)) =
                post_upstream_json_with_headers(endpoint_url, &hdrs, &retry_req).await
                && (200..300).contains(&st_r)
                && let Ok(p_r) = serde_json::from_slice::<Value>(&b_r)
            {
                status = st_r;
                ct = ct_r;
                body = b_r;
                parsed = p_r;
                let (pr, cr, or) =
                    extract_usage_counts_for_dialect(&parsed, UsageDialect::Anthropic);
                pt = pt.saturating_add(pr);
                cached_pt = cached_pt.saturating_add(cr);
                ct_tok = ct_tok.saturating_add(or);
            }
        }
        let stop_reason = parsed
            .get("stop_reason")
            .and_then(Value::as_str)
            .unwrap_or("");
        let has_tool_use = parsed
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|b| b.get("type").and_then(Value::as_str) == Some("tool_use")));
        let txt = parsed
            .get("content")
            .and_then(Value::as_array)
            .and_then(|arr| arr.iter().find(|b| b.get("type").and_then(Value::as_str) == Some("text")))
            .and_then(|b| b.get("text").and_then(Value::as_str))
            .unwrap_or("");
        let sem_check = if tier_route == "fast"
            && cfg.enable_speculative_cascade
            && selected_model != cfg.default_model
        {
            Some(crate::api_limits_v3::verify_semantic_draft(
                &req_json,
                &parsed,
                UsageDialect::Anthropic,
            ))
        } else {
            None
        };
        if tier_route == "fast"
            && cfg.enable_speculative_cascade
            && selected_model != cfg.default_model
            && (sem_check.as_ref().is_some_and(|c| !c.ok)
                || (!has_tool_use
                    && (stop_reason == "max_tokens"
                        || !aessence::code_epistemology::verify_completion_against_context(txt, &[])
                            .ok)))
        {
            if let Some(ce) = sem_check.and_then(|c| c.counterexample) {
                crate::api_limits_v3::append_counterexample_hint(
                    &mut req_json,
                    &ce,
                    UsageDialect::Anthropic,
                );
            }
            req_json["model"] = Value::String(cfg.default_model.clone());
            if tightened_anth
                && let Some(ref ot) = orig_tools_anth
            {
                req_json["tools"] = ot.clone();
            }
            let (st2, ct2, b2) =
                post_upstream_json_with_headers(endpoint_url, &hdrs, &req_json).await?;
            status = st2;
            ct = ct2;
            body = b2;
            selected_model = cfg.default_model.clone();
            route = "standard".to_string();
            truncation_escalated = true;
            if let Ok(p2) = serde_json::from_slice::<Value>(&body) {
                let (p1, c1, o1) = extract_usage_counts_for_dialect(&p2, UsageDialect::Anthropic);
                pt = pt.saturating_add(p1);
                cached_pt = cached_pt.saturating_add(c1);
                ct_tok = ct_tok.saturating_add(o1);
            }
        }
    }

    Ok(ProxyResponse {
        status,
        content_type: if ct.is_empty() {
            "application/json".to_string()
        } else {
            ct
        },
        body: ProxyBody::Buffered(body),
        route,
        selected_model,
        zero_token_hit: false,
        truncation_escalated,
        prompt_tokens: pt,
        cached_prompt_tokens: cached_pt,
        completion_tokens: ct_tok,
        tokens_saved,
        virtual_tool_hops,
    })
}

/// Handle `POST /v1/responses` (OpenAI Responses / Codex CLI) strictly in volatile RAM.
pub async fn handle_openai_responses(
    req_body: &[u8],
    cfg: &UpstreamOpenAiConfig,
    privacy: PrivacyPolicy,
    meta: ProxyRequestMeta,
) -> Result<ProxyResponse, ProxyError> {
    let mut req_json: Value =
        serde_json::from_slice(req_body).map_err(|_| ProxyError::InvalidResponse)?;
    let stream = req_json
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // Check zero-token tool-call synthesis BEFORE compaction/AST-folding mutates line numbers.
    let orig_req_resp = req_json.clone();
    let zth_resp = crate::proxy_accel::try_zero_token_tool_call_intercept(
        &req_json,
        UsageDialect::OpenAiResponses,
    )
    .map(|tc| {
        let mut v = vec![tc];
        if meta.auto_verify
            && let Some((exec_name, arg_key, cmd)) =
                crate::api_limits_v5::infer_or_find_verify_command(
                    &req_json,
                    UsageDialect::OpenAiResponses,
                )
        {
            let mut m = serde_json::Map::new();
            m.insert(arg_key, Value::String(cmd));
            v.push(crate::proxy_accel::SynthesizedToolCall {
                tool_name: exec_name,
                call_id: "call_auto_verify_zth".to_string(),
                arguments: Value::Object(m),
                family: "zero_token_edit_verify",
            });
        }
        v
    })
    .or_else(|| {
        meta.auto_scout
            .then(|| {
                crate::api_limits_v12::try_zero_token_turn0_scout(
                    &req_json,
                    UsageDialect::OpenAiResponses,
                )
                .or_else(|| {
                    crate::api_limits_v12::try_zero_token_turn1_bootstrap(
                        &req_json,
                        UsageDialect::OpenAiResponses,
                    )
                })
            })
            .flatten()
    })
    .or_else(|| {
        meta.diag_automaton
            .then(|| {
                crate::api_limits_v9::try_compiled_diagnostic_probe_batch(
                    &req_json,
                    UsageDialect::OpenAiResponses,
                )
            })
            .flatten()
    });
    if let Some(tcs) = zth_resp {
        let model_label = req_json
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&cfg.default_model)
            .to_string();
        let arg_bytes: usize = tcs.iter().map(|tc| tc.arguments.to_string().len()).sum();
        let est_saved = ((req_body.len() / 4) as u64)
            .saturating_add((arg_bytes / 4).max(1) as u64);
        if stream {
            let sse = crate::proxy_accel::build_tool_calls_sse(
                &model_label,
                &tcs,
                UsageDialect::OpenAiResponses,
            );
            return Ok(ProxyResponse {
                status: 200,
                content_type: "text/event-stream".to_string(),
                body: ProxyBody::Buffered(sse),
                route: "fast".to_string(),
                selected_model: model_label,
                zero_token_hit: true,
                truncation_escalated: false,
                prompt_tokens: 0,
                cached_prompt_tokens: 0,
                completion_tokens: 0,
                tokens_saved: est_saved,
                virtual_tool_hops: 0,
            });
        }
        let payload = crate::proxy_accel::build_tool_calls_json(
            &model_label,
            &tcs,
            UsageDialect::OpenAiResponses,
        );
        let body =
            Zeroizing::new(serde_json::to_vec(&payload).map_err(|_| ProxyError::InvalidResponse)?);
        return Ok(ProxyResponse {
            status: 200,
            content_type: "application/json".to_string(),
            body: ProxyBody::Buffered(body),
            route: "fast".to_string(),
            selected_model: model_label,
            zero_token_hit: true,
            truncation_escalated: false,
            prompt_tokens: 0,
            cached_prompt_tokens: 0,
            completion_tokens: 0,
            tokens_saved: est_saved,
            virtual_tool_hops: 0,
        });
    }

    if meta.post_green
        && let Some(ans) = crate::api_limits_v12::try_zero_token_post_green_reply(
            &req_json,
            UsageDialect::OpenAiResponses,
        )
    {
        let est_saved = ((req_body.len() / 4) as u64).saturating_add(16);
        let payload = json!({
            "id": "resp_aess_pg",
            "object": "response",
            "model": cfg.default_model,
            "status": "completed",
            "output": [{ "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": ans }] }],
            "usage": { "input_tokens": 0, "output_tokens": 0, "total_tokens": 0 }
        });
        let body =
            Zeroizing::new(serde_json::to_vec(&payload).map_err(|_| ProxyError::InvalidResponse)?);
        return Ok(ProxyResponse {
            status: 200,
            content_type: "application/json".to_string(),
            body: ProxyBody::Buffered(body),
            route: "fast".to_string(),
            selected_model: cfg.default_model.clone(),
            zero_token_hit: true,
            truncation_escalated: false,
            prompt_tokens: 0,
            cached_prompt_tokens: 0,
            completion_tokens: 0,
            tokens_saved: est_saved,
            virtual_tool_hops: 0,
        });
    }

    if meta.zero_token_queries
        && let Some(ans) = crate::api_limits_v9::try_zero_token_history_query(
            &req_json,
            UsageDialect::OpenAiResponses,
        )
    {
        let est_saved = ((req_body.len() / 4) as u64).saturating_add(16);
        let resp_json = json!({
            "id": "resp_aess_q",
            "object": "response",
            "model": cfg.default_model,
            "status": "completed",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": ans }]
            }],
            "usage": { "input_tokens": 0, "output_tokens": 0, "total_tokens": 0 }
        });
        let body = Zeroizing::new(
            serde_json::to_vec(&resp_json).map_err(|_| ProxyError::InvalidResponse)?,
        );
        return Ok(ProxyResponse {
            status: 200,
            content_type: "application/json".to_string(),
            body: ProxyBody::Buffered(body),
            route: "fast".to_string(),
            selected_model: cfg.default_model.clone(),
            zero_token_hit: true,
            truncation_escalated: false,
            prompt_tokens: 0,
            cached_prompt_tokens: 0,
            completion_tokens: 0,
            tokens_saved: est_saved,
            virtual_tool_hops: 0,
        });
    }

    if meta.stabilize_prefix {
        crate::api_limits_v2::stabilize_kv_prefix(&mut req_json, UsageDialect::OpenAiResponses);
    }
    let input_saved_pre = match req_json.get_mut("input") {
        Some(Value::Array(items)) => compact_responses_input(items),
        _ => 0,
    };
    let subtract_saved_r = if meta.focus_slice {
        crate::api_limits_v11::subtract_irrelevant_code_files(
            &mut req_json,
            UsageDialect::OpenAiResponses,
        )
    } else {
        0
    };
    let focus_saved_r = if meta.focus_slice {
        crate::api_limits_v9::focus_slice_large_code_tools(
            &mut req_json,
            UsageDialect::OpenAiResponses,
        )
    } else {
        0
    };
    let model_perf_key_r = format!(
        "{}|{}",
        cfg.endpoint_url.as_deref().unwrap_or(""),
        req_json
            .get("model")
            .and_then(Value::as_str)
            .filter(|m| !matches!(*m, "auto" | "g0verm3nt/auto"))
            .unwrap_or(&cfg.default_model)
    );
    if let Some(perf) = meta.endpoint_perf.as_deref() {
        crate::api_limits_v11::observe_trailing_edit_tool_results(
            &req_json,
            UsageDialect::OpenAiResponses,
            perf,
            &model_perf_key_r,
        );
    }
    let effective_compact_out_r = meta.compact_out
        && !meta.gbnf_patch
        && !meta
            .endpoint_perf
            .as_deref()
            .is_some_and(|p| p.is_compact_out_disabled(&model_perf_key_r));
    if effective_compact_out_r {
        let thr_model_r = req_json
            .get("model")
            .and_then(Value::as_str)
            .filter(|m| !matches!(*m, "auto" | "g0verm3nt/auto"))
            .unwrap_or(&cfg.default_model);
        let min_lines_r = crate::api_limits::adaptive_pipe_line_threshold(thr_model_r);
        let _ = crate::api_limits::number_read_file_tool_outputs_min_lines(
            &mut req_json,
            UsageDialect::OpenAiResponses,
            min_lines_r,
        );
    }
    let input_saved = input_saved_pre
        .saturating_add(subtract_saved_r)
        .saturating_add(focus_saved_r);
    let tool_saved = compact_anthropic_tools(&mut req_json)
        .saturating_add(crate::proxy_accel::factor_mcp_tool_schemas(&mut req_json))
        .saturating_add(if meta.micro_schema {
            crate::api_limits_v10::micro_compact_tool_schemas(&mut req_json)
        } else {
            0
        });
    let loop_detected = crate::proxy_accel::detect_and_break_repeat_loop(
        &mut req_json,
        UsageDialect::OpenAiResponses,
    );
    if meta.epistemic_guard {
        crate::api_limits_v2::inject_contract_conflict_warning(
            &mut req_json,
            UsageDialect::OpenAiResponses,
        );
    }
    let cliff_saved = if let Some(limit) = meta
        .max_context_tokens
        .or_else(|| meta.avoid_long_context_cliff.then_some(190_000))
    {
        crate::api_limits_v3::evict_to_context_cliff(
            &mut req_json,
            limit,
            UsageDialect::OpenAiResponses,
        )
    } else {
        0
    };
    let tokens_saved =
        ((input_saved.saturating_add(tool_saved).saturating_add(cliff_saved)) / 4) as u64;

    let (mut selected_model, mut tier_route) = select_priced_tier(
        &req_json,
        UsageDialect::OpenAiResponses,
        &cfg.default_model,
        cfg.fast_endpoint_url.as_deref(),
        |fast| {
            let selected = crate::openai_proxy::select_model_tier_with(
                &req_json, cfg, meta.auto_routing, fast,
            );
            if loop_detected && selected.1 == "fast" {
                (cfg.default_model.clone(), "standard")
            } else {
                selected
            }
        },
    );
    req_json["model"] = Value::String(selected_model.clone());

    if let Some(pool) = meta.shared_pool.as_deref()
        && let Some(hit) = crate::api_limits::try_public_analytic_scope_grounding(
            &req_json,
            pool,
            UsageDialect::OpenAiResponses,
        )
    {
        match hit {
            crate::api_limits::PublicScopeHit::DirectAnswer(ans) => {
                let est_saved = tokens_saved.saturating_add((ans.len() / 4).max(1) as u64);
                let resp_json = json!({
                    "id": "resp_aess_pub",
                    "object": "response",
                    "model": selected_model,
                    "status": "completed",
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": ans }]
                    }],
                    "usage": { "input_tokens": 0, "output_tokens": 0, "total_tokens": 0 }
                });
                if stream {
                    let done = json!({ "type": "response.completed", "response": resp_json });
                    let sse = format!("event: response.completed\ndata: {done}\n\n");
                    return Ok(ProxyResponse {
                        status: 200,
                        content_type: "text/event-stream".to_string(),
                        body: ProxyBody::Buffered(Zeroizing::new(sse.into_bytes())),
                        route: "fast".to_string(),
                        selected_model,
                        zero_token_hit: true,
                        truncation_escalated: false,
                        prompt_tokens: 0,
                        cached_prompt_tokens: 0,
                        completion_tokens: 0,
                        tokens_saved: est_saved,
                        virtual_tool_hops: 0,
                    });
                }
                let body = Zeroizing::new(
                    serde_json::to_vec(&resp_json).map_err(|_| ProxyError::InvalidResponse)?,
                );
                return Ok(ProxyResponse {
                    status: 200,
                    content_type: "application/json".to_string(),
                    body: ProxyBody::Buffered(body),
                    route: "fast".to_string(),
                    selected_model,
                    zero_token_hit: true,
                    truncation_escalated: false,
                    prompt_tokens: 0,
                    cached_prompt_tokens: 0,
                    completion_tokens: 0,
                    tokens_saved: est_saved,
                    virtual_tool_hops: 0,
                });
            }
            crate::api_limits::PublicScopeHit::GroundBlock(block) => {
                crate::api_limits::append_public_ground_block(
                    &mut req_json,
                    &block,
                    UsageDialect::OpenAiResponses,
                );
            }
        }
    }

    if let Some((code, _fam)) =
        try_zero_token_non_tool_synth(&req_json, UsageDialect::OpenAiResponses)
    {
        let est_saved = tokens_saved.saturating_add((code.len() / 4).max(1) as u64);
        let resp_json = json!({
            "id": "resp_aess_t0",
            "object": "response",
            "model": selected_model,
            "status": "completed",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": code }]
            }],
            "usage": { "input_tokens": 0, "output_tokens": 0, "total_tokens": 0 }
        });
        if stream {
            let done = json!({ "type": "response.completed", "response": resp_json });
            let sse = format!("event: response.completed\ndata: {done}\n\n");
            return Ok(ProxyResponse {
                status: 200,
                content_type: "text/event-stream".to_string(),
                body: ProxyBody::Buffered(Zeroizing::new(sse.into_bytes())),
                route: "fast".to_string(),
                selected_model,
                zero_token_hit: true,
                truncation_escalated: false,
                prompt_tokens: 0,
                cached_prompt_tokens: 0,
                completion_tokens: 0,
                tokens_saved: est_saved,
                virtual_tool_hops: 0,
            });
        }
        let body = Zeroizing::new(
            serde_json::to_vec(&resp_json).map_err(|_| ProxyError::InvalidResponse)?,
        );
        return Ok(ProxyResponse {
            status: 200,
            content_type: "application/json".to_string(),
            body: ProxyBody::Buffered(body),
            route: "fast".to_string(),
            selected_model,
            zero_token_hit: true,
            truncation_escalated: false,
            prompt_tokens: 0,
            cached_prompt_tokens: 0,
            completion_tokens: 0,
            tokens_saved: est_saved,
            virtual_tool_hops: 0,
        });
    }

    if meta.prune_tools {
        if let Some(st) = meta.session_tools.as_deref() {
            st.prune_or_apply_sticky_mcp_tools(
                &meta.tenant_id,
                &mut req_json,
                UsageDialect::OpenAiResponses,
            );
        } else {
            crate::api_limits_v6::prune_turn0_mcp_tools(
                &mut req_json,
                UsageDialect::OpenAiResponses,
            );
        }
    }
    if meta.clarify_ambiguous {
        crate::api_limits_v7::maybe_append_clarify_directive(
            &mut req_json,
            UsageDialect::OpenAiResponses,
        );
    }
    if privacy.zero_data_retention
        && let Some(obj) = req_json.as_object_mut()
    {
        obj.insert("store".to_string(), json!(false));
    }
    if meta.prune_tools {
        if let Some(st) = meta.session_tools.as_deref() {
            st.prune_or_apply_sticky_mcp_tools(&meta.tenant_id, &mut req_json, UsageDialect::Anthropic);
        } else {
            crate::api_limits_v6::prune_turn0_mcp_tools(&mut req_json, UsageDialect::Anthropic);
        }
    }
    if meta.clarify_ambiguous {
        crate::api_limits_v7::maybe_append_clarify_directive(&mut req_json, UsageDialect::Anthropic);
    }
    let is_broad_resp =
        crate::api_limits_v9::first_user_text(&req_json, UsageDialect::OpenAiResponses)
            .is_some_and(|p| crate::api_limits_v9::is_broad_refactor_intent(&p));
    if meta.concise
        && let Some(obj) = req_json.as_object_mut()
    {
        match obj.get_mut("instructions") {
            Some(Value::String(s)) => {
                if !s.contains("Be maximally concise:") {
                    s.push_str(CONCISE_DIRECTIVE);
                }
                if is_broad_resp && !s.contains("For migrations across >=6 files:") {
                    s.push_str(BROAD_MIGRATION_HINT);
                }
            }
            _ => {
                let txt = if is_broad_resp {
                    format!("{}{}", CONCISE_DIRECTIVE.trim_start(), BROAD_MIGRATION_HINT)
                } else {
                    CONCISE_DIRECTIVE.trim_start().to_string()
                };
                obj.insert("instructions".to_string(), json!(txt));
            }
        }
    }
    if is_broad_resp
        && let Some(cur_max) = req_json.get("max_output_tokens").and_then(Value::as_u64)
        && (1024..=2048).contains(&cur_max)
        && req_json
            .get("input")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter()
                    .filter(|it| it.get("type").and_then(Value::as_str) == Some("function_call_output"))
                    .count()
                    >= 4
            })
    {
        req_json["max_output_tokens"] = json!(4_096);
    }
    if meta.auto_routing
        && !loop_detected
        && req_json.get("reasoning").is_none()
    {
        let effort = crate::jepa_router::route_request(&req_json)
            .reasoning_band
            .openai_effort();
        if let Some(obj) = req_json.as_object_mut() {
            obj.insert("reasoning".to_string(), json!({ "effort": effort }));
        }
    }

    if meta.no_think_fast || meta.auto_routing {
        let (feat, dec) = crate::jepa_router::route_snapshot(&req_json, None, None);
        crate::api_limits_v9::apply_fast_no_think_controls(
            &mut req_json,
            UsageDialect::OpenAiResponses,
            &selected_model,
            dec.regime,
            &feat,
            false,
            meta.no_think_fast,
        );
    }

    if meta.ssa_plan && tier_route == "fast" {
        crate::api_limits_v10::append_ssa_abstention_directive(
            &mut req_json,
            UsageDialect::OpenAiResponses,
        );
    }
    if effective_compact_out_r {
        crate::api_limits::append_compact_out_directive(
            &mut req_json,
            UsageDialect::OpenAiResponses,
        );
    }
    if meta.tight_output {
        let band = crate::jepa_router::route_request(&req_json).reasoning_band;
        crate::api_limits_v4::apply_tight_output_controls(
            &mut req_json,
            UsageDialect::OpenAiResponses,
            band,
        );
    }
    if cfg.inject_prompt_cache_key && req_json.get("prompt_cache_key").is_none() {
        let key = compute_responses_cache_key(&meta.tenant_id, &req_json);
        if let Some(obj) = req_json.as_object_mut() {
            obj.insert("prompt_cache_key".to_string(), Value::String(key));
        }
    }

    if meta.adaptive_triage {
        crate::api_limits_v5::append_adaptive_triage_hint(
            &mut req_json,
            UsageDialect::OpenAiResponses,
        );
    }
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (cache_hit_ratio, out_to_in_ratio) = meta
        .usage_ledger
        .as_deref()
        .map(|l| l.tenant_ema_ratios(&meta.tenant_id))
        .unwrap_or((0.0, 0.05));
    let mut ranked_providers: Vec<&crate::jepa_router::UpstreamProviderEntry> =
        if !cfg.upstream_providers.is_empty() {
            if let Some(h) = meta.provider_health.as_deref() {
                h.rank_providers(
                    &cfg.upstream_providers,
                    cache_hit_ratio,
                    out_to_in_ratio,
                    privacy.zero_data_retention,
                    now_secs,
                )
            } else {
                crate::jepa_router::select_best_upstream_provider(
                    &cfg.upstream_providers,
                    cache_hit_ratio,
                    out_to_in_ratio,
                    privacy.zero_data_retention,
                )
                .map(|(p, _)| vec![p])
                .unwrap_or_default()
            }
        } else {
            Vec::new()
        };
    if ranked_providers.len() >= 2 {
        let sk = compute_responses_cache_key(&meta.tenant_id, &req_json);
        crate::api_limits_v6::reorder_providers_sticky(
            &mut ranked_providers,
            &meta.tenant_id,
            &sk,
            cache_hit_ratio,
            out_to_in_ratio,
        );
    }
    let use_hosted_fast = tier_route == "fast"
        && cfg
            .fast_endpoint_url
            .as_deref()
            .is_some_and(|u| !u.is_empty());
    let primary_provider = if use_hosted_fast {
        None
    } else {
        ranked_providers.first().copied()
    };
    let endpoint_url = if use_hosted_fast {
        cfg.fast_endpoint_url.clone().unwrap()
    } else {
        resolve_responses_endpoint(cfg)
            .or_else(|| primary_provider.map(|p| p.endpoint_url.clone()))
            .ok_or(ProxyError::UpstreamNotConfigured)?
    };
    let active_api_key = if use_hosted_fast {
        cfg.fast_api_key.as_ref().or(cfg.api_key.as_ref())
    } else {
        cfg.api_key
            .as_ref()
            .or_else(|| primary_provider.and_then(|p| p.api_key.as_ref()))
    };
    crate::egress::validate_egress_url(&endpoint_url, cfg.allow_loopback)
        .map_err(|e| ProxyError::EgressBlocked(e.to_string()))?;

    let mut hdrs = Vec::new();
    if let Some(k) = active_api_key {
        hdrs.push(("Authorization".to_string(), format!("Bearer {}", k.as_str())));
    }

    let orig_tools_resp = req_json.get("tools").cloned();
    let tightened_resp = (use_hosted_fast || meta.enforce_compact_schema)
        && meta.compact_out
        && crate::api_limits_v8::enforce_fast_compact_edit_schema(
            &mut req_json,
            UsageDialect::OpenAiResponses,
        ) > 0;

    if stream {
        let sse_retries_r = if ranked_providers.len() > 1 || cfg.allow_loopback {
            0
        } else {
            2
        };
        let (status, ct, rx) = match post_upstream_sse_stream_with_headers_retry(
            &endpoint_url,
            &hdrs,
            &req_json,
            meta.tenant_id.clone(),
            meta.usage_ledger.clone(),
            UsageDialect::OpenAiResponses,
            sse_retries_r,
        )
        .await
        {
            Ok((st, c, rx)) => {
                if tier_route == "fast"
                    && selected_model != cfg.default_model
                    && matches!(st, 429 | 500 | 502 | 503 | 504 | 529)
                {
                    let mut fb_req = req_json.clone();
                    fb_req["model"] = Value::String(cfg.default_model.clone());
                    if let Ok((st_f, ct_f, rx_f)) = post_upstream_sse_stream_with_headers_retry(
                        &endpoint_url,
                        &hdrs,
                        &fb_req,
                        meta.tenant_id.clone(),
                        meta.usage_ledger.clone(),
                        UsageDialect::OpenAiResponses,
                        sse_retries_r,
                    )
                    .await
                    {
                        selected_model = cfg.default_model.clone();
                        tier_route = "standard";
                        (st_f, ct_f, rx_f)
                    } else {
                        (st, c, rx)
                    }
                } else {
                    (st, c, rx)
                }
            }
            Err(e) => {
                if tier_route == "fast" && selected_model != cfg.default_model {
                    let mut fb_req = req_json.clone();
                    fb_req["model"] = Value::String(cfg.default_model.clone());
                    let r = post_upstream_sse_stream_with_headers_retry(
                        &endpoint_url,
                        &hdrs,
                        &fb_req,
                        meta.tenant_id.clone(),
                        meta.usage_ledger.clone(),
                        UsageDialect::OpenAiResponses,
                        sse_retries_r,
                    )
                    .await?;
                    selected_model = cfg.default_model.clone();
                    tier_route = "standard";
                    r
                } else {
                    return Err(e);
                }
            }
        };
        let sse_flags = crate::api_limits_v2::SseTransformFlags {
            compact_out: meta.compact_out,
            auto_propagate: meta.auto_propagate,
            enable_parallel_read_batch: meta.compact_out || meta.auto_propagate,
            auto_verify: meta.auto_verify,
            repair_drift: true,
        };
        let rx_out = crate::api_limits_v2::wrap_responses_sse_tool_transform(
            orig_req_resp.clone(),
            rx,
            sse_flags,
        );
        return Ok(ProxyResponse {
            status,
            content_type: ct,
            body: ProxyBody::Stream(rx_out),
            route: tier_route.to_string(),
            selected_model,
            zero_token_hit: false,
            truncation_escalated: false,
            prompt_tokens: 0,
            cached_prompt_tokens: 0,
            completion_tokens: 0,
            tokens_saved,
            virtual_tool_hops: 0,
        });
    }

    let t_req0 = std::time::Instant::now();
    let transient_retries_r = if ranked_providers.len() > 1 || cfg.allow_loopback {
        0
    } else {
        2
    };
    let (mut status, mut ct, mut body) =
        match post_upstream_json_with_headers_retry(&endpoint_url, &hdrs, &req_json, transient_retries_r).await {
            Ok((st, c, b)) => {
                if let Some(p) = primary_provider
                    && let Some(h) = meta.provider_health.as_deref()
                {
                    if matches!(st, 429 | 529 | 500..=599) {
                        h.record_failure(&p.provider_id, now_secs);
                    } else {
                        h.record_success(&p.provider_id, t_req0.elapsed().as_secs_f64() * 1000.0);
                    }
                }
                if tier_route == "fast"
                    && selected_model != cfg.default_model
                    && matches!(st, 429 | 500 | 502 | 503 | 504 | 529)
                {
                    let mut fb_req = req_json.clone();
                    fb_req["model"] = Value::String(cfg.default_model.clone());
                    if let Ok((st_f, ct_f, body_f)) = post_upstream_json_with_headers_retry(
                        &endpoint_url,
                        &hdrs,
                        &fb_req,
                        transient_retries_r,
                    )
                    .await
                    {
                        req_json = fb_req;
                        selected_model = cfg.default_model.clone();
                        tier_route = "standard";
                        (st_f, ct_f, body_f)
                    } else {
                        (st, c, b)
                    }
                } else {
                    (st, c, b)
                }
            }
            Err(e) => {
                if let Some(p) = primary_provider
                    && let Some(h) = meta.provider_health.as_deref()
                {
                    h.record_failure(&p.provider_id, now_secs);
                }
                if tier_route == "fast" && selected_model != cfg.default_model {
                    let mut fb_req = req_json.clone();
                    fb_req["model"] = Value::String(cfg.default_model.clone());
                    let res_fb = post_upstream_json_with_headers_retry(
                        &endpoint_url,
                        &hdrs,
                        &fb_req,
                        transient_retries_r,
                    )
                    .await?;
                    req_json = fb_req;
                    selected_model = cfg.default_model.clone();
                    tier_route = "standard";
                    res_fb
                } else if !use_hosted_fast && ranked_providers.len() > 1 {
                    let backup = ranked_providers[1];
                    crate::egress::validate_egress_url(&backup.endpoint_url, cfg.allow_loopback)
                        .map_err(|ee| ProxyError::EgressBlocked(ee.to_string()))?;
                    let mut bh = Vec::new();
                    if let Some(k) = backup.api_key.as_ref().or(cfg.api_key.as_ref()) {
                        bh.push(("Authorization".to_string(), format!("Bearer {}", k.as_str())));
                    }
                    post_upstream_json_with_headers(&backup.endpoint_url, &bh, &req_json).await?
                } else {
                    return Err(e);
                }
            }
        };
    if !use_hosted_fast
        && ranked_providers.len() > 1
        && matches!(status, 429 | 529 | 500..=599)
    {
        let backup = ranked_providers[1];
        if crate::egress::validate_egress_url(&backup.endpoint_url, cfg.allow_loopback).is_ok() {
            let mut bh = Vec::new();
            if let Some(k) = backup.api_key.as_ref().or(cfg.api_key.as_ref()) {
                bh.push(("Authorization".to_string(), format!("Bearer {}", k.as_str())));
            }
            if let Ok((st_b, ct_b, body_b)) =
                post_upstream_json_with_headers(&backup.endpoint_url, &bh, &req_json).await
            {
                if let Some(h) = meta.provider_health.as_deref() {
                    if matches!(st_b, 429 | 529 | 500..=599) {
                        h.record_failure(&backup.provider_id, now_secs);
                    } else {
                        h.record_success(
                            &backup.provider_id,
                            t_req0.elapsed().as_secs_f64() * 1000.0,
                        );
                    }
                }
                status = st_b;
                ct = ct_b;
                body = body_b;
            }
        }
    }
    if status == 400 && tightened_resp {
        if let Some(ref ot) = orig_tools_resp {
            req_json["tools"] = ot.clone();
        }
        if let Ok((st_r, ct_r, body_r)) =
            post_upstream_json_with_headers(&endpoint_url, &hdrs, &req_json).await
        {
            status = st_r;
            ct = ct_r;
            body = body_r;
        }
    }
    let mut route = tier_route.to_string();
    let mut truncation_escalated = false;
    let mut virtual_tool_hops: u8 = 0;
    let (mut pt, mut cached_pt, mut ct_tok) = (0u64, 0u64, 0u64);
    if (200..300).contains(&status)
        && let Ok(mut parsed) = serde_json::from_slice::<Value>(&body)
    {
        let (p0, c0, o0) =
            extract_usage_counts_for_dialect(&parsed, UsageDialect::OpenAiResponses);
        pt = p0;
        cached_pt = c0;
        ct_tok = o0;
        if meta.virtual_tools {
            let mut virt_ctx = orig_req_resp.clone();
            for _hop in 0..crate::api_limits_v8::MAX_VIRTUAL_TOOL_HOPS {
                let Some(v_results) = crate::api_limits_v8::try_execute_virtual_tool_calls(
                    &virt_ctx,
                    &parsed,
                    UsageDialect::OpenAiResponses,
                ) else {
                    break;
                };
                if !crate::api_limits_v8::append_virtual_tool_exchange(
                    &mut req_json,
                    &parsed,
                    &v_results,
                    UsageDialect::OpenAiResponses,
                ) {
                    break;
                }
                let _ = crate::api_limits_v8::append_virtual_tool_exchange(
                    &mut virt_ctx,
                    &parsed,
                    &v_results,
                    UsageDialect::OpenAiResponses,
                );
                if let Ok((st_v, ct_v, body_v)) =
                    post_upstream_json_with_headers(&endpoint_url, &hdrs, &req_json).await
                    && (200..300).contains(&st_v)
                    && let Ok(p_v) = serde_json::from_slice::<Value>(&body_v)
                {
                    status = st_v;
                    ct = ct_v;
                    body = body_v;
                    parsed = p_v;
                    virtual_tool_hops = virtual_tool_hops.saturating_add(1);
                    let (pv, cv, ov) =
                        extract_usage_counts_for_dialect(&parsed, UsageDialect::OpenAiResponses);
                    pt = pt.saturating_add(pv);
                    cached_pt = cached_pt.saturating_add(cv);
                    ct_tok = ct_tok.saturating_add(ov);
                } else {
                    break;
                }
            }
        }
        if meta.dedup_calls
            && let Some((dup_path, dup_turn)) = crate::api_limits_v3::detect_redundant_read_call(
                &req_json,
                &parsed,
                UsageDialect::OpenAiResponses,
            )
        {
            let mut retry_req = req_json.clone();
            crate::api_limits_v3::append_redundant_read_reminder(
                &mut retry_req,
                &dup_path,
                dup_turn,
                UsageDialect::OpenAiResponses,
            );
            if let Ok((st_r, ct_r, b_r)) =
                post_upstream_json_with_headers(&endpoint_url, &hdrs, &retry_req).await
                && (200..300).contains(&st_r)
                && let Ok(p_r) = serde_json::from_slice::<Value>(&b_r)
            {
                status = st_r;
                ct = ct_r;
                body = b_r;
                parsed = p_r;
                let (pr, cr, or) =
                    extract_usage_counts_for_dialect(&parsed, UsageDialect::OpenAiResponses);
                pt = pt.saturating_add(pr);
                cached_pt = cached_pt.saturating_add(cr);
                ct_tok = ct_tok.saturating_add(or);
            }
        }
        let mut repairs = 0usize;
        if meta.compact_out {
            repairs += crate::api_limits::rehydrate_compact_edit_tool_calls(
                &req_json,
                &mut parsed,
                UsageDialect::OpenAiResponses,
            );
        }
        let (rep0, mut fc_valid) = crate::proxy_accel::repair_nonstream_tool_calls(
            &req_json,
            &mut parsed,
            UsageDialect::OpenAiResponses,
        );
        repairs += rep0;
        if meta.compact_out && rep0 > 0 && !fc_valid {
            let re2 = crate::api_limits::rehydrate_compact_edit_tool_calls(
                &req_json,
                &mut parsed,
                UsageDialect::OpenAiResponses,
            );
            if re2 > 0 {
                repairs += re2;
                let (rep1, valid1) = crate::proxy_accel::repair_nonstream_tool_calls(
                    &req_json,
                    &mut parsed,
                    UsageDialect::OpenAiResponses,
                );
                repairs += rep1;
                fc_valid = valid1;
            }
        }
        if meta.plan_batch {
            repairs += crate::api_limits_v5::unroll_plan_ir_in_response(
                &req_json,
                &mut parsed,
                UsageDialect::OpenAiResponses,
            );
        }
        repairs += crate::api_limits_v5::repair_edit_target_drift(
            &orig_req_resp,
            &mut parsed,
            UsageDialect::OpenAiResponses,
        );
        repairs += crate::api_limits::maybe_batch_parallel_reads(
            &orig_req_resp,
            &mut parsed,
            UsageDialect::OpenAiResponses,
        );
        if meta.auto_propagate {
            repairs += crate::api_limits_v2::propagate_symbol_rename_edits(
                &orig_req_resp,
                &mut parsed,
                UsageDialect::OpenAiResponses,
            );
        }
        if meta.auto_verify {
            repairs += crate::api_limits_v5::maybe_fuse_edit_and_verify(
                &orig_req_resp,
                &mut parsed,
                UsageDialect::OpenAiResponses,
            );
        }
        if meta.coherence_gate
            && crate::api_limits_v6::check_and_gate_unverified_edit(
                &req_json,
                &mut parsed,
                UsageDialect::OpenAiResponses,
                meta.auto_verify,
            )
            .action_taken
        {
            repairs += 1;
        }
        if repairs > 0
            && let Ok(fixed) = serde_json::to_vec(&parsed)
        {
            body = Zeroizing::new(fixed);
        }
        let incomplete = parsed.get("status").and_then(Value::as_str) == Some("incomplete");
        let out_txt = parsed
            .get("output")
            .and_then(Value::as_array)
            .and_then(|arr| arr.iter().find(|i| i.get("type").and_then(Value::as_str) == Some("message")))
            .and_then(|m| m.get("content").and_then(Value::as_array))
            .and_then(|c| c.first())
            .and_then(|b| b.get("text").and_then(Value::as_str))
            .unwrap_or("");
        let has_fc = parsed
            .get("output")
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|i| i.get("type").and_then(Value::as_str) == Some("function_call")));
        let sem_check = if tier_route == "fast"
            && cfg.enable_speculative_cascade
            && selected_model != cfg.default_model
        {
            Some(crate::api_limits_v3::verify_semantic_draft(
                &req_json,
                &parsed,
                UsageDialect::OpenAiResponses,
            ))
        } else {
            None
        };
        if tier_route == "fast"
            && cfg.enable_speculative_cascade
            && selected_model != cfg.default_model
            && (sem_check.as_ref().is_some_and(|c| !c.ok)
                || incomplete
                || (has_fc && !fc_valid)
                || (!has_fc
                    && !aessence::code_epistemology::verify_completion_against_context(out_txt, &[])
                        .ok))
        {
            if let Some(ce) = sem_check.and_then(|c| c.counterexample) {
                crate::api_limits_v3::append_counterexample_hint(
                    &mut req_json,
                    &ce,
                    UsageDialect::OpenAiResponses,
                );
            }
            req_json["model"] = Value::String(cfg.default_model.clone());
            if tightened_resp
                && let Some(ref ot) = orig_tools_resp
            {
                req_json["tools"] = ot.clone();
            }
            let (st2, ct2, b2) =
                post_upstream_json_with_headers(&endpoint_url, &hdrs, &req_json).await?;
            status = st2;
            ct = ct2;
            body = b2;
            selected_model = cfg.default_model.clone();
            route = "standard".to_string();
            truncation_escalated = true;
            if let Ok(p2) = serde_json::from_slice::<Value>(&body) {
                let (p1, c1, o1) =
                    extract_usage_counts_for_dialect(&p2, UsageDialect::OpenAiResponses);
                pt = pt.saturating_add(p1);
                cached_pt = cached_pt.saturating_add(c1);
                ct_tok = ct_tok.saturating_add(o1);
            }
        }
    }

    Ok(ProxyResponse {
        status,
        content_type: if ct.is_empty() {
            "application/json".to_string()
        } else {
            ct
        },
        body: ProxyBody::Buffered(body),
        route,
        selected_model,
        zero_token_hit: false,
        truncation_escalated,
        prompt_tokens: pt,
        cached_prompt_tokens: cached_pt,
        completion_tokens: ct_tok,
        tokens_saved,
        virtual_tool_hops,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cascade_size_preserves_json_escaping_and_token_boundaries() {
        for n in [0, 7999, 8000, 11999, 12000, 64000] {
            let req =
                json!({"input":[{"role":"user","content":["λ\n\"\\", "x".repeat(n)]}],"value":1.5});
            assert_eq!(estimate_wire_tokens(&req), req.to_string().len() as u64 / 4);
        }
    }

    #[test]
    fn priced_tier_uses_only_the_current_revision_in_both_protocols() {
        for (dialect, key) in [
            (UsageDialect::OpenAiResponses, "input"),
            (UsageDialect::Anthropic, "messages"),
        ] {
            let mut req = json!({key:[{"role":"user","content":"Hi"}]});
            let route = |req: &Value| {
                select_priced_tier(req, dialect, "deepseek-chat", None, |fast| {
                    assert!(fast());
                    ("glm-5.3-flash".into(), "fast")
                })
            };
            assert_eq!(route(&req).1, "fast");
            req[key]
                .as_array_mut()
                .unwrap()
                .push(json!({"role":"assistant","content":"Hello"}));
            assert_eq!(route(&req).1, "standard");
            assert_eq!(
                select_priced_tier(&req, dialect, "deepseek-chat", Some("hosted"), |_| (
                    "glm-5.3-flash".into(),
                    "fast"
                ))
                .1,
                "fast"
            );
        }
    }

    #[test]
    fn anthropic_compaction_preserves_prefix_and_cache_control() {
        let mut lines: Vec<String> = (0..60)
            .map(|i| format!("pub fn item_{i:02}() -> u32 {{ {i} }}"))
            .collect();
        let f1 = lines.join("\n");
        lines[20] = "pub fn item_20() -> u32 { 200 }".to_string();
        let f2 = lines.join("\n");

        let mut t1 = vec![
            json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "t1",
                    "cache_control": { "type": "ephemeral" },
                    "content": f1.clone()
                }]
            }),
            json!({ "role": "assistant", "content": "ok" }),
        ];
        compact_anthropic_messages(&mut t1);

        let mut t2 = vec![
            json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "t1",
                    "cache_control": { "type": "ephemeral" },
                    "content": f1
                }]
            }),
            json!({ "role": "assistant", "content": "ok" }),
            json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "t2",
                    "content": f2
                }]
            }),
        ];
        let saved = compact_anthropic_messages(&mut t2);
        assert_eq!(t1[0..=1], t2[0..=1]);
        assert_eq!(
            t2[0]["content"][0]["cache_control"],
            json!({ "type": "ephemeral" })
        );
        assert!(
            t2[2]["content"][0]["content"]
                .as_str()
                .unwrap()
                .contains("[delta vs earlier tool result #0:")
        );
        assert!(saved > 1_500, "expected delta savings, got {saved}");
    }

    #[test]
    fn responses_compaction_and_cache_key_stay_prefix_stable() {
        let big = (0..50)
            .map(|i| format!("   Compiling dep-{i} v0.1.0"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\nerror[E0308]: mismatched types\n";
        let mut input = vec![
            json!({ "role": "user", "content": "fix it" }),
            json!({ "type": "function_call_output", "call_id": "c1", "output": big }),
        ];
        let saved = compact_responses_input(&mut input);
        assert!(saved > 500, "expected savings, got {saved}");
        assert!(input[1]["output"].as_str().unwrap().contains("error[E0308]"));

        let req = json!({
            "model": "gpt-4.1",
            "instructions": "be concise",
            "input": input
        });
        let ka = compute_responses_cache_key("tenant-a", &req);
        let kb = compute_responses_cache_key("tenant-b", &req);
        assert_ne!(ka, kb);
        assert!(ka.len() <= 64 && !ka.contains("concise"));
    }

    #[test]
    fn inject_anthropic_cache_breakpoints_adds_three_and_respects_existing() {
        let mut req = json!({
            "model": "claude-sonnet-4-5",
            "system": "Be helpful.",
            "tools": [{ "name": "bash", "input_schema": { "type": "object" } }],
            "messages": [
                { "role": "user", "content": "turn 1" },
                { "role": "assistant", "content": "reply 1" },
                { "role": "user", "content": "turn 2" }
            ]
        });
        assert_eq!(inject_anthropic_cache_breakpoints(&mut req), 3);
        assert_eq!(
            req["tools"][0]["cache_control"],
            json!({ "type": "ephemeral" })
        );
        assert_eq!(
            req["system"][0]["cache_control"],
            json!({ "type": "ephemeral" })
        );
        assert_eq!(
            req["messages"][1]["content"][0]["cache_control"],
            json!({ "type": "ephemeral" })
        );
        // Must not overwrite client-managed breakpoints.
        assert_eq!(inject_anthropic_cache_breakpoints(&mut req), 0);

        // Long conversations get a 4th rolling checkpoint at messages[len - 4].
        let mut long_req = json!({
            "model": "claude-sonnet-4-5",
            "system": "Be helpful.",
            "tools": [{ "name": "bash", "input_schema": { "type": "object" } }],
            "messages": (0..6).map(|i| json!({
                "role": if i % 2 == 0 { "user" } else { "assistant" },
                "content": "a".repeat(3_500)
            })).collect::<Vec<_>>()
        });
        assert_eq!(inject_anthropic_cache_breakpoints(&mut long_req), 4);
        assert_eq!(
            long_req["messages"][2]["content"][0]["cache_control"],
            json!({ "type": "ephemeral" })
        );
        assert_eq!(
            long_req["messages"][4]["content"][0]["cache_control"],
            json!({ "type": "ephemeral" })
        );
    }

    #[tokio::test]
    async fn anthropic_and_responses_auto_tier_and_turn0_synthesize() {
        let anth_cfg = UpstreamAnthropicConfig {
            default_model: "claude-sonnet-4-5".to_string(),
            fast_model: Some("claude-haiku-4-5".to_string()),
            ..UpstreamAnthropicConfig::default()
        };
        let simple = json!({ "model": "auto", "messages": [{ "role": "user", "content": "Hi" }] });
        assert_eq!(
            select_anthropic_model_tier(&simple, &anth_cfg, false, false),
            ("claude-haiku-4-5".to_string(), "fast")
        );
        let pinned = json!({ "model": "claude-sonnet-4-5", "messages": [{ "role": "user", "content": "Hi" }] });
        assert_eq!(
            select_anthropic_model_tier(&pinned, &anth_cfg, false, false),
            ("claude-sonnet-4-5".to_string(), "standard")
        );

        let py_spec = json!({
            "model": "auto",
            "messages": [{ "role": "user", "content": "assert dedup([1, 2, 1]) == [1, 2]\nassert dedup([3, 3]) == [3]\n" }]
        });
        let resp_a = handle_anthropic_messages(
            &serde_json::to_vec(&py_spec).unwrap(),
            &anth_cfg,
            PrivacyPolicy::strict_zdr(),
            ProxyRequestMeta {
                tenant_id: "t".to_string(),
                usage_ledger: None,
                auto_routing: true,
                concise: false,
                ..ProxyRequestMeta::default()
            },
        )
        .await
        .unwrap();
        assert!(resp_a.zero_token_hit);
        assert_eq!(resp_a.status, 200);

        let oai_cfg = UpstreamOpenAiConfig {
            default_model: "gpt-4.1".to_string(),
            fast_model: Some("gpt-4.1-mini".to_string()),
            ..UpstreamOpenAiConfig::default()
        };
        let resp_spec = json!({
            "model": "auto",
            "input": [{ "role": "user", "content": "expect(dedup([1, 2, 1])).toEqual([1, 2]);\nexpect(dedup([4, 4])).toEqual([4]);\n" }]
        });
        let resp_r = handle_openai_responses(
            &serde_json::to_vec(&resp_spec).unwrap(),
            &oai_cfg,
            PrivacyPolicy::strict_zdr(),
            ProxyRequestMeta {
                tenant_id: "t".to_string(),
                usage_ledger: None,
                auto_routing: true,
                concise: false,
                ..ProxyRequestMeta::default()
            },
        )
        .await
        .unwrap();
        assert!(resp_r.zero_token_hit);
        assert_eq!(resp_r.status, 200);
    }

    #[test]
    fn anthropic_auth_header_uses_bearer_for_synthetic_and_x_api_key_for_anthropic() {
        assert_eq!(
            anthropic_auth_header("https://api.synthetic.new/anthropic/v1/messages", "k1"),
            ("Authorization".to_string(), "Bearer k1".to_string())
        );
        assert_eq!(
            anthropic_auth_header("https://api.anthropic.com/v1/messages", "k2"),
            ("x-api-key".to_string(), "k2".to_string())
        );
    }
}
