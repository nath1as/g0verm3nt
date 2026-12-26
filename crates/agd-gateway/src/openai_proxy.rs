//! Drop-in OpenAI-compatible amplified proxy with strict Zero Data Retention (ZDR) and
//! anti-data-training isolation.
//!
//! Designed to plug directly into any coding harness (`Cursor`, `Claude Code`, `Codex`, `Cline`,
//! `Aider`, `OpenCode`, `golem`) via `GET /v1/models` and `POST /v1/chat/completions`.
//!
//! Guarantees enforced structurally in code:
//! - Customer prompts, tool outputs, and completions stay in [`Zeroizing`] volatile RAM buffers
//!   only — zero bytes are written to disk, `aeXistence`, ledgers, temp files, or logs.
//! - Traffic never feeds `CodeJepaWorldModel`, `SharedPool`, or any training pipeline.
//! - Upstream forwarding validates target URLs against [`crate::egress::validate_egress_url`]
//!   and optionally injects OpenRouter-style `provider: { data_collection: "deny", zdr: true }`.
//! - Transparent amplification: KV-cache-safe tool output elision, Turn-0 Aessence 0-token
//!   synthesis intercept (only when `tools` is absent/empty), and M1 `finish_reason == "length"`
//!   auto-escalation.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aessence::code_scope::{
    extract_num_binary_u64_io_witnesses, extract_param_seq_usize_io_witnesses,
    extract_rust_model, extract_seq_group_io_witnesses, extract_seq_io_witnesses,
    extract_str_opt_int_io_witnesses, extract_str_pred_io_witnesses,
};
use aessence::promises::lambda::compose_synth::discover_composed_seq_fn;
use aessence::promises::lambda::num_synth::{
    discover_binary_search_fn, discover_kadane_fn, discover_num_binary_fn,
};
use aessence::promises::lambda::seq_synth::discover_seq_group_fn;
use aessence::promises::lambda::str_synth::{discover_str_parse_int_fn, discover_str_pred_fn};
use agd_core::elision::{ElisionConfig, diff_diagnostic_retry, elide_tool_output, strip_build_progress_noise};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use zeroize::Zeroizing;

const DEFAULT_MAX_OUTPUT_TOKENS_CAP: u32 = 4_096;
const UPSTREAM_TIMEOUT_SECS: u64 = 120;
const MAX_UPSTREAM_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Explicit data-handling policy enforced by the OpenAI-compatible proxy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrivacyPolicy {
    pub zero_data_retention: bool,
    pub allow_training: bool,
    pub allow_upstream_data_collection: bool,
}

impl PrivacyPolicy {
    /// Strictest policy: zero retention, zero training, zero upstream data collection.
    pub fn strict_zdr() -> Self {
        Self {
            zero_data_retention: true,
            allow_training: false,
            allow_upstream_data_collection: false,
        }
    }

    pub fn zdr_header_value(self) -> &'static str {
        if self.zero_data_retention {
            "enforced"
        } else {
            "disabled"
        }
    }

    pub fn training_header_value(self) -> &'static str {
        if self.allow_training {
            "allowed"
        } else {
            "disabled"
        }
    }
}

impl Default for PrivacyPolicy {
    fn default() -> Self {
        Self::strict_zdr()
    }
}

/// Configuration for forwarding non-intercepted OpenAI chat requests upstream.
#[derive(Clone)]
pub struct UpstreamOpenAiConfig {
    pub endpoint_url: Option<String>,
    pub api_key: Option<Zeroizing<String>>,
    pub default_model: String,
    pub allow_loopback: bool,
    pub inject_zdr_provider_prefs: bool,
    pub enable_truncation_escalation: bool,
    pub max_output_tokens_cap: u32,
}

impl Default for UpstreamOpenAiConfig {
    fn default() -> Self {
        Self {
            endpoint_url: None,
            api_key: None,
            default_model: "qwen4-35b-a3b".to_string(),
            allow_loopback: false,
            inject_zdr_provider_prefs: true,
            enable_truncation_escalation: true,
            max_output_tokens_cap: DEFAULT_MAX_OUTPUT_TOKENS_CAP,
        }
    }
}

