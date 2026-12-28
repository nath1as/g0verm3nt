//! v11 physical-limit API primitives (strictly volatile RAM, `#![forbid(unsafe_code)]`, zero new crates):
//! 1. Multi-file subtraction (`subtract_irrelevant_code_files`)
//! 2. KV-affinity, warm-prefix pinning & live-throughput (`tok/s`) Pareto tracker (`EndpointPerfTracker`)
//! 3. Expanded Turn-0 verified synthesis (`try_v11_lambda_turn0` via `str_synth`, `seq_synth`, `num_synth`, `compose_synth`)
//! 4. Zero-knowledge client-keyed volatile response cache (`EncryptedResponseCache`)

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use aessence::code_scope_polyglot::extract_polyglot_model;
use aessence::promises::lambda::compose_synth::discover_composed_seq_fn;
use aessence::promises::lambda::num_synth::{
    discover_kadane_fn, discover_num_pred_fn, discover_num_unary_fn,
};
use aessence::promises::lambda::seq_synth::{discover_seq_filter_fn, discover_seq_fold_fn};
use aessence::promises::lambda::str_synth::{
    discover_str_parse_int_fn, discover_str_pred_fn, discover_str_split_fn,
    discover_str_transform_fn,
};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use zeroize::Zeroizing;

use crate::openai_proxy::UsageDialect;

const MIN_SUBTRACT_FILE_BYTES: usize = 1_500;
const WARM_PREFIX_TTL_SECS: u64 = 300;
const MAX_WARM_PREFIX_ENTRIES: usize = 512;
const MAX_ZK_CACHE_ENTRIES: usize = 256;
const ZK_CACHE_TTL_SECS: u64 = 300;
const MIN_SESSION_KEY_LEN: usize = 16;

fn is_code_ext(path: &str) -> bool {
    const EXTS: &[&str] = &[
        ".rs", ".py", ".ts", ".tsx", ".js", ".jsx", ".go", ".c", ".h", ".cc", ".cpp", ".java",
    ];
    EXTS.iter().any(|e| path.ends_with(e))
}

fn is_read_tool_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "read_file" | "read" | "view_file" | "get_file" | "open_file"
    )
}

fn arg_path(v: &Value) -> Option<String> {
    ["path", "file_path", "filename"]
        .into_iter()
        .find_map(|k| v.get(k).and_then(Value::as_str))
        .filter(|p| !p.is_empty() && !p.starts_with('/') && !p.contains(".."))
        .map(|p| p.strip_prefix("./").unwrap_or(p).to_string())
}

fn is_stopword(w: &str) -> bool {
    matches!(
        w,
        "what"
            | "does"
            | "this"
            | "that"
            | "with"
            | "from"
            | "into"
            | "have"
            | "will"
            | "your"
            | "only"
            | "exact"
            | "quote"
            | "return"
            | "line"
            | "lines"
            | "file"
            | "code"
            | "error"
            | "string"
            | "value"
            | "function"
            | "method"
            | "check"
            | "inspect"
            | "find"
            | "show"
            | "where"
            | "when"
            | "which"
            | "list"
            | "about"
            | "please"
            | "patch"
            | "edit"
            | "update"
            | "replace"
            | "test"
            | "tests"
            | "passing"
            | "failed"
    )
}

fn extract_strong_tokens(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for raw in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
        let lower = raw.to_ascii_lowercase();
        if lower.len() >= 4 && !is_stopword(&lower) {
            out.insert(lower);
        }
    }
    out
}

fn collect_read_id_to_path(req_json: &Value, dialect: UsageDialect) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Some(items) = (match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array),
        _ => req_json.get("messages").and_then(Value::as_array),
    }) else {
        return map;
    };
    for item in items {
        if let Some(tcs) = item.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                let name = tc
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if is_read_tool_name(name)
                    && let Some(id) = tc.get("id").and_then(Value::as_str)
                    && let Some(raw) = tc.pointer("/function/arguments").and_then(Value::as_str)
                    && let Ok(v) = serde_json::from_str::<Value>(raw)
                    && let Some(p) = arg_path(&v)
                {
                    map.insert(id.to_string(), p);
                }
            }
        }
        if let Some(blocks) = item.get("content").and_then(Value::as_array) {
            for b in blocks {
                if b.get("type").and_then(Value::as_str) == Some("tool_use")
                    && is_read_tool_name(b.get("name").and_then(Value::as_str).unwrap_or(""))
                    && let Some(id) = b.get("id").and_then(Value::as_str)
                    && let Some(inp) = b.get("input")
                    && let Some(p) = arg_path(inp)
                {
                    map.insert(id.to_string(), p);
                }
            }
        }
        if item.get("type").and_then(Value::as_str) == Some("function_call")
            && is_read_tool_name(item.get("name").and_then(Value::as_str).unwrap_or(""))
            && let Some(id) = item
                .get("call_id")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
            && let Some(raw) = item.get("arguments").and_then(Value::as_str)
            && let Ok(v) = serde_json::from_str::<Value>(raw)
            && let Some(p) = arg_path(&v)
        {
            map.insert(id.to_string(), p);
        }
    }
    map
}

fn path_stem_lower(path: &str) -> String {
    let base = path.rsplit('/').next().unwrap_or(path);
    base.split('.').next().unwrap_or(base).to_ascii_lowercase()
}

