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
use std::io::{Read as _, Write as _};
use std::net::ToSocketAddrs;
use std::sync::{Arc, Mutex};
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
const MAX_UPSTREAM_HEADER_BYTES: usize = 64 * 1024;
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
    #[error("unsupported upstream scheme (only http:// and https:// supported)")]
    UnsupportedScheme,
    #[error("upstream transport error: {0}")]
    Transport(String),
    #[error("invalid upstream response")]
    InvalidResponse,
}

/// Response body returned by [`handle_chat_completion`], kept strictly in volatile RAM.
pub enum ProxyBody {
    Buffered(Zeroizing<Vec<u8>>),
    Stream(tokio::sync::mpsc::Receiver<Zeroizing<Vec<u8>>>),
}

/// Result of handling one `POST /v1/chat/completions` request in volatile RAM.
pub struct ProxyResponse {
    pub status: u16,
    pub content_type: String,
    pub body: ProxyBody,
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

/// Parse an upstream OpenAI-compatible URL into `(is_https, host, port, path)`.
///
/// Supports default ports `80` (`http://`) and `443` (`https://`), explicit ports, and bracketed
/// IPv6 literals.
pub fn parse_upstream_url(url: &str) -> Result<(bool, String, u16, String), ProxyError> {
    let trimmed = url.trim();
    let (is_https, rest) = if trimmed.len() >= 8 && trimmed[..8].eq_ignore_ascii_case("https://") {
        (true, &trimmed[8..])
    } else if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("http://") {
        (false, &trimmed[7..])
    } else {
        return Err(ProxyError::UnsupportedScheme);
    };
    let default_port = if is_https { 443 } else { 80 };
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/v1/chat/completions"),
    };
    if authority.is_empty() {
        return Err(ProxyError::InvalidResponse);
    }
    let (host, port) = if let Some(after) = authority.strip_prefix('[') {
        let end = after.find(']').ok_or(ProxyError::InvalidResponse)?;
        let h = &after[..end];
        if h.is_empty() {
            return Err(ProxyError::InvalidResponse);
        }
        let tail = &after[end + 1..];
        let p = if tail.is_empty() {
            default_port
        } else if let Some(port_s) = tail.strip_prefix(':') {
            port_s.parse::<u16>().map_err(|_| ProxyError::InvalidResponse)?
        } else {
            return Err(ProxyError::InvalidResponse);
        };
        (format!("[{h}]"), p)
    } else if let Some((h, port_s)) = authority.rsplit_once(':') {
        if h.is_empty() {
            return Err(ProxyError::InvalidResponse);
        }
        let p = port_s.parse::<u16>().map_err(|_| ProxyError::InvalidResponse)?;
        (h.to_string(), p)
    } else {
        (authority.to_string(), default_port)
    };
    Ok((is_https, host, port, path.to_string()))
}

/// Build a `rustls` TLS client configuration backed by Mozilla `webpki-roots` and `ring`.
pub fn build_tls_client_config() -> Result<Arc<rustls::ClientConfig>, ProxyError> {
    let root_store =
        rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| ProxyError::Transport(format!("tls config error: {e}")))?
        .with_root_certificates(root_store)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkDecodeState {
    ReadingSizeLine,
    ReadingData { remaining: usize },
    ReadingDataCrLf,
    ReadingTrailers,
    Done,
}

struct ChunkedDecoder {
    buf: Zeroizing<Vec<u8>>,
    state: ChunkDecodeState,
}

impl ChunkedDecoder {
    fn new() -> Self {
        Self {
            buf: Zeroizing::new(Vec::new()),
            state: ChunkDecodeState::ReadingSizeLine,
        }
    }

