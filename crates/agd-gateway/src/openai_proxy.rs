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

use std::collections::{BTreeMap, HashMap};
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
    pub responses_endpoint_url: Option<String>,
    pub api_key: Option<Zeroizing<String>>,
    pub default_model: String,
    pub fast_model: Option<String>,
    pub fast_endpoint_url: Option<String>,
    pub fast_api_key: Option<Zeroizing<String>>,
    pub allow_loopback: bool,
    pub inject_zdr_provider_prefs: bool,
    pub inject_prompt_cache_key: bool,
    pub enable_truncation_escalation: bool,
    pub enable_speculative_cascade: bool,
    pub max_output_tokens_cap: u32,
    pub upstream_providers: Vec<crate::jepa_router::UpstreamProviderEntry>,
}

impl Default for UpstreamOpenAiConfig {
    fn default() -> Self {
        Self {
            endpoint_url: None,
            responses_endpoint_url: None,
            api_key: None,
            default_model: "qwen4-35b-a3b".to_string(),
            fast_model: None,
            fast_endpoint_url: None,
            fast_api_key: None,
            allow_loopback: false,
            inject_zdr_provider_prefs: true,
            inject_prompt_cache_key: true,
            enable_truncation_escalation: true,
            enable_speculative_cascade: true,
            max_output_tokens_cap: DEFAULT_MAX_OUTPUT_TOKENS_CAP,
            upstream_providers: Vec::new(),
        }
    }
}

impl std::fmt::Debug for UpstreamOpenAiConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpstreamOpenAiConfig")
            .field("endpoint_url", &self.endpoint_url)
            .field("responses_endpoint_url", &self.responses_endpoint_url)
            .field("has_api_key", &self.api_key.is_some())
            .field("default_model", &self.default_model)
            .field("fast_model", &self.fast_model)
            .field("allow_loopback", &self.allow_loopback)
            .field("inject_zdr_provider_prefs", &self.inject_zdr_provider_prefs)
            .field("inject_prompt_cache_key", &self.inject_prompt_cache_key)
            .field("enable_truncation_escalation", &self.enable_truncation_escalation)
            .field("enable_speculative_cascade", &self.enable_speculative_cascade)
            .field("max_output_tokens_cap", &self.max_output_tokens_cap)
            .finish()
    }
}

pub(crate) const CONCISE_DIRECTIVE: &str = "\nBe maximally concise: no preamble, no repeating the prompt, no post-edit recap; emit only tool calls or minimal final output. Batch independent read_file/edit_file/write_file/bash tool calls in parallel in one turn; when multiple loaded files have bugs or edits needed, fix all of them together in one batch; do not read test files unless a test fails. If extra self-testing is needed, run one combined verification command covering all edge cases and stop once it passes. Keep internal reasoning brief; do not restate file contents or requirements before calling tools.";

pub(crate) const BROAD_MIGRATION_HINT: &str = "\nFor migrations across >=6 files: edit shared core/types first, then run one concise Python codemod script via bash to update all remaining modules in one step, then run the test suite.";

/// Per-request routing/metering context (strictly content-free).
#[derive(Clone, Default)]
pub struct ProxyRequestMeta {
    pub tenant_id: String,
    pub auto_routing: bool,
    pub concise: bool,
    pub compact_out: bool,
    pub stabilize_prefix: bool,
    pub epistemic_guard: bool,
    pub auto_propagate: bool,
    pub max_context_tokens: Option<usize>,
    pub avoid_long_context_cliff: bool,
    pub dedup_calls: bool,
    pub tight_output: bool,
    pub adaptive_triage: bool,
    pub auto_verify: bool,
    pub plan_batch: bool,
    pub hedge_ms: Option<u64>,
    pub budget_conserve: bool,
    pub coherence_gate: bool,
    pub prune_tools: bool,
    pub clarify_ambiguous: bool,
    pub prefix_coalesce_ms: Option<u64>,
    pub virtual_tools: bool,
    pub enforce_compact_schema: bool,
    pub shadow_sample_rate: f64,
    pub gbnf_patch: bool,
    pub no_think_fast: bool,
    pub focus_slice: bool,
    pub zero_token_queries: bool,
    pub diag_automaton: bool,
    pub ssa_plan: bool,
    pub micro_schema: bool,
    pub auto_scout: bool,
    pub post_green: bool,
    pub prefix_pool: Option<Arc<crate::api_limits_v6::PrefixCoalescePool>>,
    pub session_tools: Option<Arc<crate::api_limits_v7::SessionToolState>>,
    pub router_calibrator: Option<Arc<crate::api_limits_v6::OnlineRouterCalibrator>>,
    pub shadow_tracker: Option<Arc<crate::api_limits_v8::ShadowEquivalenceTracker>>,
    pub endpoint_perf: Option<Arc<crate::api_limits_v11::EndpointPerfTracker>>,
    pub provider_health: Option<Arc<crate::api_limits_v4::ProviderHealthTracker>>,
    pub usage_ledger: Option<Arc<ZdrMeterLedger>>,
    pub shared_pool: Option<Arc<agd_aex::SharedPool>>,
}

/// Content-free per-tenant metering counters (zero prompts, zero completions, zero tool output).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZdrMeterSummary {
    pub requests_total: u64,
    pub zero_token_hits: u64,
    pub truncation_escalations: u64,
    pub prompt_tokens: u64,
    pub cached_prompt_tokens: u64,
    pub completion_tokens: u64,
    pub estimated_tokens_saved: u64,
}

/// In-memory content-free metering ledger for `POST /v1/chat/completions`, `/v1/messages`, and `/v1/responses`.
#[derive(Default)]
pub struct ZdrMeterLedger {
    tenants: Mutex<BTreeMap<String, ZdrMeterSummary>>,
    chars_per_token: Mutex<BTreeMap<String, f64>>,
    last_request_unix_secs: Mutex<BTreeMap<String, u64>>,
    gap_ema_secs: Mutex<BTreeMap<String, f64>>,
}

impl ZdrMeterLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Update per-model `chars/token` EMA ratio strictly from numeric counts (zero content stored).
    pub fn observe_calibration(&self, model: &str, prompt_chars: usize, prompt_tokens: u64) {
        if model.is_empty() || prompt_chars == 0 || prompt_tokens < 64 {
            return;
        }
        let sample = (prompt_chars as f64 / prompt_tokens as f64).clamp(2.0, 6.0);
        let mut map = self.chars_per_token.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(model.to_string()).or_insert(sample);
        *entry = (*entry * 0.8 + sample * 0.2).clamp(2.0, 6.0);
    }

    /// Convert saved character count to tokens using the calibrated model ratio (default `4.0`).
    pub fn calibrated_tokens_from_chars(&self, model: &str, chars: usize) -> u64 {
        let map = self.chars_per_token.lock().unwrap_or_else(|e| e.into_inner());
        let ratio = map.get(model).copied().unwrap_or(4.0);
        (chars as f64 / ratio).round() as u64
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &self,
        tenant_id: &str,
        zero_token_hit: bool,
        truncation_escalated: bool,
        prompt_tokens: u64,
        cached_prompt_tokens: u64,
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
        entry.cached_prompt_tokens = entry.cached_prompt_tokens.saturating_add(cached_prompt_tokens);
        entry.completion_tokens = entry.completion_tokens.saturating_add(completion_tokens);
        entry.estimated_tokens_saved = entry.estimated_tokens_saved.saturating_add(tokens_saved);
    }

    /// Add measured token counts after an SSE stream finishes (never increments request count).
    pub fn record_usage_delta(
        &self,
        tenant_id: &str,
        prompt_tokens: u64,
        cached_prompt_tokens: u64,
        completion_tokens: u64,
    ) {
        let mut map = self.tenants.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(tenant_id.to_string()).or_default();
        entry.prompt_tokens = entry.prompt_tokens.saturating_add(prompt_tokens);
        entry.cached_prompt_tokens = entry.cached_prompt_tokens.saturating_add(cached_prompt_tokens);
        entry.completion_tokens = entry.completion_tokens.saturating_add(completion_tokens);
    }

    pub fn summarize(&self, tenant_id: &str) -> ZdrMeterSummary {
        let map = self.tenants.lock().unwrap_or_else(|e| e.into_inner());
        map.get(tenant_id).cloned().unwrap_or_default()
    }

    /// Return content-free `(cache_hit_ratio, out_to_in_ratio)` for live provider arbitrage.
    pub fn tenant_ema_ratios(&self, tenant_id: &str) -> (f64, f64) {
        let s = self.summarize(tenant_id);
        if s.prompt_tokens == 0 {
            return (0.0, 0.05);
        }
        let cache_hit = (s.cached_prompt_tokens.min(s.prompt_tokens) as f64)
            / (s.prompt_tokens as f64);
        let out_to_in = (s.completion_tokens as f64) / (s.prompt_tokens as f64);
        (cache_hit.clamp(0.0, 1.0), out_to_in.clamp(0.0, 4.0))
    }

    /// Observe a content-free request timestamp and return the tenant's EMA inter-turn gap in seconds.
    pub fn observe_arrival_and_gap_ema(&self, tenant_id: &str, now_secs: u64) -> f64 {
        let mut last = self
            .last_request_unix_secs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut ema = self.gap_ema_secs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = last.insert(tenant_id.to_string(), now_secs) {
            let delta = now_secs.saturating_sub(prev) as f64;
            let entry = ema.entry(tenant_id.to_string()).or_insert(delta);
            *entry = *entry * 0.7 + delta * 0.3;
            *entry
        } else {
            ema.get(tenant_id).copied().unwrap_or(0.0)
        }
    }

    pub fn purge_tenant(&self, tenant_id: &str) {
        let mut map = self.tenants.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(tenant_id);
        let mut last = self
            .last_request_unix_secs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        last.remove(tenant_id);
        let mut ema = self.gap_ema_secs.lock().unwrap_or_else(|e| e.into_inner());
        ema.remove(tenant_id);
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
    pub selected_model: String,
    pub zero_token_hit: bool,
    pub truncation_escalated: bool,
    pub prompt_tokens: u64,
    pub cached_prompt_tokens: u64,
    pub completion_tokens: u64,
    pub tokens_saved: u64,
    pub virtual_tool_hops: u8,
}

const DUP_TOOL_MIN_CHARS: usize = 256;
const RECENT_TOOL_WINDOW: usize = 6;
const SSE_USAGE_TAIL_CAP: usize = 16 * 1024;

/// Strip ANSI CSI escape sequences (`ESC [ ... <final-byte>`) without external crates.
fn strip_ansi_csi(s: &str) -> String {
    if !s.contains('\x1b') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            i += 2;
            while i < bytes.len() {
                let b = bytes[i];
                i += 1;
                if (0x40..=0x7e).contains(&b) {
                    break;
                }
            }
            continue;
        }
        let rest = &s[i..];
        let Some(ch) = rest.chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

const NEAR_DUP_MIN_LINES: usize = 12;
const NEAR_DUP_WINDOW: usize = 12;

fn try_near_duplicate_line_delta(
    stripped: &str,
    prior_large_tools: &[(usize, Vec<String>)],
) -> Option<String> {
    let curr_lines: Vec<&str> = stripped.lines().collect();
    if curr_lines.len() < NEAR_DUP_MIN_LINES || prior_large_tools.is_empty() {
        return None;
    }

    let mut curr_counts: HashMap<&str, usize> = HashMap::new();
    for &line in &curr_lines {
        *curr_counts.entry(line).or_insert(0) += 1;
    }

    let mut best: Option<(usize, &[String], usize)> = None;
    for (first_idx, prev_lines) in prior_large_tools.iter().rev() {
        if prev_lines.len() < NEAR_DUP_MIN_LINES {
            continue;
        }
        let mut remaining = curr_counts.clone();
        let mut common = 0usize;
        for pl in prev_lines {
            if let Some(cnt) = remaining.get_mut(pl.as_str())
                && *cnt > 0
            {
                *cnt -= 1;
                common += 1;
            }
        }
        let denom = prev_lines.len().max(curr_lines.len());
        if common * 100 >= denom * 70
            && best.is_none_or(|(_, _, bc)| common > bc)
        {
            best = Some((*first_idx, prev_lines.as_slice(), common));
        }
    }

    let (first_idx, prev_lines, _) = best?;

    // Compute compact changed hunks (matching common prefix/suffix + 1-line context).
    let mut prefix = 0usize;
    while prefix < prev_lines.len()
        && prefix < curr_lines.len()
        && prev_lines[prefix] == curr_lines[prefix]
    {
        prefix += 1;
    }
    let mut prev_end = prev_lines.len();
    let mut curr_end = curr_lines.len();
    while prev_end > prefix
        && curr_end > prefix
        && prev_lines[prev_end - 1] == curr_lines[curr_end - 1]
    {
        prev_end -= 1;
        curr_end -= 1;
    }

    let unchanged = prefix + (curr_lines.len() - curr_end);
    let mut hunks = String::new();
    if prefix == prev_end && prefix == curr_end {
        hunks.push_str("(no line changes)");
    } else {
        let ctx_start = prefix.saturating_sub(1);
        let ctx_end = (curr_end + 1).min(curr_lines.len());
        hunks.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            prefix + 1,
            prev_end - prefix,
            prefix + 1,
            curr_end - prefix
        ));
        if ctx_start < prefix {
            hunks.push_str(&format!(" {}\n", curr_lines[ctx_start]));
        }
        for pl in &prev_lines[prefix..prev_end] {
            hunks.push_str(&format!("-{pl}\n"));
        }
        for cl in &curr_lines[prefix..curr_end] {
            hunks.push_str(&format!("+{cl}\n"));
        }
        if curr_end < ctx_end {
            hunks.push_str(&format!(" {}\n", curr_lines[curr_end]));
        }
    }

    let delta = format!(
        "[delta vs earlier tool result #{first_idx}: {unchanged} lines unchanged; changed hunks:\n{}]",
        hunks.trim_end()
    );
    if delta.len() * 100 < stripped.len() * 60 {
        Some(delta)
    } else {
        None
    }
}

const AST_FOLD_MIN_LINES: usize = 80;
const JSON_COMPACT_MIN_CHARS: usize = 512;
const JSON_ARRAY_FOLD_THRESHOLD: usize = 20;

fn is_lockfile_or_minified(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with("cargo.lock")
        || lower.ends_with("pnpm-lock.yaml")
        || lower.ends_with("package-lock.json")
        || lower.ends_with("yarn.lock")
        || lower.ends_with("poetry.lock")
        || lower.ends_with("uv.lock")
        || lower.ends_with(".min.js")
        || lower.ends_with(".min.css")
}

/// Collapse `diff --git` sections for lockfiles and minified bundles.
pub fn strip_lockfile_diffs(s: &str) -> String {
    if !s.contains("diff --git ") {
        return s.to_string();
    }
    let mut out = Vec::new();
    let lines: Vec<&str> = s.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if line.starts_with("diff --git ") {
            let path = line.split_whitespace().last().unwrap_or("");
            let path_clean = path.strip_prefix("b/").unwrap_or(path);
            let start = i;
            i += 1;
            while i < lines.len() && !lines[i].starts_with("diff --git ") {
                i += 1;
            }
            let section_lines = i - start;
            if is_lockfile_or_minified(path_clean) && section_lines > 4 {
                out.push(line.to_string());
                out.push(format!(
                    "[lockfile/minified diff omitted: {section_lines} lines in {path_clean}]"
                ));
            } else {
                for l in &lines[start..i] {
                    out.push((*l).to_string());
                }
            }
        } else {
            out.push(line.to_string());
            i += 1;
        }
    }
    let mut res = out.join("\n");
    if s.ends_with('\n') {
        res.push('\n');
    }
    res
}

fn fold_long_json_arrays(v: &mut Value) {
    match v {
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                fold_long_json_arrays(item);
            }
            if arr.len() > JSON_ARRAY_FOLD_THRESHOLD {
                let omitted = arr.len() - 8;
                let mut folded = Vec::with_capacity(9);
                folded.extend(arr.iter().take(5).cloned());
                folded.push(Value::String(format!("[... {omitted} items omitted ...]")));
                folded.extend(arr.iter().skip(arr.len() - 3).cloned());
                *arr = folded;
            }
        }
        Value::Object(map) => {
            for val in map.values_mut() {
                fold_long_json_arrays(val);
            }
        }
        _ => {}
    }
}

/// Minify pretty-printed JSON payloads, factor homogeneous object arrays losslessly,
/// and fold arrays longer than 20 items.
pub fn try_compact_json_tool_output(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if !(trimmed.starts_with('{') || trimmed.starts_with('[')) {
        return None;
    }
    if s.len() < JSON_COMPACT_MIN_CHARS && s.len() < 240 {
        return None;
    }
    let mut parsed: Value = serde_json::from_str(trimmed).ok()?;
    let factored = crate::api_limits_v5::factor_homogeneous_json_arrays(&mut parsed);
    fold_long_json_arrays(&mut parsed);
    let compact = serde_json::to_string(&parsed).ok()?;
    let threshold = if factored { 85 } else { 75 };
    if compact.len() * 100 < s.len() * threshold {
        Some(compact)
    } else {
        None
    }
}

fn strip_leading_timestamp(line: &str) -> &str {
    let t = line.trim_start();
    // `[HH:MM:SS]` or `[YYYY-...]`
    if let Some(rest) = t.strip_prefix('[')
        && let Some(close) = rest.find(']')
        && close <= 32
        && rest[..close].bytes().any(|b| b == b':')
    {
        return rest[close + 1..].trim_start();
    }
    // ISO-8601 `YYYY-MM-DD[T ]HH:MM:SS[.fff][Z]`
    let b = t.as_bytes();
    if b.len() >= 19
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[7] == b'-'
        && (b[10] == b'T' || b[10] == b' ')
        && b[13] == b':'
        && b[16] == b':'
    {
        let mut end = 19;
        while end < b.len()
            && (b[end].is_ascii_digit() || matches!(b[end], b'.' | b'Z' | b'+' | b'-' | b':'))
        {
            end += 1;
        }
        return t[end..].trim_start();
    }
    t
}

/// Collapse runs of `>= 3` consecutive identical (timestamp-normalized) log lines.
pub fn collapse_repeated_log_lines(s: &str) -> String {
    let lines: Vec<&str> = s.lines().collect();
    if lines.len() < 3 {
        return s.to_string();
    }
    let mut out = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        let norm = strip_leading_timestamp(lines[i]);
        let mut j = i + 1;
        while j < lines.len() && strip_leading_timestamp(lines[j]) == norm {
            j += 1;
        }
        let run = j - i;
        if run >= 3 && !norm.is_empty() {
            out.push(lines[i].to_string());
            out.push(format!("[repeated {run}x]"));
        } else {
            for l in &lines[i..j] {
                out.push((*l).to_string());
            }
        }
        i = j;
    }
    let mut res = out.join("\n");
    if s.ends_with('\n') {
        res.push('\n');
    }
    res
}

fn infer_code_hint(s: &str) -> Option<&'static str> {
    if s.contains("pub fn ") || s.contains("\nfn ") || s.starts_with("fn ") {
        Some("file.rs")
    } else if s.contains("\ndef ") || s.starts_with("def ") {
        Some("file.py")
    } else if s.contains("export function ") || s.contains("\nfunction ") || s.starts_with("function ") {
        Some("file.ts")
    } else if s.contains("package ") && s.contains("func ") {
        Some("file.go")
    } else if s.contains("public class ") || (s.contains("class ") && s.contains("public ")) {
        Some("file.java")
    } else if s.contains("#include ") || (s.contains("int ") && s.contains('{') && s.contains("return ")) {
        Some("file.cpp")
    } else {
        None
    }
}