impl std::fmt::Debug for UpstreamOpenAiConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpstreamOpenAiConfig")
            .field("endpoint_url", &self.endpoint_url)
            .field("has_api_key", &self.api_key.is_some())
            .field("default_model", &self.default_model)
            .field("allow_loopback", &self.allow_loopback)
            .field("inject_zdr_provider_prefs", &self.inject_zdr_provider_prefs)
            .field("enable_truncation_escalation", &self.enable_truncation_escalation)
            .field("max_output_tokens_cap", &self.max_output_tokens_cap)
            .finish()
    }
}

/// Content-free per-tenant metering counters (zero prompts, zero completions, zero tool output).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZdrMeterSummary {
    pub requests_total: u64,
    pub zero_token_hits: u64,
    pub truncation_escalations: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub estimated_tokens_saved: u64,
}

/// In-memory content-free metering ledger for `POST /v1/chat/completions`.
#[derive(Default)]
pub struct ZdrMeterLedger {
    tenants: Mutex<BTreeMap<String, ZdrMeterSummary>>,
}

impl ZdrMeterLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(
        &self,
        tenant_id: &str,
        zero_token_hit: bool,
        truncation_escalated: bool,
        prompt_tokens: u64,
        completion_tokens: u64,
        tokens_saved: u64,
    ) {
        let mut map = self.tenants.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(tenant_id.to_string()).or_default();
        entry.requests_total = entry.requests_total.saturating_add(1);
        if zero_token_hit {
            entry.zero_token_hits = entry.zero_token_hits.saturating_add(1);
        }
        if truncation_escalated {
            entry.truncation_escalations = entry.truncation_escalations.saturating_add(1);
        }
        entry.prompt_tokens = entry.prompt_tokens.saturating_add(prompt_tokens);
        entry.completion_tokens = entry.completion_tokens.saturating_add(completion_tokens);
        entry.estimated_tokens_saved = entry.estimated_tokens_saved.saturating_add(tokens_saved);
    }

    pub fn summarize(&self, tenant_id: &str) -> ZdrMeterSummary {
        let map = self.tenants.lock().unwrap_or_else(|e| e.into_inner());
        map.get(tenant_id).cloned().unwrap_or_default()
    }

    pub fn purge_tenant(&self, tenant_id: &str) {
        let mut map = self.tenants.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(tenant_id);
    }
}

#[derive(Debug, Error)]
pub enum ProxyError {
    #[error("ssrf guard blocked upstream url: {0}")]
    EgressBlocked(String),
    #[error("upstream openai endpoint not configured")]
    UpstreamNotConfigured,
    #[error("unsupported upstream scheme (only http:// supported by built-in forwarder)")]
    UnsupportedScheme,
    #[error("upstream transport error: {0}")]
    Transport(String),
    #[error("invalid upstream response")]
    InvalidResponse,
}

/// Result of handling one `POST /v1/chat/completions` request in volatile RAM.
pub struct ProxyResponse {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Zeroizing<Vec<u8>>,
    pub route: String,
    pub zero_token_hit: bool,
    pub truncation_escalated: bool,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub tokens_saved: u64,
}

/// KV-cache-safe compaction of OpenAI `messages`:
/// - Leaves `system` and `developer` messages untouched verbatim.
/// - Compacts `tool` messages by stripping build noise, diffing repeated diagnostics against the
///   prior tool message, and applying `ElisionConfig::local_compact()`.
/// - Returns total characters saved across all messages.
pub fn compact_openai_messages(messages: &mut [Value]) -> usize {
    let cfg = ElisionConfig::local_compact();
    let mut prev_tool: Option<String> = None;
    let mut chars_saved = 0usize;

    for msg in messages {
        let role = msg
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("");
        if role == "system" || role == "developer" {
            continue;
        }
        if role != "tool" {
            continue;
        }
        let Some(content_val) = msg.get_mut("content") else {
            continue;
        };
        let Some(raw) = content_val.as_str().map(str::to_string) else {
            continue;
        };
        let before = raw.len();
        let (stripped, _) = strip_build_progress_noise(&raw);
        let diffed = prev_tool
            .as_deref()
            .and_then(|prev| diff_diagnostic_retry(prev, &stripped))
            .unwrap_or_else(|| stripped.clone());
        let elided = elide_tool_output(&diffed, None, &cfg);
        prev_tool = Some(stripped);
        if elided.content.len() < before {
            chars_saved = chars_saved.saturating_add(before - elided.content.len());
            *content_val = Value::String(elided.content);
        }
    }

    chars_saved
}