    fn feed(&mut self, input: &[u8]) -> Result<(Zeroizing<Vec<u8>>, bool), ProxyError> {
        if !input.is_empty() {
            self.buf.extend_from_slice(input);
        }
        let mut out = Zeroizing::new(Vec::new());
        loop {
            match self.state {
                ChunkDecodeState::ReadingSizeLine => {
                    let Some(rel_end) = self.buf.windows(2).position(|w| w == b"\r\n") else {
                        break;
                    };
                    let size = {
                        let size_line = std::str::from_utf8(&self.buf[..rel_end])
                            .map_err(|_| ProxyError::InvalidResponse)?;
                        let hex_part = size_line.split(';').next().unwrap_or("").trim();
                        usize::from_str_radix(hex_part, 16)
                            .map_err(|_| ProxyError::InvalidResponse)?
                    };
                    self.buf.drain(..rel_end + 2);
                    if size == 0 {
                        self.state = ChunkDecodeState::ReadingTrailers;
                    } else {
                        self.state = ChunkDecodeState::ReadingData { remaining: size };
                    }
                }
                ChunkDecodeState::ReadingData { remaining } => {
                    if self.buf.is_empty() {
                        break;
                    }
                    let take = remaining.min(self.buf.len());
                    out.extend_from_slice(&self.buf[..take]);
                    self.buf.drain(..take);
                    if take == remaining {
                        self.state = ChunkDecodeState::ReadingDataCrLf;
                    } else {
                        self.state = ChunkDecodeState::ReadingData {
                            remaining: remaining - take,
                        };
                        break;
                    }
                }
                ChunkDecodeState::ReadingDataCrLf => {
                    if self.buf.len() < 2 {
                        break;
                    }
                    if &self.buf[..2] != b"\r\n" {
                        return Err(ProxyError::InvalidResponse);
                    }
                    self.buf.drain(..2);
                    self.state = ChunkDecodeState::ReadingSizeLine;
                }
                ChunkDecodeState::ReadingTrailers => {
                    let Some(rel_end) = self.buf.windows(2).position(|w| w == b"\r\n") else {
                        break;
                    };
                    self.buf.drain(..rel_end + 2);
                    if rel_end == 0 {
                        self.state = ChunkDecodeState::Done;
                        break;
                    }
                }
                ChunkDecodeState::Done => break,
            }
        }
        Ok((out, self.state == ChunkDecodeState::Done))
    }
}

struct ParsedUpstreamHeaders {
    status: u16,
    content_type: String,
    is_chunked: bool,
    content_length: Option<usize>,
}

fn parse_response_headers(
    hdr_bytes: &[u8],
    default_ct: &str,
) -> Result<ParsedUpstreamHeaders, ProxyError> {
    let hdr_str = std::str::from_utf8(hdr_bytes).map_err(|_| ProxyError::InvalidResponse)?;
    let status = hdr_str
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or(ProxyError::InvalidResponse)?;
    let mut is_chunked = false;
    let mut content_type = default_ct.to_string();
    let mut content_length = None;
    for line in hdr_str.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vl = v.trim();
            if kl == "transfer-encoding" && vl.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            } else if kl == "content-type" && !vl.is_empty() {
                content_type = vl.to_string();
            } else if kl == "content-length"
                && let Ok(cl) = vl.parse::<usize>()
            {
                content_length = Some(cl);
            }
        }
    }
    Ok(ParsedUpstreamHeaders {
        status,
        content_type,
        is_chunked,
        content_length,
    })
}

enum StreamFraming {
    Chunked(ChunkedDecoder),
    ContentLength { remaining: usize },
    UntilEof,
}

impl StreamFraming {
    fn from_headers(hdrs: &ParsedUpstreamHeaders) -> Self {
        if hdrs.is_chunked {
            Self::Chunked(ChunkedDecoder::new())
        } else if let Some(cl) = hdrs.content_length {
            Self::ContentLength { remaining: cl }
        } else {
            Self::UntilEof
        }
    }

    fn is_finished_before_read(&self) -> bool {
        matches!(
            self,
            Self::Chunked(d) if d.state == ChunkDecodeState::Done
        ) || matches!(self, Self::ContentLength { remaining: 0 })
    }

    fn process(&mut self, bytes: &[u8]) -> Result<(Zeroizing<Vec<u8>>, bool), ProxyError> {
        match self {
            Self::Chunked(dec) => dec.feed(bytes),
            Self::ContentLength { remaining } => {
                let take = (*remaining).min(bytes.len());
                *remaining -= take;
                Ok((Zeroizing::new(bytes[..take].to_vec()), *remaining == 0))
            }
            Self::UntilEof => Ok((Zeroizing::new(bytes.to_vec()), false)),
        }
    }
}