/// 1. Multi-file subtraction: when `>= 2` large code files exist in history and at least one
///    is clearly relevant to the current user goal/diagnostic, replace completely unrelated files
///    (zero path/stem/symbol/reference overlap) with a 1-line stub.
pub fn subtract_irrelevant_code_files(req_json: &mut Value, dialect: UsageDialect) -> usize {
    // Strictly KV-prefix-invariant: decide from immutable Turn-0 user prompt only,
    // never from later tool outputs or user follow-ups.
    let query = crate::api_limits_v9::first_user_text(req_json, dialect).unwrap_or_default();
    if query.is_empty() || crate::api_limits_v9::is_broad_refactor_intent(&query) {
        return 0;
    }
    let context_l = query.to_ascii_lowercase();
    let goal_tokens = extract_strong_tokens(&context_l);
    if goal_tokens.is_empty() {
        return 0;
    }
    let id_to_path = collect_read_id_to_path(req_json, dialect);
    if id_to_path.len() < 2 {
        return 0;
    }

    // Collect large code read-file snapshots: (item_idx, block_idx_opt, path, text)
    let mut files: Vec<(usize, Option<usize>, String, String)> = Vec::new();
    let Some(items) = (match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array),
        _ => req_json.get("messages").and_then(Value::as_array),
    }) else {
        return 0;
    };
    for (i, item) in items.iter().enumerate() {
        match dialect {
            UsageDialect::OpenAi => {
                if item.get("role").and_then(Value::as_str) == Some("tool")
                    && let Some(id) = item.get("tool_call_id").and_then(Value::as_str)
                    && let Some(path) = id_to_path.get(id)
                    && is_code_ext(path)
                    && let Some(txt) = item.get("content").and_then(Value::as_str)
                    && txt.len() >= MIN_SUBTRACT_FILE_BYTES
                    && !txt.contains("[stub:")
                    && !txt.contains("[omitted unrelated file ")
                {
                    files.push((i, None, path.clone(), txt.to_string()));
                }
            }
            UsageDialect::Anthropic => {
                if let Some(blocks) = item.get("content").and_then(Value::as_array) {
                    for (bi, b) in blocks.iter().enumerate() {
                        if b.get("type").and_then(Value::as_str) == Some("tool_result")
                            && let Some(id) = b.get("tool_use_id").and_then(Value::as_str)
                            && let Some(path) = id_to_path.get(id)
                            && is_code_ext(path)
                            && let Some(txt) = b.get("content").and_then(Value::as_str)
                            && txt.len() >= MIN_SUBTRACT_FILE_BYTES
                            && !txt.contains("[stub:")
                            && !txt.contains("[omitted unrelated file ")
                        {
                            files.push((i, Some(bi), path.clone(), txt.to_string()));
                        }
                    }
                }
            }
            UsageDialect::OpenAiResponses => {
                if item.get("type").and_then(Value::as_str) == Some("function_call_output")
                    && let Some(id) = item.get("call_id").and_then(Value::as_str)
                    && let Some(path) = id_to_path.get(id)
                    && is_code_ext(path)
                    && let Some(txt) = item.get("output").and_then(Value::as_str)
                    && txt.len() >= MIN_SUBTRACT_FILE_BYTES
                    && !txt.contains("[stub:")
                    && !txt.contains("[omitted unrelated file ")
                {
                    files.push((i, None, path.clone(), txt.to_string()));
                }
            }
        }
    }
    if files.len() < 2 {
        return 0;
    }

    let mut relevant: Vec<bool> = vec![false; files.len()];
    let mut stems: Vec<String> = Vec::with_capacity(files.len());
    for (idx, (_, _, path, txt)) in files.iter().enumerate() {
        let stem = path_stem_lower(path);
        stems.push(stem.clone());
        let path_l = path.to_ascii_lowercase();
        let base_l = path_l.rsplit('/').next().unwrap_or(&path_l);
        if context_l.contains(&path_l) || context_l.contains(base_l) {
            relevant[idx] = true;
            continue;
        }
        let model = extract_polyglot_model(&[(path.as_str(), txt.as_str())]);
        let sym_hit = model.functions.iter().any(|f| {
            let short = f
                .symbol
                .rsplit_once("::")
                .map(|(_, s)| s)
                .unwrap_or(&f.symbol)
                .to_ascii_lowercase();
            short.len() >= 4 && goal_tokens.contains(&short)
        });
        if sym_hit {
            relevant[idx] = true;
        }
    }

    if !relevant.iter().any(|&r| r) {
        return 0;
    }

    // Preserve any file whose stem or name is imported/referenced by a relevant file.
    let rel_text: String = files
        .iter()
        .enumerate()
        .filter(|(i, _)| relevant[*i])
        .map(|(_, (_, _, _, txt))| txt.to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join("\n");
    for idx in 0..files.len() {
        if relevant[idx] {
            continue;
        }
        let stem = &stems[idx];
        if stem.len() >= 4
            && (rel_text.contains(&format!("use crate::{stem}"))
                || rel_text.contains(&format!("mod {stem}"))
                || rel_text.contains(&format!("import {stem}"))
                || rel_text.contains(&format!("from {stem}"))
                || rel_text.contains(&format!("{stem}::")))
        {
            relevant[idx] = true;
        }
    }

    // Collect stubs to apply.
    let mut replacements: Vec<(usize, Option<usize>, String)> = Vec::new();
    for (idx, (item_i, block_i, path, txt)) in files.iter().enumerate() {
        if !relevant[idx] {
            let n_lines = txt.lines().count();
            let stub = format!(
                "[omitted unrelated file {path} ({n_lines} lines); call read_file if needed]"
            );
            replacements.push((*item_i, *block_i, stub));
        }
    }
    if replacements.is_empty() {
        return 0;
    }

    let Some(items_mut) = (match dialect {
        UsageDialect::OpenAiResponses => req_json.get_mut("input").and_then(Value::as_array_mut),
        _ => req_json.get_mut("messages").and_then(Value::as_array_mut),
    }) else {
        return 0;
    };

    let mut saved = 0usize;
    for (item_i, block_i, stub) in replacements {
        match (dialect, block_i) {
            (UsageDialect::OpenAi, None) => {
                if let Some(Value::String(s)) = items_mut[item_i].get_mut("content") {
                    saved = saved.saturating_add(s.len().saturating_sub(stub.len()));
                    *s = stub;
                }
            }
            (UsageDialect::Anthropic, Some(bi)) => {
                if let Some(Value::Array(bs)) = items_mut[item_i].get_mut("content")
                    && let Some(Value::String(s)) = bs[bi].get_mut("content")
                {
                    saved = saved.saturating_add(s.len().saturating_sub(stub.len()));
                    *s = stub;
                }
            }
            (UsageDialect::OpenAiResponses, None) => {
                if let Some(Value::String(s)) = items_mut[item_i].get_mut("output") {
                    saved = saved.saturating_add(s.len().saturating_sub(stub.len()));
                    *s = stub;
                }
            }
            _ => {}
        }
    }
    saved
}

#[derive(Clone, Debug, Default)]
struct EndpointStats {
    ema_tok_per_sec: f64,
    ema_cached_ratio: f64,
    ema_unwanted_think: f64,
    samples: u64,
    tps_samples: u64,
    think_samples: u64,
    edit_samples: u32,
    edit_failures: u32,
}