/// Attempt Turn-0 deterministic Aessence synthesis for non-tool OpenAI chat requests containing
/// Rust `#[test]` / `assert_eq!` specs. Never fires when `tools` is present/non-empty so active
/// harness tool loops are completely unaffected.
pub fn try_zero_token_chat_intercept(req_json: &Value) -> Option<(String, &'static str)> {
    if let Some(tools) = req_json.get("tools").and_then(Value::as_array)
        && !tools.is_empty()
    {
        return None;
    }
    let messages = req_json.get("messages").and_then(Value::as_array)?;
    let last_user = messages
        .iter()
        .rev()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))?
        .get("content")
        .and_then(Value::as_str)?;

    if !last_user.contains("assert_eq!") && !last_user.contains("assert!(") {
        return None;
    }
    let normalized = last_user
        .replace("#[test] ", "#[test]\n")
        .replace('{', "{\n")
        .replace(';', ";\n")
        .replace('}', "\n}\n");
    let spec_src = if normalized.contains("#[test]") {
        normalized
    } else {
        format!("#[test]\nfn __spec() {{\n{normalized}\n}}\n")
    };
    let model = extract_rust_model(&[("spec.rs", &spec_src)]);

    // 1. Binary u64 -> u64 (e.g., gcd / lcm)
    let bin_w = extract_num_binary_u64_io_witnesses(&model);
    if bin_w.len() >= 2 {
        let fn_name = &bin_w[0].fn_name;
        let pts: Vec<(u64, u64, u64)> = bin_w
            .iter()
            .filter(|w| &w.fn_name == fn_name)
            .map(|w| (w.a, w.b, w.expected))
            .collect();
        if pts.len() >= 2
            && let Some(r) = discover_num_binary_fn(fn_name, &pts)
        {
            return Some((r.rust_fn, "num_synth"));
        }
    }

    // 2. String -> Option<i64> parser (e.g., parse_port)
    let str_int_w = extract_str_opt_int_io_witnesses(&model);
    if str_int_w.len() >= 3 {
        let fn_name = &str_int_w[0].fn_name;
        let filtered: Vec<_> = str_int_w.iter().filter(|w| &w.fn_name == fn_name).collect();
        if filtered.len() >= 3 {
            let ins: Vec<&str> = filtered.iter().map(|w| w.input.as_str()).collect();
            let outs: Vec<Option<i64>> = filtered.iter().map(|w| w.expected).collect();
            if let Some(r) = discover_str_parse_int_fn(fn_name, &ins, &outs) {
                return Some((r.rust_fn, "str_synth"));
            }
        }
    }

    // 3. String predicate (e.g., balanced brackets / palindrome)
    let str_pred_w = extract_str_pred_io_witnesses(&model);
    if str_pred_w.len() >= 3 {
        let fn_name = &str_pred_w[0].fn_name;
        let filtered: Vec<_> = str_pred_w.iter().filter(|w| &w.fn_name == fn_name).collect();
        if filtered.len() >= 3 {
            let ins: Vec<&str> = filtered.iter().map(|w| w.input.as_str()).collect();
            let outs: Vec<bool> = filtered.iter().map(|w| w.expected).collect();
            if let Some(r) = discover_str_pred_fn(fn_name, &ins, &outs) {
                return Some((r.rust_fn, "str_pred_synth"));
            }
        }
    }

    // 4. Binary search (&[i64], i64) -> usize
    let bs_w = extract_param_seq_usize_io_witnesses(&model);
    if bs_w.len() >= 2 {
        let fn_name = &bs_w[0].fn_name;
        let pts: Vec<(Vec<i64>, i64, usize)> = bs_w
            .iter()
            .filter(|w| &w.fn_name == fn_name)
            .map(|w| (w.input.clone(), w.param, w.expected))
            .collect();
        if pts.len() >= 2
            && let Some(r) = discover_binary_search_fn(fn_name, &pts)
        {
            return Some((r.rust_fn, "num_search_synth"));
        }
    }

    // 5. Sequence grouping / RLE
    let grp_w = extract_seq_group_io_witnesses(&model);
    if grp_w.len() >= 2 {
        let fn_name = &grp_w[0].fn_name;
        let filtered: Vec<_> = grp_w.iter().filter(|w| &w.fn_name == fn_name).collect();
        if filtered.len() >= 2 {
            let ins: Vec<Vec<i64>> = filtered.iter().map(|w| w.input.clone()).collect();
            let outs: Vec<Vec<(i64, usize)>> = filtered.iter().map(|w| w.expected.clone()).collect();
            if let Some(r) = discover_seq_group_fn(fn_name, &ins, &outs) {
                return Some((r.rust_fn, "seq_group_synth"));
            }
        }
    }

    // 6. Sequence scalar fold / Kadane / composed sequence
    let seq_w = extract_seq_io_witnesses(&model);
    if seq_w.len() >= 2 {
        let fn_name = &seq_w[0].fn_name;
        let filtered: Vec<_> = seq_w.iter().filter(|w| &w.fn_name == fn_name).collect();
        if filtered.len() >= 2 {
            let ins: Vec<Vec<i64>> = filtered.iter().map(|w| w.input.clone()).collect();
            let outs: Vec<i64> = filtered.iter().map(|w| w.expected).collect();
            let pairs: Vec<(Vec<i64>, i64)> = ins.iter().cloned().zip(outs.iter().copied()).collect();
            if let Some(r) = discover_composed_seq_fn(fn_name, &ins, &outs) {
                return Some((r.rust_fn, "compose_synth"));
            }
            if let Some(r) = discover_kadane_fn(fn_name, &pairs) {
                return Some((r.rust_fn, "num_kadane_synth"));
            }
        }
    }

    None
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn build_models_list_json(default_model: &str) -> Value {
    json!({
        "object": "list",
        "data": [
            {
                "id": default_model,
                "object": "model",
                "created": now_unix_secs(),
                "owned_by": "g0verm3nt",
                "zdr": true,
                "training": false
            }
        ]
    })
}