fn decode_chunked_body(raw: &[u8]) -> Result<Zeroizing<Vec<u8>>, ProxyError> {
    let mut dec = ChunkedDecoder::new();
    let (out, _) = dec.feed(raw)?;
    if !matches!(
        dec.state,
        ChunkDecodeState::ReadingTrailers | ChunkDecodeState::Done
    ) {
        return Err(ProxyError::InvalidResponse);
    }
    Ok(out)
}

fn build_upstream_http_request(
    is_https: bool,
    host: &str,
    port: u16,
    path: &str,
    api_key: Option<&Zeroizing<String>>,
    payload: &Value,
) -> Result<Zeroizing<Vec<u8>>, ProxyError> {
    let body = Zeroizing::new(serde_json::to_vec(payload).map_err(|_| ProxyError::InvalidResponse)?);
    let host_header = if (is_https && port == 443) || (!is_https && port == 80) {
        host.to_string()
    } else {
        format!("{host}:{port}")
    };
    let mut req_bytes = Zeroizing::new(Vec::with_capacity(body.len() + 256));
    let auth_line = match api_key {
        Some(k) => format!("Authorization: Bearer {}\r\n", k.as_str()),
        None => String::new(),
    };
    req_bytes.extend_from_slice(
        format!(
            "POST {path} HTTP/1.1\r\nHost: {host_header}\r\nContent-Type: application/json\r\n{auth_line}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .as_bytes(),
    );
    req_bytes.extend_from_slice(&body);
    Ok(req_bytes)
}

fn resolve_server_name(host: &str) -> Result<rustls::pki_types::ServerName<'static>, ProxyError> {
    let host_unbracketed = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    rustls::pki_types::ServerName::try_from(host_unbracketed.to_string())
        .map_err(|e| ProxyError::Transport(format!("invalid TLS server name: {e}")))
}

fn connect_tcp_blocking_timeout(
    addr: &str,
    timeout: Duration,
) -> Result<std::net::TcpStream, ProxyError> {
    let addrs: Vec<std::net::SocketAddr> = addr
        .to_socket_addrs()
        .map_err(|e| ProxyError::Transport(format!("dns resolve failed: {e}")))?
        .collect();
    if addrs.is_empty() {
        return Err(ProxyError::Transport("dns resolved zero addresses".to_string()));
    }
    let mut last_err = None;
    for sock_addr in addrs {
        match std::net::TcpStream::connect_timeout(&sock_addr, timeout) {
            Ok(s) => return Ok(s),
            Err(e) => last_err = Some(e),
        }
    }
    Err(ProxyError::Transport(format!(
        "connect failed: {}",
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unknown error".to_string())
    )))
}

fn connect_tls_blocking(
    host: &str,
    port: u16,
    req_bytes: &[u8],
) -> Result<rustls::StreamOwned<rustls::ClientConnection, std::net::TcpStream>, ProxyError> {
    let tls_cfg = build_tls_client_config()?;
    let server_name = resolve_server_name(host)?;
    let addr = format!("{host}:{port}");
    let timeout = Duration::from_secs(UPSTREAM_TIMEOUT_SECS);
    let tcp = connect_tcp_blocking_timeout(&addr, timeout)?;
    tcp.set_read_timeout(Some(timeout))
        .map_err(|e| ProxyError::Transport(format!("set_read_timeout failed: {e}")))?;
    tcp.set_write_timeout(Some(timeout))
        .map_err(|e| ProxyError::Transport(format!("set_write_timeout failed: {e}")))?;
    let conn = rustls::ClientConnection::new(tls_cfg, server_name)
        .map_err(|e| ProxyError::Transport(format!("tls init failed: {e}")))?;
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    tls.write_all(req_bytes)
        .map_err(|e| ProxyError::Transport(format!("tls write failed: {e}")))?;
    tls.flush()
        .map_err(|e| ProxyError::Transport(format!("tls flush failed: {e}")))?;
    Ok(tls)
}

