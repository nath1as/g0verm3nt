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
    CONCISE_DIRECTIVE, PrivacyPolicy, ProxyBody, ProxyError, ProxyRequestMeta, ProxyResponse,
    SseUsageScanner, ToolCompactState, UpstreamOpenAiConfig, UsageDialect,
    compact_schema_value_pub, extract_usage_counts_for_dialect, post_upstream_json_with_headers,
    post_upstream_sse_stream_with_headers, to_hex_pub,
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

/// Automatically inject up to 3 rolling Anthropic `cache_control: { "type": "ephemeral" }`
/// breakpoints (`tools[-1]`, `system[-1]`, `messages[len - 2]`) when the client supplied none.
pub fn inject_anthropic_cache_breakpoints(req_json: &mut Value) -> usize {
    if value_contains_cache_control(req_json) {
        return 0;
    }
    let mut injected = 0usize;
    let cc = json!({ "type": "ephemeral" });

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
        let idx = msgs.len() - 2;
        if let Some(content) = msgs[idx].get_mut("content") {
            match content {
                Value::String(s) if !s.is_empty() => {
                    let text = s.clone();
                    *content = json!([{
                        "type": "text",
                        "text": text,
                        "cache_control": cc
                    }]);
                    injected += 1;
                }
                Value::Array(arr) => {
                    if let Some(Value::Object(last)) = arr.last_mut() {
                        last.insert("cache_control".to_string(), cc);
                        injected += 1;
                    }
                }
                _ => {}
            }
        }
    }

    injected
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