#[derive(Clone, Debug)]
struct WarmPrefixEntry {
    endpoint_key: String,
    prompt_tokens: u64,
    last_seen_secs: u64,
}

#[derive(Default)]
struct PerfInner {
    endpoints: BTreeMap<String, EndpointStats>,
    warm_prefixes: BTreeMap<(String, [u8; 32]), WarmPrefixEntry>,
}

/// 2. Content-free KV-affinity & live-throughput (`tok/s`) Pareto tracker (strictly volatile RAM).
pub struct EndpointPerfTracker {
    inner: Mutex<PerfInner>,
}

impl Default for EndpointPerfTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl EndpointPerfTracker {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(PerfInner::default()),
        }
    }

    pub fn has_warm_standard_prefix(
        &self,
        tenant_id: &str,
        prefix_fp: [u8; 32],
        std_key: &str,
        now_secs: u64,
    ) -> bool {
        let Ok(guard) = self.inner.lock() else {
            return false;
        };
        guard
            .warm_prefixes
            .get(&(tenant_id.to_string(), prefix_fp))
            .is_some_and(|warm| {
                now_secs.saturating_sub(warm.last_seen_secs) <= WARM_PREFIX_TTL_SECS
                    && warm.endpoint_key == std_key
                    && warm.prompt_tokens >= 256
            })
    }

    pub fn should_prefer_warm_standard(
        &self,
        tenant_id: &str,
        prefix_fp: [u8; 32],
        fast_key: &str,
        std_key: &str,
        est_prompt_tokens: u64,
        now_secs: u64,
    ) -> bool {
        let Ok(guard) = self.inner.lock() else {
            return false;
        };
        let fast = guard.endpoints.get(fast_key);
        let std_st = guard.endpoints.get(std_key);

        // 1. Demote fast tier if it is physically slower than standard.
        if let (Some(f), Some(s)) = (fast, std_st)
            && f.tps_samples >= 2
            && s.tps_samples >= 1
            && f.ema_tok_per_sec > 0.0
            && s.ema_tok_per_sec > 0.0
            && f.ema_tok_per_sec < s.ema_tok_per_sec * 0.85
        {
            return true;
        }
        // 2. Demote fast tier if it repeatedly ignores no-think suppression.
        if let Some(f) = fast
            && f.think_samples >= 2
            && f.ema_unwanted_think > 0.35
        {
            return true;
        }
        // 3. Preserve warm KV prefix on standard when fast lacks warm cache reuse.
        if est_prompt_tokens >= 512
            && let Some(warm) = guard.warm_prefixes.get(&(tenant_id.to_string(), prefix_fp))
            && now_secs.saturating_sub(warm.last_seen_secs) <= WARM_PREFIX_TTL_SECS
            && warm.endpoint_key == std_key
            && warm.prompt_tokens >= 256
            && fast.is_none_or(|f| f.ema_cached_ratio < 0.10)
        {
            return true;
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_endpoint_obs(
        &self,
        tenant_id: &str,
        prefix_fp: [u8; 32],
        endpoint_key: &str,
        prompt_tokens: u64,
        cached_prompt_tokens: u64,
        completion_tokens: u64,
        elapsed_ms: u64,
        no_think_sent: bool,
        had_think_leak: bool,
        now_secs: u64,
    ) {
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        const ALPHA: f64 = 0.35;
        let st = guard.endpoints.entry(endpoint_key.to_string()).or_default();
        st.samples = st.samples.saturating_add(1);
        if prompt_tokens >= 128 {
            let ratio = (cached_prompt_tokens as f64 / prompt_tokens as f64).clamp(0.0, 1.0);
            st.ema_cached_ratio = if st.samples == 1 {
                ratio
            } else {
                ALPHA * ratio + (1.0 - ALPHA) * st.ema_cached_ratio
            };
        }
        if completion_tokens >= 8 && elapsed_ms >= 50 {
            let tps = (completion_tokens as f64) / (elapsed_ms as f64 / 1000.0);
            if tps.is_finite() && tps > 0.0 {
                st.tps_samples = st.tps_samples.saturating_add(1);
                st.ema_tok_per_sec = if st.tps_samples == 1 {
                    tps
                } else {
                    ALPHA * tps + (1.0 - ALPHA) * st.ema_tok_per_sec
                };
            }
        }
        if no_think_sent {
            let leak = if had_think_leak { 1.0 } else { 0.0 };
            st.think_samples = st.think_samples.saturating_add(1);
            st.ema_unwanted_think = if st.think_samples == 1 {
                leak
            } else {
                ALPHA * leak + (1.0 - ALPHA) * st.ema_unwanted_think
            };
        }

        // Update warm-prefix entry (content-free BLAKE3 fingerprint only).
        if prompt_tokens >= 256 {
            guard
                .warm_prefixes
                .retain(|_, v| now_secs.saturating_sub(v.last_seen_secs) <= WARM_PREFIX_TTL_SECS);
            if guard.warm_prefixes.len() >= MAX_WARM_PREFIX_ENTRIES
                && let Some(oldest) = guard
                    .warm_prefixes
                    .iter()
                    .min_by_key(|(_, v)| v.last_seen_secs)
                    .map(|(k, _)| k.clone())
            {
                guard.warm_prefixes.remove(&oldest);
            }
            guard.warm_prefixes.insert(
                (tenant_id.to_string(), prefix_fp),
                WarmPrefixEntry {
                    endpoint_key: endpoint_key.to_string(),
                    prompt_tokens,
                    last_seen_secs: now_secs,
                },
            );
        }
    }

    pub fn record_edit_tool_result(&self, endpoint_key: &str, failed: bool) {
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        let st = guard.endpoints.entry(endpoint_key.to_string()).or_default();
        st.edit_samples = st.edit_samples.saturating_add(1);
        if failed {
            st.edit_failures = st.edit_failures.saturating_add(1);
        }
    }

    pub fn is_compact_out_disabled(&self, endpoint_key: &str) -> bool {
        let Ok(guard) = self.inner.lock() else {
            return false;
        };
        guard.endpoints.get(endpoint_key).is_some_and(|st| {
            st.edit_failures >= 2 && st.edit_failures.saturating_mul(2) >= st.edit_samples
        })
    }

    pub fn purge_tenant(&self, tenant_id: &str) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.warm_prefixes.retain(|(t, _), _| t != tenant_id);
        }
    }
}