async fn read_headers_async(
    stream: &mut TcpStream,
    default_ct: &str,
) -> Result<(ParsedUpstreamHeaders, Zeroizing<Vec<u8>>), ProxyError> {
    let mut hdr_buf = Zeroizing::new(Vec::with_capacity(1024));
    let mut buf = Zeroizing::new([0u8; 4096]);
    let split = loop {
        if let Some(pos) = hdr_buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if hdr_buf.len() >= MAX_UPSTREAM_HEADER_BYTES {
            return Err(ProxyError::InvalidResponse);
        }
        let n = tokio::time::timeout(
            Duration::from_secs(UPSTREAM_TIMEOUT_SECS),
            stream.read(&mut buf[..]),
        )
        .await
        .map_err(|_| ProxyError::Transport("read timeout".to_string()))?
        .map_err(|e| ProxyError::Transport(format!("read failed: {e}")))?;
        if n == 0 {
            return Err(ProxyError::InvalidResponse);
        }
        hdr_buf.extend_from_slice(&buf[..n]);
    };
    let parsed = parse_response_headers(&hdr_buf[..split], default_ct)?;
    let leftover = Zeroizing::new(hdr_buf[split + 4..].to_vec());
    Ok((parsed, leftover))
}

fn read_headers_blocking<R: std::io::Read>(
    reader: &mut R,
    default_ct: &str,
) -> Result<(ParsedUpstreamHeaders, Zeroizing<Vec<u8>>), ProxyError> {
    let mut hdr_buf = Zeroizing::new(Vec::with_capacity(1024));
    let mut buf = Zeroizing::new([0u8; 4096]);
    let split = loop {
        if let Some(pos) = hdr_buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if hdr_buf.len() >= MAX_UPSTREAM_HEADER_BYTES {
            return Err(ProxyError::InvalidResponse);
        }
        let n = reader
            .read(&mut buf[..])
            .map_err(|e| ProxyError::Transport(format!("tls read failed: {e}")))?;
        if n == 0 {
            return Err(ProxyError::InvalidResponse);
        }
        hdr_buf.extend_from_slice(&buf[..n]);
    };
    let parsed = parse_response_headers(&hdr_buf[..split], default_ct)?;
    let leftover = Zeroizing::new(hdr_buf[split + 4..].to_vec());
    Ok((parsed, leftover))
}

async fn post_upstream_json(
    endpoint_url: &str,
    api_key: Option<&Zeroizing<String>>,
    payload: &Value,
) -> Result<(u16, String, Zeroizing<Vec<u8>>), ProxyError> {
    let (is_https, host, port, path) = parse_upstream_url(endpoint_url)?;
    let req_bytes = build_upstream_http_request(is_https, &host, port, &path, api_key, payload)?;

    if is_https {
        return tokio::time::timeout(
            Duration::from_secs(UPSTREAM_TIMEOUT_SECS),
            tokio::task::spawn_blocking(move || {
                let mut tls = connect_tls_blocking(&host, port, &req_bytes)?;
                let (hdrs, leftover) = read_headers_blocking(&mut tls, "application/json")?;
                let mut body_raw = leftover;
                let mut buf = Zeroizing::new([0u8; 8192]);
                if hdrs.is_chunked || hdrs.content_length.is_none_or(|cl| body_raw.len() < cl) {
                    loop {
                        if let Some(cl) = hdrs.content_length
                            && !hdrs.is_chunked
                            && body_raw.len() >= cl
                        {
                            break;
                        }
                        let n = tls
                            .read(&mut buf[..])
                            .map_err(|e| ProxyError::Transport(format!("tls read failed: {e}")))?;
                        if n == 0 {
                            break;
                        }
                        if body_raw.len().saturating_add(n) > MAX_UPSTREAM_RESPONSE_BYTES {
                            return Err(ProxyError::Transport(
                                "upstream response too large".to_string(),
                            ));
                        }
                        body_raw.extend_from_slice(&buf[..n]);
                    }
                }
                let body_out = if hdrs.is_chunked {
                    decode_chunked_body(&body_raw)?
                } else if let Some(cl) = hdrs.content_length {
                    let end = cl.min(body_raw.len());
                    Zeroizing::new(body_raw[..end].to_vec())
                } else {
                    body_raw
                };
                Ok((hdrs.status, hdrs.content_type, body_out))
            }),
        )
        .await
        .map_err(|_| ProxyError::Transport("https request timeout".to_string()))?
        .map_err(|e| ProxyError::Transport(format!("https task join failed: {e}")))?;
    }

    let addr = format!("{host}:{port}");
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

    let (hdrs, leftover) = read_headers_async(&mut stream, "application/json").await?;
    let mut body_raw = leftover;
    let mut buf = Zeroizing::new([0u8; 8192]);
    if hdrs.is_chunked || hdrs.content_length.is_none_or(|cl| body_raw.len() < cl) {
        loop {
            if let Some(cl) = hdrs.content_length
                && !hdrs.is_chunked
                && body_raw.len() >= cl
            {
                break;
            }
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
            if body_raw.len().saturating_add(n) > MAX_UPSTREAM_RESPONSE_BYTES {
                return Err(ProxyError::Transport("upstream response too large".to_string()));
            }
            body_raw.extend_from_slice(&buf[..n]);
        }
    }
    let body_out = if hdrs.is_chunked {
        decode_chunked_body(&body_raw)?
    } else if let Some(cl) = hdrs.content_length {
        let end = cl.min(body_raw.len());
        Zeroizing::new(body_raw[..end].to_vec())
    } else {
        body_raw
    };
    Ok((hdrs.status, hdrs.content_type, body_out))
}