pub fn build_openai_completion_json(
    id: &str,
    model: &str,
    content: &str,
    prompt_tokens: u64,
    completion_tokens: u64,
    finish_reason: &str,
) -> Value {
    json!({
        "id": id,
        "object": "chat.completion",
        "created": now_unix_secs(),
        "model": model,
        "choices": [
            {
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": content
                },
                "finish_reason": finish_reason
            }
        ],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": prompt_tokens.saturating_add(completion_tokens)
        }
    })
}

pub fn build_openai_sse_body(
    id: &str,
    model: &str,
    content: &str,
    finish_reason: &str,
) -> Zeroizing<Vec<u8>> {
    let created = now_unix_secs();
    let chunk1 = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": { "role": "assistant", "content": content },
            "finish_reason": null
        }]
    });
    let chunk2 = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": finish_reason
        }]
    });
    let mut out = Zeroizing::new(Vec::new());
    out.extend_from_slice(format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n").as_bytes());
    out
}

fn parse_http_url(url: &str) -> Result<(String, u16, String), ProxyError> {
    let Some(rest) = url.strip_prefix("http://") else {
        return Err(ProxyError::UnsupportedScheme);
    };
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/v1/chat/completions"),
    };
    let (host, port) = if let Some(after) = authority.strip_prefix('[') {
        let end = after.find(']').ok_or(ProxyError::InvalidResponse)?;
        let h = &after[..end];
        let tail = &after[end + 1..];
        let p = if let Some(port_s) = tail.strip_prefix(':') {
            port_s.parse::<u16>().map_err(|_| ProxyError::InvalidResponse)?
        } else {
            80
        };
        (format!("[{h}]"), p)
    } else if let Some((h, port_s)) = authority.rsplit_once(':') {
        let p = port_s.parse::<u16>().map_err(|_| ProxyError::InvalidResponse)?;
        (h.to_string(), p)
    } else {
        (authority.to_string(), 80)
    };
    Ok((host, port, path.to_string()))
}