/// Content-free 32-byte digest of the stable prefix (`system` + `tools` + first user turn).
pub fn compute_stable_prefix_fp(req_json: &Value, dialect: UsageDialect) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"agd-pfx-fp-v1:");
    if let Some(sys) = req_json.get("system") {
        h.update(sys.to_string().as_bytes());
    }
    if let Some(tools) = req_json.get("tools") {
        h.update(b"|tools:");
        h.update(tools.to_string().as_bytes());
    }
    let items = match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array),
        _ => req_json.get("messages").and_then(Value::as_array),
    };
    if let Some(arr) = items {
        for m in arr.iter().take(3) {
            let role = m.get("role").and_then(Value::as_str).unwrap_or("");
            if matches!(role, "system" | "developer") {
                h.update(b"|sys:");
                h.update(m.to_string().as_bytes());
            } else if role == "user" {
                h.update(b"|u0:");
                h.update(m.to_string().as_bytes());
                break;
            }
        }
    }
    *h.finalize().as_bytes()
}

/// Returns `true` iff conversation history contains at least one real LLM assistant turn
/// (ignoring zero-token Turn-0 `call_scout_*` and Turn-1 `call_boot_*` batches).
pub fn has_real_assistant_turn(req_json: &Value, dialect: UsageDialect) -> bool {
    let Some(items) = (match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array),
        _ => req_json.get("messages").and_then(Value::as_array),
    }) else {
        return false;
    };
    let is_synthetic_id = |id: &str| id.starts_with("call_scout_") || id.starts_with("call_boot_");
    match dialect {
        UsageDialect::OpenAiResponses => {
            for item in items {
                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                    let id = item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !is_synthetic_id(id) {
                        return true;
                    }
                } else if item.get("role").and_then(Value::as_str) == Some("assistant") {
                    return true;
                }
            }
            false
        }
        UsageDialect::Anthropic => {
            for item in items {
                if item.get("role").and_then(Value::as_str) != Some("assistant") {
                    continue;
                }
                let Some(blocks) = item.get("content").and_then(Value::as_array) else {
                    return true;
                };
                let tool_ids: Vec<&str> = blocks
                    .iter()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
                    .filter_map(|b| b.get("id").and_then(Value::as_str))
                    .collect();
                if tool_ids.is_empty() || tool_ids.iter().any(|id| !is_synthetic_id(id)) {
                    return true;
                }
            }
            false
        }
        UsageDialect::OpenAi => {
            for item in items {
                if item.get("role").and_then(Value::as_str) != Some("assistant") {
                    continue;
                }
                let Some(tcs) = item.get("tool_calls").and_then(Value::as_array) else {
                    return true;
                };
                if tcs.is_empty()
                    || tcs.iter().any(|tc| {
                        let id = tc.get("id").and_then(Value::as_str).unwrap_or("");
                        !is_synthetic_id(id)
                    })
                {
                    return true;
                }
            }
            false
        }
    }
}

fn split_top_level_comma(s: &str) -> Option<(&str, &str)> {
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escape = false;
    for (i, ch) in s.char_indices() {
        if in_str {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => return Some((&s[..i], &s[i + 1..])),
            _ => {}
        }
    }
    None
}

fn unquote_rust_str(raw: &str) -> Option<String> {
    let t = raw.trim();
    if let Some(inner) = t.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return serde_json::from_str::<String>(t)
            .ok()
            .or_else(|| Some(inner.to_string()));
    }
    None
}