fn harvest_code_symbols(s: &str, out: &mut Vec<String>) {
    if out.len() >= 128 {
        return;
    }
    for tok in s.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
        if out.len() >= 128 {
            return;
        }
        if tok.len() >= 5
            && tok.len() <= 48
            && tok.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && (tok.contains('_') || tok.chars().skip(1).any(|c| c.is_ascii_uppercase()))
            && !out.iter().any(|existing| existing == tok)
        {
            out.push(tok.to_string());
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn compact_tool_text(
    raw: &str,
    msg_idx: usize,
    cfg: &ElisionConfig,
    query_context: &str,
    seen_hashes: &mut HashMap<[u8; 32], (usize, usize)>,
    recent_tools: &mut Vec<String>,
    prior_large_tools: &mut Vec<(usize, Vec<String>)>,
    prior_code_symbols: &mut Vec<String>,
) -> (Option<String>, usize) {
    let before = raw.len();
    let no_ansi = strip_ansi_csi(raw);
    let no_lock = strip_lockfile_diffs(&no_ansi);
    let distilled_raw = aessence::distill::distill_tool_output(&no_lock);
    let distilled = if distilled_raw.len() == no_lock.len()
        && no_lock.lines().count() >= 24
        && infer_code_hint(&no_lock).is_none()
    {
        aessence::distill::distill_with_tiny_scorer(&no_lock).unwrap_or(distilled_raw)
    } else {
        distilled_raw
    };
    let (no_noise, _) = strip_build_progress_noise(&distilled);
    let stripped = collapse_repeated_log_lines(&no_noise);
    let hash = *blake3::hash(stripped.as_bytes()).as_bytes();

    if before >= DUP_TOOL_MIN_CHARS
        && let Some(&(first_idx, _)) = seen_hashes.get(&hash)
    {
        let stub = format!(
            "[unchanged: identical to earlier tool result #{first_idx} ({before} chars) — refer to prior output above]"
        );
        return if stub.len() < before {
            let saved = before - stub.len();
            (Some(stub), saved)
        } else {
            (None, 0)
        };
    }

    if before >= DUP_TOOL_MIN_CHARS {
        seen_hashes.insert(hash, (msg_idx, before));
    }

    // Check near-duplicate file-read delta before structured compression / retry diffing / AST fold.
    let near_dup = try_near_duplicate_line_delta(&stripped, prior_large_tools);

    let final_candidate = if let Some(nd) = near_dup {
        nd
    } else if let Some(compact_json) = try_compact_json_tool_output(&stripped) {
        compact_json
    } else {
        let mut best_diff: Option<String> = None;
        for prev in recent_tools.iter().rev() {
            if let Some(d) = diff_diagnostic_retry(prev, &stripped)
                && !d.is_empty()
                && d.len() < stripped.len()
                && best_diff.as_ref().is_none_or(|b| d.len() < b.len())
            {
                best_diff = Some(d);
            }
        }
        let candidate = best_diff.unwrap_or_else(|| stripped.clone());
        let ast_folded = if candidate.lines().count() >= AST_FOLD_MIN_LINES
            && !crate::api_limits_v9::is_broad_refactor_intent(query_context)
            && let Some(hint) = infer_code_hint(&candidate)
        {
            let mut enriched_ctx = query_context.to_string();
            if !prior_code_symbols.is_empty() {
                enriched_ctx.push(' ');
                enriched_ctx.push_str(&prior_code_symbols.join(" "));
            }
            aessence::code_epistemology::fold_unrelated_code_symbols(
                &candidate,
                hint,
                &enriched_ctx,
                AST_FOLD_MIN_LINES,
            )
        } else {
            None
        };
        if let Some(folded) = ast_folded {
            folded
        } else if (infer_code_hint(&candidate).is_some()
            || candidate.contains("telemetry/debug log lines elided"))
            && candidate.len() <= 24_000
        {
            // Never blindly head+tail truncate readable source code or forensically distilled logs.
            candidate
        } else if candidate.contains("telemetry/debug log lines elided") {
            // Preserve all surviving signal/traceback lines before truncating surrounding filler.
            let mut kept_sig = Vec::new();
            let mut budget = 20_000usize;
            for line in candidate.lines() {
                let ll = line.to_ascii_lowercase();
                let is_sig = [
                    "error",
                    "fail",
                    "fatal",
                    "critical",
                    "traceback",
                    "exception",
                    "keyerror",
                    "valueerror",
                    "typeerror",
                    "nameerror",
                    "assert",
                    "panic",
                    "file \"",
                    "telemetry/debug log lines elided",
                    "aborted",
                ]
                .iter()
                .any(|m| ll.contains(m))
                    || line.starts_with("    ");
                if is_sig && line.len() < budget {
                    budget -= line.len() + 1;
                    kept_sig.push(line);
                }
            }
            if !kept_sig.is_empty() {
                kept_sig.join("\n")
            } else {
                elide_tool_output(&candidate, None, cfg).content
            }
        } else {
            elide_tool_output(&candidate, None, cfg).content
        }
    };

    if !stripped.is_empty() {
        if stripped.contains("error")
            || stripped.contains("FAILED")
            || stripped.contains("Traceback")
            || stripped.contains("AssertionError")
            || stripped.contains("panic")
        {
            for tok in crate::api_limits_v3::extract_requisite_variety_tokens(&stripped) {
                if !prior_code_symbols.contains(&tok) && prior_code_symbols.len() < 128 {
                    prior_code_symbols.push(tok);
                }
            }
        }
        if infer_code_hint(&stripped).is_some() {
            harvest_code_symbols(&stripped, prior_code_symbols);
        }
        let lines: Vec<String> = stripped.lines().map(str::to_string).collect();
        if lines.len() >= NEAR_DUP_MIN_LINES {
            if prior_large_tools.len() >= NEAR_DUP_WINDOW {
                prior_large_tools.remove(0);
            }
            prior_large_tools.push((msg_idx, lines));
        }
        if recent_tools.len() >= RECENT_TOOL_WINDOW {
            recent_tools.remove(0);
        }
        recent_tools.push(stripped);
    }

    if final_candidate.len() < before {
        let saved = before - final_candidate.len();
        (Some(final_candidate), saved)
    } else {
        (None, 0)
    }
}

#[allow(clippy::too_many_arguments)]
fn compact_content_value(
    content_val: &mut Value,
    msg_idx: usize,
    cfg: &ElisionConfig,
    query_context: &str,
    seen_hashes: &mut HashMap<[u8; 32], (usize, usize)>,
    recent_tools: &mut Vec<String>,
    prior_large_tools: &mut Vec<(usize, Vec<String>)>,
    prior_code_symbols: &mut Vec<String>,
) -> usize {
    let mut saved = 0usize;
    match content_val {
        Value::String(raw) => {
            if let (Some(replacement), delta) = compact_tool_text(
                raw,
                msg_idx,
                cfg,
                query_context,
                seen_hashes,
                recent_tools,
                prior_large_tools,
                prior_code_symbols,
            ) {
                *raw = replacement;
                saved = saved.saturating_add(delta);
            }
        }
        Value::Array(blocks) => {
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(text_val) = block.get("text").and_then(Value::as_str).map(str::to_string)
                    && let (Some(replacement), delta) = compact_tool_text(
                        &text_val,
                        msg_idx,
                        cfg,
                        query_context,
                        seen_hashes,
                        recent_tools,
                        prior_large_tools,
                        prior_code_symbols,
                    )
                {
                    block["text"] = Value::String(replacement);
                    saved = saved.saturating_add(delta);
                }
            }
        }
        _ => {}
    }
    saved
}

/// Forward-only KV-cache-safe compaction of OpenAI `messages`:
/// - Every message `i` is transformed using ONLY messages `0..i`, guaranteeing byte-for-byte
///   prefix invariance when turn `t+1` appends new messages.
/// - Leaves `system`, `developer`, and plain `user` messages untouched verbatim.
/// - Supports `role: "tool"` (string or text-block array) and `role: "user"` blocks with
///   `type: "tool_result"`.
/// - Applies ANSI stripping, lockfile diff stripping, repeated log collapsing, JSON minification
///   and array folding, cross-turn duplicate stubbing, near-duplicate file-read delta diffing,
///   first-time AST skeleton folding, retry diffing, and `ElisionConfig::local_compact()`.
pub fn compact_openai_messages(messages: &mut [Value]) -> usize {
    let mut state = ToolCompactState::new();
    let mut chars_saved = 0usize;

    for (msg_idx, msg) in messages.iter_mut().enumerate() {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        match role {
            "tool" => {
                if let Some(content_val) = msg.get_mut("content") {
                    chars_saved = chars_saved.saturating_add(state.compact_content_value(content_val, msg_idx));
                }
            }
            "user" => {
                let mut user_text = String::new();
                if let Some(c) = msg.get("content") {
                    collect_latest_text(c, &mut user_text);
                }
                if !user_text.is_empty() {
                    state.note_query_text(&user_text);
                }
                if let Some(Value::Array(blocks)) = msg.get_mut("content") {
                    for block in blocks {
                        if block.get("type").and_then(Value::as_str) == Some("tool_result")
                            && let Some(nested) = block.get_mut("content")
                        {
                            chars_saved = chars_saved.saturating_add(state.compact_content_value(nested, msg_idx));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    chars_saved = chars_saved.saturating_add(crate::api_limits_v7::strip_historical_reasoning(
        messages,
        UsageDialect::OpenAi,
    ));
    chars_saved = chars_saved.saturating_add(crate::api_limits::distill_assistant_tool_narration(
        messages,
        UsageDialect::OpenAi,
    ));
    chars_saved = chars_saved.saturating_add(
        crate::api_limits::compact_completed_edit_tool_call_args(messages, UsageDialect::OpenAi),
    );

    // Strictly forward-only anti-stuck focus hints: message `i` depends only on `0..=i`,
    // so once appended on turn N it remains byte-identical on every subsequent turn.
    let mut edit_seen_since_last_fail = false;
    let mut fail_counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for msg in messages.iter_mut() {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "assistant" {
            if let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) {
                for tc in tcs {
                    let name = tc
                        .pointer("/function/name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if matches!(
                        name.as_str(),
                        "edit_file" | "write_file" | "replace" | "patch" | "apply_patch" | "str_replace"
                    ) {
                        edit_seen_since_last_fail = true;
                    }
                }
            }
        } else if role == "tool"
            && let Some(Value::String(s)) = msg.get_mut("content")
        {
            let mut found_in_msg: std::collections::BTreeSet<String> =
                std::collections::BTreeSet::new();
            for line in s.lines() {
                let t = line.trim();
                let is_sig = t.starts_with("FAILED ")
                    || t.starts_with("AssertionError:")
                    || t.starts_with("TypeError:")
                    || t.starts_with("error[E");
                if is_sig && t.len() >= 10 {
                    let sig: String = t.chars().take(120).collect();
                    found_in_msg.insert(sig);
                }
            }
            if !found_in_msg.is_empty() && (fail_counts.is_empty() || edit_seen_since_last_fail) {
                let mut repeated: Option<String> = None;
                for sig in &found_in_msg {
                    let e = fail_counts.entry(sig.clone()).or_insert(0);
                    *e += 1;
                    if *e >= 2 {
                        repeated = Some(sig.clone());
                    }
                }
                edit_seen_since_last_fail = false;
                if let Some(sig) = repeated
                    && !s.contains("[hint] Repeated identical failure")
                {
                    s.push_str(&format!(
                        "\n[hint] Repeated identical failure detected ({sig}). Inspect the exact failing caller/callee definition before editing again."
                    ));
                }
            }
        }
    }

    chars_saved
}

/// Reusable forward-only KV-cache-safe tool compaction state shared across OpenAI Chat,
/// OpenAI Responses, and Anthropic Messages proxies.
pub(crate) struct ToolCompactState {
    cfg: ElisionConfig,
    query_context: String,
    seen_hashes: HashMap<[u8; 32], (usize, usize)>,
    recent_tools: Vec<String>,
    prior_large_tools: Vec<(usize, Vec<String>)>,
    prior_code_symbols: Vec<String>,
}

impl ToolCompactState {
    pub(crate) fn new() -> Self {
        Self {
            cfg: ElisionConfig::local_compact(),
            query_context: String::new(),
            seen_hashes: HashMap::new(),
            recent_tools: Vec::with_capacity(RECENT_TOOL_WINDOW),
            prior_large_tools: Vec::with_capacity(NEAR_DUP_WINDOW),
            prior_code_symbols: Vec::with_capacity(64),
        }
    }

    pub(crate) fn note_query_text(&mut self, text: &str) {
        if self.query_context.len() >= 4_096 {
            return;
        }
        let take = (4_096 - self.query_context.len()).min(text.len());
        let slice = &text[..text.floor_char_boundary(take)];
        self.query_context.push(' ');
        self.query_context.push_str(slice);
    }

    pub(crate) fn compact_text(&mut self, raw: &str, msg_idx: usize) -> (Option<String>, usize) {
        compact_tool_text(
            raw,
            msg_idx,
            &self.cfg,
            &self.query_context,
            &mut self.seen_hashes,
            &mut self.recent_tools,
            &mut self.prior_large_tools,
            &mut self.prior_code_symbols,
        )
    }

    pub(crate) fn compact_content_value(&mut self, content_val: &mut Value, msg_idx: usize) -> usize {
        compact_content_value(
            content_val,
            msg_idx,
            &self.cfg,
            &self.query_context,
            &mut self.seen_hashes,
            &mut self.recent_tools,
            &mut self.prior_large_tools,
            &mut self.prior_code_symbols,
        )
    }
}

pub(crate) fn compact_schema_value_pub(v: &mut Value) -> usize {
    compact_schema_value(v)
}

pub(crate) fn to_hex_pub(bytes: &[u8]) -> String {
    to_hex(bytes)
}

fn compact_schema_value(v: &mut Value) -> usize {
    let mut saved = 0usize;
    match v {
        Value::Object(map) => {
            if let Some(Value::String(desc)) = map.get_mut("description") {
                let norm = normalize_description_whitespace(desc);
                if norm.is_empty() {
                    saved = saved.saturating_add(desc.len() + 18);
                    map.remove("description");
                } else if norm.len() < desc.len() {
                    saved = saved.saturating_add(desc.len() - norm.len());
                    *desc = norm;
                }
            }
            if map.get("additionalProperties") == Some(&Value::Bool(false)) {
                map.remove("additionalProperties");
                saved = saved.saturating_add(28);
            }
            if map.get("default") == Some(&Value::Null) {
                map.remove("default");
                saved = saved.saturating_add(16);
            }
            for val in map.values_mut() {
                saved = saved.saturating_add(compact_schema_value(val));
            }
        }
        Value::Array(arr) => {
            for item in arr {
                saved = saved.saturating_add(compact_schema_value(item));
            }
        }
        _ => {}
    }
    saved
}

fn normalize_description_whitespace(s: &str) -> String {
    let trimmed = s.trim();
    let mut out = String::with_capacity(trimmed.len());
    let mut consecutive_empty = 0usize;
    for (idx, line) in trimmed.lines().enumerate() {
        let clean = line.trim_end();
        if clean.is_empty() {
            consecutive_empty += 1;
            if consecutive_empty >= 2 {
                continue;
            }
        } else {
            consecutive_empty = 0;
        }
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(clean);
    }
    out
}

/// Pure deterministic lossless whitespace + MCP schema normalization on tool definitions.
/// Never alters tool names, parameter names, types, enums, or required fields.
pub fn compact_tool_definitions(req_json: &mut Value) -> usize {
    let Some(tools) = req_json.get_mut("tools").and_then(Value::as_array_mut) else {
        return 0;
    };
    let mut saved = 0usize;
    for tool in tools {
        saved = saved.saturating_add(compact_schema_value(tool));
    }
    saved
}

fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

/// Compute a content-free, tenant-isolated `prompt_cache_key` (44 chars, <= OpenAI 64-char limit).
pub fn compute_prompt_cache_key(tenant_id: &str, req_json: &Value) -> String {
    let mut t_hasher = blake3::Hasher::new();
    t_hasher.update(b"agd-tenant-v1:");
    t_hasher.update(tenant_id.as_bytes());
    let t_hex = to_hex(&t_hasher.finalize().as_bytes()[..8]);

    let mut p_hasher = blake3::Hasher::new();
    p_hasher.update(b"agd-prefix-v1:");
    p_hasher.update(tenant_id.as_bytes());
    p_hasher.update(b"\0");
    if let Some(model) = req_json.get("model").and_then(Value::as_str) {
        p_hasher.update(model.as_bytes());
    }
    p_hasher.update(b"\0");
    if let Some(tools) = req_json.get("tools")
        && let Ok(bytes) = serde_json::to_vec(tools)
    {
        p_hasher.update(&bytes);
    }
    p_hasher.update(b"\0");
    if let Some(sys) = req_json.get("system")
        && let Ok(bytes) = serde_json::to_vec(sys)
    {
        p_hasher.update(&bytes);
        p_hasher.update(b"\0");
    }
    if let Some(instr) = req_json.get("instructions")
        && let Ok(bytes) = serde_json::to_vec(instr)
    {
        p_hasher.update(&bytes);
        p_hasher.update(b"\0");
    }
    if let Some(msgs) = req_json.get("messages").and_then(Value::as_array) {
        for m in msgs {
            let role = m.get("role").and_then(Value::as_str).unwrap_or("");
            if (role == "system" || role == "developer")
                && let Ok(bytes) = serde_json::to_vec(m)
            {
                p_hasher.update(&bytes);
                p_hasher.update(b"\0");
            }
        }
    }
    let p_hex = to_hex(&p_hasher.finalize().as_bytes()[..12]);
    format!("agd-{t_hex}-{p_hex}")
}

fn value_text_len(v: &Value) -> usize {
    match v {
        Value::String(s) => s.len(),
        Value::Array(arr) => arr.iter().map(value_text_len).sum(),
        Value::Object(obj) => obj
            .get("text")
            .and_then(Value::as_str)
            .map_or(0, str::len)
            + obj.get("content").map_or(0, value_text_len),
        _ => 0,
    }
}

fn collect_latest_text(v: &Value, out: &mut String) {
    match v {
        Value::String(s) => {
            out.push_str(s);
            out.push('\n');
        }
        Value::Array(arr) => {
            for item in arr {
                collect_latest_text(item, out);
            }
        }
        Value::Object(obj) => {
            if let Some(s) = obj.get("text").and_then(Value::as_str) {
                out.push_str(s);
                out.push('\n');
            }
            if let Some(c) = obj.get("content") {
                collect_latest_text(c, out);
            }
        }
        _ => {}
    }
}

pub(crate) fn is_auto_alias(model: &str) -> bool {
    matches!(model, "auto" | "xenosynthesis/auto" | "g0verm3nt/auto")
}

/// Explicit transparent auto-tiering. Never downgrades a user-pinned model name.
/// Only routes when `cfg.fast_model` is configured AND (`model` is `"auto"` / `"xenosynthesis/auto"`
/// OR `explicit_auto_header` is true).
pub fn select_model_tier(
    req_json: &Value,
    cfg: &UpstreamOpenAiConfig,
    explicit_auto_header: bool,
) -> (String, &'static str) {
    select_model_tier_with(req_json, cfg, explicit_auto_header, || {
        crate::jepa_router::route_request(req_json).use_fast
    })
}

pub(crate) fn select_model_tier_with(
    req_json: &Value,
    cfg: &UpstreamOpenAiConfig,
    explicit_auto_header: bool,
    use_fast: impl FnOnce() -> bool,
) -> (String, &'static str) {
    let req_model = req_json
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let is_auto_model = req_model.is_some_and(is_auto_alias);
    let allow_auto = is_auto_model || explicit_auto_header;

    let Some(fast_model) = cfg.fast_model.as_deref().filter(|s| !s.is_empty()) else {
        let model = if is_auto_model {
            cfg.default_model.clone()
        } else {
            req_model
                .map(str::to_string)
                .unwrap_or_else(|| cfg.default_model.clone())
        };
        return (model, "standard");
    };

    if !allow_auto {
        let model = req_model
            .map(str::to_string)
            .unwrap_or_else(|| cfg.default_model.clone());
        return (model, "standard");
    }

    if use_fast() {
        (fast_model.to_string(), "fast")
    } else {
        let std_model = if is_auto_model {
            cfg.default_model.clone()
        } else {
            req_model
                .map(str::to_string)
                .unwrap_or_else(|| cfg.default_model.clone())
        };
        (std_model, "standard")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsageDialect {
    OpenAi,
    OpenAiResponses,
    Anthropic,
}

/// Extract `(prompt_tokens, cached_prompt_tokens, completion_tokens)` for the given wire dialect.
pub(crate) fn extract_usage_counts_for_dialect(v: &Value, dialect: UsageDialect) -> (u64, u64, u64) {
    match dialect {
        UsageDialect::OpenAi => {
            let pt = v
                .pointer("/usage/prompt_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cached = v
                .pointer("/usage/prompt_tokens_details/cached_tokens")
                .and_then(Value::as_u64)
                .or_else(|| v.pointer("/timings/cache_n").and_then(Value::as_u64))
                .unwrap_or(0);
            let ct = v
                .pointer("/usage/completion_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            (pt, cached, ct)
        }
        UsageDialect::OpenAiResponses => {
            let root = v.get("response").unwrap_or(v);
            let pt = root
                .pointer("/usage/input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cached = root
                .pointer("/usage/input_tokens_details/cached_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let ct = root
                .pointer("/usage/output_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            (pt, cached, ct)
        }
        UsageDialect::Anthropic => {
            let msg_usage = v.pointer("/message/usage");
            let usage = msg_usage.or_else(|| v.get("usage"));
            let Some(u) = usage else {
                return (0, 0, 0);
            };
            let pt = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
            let cached = u
                .get("cache_read_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let ct = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
            (pt, cached, ct)
        }
    }
}

/// Extract `(prompt_tokens, cached_prompt_tokens, completion_tokens)` from an OpenAI or llama.cpp
/// JSON response or SSE chunk.
fn extract_usage_counts(v: &Value) -> (u64, u64, u64) {
    extract_usage_counts_for_dialect(v, UsageDialect::OpenAi)
}

pub(crate) struct SseUsageScanner {
    dialect: UsageDialect,
    tail: Zeroizing<Vec<u8>>,
    prompt_tokens: u64,
    cached_prompt_tokens: u64,
    completion_tokens: u64,
    tenant_id: String,
    ledger: Option<Arc<ZdrMeterLedger>>,
}

impl SseUsageScanner {
    pub(crate) fn new(tenant_id: String, ledger: Option<Arc<ZdrMeterLedger>>) -> Self {
        Self::with_dialect(tenant_id, ledger, UsageDialect::OpenAi)
    }

    pub(crate) fn with_dialect(
        tenant_id: String,
        ledger: Option<Arc<ZdrMeterLedger>>,
        dialect: UsageDialect,
    ) -> Self {
        Self {
            dialect,
            tail: Zeroizing::new(Vec::new()),
            prompt_tokens: 0,
            cached_prompt_tokens: 0,
            completion_tokens: 0,
            tenant_id,
            ledger,
        }
    }

    pub(crate) fn feed(&mut self, bytes: &[u8]) {
        if self.ledger.is_none() || bytes.is_empty() {
            return;
        }
        if self.tail.len().saturating_add(bytes.len()) > SSE_USAGE_TAIL_CAP {
            self.tail.clear();
            if bytes.len() > SSE_USAGE_TAIL_CAP {
                return;
            }
        }
        self.tail.extend_from_slice(bytes);
        while let Some(pos) = self.tail.iter().position(|&b| b == b'\n') {
            {
                let line = &self.tail[..pos];
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                if let Some(rest) = line.strip_prefix(b"data:") {
                    let payload = rest.trim_ascii();
                    if payload != b"[DONE]"
                        && (payload.windows(7).any(|w| w == b"\"usage\"")
                            || payload.windows(9).any(|w| w == b"\"timings\""))
                        && let Ok(v) = serde_json::from_slice::<Value>(payload)
                    {
                        let (pt, cached, ct) =
                            extract_usage_counts_for_dialect(&v, self.dialect);
                        if pt > 0 {
                            self.prompt_tokens = pt;
                        }
                        if cached > 0 {
                            self.cached_prompt_tokens = cached;
                        }
                        if ct > 0 {
                            self.completion_tokens = ct;
                        }
                    }
                }
            }
            self.tail.drain(..=pos);
        }
    }

    pub(crate) fn flush(mut self) {
        if self.ledger.is_none() {
            return;
        }
        if !self.tail.is_empty() {
            self.feed(b"\n");
        }
        if let Some(ledger) = self.ledger
            && (self.prompt_tokens > 0
                || self.cached_prompt_tokens > 0
                || self.completion_tokens > 0)
        {
            ledger.record_usage_delta(
                &self.tenant_id,
                self.prompt_tokens,
                self.cached_prompt_tokens,
                self.completion_tokens,
            );
        }
    }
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
        if let Some(poly) = aessence::code_epistemology::synthesize_polyglot_turn0(last_user) {
            return Some((poly.code, poly.family));
        }
        return None;
    }
    if let Some(hit) = crate::api_limits_v7::try_adt_turn0(last_user) {
        return Some(hit);
    }
    if let Some(hit) = crate::api_limits_v11::try_v11_lambda_turn0(last_user) {
        return Some(hit);
    }
    if let Some(hit) = crate::api_limits_v6::try_arith_or_graph_turn0(last_user) {
        return Some(hit);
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

pub fn build_models_list_json(default_model: &str, fast_model: Option<&str>) -> Value {
    let created = now_unix_secs();
    let mut data = vec![json!({
        "id": default_model,
        "object": "model",
        "created": created,
        "owned_by": "xenosynthesis",
        "zdr": true,
        "training": false
    })];
    if default_model != "auto" {
        data.push(json!({
            "id": "auto",
            "object": "model",
            "created": created,
            "owned_by": "xenosynthesis",
            "zdr": true,
            "training": false
        }));
    }
    if let Some(fast) = fast_model.filter(|s| !s.is_empty() && *s != default_model && *s != "auto") {
        data.push(json!({
            "id": fast,
            "object": "model",
            "created": created,
            "owned_by": "xenosynthesis",
            "zdr": true,
            "training": false
        }));
    }
    json!({
        "object": "list",
        "data": data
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

/// Build (and cache globally for TLS 1.3 session resumption) a `rustls` TLS client configuration
/// backed by Mozilla `webpki-roots` and `ring`.
pub fn build_tls_client_config() -> Result<Arc<rustls::ClientConfig>, ProxyError> {
    static TLS_CONFIG: std::sync::OnceLock<Arc<rustls::ClientConfig>> = std::sync::OnceLock::new();
    if let Some(cfg) = TLS_CONFIG.get() {
        return Ok(Arc::clone(cfg));
    }
    let root_store =
        rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| ProxyError::Transport(format!("tls config error: {e}")))?
        .with_root_certificates(root_store)
        .with_no_client_auth();
    config.resumption = rustls::client::Resumption::in_memory_sessions(256);
    let arc = Arc::new(config);
    let _ = TLS_CONFIG.set(Arc::clone(&arc));
    Ok(arc)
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
    keep_alive: bool,
    is_gzip: bool,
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
    let mut keep_alive = true;
    let mut is_gzip = false;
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
            } else if kl == "connection" && vl.to_ascii_lowercase().contains("close") {
                keep_alive = false;
            } else if kl == "content-encoding" && vl.to_ascii_lowercase().contains("gzip") {
                is_gzip = true;
            }
        }
    }
    Ok(ParsedUpstreamHeaders {
        status,
        content_type,
        is_chunked,
        content_length,
        keep_alive,
        is_gzip,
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

fn decode_chunked_body_checked(raw: &[u8]) -> Result<(Zeroizing<Vec<u8>>, bool), ProxyError> {
    let mut dec = ChunkedDecoder::new();
    let (out, done) = dec.feed(raw)?;
    if !matches!(
        dec.state,
        ChunkDecodeState::ReadingTrailers | ChunkDecodeState::Done
    ) {
        return Err(ProxyError::InvalidResponse);
    }
    Ok((out, done && dec.state == ChunkDecodeState::Done))
}

fn build_upstream_http_request(
    is_https: bool,
    host: &str,
    port: u16,
    path: &str,
    api_key: Option<&Zeroizing<String>>,
    payload: &Value,
) -> Result<Zeroizing<Vec<u8>>, ProxyError> {
    let mut hdrs = Vec::new();
    if let Some(k) = api_key {
        hdrs.push(("Authorization".to_string(), format!("Bearer {}", k.as_str())));
    }
    build_upstream_http_request_with_headers(is_https, host, port, path, &hdrs, payload)
}

fn build_upstream_http_request_with_encoding(
    is_https: bool,
    host: &str,
    port: u16,
    path: &str,
    extra_headers: &[(String, String)],
    payload: &Value,
    accept_gzip: bool,
) -> Result<Zeroizing<Vec<u8>>, ProxyError> {
    let body = Zeroizing::new(serde_json::to_vec(payload).map_err(|_| ProxyError::InvalidResponse)?);
    let host_header = if (is_https && port == 443) || (!is_https && port == 80) {
        host.to_string()
    } else {
        format!("{host}:{port}")
    };
    let mut req_bytes = Zeroizing::new(Vec::with_capacity(body.len() + 384));
    req_bytes.extend_from_slice(
        format!("POST {path} HTTP/1.1\r\nHost: {host_header}\r\nContent-Type: application/json\r\n")
            .as_bytes(),
    );
    if accept_gzip {
        req_bytes.extend_from_slice(b"Accept-Encoding: gzip\r\n");
    }
    for (k, v) in extra_headers {
        req_bytes.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
    }
    req_bytes.extend_from_slice(
        format!("Content-Length: {}\r\nConnection: keep-alive\r\n\r\n", body.len()).as_bytes(),
    );
    req_bytes.extend_from_slice(&body);
    Ok(req_bytes)
}

pub(crate) fn build_upstream_http_request_with_headers(
    is_https: bool,
    host: &str,
    port: u16,
    path: &str,
    extra_headers: &[(String, String)],
    payload: &Value,
) -> Result<Zeroizing<Vec<u8>>, ProxyError> {
    build_upstream_http_request_with_encoding(is_https, host, port, path, extra_headers, payload, false)
}

fn is_transient_upstream_status(status: u16) -> bool {
    matches!(status, 429 | 502 | 503 | 504 | 529)
}

pub(crate) async fn post_upstream_json_with_headers_retry(
    endpoint_url: &str,
    extra_headers: &[(String, String)],
    payload: &Value,
    max_retries: usize,
) -> Result<(u16, String, Zeroizing<Vec<u8>>), ProxyError> {
    let mut attempt = 0usize;
    loop {
        match post_upstream_json_with_headers(endpoint_url, extra_headers, payload).await {
            Ok((st, ct, body)) => {
                if attempt < max_retries && is_transient_upstream_status(st) {
                    tokio::time::sleep(Duration::from_millis(250 * (1u64 << attempt))).await;
                    attempt += 1;
                    continue;
                }
                return Ok((st, ct, body));
            }
            Err(e) => {
                if attempt < max_retries {
                    tokio::time::sleep(Duration::from_millis(250 * (1u64 << attempt))).await;
                    attempt += 1;
                    continue;
                }
                return Err(e);
            }
        }
    }
}

pub(crate) async fn post_upstream_json_with_retry(
    endpoint_url: &str,
    api_key: Option<&Zeroizing<String>>,
    payload: &Value,
    max_retries: usize,
) -> Result<(u16, String, Zeroizing<Vec<u8>>), ProxyError> {
    let mut attempt = 0usize;
    loop {
        match post_upstream_json(endpoint_url, api_key, payload).await {
            Ok((st, ct, body)) => {
                if attempt < max_retries && is_transient_upstream_status(st) {
                    tokio::time::sleep(Duration::from_millis(250 * (1u64 << attempt))).await;
                    attempt += 1;
                    continue;
                }
                return Ok((st, ct, body));
            }
            Err(e) => {
                if attempt < max_retries {
                    tokio::time::sleep(Duration::from_millis(250 * (1u64 << attempt))).await;
                    attempt += 1;
                    continue;
                }
                return Err(e);
            }
        }
    }
}

pub(crate) async fn post_upstream_json_with_headers(
    endpoint_url: &str,
    extra_headers: &[(String, String)],
    payload: &Value,
) -> Result<(u16, String, Zeroizing<Vec<u8>>), ProxyError> {
    let (is_https, host, port, path) = parse_upstream_url(endpoint_url)?;
    let req_bytes = build_upstream_http_request_with_encoding(
        is_https,
        &host,
        port,
        &path,
        extra_headers,
        payload,
        true,
    )?;
    post_upstream_json_raw(is_https, host, port, req_bytes).await
}

pub(crate) async fn post_upstream_sse_stream_with_headers_retry(
    endpoint_url: &str,
    extra_headers: &[(String, String)],
    payload: &Value,
    tenant_id: String,
    usage_ledger: Option<Arc<ZdrMeterLedger>>,
    dialect: UsageDialect,
    max_retries: usize,
) -> Result<(u16, String, tokio::sync::mpsc::Receiver<Zeroizing<Vec<u8>>>), ProxyError> {
    let mut attempt = 0usize;
    loop {
        let scanner = SseUsageScanner::with_dialect(tenant_id.clone(), usage_ledger.clone(), dialect);
        match post_upstream_sse_stream_with_headers(endpoint_url, extra_headers, payload, scanner)
            .await
        {
            Ok((st, ct, rx)) => {
                if attempt < max_retries && is_transient_upstream_status(st) {
                    tokio::time::sleep(Duration::from_millis(250 * (1u64 << attempt))).await;
                    attempt += 1;
                    continue;
                }
                return Ok((st, ct, rx));
            }
            Err(e) => {
                if attempt < max_retries {
                    tokio::time::sleep(Duration::from_millis(250 * (1u64 << attempt))).await;
                    attempt += 1;
                    continue;
                }
                return Err(e);
            }
        }
    }
}

pub(crate) async fn post_upstream_sse_stream_with_retry(
    endpoint_url: &str,
    api_key: Option<&Zeroizing<String>>,
    payload: &Value,
    tenant_id: String,
    usage_ledger: Option<Arc<ZdrMeterLedger>>,
    max_retries: usize,
) -> Result<(u16, String, tokio::sync::mpsc::Receiver<Zeroizing<Vec<u8>>>), ProxyError> {
    let mut hdrs = Vec::new();
    if let Some(k) = api_key {
        hdrs.push(("Authorization".to_string(), format!("Bearer {}", k.as_str())));
    }
    post_upstream_sse_stream_with_headers_retry(
        endpoint_url,
        &hdrs,
        payload,
        tenant_id,
        usage_ledger,
        UsageDialect::OpenAi,
        max_retries,
    )
    .await
}

pub(crate) async fn post_upstream_sse_stream_with_headers(
    endpoint_url: &str,
    extra_headers: &[(String, String)],
    payload: &Value,
    usage_scanner: SseUsageScanner,
) -> Result<(u16, String, tokio::sync::mpsc::Receiver<Zeroizing<Vec<u8>>>), ProxyError> {
    let (is_https, host, port, path) = parse_upstream_url(endpoint_url)?;
    let req_bytes =
        build_upstream_http_request_with_headers(is_https, &host, port, &path, extra_headers, payload)?;
    post_upstream_sse_stream_raw(is_https, host, port, req_bytes, usage_scanner).await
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
) -> Result<(crate::http_pool::TlsStream, bool), ProxyError> {
    if let Some(mut pooled) = crate::http_pool::take_tls(host, port)
        && pooled.write_all(req_bytes).is_ok()
        && pooled.flush().is_ok()
    {
        return Ok((pooled, true));
    }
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
    Ok((tls, false))
}

fn connect_tls_fresh_blocking(
    host: &str,
    port: u16,
    req_bytes: &[u8],
) -> Result<crate::http_pool::TlsStream, ProxyError> {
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

async fn connect_tcp_async_pooled(
    host: &str,
    port: u16,
    req_bytes: &[u8],
) -> Result<(TcpStream, bool), ProxyError> {
    if let Some(mut pooled) = crate::http_pool::take_tcp(host, port) {
        let wrote = tokio::time::timeout(Duration::from_secs(UPSTREAM_TIMEOUT_SECS), async {
            pooled.write_all(req_bytes).await?;
            pooled.flush().await
        })
        .await;
        if matches!(wrote, Ok(Ok(()))) {
            return Ok((pooled, true));
        }
    }
    let stream = connect_tcp_fresh_async(host, port, req_bytes).await?;
    Ok((stream, false))
}

async fn connect_tcp_fresh_async(
    host: &str,
    port: u16,
    req_bytes: &[u8],
) -> Result<TcpStream, ProxyError> {
    let addr = format!("{host}:{port}");
    let mut stream = tokio::time::timeout(
        Duration::from_secs(UPSTREAM_TIMEOUT_SECS),
        TcpStream::connect(&addr),
    )
    .await
    .map_err(|_| ProxyError::Transport("connect timeout".to_string()))?
    .map_err(|e| ProxyError::Transport(format!("connect failed: {e}")))?;

    tokio::time::timeout(Duration::from_secs(UPSTREAM_TIMEOUT_SECS), async {
        stream.write_all(req_bytes).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| ProxyError::Transport("write timeout".to_string()))?
    .map_err(|e| ProxyError::Transport(format!("write failed: {e}")))?;
    Ok(stream)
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

pub(crate) async fn post_upstream_json(
    endpoint_url: &str,
    api_key: Option<&Zeroizing<String>>,
    payload: &Value,
) -> Result<(u16, String, Zeroizing<Vec<u8>>), ProxyError> {
    let (is_https, host, port, path) = parse_upstream_url(endpoint_url)?;
    let mut hdrs = Vec::new();
    if let Some(k) = api_key {
        hdrs.push(("Authorization".to_string(), format!("Bearer {}", k.as_str())));
    }
    let req_bytes = build_upstream_http_request_with_encoding(
        is_https, &host, port, &path, &hdrs, payload, true,
    )?;
    post_upstream_json_raw(is_https, host, port, req_bytes).await
}

async fn post_upstream_json_raw(
    is_https: bool,
    host: String,
    port: u16,
    req_bytes: Zeroizing<Vec<u8>>,
) -> Result<(u16, String, Zeroizing<Vec<u8>>), ProxyError> {
    if is_https {
        return tokio::time::timeout(
            Duration::from_secs(UPSTREAM_TIMEOUT_SECS),
            tokio::task::spawn_blocking(move || {
                let (mut tls, was_reused) = connect_tls_blocking(&host, port, &req_bytes)?;
                let (hdrs, leftover) = match read_headers_blocking(&mut tls, "application/json") {
                    Ok(v) => v,
                    Err(_) if was_reused => {
                        tls = connect_tls_fresh_blocking(&host, port, &req_bytes)?;
                        read_headers_blocking(&mut tls, "application/json")?
                    }
                    Err(e) => return Err(e),
                };
                let mut body_raw = leftover;
                let mut buf = Zeroizing::new([0u8; 8192]);
                let mut hit_eof = false;
                if hdrs.is_chunked || hdrs.content_length.is_none_or(|cl| body_raw.len() < cl) {
                    loop {
                        if let Some(cl) = hdrs.content_length
                            && !hdrs.is_chunked
                            && body_raw.len() >= cl
                        {
                            break;
                        }
                        if hdrs.is_chunked
                            && decode_chunked_body_checked(&body_raw)
                                .is_ok_and(|(_, done)| done)
                        {
                            break;
                        }
                        let n = tls
                            .read(&mut buf[..])
                            .map_err(|e| ProxyError::Transport(format!("tls read failed: {e}")))?;
                        if n == 0 {
                            hit_eof = true;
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
                let (body_out, clean_for_pool) = if hdrs.is_chunked {
                    let (decoded, done) = decode_chunked_body_checked(&body_raw)?;
                    (decoded, hdrs.keep_alive && !hit_eof && done)
                } else if let Some(cl) = hdrs.content_length {
                    let exact = body_raw.len() == cl;
                    let end = cl.min(body_raw.len());
                    (
                        Zeroizing::new(body_raw[..end].to_vec()),
                        hdrs.keep_alive && !hit_eof && exact,
                    )
                } else {
                    (body_raw, false)
                };
                if clean_for_pool {
                    crate::http_pool::put_tls(host, port, tls);
                }
                let final_body = if hdrs.is_gzip {
                    Zeroizing::new(
                        crate::api_limits_v4::gzip_decompress(&body_out, MAX_UPSTREAM_RESPONSE_BYTES)
                            .map_err(|_| ProxyError::InvalidResponse)?,
                    )
                } else {
                    body_out
                };
                Ok((hdrs.status, hdrs.content_type, final_body))
            }),
        )
        .await
        .map_err(|_| ProxyError::Transport("https request timeout".to_string()))?
        .map_err(|e| ProxyError::Transport(format!("https task join failed: {e}")))?;
    }

    let (mut stream, was_reused) = connect_tcp_async_pooled(&host, port, &req_bytes).await?;
    let (hdrs, leftover) = match read_headers_async(&mut stream, "application/json").await {
        Ok(v) => v,
        Err(_) if was_reused => {
            stream = connect_tcp_fresh_async(&host, port, &req_bytes).await?;
            read_headers_async(&mut stream, "application/json").await?
        }
        Err(e) => return Err(e),
    };
    let mut body_raw = leftover;
    let mut buf = Zeroizing::new([0u8; 8192]);
    let mut hit_eof = false;
    if hdrs.is_chunked || hdrs.content_length.is_none_or(|cl| body_raw.len() < cl) {
        loop {
            if let Some(cl) = hdrs.content_length
                && !hdrs.is_chunked
                && body_raw.len() >= cl
            {
                break;
            }
            if hdrs.is_chunked
                && decode_chunked_body_checked(&body_raw).is_ok_and(|(_, done)| done)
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
                hit_eof = true;
                break;
            }
            if body_raw.len().saturating_add(n) > MAX_UPSTREAM_RESPONSE_BYTES {
                return Err(ProxyError::Transport("upstream response too large".to_string()));
            }
            body_raw.extend_from_slice(&buf[..n]);
        }
    }
    let (body_out, clean_for_pool) = if hdrs.is_chunked {
        let (decoded, done) = decode_chunked_body_checked(&body_raw)?;
        (decoded, hdrs.keep_alive && !hit_eof && done)
    } else if let Some(cl) = hdrs.content_length {
        let exact = body_raw.len() == cl;
        let end = cl.min(body_raw.len());
        (
            Zeroizing::new(body_raw[..end].to_vec()),
            hdrs.keep_alive && !hit_eof && exact,
        )
    } else {
        (body_raw, false)
    };
    if clean_for_pool {
        crate::http_pool::put_tcp(host, port, stream);
    }
    let final_body = if hdrs.is_gzip {
        Zeroizing::new(
            crate::api_limits_v4::gzip_decompress(&body_out, MAX_UPSTREAM_RESPONSE_BYTES)
                .map_err(|_| ProxyError::InvalidResponse)?,
        )
    } else {
        body_out
    };
    Ok((hdrs.status, hdrs.content_type, final_body))
}

pub(crate) async fn post_upstream_sse_stream(
    endpoint_url: &str,
    api_key: Option<&Zeroizing<String>>,
    payload: &Value,
    usage_scanner: SseUsageScanner,
) -> Result<(u16, String, tokio::sync::mpsc::Receiver<Zeroizing<Vec<u8>>>), ProxyError> {
    let (is_https, host, port, path) = parse_upstream_url(endpoint_url)?;
    let req_bytes = build_upstream_http_request(is_https, &host, port, &path, api_key, payload)?;
    post_upstream_sse_stream_raw(is_https, host, port, req_bytes, usage_scanner).await
}

async fn post_upstream_sse_stream_raw(
    is_https: bool,
    host: String,
    port: u16,
    req_bytes: Zeroizing<Vec<u8>>,
    mut usage_scanner: SseUsageScanner,
) -> Result<(u16, String, tokio::sync::mpsc::Receiver<Zeroizing<Vec<u8>>>), ProxyError> {
    let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel::<Zeroizing<Vec<u8>>>(64);

    if is_https {
        let (head_tx, head_rx) =
            tokio::sync::oneshot::channel::<Result<(u16, String), ProxyError>>();
        tokio::task::spawn_blocking(move || {
            let (mut tls, was_reused) = match connect_tls_blocking(&host, port, &req_bytes) {
                Ok(t) => t,
                Err(e) => {
                    let _ = head_tx.send(Err(e));
                    return;
                }
            };
            let (hdrs, leftover) = match read_headers_blocking(&mut tls, "text/event-stream") {
                Ok(v) => v,
                Err(_) if was_reused => match connect_tls_fresh_blocking(&host, port, &req_bytes) {
                    Ok(fresh) => {
                        tls = fresh;
                        match read_headers_blocking(&mut tls, "text/event-stream") {
                            Ok(v) => v,
                            Err(e) => {
                                let _ = head_tx.send(Err(e));
                                return;
                            }
                        }
                    }
                    Err(e) => {
                        let _ = head_tx.send(Err(e));
                        return;
                    }
                },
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
            let can_pool = hdrs.keep_alive && (hdrs.is_chunked || hdrs.content_length.is_some());
            let mut finished_cleanly = false;
            let mut framing = StreamFraming::from_headers(&hdrs);
            if !leftover.is_empty() {
                match framing.process(&leftover) {
                    Ok((out, done)) => {
                        usage_scanner.feed(&out);
                        if !out.is_empty() && chunk_tx.blocking_send(out).is_err() {
                            usage_scanner.flush();
                            return;
                        }
                        if done {
                            finished_cleanly = true;
                        }
                    }
                    Err(_) => {
                        usage_scanner.flush();
                        return;
                    }
                }
            }
            if !finished_cleanly && framing.is_finished_before_read() {
                finished_cleanly = true;
            }
            if !finished_cleanly {
                let mut buf = Zeroizing::new([0u8; 8192]);
                loop {
                    let n = match tls.read(&mut buf[..]) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    match framing.process(&buf[..n]) {
                        Ok((out, done)) => {
                            usage_scanner.feed(&out);
                            if !out.is_empty() && chunk_tx.blocking_send(out).is_err() {
                                break;
                            }
                            if done {
                                finished_cleanly = true;
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
            usage_scanner.flush();
            if can_pool && finished_cleanly {
                crate::http_pool::put_tls(host, port, tls);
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

    let (mut stream, was_reused) = connect_tcp_async_pooled(&host, port, &req_bytes).await?;
    let (hdrs, leftover) = match read_headers_async(&mut stream, "text/event-stream").await {
        Ok(v) => v,
        Err(_) if was_reused => {
            stream = connect_tcp_fresh_async(&host, port, &req_bytes).await?;
            read_headers_async(&mut stream, "text/event-stream").await?
        }
        Err(e) => return Err(e),
    };
    let status = hdrs.status;
    let content_type = hdrs.content_type.clone();
    let can_pool = hdrs.keep_alive && (hdrs.is_chunked || hdrs.content_length.is_some());
    let mut framing = StreamFraming::from_headers(&hdrs);

    tokio::spawn(async move {
        let mut finished_cleanly = false;
        if !leftover.is_empty() {
            match framing.process(&leftover) {
                Ok((out, done)) => {
                    usage_scanner.feed(&out);
                    if !out.is_empty() && chunk_tx.send(out).await.is_err() {
                        usage_scanner.flush();
                        return;
                    }
                    if done {
                        finished_cleanly = true;
                    }
                }
                Err(_) => {
                    usage_scanner.flush();
                    return;
                }
            }
        }
        if !finished_cleanly && framing.is_finished_before_read() {
            finished_cleanly = true;
        }
        if !finished_cleanly {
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
                        usage_scanner.feed(&out);
                        if !out.is_empty() && chunk_tx.send(out).await.is_err() {
                            break;
                        }
                        if done {
                            finished_cleanly = true;
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
        usage_scanner.flush();
        if can_pool && finished_cleanly {
            crate::http_pool::put_tcp(host, port, stream);
        }
    });

    Ok((status, content_type, chunk_rx))
}

#[derive(Debug, Default, Clone)]
struct SplitAttemptUsage {
    arch_model: String,
    arch_pt: u64,
    arch_ca: u64,
    arch_ct: u64,
    editor_model: String,
    edit_pt: u64,
    edit_ca: u64,
    edit_ct: u64,
}

impl SplitAttemptUsage {
    fn has_spent_tokens(&self) -> bool {
        self.arch_pt > 0
            || self.arch_ca > 0
            || self.arch_ct > 0
            || self.edit_pt > 0
            || self.edit_ca > 0
            || self.edit_ct > 0
    }

    fn to_json_with_main(&self, main_pt: u64, main_ca: u64, main_ct: u64) -> Value {
        json!({
            "architect_model": self.arch_model,
            "architect_prompt_tokens": self.arch_pt.saturating_add(main_pt),
            "architect_cached_tokens": self.arch_ca.saturating_add(main_ca),
            "architect_completion_tokens": self.arch_ct.saturating_add(main_ct),
            "editor_model": self.editor_model,
            "editor_prompt_tokens": self.edit_pt,
            "editor_cached_tokens": self.edit_ca,
            "editor_completion_tokens": self.edit_ct,
        })
    }
}

enum ArchitectSplitOutcome {
    Accepted(ProxyResponse),
    Fallback(SplitAttemptUsage),
}

fn wrap_sse_with_prior_split_usage(
    mut upstream: tokio::sync::mpsc::Receiver<Zeroizing<Vec<u8>>>,
    prior: SplitAttemptUsage,
    fallback_model: String,
) -> tokio::sync::mpsc::Receiver<Zeroizing<Vec<u8>>> {
    let (tx, rx) = tokio::sync::mpsc::channel::<Zeroizing<Vec<u8>>>(64);
    tokio::spawn(async move {
        let mut buf = String::new();
        let mut emitted_split = false;
        while let Some(chunk) = upstream.recv().await {
            buf.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(pos) = buf.find('\n') {
                let line = buf[..=pos].to_string();
                buf.drain(..=pos);
                let trimmed = line.trim();
                if let Some(payload) = trimmed.strip_prefix("data:").map(str::trim) {
                    if payload == "[DONE]" {
                        if !emitted_split {
                            let su = prior.to_json_with_main(0, 0, 0);
                            let extra = json!({
                                "id": "chatcmpl-split-fb",
                                "object": "chat.completion.chunk",
                                "created": 0,
                                "model": fallback_model,
                                "choices": [],
                                "usage": { "prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0 },
                                "agd_split_usage": su,
                            });
                            if tx
                                .send(Zeroizing::new(format!("data: {extra}\n\n").into_bytes()))
                                .await
                                .is_err()
                            {
                                return;
                            }
                            emitted_split = true;
                        }
                        if tx.send(Zeroizing::new(line.into_bytes())).await.is_err() {
                            return;
                        }
                        continue;
                    }
                    if !emitted_split
                        && payload.starts_with('{')
                        && let Ok(mut evt) = serde_json::from_str::<Value>(payload)
                        && evt.get("usage").is_some_and(Value::is_object)
                    {
                        let (mpt, mca, mct) = extract_usage_counts(&evt);
                        evt["agd_split_usage"] = prior.to_json_with_main(mpt, mca, mct);
                        emitted_split = true;
                        let out = format!("data: {evt}\n");
                        if tx.send(Zeroizing::new(out.into_bytes())).await.is_err() {
                            return;
                        }
                        continue;
                    }
                }
                if tx.send(Zeroizing::new(line.into_bytes())).await.is_err() {
                    return;
                }
            }
        }
        if !buf.is_empty() {
            let _ = tx.send(Zeroizing::new(buf.into_bytes())).await;
        }
    });
    rx
}

#[allow(clippy::too_many_arguments)]
async fn try_architect_editor_split_openai(
    arch_url: &str,
    arch_key: Option<&Zeroizing<String>>,
    editor_url: &str,
    editor_key: Option<&Zeroizing<String>>,
    editor_model: &str,
    cfg: &UpstreamOpenAiConfig,
    orig_req: &Value,
    opt_req: &Value,
    meta: &ProxyRequestMeta,
    stream: bool,
    tokens_saved: u64,
) -> ArchitectSplitOutcome {
    let mut spent = SplitAttemptUsage {
        arch_model: cfg.default_model.clone(),
        editor_model: editor_model.to_string(),
        ..SplitAttemptUsage::default()
    };
    if crate::egress::validate_egress_url(editor_url, cfg.allow_loopback).is_err() {
        return ArchitectSplitOutcome::Fallback(spent);
    }

    // Stage 1: Frontier Architect emits concise spec only (no tools, capped output).
    let mut arch_req = opt_req.clone();
    arch_req["model"] = Value::String(cfg.default_model.clone());
    arch_req["stream"] = Value::Bool(false);
    arch_req["max_tokens"] = json!(640);
    if let Some(obj) = arch_req.as_object_mut() {
        obj.remove("stream_options");
        obj.remove("tools");
        obj.remove("tool_choice");
    }
    if let Some(msgs) = arch_req.get_mut("messages").and_then(Value::as_array_mut) {
        msgs.push(json!({
            "role": "user",
            "content": "Provide ONLY a concise bulleted implementation spec (exact signatures, edge cases, invariants, return/error rules) in <=12 short bullets so another engineer can write the code. Do NOT write full source code."
        }));
    }
    let Ok((st_a, _, body_a)) = post_upstream_json_with_retry(arch_url, arch_key, &arch_req, 1).await
    else {
        return ArchitectSplitOutcome::Fallback(spent);
    };
    if !(200..300).contains(&st_a) {
        return ArchitectSplitOutcome::Fallback(spent);
    }
    let Ok(parsed_a) = serde_json::from_slice::<Value>(&body_a) else {
        return ArchitectSplitOutcome::Fallback(spent);
    };
    let (pt_a, ca_a, ct_a) = extract_usage_counts(&parsed_a);
    spent.arch_pt = pt_a;
    spent.arch_ca = ca_a;
    spent.arch_ct = ct_a;
    if let Some(ledger) = meta.usage_ledger.as_deref() {
        ledger.record_usage_delta(&meta.tenant_id, pt_a, ca_a, ct_a);
    }
    let Some(arch_spec) = parsed_a
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
    else {
        return ArchitectSplitOutcome::Fallback(spent);
    };
    if arch_spec.len() < 40 || arch_spec.len() > 4_000 {
        return ArchitectSplitOutcome::Fallback(spent);
    }

    // Stage 2: Fast/Tier-0 Editor writes the actual tool call(s) under full verification.
    let mut edit_req = opt_req.clone();
    edit_req["model"] = Value::String(editor_model.to_string());
    edit_req["stream"] = Value::Bool(false);
    if let Some(obj) = edit_req.as_object_mut() {
        obj.remove("stream_options");
        obj.remove("chat_template_kwargs");
        obj.remove("enable_thinking");
    }
    if let Some(msgs) = edit_req.get_mut("messages").and_then(Value::as_array_mut) {
        msgs.push(json!({
            "role": "user",
            "content": format!("Follow this exact implementation spec (every edge case and convention) and emit the edit_file/write_file tool call(s) now:\n{arch_spec}")
        }));
    }
    let Ok((st_e, _, body_e)) =
        post_upstream_json_with_retry(editor_url, editor_key, &edit_req, 1).await
    else {
        return ArchitectSplitOutcome::Fallback(spent);
    };
    if !(200..300).contains(&st_e) {
        return ArchitectSplitOutcome::Fallback(spent);
    }
    let Ok(mut parsed_e) = serde_json::from_slice::<Value>(&body_e) else {
        return ArchitectSplitOutcome::Fallback(spent);
    };
    let (pt_e, ca_e, ct_e) = extract_usage_counts(&parsed_e);
    spent.edit_pt = pt_e;
    spent.edit_ca = ca_e;
    spent.edit_ct = ct_e;
    if let Some(ledger) = meta.usage_ledger.as_deref() {
        ledger.record_usage_delta(&meta.tenant_id, pt_e, ca_e, ct_e);
    }

    let _ = crate::api_limits::rehydrate_compact_edit_tool_calls(
        orig_req,
        &mut parsed_e,
        UsageDialect::OpenAi,
    );
    let _ = crate::api_limits_v5::repair_edit_target_drift(
        orig_req,
        &mut parsed_e,
        UsageDialect::OpenAi,
    );
    let (_, all_valid) =
        crate::proxy_accel::repair_nonstream_tool_calls(orig_req, &mut parsed_e, UsageDialect::OpenAi);
    if !all_valid {
        return ArchitectSplitOutcome::Fallback(spent);
    }
    let has_edit_or_write = parsed_e
        .pointer("/choices/0/message/tool_calls")
        .and_then(Value::as_array)
        .is_some_and(|tcs| {
            tcs.iter().any(|tc| {
                let n = tc
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                matches!(
                    n.as_str(),
                    "edit_file" | "write_file" | "replace" | "str_replace" | "apply_patch"
                )
            })
        });
    if !has_edit_or_write {
        return ArchitectSplitOutcome::Fallback(spent);
    }
    if meta.auto_verify {
        let _ = crate::api_limits_v5::maybe_fuse_edit_and_verify(
            orig_req,
            &mut parsed_e,
            UsageDialect::OpenAi,
        );
    }
    if !crate::api_limits_v3::verify_semantic_draft(orig_req, &parsed_e, UsageDialect::OpenAi).ok {
        return ArchitectSplitOutcome::Fallback(spent);
    }

    let split_usage = spent.to_json_with_main(0, 0, 0);
    parsed_e["model"] = Value::String(editor_model.to_string());
    parsed_e["agd_split_usage"] = split_usage.clone();

    let total_pt = pt_a.saturating_add(pt_e);
    let total_ca = ca_a.saturating_add(ca_e);
    let total_ct = ct_a.saturating_add(ct_e);
    if stream {
        let id = parsed_e
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("chatcmpl-split");
        let tcs = parsed_e
            .pointer("/choices/0/message/tool_calls")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let fr = parsed_e
            .pointer("/choices/0/finish_reason")
            .and_then(Value::as_str)
            .unwrap_or("tool_calls");
        let usage = parsed_e.get("usage");
        let sse = crate::proxy_accel::build_json_tool_calls_sse_with_split(
            id,
            editor_model,
            tcs,
            fr,
            usage,
            Some(&split_usage),
        );
        return ArchitectSplitOutcome::Accepted(ProxyResponse {
            status: 200,
            content_type: "text/event-stream".to_string(),
            body: ProxyBody::Buffered(sse),
            route: "fast".to_string(),
            selected_model: editor_model.to_string(),
            zero_token_hit: false,
            truncation_escalated: false,
            prompt_tokens: total_pt,
            cached_prompt_tokens: total_ca,
            completion_tokens: total_ct,
            tokens_saved,
            virtual_tool_hops: 0,
        });
    }

    let Ok(raw_vec) = serde_json::to_vec(&parsed_e) else {
        return ArchitectSplitOutcome::Fallback(spent);
    };
    let body = Zeroizing::new(raw_vec);
    ArchitectSplitOutcome::Accepted(ProxyResponse {
        status: 200,
        content_type: "application/json".to_string(),
        body: ProxyBody::Buffered(body),
        route: "fast".to_string(),
        selected_model: editor_model.to_string(),
        zero_token_hit: false,
        truncation_escalated: false,
        prompt_tokens: total_pt,
        cached_prompt_tokens: total_ca,
        completion_tokens: total_ct,
        tokens_saved,
        virtual_tool_hops: 0,
    })
}

/// Full amplified ZDR chat completion pipeline (strictly in volatile RAM).
pub async fn handle_chat_completion(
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

    // 0. Check verified zero-token native tool-call synthesis BEFORE compaction/AST-folding
    //    mutates file line numbers or replaces re-reads with stubs/deltas.
    let orig_req_for_rehydration = req_json.clone();
    let zth_calls: Option<Vec<crate::proxy_accel::SynthesizedToolCall>> =
        crate::proxy_accel::try_zero_token_tool_call_intercept(&req_json, UsageDialect::OpenAi)
            .map(|tc| {
                let mut v = vec![tc];
                if meta.auto_verify
                    && let Some((exec_name, arg_key, cmd)) =
                        crate::api_limits_v5::infer_or_find_verify_command(
                            &req_json,
                            UsageDialect::OpenAi,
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
                            UsageDialect::OpenAi,
                        )
                        .or_else(|| {
                            crate::api_limits_v12::try_zero_token_turn1_bootstrap(
                                &req_json,
                                UsageDialect::OpenAi,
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
                            UsageDialect::OpenAi,
                        )
                    })
                    .flatten()
            });
    if let Some(tcs) = zth_calls {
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
                UsageDialect::OpenAi,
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
        let payload =
            crate::proxy_accel::build_tool_calls_json(&model_label, &tcs, UsageDialect::OpenAi);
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

    // 0c. v12: Zero-token post-green completion after verified edit + exit-0 test run.
    if meta.post_green
        && let Some(ans) =
            crate::api_limits_v12::try_zero_token_post_green_reply(&req_json, UsageDialect::OpenAi)
    {
        let model_label = req_json
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&cfg.default_model)
            .to_string();
        let id = format!("chatcmpl-aess-pg-{}", now_unix_secs());
        let est_saved = ((req_body.len() / 4) as u64).saturating_add(16);
        if stream {
            let sse = build_openai_sse_body(&id, &model_label, &ans, "stop");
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
        let payload = build_openai_completion_json(&id, &model_label, &ans, 0, 0, "stop");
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

    // 0b. v9 #4: Zero-token in-RAM structured JSON / AST / test-summary query intercept.
    if meta.zero_token_queries
        && let Some(ans) =
            crate::api_limits_v9::try_zero_token_history_query(&req_json, UsageDialect::OpenAi)
    {
        let id = format!("chatcmpl-aess-q-{}", now_unix_secs());
        let est_saved = ((req_body.len() / 4) as u64).saturating_add(16);
        if stream {
            let sse = build_openai_sse_body(&id, &cfg.default_model, &ans, "stop");
            return Ok(ProxyResponse {
                status: 200,
                content_type: "text/event-stream".to_string(),
                body: ProxyBody::Buffered(sse),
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
        let payload =
            build_openai_completion_json(&id, &cfg.default_model, &ans, 0, 0, "stop");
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

    // 1. Prefix-stable KV-cache-safe tool output compaction + lossless tool schema whitespace normalization.
    if meta.stabilize_prefix {
        crate::api_limits_v2::stabilize_kv_prefix(&mut req_json, UsageDialect::OpenAi);
    }
    let pruned_chars = if meta.prune_tools {
        let count = if let Some(st) = meta.session_tools.as_deref() {
            st.prune_or_apply_sticky_mcp_tools(
                &meta.tenant_id,
                &mut req_json,
                UsageDialect::OpenAi,
            )
        } else {
            crate::api_limits_v6::prune_turn0_mcp_tools(&mut req_json, UsageDialect::OpenAi)
        };
        count * 240
    } else {
        0
    };
    if meta.clarify_ambiguous {
        crate::api_limits_v7::maybe_append_clarify_directive(&mut req_json, UsageDialect::OpenAi);
    }
    let msg_chars_saved_pre = req_json
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .map(|msgs| compact_openai_messages(msgs))
        .unwrap_or(0)
        .saturating_add(pruned_chars);
    // Run multi-file subtraction & focus slicing AFTER compaction so duplicate/delta reads
    // collapse identically first. When GBNF patch mode is active, preserve exact original 1-based
    // line numbers on kept lines so L<n>/D<n>/I<n> patches compose cleanly with slicing!
    let subtract_chars_saved = if meta.focus_slice {
        crate::api_limits_v11::subtract_irrelevant_code_files(&mut req_json, UsageDialect::OpenAi)
    } else {
        0
    };
    let focus_chars_saved = if meta.focus_slice {
        crate::api_limits_v9::focus_slice_large_code_tools_anchored(
            &mut req_json,
            UsageDialect::OpenAi,
            meta.gbnf_patch,
        )
    } else {
        0
    };
    let model_perf_key = format!(
        "{}|{}",
        cfg.endpoint_url.as_deref().unwrap_or(""),
        req_json
            .get("model")
            .and_then(Value::as_str)
            .filter(|m| !is_auto_alias(m))
            .unwrap_or(&cfg.default_model)
    );
    if let Some(perf) = meta.endpoint_perf.as_deref() {
        crate::api_limits_v11::observe_trailing_edit_tool_results(
            &req_json,
            UsageDialect::OpenAi,
            perf,
            &model_perf_key,
        );
    }
    let effective_compact_out = meta.compact_out
        && !meta.gbnf_patch
        && !meta
            .endpoint_perf
            .as_deref()
            .is_some_and(|p| p.is_compact_out_disabled(&model_perf_key));
    if effective_compact_out {
        let thr_model = req_json
            .get("model")
            .and_then(Value::as_str)
            .filter(|m| !is_auto_alias(m))
            .unwrap_or(&cfg.default_model);
        let min_lines = crate::api_limits::adaptive_pipe_line_threshold(thr_model);
        let _ = crate::api_limits::number_read_file_tool_outputs_min_lines(
            &mut req_json,
            UsageDialect::OpenAi,
            min_lines,
        );
    }
    let msg_chars_saved = msg_chars_saved_pre
        .saturating_add(subtract_chars_saved)
        .saturating_add(focus_chars_saved);
    let tool_chars_saved = compact_tool_definitions(&mut req_json)
        .saturating_add(crate::proxy_accel::factor_mcp_tool_schemas(&mut req_json))
        .saturating_add(if meta.micro_schema {
            crate::api_limits_v10::micro_compact_tool_schemas(&mut req_json)
        } else {
            0
        });
    let loop_detected =
        crate::proxy_accel::detect_and_break_repeat_loop(&mut req_json, UsageDialect::OpenAi);
    if meta.epistemic_guard {
        crate::api_limits_v2::inject_contract_conflict_warning(&mut req_json, UsageDialect::OpenAi);
    }
    let branch_pruned_saved =
        crate::api_limits_v3::prune_superseded_failed_branches(&mut req_json, UsageDialect::OpenAi);
    let checkpoint_saved = crate::api_limits_v3::crystallize_context_checkpoint(
        &mut req_json,
        40_000,
        18,
        UsageDialect::OpenAi,
    );
    let cliff_saved = if let Some(limit) = meta
        .max_context_tokens
        .or_else(|| meta.avoid_long_context_cliff.then_some(190_000))
    {
        crate::api_limits_v3::evict_to_context_cliff(&mut req_json, limit, UsageDialect::OpenAi)
    } else {
        0
    };
    let tokens_saved = ((msg_chars_saved
        .saturating_add(tool_chars_saved)
        .saturating_add(branch_pruned_saved)
        .saturating_add(checkpoint_saved)
        .saturating_add(cliff_saved))
        / 4) as u64;

    // 2. Explicit transparent auto-tiering (never downgrades a user-pinned model name).
    let (req_features, decision) = crate::jepa_router::route_snapshot(
        &req_json,
        meta.router_calibrator.as_deref(),
        cfg.fast_model.as_deref(),
    );
    let req_bucket = crate::api_limits_v6::feature_bucket(&req_features);
    let routing_regime = decision.regime;
    let is_auto_model = req_json.get("model").and_then(Value::as_str).is_some_and(is_auto_alias);
    // A calibrated refusal is final for this request revision.
    let (mut selected_model, mut tier_route) =
        select_model_tier_with(&req_json, cfg, meta.auto_routing, || decision.use_fast);
    if (loop_detected
        || crate::jepa_router::is_high_risk_fast_tier_task(&orig_req_for_rehydration))
        && tier_route == "fast"
    {
        selected_model = cfg.default_model.clone();
        tier_route = "standard";
    }
    req_json["model"] = Value::String(selected_model.clone());

    // 2a. Owner-curated read-only public analytic scope grounding (zero customer data).
    if let Some(pool) = meta.shared_pool.as_deref()
        && let Some(hit) = crate::api_limits::try_public_analytic_scope_grounding(
            &req_json,
            pool,
            UsageDialect::OpenAi,
        )
    {
        match hit {
            crate::api_limits::PublicScopeHit::DirectAnswer(ans) => {
                let id = format!("chatcmpl-aess-pub-{}", now_unix_secs());
                let est_saved = tokens_saved.saturating_add((ans.len() / 4).max(1) as u64);
                if stream {
                    let sse = build_openai_sse_body(&id, &selected_model, &ans, "stop");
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
                        virtual_tool_hops: 0,
                    });
                }
                let payload =
                    build_openai_completion_json(&id, &selected_model, &ans, 0, 0, "stop");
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
                    UsageDialect::OpenAi,
                );
            }
        }
    }

    if effective_compact_out {
        crate::api_limits::append_compact_out_directive(&mut req_json, UsageDialect::OpenAi);
    }

    // 2b. Output & reasoning token controls (prefix-stable concise directive + `auto` low reasoning).
    let is_broad_migration = crate::api_limits_v9::first_user_text(&req_json, UsageDialect::OpenAi)
        .is_some_and(|p| crate::api_limits_v9::is_broad_refactor_intent(&p));
    if meta.concise
        && let Some(msgs) = req_json.get_mut("messages").and_then(Value::as_array_mut)
    {
        if let Some(sys) = msgs
            .iter_mut()
            .find(|m| matches!(m.get("role").and_then(Value::as_str), Some("system" | "developer")))
            && let Some(Value::String(s)) = sys.get_mut("content")
        {
            if !s.contains("Be maximally concise:") {
                s.push_str(CONCISE_DIRECTIVE);
            }
            if is_broad_migration && !s.contains("For migrations across >=6 files:") {
                s.push_str(BROAD_MIGRATION_HINT);
            }
        } else {
            let content = if is_broad_migration {
                format!(
                    "{}{}",
                    CONCISE_DIRECTIVE.trim_start(),
                    BROAD_MIGRATION_HINT
                )
            } else {
                CONCISE_DIRECTIVE.trim_start().to_string()
            };
            msgs.insert(0, json!({ "role": "system", "content": content }));
        }
    }
    let mut injected_reasoning_effort = false;
    // Skip dynamic `reasoning_effort` injection on Synthetic / `hf:` endpoints where changing
    // `reasoning_effort` renders into the system preamble and busts 20x KV-cache prefixes.
    let skip_dynamic_effort = cfg
        .endpoint_url
        .as_deref()
        .is_some_and(|u| u.to_ascii_lowercase().contains("synthetic"))
        || selected_model.starts_with("hf:");
    if (meta.auto_routing || is_auto_model)
        && !loop_detected
        && !skip_dynamic_effort
        && req_json.get("reasoning_effort").is_none()
        && let Some(obj) = req_json.as_object_mut()
    {
        let mut effort = decision.reasoning_band.openai_effort();
        if selected_model.to_ascii_lowercase().contains("qwen4")
            && matches!(effort, "minimal" | "medium")
        {
            effort = "low";
        }
        obj.insert("reasoning_effort".to_string(), json!(effort));
        injected_reasoning_effort = true;
    }
    if meta.tight_output {
        crate::api_limits_v4::apply_tight_output_controls(
            &mut req_json,
            UsageDialect::OpenAi,
            decision.reasoning_band,
        );
    }
    if meta.adaptive_triage {
        crate::api_limits_v5::append_adaptive_triage_hint(&mut req_json, UsageDialect::OpenAi);
    }

    let prompt_chars_total: usize = req_json
        .get("messages")
        .and_then(Value::as_array)
        .map(|msgs| msgs.iter().filter_map(|m| m.get("content")).map(value_text_len).sum())
        .unwrap_or(0);

    // 3. Turn-0 deterministic Aessence 0-token synthesis intercept (non-tool requests only).
    if let Some((code, _family)) = try_zero_token_chat_intercept(&req_json) {
        let id = format!("chatcmpl-aess-{}", now_unix_secs());
        let route = "fast".to_string();
        let est_saved = tokens_saved.saturating_add((code.len() / 4).max(1) as u64);
        if stream {
            let sse = build_openai_sse_body(&id, &selected_model, &code, "stop");
            return Ok(ProxyResponse {
                status: 200,
                content_type: "text/event-stream".to_string(),
                body: ProxyBody::Buffered(sse),
                route,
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
        let payload = build_openai_completion_json(&id, &selected_model, &code, 0, 0, "stop");
        let body = Zeroizing::new(serde_json::to_vec(&payload).map_err(|_| ProxyError::InvalidResponse)?);
        return Ok(ProxyResponse {
            status: 200,
            content_type: "application/json".to_string(),
            body: ProxyBody::Buffered(body),
            route,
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

    // 4. Select live upstream (Phase-2 hosted fast-model URL split, or cache-aware health-ranked
    //    ZDR arbitrage pool) & validate against T4 SSRF egress guard.
    let (cache_hit_ratio, out_to_in_ratio) = meta
        .usage_ledger
        .as_deref()
        .map(|l| l.tenant_ema_ratios(&meta.tenant_id))
        .unwrap_or((0.0, 0.05));
    let mut ranked_providers: Vec<&crate::jepa_router::UpstreamProviderEntry> =
        if !cfg.upstream_providers.is_empty() {
            if let Some(health) = meta.provider_health.as_deref() {
                health.rank_providers(
                    &cfg.upstream_providers,
                    cache_hit_ratio,
                    out_to_in_ratio,
                    privacy.zero_data_retention,
                    now_unix_secs(),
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
    let sticky_key = req_json
        .get("prompt_cache_key")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| compute_prompt_cache_key(&meta.tenant_id, &req_json));
    if ranked_providers.len() >= 2 {
        crate::api_limits_v6::reorder_providers_sticky(
            &mut ranked_providers,
            &meta.tenant_id,
            &sticky_key,
            cache_hit_ratio,
            out_to_in_ratio,
        );
    }
    let prefix_fp =
        crate::api_limits_v11::compute_stable_prefix_fp(&req_json, UsageDialect::OpenAi);
    let mut use_hosted_fast = tier_route == "fast"
        && cfg
            .fast_endpoint_url
            .as_deref()
            .is_some_and(|u| !u.is_empty());
    let std_endpoint_url = ranked_providers
        .first()
        .map(|p| p.endpoint_url.as_str())
        .or(cfg.endpoint_url.as_deref())
        .unwrap_or("");
    let std_perf_key = format!("{std_endpoint_url}|{}", cfg.default_model);
    if use_hosted_fast
        && let Some(perf) = meta.endpoint_perf.as_deref()
        && let Some(fast_url) = cfg.fast_endpoint_url.as_deref()
    {
        let fast_perf_key = format!("{fast_url}|{selected_model}");
        let est_pt = (prompt_chars_total / 4) as u64;
        if perf.should_prefer_warm_standard(
            &meta.tenant_id,
            prefix_fp,
            &fast_perf_key,
            &std_perf_key,
            est_pt,
            now_unix_secs(),
        ) {
            selected_model = cfg.default_model.clone();
            tier_route = "standard";
            use_hosted_fast = false;
            req_json["model"] = Value::String(selected_model.clone());
        }
    }
    if tier_route == "fast"
        && !use_hosted_fast
        && !crate::jepa_router::cascade_with_probes(
            &cfg.default_model,
            &selected_model,
            routing_regime,
            &req_features,
            || crate::api_limits_v11::has_real_assistant_turn(&req_json, UsageDialect::OpenAi),
            || (prompt_chars_total / 4) as u64,
        )
    {
        selected_model = cfg.default_model.clone();
        tier_route = "standard";
        req_json["model"] = Value::String(selected_model.clone());
    }
    if tier_route == "fast"
        && !use_hosted_fast
        && (prompt_chars_total / 4) >= 2_048
        && crate::api_limits_v11::has_real_assistant_turn(&req_json, UsageDialect::OpenAi)
        && crate::jepa_router::warm_standard_beats_cold_fast(&cfg.default_model, &selected_model)
        && let Some(perf) = meta.endpoint_perf.as_deref()
        && perf.has_warm_standard_prefix(
            &meta.tenant_id,
            prefix_fp,
            &std_perf_key,
            now_unix_secs(),
        )
    {
        selected_model = cfg.default_model.clone();
        tier_route = "standard";
        req_json["model"] = Value::String(selected_model.clone());
    }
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
    let escalate_url = cfg
        .endpoint_url
        .as_deref()
        .or_else(|| ranked_providers.first().map(|p| p.endpoint_url.as_str()))
        .unwrap_or(endpoint_url);
    let escalate_api_key = cfg
        .api_key
        .as_ref()
        .or_else(|| ranked_providers.first().and_then(|p| p.api_key.as_ref()));
    crate::egress::validate_egress_url(endpoint_url, cfg.allow_loopback)
        .map_err(|e| ProxyError::EgressBlocked(e.to_string()))?;
    if escalate_url != endpoint_url {
        crate::egress::validate_egress_url(escalate_url, cfg.allow_loopback)
            .map_err(|e| ProxyError::EgressBlocked(e.to_string()))?;
    }

    // 5. Inject content-free tenant-isolated `prompt_cache_key` when not supplied by caller.
    if cfg.inject_prompt_cache_key && req_json.get("prompt_cache_key").is_none() {
        let cache_key = compute_prompt_cache_key(&meta.tenant_id, &req_json);
        if let Some(obj) = req_json.as_object_mut() {
            obj.insert("prompt_cache_key".to_string(), Value::String(cache_key));
        }
    }

    // 5b. Auto-enable KV-prefix reuse on self-hosted llama.cpp/vLLM fast endpoints when unset.
    if use_hosted_fast && req_json.get("cache_prompt").is_none()
        && let Some(obj) = req_json.as_object_mut()
    {
        obj.insert("cache_prompt".to_string(), Value::Bool(true));
    }

    // 5b2. Raise default 1024..=2048 max_tokens headroom on broad multi-file refactors (>=4 files)
    // and high-risk tool-calling codegen on reasoning-capable models so thinking + tool calls
    // don't truncate mid-flight at 2048 tokens.
    if let Some(cur_max) = req_json.get("max_tokens").and_then(Value::as_u64)
        && (1024..=2048).contains(&cur_max)
        && req_json
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
    {
        let target_max = (cfg.max_output_tokens_cap as u64).min(4_096);
        if target_max > cur_max {
            let is_broad_loaded = crate::api_limits_v9::first_user_text(&req_json, UsageDialect::OpenAi)
                .is_some_and(|p| crate::api_limits_v9::is_broad_refactor_intent(&p))
                && req_json
                    .get("messages")
                    .and_then(Value::as_array)
                    .is_some_and(|msgs| {
                        msgs.iter()
                            .filter(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
                            .filter(|m| {
                                m.get("content")
                                    .and_then(Value::as_str)
                                    .is_some_and(|s| infer_code_hint(s).is_some())
                            })
                            .count()
                            >= 4
                    });
            let sel_low = selected_model.to_ascii_lowercase();
            let is_reasoning_model = [
                "deepseek", "kimi", "glm", "qwen", "qwq", "minimax",
            ]
            .iter()
            .any(|k| sel_low.contains(k));
            let is_high_risk_reasoning = is_reasoning_model
                && crate::jepa_router::is_high_risk_fast_tier_task(&orig_req_for_rehydration);
            if is_broad_loaded || is_high_risk_reasoning {
                req_json["max_tokens"] = json!(target_max);
            }
        }
    }

    // 5b3. Drop-in Architect (Frontier concise spec) -> Editor (Fast/Tier-0 tool calls) split
    // on high-spread Turn-1 high-risk codegen turns, billing BOTH upstream calls honestly.
    let split_fast_url = cfg
        .fast_endpoint_url
        .as_deref()
        .filter(|u| !u.is_empty());
    let split_fast_model = cfg.fast_model.as_deref().unwrap_or(&selected_model);
    let mut prior_split_fallback: Option<SplitAttemptUsage> = None;
    if is_auto_model
        && cfg.enable_speculative_cascade
        && tier_route == "standard"
        && (cfg.fast_model.is_some() || split_fast_url.is_some())
        && crate::jepa_router::should_run_architect_editor_split(
            &orig_req_for_rehydration,
            &cfg.default_model,
            split_fast_model,
            &req_features,
            crate::jepa_router::is_high_risk_fast_tier_task(&orig_req_for_rehydration),
            split_fast_url.is_some(),
        )
    {
        match try_architect_editor_split_openai(
            escalate_url,
            escalate_api_key,
            split_fast_url.unwrap_or(escalate_url),
            if split_fast_url.is_some() {
                cfg.fast_api_key.as_ref().or(cfg.api_key.as_ref())
            } else {
                escalate_api_key
            },
            split_fast_model,
            cfg,
            &orig_req_for_rehydration,
            &req_json,
            &meta,
            stream,
            tokens_saved,
        )
        .await
        {
            ArchitectSplitOutcome::Accepted(split_resp) => return Ok(split_resp),
            ArchitectSplitOutcome::Fallback(spent) => {
                if spent.has_spent_tokens() {
                    prior_split_fallback = Some(spent);
                }
            }
        }
    }

    // 5c. v8 #2: Sampler-enforced `@L` compact edit schema on fast/opt-in endpoints.
    if meta.ssa_plan && tier_route == "fast" {
        crate::api_limits_v10::append_ssa_abstention_directive(&mut req_json, UsageDialect::OpenAi);
    }
    let orig_tools = req_json.get("tools").cloned();
    let injected_chat_template_kwargs =
        (meta.no_think_fast
            || meta.auto_routing
            || is_auto_model
            || (meta.concise
                && routing_regime == crate::jepa_router::RoutingRegime::PureFast
                && req_features.error_severity == 0.0))
            && !loop_detected
            && crate::api_limits_v9::apply_fast_no_think_controls(
                &mut req_json,
                UsageDialect::OpenAi,
                &selected_model,
                routing_regime,
                &req_features,
                use_hosted_fast,
                meta.no_think_fast,
            );
    let gbnf_ctx = if meta.gbnf_patch {
        crate::api_limits_v9::try_prepare_gbnf_patch_request(&mut req_json)
    } else {
        None
    };
    let tightened_compact_schema = gbnf_ctx.is_none()
        && (use_hosted_fast || meta.enforce_compact_schema)
        && meta.compact_out
        && crate::api_limits_v8::enforce_fast_compact_edit_schema(
            &mut req_json,
            UsageDialect::OpenAi,
        ) > 0;

    // 6. Inject ZDR / anti-data-collection provider preferences when strict privacy is active.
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
        // Streaming GBNF: run the tiny non-streaming patch call first, verify + translate,
        // and emit standard streaming `tool_calls` SSE deltas; fall back cleanly on failure.
        if let Some(ref gctx) = gbnf_ctx {
            let mut gbnf_req = req_json.clone();
            gbnf_req["stream"] = Value::Bool(false);
            if let Some(obj) = gbnf_req.as_object_mut() {
                obj.remove("stream_options");
            }
            if let Ok((gst, _, gbody)) =
                post_upstream_json(endpoint_url, active_api_key, &gbnf_req).await
                && (200..300).contains(&gst)
                && let Ok(parsed) = serde_json::from_slice::<Value>(&gbody)
                && let Some(translated) = crate::api_limits_v9::translate_gbnf_response_for_dialect(
                    &orig_req_for_rehydration,
                    &parsed,
                    gctx,
                    UsageDialect::OpenAi,
                )
                && let Some(sse) = crate::api_limits_v9::build_gbnf_translated_sse(
                    &translated,
                    UsageDialect::OpenAi,
                )
            {
                let (pt, cached_pt, ct_tok) = extract_usage_counts(&parsed);
                return Ok(ProxyResponse {
                    status: 200,
                    content_type: "text/event-stream".to_string(),
                    body: ProxyBody::Buffered(sse),
                    route: tier_route.to_string(),
                    selected_model,
                    zero_token_hit: false,
                    truncation_escalated: false,
                    prompt_tokens: pt,
                    cached_prompt_tokens: cached_pt,
                    completion_tokens: ct_tok,
                    tokens_saved,
                    virtual_tool_hops: 0,
                });
            }
            crate::api_limits_v9::restore_gbnf_patch_request(&mut req_json, gctx);
            req_json["stream"] = Value::Bool(true);
        }
        if req_json.get("stream_options").is_none()
            && let Some(obj) = req_json.as_object_mut()
        {
            obj.insert("stream_options".to_string(), json!({ "include_usage": true }));
        }
        let sse_retries = if ranked_providers.len() > 1 || cfg.allow_loopback {
            0
        } else {
            2
        };
        let sse_res = post_upstream_sse_stream_with_retry(
            endpoint_url,
            active_api_key,
            &req_json,
            meta.tenant_id.clone(),
            meta.usage_ledger.clone(),
            sse_retries,
        )
        .await;
        let (status, ct, rx) = match sse_res {
            Ok((st, c, rx)) => {
                if tier_route == "fast"
                    && (selected_model != cfg.default_model || escalate_url != endpoint_url)
                    && matches!(st, 429 | 500 | 502 | 503 | 504 | 529)
                    && crate::egress::validate_egress_url(escalate_url, cfg.allow_loopback).is_ok()
                {
                    let mut fb_req = req_json.clone();
                    if let Some(ref ot) = orig_tools {
                        fb_req["tools"] = ot.clone();
                    }
                    if injected_chat_template_kwargs
                        && let Some(obj) = fb_req.as_object_mut()
                    {
                        obj.remove("chat_template_kwargs");
                    }
                    let tier1_candidate = if use_hosted_fast
                        && escalate_url != endpoint_url
                        && !loop_detected
                        && let Some(ref fm) = cfg.fast_model
                        && crate::jepa_router::cascade_with_probes(
                            &cfg.default_model,
                            fm,
                            routing_regime,
                            &req_features,
                            || crate::api_limits_v11::has_real_assistant_turn(
                                &req_json,
                                UsageDialect::OpenAi,
                            ),
                            || (prompt_chars_total / 4) as u64,
                        ) {
                        Some(fm.clone())
                    } else {
                        None
                    };
                    let (fb_model, fb_tier) = match tier1_candidate {
                        Some(fm) => (fm, "fast"),
                        None => (cfg.default_model.clone(), "standard"),
                    };
                    fb_req["model"] = Value::String(fb_model.clone());
                    if let Ok((st_f, ct_f, rx_f)) = post_upstream_sse_stream_with_retry(
                        escalate_url,
                        escalate_api_key,
                        &fb_req,
                        meta.tenant_id.clone(),
                        meta.usage_ledger.clone(),
                        sse_retries,
                    )
                    .await
                    {
                        req_json = fb_req;
                        selected_model = fb_model;
                        tier_route = fb_tier;
                        (st_f, ct_f, rx_f)
                    } else {
                        (st, c, rx)
                    }
                } else {
                    (st, c, rx)
                }
            }
            Err(e) => {
                if tier_route == "fast"
                    && (selected_model != cfg.default_model || escalate_url != endpoint_url)
                    && crate::egress::validate_egress_url(escalate_url, cfg.allow_loopback).is_ok()
                {
                    let mut fb_req = req_json.clone();
                    fb_req["model"] = Value::String(cfg.default_model.clone());
                    let res_fb = post_upstream_sse_stream_with_retry(
                        escalate_url,
                        escalate_api_key,
                        &fb_req,
                        meta.tenant_id.clone(),
                        meta.usage_ledger.clone(),
                        sse_retries,
                    )
                    .await?;
                    req_json = fb_req;
                    selected_model = cfg.default_model.clone();
                    tier_route = "standard";
                    res_fb
                } else {
                    return Err(e);
                }
            }
        };
        let sse_flags = crate::api_limits_v2::SseTransformFlags {
            compact_out: meta.compact_out,
            auto_propagate: meta.auto_propagate,
            enable_parallel_read_batch: true,
            auto_verify: meta.auto_verify,
            repair_drift: true,
        };
        let has_req_tools = req_json
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        let should_speculate_sse = tier_route == "fast"
            && cfg.enable_speculative_cascade
            && selected_model != cfg.default_model
            && (has_req_tools
                || routing_regime == crate::jepa_router::RoutingRegime::SpeculativeDraft);
        if should_speculate_sse {
            let (st_out, ct_out, rx_out, model_out, route_out, escalated) =
                crate::proxy_accel::maybe_cascade_or_transform_openai_sse(
                    escalate_url,
                    cfg,
                    meta.tenant_id,
                    meta.usage_ledger,
                    &orig_req_for_rehydration,
                    &req_json,
                    selected_model,
                    rx,
                    status,
                    ct,
                    sse_flags,
                )
                .await?;
            return Ok(ProxyResponse {
                status: st_out,
                content_type: ct_out,
                body: ProxyBody::Stream(rx_out),
                route: route_out,
                selected_model: model_out,
                zero_token_hit: false,
                truncation_escalated: escalated,
                prompt_tokens: 0,
                cached_prompt_tokens: 0,
                completion_tokens: 0,
                tokens_saved,
                virtual_tool_hops: 0,
            });
        }
        let rx_wrapped = if meta.compact_out || meta.auto_propagate || meta.auto_verify || has_req_tools {
            crate::proxy_accel::wrap_openai_sse_tool_transform(
                orig_req_for_rehydration.clone(),
                selected_model.clone(),
                rx,
                sse_flags,
            )
        } else {
            rx
        };
        let rx_final = if let Some(prior) = prior_split_fallback {
            wrap_sse_with_prior_split_usage(rx_wrapped, prior, selected_model.clone())
        } else {
            rx_wrapped
        };
        return Ok(ProxyResponse {
            status,
            content_type: ct,
            body: ProxyBody::Stream(rx_final),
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

    let _prefix_guard = if !stream
        && cache_hit_ratio < 0.05
        && let Some(raw_hold_ms) = meta.prefix_coalesce_ms
        && let Some(pool) = meta.prefix_pool.as_ref()
    {
        let hold_ms = meta
            .provider_health
            .as_deref()
            .map_or(raw_hold_ms, |h| {
                h.adaptive_prefix_hold_ms(
                    primary_provider.map(|p| p.provider_id.as_str()),
                    raw_hold_ms,
                )
            });
        let pfx_key = req_json
            .get("prompt_cache_key")
            .and_then(Value::as_str)
            .unwrap_or(&sticky_key);
        match pool.begin_prefix_flight(&meta.tenant_id, pfx_key) {
            crate::api_limits_v6::PrefixRole::Leader(g) => Some(g),
            crate::api_limits_v6::PrefixRole::Follower(mut rx) => {
                let _ = tokio::time::timeout(Duration::from_millis(hold_ms), rx.changed()).await;
                None
            }
        }
    } else {
        None
    };

    let t_req0 = std::time::Instant::now();
    let hedge_backup = if !use_hosted_fast
        && ranked_providers.len() >= 2
        && let Some(ms) = meta.hedge_ms.filter(|&m| m >= 50)
        && crate::egress::validate_egress_url(&ranked_providers[1].endpoint_url, cfg.allow_loopback)
            .is_ok()
    {
        Some((ranked_providers[1], ms))
    } else {
        None
    };
    let transient_retries = if ranked_providers.len() > 1 || cfg.allow_loopback {
        0
    } else {
        2
    };
    let primary_res = if let Some((backup, hedge_ms)) = hedge_backup {
        let req_p = req_json.clone();
        let req_b = req_json.clone();
        let url_p = endpoint_url.to_string();
        let key_p = active_api_key.cloned();
        let url_b = backup.endpoint_url.clone();
        let key_b = backup.api_key.clone();
        let p_fut = async move { post_upstream_json(&url_p, key_p.as_ref(), &req_p).await };
        let b_fut = async move {
            tokio::time::sleep(Duration::from_millis(hedge_ms)).await;
            post_upstream_json(&url_b, key_b.as_ref(), &req_b).await
        };
        tokio::pin!(p_fut);
        tokio::pin!(b_fut);
        tokio::select! {
            r1 = &mut p_fut => {
                if matches!(&r1, Ok((st, _, _)) if (200..300).contains(st)) {
                    r1
                } else {
                    match b_fut.await {
                        Ok((st_b, ct_b, body_b)) if (200..300).contains(&st_b) => Ok((st_b, ct_b, body_b)),
                        _ => r1,
                    }
                }
            }
            r2 = &mut b_fut => {
                if matches!(&r2, Ok((st, _, _)) if (200..300).contains(st)) {
                    r2
                } else {
                    p_fut.await
                }
            }
        }
    } else {
        post_upstream_json_with_retry(endpoint_url, active_api_key, &req_json, transient_retries)
            .await
    };
    let mut fast_failed_over_to_standard = false;
    let (mut status, mut ct, mut body) = match primary_res {
        Ok((st, c, b)) => {
            if let Some(h) = meta.provider_health.as_deref() {
                let pid = primary_provider.map_or("default", |p| p.provider_id.as_str());
                if matches!(st, 429 | 529 | 500..=599) {
                    h.record_failure(pid, now_unix_secs());
                } else {
                    h.record_success(pid, t_req0.elapsed().as_secs_f64() * 1000.0);
                }
            }
            if tier_route == "fast"
                && (selected_model != cfg.default_model || escalate_url != endpoint_url)
                && matches!(st, 429 | 500 | 502 | 503 | 504 | 529)
                && crate::egress::validate_egress_url(escalate_url, cfg.allow_loopback).is_ok()
            {
                let mut fb_req = req_json.clone();
                if let Some(ref ot) = orig_tools {
                    fb_req["tools"] = ot.clone();
                }
                if injected_chat_template_kwargs
                    && let Some(obj) = fb_req.as_object_mut()
                {
                    obj.remove("chat_template_kwargs");
                }
                let tier1_candidate = if use_hosted_fast
                    && escalate_url != endpoint_url
                    && !loop_detected
                    && let Some(ref fm) = cfg.fast_model
                    && crate::jepa_router::cascade_with_probes(
                        &cfg.default_model,
                        fm,
                        routing_regime,
                        &req_features,
                        || crate::api_limits_v11::has_real_assistant_turn(
                            &req_json,
                            UsageDialect::OpenAi,
                        ),
                        || (prompt_chars_total / 4) as u64,
                    ) {
                    Some(fm.clone())
                } else {
                    None
                };
                let (fb_model, fb_tier) = match tier1_candidate {
                    Some(fm) => (fm, "fast"),
                    None => (cfg.default_model.clone(), "standard"),
                };
                fb_req["model"] = Value::String(fb_model.clone());
                if let Ok((st_f, ct_f, body_f)) = post_upstream_json_with_retry(
                    escalate_url,
                    escalate_api_key,
                    &fb_req,
                    transient_retries,
                )
                .await
                {
                    req_json = fb_req;
                    selected_model = fb_model;
                    tier_route = fb_tier;
                    fast_failed_over_to_standard = fb_tier == "standard";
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
                h.record_failure(&p.provider_id, now_unix_secs());
            }
            if tier_route == "fast"
                && (selected_model != cfg.default_model || escalate_url != endpoint_url)
                && crate::egress::validate_egress_url(escalate_url, cfg.allow_loopback).is_ok()
            {
                let mut fb_req = req_json.clone();
                fb_req["model"] = Value::String(cfg.default_model.clone());
                let res_fb = post_upstream_json_with_retry(
                    escalate_url,
                    escalate_api_key,
                    &fb_req,
                    transient_retries,
                )
                .await?;
                req_json = fb_req;
                selected_model = cfg.default_model.clone();
                tier_route = "standard";
                fast_failed_over_to_standard = true;
                res_fb
            } else if !use_hosted_fast && ranked_providers.len() > 1 {
                let backup = ranked_providers[1];
                crate::egress::validate_egress_url(&backup.endpoint_url, cfg.allow_loopback)
                    .map_err(|ee| ProxyError::EgressBlocked(ee.to_string()))?;
                post_upstream_json(&backup.endpoint_url, backup.api_key.as_ref(), &req_json)
                    .await?
            } else {
                return Err(e);
            }
        }
    };
    let _ = fast_failed_over_to_standard;
    if !use_hosted_fast
        && ranked_providers.len() > 1
        && matches!(status, 429 | 529 | 500..=599)
    {
        let backup = ranked_providers[1];
        if crate::egress::validate_egress_url(&backup.endpoint_url, cfg.allow_loopback).is_ok()
            && let Ok((st_b, ct_b, body_b)) =
                post_upstream_json(&backup.endpoint_url, backup.api_key.as_ref(), &req_json).await
        {
            if let Some(h) = meta.provider_health.as_deref() {
                if matches!(st_b, 429 | 529 | 500..=599) {
                    h.record_failure(&backup.provider_id, now_unix_secs());
                } else {
                    h.record_success(&backup.provider_id, t_req0.elapsed().as_secs_f64() * 1000.0);
                }
            }
            status = st_b;
            ct = ct_b;
            body = body_b;
        }
    }
    let mut gbnf_active = gbnf_ctx;
    if status == 400
        && let Some(ref gctx) = gbnf_active.take()
    {
        crate::api_limits_v9::restore_gbnf_patch_request(&mut req_json, gctx);
        if let Ok((st_r, ct_r, body_r)) =
            post_upstream_json(endpoint_url, active_api_key, &req_json).await
        {
            status = st_r;
            ct = ct_r;
            body = body_r;
        }
    }
    if status == 400 && injected_chat_template_kwargs {
        let lower_err = String::from_utf8_lossy(&body).to_ascii_lowercase();
        if lower_err.contains("chat_template_kwargs")
            || lower_err.contains("extra")
            || lower_err.contains("unknown")
        {
            if let Some(obj) = req_json.as_object_mut() {
                obj.remove("chat_template_kwargs");
            }
            if let Ok((st_r, ct_r, body_r)) =
                post_upstream_json(endpoint_url, active_api_key, &req_json).await
            {
                status = st_r;
                ct = ct_r;
                body = body_r;
            }
        }
    }
    if status == 400 && tightened_compact_schema {
        if let Some(ref ot) = orig_tools {
            req_json["tools"] = ot.clone();
        }
        if let Ok((st_r, ct_r, body_r)) =
            post_upstream_json(endpoint_url, active_api_key, &req_json).await
        {
            status = st_r;
            ct = ct_r;
            body = body_r;
        }
    }
    if status == 400 && injected_reasoning_effort {
        let lower_err = String::from_utf8_lossy(&body).to_ascii_lowercase();
        if lower_err.contains("reasoning_effort")
            && (lower_err.contains("not supported")
                || lower_err.contains("supported levels")
                || lower_err.contains("invalid"))
        {
            if let Some(obj) = req_json.as_object_mut() {
                obj.remove("reasoning_effort");
            }
            if let Ok((st_r, ct_r, body_r)) =
                post_upstream_json(endpoint_url, active_api_key, &req_json).await
            {
                status = st_r;
                ct = ct_r;
                body = body_r;
            }
        }
    }
    let mut route = tier_route.to_string();
    let mut truncation_escalated = false;
    let mut virtual_tool_hops: u8 = 0;
    let (mut pt, mut cached_pt, mut ct_tok) = (0u64, 0u64, 0u64);

    if (200..300).contains(&status)
        && let Ok(mut parsed) = serde_json::from_slice::<Value>(&body)
    {
        let (p0, c0, o0) = extract_usage_counts(&parsed);
        pt = p0;
        cached_pt = c0;
        ct_tok = o0;
        // v9 #1: Translate zero-schema GBNF line-patch response into verified edit_file tool calls.
        if let Some(ref gctx) = gbnf_active.take() {
            if let Some(translated) = crate::api_limits_v9::translate_gbnf_response_to_tool_calls(
                &orig_req_for_rehydration,
                &parsed,
                gctx,
            ) {
                parsed = translated;
                if let Ok(tb) = serde_json::to_vec(&parsed) {
                    body = Zeroizing::new(tb);
                }
            } else {
                crate::api_limits_v9::restore_gbnf_patch_request(&mut req_json, gctx);
                if let Ok((st_r, ct_r, body_r)) =
                    post_upstream_json(endpoint_url, active_api_key, &req_json).await
                    && (200..300).contains(&st_r)
                    && let Ok(parsed_r) = serde_json::from_slice::<Value>(&body_r)
                {
                    status = st_r;
                    ct = ct_r;
                    body = body_r;
                    parsed = parsed_r;
                    let (pr, cr, or) = extract_usage_counts(&parsed);
                    pt = pt.saturating_add(pr);
                    cached_pt = cached_pt.saturating_add(cr);
                    ct_tok = ct_tok.saturating_add(or);
                }
            }
        }
        // v8 #1: In-RAM virtual tool execution for read-only calls against unmodified history files.
        if meta.virtual_tools {
            let mut virt_ctx = orig_req_for_rehydration.clone();
            for _hop in 0..crate::api_limits_v8::MAX_VIRTUAL_TOOL_HOPS {
                let Some(v_results) = crate::api_limits_v8::try_execute_virtual_tool_calls(
                    &virt_ctx,
                    &parsed,
                    UsageDialect::OpenAi,
                ) else {
                    break;
                };
                if !crate::api_limits_v8::append_virtual_tool_exchange(
                    &mut req_json,
                    &parsed,
                    &v_results,
                    UsageDialect::OpenAi,
                ) {
                    break;
                }
                let _ = crate::api_limits_v8::append_virtual_tool_exchange(
                    &mut virt_ctx,
                    &parsed,
                    &v_results,
                    UsageDialect::OpenAi,
                );
                if let Ok((st_v, ct_v, body_v)) =
                    post_upstream_json(endpoint_url, active_api_key, &req_json).await
                    && (200..300).contains(&st_v)
                    && let Ok(parsed_v) = serde_json::from_slice::<Value>(&body_v)
                {
                    status = st_v;
                    ct = ct_v;
                    body = body_v;
                    parsed = parsed_v;
                    virtual_tool_hops = virtual_tool_hops.saturating_add(1);
                    let (pv, cv, ov) = extract_usage_counts(&parsed);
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
                UsageDialect::OpenAi,
            )
        {
            let mut retry_req = req_json.clone();
            crate::api_limits_v3::append_redundant_read_reminder(
                &mut retry_req,
                &dup_path,
                dup_turn,
                UsageDialect::OpenAi,
            );
            if let Ok((st_r, ct_r, body_r)) =
                post_upstream_json(endpoint_url, active_api_key, &retry_req).await
                && (200..300).contains(&st_r)
                && let Ok(parsed_r) = serde_json::from_slice::<Value>(&body_r)
            {
                status = st_r;
                ct = ct_r;
                body = body_r;
                parsed = parsed_r;
                let (pr, cr, or) = extract_usage_counts(&parsed);
                pt = pt.saturating_add(pr);
                cached_pt = cached_pt.saturating_add(cr);
                ct_tok = ct_tok.saturating_add(or);
            }
        }
        let mut tc_repaired = 0usize;
        if meta.compact_out {
            tc_repaired += crate::api_limits::rehydrate_compact_edit_tool_calls(
                &orig_req_for_rehydration,
                &mut parsed,
                UsageDialect::OpenAi,
            );
        }
        let (rep0, mut tc_valid) = crate::proxy_accel::repair_nonstream_tool_calls(
            &orig_req_for_rehydration,
            &mut parsed,
            UsageDialect::OpenAi,
        );
        tc_repaired += rep0;
        if meta.compact_out && rep0 > 0 && !tc_valid {
            let re2 = crate::api_limits::rehydrate_compact_edit_tool_calls(
                &orig_req_for_rehydration,
                &mut parsed,
                UsageDialect::OpenAi,
            );
            if re2 > 0 {
                tc_repaired += re2;
                let (rep1, valid1) = crate::proxy_accel::repair_nonstream_tool_calls(
                    &orig_req_for_rehydration,
                    &mut parsed,
                    UsageDialect::OpenAi,
                );
                tc_repaired += rep1;
                tc_valid = valid1;
            }
        }
        if meta.plan_batch {
            tc_repaired += crate::api_limits_v5::unroll_plan_ir_in_response(
                &req_json,
                &mut parsed,
                UsageDialect::OpenAi,
            );
        }
        tc_repaired += crate::api_limits_v5::repair_edit_target_drift(
            &orig_req_for_rehydration,
            &mut parsed,
            UsageDialect::OpenAi,
        );
        tc_repaired += crate::api_limits::maybe_batch_parallel_reads(
            &orig_req_for_rehydration,
            &mut parsed,
            UsageDialect::OpenAi,
        );
        if meta.auto_propagate {
            tc_repaired += crate::api_limits_v2::propagate_symbol_rename_edits(
                &orig_req_for_rehydration,
                &mut parsed,
                UsageDialect::OpenAi,
            );
        }
        if meta.auto_verify {
            tc_repaired += crate::api_limits_v5::maybe_fuse_edit_and_verify(
                &orig_req_for_rehydration,
                &mut parsed,
                UsageDialect::OpenAi,
            );
        }
        if meta.coherence_gate
            && crate::api_limits_v6::check_and_gate_unverified_edit(
                &req_json,
                &mut parsed,
                UsageDialect::OpenAi,
                meta.auto_verify,
            )
            .action_taken
        {
            tc_repaired += 1;
        }
        if tc_repaired > 0
            && let Ok(fixed_bytes) = serde_json::to_vec(&parsed)
        {
            body = Zeroizing::new(fixed_bytes);
        }
        let finish_reason = parsed
            .pointer("/choices/0/finish_reason")
            .and_then(Value::as_str)
            .unwrap_or("");
        let has_tool_calls = parsed
            .pointer("/choices/0/message/tool_calls")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        let assistant_text = parsed
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .unwrap_or("");
        let prior_snippets_owned: Vec<(&'static str, String)> = req_json
            .get("messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|m| {
                let role = m.get("role").and_then(Value::as_str)?;
                if role != "tool" && role != "user" {
                    return None;
                }
                let mut t = String::new();
                collect_latest_text(m.get("content")?, &mut t);
                let hint = infer_code_hint(&t)?;
                Some((hint, t))
            })
            .collect();
        let prior_snippet_refs: Vec<(&str, &str)> = prior_snippets_owned
            .iter()
            .map(|(h, s)| (*h, s.as_str()))
            .collect();
        let sem_check = if tier_route == "fast"
            && cfg.enable_speculative_cascade
            && selected_model != cfg.default_model
        {
            Some(crate::api_limits_v3::verify_semantic_draft(
                &orig_req_for_rehydration,
                &parsed,
                UsageDialect::OpenAi,
            ))
        } else {
            None
        };
        let ssa_halt = (meta.ssa_plan && tier_route == "fast" && selected_model != cfg.default_model)
            .then(|| crate::api_limits_v10::detect_ssa_halt_residual(&parsed, UsageDialect::OpenAi))
            .flatten();
        let fast_syntax_failed = tier_route == "fast"
            && cfg.enable_speculative_cascade
            && selected_model != cfg.default_model
            && (ssa_halt.is_some()
                || sem_check.as_ref().is_some_and(|c| !c.ok)
                || (if has_tool_calls {
                    !tc_valid
                } else {
                    finish_reason == "length"
                        || !aessence::code_epistemology::verify_completion_against_context(
                            assistant_text,
                            &prior_snippet_refs,
                        )
                        .ok
                }));

        if fast_syntax_failed {
            if let Some(reason) = ssa_halt {
                crate::api_limits_v3::append_counterexample_hint(
                    &mut req_json,
                    &format!("fast tier abstained: {reason}"),
                    UsageDialect::OpenAi,
                );
            } else if let Some(ce) = sem_check.and_then(|c| c.counterexample) {
                crate::api_limits_v3::append_counterexample_hint(
                    &mut req_json,
                    &ce,
                    UsageDialect::OpenAi,
                );
            }
            req_json["model"] = Value::String(cfg.default_model.clone());
            if tightened_compact_schema
                && let Some(ref ot) = orig_tools
            {
                req_json["tools"] = ot.clone();
            }
            if cfg.inject_prompt_cache_key {
                let escalated_key = compute_prompt_cache_key(&meta.tenant_id, &req_json);
                if let Some(obj) = req_json.as_object_mut() {
                    obj.insert("prompt_cache_key".to_string(), Value::String(escalated_key));
                }
            }
            let (st2, ct2, body2) =
                post_upstream_json(escalate_url, escalate_api_key, &req_json).await?;
            status = st2;
            ct = ct2;
            body = body2;
            selected_model = cfg.default_model.clone();
            route = "standard".to_string();
            truncation_escalated = true;
            if let Ok(p2) = serde_json::from_slice::<Value>(&body) {
                let (p1, c1, o1) = extract_usage_counts(&p2);
                pt = pt.saturating_add(p1);
                cached_pt = cached_pt.saturating_add(c1);
                ct_tok = ct_tok.saturating_add(o1);
            }
        } else if finish_reason == "length"
            && cfg.enable_truncation_escalation
            && req_json
                .get("max_tokens")
                .and_then(Value::as_u64)
                .is_none_or(|m| m >= 256)
        {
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
                route = "standard".to_string();
                truncation_escalated = true;
                if let Ok(p2) = serde_json::from_slice::<Value>(&body) {
                    let (p1, c1, o1) = extract_usage_counts(&p2);
                    pt = pt.saturating_add(p1);
                    cached_pt = cached_pt.saturating_add(c1);
                    ct_tok = ct_tok.saturating_add(o1);
                }
            }
        }
    }

    // v8 #3: Opt-in async shadow equivalence verification on PureFast buffered responses.
    if tier_route == "fast"
        && !truncation_escalated
        && (200..300).contains(&status)
        && meta.shadow_sample_rate > 0.0
        && (selected_model != cfg.default_model || escalate_url != endpoint_url)
        && let Some(tracker) = meta.shadow_tracker.as_ref().map(Arc::clone)
    {
        let req_hash = *blake3::hash(req_body).as_bytes();
        if crate::api_limits_v8::should_shadow_sample(
            &meta.tenant_id,
            &req_hash,
            meta.shadow_sample_rate,
        ) && let Ok(fast_parsed_clone) = serde_json::from_slice::<Value>(&body)
        {
            let mut shadow_req = req_json.clone();
            shadow_req["model"] = Value::String(cfg.default_model.clone());
            if tightened_compact_schema
                && let Some(ref ot) = orig_tools
            {
                shadow_req["tools"] = ot.clone();
            }
            let esc_url = escalate_url.to_string();
            let esc_key = escalate_api_key.cloned();
            let cal_opt = meta.router_calibrator.clone();
            let tid = meta.tenant_id.clone();
            let sel_m = selected_model.clone();
            tokio::spawn(async move {
                if let Ok((st_s, _, body_s)) =
                    post_upstream_json(&esc_url, esc_key.as_ref(), &shadow_req).await
                    && (200..300).contains(&st_s)
                    && let Ok(std_parsed) = serde_json::from_slice::<Value>(&body_s)
                {
                    let equiv = crate::api_limits_v8::are_responses_observationally_equivalent(
                        &shadow_req,
                        &fast_parsed_clone,
                        &std_parsed,
                        UsageDialect::OpenAi,
                    );
                    tracker.record(&tid, equiv);
                    if let Some(cal) = cal_opt {
                        cal.record_outcome(&sel_m, req_bucket, !equiv, 0.0);
                    }
                }
            });
        }
    }

    let elapsed_obs_ms = t_req0.elapsed().as_millis() as u64;
    if (200..300).contains(&status)
        && let Some(perf) = meta.endpoint_perf.as_deref()
    {
        let obs_url = if truncation_escalated {
            escalate_url
        } else {
            endpoint_url
        };
        let obs_key = format!("{obs_url}|{selected_model}");
        let had_think_leak = if injected_chat_template_kwargs {
            let body_s = String::from_utf8_lossy(&body);
            body_s.contains("<think>") || body_s.contains("\"reasoning_content\":\"")
        } else {
            false
        };
        perf.record_endpoint_obs(
            &meta.tenant_id,
            prefix_fp,
            &obs_key,
            pt,
            cached_pt,
            ct_tok,
            elapsed_obs_ms,
            injected_chat_template_kwargs && !truncation_escalated,
            had_think_leak,
            now_unix_secs(),
        );
    }

    if let Some(cal) = meta.router_calibrator.as_deref()
        && tier_route == "fast"
    {
        cal.record_outcome(
            &selected_model,
            req_bucket,
            truncation_escalated || !(200..300).contains(&status),
            t_req0.elapsed().as_secs_f64() * 1000.0,
        );
    }

    if let Some(ledger) = meta.usage_ledger.as_ref()
        && pt >= 64
    {
        ledger.observe_calibration(&selected_model, prompt_chars_total, pt);
    }

    let resp_ct = if ct.to_ascii_lowercase().contains("text/event-stream") {
        "text/event-stream".to_string()
    } else if !ct.is_empty() {
        ct
    } else {
        "application/json".to_string()
    };

    if let Some(ref prior) = prior_split_fallback {
        if (200..300).contains(&status)
            && let Ok(mut out_val) = serde_json::from_slice::<Value>(&body)
        {
            out_val["agd_split_usage"] = prior.to_json_with_main(pt, cached_pt, ct_tok);
            if let Ok(b) = serde_json::to_vec(&out_val) {
                body = Zeroizing::new(b);
            }
        }
        pt = pt
            .saturating_add(prior.arch_pt)
            .saturating_add(prior.edit_pt);
        cached_pt = cached_pt
            .saturating_add(prior.arch_ca)
            .saturating_add(prior.edit_ca);
        ct_tok = ct_tok
            .saturating_add(prior.arch_ct)
            .saturating_add(prior.edit_ct);
    }

    Ok(ProxyResponse {
        status,
        content_type: resp_ct,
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
        let err_meta = handle_chat_completion(
            &req_bytes,
            &meta_cfg,
            PrivacyPolicy::strict_zdr(),
            ProxyRequestMeta::default(),
        )
        .await;
        assert!(matches!(err_meta, Err(ProxyError::EgressBlocked(_))));

        let loopback_cfg = UpstreamOpenAiConfig {
            endpoint_url: Some("https://127.0.0.1:443/v1".to_string()),
            allow_loopback: false,
            ..UpstreamOpenAiConfig::default()
        };
        let err_loopback = handle_chat_completion(
            &req_bytes,
            &loopback_cfg,
            PrivacyPolicy::strict_zdr(),
            ProxyRequestMeta::default(),
        )
        .await;
        assert!(matches!(err_loopback, Err(ProxyError::EgressBlocked(_))));
    }

    #[test]
    fn compact_messages_preserves_kv_prefix_invariance_and_dedups_tools() {
        let big_file = (0..60)
            .map(|i| format!("pub fn line_{i}(x: i32) -> i32 {{ x + {i} }}"))
            .collect::<Vec<_>>()
            .join("\n");
        let turn1_orig = vec![
            json!({ "role": "system", "content": "sys prompt verbatim" }),
            json!({ "role": "user", "content": "inspect src/lib.rs" }),
            json!({ "role": "tool", "content": format!("\x1b[32m{big_file}\x1b[0m") }),
            json!({ "role": "user", "content": "thanks, now check again" }),
        ];
        let mut turn1 = turn1_orig.clone();
        compact_openai_messages(&mut turn1);

        let mut turn2 = turn1_orig;
        turn2.push(json!({ "role": "tool", "content": big_file }));
        turn2.push(json!({ "role": "assistant", "content": "unchanged" }));
        let saved2 = compact_openai_messages(&mut turn2);

        // Mathematical prefix invariance: messages 0..=3 MUST be identical byte-for-byte.
        assert_eq!(turn1[0..=3], turn2[0..=3]);
        assert!(saved2 > 1000, "expected dedup savings on repeated read, got {saved2}");
        assert_eq!(turn2[0]["content"], "sys prompt verbatim");
        assert!(
            turn2[4]["content"]
                .as_str()
                .unwrap()
                .contains("[unchanged: identical to earlier tool result #2")
        );
    }

    #[test]
    fn compact_messages_handles_interleaved_retry_diff_and_content_arrays() {
        let base_err = (0..40)
            .map(|i| format!("   Compiling dep-{i} v0.1.0"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\nerror[E0308]: mismatched types\n  --> src/lib.rs:10:5\n";
        let retry_err = format!("{base_err}error[E0425]: cannot find value `foo`\n");
        let mut msgs = vec![
            json!({ "role": "tool", "content": [{ "type": "text", "text": base_err }] }),
            json!({ "role": "user", "content": [{ "type": "text", "text": "keep plain user text" }] }),
            json!({ "role": "user", "content": [{ "type": "tool_result", "content": retry_err }] }),
        ];
        let saved = compact_openai_messages(&mut msgs);
        assert!(saved > 500, "expected savings, got {saved}");
        assert_eq!(msgs[1]["content"][0]["text"], "keep plain user text");
        let retry_out = msgs[2]["content"][0]["content"].as_str().unwrap();
        assert!(retry_out.contains("error[E0425]"), "{retry_out}");
        assert!(!retry_out.contains("Compiling dep-20"), "{retry_out}");
    }

    #[test]
    fn compact_tool_definitions_normalizes_whitespace_losslessly() {
        let mut req = json!({
            "tools": [{
                "type": "function",
                "function": {
                    "name": "bash",
                    "description": "  Run command.   \n\n\n\nSecond line.   \n",
                    "parameters": { "type": "object", "required": ["cmd"], "properties": { "cmd": { "type": "string" } } }
                }
            }]
        });
        let saved = compact_tool_definitions(&mut req);
        assert!(saved > 0);
        assert_eq!(
            req["tools"][0]["function"]["description"],
            "Run command.\n\nSecond line."
        );
        assert_eq!(req["tools"][0]["function"]["name"], "bash");
        assert_eq!(req["tools"][0]["function"]["parameters"]["required"], json!(["cmd"]));
    }

    #[test]
    fn prompt_cache_key_is_stable_across_turns_and_tenant_isolated() {
        let t1 = json!({
            "model": "gpt-4.1-mini",
            "tools": [{ "name": "bash" }],
            "messages": [
                { "role": "system", "content": "SECRET_PROMPT_XYZ" },
                { "role": "user", "content": "first ask" }
            ]
        });
        let t2 = json!({
            "model": "gpt-4.1-mini",
            "tools": [{ "name": "bash" }],
            "messages": [
                { "role": "system", "content": "SECRET_PROMPT_XYZ" },
                { "role": "user", "content": "first ask" },
                { "role": "assistant", "content": "reply" },
                { "role": "user", "content": "follow-up" }
            ]
        });
        let k1 = compute_prompt_cache_key("tenant-a", &t1);
        let k2 = compute_prompt_cache_key("tenant-a", &t2);
        let kb = compute_prompt_cache_key("tenant-b", &t1);
        let t_other_user = json!({
            "model": "gpt-4.1-mini",
            "tools": [{ "name": "bash" }],
            "messages": [
                { "role": "system", "content": "SECRET_PROMPT_XYZ" },
                { "role": "user", "content": "completely different second task" }
            ]
        });
        let t_other_sys = json!({
            "model": "gpt-4.1-mini",
            "tools": [{ "name": "bash" }],
            "messages": [
                { "role": "system", "content": "OTHER_SYSTEM_PROMPT" },
                { "role": "user", "content": "first ask" }
            ]
        });
        assert_eq!(k1, k2);
        assert_eq!(k1, compute_prompt_cache_key("tenant-a", &t_other_user));
        assert_ne!(k1, compute_prompt_cache_key("tenant-a", &t_other_sys));
        assert_ne!(k1, kb);
        assert!(k1.len() <= 64);
        assert!(!k1.contains("SECRET"));
        assert!(!k1.contains("tenant-a"));
    }

    #[test]
    fn calibrated_refusal_cannot_be_reopened_by_auto_tiering() {
        let cfg = UpstreamOpenAiConfig {
            default_model: "standard".into(),
            fast_model: Some("fast".into()),
            ..Default::default()
        };
        let messages: Vec<_> = (0..7)
            .map(|i| json!({"role":"user","content":format!("{i} {}", "a".repeat(2800))}))
            .collect();
        let mut req = json!({"model":"auto","messages":messages,"tools":vec![json!({});12]});
        let cal = crate::api_limits_v6::OnlineRouterCalibrator::new();
        let (features, initial) = crate::jepa_router::route_snapshot(&req, None, None);
        assert!(initial.use_fast, "{initial:?}");
        for _ in 0..8 {
            cal.record_outcome(
                "fast",
                crate::api_limits_v6::feature_bucket(&features),
                true,
                0.0,
            );
        }
        let (_, calibrated) = crate::jepa_router::route_snapshot(&req, Some(&cal), Some("fast"));
        assert!(!calibrated.use_fast, "{calibrated:?}");
        assert_eq!(
            select_model_tier_with(&req, &cfg, false, || calibrated.use_fast).1,
            "standard"
        );
        req["model"] = json!("pinned");
        assert_eq!(
            select_model_tier_with(&req, &cfg, false, || panic!("pinned model")),
            ("pinned".into(), "standard")
        );
        assert_eq!(
            select_model_tier_with(&req, &cfg, true, || calibrated.use_fast),
            ("pinned".into(), "standard")
        );
    }

    #[test]
    fn auto_tiering_routes_explicit_auto_and_never_downgrades_pinned_model() {
        let cfg = UpstreamOpenAiConfig {
            default_model: "gpt-4.1".to_string(),
            fast_model: Some("gpt-4.1-mini".to_string()),
            ..UpstreamOpenAiConfig::default()
        };
        let simple = json!({
            "model": "auto",
            "messages": [{ "role": "user", "content": "Summarize this function briefly." }]
        });
        for alias in ["xenosynthesis/auto", "g0verm3nt/auto"] {
            let mut branded = simple.clone();
            branded["model"] = json!(alias);
            assert_eq!(select_model_tier(&branded, &cfg, false), select_model_tier(&simple, &cfg, false));
        }
        let listing = build_models_list_json(&cfg.default_model, cfg.fast_model.as_deref());
        assert!(listing["data"].as_array().unwrap().iter().all(|m| m["owned_by"] == "xenosynthesis"));
        assert_eq!(
            select_model_tier(&simple, &cfg, false),
            ("gpt-4.1-mini".to_string(), "fast")
        );

        let err_turn = json!({
            "model": "auto",
            "messages": [
                { "role": "user", "content": "Fix it" },
                { "role": "tool", "content": "error[E0308]: mismatched types" }
            ]
        });
        assert_eq!(
            select_model_tier(&err_turn, &cfg, false),
            ("gpt-4.1".to_string(), "standard")
        );

        let deep_turn = json!({
            "model": "auto",
            "messages": [{ "role": "user", "content": "Please refactor the auth module." }]
        });
        assert_eq!(
            select_model_tier(&deep_turn, &cfg, false),
            ("gpt-4.1".to_string(), "standard")
        );

        // User-pinned model is NEVER downgraded even with simple text.
        let pinned = json!({
            "model": "gpt-4.1",
            "messages": [{ "role": "user", "content": "Hi" }]
        });
        assert_eq!(
            select_model_tier(&pinned, &cfg, false),
            ("gpt-4.1".to_string(), "standard")
        );

        // Explicit X-Agd-Routing: auto header enables routing.
        assert_eq!(
            select_model_tier(&pinned, &cfg, true),
            ("gpt-4.1-mini".to_string(), "fast")
        );
    }

    #[test]
    fn near_duplicate_file_reread_emits_compact_delta_and_preserves_prefix() {
        let mut lines: Vec<String> = (0..80)
            .map(|i| format!("pub fn step_{i:02}(v: u64) -> u64 {{ v + {i} }}"))
            .collect();
        let v1 = lines.join("\n");
        lines[35] = "pub fn step_35(v: u64) -> u64 { v.saturating_add(35) }".to_string();
        let v2 = lines.join("\n");

        let mut turn1 = vec![
            json!({ "role": "system", "content": "sys" }),
            json!({ "role": "tool", "content": v1.clone() }),
        ];
        compact_openai_messages(&mut turn1);

        let mut turn2 = vec![
            json!({ "role": "system", "content": "sys" }),
            json!({ "role": "tool", "content": v1 }),
            json!({ "role": "assistant", "content": "edited line 36" }),
            json!({ "role": "tool", "content": v2 }),
        ];
        let saved = compact_openai_messages(&mut turn2);
        assert_eq!(turn1[0..=1], turn2[0..=1], "KV prefix must remain invariant");
        let delta_msg = turn2[3]["content"].as_str().unwrap();
        assert!(delta_msg.contains("[delta vs earlier tool result #1:"), "{delta_msg}");
        assert!(delta_msg.contains("saturating_add(35)"), "{delta_msg}");
        assert!(saved > 2_500, "expected huge near-dup delta saving, got {saved}");
    }

    #[test]
    fn polyglot_turn0_intercept_and_mcp_schema_minification_work() {
        let py_req = json!({
            "model": "auto",
            "messages": [{
                "role": "user",
                "content": "assert gcd(12, 18) == 6\nassert gcd(7, 5) == 1\nassert gcd(0, 9) == 9\n"
            }]
        });
        let (py_code, _) = try_zero_token_chat_intercept(&py_req).expect("py turn0");
        assert!(py_code.contains("def gcd("), "{py_code}");

        let ts_req = json!({
            "model": "auto",
            "messages": [{
                "role": "user",
                "content": "expect(gcd(12, 18)).toBe(6);\nexpect(gcd(7, 5)).toBe(1);\nexpect(gcd(0, 9)).toBe(9);\n"
            }]
        });
        let (ts_code, _) = try_zero_token_chat_intercept(&ts_req).expect("ts turn0");
        assert!(ts_code.contains("export function gcd("), "{ts_code}");

        let mut mcp_req = json!({
            "tools": [{
                "type": "function",
                "function": {
                    "name": "query_db",
                    "description": "  Run SQL.   \n\n\n\nRead-only.  ",
                    "parameters": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "sql": { "type": "string", "description": "" },
                            "limit": { "type": "integer", "default": null }
                        },
                        "required": ["sql"]
                    }
                }
            }]
        });
        let saved = compact_tool_definitions(&mut mcp_req);
        assert!(saved > 30, "expected mcp compaction savings, got {saved}");
        let params = &mcp_req["tools"][0]["function"]["parameters"];
        assert!(params.get("additionalProperties").is_none());
        assert!(params["properties"]["sql"].get("description").is_none());
        assert!(params["properties"]["limit"].get("default").is_none());
        assert_eq!(params["required"], json!(["sql"]));
    }

    #[test]
    fn lockfile_diff_json_compaction_and_log_collapsing_work() {
        let mut diff = String::from("diff --git a/Cargo.lock b/Cargo.lock\nindex 111..222 100644\n");
        for i in 0..120 {
            diff.push_str(&format!("+name = \"dep-{i}\"\n"));
        }
        diff.push_str("diff --git a/src/lib.rs b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n");
        let stripped = strip_lockfile_diffs(&diff);
        assert!(stripped.contains("lockfile/minified diff omitted"));
        assert!(stripped.contains("diff --git a/src/lib.rs"));
        assert!(stripped.contains("+new"));

        let items: Vec<Value> = (0..45)
            .map(|i| json!({ "id": i, "status": "active", "label": format!("item-{i}") }))
            .collect();
        let pretty = serde_json::to_string_pretty(&json!({ "items": items })).unwrap();
        let compact = try_compact_json_tool_output(&pretty).expect("should compact json");
        assert!(compact.len() * 100 < pretty.len() * 40, "compact={} pretty={}", compact.len(), pretty.len());
        assert!(compact.contains("items omitted"));

        let logs = "2026-12-27T09:00:01Z WARN retrying socket\n2026-12-27T09:00:02Z WARN retrying socket\n2026-12-27T09:00:03Z WARN retrying socket\n2026-12-27T09:00:04Z WARN retrying socket\n2026-12-27T09:00:05Z INFO connected\n";
        let collapsed = collapse_repeated_log_lines(logs);
        assert!(collapsed.contains("[repeated 4x]"), "{collapsed}");
        assert!(collapsed.contains("INFO connected"), "{collapsed}");
    }

    #[test]
    fn first_time_large_file_read_ast_folds_and_preserves_kv_prefix() {
        let mut src = String::from("// header\nuse std::io;\n\n");
        for i in 0..8 {
            src.push_str(&format!("pub fn noise_{i}(x: i32) -> i32 {{\n"));
            for j in 0..10 {
                src.push_str(&format!("    let _t{j} = x + {j};\n"));
            }
            src.push_str("    x\n}\n\n");
        }
        src.push_str("pub fn target_fn(x: i32) -> i32 {\n");
        for j in 0..10 {
            src.push_str(&format!("    let _k{j} = x * {j};\n"));
        }
        src.push_str("    x\n}\n");

        let mut t1 = vec![
            json!({ "role": "user", "content": "fix target_fn" }),
            json!({ "role": "tool", "content": src.clone() }),
        ];
        let saved = compact_openai_messages(&mut t1);
        assert!(saved > 1_000, "expected AST fold savings, got {saved}");
        let folded = t1[1]["content"].as_str().unwrap();
        assert!(folded.contains("target_fn") && folded.contains("let _k5"));
        assert!(folded.contains("lines omitted"), "{folded}");

        let mut t2 = vec![
            json!({ "role": "user", "content": "fix target_fn" }),
            json!({ "role": "tool", "content": src }),
            json!({ "role": "user", "content": "now also check noise_2" }),
        ];
        compact_openai_messages(&mut t2);
        assert_eq!(t1[0..=1], t2[0..=1], "first-time AST fold must preserve KV prefix");
    }

    #[test]
    fn distillers_and_go_ast_fold_preserve_kv_prefix() {
        let mut test_out = String::new();
        for i in 0..35 {
            test_out.push_str(&format!("test suite::case_{i} ... ok\n"));
        }
        test_out.push_str("test suite::broken ... FAILED\nassertion failed: 1 == 2\n");

        let b64_line = format!("img: data:image/png;base64,{}\n", "A".repeat(700));
        let mut listing = String::new();
        for i in 0..30 {
            listing.push_str(&format!("src/core/mod_{i:02}.rs\n"));
        }
        for i in 0..8 {
            listing.push_str(&format!("node_modules/x/f_{i}.js\n"));
        }

        let mut go_src = String::from("package app\n\n");
        for i in 0..8 {
            go_src.push_str(&format!("func unused_{i}(x int) int {{\n"));
            for j in 0..10 {
                go_src.push_str(&format!("\tv{j} := x + {j}\n\t_ = v{j}\n"));
            }
            go_src.push_str("\treturn x\n}\n\n");
        }
        go_src.push_str("func targetGo(x int) int {\n");
        for j in 0..10 {
            go_src.push_str(&format!("\tw{j} := x * {j}\n\t_ = w{j}\n"));
        }
        go_src.push_str("\treturn x\n}\n");

        let mut t1 = vec![
            json!({ "role": "user", "content": "fix targetGo" }),
            json!({ "role": "tool", "content": test_out.clone() }),
            json!({ "role": "tool", "content": b64_line.clone() }),
            json!({ "role": "tool", "content": listing.clone() }),
            json!({ "role": "tool", "content": go_src.clone() }),
        ];
        let saved = compact_openai_messages(&mut t1);
        assert!(saved > 2_500, "expected large combined savings, got {saved}");
        assert!(t1[1]["content"].as_str().unwrap().contains("[35 passed tests elided]"));
        assert!(t1[1]["content"].as_str().unwrap().contains("assertion failed: 1 == 2"));
        assert!(t1[2]["content"].as_str().unwrap().contains("[blob omitted: 700 bytes]"));
        assert!(t1[3]["content"].as_str().unwrap().contains("[8 vendor/build paths omitted]"));
        assert!(t1[4]["content"].as_str().unwrap().contains("targetGo"));
        assert!(t1[4]["content"].as_str().unwrap().contains("lines omitted"));

        // Rebuild from raw to prove exact forward-only prefix invariance.
        let mut t2_raw = vec![
            json!({ "role": "user", "content": "fix targetGo" }),
            json!({ "role": "tool", "content": test_out }),
            json!({ "role": "tool", "content": b64_line }),
            json!({ "role": "tool", "content": listing }),
            json!({ "role": "tool", "content": go_src }),
            json!({ "role": "user", "content": "next question" }),
        ];
        compact_openai_messages(&mut t2_raw);
        assert_eq!(t1[0..5], t2_raw[0..5]);
    }

    #[tokio::test]
    async fn respects_explicit_small_max_tokens_without_truncation_escalation() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);

        let srv = tokio::spawn(async move {
            if let Ok((mut s, _)) = listener.accept().await {
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf).await;
                let body = r#"{"id":"m1","object":"chat.completion","model":"qwen4-35b-a3b","choices":[{"index":0,"message":{"role":"assistant","content":"cut"},"finish_reason":"length"}],"usage":{"prompt_tokens":10,"completion_tokens":96}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let cfg = UpstreamOpenAiConfig {
            endpoint_url: Some(format!("http://{addr}/v1/chat/completions")),
            allow_loopback: true,
            enable_truncation_escalation: true,
            ..UpstreamOpenAiConfig::default()
        };
        let req = serde_json::to_vec(&json!({
            "model": "qwen4-35b-a3b",
            "max_tokens": 96,
            "messages": [{ "role": "user", "content": "Reply briefly" }]
        }))
        .unwrap();
        let resp = handle_chat_completion(
            &req,
            &cfg,
            PrivacyPolicy::strict_zdr(),
            ProxyRequestMeta {
                tenant_id: "t".to_string(),
                usage_ledger: None,
                auto_routing: false,
                concise: false,
                ..ProxyRequestMeta::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(resp.status, 200);
        assert!(!resp.truncation_escalated);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let _ = srv.await;
    }

    #[test]
    fn broad_refactor_preserves_full_python_source_while_deduping_rereads_and_eliding_logs() {
        let py_file: String = (0..180)
            .map(|i| format!("def mod_fn_{i}(rec):\n    return rec[{i}] + {i}\n\n"))
            .collect();
        assert!(py_file.len() > 7_000 && py_file.len() < 24_000);
        let noisy_log: String = (0..300)
            .map(|i| format!("DEBUG line {i}: worker heartbeat payload={i:04} status=pending\n"))
            .collect();
        assert!(noisy_log.len() > 10_000);

        let mut msgs = vec![
            json!({ "role": "user", "content": "Migrate every module to a frozen dataclass." }),
            json!({ "role": "tool", "tool_call_id": "t1", "content": py_file }),
            json!({ "role": "tool", "tool_call_id": "t2", "content": noisy_log }),
            json!({ "role": "tool", "tool_call_id": "t3", "content": py_file }),
        ];
        let saved = compact_openai_messages(&mut msgs);
        assert!(saved > 5_000, "expected log + dup savings, got {saved}");
        let first_py = msgs[1]["content"].as_str().unwrap();
        assert!(first_py.contains("def mod_fn_90("), "middle of source file must be preserved");
        assert!(msgs[2]["content"].as_str().unwrap().len() < noisy_log.len());
        assert!(msgs[3]["content"].as_str().unwrap().contains("[unchanged:"));
    }

    #[tokio::test]
    async fn post_upstream_json_with_retry_recovers_from_503_and_502() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for (code, body) in [
                ("503 Service Unavailable", r#"{"error":"busy"}"#),
                ("502 Bad Gateway", r#"{"error":"bad_gw"}"#),
                ("200 OK", r#"{"ok":true}"#),
            ] {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 {code}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });
        let url = format!("http://{addr}/v1/chat/completions");
        let (st, _ct, body) = post_upstream_json_with_retry(&url, None, &json!({"a":1}), 2)
            .await
            .expect("retry should succeed on 3rd attempt");
        assert_eq!(st, 200);
        assert!(String::from_utf8_lossy(&body).contains("\"ok\":true"));
        srv.await.unwrap();
    }

    #[test]
    fn compact_openai_messages_edit_compaction_and_hints_preserve_kv_prefix_invariance() {
        let big_old = "def f(): return 1\n".repeat(60);
        let big_new = "def f(): return 2\n".repeat(60);
        let mut t1 = vec![
            json!({ "role": "user", "content": "fix bug" }),
            json!({ "role": "tool", "tool_call_id": "t1", "content": "FAILED tests/test_x.py::test_a\n1 failed" }),
            json!({
                "role": "assistant",
                "tool_calls": [{
                    "id": "e1", "type": "function",
                    "function": { "name": "edit_file", "arguments": serde_json::to_string(&json!({"path":"x.py","old_string":big_old,"new_string":big_new})).unwrap() }
                }]
            }),
            json!({ "role": "tool", "tool_call_id": "e1", "content": "ok" }),
            json!({ "role": "tool", "tool_call_id": "t2", "content": "FAILED tests/test_x.py::test_a\n1 failed" }),
        ];
        let mut t2 = t1.clone();
        t2.push(json!({ "role": "assistant", "content": "checking" }));
        t2.push(json!({ "role": "tool", "tool_call_id": "t3", "content": "still investigating" }));

        let _ = compact_openai_messages(&mut t1);
        let _ = compact_openai_messages(&mut t2);
        assert_eq!(&t2[..t1.len()], &t1[..], "prefix must remain byte-identical across turns");
        assert!(t1[4]["content"].as_str().unwrap().contains("[hint] Repeated identical failure"));
        assert!(t1[2]["tool_calls"][0]["function"]["arguments"].as_str().unwrap().contains("[applied:"));
    }

    #[tokio::test]
    async fn architect_editor_split_bills_honestly_and_falls_back_on_broken_edit() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            // 1. Architect call (no tools, max_tokens=448)
            let (mut s1, _) = listener.accept().await.unwrap();
            let mut b1 = vec![0u8; 8192];
            let n1 = s1.read(&mut b1).await.unwrap();
            let r1 = String::from_utf8_lossy(&b1[..n1]);
            assert!(!r1.contains("\"tools\":"), "architect call must strip tools: {r1}");
            assert!(r1.contains("\"max_tokens\":640"), "architect call must cap max_tokens: {r1}");
            let resp1 = json!({
                "id": "arch1",
                "model": "hf:moonshotai/Kimi-K3.1-Pro",
                "choices": [{ "index": 0, "message": { "role": "assistant", "content": "- Implement helper(x) returning x + 1\n- Raise ValueError on negative input\n- Keep signature unchanged" }, "finish_reason": "stop" }],
                "usage": { "prompt_tokens": 200, "completion_tokens": 30, "total_tokens": 230 }
            }).to_string();
            let h1 = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp1}", resp1.len());
            s1.write_all(h1.as_bytes()).await.unwrap();

            // 2. Editor call (valid edit_file)
            let (mut s2, _) = listener.accept().await.unwrap();
            let mut b2 = vec![0u8; 8192];
            let n2 = s2.read(&mut b2).await.unwrap();
            let r2 = String::from_utf8_lossy(&b2[..n2]);
            assert!(r2.contains("Implement helper(x)"), "editor must receive spec: {r2}");
            let resp2 = json!({
                "id": "edit1",
                "model": "hf:zai-org/GLM-5.3-Flash",
                "choices": [{ "index": 0, "message": { "role": "assistant", "content": null, "tool_calls": [{ "id": "tc1", "type": "function", "function": { "name": "write_file", "arguments": "{\"path\":\"h.py\",\"content\":\"def helper(x):\\n    return x + 1\\n\"}" } }] }, "finish_reason": "tool_calls" }],
                "usage": { "prompt_tokens": 240, "completion_tokens": 25, "total_tokens": 265 }
            }).to_string();
            let h2 = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp2}", resp2.len());
            s2.write_all(h2.as_bytes()).await.unwrap();

            // 3. Architect call for fallback case
            let (mut s3, _) = listener.accept().await.unwrap();
            let mut b3 = vec![0u8; 8192];
            let _ = s3.read(&mut b3).await.unwrap();
            s3.write_all(h1.as_bytes()).await.unwrap();

            // 4. Editor call returning broken syntax -> must return None
            let (mut s4, _) = listener.accept().await.unwrap();
            let mut b4 = vec![0u8; 8192];
            let _ = s4.read(&mut b4).await.unwrap();
            let resp4 = json!({
                "id": "edit2",
                "model": "hf:zai-org/GLM-5.3-Flash",
                "choices": [{ "index": 0, "message": { "role": "assistant", "content": null, "tool_calls": [{ "id": "tc2", "type": "function", "function": { "name": "write_file", "arguments": "{\"path\":\"h.py\",\"content\":\"def helper(x:\\n    return (x\\n\"}" } }] }, "finish_reason": "tool_calls" }],
                "usage": { "prompt_tokens": 240, "completion_tokens": 25, "total_tokens": 265 }
            }).to_string();
            let h4 = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp4}", resp4.len());
            s4.write_all(h4.as_bytes()).await.unwrap();
        });

        let url = format!("http://{addr}/v1/chat/completions");
        let cfg = UpstreamOpenAiConfig {
            default_model: "hf:moonshotai/Kimi-K3.1-Pro".to_string(),
            fast_model: Some("hf:zai-org/GLM-5.3-Flash".to_string()),
            allow_loopback: true,
            ..UpstreamOpenAiConfig::default()
        };
        let req = json!({
            "model": "auto",
            "tools": [{ "type": "function", "function": { "name": "write_file", "parameters": { "type": "object", "properties": { "path": { "type": "string" }, "content": { "type": "string" } } } } }],
            "messages": [{ "role": "user", "content": "Implement helper in h.py" }]
        });
        let meta = ProxyRequestMeta {
            tenant_id: "t-split".to_string(),
            ..ProxyRequestMeta::default()
        };
        let ArchitectSplitOutcome::Accepted(ok) = try_architect_editor_split_openai(
            &url, None, &url, None, "hf:zai-org/GLM-5.3-Flash", &cfg, &req, &req, &meta, false, 0,
        )
        .await
        else {
            panic!("valid editor output should succeed");
        };
        assert_eq!(ok.selected_model, "hf:zai-org/GLM-5.3-Flash");
        assert_eq!(ok.prompt_tokens, 440);
        assert_eq!(ok.completion_tokens, 55);
        let ProxyBody::Buffered(raw) = ok.body else { panic!("expected buffered body") };
        let parsed: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(parsed["agd_split_usage"]["architect_prompt_tokens"], 200);
        assert_eq!(parsed["agd_split_usage"]["editor_completion_tokens"], 25);

        let ArchitectSplitOutcome::Fallback(spent) = try_architect_editor_split_openai(
            &url, None, &url, None, "hf:zai-org/GLM-5.3-Flash", &cfg, &req, &req, &meta, false, 0,
        )
        .await
        else {
            panic!("broken editor output must fall back cleanly");
        };
        assert_eq!(spent.arch_pt, 200);
        assert_eq!(spent.arch_ct, 30);
        assert_eq!(spent.edit_pt, 240);
        assert_eq!(spent.edit_ct, 25);
        srv.await.unwrap();
    }
}