fn decode_chunked_body(raw: &[u8]) -> Result<Zeroizing<Vec<u8>>, ProxyError> {
    let mut out = Zeroizing::new(Vec::new());
    let mut pos = 0usize;
    while pos < raw.len() {
        let rel_end = raw[pos..]
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or(ProxyError::InvalidResponse)?;
        let size_line = std::str::from_utf8(&raw[pos..pos + rel_end])
            .map_err(|_| ProxyError::InvalidResponse)?;
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(hex_part, 16).map_err(|_| ProxyError::InvalidResponse)?;
        pos += rel_end + 2;
        if size == 0 {
            break;
        }
        if pos + size > raw.len() {
            return Err(ProxyError::InvalidResponse);
        }
        out.extend_from_slice(&raw[pos..pos + size]);
        pos += size;
        if raw.get(pos..pos + 2) == Some(b"\r\n") {
            pos += 2;
        }
    }
    Ok(out)
}

async fn post_upstream_json(
    endpoint_url: &str,
    api_key: Option<&Zeroizing<String>>,
    payload: &Value,
) -> Result<(u16, String, Zeroizing<Vec<u8>>), ProxyError> {
    let (host, port, path) = parse_http_url(endpoint_url)?;
    let addr = format!("{host}:{port}");
    let body = Zeroizing::new(serde_json::to_vec(payload).map_err(|_| ProxyError::InvalidResponse)?);

    let mut req_bytes = Zeroizing::new(Vec::with_capacity(body.len() + 256));
    let auth_line = match api_key {
        Some(k) => format!("Authorization: Bearer {}\r\n", k.as_str()),
        None => String::new(),
    };
    req_bytes.extend_from_slice(
        format!(
            "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n{auth_line}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .as_bytes(),
    );
    req_bytes.extend_from_slice(&body);

    let mut stream = tokio::time::timeout(
        Duration::from_secs(UPSTREAM_TIMEOUT_SECS),
        TcpStream::connect(&addr),
    )
    .await
    .map_err(|_| ProxyError::Transport("connect timeout".to_string()))?
    .map_err(|e| ProxyError::Transport(format!("connect failed: {e}")))?;

    tokio::time::timeout(
        Duration::from_secs(UPSTREAM_TIMEOUT_SECS),
        async {
            stream.write_all(&req_bytes).await?;
            stream.flush().await
        },
    )
    .await
    .map_err(|_| ProxyError::Transport("write timeout".to_string()))?
    .map_err(|e| ProxyError::Transport(format!("write failed: {e}")))?;

    let mut raw = Zeroizing::new(Vec::new());
    let mut buf = Zeroizing::new([0u8; 8192]);
    loop {
        let n = tokio::time::timeout(
            Duration::from_secs(UPSTREAM_TIMEOUT_SECS),
            stream.read(&mut buf[..]),
        )
        .await
        .map_err(|_| ProxyError::Transport("read timeout".to_string()))?
        .map_err(|e| ProxyError::Transport(format!("read failed: {e}")))?;
        if n == 0 {
            break;
        }
        if raw.len().saturating_add(n) > MAX_UPSTREAM_RESPONSE_BYTES {
            return Err(ProxyError::Transport("upstream response too large".to_string()));
        }
        raw.extend_from_slice(&buf[..n]);
    }

    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or(ProxyError::InvalidResponse)?;
    let hdr_str = std::str::from_utf8(&raw[..split]).map_err(|_| ProxyError::InvalidResponse)?;
    let status = hdr_str
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or(ProxyError::InvalidResponse)?;
    let mut is_chunked = false;
    let mut content_type = String::from("application/json");
    for line in hdr_str.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vl = v.trim();
            if kl == "transfer-encoding" && vl.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            } else if kl == "content-type" {
                content_type = vl.to_string();
            }
        }
    }
    let body_raw = &raw[split + 4..];
    let body_out = if is_chunked {
        decode_chunked_body(body_raw)?
    } else {
        Zeroizing::new(body_raw.to_vec())
    };
    Ok((status, content_type, body_out))
}