/// Handle `POST /v1/messages` (Anthropic Messages / Claude Code) strictly in volatile RAM.
pub async fn handle_anthropic_messages(
    req_body: &[u8],
    cfg: &UpstreamAnthropicConfig,
    _privacy: PrivacyPolicy,
    meta: ProxyRequestMeta,
) -> Result<ProxyResponse, ProxyError> {
    let mut req_json: Value =
        serde_json::from_slice(req_body).map_err(|_| ProxyError::InvalidResponse)?;
    let stream = req_json
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let selected_model = req_json
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&cfg.default_model)
        .to_string();

    let msg_saved = req_json
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .map(|msgs| compact_anthropic_messages(msgs))
        .unwrap_or(0);
    let tool_saved = compact_anthropic_tools(&mut req_json)
        .saturating_add(crate::proxy_accel::factor_mcp_tool_schemas(&mut req_json));
    let loop_detected =
        crate::proxy_accel::detect_and_break_repeat_loop(&mut req_json, UsageDialect::Anthropic);
    let tokens_saved = ((msg_saved.saturating_add(tool_saved)) / 4) as u64;

    if let Some(tc) =
        crate::proxy_accel::try_zero_token_tool_call_intercept(&req_json, UsageDialect::Anthropic)
    {
        let est_saved =
            tokens_saved.saturating_add((tc.arguments.to_string().len() / 4).max(1) as u64);
        if stream {
            let sse = crate::proxy_accel::build_tool_call_sse(
                &selected_model,
                &tc,
                UsageDialect::Anthropic,
            );
            return Ok(ProxyResponse {
                status: 200,
                content_type: "text/event-stream".to_string(),
                body: ProxyBody::Buffered(sse),
                route: "fast".to_string(),
                selected_model,
                zero_token_hit: true,
                truncation_escalated: false,
                prompt_tokens: 0,
                cached_prompt_tokens: 0,
                completion_tokens: 0,
                tokens_saved: est_saved,
            });
        }
        let payload = crate::proxy_accel::build_tool_call_json(
            &selected_model,
            &tc,
            UsageDialect::Anthropic,
        );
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
        });
    }

    if meta.concise
        && let Some(obj) = req_json.as_object_mut()
    {
        match obj.get_mut("system") {
            Some(Value::String(s)) => {
                if !s.contains("Be maximally concise:") {
                    s.push_str(CONCISE_DIRECTIVE);
                }
            }
            Some(Value::Array(arr)) => {
                arr.push(json!({ "type": "text", "text": CONCISE_DIRECTIVE.trim_start() }));
            }
            _ => {
                obj.insert("system".to_string(), json!(CONCISE_DIRECTIVE.trim_start()));
            }
        }
    }
    if meta.auto_routing
        && !loop_detected
        && let Some(budget) = req_json.pointer("/thinking/budget_tokens").and_then(Value::as_u64)
        && budget > 2_048
        && crate::jepa_router::route_request(&req_json).use_fast
        && let Some(thinking) = req_json.get_mut("thinking").and_then(Value::as_object_mut)
    {
        thinking.insert("budget_tokens".to_string(), json!(1_024));
    }
    if cfg.inject_cache_breakpoints {
        inject_anthropic_cache_breakpoints(&mut req_json);
    }

    let endpoint_url = cfg
        .endpoint_url
        .as_deref()
        .ok_or(ProxyError::UpstreamNotConfigured)?;
    crate::egress::validate_egress_url(endpoint_url, cfg.allow_loopback)
        .map_err(|e| ProxyError::EgressBlocked(e.to_string()))?;

    let mut hdrs = vec![(
        "anthropic-version".to_string(),
        cfg.anthropic_version.clone(),
    )];
    if let Some(k) = cfg.api_key.as_ref() {
        hdrs.push(("x-api-key".to_string(), k.as_str().to_string()));
    }

    if stream {
        let scanner = SseUsageScanner::with_dialect(
            meta.tenant_id,
            meta.usage_ledger,
            UsageDialect::Anthropic,
        );
        let (status, ct, rx) =
            post_upstream_sse_stream_with_headers(endpoint_url, &hdrs, &req_json, scanner).await?;
        return Ok(ProxyResponse {
            status,
            content_type: ct,
            body: ProxyBody::Stream(rx),
            route: "standard".to_string(),
            selected_model,
            zero_token_hit: false,
            truncation_escalated: false,
            prompt_tokens: 0,
            cached_prompt_tokens: 0,
            completion_tokens: 0,
            tokens_saved,
        });
    }

    let (status, ct, body) =
        post_upstream_json_with_headers(endpoint_url, &hdrs, &req_json).await?;
    let (pt, cached_pt, ct_tok) = if (200..300).contains(&status)
        && let Ok(parsed) = serde_json::from_slice::<Value>(&body)
    {
        extract_usage_counts_for_dialect(&parsed, UsageDialect::Anthropic)
    } else {
        (0, 0, 0)
    };

    Ok(ProxyResponse {
        status,
        content_type: if ct.is_empty() {
            "application/json".to_string()
        } else {
            ct
        },
        body: ProxyBody::Buffered(body),
        route: "standard".to_string(),
        selected_model,
        zero_token_hit: false,
        truncation_escalated: false,
        prompt_tokens: pt,
        cached_prompt_tokens: cached_pt,
        completion_tokens: ct_tok,
        tokens_saved,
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
    let selected_model = req_json
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&cfg.default_model)
        .to_string();

    let input_saved = match req_json.get_mut("input") {
        Some(Value::Array(items)) => compact_responses_input(items),
        _ => 0,
    };
    let tool_saved = compact_anthropic_tools(&mut req_json)
        .saturating_add(crate::proxy_accel::factor_mcp_tool_schemas(&mut req_json));
    let loop_detected = crate::proxy_accel::detect_and_break_repeat_loop(
        &mut req_json,
        UsageDialect::OpenAiResponses,
    );
    let tokens_saved = ((input_saved.saturating_add(tool_saved)) / 4) as u64;

    if let Some(tc) = crate::proxy_accel::try_zero_token_tool_call_intercept(
        &req_json,
        UsageDialect::OpenAiResponses,
    ) {
        let est_saved =
            tokens_saved.saturating_add((tc.arguments.to_string().len() / 4).max(1) as u64);
        if stream {
            let sse = crate::proxy_accel::build_tool_call_sse(
                &selected_model,
                &tc,
                UsageDialect::OpenAiResponses,
            );
            return Ok(ProxyResponse {
                status: 200,
                content_type: "text/event-stream".to_string(),
                body: ProxyBody::Buffered(sse),
                route: "fast".to_string(),
                selected_model,
                zero_token_hit: true,
                truncation_escalated: false,
                prompt_tokens: 0,
                cached_prompt_tokens: 0,
                completion_tokens: 0,
                tokens_saved: est_saved,
            });
        }
        let payload = crate::proxy_accel::build_tool_call_json(
            &selected_model,
            &tc,
            UsageDialect::OpenAiResponses,
        );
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
        });
    }

    if privacy.zero_data_retention
        && let Some(obj) = req_json.as_object_mut()
    {
        obj.insert("store".to_string(), json!(false));
    }
    if meta.concise
        && let Some(obj) = req_json.as_object_mut()
    {
        match obj.get_mut("instructions") {
            Some(Value::String(s)) => {
                if !s.contains("Be maximally concise:") {
                    s.push_str(CONCISE_DIRECTIVE);
                }
            }
            _ => {
                obj.insert(
                    "instructions".to_string(),
                    json!(CONCISE_DIRECTIVE.trim_start()),
                );
            }
        }
    }
    if meta.auto_routing
        && !loop_detected
        && req_json.get("reasoning").is_none()
        && crate::jepa_router::route_request(&req_json).use_fast
        && let Some(obj) = req_json.as_object_mut()
    {
        obj.insert("reasoning".to_string(), json!({ "effort": "low" }));
    }

    if cfg.inject_prompt_cache_key && req_json.get("prompt_cache_key").is_none() {
        let key = compute_responses_cache_key(&meta.tenant_id, &req_json);
        if let Some(obj) = req_json.as_object_mut() {
            obj.insert("prompt_cache_key".to_string(), Value::String(key));
        }
    }

    let endpoint_url =
        resolve_responses_endpoint(cfg).ok_or(ProxyError::UpstreamNotConfigured)?;
    crate::egress::validate_egress_url(&endpoint_url, cfg.allow_loopback)
        .map_err(|e| ProxyError::EgressBlocked(e.to_string()))?;

    let mut hdrs = Vec::new();
    if let Some(k) = cfg.api_key.as_ref() {
        hdrs.push(("Authorization".to_string(), format!("Bearer {}", k.as_str())));
    }

    if stream {
        let scanner = SseUsageScanner::with_dialect(
            meta.tenant_id,
            meta.usage_ledger,
            UsageDialect::OpenAiResponses,
        );
        let (status, ct, rx) =
            post_upstream_sse_stream_with_headers(&endpoint_url, &hdrs, &req_json, scanner).await?;
        return Ok(ProxyResponse {
            status,
            content_type: ct,
            body: ProxyBody::Stream(rx),
            route: "standard".to_string(),
            selected_model,
            zero_token_hit: false,
            truncation_escalated: false,
            prompt_tokens: 0,
            cached_prompt_tokens: 0,
            completion_tokens: 0,
            tokens_saved,
        });
    }

    let (status, ct, body) =
        post_upstream_json_with_headers(&endpoint_url, &hdrs, &req_json).await?;
    let (pt, cached_pt, ct_tok) = if (200..300).contains(&status)
        && let Ok(parsed) = serde_json::from_slice::<Value>(&body)
    {
        extract_usage_counts_for_dialect(&parsed, UsageDialect::OpenAiResponses)
    } else {
        (0, 0, 0)
    };

    Ok(ProxyResponse {
        status,
        content_type: if ct.is_empty() {
            "application/json".to_string()
        } else {
            ct
        },
        body: ProxyBody::Buffered(body),
        route: "standard".to_string(),
        selected_model,
        zero_token_hit: false,
        truncation_escalated: false,
        prompt_tokens: pt,
        cached_prompt_tokens: cached_pt,
        completion_tokens: ct_tok,
        tokens_saved,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
    }
}