fn parse_vec_i64(raw: &str) -> Option<Vec<i64>> {
    let t = raw.trim();
    let inner = t
        .strip_prefix("&[")
        .or_else(|| t.strip_prefix("vec!["))
        .or_else(|| t.strip_prefix('['))?
        .strip_suffix(']')?
        .trim();
    if inner.is_empty() {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    for part in inner.split(',') {
        let p = part.trim().trim_end_matches("i64").trim_end_matches("i32");
        out.push(p.parse::<i64>().ok()?);
    }
    Some(out)
}

fn parse_vec_str(raw: &str) -> Option<Vec<String>> {
    let t = raw.trim();
    let inner = t
        .strip_prefix("vec![")
        .or_else(|| t.strip_prefix("&["))
        .or_else(|| t.strip_prefix('['))?
        .strip_suffix(']')?
        .trim();
    if inner.is_empty() {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    for part in inner.split(',') {
        out.push(unquote_rust_str(part)?);
    }
    Some(out)
}

fn parse_fn_call(expr: &str) -> Option<(String, String)> {
    let t = expr.trim();
    let open = t.find('(')?;
    let close = t.rfind(')')?;
    if close <= open || close + 1 != t.len() {
        return None;
    }
    let name = t[..open].trim();
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some((name.to_string(), t[open + 1..close].trim().to_string()))
}

fn valid_fn_name_from(pairs: &[(String, String)]) -> Option<String> {
    let first = pairs.first()?.0.clone();
    pairs.iter().all(|(n, _)| n == &first).then_some(first)
}

/// 3. Expanded Turn-0 verified synthesis backed by `aessence::promises::lambda::{str_synth, seq_synth, num_synth, compose_synth}`.
///    Requires `>= 3` consistent examples and `res.exact == true`.
pub fn try_v11_lambda_turn0(last_user: &str) -> Option<(String, &'static str)> {
    if !last_user.contains("assert_eq!(") && !last_user.contains("assert!(") {
        return None;
    }
    let mut str_to_str: Vec<(String, String, String)> = Vec::new();
    let mut str_to_bool: Vec<(String, String, bool)> = Vec::new();
    let mut str_to_opt_i64: Vec<(String, String, Option<i64>)> = Vec::new();
    let mut str_to_vec_str: Vec<(String, String, Vec<String>)> = Vec::new();
    let mut seq_to_i64: Vec<(String, Vec<i64>, i64)> = Vec::new();
    let mut seq_to_vec: Vec<(String, Vec<i64>, Vec<i64>)> = Vec::new();
    let mut u64_to_u64: Vec<(String, u64, u64)> = Vec::new();
    let mut u64_to_bool: Vec<(String, u64, bool)> = Vec::new();

    for raw in last_user.lines() {
        let line = raw.trim().trim_end_matches(';').trim();
        if let Some(inner) = line
            .strip_prefix("assert_eq!(")
            .and_then(|s| s.strip_suffix(')'))
        {
            let Some((lhs, rhs)) = split_top_level_comma(inner) else {
                continue;
            };
            let Some((fn_name, arg_s)) = parse_fn_call(lhs) else {
                continue;
            };
            let rhs_t = rhs.trim();
            if let Some(in_s) = unquote_rust_str(&arg_s) {
                if let Some(out_s) = unquote_rust_str(rhs_t) {
                    str_to_str.push((fn_name, in_s, out_s));
                } else if rhs_t == "true" || rhs_t == "false" {
                    str_to_bool.push((fn_name, in_s, rhs_t == "true"));
                } else if rhs_t == "None" {
                    str_to_opt_i64.push((fn_name, in_s, None));
                } else if let Some(n_s) = rhs_t
                    .strip_prefix("Some(")
                    .and_then(|s| s.strip_suffix(')'))
                    && let Ok(n) = n_s.trim().parse::<i64>()
                {
                    str_to_opt_i64.push((fn_name, in_s, Some(n)));
                } else if let Some(vs) = parse_vec_str(rhs_t) {
                    str_to_vec_str.push((fn_name, in_s, vs));
                }
            } else if let Some(xs) = parse_vec_i64(&arg_s) {
                if let Ok(y) = rhs_t
                    .trim_end_matches("i64")
                    .trim_end_matches("i32")
                    .parse::<i64>()
                {
                    seq_to_i64.push((fn_name, xs, y));
                } else if let Some(ys) = parse_vec_i64(rhs_t) {
                    seq_to_vec.push((fn_name, xs, ys));
                }
            } else if let Ok(x) = arg_s
                .trim()
                .trim_end_matches("u64")
                .trim_end_matches("u32")
                .parse::<u64>()
            {
                if let Ok(y) = rhs_t
                    .trim_end_matches("u64")
                    .trim_end_matches("u32")
                    .parse::<u64>()
                {
                    u64_to_u64.push((fn_name, x, y));
                } else if rhs_t == "true" || rhs_t == "false" {
                    u64_to_bool.push((fn_name, x, rhs_t == "true"));
                }
            }
        } else if let Some(inner) = line
            .strip_prefix("assert!(")
            .and_then(|s| s.strip_suffix(')'))
        {
            let t = inner.trim();
            let (expected, call_expr) = if let Some(neg) = t.strip_prefix('!') {
                (false, neg.trim())
            } else {
                (true, t)
            };
            if let Some((fn_name, arg_s)) = parse_fn_call(call_expr) {
                if let Some(in_s) = unquote_rust_str(&arg_s) {
                    str_to_bool.push((fn_name, in_s, expected));
                } else if let Ok(x) = arg_s
                    .trim()
                    .trim_end_matches("u64")
                    .trim_end_matches("u32")
                    .parse::<u64>()
                {
                    u64_to_bool.push((fn_name, x, expected));
                }
            }
        }
    }

    if str_to_str.len() >= 3
        && let Some(fn_name) = valid_fn_name_from(
            &str_to_str
                .iter()
                .map(|(n, i, _)| (n.clone(), i.clone()))
                .collect::<Vec<_>>(),
        )
    {
        let ins: Vec<&str> = str_to_str.iter().map(|(_, i, _)| i.as_str()).collect();
        let outs: Vec<&str> = str_to_str.iter().map(|(_, _, o)| o.as_str()).collect();
        if let Some(res) = discover_str_transform_fn(&fn_name, &ins, &outs)
            && res.exact
        {
            return Some((res.rust_fn, "str_synth"));
        }
    }
    if str_to_bool.len() >= 3
        && let Some(fn_name) = valid_fn_name_from(
            &str_to_bool
                .iter()
                .map(|(n, i, _)| (n.clone(), i.clone()))
                .collect::<Vec<_>>(),
        )
    {
        let ins: Vec<&str> = str_to_bool.iter().map(|(_, i, _)| i.as_str()).collect();
        let outs: Vec<bool> = str_to_bool.iter().map(|(_, _, o)| *o).collect();
        if let Some(res) = discover_str_pred_fn(&fn_name, &ins, &outs)
            && res.exact
        {
            return Some((res.rust_fn, "str_pred_synth"));
        }
    }
    if str_to_opt_i64.len() >= 3
        && let Some(fn_name) = valid_fn_name_from(
            &str_to_opt_i64
                .iter()
                .map(|(n, i, _)| (n.clone(), i.clone()))
                .collect::<Vec<_>>(),
        )
    {
        let ins: Vec<&str> = str_to_opt_i64.iter().map(|(_, i, _)| i.as_str()).collect();
        let outs: Vec<Option<i64>> = str_to_opt_i64.iter().map(|(_, _, o)| *o).collect();
        if let Some(res) = discover_str_parse_int_fn(&fn_name, &ins, &outs)
            && res.exact
        {
            return Some((res.rust_fn, "str_parse_int_synth"));
        }
    }
    if str_to_vec_str.len() >= 3
        && let Some(fn_name) = valid_fn_name_from(
            &str_to_vec_str
                .iter()
                .map(|(n, i, _)| (n.clone(), i.clone()))
                .collect::<Vec<_>>(),
        )
    {
        let ins: Vec<&str> = str_to_vec_str.iter().map(|(_, i, _)| i.as_str()).collect();
        let outs: Vec<Vec<String>> = str_to_vec_str.iter().map(|(_, _, o)| o.clone()).collect();
        if let Some(res) = discover_str_split_fn(&fn_name, &ins, &outs)
            && res.exact
        {
            return Some((res.rust_fn, "str_split_synth"));
        }
    }
    if seq_to_i64.len() >= 3
        && let Some(fn_name) = valid_fn_name_from(
            &seq_to_i64
                .iter()
                .map(|(n, _, _)| (n.clone(), String::new()))
                .collect::<Vec<_>>(),
        )
    {
        let ins: Vec<Vec<i64>> = seq_to_i64.iter().map(|(_, x, _)| x.clone()).collect();
        let outs: Vec<i64> = seq_to_i64.iter().map(|(_, _, y)| *y).collect();
        if let Some(res) = discover_seq_fold_fn(&fn_name, &ins, &outs)
            && res.exact
        {
            return Some((res.rust_fn, "seq_fold_synth"));
        }
        if let Some(res) = discover_composed_seq_fn(&fn_name, &ins, &outs)
            && res.exact
        {
            return Some((res.rust_fn, "compose_seq_synth"));
        }
        let kadane_w: Vec<(Vec<i64>, i64)> =
            ins.into_iter().zip(outs).collect();
        if let Some(res) = discover_kadane_fn(&fn_name, &kadane_w)
            && res.exact
        {
            return Some((res.rust_fn, "num_kadane_synth"));
        }
    }
    if seq_to_vec.len() >= 3
        && let Some(fn_name) = valid_fn_name_from(
            &seq_to_vec
                .iter()
                .map(|(n, _, _)| (n.clone(), String::new()))
                .collect::<Vec<_>>(),
        )
    {
        let ins: Vec<Vec<i64>> = seq_to_vec.iter().map(|(_, x, _)| x.clone()).collect();
        let outs: Vec<Vec<i64>> = seq_to_vec.iter().map(|(_, _, y)| y.clone()).collect();
        if let Some(res) = discover_seq_filter_fn(&fn_name, &ins, &outs)
            && res.exact
        {
            return Some((res.rust_fn, "seq_filter_synth"));
        }
    }
    if u64_to_u64.len() >= 3
        && let Some(fn_name) = valid_fn_name_from(
            &u64_to_u64
                .iter()
                .map(|(n, _, _)| (n.clone(), String::new()))
                .collect::<Vec<_>>(),
        )
    {
        let ws: Vec<(u64, u64)> = u64_to_u64.iter().map(|(_, x, y)| (*x, *y)).collect();
        if let Some(res) = discover_num_unary_fn(&fn_name, &ws)
            && res.exact
        {
            return Some((res.rust_fn, "num_unary_synth"));
        }
    }
    if u64_to_bool.len() >= 3
        && let Some(fn_name) = valid_fn_name_from(
            &u64_to_bool
                .iter()
                .map(|(n, _, _)| (n.clone(), String::new()))
                .collect::<Vec<_>>(),
        )
    {
        let ws: Vec<(u64, bool)> = u64_to_bool.iter().map(|(_, x, y)| (*x, *y)).collect();
        if let Some(res) = discover_num_pred_fn(&fn_name, &ws)
            && res.exact
        {
            return Some((res.rust_fn, "num_pred_synth"));
        }
    }
    None
}

/// Encrypted payload stored inside [`EncryptedResponseCache`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CachedZkResponse {
    pub content_type: String,
    pub body: Vec<u8>,
    pub route: String,
    pub selected_model: String,
    pub est_tokens_saved: u64,
}

struct CachedRespEntry {
    nonce: [u8; NONCE_LEN],
    ciphertext: Zeroizing<Vec<u8>>,
    expires_at: u64,
}

/// 4. Zero-knowledge client-keyed volatile RAM response cache (`AES-256-GCM` + `BLAKE3` keyed MAC).
///    Without the caller's `X-Agd-Session-Key`, RAM holds only opaque authenticated ciphertext.
pub struct EncryptedResponseCache {
    entries: Mutex<BTreeMap<(String, [u8; 32]), CachedRespEntry>>,
    rng: SystemRandom,
}

impl Default for EncryptedResponseCache {
    fn default() -> Self {
        Self::new()
    }
}

impl EncryptedResponseCache {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(BTreeMap::new()),
            rng: SystemRandom::new(),
        }
    }

    fn derive_keys(tenant_id: &str, session_key: &str) -> Option<(Zeroizing<[u8; 32]>, LessSafeKey)> {
        if session_key.len() < MIN_SESSION_KEY_LEN {
            return None;
        }
        let mut material =
            Zeroizing::new(Vec::with_capacity(tenant_id.len() + 1 + session_key.len()));
        material.extend_from_slice(tenant_id.as_bytes());
        material.push(b':');
        material.extend_from_slice(session_key.as_bytes());
        let mac_key = Zeroizing::new(blake3::derive_key("agd-zk-cache-mac-v1", &material));
        let enc_key = Zeroizing::new(blake3::derive_key("agd-zk-cache-aead-v1", &material));
        let unbound = UnboundKey::new(&AES_256_GCM, &enc_key[..]).ok()?;
        Some((mac_key, LessSafeKey::new(unbound)))
    }

    fn aad_bytes(tenant_id: &str, tag: &[u8; 32]) -> Vec<u8> {
        let mut out = Vec::with_capacity(tenant_id.len() + 1 + 32);
        out.extend_from_slice(tenant_id.as_bytes());
        out.push(b'|');
        out.extend_from_slice(tag);
        out
    }

    pub fn compute_cache_tag(
        tenant_id: &str,
        session_key: &str,
        endpoint_path: &str,
        req_json: &Value,
    ) -> Option<[u8; 32]> {
        if req_json
            .get("stream")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return None;
        }
        if req_json.get("n").and_then(Value::as_u64).unwrap_or(1) > 1 {
            return None;
        }
        if req_json
            .get("temperature")
            .and_then(Value::as_f64)
            .is_some_and(|t| t > 0.2)
        {
            return None;
        }
        let (mac_key, _) = Self::derive_keys(tenant_id, session_key)?;
        let canon = serde_json::json!({
            "p": endpoint_path,
            "m": req_json.get("model"),
            "msgs": req_json.get("messages").or_else(|| req_json.get("input")),
            "sys": req_json.get("system"),
            "t": req_json.get("tools"),
            "tc": req_json.get("tool_choice"),
            "rf": req_json.get("response_format"),
            "mt": req_json.get("max_tokens").or_else(|| req_json.get("max_completion_tokens")),
            "temp": req_json.get("temperature"),
        });
        let bytes = Zeroizing::new(serde_json::to_vec(&canon).ok()?);
        Some(*blake3::keyed_hash(&mac_key, &bytes).as_bytes())
    }

    pub fn get(
        &self,
        tenant_id: &str,
        session_key: &str,
        tag: [u8; 32],
        now_secs: u64,
    ) -> Option<CachedZkResponse> {
        let (_, aead_key) = Self::derive_keys(tenant_id, session_key)?;
        let (nonce_bytes, mut ct_copy) = {
            let mut map = self.entries.lock().ok()?;
            map.retain(|_, v| v.expires_at >= now_secs);
            let entry = map.get(&(tenant_id.to_string(), tag))?;
            (entry.nonce, entry.ciphertext.clone())
        };
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let aad = Self::aad_bytes(tenant_id, &tag);
        let plain = aead_key
            .open_in_place(nonce, Aad::from(&aad), &mut ct_copy)
            .ok()?;
        serde_json::from_slice::<CachedZkResponse>(plain).ok()
    }

    pub fn put(
        &self,
        tenant_id: &str,
        session_key: &str,
        tag: [u8; 32],
        resp: &CachedZkResponse,
        now_secs: u64,
    ) {
        let Some((_, aead_key)) = Self::derive_keys(tenant_id, session_key) else {
            return;
        };
        let Ok(raw) = serde_json::to_vec(resp) else {
            return;
        };
        let mut buf = Zeroizing::new(raw);
        let mut nonce_bytes = [0u8; NONCE_LEN];
        if self.rng.fill(&mut nonce_bytes).is_err() {
            return;
        }
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let aad = Self::aad_bytes(tenant_id, &tag);
        if aead_key
            .seal_in_place_append_tag(nonce, Aad::from(&aad), &mut *buf)
            .is_err()
        {
            return;
        }
        if let Ok(mut map) = self.entries.lock() {
            map.retain(|_, v| v.expires_at >= now_secs);
            while map.len() >= MAX_ZK_CACHE_ENTRIES {
                if let Some(oldest) = map
                    .iter()
                    .min_by_key(|(_, v)| v.expires_at)
                    .map(|(k, _)| k.clone())
                {
                    map.remove(&oldest);
                } else {
                    break;
                }
            }
            map.insert(
                (tenant_id.to_string(), tag),
                CachedRespEntry {
                    nonce: nonce_bytes,
                    ciphertext: buf,
                    expires_at: now_secs.saturating_add(ZK_CACHE_TTL_SECS),
                },
            );
        }
    }

    pub fn purge_tenant(&self, tenant_id: &str) {
        if let Ok(mut map) = self.entries.lock() {
            map.retain(|(t, _), _| t != tenant_id);
        }
    }
}