/// Full amplified ZDR chat completion pipeline (strictly in volatile RAM).
pub async fn handle_chat_completion(
    req_body: &[u8],
    cfg: &UpstreamOpenAiConfig,
    privacy: PrivacyPolicy,
) -> Result<ProxyResponse, ProxyError> {
    let mut req_json: Value =
        serde_json::from_slice(req_body).map_err(|_| ProxyError::InvalidResponse)?;
    let stream = req_json
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let model = req_json
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&cfg.default_model)
        .to_string();

    // 1. KV-cache-safe tool output compaction (preserves system/developer messages verbatim).
    let chars_saved = req_json
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .map(|msgs| compact_openai_messages(msgs))
        .unwrap_or(0);
    let tokens_saved = (chars_saved / 4) as u64;

    // 2. Turn-0 deterministic Aessence 0-token synthesis intercept (non-tool requests only).
    if let Some((code, family)) = try_zero_token_chat_intercept(&req_json) {
        let id = format!("chatcmpl-aess-{}", now_unix_secs());
        let route = format!("zero_token_synth:{family}");
        let est_saved = tokens_saved.saturating_add((code.len() / 4).max(1) as u64);
        if stream {
            let sse = build_openai_sse_body(&id, &model, &code, "stop");
            return Ok(ProxyResponse {
                status: 200,
                content_type: "text/event-stream",
                body: sse,
                route,
                zero_token_hit: true,
                truncation_escalated: false,
                prompt_tokens: 0,
                completion_tokens: 0,
                tokens_saved: est_saved,
            });
        }
        let payload = build_openai_completion_json(&id, &model, &code, 0, 0, "stop");
        let body = Zeroizing::new(serde_json::to_vec(&payload).map_err(|_| ProxyError::InvalidResponse)?);
        return Ok(ProxyResponse {
            status: 200,
            content_type: "application/json",
            body,
            route,
            zero_token_hit: true,
            truncation_escalated: false,
            prompt_tokens: 0,
            completion_tokens: 0,
            tokens_saved: est_saved,
        });
    }

    // 3. Validate upstream URL against T4 SSRF egress guard.
    let endpoint_url = cfg
        .endpoint_url
        .as_deref()
        .ok_or(ProxyError::UpstreamNotConfigured)?;
    crate::egress::validate_egress_url(endpoint_url, cfg.allow_loopback)
        .map_err(|e| ProxyError::EgressBlocked(e.to_string()))?;

    // 4. Inject ZDR / anti-data-collection provider preferences when strict privacy is active.
    if cfg.inject_zdr_provider_prefs && !privacy.allow_upstream_data_collection {
        let obj = req_json
            .as_object_mut()
            .ok_or(ProxyError::InvalidResponse)?;
        let provider_entry = obj
            .entry("provider".to_string())
            .or_insert_with(|| json!({}));
        if let Some(pobj) = provider_entry.as_object_mut() {
            pobj.insert("data_collection".to_string(), json!("deny"));
            if privacy.zero_data_retention {
                pobj.insert("zdr".to_string(), json!(true));
            }
        }
    }

    let (mut status, mut ct, mut body) =
        post_upstream_json(endpoint_url, cfg.api_key.as_ref(), &req_json).await?;
    let mut route = "upstream".to_string();
    let mut truncation_escalated = false;
    let (mut pt, mut ct_tok) = (0u64, 0u64);

    if !stream
        && (200..300).contains(&status)
        && let Ok(parsed) = serde_json::from_slice::<Value>(&body)
    {
        pt = parsed
            .pointer("/usage/prompt_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        ct_tok = parsed
            .pointer("/usage/completion_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let finish_reason = parsed
            .pointer("/choices/0/finish_reason")
            .and_then(Value::as_str)
            .unwrap_or("");
        if finish_reason == "length" && cfg.enable_truncation_escalation {
            let cur_max = req_json
                .get("max_tokens")
                .and_then(Value::as_u64)
                .map(|v| v as u32)
                .filter(|&v| v > 0)
                .unwrap_or(1024);
            let new_max = cur_max.max(512).saturating_mul(2).min(cfg.max_output_tokens_cap);
            if new_max > cur_max {
                req_json["max_tokens"] = json!(new_max);
                if let Some(msgs) = req_json.get_mut("messages").and_then(Value::as_array_mut) {
                    msgs.push(json!({
                        "role": "user",
                        "content": format!(
                            "Previous response was truncated at {cur_max} tokens. Limit raised to {new_max} tokens; return the complete, concise response."
                        )
                    }));
                }
                let (st2, ct2, body2) =
                    post_upstream_json(endpoint_url, cfg.api_key.as_ref(), &req_json).await?;
                status = st2;
                ct = ct2;
                body = body2;
                route = "upstream_trunc_continued".to_string();
                truncation_escalated = true;
                if let Ok(p2) = serde_json::from_slice::<Value>(&body) {
                    pt = pt.saturating_add(
                        p2.pointer("/usage/prompt_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                    );
                    ct_tok = ct_tok.saturating_add(
                        p2.pointer("/usage/completion_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                    );
                }
            }
        }
    }

    let resp_ct = if stream || ct.to_ascii_lowercase().contains("text/event-stream") {
        "text/event-stream"
    } else {
        "application/json"
    };

    Ok(ProxyResponse {
        status,
        content_type: resp_ct,
        body,
        route,
        zero_token_hit: false,
        truncation_escalated,
        prompt_tokens: pt,
        completion_tokens: ct_tok,
        tokens_saved,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compaction_elides_noisy_tool_output_and_preserves_system_prompt() {
        let sys_prompt = "You are a concise Rust coding assistant. Keep exact invariants.";
        let mut noisy = String::new();
        for i in 0..120 {
            noisy.push_str(&format!("   Compiling dep-{i} v0.1.0\n"));
        }
        noisy.push_str("error[E0308]: mismatched types\n  --> src/lib.rs:12:5\n");
        let mut messages = vec![
            json!({ "role": "system", "content": sys_prompt }),
            json!({ "role": "tool", "content": noisy }),
            json!({ "role": "tool", "content": format!("{noisy}note: extra line\n") }),
        ];
        let saved = compact_openai_messages(&mut messages);
        assert!(saved > 1000, "expected substantial compaction savings, got {saved}");
        assert_eq!(messages[0]["content"], sys_prompt);
        let t1 = messages[1]["content"].as_str().unwrap();
        assert!(t1.contains("error[E0308]"), "{t1}");
        assert!(!t1.contains("Compiling dep-50"));
    }

    #[test]
    fn turn0_intercept_synthesizes_gcd_and_parse_port_at_zero_tokens() {
        let gcd_req = json!({
            "model": "qwen4-35b-a3b",
            "messages": [{
                "role": "user",
                "content": "#[test] fn t_gcd() { assert_eq!(gcd(12, 18), 6); assert_eq!(gcd(7, 5), 1); assert_eq!(gcd(0, 9), 9); }"
            }]
        });
        let (code, fam) = try_zero_token_chat_intercept(&gcd_req).expect("should synthesize gcd");
        assert_eq!(fam, "num_synth");
        assert!(code.contains("pub fn gcd"), "{code}");

        let port_req = json!({
            "model": "qwen4-35b-a3b",
            "messages": [{
                "role": "user",
                "content": "#[test] fn t_port() { assert_eq!(parse_port(\"0\"), None); assert_eq!(parse_port(\"1\"), Some(1)); assert_eq!(parse_port(\"8080\"), Some(8080)); assert_eq!(parse_port(\"65535\"), Some(65535)); assert_eq!(parse_port(\"65536\"), None); assert_eq!(parse_port(\"abc\"), None); }"
            }]
        });
        let (code2, fam2) =
            try_zero_token_chat_intercept(&port_req).expect("should synthesize parse_port");
        assert_eq!(fam2, "str_synth");
        assert!(code2.contains("pub fn parse_port"), "{code2}");

        // Never intercept when harness tools are active.
        let with_tools = json!({
            "model": "qwen4-35b-a3b",
            "tools": [{ "type": "function", "function": { "name": "bash" } }],
            "messages": gcd_req["messages"]
        });
        assert!(try_zero_token_chat_intercept(&with_tools).is_none());
    }
}