async fn post_upstream_sse_stream(
    endpoint_url: &str,
    api_key: Option<&Zeroizing<String>>,
    payload: &Value,
) -> Result<(u16, String, tokio::sync::mpsc::Receiver<Zeroizing<Vec<u8>>>), ProxyError> {
    let (is_https, host, port, path) = parse_upstream_url(endpoint_url)?;
    let req_bytes = build_upstream_http_request(is_https, &host, port, &path, api_key, payload)?;
    let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel::<Zeroizing<Vec<u8>>>(64);

    if is_https {
        let (head_tx, head_rx) =
            tokio::sync::oneshot::channel::<Result<(u16, String), ProxyError>>();
        tokio::task::spawn_blocking(move || {
            let mut tls = match connect_tls_blocking(&host, port, &req_bytes) {
                Ok(t) => t,
                Err(e) => {
                    let _ = head_tx.send(Err(e));
                    return;
                }
            };
            let (hdrs, leftover) = match read_headers_blocking(&mut tls, "text/event-stream") {
                Ok(v) => v,
                Err(e) => {
                    let _ = head_tx.send(Err(e));
                    return;
                }
            };
            if head_tx
                .send(Ok((hdrs.status, hdrs.content_type.clone())))
                .is_err()
            {
                return;
            }
            let mut framing = StreamFraming::from_headers(&hdrs);
            if !leftover.is_empty() {
                match framing.process(&leftover) {
                    Ok((out, done)) => {
                        if !out.is_empty() && chunk_tx.blocking_send(out).is_err() {
                            return;
                        }
                        if done {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            }
            if framing.is_finished_before_read() {
                return;
            }
            let mut buf = Zeroizing::new([0u8; 8192]);
            loop {
                let n = match tls.read(&mut buf[..]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                match framing.process(&buf[..n]) {
                    Ok((out, done)) => {
                        if !out.is_empty() && chunk_tx.blocking_send(out).is_err() {
                            break;
                        }
                        if done {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        let (status, content_type) = tokio::time::timeout(
            Duration::from_secs(UPSTREAM_TIMEOUT_SECS),
            head_rx,
        )
        .await
        .map_err(|_| ProxyError::Transport("https stream header timeout".to_string()))?
        .map_err(|_| ProxyError::Transport("https stream task aborted".to_string()))??;

        return Ok((status, content_type, chunk_rx));
    }

    let addr = format!("{host}:{port}");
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

    let (hdrs, leftover) = read_headers_async(&mut stream, "text/event-stream").await?;
    let status = hdrs.status;
    let content_type = hdrs.content_type.clone();
    let mut framing = StreamFraming::from_headers(&hdrs);

    tokio::spawn(async move {
        if !leftover.is_empty() {
            match framing.process(&leftover) {
                Ok((out, done)) => {
                    if !out.is_empty() && chunk_tx.send(out).await.is_err() {
                        return;
                    }
                    if done {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
        if framing.is_finished_before_read() {
            return;
        }
        let mut buf = Zeroizing::new([0u8; 8192]);
        loop {
            let read_res = tokio::time::timeout(
                Duration::from_secs(UPSTREAM_TIMEOUT_SECS),
                stream.read(&mut buf[..]),
            )
            .await;
            let n = match read_res {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                Ok(Ok(n)) => n,
            };
            match framing.process(&buf[..n]) {
                Ok((out, done)) => {
                    if !out.is_empty() && chunk_tx.send(out).await.is_err() {
                        break;
                    }
                    if done {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    Ok((status, content_type, chunk_rx))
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
                content_type: "text/event-stream".to_string(),
                body: ProxyBody::Buffered(sse),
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
            content_type: "application/json".to_string(),
            body: ProxyBody::Buffered(body),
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

    if stream {
        let (status, ct, rx) =
            post_upstream_sse_stream(endpoint_url, cfg.api_key.as_ref(), &req_json).await?;
        return Ok(ProxyResponse {
            status,
            content_type: ct,
            body: ProxyBody::Stream(rx),
            route: "upstream_sse".to_string(),
            zero_token_hit: false,
            truncation_escalated: false,
            prompt_tokens: 0,
            completion_tokens: 0,
            tokens_saved,
        });
    }

    let (mut status, mut ct, mut body) =
        post_upstream_json(endpoint_url, cfg.api_key.as_ref(), &req_json).await?;
    let mut route = "upstream".to_string();
    let mut truncation_escalated = false;
    let (mut pt, mut ct_tok) = (0u64, 0u64);

    if (200..300).contains(&status)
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

    let resp_ct = if ct.to_ascii_lowercase().contains("text/event-stream") {
        "text/event-stream".to_string()
    } else if !ct.is_empty() {
        ct
    } else {
        "application/json".to_string()
    };

    Ok(ProxyResponse {
        status,
        content_type: resp_ct,
        body: ProxyBody::Buffered(body),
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

    #[tokio::test]
    async fn https_url_parsing_and_tls_client_config_build_cleanly() {
        assert_eq!(
            parse_upstream_url("http://example.com").unwrap(),
            (false, "example.com".to_string(), 80, "/v1/chat/completions".to_string())
        );
        assert_eq!(
            parse_upstream_url("https://openrouter.ai/api/v1/chat/completions").unwrap(),
            (
                true,
                "openrouter.ai".to_string(),
                443,
                "/api/v1/chat/completions".to_string()
            )
        );
        assert_eq!(
            parse_upstream_url("https://api.example.com:8443/v1").unwrap(),
            (true, "api.example.com".to_string(), 8443, "/v1".to_string())
        );
        assert_eq!(
            parse_upstream_url("https://[2001:db8::1]/v1").unwrap(),
            (true, "[2001:db8::1]".to_string(), 443, "/v1".to_string())
        );
        assert_eq!(
            parse_upstream_url("http://[::1]:8080/v1/chat/completions").unwrap(),
            (false, "[::1]".to_string(), 8080, "/v1/chat/completions".to_string())
        );
        assert!(matches!(
            parse_upstream_url("ftp://example.com/v1"),
            Err(ProxyError::UnsupportedScheme)
        ));
        assert!(build_tls_client_config().is_ok());

        // Verify ServerName resolution works for DNS names and IPv4/IPv6 addresses.
        assert!(resolve_server_name("openrouter.ai").is_ok());
        assert!(resolve_server_name("93.184.216.34").is_ok());
        assert!(resolve_server_name("[2001:db8::1]").is_ok());

        // Verify SSRF rejection for https:// metadata and loopback targets when allow_loopback == false.
        let req_bytes = serde_json::to_vec(&json!({
            "messages": [{ "role": "user", "content": "hello" }]
        }))
        .unwrap();

        let meta_cfg = UpstreamOpenAiConfig {
            endpoint_url: Some("https://169.254.169.254/v1".to_string()),
            allow_loopback: false,
            ..UpstreamOpenAiConfig::default()
        };
        let err_meta =
            handle_chat_completion(&req_bytes, &meta_cfg, PrivacyPolicy::strict_zdr()).await;
        assert!(matches!(err_meta, Err(ProxyError::EgressBlocked(_))));

        let loopback_cfg = UpstreamOpenAiConfig {
            endpoint_url: Some("https://127.0.0.1:443/v1".to_string()),
            allow_loopback: false,
            ..UpstreamOpenAiConfig::default()
        };
        let err_loopback =
            handle_chat_completion(&req_bytes, &loopback_cfg, PrivacyPolicy::strict_zdr()).await;
        assert!(matches!(err_loopback, Err(ProxyError::EgressBlocked(_))));
    }
}