/// Inspect trailing edit-tool results in `req_json` and update the per-model edit circuit breaker.
pub fn observe_trailing_edit_tool_results(
    req_json: &Value,
    dialect: UsageDialect,
    perf: &EndpointPerfTracker,
    endpoint_key: &str,
) {
    let Some(items) = (match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array),
        _ => req_json.get("messages").and_then(Value::as_array),
    }) else {
        return;
    };
    let is_edit_name = |n: &str| {
        matches!(
            n.to_ascii_lowercase().as_str(),
            "edit_file" | "edit" | "str_replace_editor" | "apply_patch"
        )
    };
    let mut edit_ids: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for item in items {
        if let Some(tcs) = item.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                if let Some(id) = tc.get("id").and_then(Value::as_str)
                    && let Some(n) = tc.pointer("/function/name").and_then(Value::as_str)
                    && is_edit_name(n)
                {
                    edit_ids.insert(id.to_string());
                }
            }
        }
        if let Some(blocks) = item.get("content").and_then(Value::as_array) {
            for b in blocks {
                if b.get("type").and_then(Value::as_str) == Some("tool_use")
                    && let Some(id) = b.get("id").and_then(Value::as_str)
                    && let Some(n) = b.get("name").and_then(Value::as_str)
                    && is_edit_name(n)
                {
                    edit_ids.insert(id.to_string());
                }
            }
        }
        if item.get("type").and_then(Value::as_str) == Some("function_call")
            && let Some(id) = item
                .get("call_id")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
            && let Some(n) = item.get("name").and_then(Value::as_str)
            && is_edit_name(n)
        {
            edit_ids.insert(id.to_string());
        }
    }
    if edit_ids.is_empty() {
        return;
    }
    for item in items.iter().rev() {
        let mut hit_tool = false;
        let mut pairs: Vec<(Option<&str>, Option<&str>)> = Vec::new();
        match dialect {
            UsageDialect::OpenAi if item.get("role").and_then(Value::as_str) == Some("tool") => {
                hit_tool = true;
                pairs.push((
                    item.get("tool_call_id").and_then(Value::as_str),
                    item.get("content").and_then(Value::as_str),
                ));
            }
            UsageDialect::Anthropic
                if item.get("role").and_then(Value::as_str) == Some("user") =>
            {
                if let Some(blocks) = item.get("content").and_then(Value::as_array) {
                    for b in blocks {
                        if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                            hit_tool = true;
                            pairs.push((
                                b.get("tool_use_id").and_then(Value::as_str),
                                b.get("content").and_then(Value::as_str),
                            ));
                        }
                    }
                }
            }
            UsageDialect::OpenAiResponses
                if item.get("type").and_then(Value::as_str) == Some("function_call_output") =>
            {
                hit_tool = true;
                pairs.push((
                    item.get("call_id").and_then(Value::as_str),
                    item.get("output").and_then(Value::as_str),
                ));
            }
            _ => {}
        }
        if !hit_tool {
            break;
        }
        for (cid_opt, txt_opt) in pairs {
            if let (Some(cid), Some(txt)) = (cid_opt, txt_opt)
                && edit_ids.contains(cid)
            {
                let tl = txt.trim_start().to_ascii_lowercase();
                let failed = tl.starts_with("error:")
                    || tl.contains("old_string not found")
                    || tl.contains("not found")
                    || tl.contains("edit failed")
                    || tl.contains("multiple matches");
                perf.record_edit_tool_result(endpoint_key, failed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn subtract_irrelevant_code_files_drops_unrelated_keeps_goal_and_imported() {
        let pad_fns = |prefix: &str| -> String {
            (0..24)
                .map(|i| {
                    format!(
                        "pub fn {prefix}_helper_{i}(x: i64) -> i64 {{\n    let y = x + {i};\n    y * 2\n}}\n\n"
                    )
                })
                .collect()
        };
        let target = format!(
            "use crate::depmod;\npub fn target_calc(v: i64) -> i64 {{ depmod::depmod_helper_0(v) + 1 }}\n{}",
            pad_fns("target")
        );
        let dep = format!("pub fn dep_entry(v: i64) -> i64 {{ v }}\n{}", pad_fns("depmod"));
        let unrelated = format!("pub fn billing_noop() -> i64 {{ 0 }}\n{}", pad_fns("billing"));
        let mut req = json!({
            "messages": [
                { "role": "user", "content": "Fix target_calc off-by-one" },
                {
                    "role": "assistant",
                    "tool_calls": [
                        { "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"src/target.rs\"}" } },
                        { "id": "r2", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"src/depmod.rs\"}" } },
                        { "id": "r3", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"src/billing.rs\"}" } }
                    ]
                },
                { "role": "tool", "tool_call_id": "r1", "content": target },
                { "role": "tool", "tool_call_id": "r2", "content": dep },
                { "role": "tool", "tool_call_id": "r3", "content": unrelated },
                { "role": "user", "content": "Fix target_calc in src/target.rs" }
            ]
        });
        let saved = subtract_irrelevant_code_files(&mut req, UsageDialect::OpenAi);
        assert!(saved > 1_000, "expected bytes saved, got {saved}");
        assert!(req["messages"][2]["content"].as_str().unwrap().contains("target_calc"));
        assert!(req["messages"][3]["content"].as_str().unwrap().contains("depmod_helper_0"));
        assert!(
            req["messages"][4]["content"]
                .as_str()
                .unwrap()
                .contains("[omitted unrelated file src/billing.rs")
        );
    }

    #[test]
    fn endpoint_perf_demotes_slow_or_warm_prefix_mismatch_and_purges_tenant() {
        let tracker = EndpointPerfTracker::new();
        let fp = [7u8; 32];
        // Fast runs at 20 tok/s, standard at 45 tok/s.
        tracker.record_endpoint_obs("t1", fp, "fast|m1", 500, 0, 40, 2000, true, false, 100);
        tracker.record_endpoint_obs("t1", fp, "fast|m1", 500, 0, 40, 2000, true, false, 101);
        tracker.record_endpoint_obs("t1", fp, "std|m2", 500, 400, 45, 1000, false, false, 102);
        assert!(tracker.should_prefer_warm_standard("t1", fp, "fast|m1", "std|m2", 600, 103));
        tracker.purge_tenant("t1");
        // Endpoint stats remain, warm-prefix entry for t1 is purged cleanly.
        assert!(tracker.should_prefer_warm_standard("t1", fp, "fast|m1", "std|m2", 600, 104));
    }

    #[test]
    fn edit_circuit_breaker_trips_at_half_failure_rate() {
        let tracker = EndpointPerfTracker::new();
        tracker.record_edit_tool_result("ep|ok", false);
        tracker.record_edit_tool_result("ep|ok", false);
        tracker.record_edit_tool_result("ep|ok", false);
        tracker.record_edit_tool_result("ep|ok", false);
        tracker.record_edit_tool_result("ep|ok", true);
        assert!(!tracker.is_compact_out_disabled("ep|ok"));

        tracker.record_edit_tool_result("ep|bad", true);
        assert!(!tracker.is_compact_out_disabled("ep|bad"));
        tracker.record_edit_tool_result("ep|bad", false);
        tracker.record_edit_tool_result("ep|bad", true);
        assert!(tracker.is_compact_out_disabled("ep|bad"));
    }

    #[test]
    fn has_real_assistant_turn_ignores_scout_and_bootstrap_batches() {
        let only_scout = json!({
            "messages": [
                { "role": "user", "content": "Fix bug" },
                { "role": "assistant", "tool_calls": [
                    { "id": "call_scout_0", "function": { "name": "list_files", "arguments": "{}" } },
                    { "id": "call_boot_0", "function": { "name": "read_file", "arguments": "{\"path\":\"a.py\"}" } }
                ] }
            ]
        });
        assert!(!has_real_assistant_turn(&only_scout, UsageDialect::OpenAi));

        let with_llm = json!({
            "messages": [
                { "role": "user", "content": "Fix bug" },
                { "role": "assistant", "tool_calls": [
                    { "id": "call_scout_0", "function": { "name": "list_files", "arguments": "{}" } }
                ] },
                { "role": "assistant", "tool_calls": [
                    { "id": "call_real_1", "function": { "name": "edit_file", "arguments": "{}" } }
                ] }
            ]
        });
        assert!(has_real_assistant_turn(&with_llm, UsageDialect::OpenAi));
    }

    #[test]
    fn v11_lambda_turn0_synthesizes_str_and_seq_exact() {
        let str_prompt = "Implement trim_lower:\nassert_eq!(trim_lower(\"  Hi \"), \"hi\");\nassert_eq!(trim_lower(\"ABC\"), \"abc\");\nassert_eq!(trim_lower(\"  Rust\\t\"), \"rust\");\n";
        let (code_s, fam_s) = try_v11_lambda_turn0(str_prompt).expect("str_synth");
        assert_eq!(fam_s, "str_synth");
        assert!(code_s.contains("fn trim_lower"));

        let seq_prompt = "Implement sum_all:\nassert_eq!(sum_all(&[1, 2, 3]), 6);\nassert_eq!(sum_all(&[]), 0);\nassert_eq!(sum_all(&[-2, 5]), 3);\n";
        let (code_q, fam_q) = try_v11_lambda_turn0(seq_prompt).expect("seq_fold_synth");
        assert_eq!(fam_q, "seq_fold_synth");
        assert!(code_q.contains("fn sum_all"));
    }

    #[test]
    fn zk_response_cache_round_trips_rejects_wrong_key_and_purges_tenant() {
        let cache = EncryptedResponseCache::new();
        let skey = "client-secret-key-0123456789abcdef";
        let req = json!({
            "model": "qwen4",
            "temperature": 0.0,
            "messages": [{ "role": "user", "content": "hi" }]
        });
        let tag = EncryptedResponseCache::compute_cache_tag("t1", skey, "/v1/chat/completions", &req)
            .expect("tag");
        let resp = CachedZkResponse {
            content_type: "application/json".to_string(),
            body: br#"{"ok":true}"#.to_vec(),
            route: "fast".to_string(),
            selected_model: "qwen4".to_string(),
            est_tokens_saved: 42,
        };
        cache.put("t1", skey, tag, &resp, 100);
        let hit = cache.get("t1", skey, tag, 105).expect("cache hit");
        assert_eq!(hit.body, resp.body);
        assert!(cache.get("t1", "wrong-secret-key-0123456789abcdef", tag, 105).is_none());
        assert!(cache.get("t1", skey, tag, 500).is_none()); // expired
        cache.purge_tenant("t1");
        assert!(cache.get("t1", skey, tag, 105).is_none());
    }
}
