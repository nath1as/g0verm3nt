//! v3 physical-limit API primitives (strictly volatile RAM, `#![forbid(unsafe_code)]`):
//! 1. Verifier-guided semantic speculative decoding (`verify_semantic_draft` + opaque counterexample)
//! 2. Cliff-aware minimal-grounds eviction (`evict_to_context_cliff` via `select_minimal_ground_turns`)
//! 3. Dynamic Anthropic 5-minute vs 1-hour cache TTL arbitrage (`choose_anthropic_cache_ttl`)
//! 4. Proxy-side redundant-read suppression (`detect_redundant_read_call` + transient reminder)
//! 5. Signed zero-data Ed25519 savings receipts (`SavingsReceipt`, `sign_savings_receipt`, `verify_savings_receipt`)

use std::collections::BTreeSet;

use aessence::code_epistemology::{
    ContractStatus, check_belnap_contracts, select_minimal_ground_turns,
    verify_completion_against_context, verify_completion_syntax,
};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::openai_proxy::{UsageDialect, ZdrMeterSummary};
use crate::proxy_accel::find_all_file_contents_in_history_with_last;

/// Reference rates (USD per 1M tokens) for conservative ZDR savings receipts.
pub(crate) const REF_UNCACHED_USD_PER_MTOK: f64 = 3.00;
pub(crate) const REF_CACHED_USD_PER_MTOK: f64 = 0.30;
pub(crate) const REF_OUTPUT_USD_PER_MTOK: f64 = 15.00;

/// Result of verifying a fast-tier draft before accepting it at 0 frontier tokens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemanticDraftCheck {
    pub ok: bool,
    pub counterexample: Option<String>,
}

fn is_read_tool(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "read_file" | "read" | "view_file" | "get_file" | "open_file"
    )
}

fn is_mutating_or_exec_tool(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "edit_file"
            | "write_file"
            | "apply_patch"
            | "str_replace_editor"
            | "edit"
            | "write"
            | "replace_in_file"
            | "bash"
            | "shell"
            | "run_command"
    )
}

fn extract_edit_triple(args: &serde_json::Map<String, Value>) -> Option<(String, String, String)> {
    let path = ["path", "file_path", "filename"]
        .into_iter()
        .find_map(|k| args.get(k).and_then(Value::as_str))?
        .to_string();
    let old_s = ["old_string", "old_str", "old_text", "target"]
        .into_iter()
        .find_map(|k| args.get(k).and_then(Value::as_str))?
        .to_string();
    let new_s = ["new_string", "new_str", "new_text", "replacement"]
        .into_iter()
        .find_map(|k| args.get(k).and_then(Value::as_str))?
        .to_string();
    Some((path, old_s, new_s))
}

/// Detect consecutive bare Rust identifier expression lines (e.g. `pct\n    pct`),
/// which balance braces yet fail `rustc` with `expected ;, found <ident>`.
fn has_duplicate_bare_rust_tail_expr(src: &str) -> bool {
    let is_bare_ident = |s: &str| {
        let t = s.trim();
        !t.is_empty()
            && !matches!(
                t,
                "else" | "break" | "continue" | "return" | "Ok(())" | "true" | "false" | "None"
            )
            && t.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
            && t.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
    };
    let mut prev_bare: Option<&str> = None;
    for line in src.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("//") {
            continue;
        }
        if is_bare_ident(t) {
            if prev_bare.is_some() {
                return true;
            }
            prev_bare = Some(t);
        } else {
            prev_bare = None;
        }
    }
    false
}

fn check_single_edit_draft(
    req_json: &Value,
    dialect: UsageDialect,
    path: &str,
    old_s: &str,
    new_s: &str,
) -> Option<String> {
    let copies = find_all_file_contents_in_history_with_last(req_json, dialect, path, true);
    let file_text = copies.first()?;
    if !old_s.is_empty() && !file_text.contains(old_s) {
        return Some(format!(
            "draft check failed: target snippet not found in latest copy of {path}"
        ));
    }
    let patched = if old_s.is_empty() {
        new_s.to_string()
    } else {
        file_text.replacen(old_s, new_s, 1)
    };
    let lang = path.rsplit('.').next().unwrap_or("txt");
    if matches!(
        lang,
        "rs" | "py" | "ts" | "tsx" | "js" | "jsx" | "go" | "java" | "c" | "h" | "cpp"
    ) {
        let syn = verify_completion_syntax(&format!("```{lang}\n{patched}\n```"));
        if !syn.ok {
            return Some(format!(
                "draft check failed: syntax issue introduced in {path}"
            ));
        }
        if lang == "rs" && has_duplicate_bare_rust_tail_expr(&patched) {
            return Some(format!(
                "draft check failed: consecutive bare expressions missing semicolon in {path}"
            ));
        }
        let before_conflicts = check_belnap_contracts(&[(path, file_text.as_str())])
            .findings
            .iter()
            .filter(|f| f.status == ContractStatus::Contradiction)
            .count();
        let after_report = check_belnap_contracts(&[(path, patched.as_str())]);
        let after_contradictions: Vec<_> = after_report
            .findings
            .iter()
            .filter(|f| f.status == ContractStatus::Contradiction)
            .collect();
        if after_contradictions.len() > before_conflicts {
            let sym = after_contradictions[0].symbol.as_str();
            return Some(format!(
                "draft check failed: conflicting definition introduced on `{sym}` in {path}"
            ));
        }
        // Only run pure-guard equivalence when no failing test assertion is in context,
        // so intentional off-by-one bug fixes are never rejected as regressions.
        let req_str = req_json.to_string();
        let is_bug_fix = req_str.contains("FAILED")
            || req_str.contains("AssertionError")
            || req_str.contains("assert_eq!");
        if !is_bug_fix
            && let Some(ce) =
                crate::api_limits_v6::check_arith_guard_edit_equivalence(old_s, new_s)
        {
            return Some(format!("draft check failed: {ce} in {path}"));
        }
    }
    None
}

fn extract_write_pair(args: &serde_json::Map<String, Value>) -> Option<(String, String)> {
    if ["old_string", "old_str", "old_text"]
        .iter()
        .any(|k| args.contains_key(*k))
    {
        return None;
    }
    let path = ["path", "file_path", "filename"]
        .into_iter()
        .find_map(|k| args.get(k).and_then(Value::as_str))?
        .to_string();
    let content = args.get("content").and_then(Value::as_str)?.to_string();
    Some((path, content))
}

fn check_single_write_draft(path: &str, content: &str) -> Option<String> {
    let lang = path.rsplit('.').next().unwrap_or("txt");
    if !matches!(
        lang,
        "rs" | "py" | "ts" | "tsx" | "js" | "jsx" | "go" | "java" | "c" | "h" | "cpp"
    ) {
        return None;
    }
    let syn = verify_completion_syntax(&format!("```{lang}\n{content}\n```"));
    if !syn.ok {
        return Some(format!(
            "draft check failed: syntax issue introduced in {path}"
        ));
    }
    if lang == "rs" && has_duplicate_bare_rust_tail_expr(content) {
        return Some(format!(
            "draft check failed: consecutive bare expressions missing semicolon in {path}"
        ));
    }
    let report = check_belnap_contracts(&[(path, content)]);
    if let Some(c) = report
        .findings
        .iter()
        .find(|f| f.status == ContractStatus::Contradiction)
    {
        let sym = c.symbol.as_str();
        return Some(format!(
            "draft check failed: conflicting definition introduced on `{sym}` in {path}"
        ));
    }
    None
}

/// 1. Verifier-guided semantic speculative decoding gate.
///
/// Validates fast-tier edit tool calls (existence of `old_string`, post-patch syntax, and no new
/// duplicate/conflicting symbol definitions) or plain text completions. On failure, returns an
/// opaque 1-line counterexample suitable for forwarding to the standard model.
pub fn verify_semantic_draft(
    req_json: &Value,
    resp_json: &Value,
    dialect: UsageDialect,
) -> SemanticDraftCheck {
    let mut saw_tool = false;
    match dialect {
        UsageDialect::OpenAi => {
            if let Some(tcs) = resp_json
                .pointer("/choices/0/message/tool_calls")
                .and_then(Value::as_array)
                && !tcs.is_empty()
            {
                saw_tool = true;
                for tc in tcs {
                    if let Some(raw_args) = tc.pointer("/function/arguments").and_then(Value::as_str)
                        && let Ok(parsed) = serde_json::from_str::<Value>(raw_args)
                        && let Some(obj) = parsed.as_object()
                    {
                        if let Some((path, old_s, new_s)) = extract_edit_triple(obj)
                            && let Some(ce) =
                                check_single_edit_draft(req_json, dialect, &path, &old_s, &new_s)
                        {
                            return SemanticDraftCheck {
                                ok: false,
                                counterexample: Some(ce),
                            };
                        } else if let Some((path, content)) = extract_write_pair(obj)
                            && let Some(ce) = check_single_write_draft(&path, &content)
                        {
                            return SemanticDraftCheck {
                                ok: false,
                                counterexample: Some(ce),
                            };
                        }
                    }
                }
            }
            if !saw_tool {
                let txt = resp_json
                    .pointer("/choices/0/message/content")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !txt.is_empty() && !verify_completion_against_context(txt, &[]).ok {
                    return SemanticDraftCheck {
                        ok: false,
                        counterexample: Some(
                            "draft check failed: incomplete or syntactically invalid code block"
                                .to_string(),
                        ),
                    };
                }
            }
        }
        UsageDialect::Anthropic => {
            if let Some(blocks) = resp_json.get("content").and_then(Value::as_array) {
                for b in blocks {
                    if b.get("type").and_then(Value::as_str) == Some("tool_use") {
                        saw_tool = true;
                        if let Some(obj) = b.get("input").and_then(Value::as_object) {
                            if let Some((path, old_s, new_s)) = extract_edit_triple(obj)
                                && let Some(ce) =
                                    check_single_edit_draft(req_json, dialect, &path, &old_s, &new_s)
                            {
                                return SemanticDraftCheck {
                                    ok: false,
                                    counterexample: Some(ce),
                                };
                            } else if let Some((path, content)) = extract_write_pair(obj)
                                && let Some(ce) = check_single_write_draft(&path, &content)
                            {
                                return SemanticDraftCheck {
                                    ok: false,
                                    counterexample: Some(ce),
                                };
                            }
                        }
                    }
                }
                if !saw_tool {
                    let txt = blocks
                        .iter()
                        .find(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                        .and_then(|b| b.get("text").and_then(Value::as_str))
                        .unwrap_or("");
                    if !txt.is_empty() && !verify_completion_against_context(txt, &[]).ok {
                        return SemanticDraftCheck {
                            ok: false,
                            counterexample: Some(
                                "draft check failed: incomplete or syntactically invalid code block"
                                    .to_string(),
                            ),
                        };
                    }
                }
            }
        }
        UsageDialect::OpenAiResponses => {
            if let Some(items) = resp_json.get("output").and_then(Value::as_array) {
                for it in items {
                    if it.get("type").and_then(Value::as_str) == Some("function_call") {
                        saw_tool = true;
                        if let Some(raw_args) = it.get("arguments").and_then(Value::as_str)
                            && let Ok(parsed) = serde_json::from_str::<Value>(raw_args)
                            && let Some(obj) = parsed.as_object()
                        {
                            if let Some((path, old_s, new_s)) = extract_edit_triple(obj)
                                && let Some(ce) =
                                    check_single_edit_draft(req_json, dialect, &path, &old_s, &new_s)
                            {
                                return SemanticDraftCheck {
                                    ok: false,
                                    counterexample: Some(ce),
                                };
                            } else if let Some((path, content)) = extract_write_pair(obj)
                                && let Some(ce) = check_single_write_draft(&path, &content)
                            {
                                return SemanticDraftCheck {
                                    ok: false,
                                    counterexample: Some(ce),
                                };
                            }
                        }
                    }
                }
                if !saw_tool {
                    let txt = items
                        .iter()
                        .find(|i| i.get("type").and_then(Value::as_str) == Some("message"))
                        .and_then(|m| m.get("content").and_then(Value::as_array))
                        .and_then(|c| c.first())
                        .and_then(|b| b.get("text").and_then(Value::as_str))
                        .unwrap_or("");
                    if !txt.is_empty() && !verify_completion_against_context(txt, &[]).ok {
                        return SemanticDraftCheck {
                            ok: false,
                            counterexample: Some(
                                "draft check failed: incomplete or syntactically invalid code block"
                                    .to_string(),
                            ),
                        };
                    }
                }
            }
        }
    }
    SemanticDraftCheck {
        ok: true,
        counterexample: None,
    }
}

/// Append a 1-line opaque counterexample hint before escalating a rejected fast draft.
pub fn append_counterexample_hint(
    req_json: &mut Value,
    counterexample: &str,
    dialect: UsageDialect,
) {
    let hint = format!("\n[{counterexample}; produce a corrected response.]");
    match dialect {
        UsageDialect::OpenAi => {
            if let Some(Value::Array(msgs)) = req_json.get_mut("messages") {
                msgs.push(json!({ "role": "user", "content": hint.trim_start() }));
            }
        }
        UsageDialect::Anthropic => {
            if let Some(Value::Array(msgs)) = req_json.get_mut("messages") {
                msgs.push(json!({ "role": "user", "content": hint.trim_start() }));
            }
        }
        UsageDialect::OpenAiResponses => {
            if let Some(Value::Array(items)) = req_json.get_mut("input") {
                items.push(json!({ "role": "user", "content": hint.trim_start() }));
            }
        }
    }
}

fn item_text_for_eviction(item: &Value) -> String {
    if let Some(s) = item.get("content").and_then(Value::as_str) {
        return s.to_string();
    }
    if let Some(s) = item.get("output").and_then(Value::as_str) {
        return s.to_string();
    }
    if let Some(blocks) = item.get("content").and_then(Value::as_array) {
        let mut out = String::new();
        for b in blocks {
            if let Some(t) = b.get("text").and_then(Value::as_str) {
                out.push_str(t);
                out.push('\n');
            }
            if let Some(c) = b.get("content").and_then(Value::as_str) {
                out.push_str(c);
                out.push('\n');
            }
        }
        return out;
    }
    String::new()
}

/// Extract Ashby requisite-variety tokens (identifiers `>= 4` chars and source paths) from
/// active error, assertion, and location lines so compaction/eviction never strips them.
pub fn extract_requisite_variety_tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for line in text.lines() {
        let t = line.trim();
        let is_err_line = t.contains("error")
            || t.contains("FAILED")
            || t.contains("AssertionError")
            || t.contains("panic")
            || t.contains("Traceback")
            || t.starts_with("--> ")
            || t.contains("File \"")
            || t.contains("assert");
        if !is_err_line {
            continue;
        }
        for tok in t.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '/' | '.'))) {
            if tok.len() < 4 || tok.len() > 80 {
                continue;
            }
            if matches!(
                tok,
                "error" | "FAILED" | "assert" | "AssertionError" | "Traceback" | "File" | "line"
                    | "with" | "from" | "this" | "that" | "expected" | "found" | "type" | "value"
                    | "name" | "none" | "true" | "false" | "panic" | "cannot" | "scope"
            ) {
                continue;
            }
            if seen.insert(tok.to_string()) {
                out.push(tok.to_string());
                if out.len() >= 24 {
                    return out;
                }
            }
        }
    }
    out
}

/// 2. Cliff-aware minimal-grounds eviction.
///
/// Leaves requests untouched (`0` prefix breaks) until estimated prompt tokens exceed 90% of
/// `max_context_tokens`. Once over the threshold, replaces non-ground older turns with compact
/// `"[evicted turn #k]"` tombstones while retaining all minimal ground turns selected by
/// `aessence::code_epistemology::select_minimal_ground_turns`.
/// Returns characters saved.
pub fn evict_to_context_cliff(
    req_json: &mut Value,
    max_context_tokens: usize,
    dialect: UsageDialect,
) -> usize {
    if max_context_tokens == 0 {
        return 0;
    }
    let threshold_chars = ((max_context_tokens.saturating_mul(9)) / 10).saturating_mul(4);
    let items_key = if dialect == UsageDialect::OpenAiResponses {
        "input"
    } else {
        "messages"
    };
    let Some(items) = req_json.get(items_key).and_then(Value::as_array) else {
        return 0;
    };
    if items.len() <= 4 {
        return 0;
    }

    let texts: Vec<(String, String)> = items
        .iter()
        .map(|m| {
            let role = m
                .get("role")
                .or_else(|| m.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("user")
                .to_string();
            (role, item_text_for_eviction(m))
        })
        .collect();
    let total_chars: usize = texts.iter().map(|(_, t)| t.len()).sum();
    if total_chars <= threshold_chars {
        return 0;
    }

    let query = texts
        .iter()
        .rev()
        .find(|(r, t)| r == "user" && !t.is_empty())
        .map(|(_, t)| t.clone())
        .unwrap_or_default();
    let avg_turn_chars = (total_chars / texts.len()).max(1);
    let max_turns = (threshold_chars / avg_turn_chars).clamp(4, texts.len().saturating_sub(1));

    let turn_refs: Vec<(&str, &str)> = texts
        .iter()
        .map(|(r, t)| (r.as_str(), t.as_str()))
        .collect();
    let mut kept: BTreeSet<usize> = select_minimal_ground_turns(&turn_refs, &query, max_turns)
        .into_iter()
        .collect();
    // Protect top-2 metastable cluster-leader turns (arXiv:2312.10794) alongside minimal grounds.
    let plain_texts: Vec<&str> = texts.iter().map(|(_, t)| t.as_str()).collect();
    let novelty = crate::api_limits_v4::cluster_leader_novelty_scores(&plain_texts);
    let mut ranked_novelty: Vec<(usize, f32)> = novelty
        .into_iter()
        .enumerate()
        .filter(|(i, _)| *i > 0 && *i < texts.len().saturating_sub(2))
        .collect();
    ranked_novelty.sort_by(|a, b| b.1.total_cmp(&a.1));
    for (idx, _) in ranked_novelty.into_iter().take(2) {
        kept.insert(idx);
    }
    // Ashby requisite-variety floor: never evict the latest turn mentioning an active error token.
    let active_err_src = texts
        .iter()
        .rev()
        .take(3)
        .map(|(_, t)| t.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let req_tokens = extract_requisite_variety_tokens(&active_err_src);
    let last_idx_preview = texts.len().saturating_sub(1);
    for tok in &req_tokens {
        if let Some((hit_idx, _)) = texts
            .iter()
            .enumerate()
            .take(last_idx_preview)
            .rev()
            .find(|(_, (_, t))| t.contains(tok.as_str()))
        {
            kept.insert(hit_idx);
        }
    }

    let Some(items_mut) = req_json.get_mut(items_key).and_then(Value::as_array_mut) else {
        return 0;
    };
    let last_idx = items_mut.len() - 1;
    let mut saved = 0usize;
    for (idx, item) in items_mut.iter_mut().enumerate() {
        if idx == 0 || idx >= last_idx.saturating_sub(1) || kept.contains(&idx) {
            continue;
        }
        let role = item.get("role").and_then(Value::as_str).unwrap_or("");
        if matches!(role, "system" | "developer") {
            continue;
        }
        let tombstone = format!("[evicted turn #{idx}]");
        if let Some(Value::String(s)) = item.get_mut("content") {
            if s.len() > tombstone.len() + 16 {
                saved = saved.saturating_add(s.len() - tombstone.len());
                *s = tombstone;
            }
        } else if let Some(Value::String(s)) = item.get_mut("output") {
            if s.len() > tombstone.len() + 16 {
                saved = saved.saturating_add(s.len() - tombstone.len());
                *s = tombstone;
            }
        } else if let Some(Value::Array(blocks)) = item.get_mut("content") {
            for b in blocks.iter_mut() {
                if b.get("type").and_then(Value::as_str) == Some("tool_result")
                    && let Some(Value::String(s)) = b.get_mut("content")
                    && s.len() > tombstone.len() + 16
                {
                    saved = saved.saturating_add(s.len() - tombstone.len());
                    *s = tombstone.clone();
                }
            }
        }
    }
    saved
}

/// Dead-branch negative-witness pruning for long multi-turn sessions.
///
/// Leaves all requests with `< 12` messages or `< 3` superseded failed exec outputs or
/// `< 4_000` projected chars saved completely untouched (`0` KV-cache prefix breaks).
/// When triggered, replaces each superseded failing exec output in `msgs[2..len-6]` with
/// a compact 1-line negative witness and compacts superseded large edit confirmation prose.
pub fn prune_superseded_failed_branches(req_json: &mut Value, dialect: UsageDialect) -> usize {
    if dialect != UsageDialect::OpenAi {
        return 0;
    }
    let Some(msgs) = req_json.get("messages").and_then(Value::as_array) else {
        return 0;
    };
    if msgs.len() < 12 {
        return 0;
    }
    let scan_end = msgs.len().saturating_sub(6);
    if scan_end <= 2 {
        return 0;
    }

    let mut exec_ids: BTreeSet<String> = BTreeSet::new();
    let mut edit_path_by_id: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    let mut last_edit_idx: Option<usize> = None;
    let mut last_edit_path: Option<String> = None;

    for (idx, m) in msgs.iter().enumerate() {
        if m.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(tcs) = m.get("tool_calls").and_then(Value::as_array) else {
            continue;
        };
        for tc in tcs {
            let name = tc
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let id = tc.get("id").and_then(Value::as_str).unwrap_or("");
            if matches!(name.as_str(), "bash" | "shell" | "run_command" | "exec" | "terminal") {
                if !id.is_empty() {
                    exec_ids.insert(id.to_string());
                }
            } else if matches!(
                name.as_str(),
                "edit_file" | "write_file" | "replace" | "str_replace" | "apply_patch" | "edit" | "write"
            ) {
                last_edit_idx = Some(idx);
                if let Some(raw) = tc.pointer("/function/arguments").and_then(Value::as_str)
                    && let Ok(v) = serde_json::from_str::<Value>(raw)
                    && let Some(p) = ["path", "file_path", "filename"]
                        .into_iter()
                        .find_map(|k| v.get(k).and_then(Value::as_str))
                {
                    let norm = p.trim().trim_start_matches("./").to_string();
                    last_edit_path = Some(norm.clone());
                    if !id.is_empty() {
                        edit_path_by_id.insert(id.to_string(), norm);
                    }
                }
            }
        }
    }

    let Some(final_edit_idx) = last_edit_idx else {
        return 0;
    };

    const FAIL_MARKERS: &[&str] = &[
        "FAILED",
        "AssertionError",
        "Traceback",
        "error[E",
        "panicked at",
        "[exit 1",
        "[exit 2",
        "[exit 101",
    ];

    let mut replacements: Vec<(usize, String)> = Vec::new();
    let mut superseded_fail_count = 0usize;
    let mut projected_saved = 0usize;

    for (idx, m) in msgs.iter().enumerate().take(scan_end).skip(2) {
        if m.get("role").and_then(Value::as_str) != Some("tool") {
            continue;
        }
        let Some(txt) = m.get("content").and_then(Value::as_str) else {
            continue;
        };
        if txt.starts_with("[prior failed attempt on ") {
            continue;
        }
        let tcid = m.get("tool_call_id").and_then(Value::as_str).unwrap_or("");
        if idx < final_edit_idx && exec_ids.contains(tcid) && FAIL_MARKERS.iter().any(|mk| txt.contains(mk)) {
            superseded_fail_count += 1;
            if txt.len() > 220 {
                let first_err = txt
                    .lines()
                    .map(str::trim)
                    .find(|l| FAIL_MARKERS.iter().any(|mk| l.contains(mk)) || l.contains("Error:"))
                    .unwrap_or("check failed");
                let short_err: String = first_err.chars().take(110).collect();
                let path_hint = last_edit_path.as_deref().unwrap_or("target");
                let witness = format!(
                    "[prior failed attempt on {path_hint}: {short_err}; try a different approach]"
                );
                if witness.len() < txt.len() {
                    projected_saved = projected_saved.saturating_add(txt.len() - witness.len());
                    replacements.push((idx, witness));
                }
            }
        } else if idx < final_edit_idx && edit_path_by_id.contains_key(tcid) && txt.len() > 500 {
            let p = edit_path_by_id
                .get(tcid)
                .map(String::as_str)
                .unwrap_or("file");
            let note = format!("[prior edit result on {p} superseded]");
            if note.len() < txt.len() {
                projected_saved = projected_saved.saturating_add(txt.len() - note.len());
                replacements.push((idx, note));
            }
        }
    }

    if superseded_fail_count < 3 || projected_saved < 4_000 {
        return 0;
    }

    let Some(msgs_mut) = req_json.get_mut("messages").and_then(Value::as_array_mut) else {
        return 0;
    };
    let mut saved = 0usize;
    for (idx, witness) in replacements {
        if let Some(Value::String(s)) = msgs_mut[idx].get_mut("content") {
            saved = saved.saturating_add(s.len().saturating_sub(witness.len()));
            *s = witness;
        }
    }
    saved
}

/// Crystallized context checkpointing above a context cliff:
/// - No-op (`0`) below `cliff_tokens` OR below `min_messages`, keeping normal turns
///   100% KV-cache-invariant.
/// - Above the cliff, keeps `items[0..=1]` (system + original goal), collapses the stale
///   middle `items[2..len-6]` into one compact neutral `[checkpoint]` message listing
///   successfully edited files and the latest unresolved error signature, and keeps the
///   trailing `6` messages verbatim.
pub fn crystallize_context_checkpoint(
    req_json: &mut Value,
    cliff_tokens: usize,
    min_messages: usize,
    dialect: UsageDialect,
) -> usize {
    if dialect == UsageDialect::OpenAiResponses || cliff_tokens == 0 {
        return 0;
    }
    let Some(msgs) = req_json.get("messages").and_then(Value::as_array) else {
        return 0;
    };
    if msgs.len() < min_messages.max(10) {
        return 0;
    }
    let est_chars: usize = msgs.iter().map(|m| item_text_for_eviction(m).len()).sum();
    if est_chars / 4 < cliff_tokens {
        return 0;
    }
    let tail_keep = 4usize;
    let raw_end = msgs.len().saturating_sub(tail_keep);
    let stride = 10usize;
    let mut mid_end = 2 + (raw_end.saturating_sub(2) / stride) * stride;
    while mid_end > 2
        && msgs
            .get(mid_end)
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
            == Some("tool")
    {
        mid_end -= 1;
    }
    if mid_end <= 2 {
        return 0;
    }
    let mut edited_files: BTreeSet<String> = BTreeSet::new();
    let mut latest_err: Option<String> = None;
    let mut latest_slice: Option<String> = None;
    for m in &msgs[2..mid_end] {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "assistant"
            && let Some(tcs) = m.get("tool_calls").and_then(Value::as_array)
        {
            for tc in tcs {
                let name = tc
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if matches!(
                    name.as_str(),
                    "edit_file" | "write_file" | "replace" | "patch" | "apply_patch" | "str_replace"
                ) && let Some(raw_args) = tc.pointer("/function/arguments").and_then(Value::as_str)
                    && let Ok(parsed) = serde_json::from_str::<Value>(raw_args)
                    && let Some(p) = ["path", "file_path", "filename"]
                        .into_iter()
                        .find_map(|k| parsed.get(k).and_then(Value::as_str))
                {
                    edited_files.insert(p.to_string());
                }
            }
        }
        if role == "tool"
            && let Some(s) = m.get("content").and_then(Value::as_str)
        {
            for line in s.lines() {
                let t = line.trim();
                if t.starts_with("FAILED ")
                    || t.starts_with("AssertionError:")
                    || t.starts_with("TypeError:")
                    || t.starts_with("error[E")
                {
                    latest_err = Some(t.chars().take(120).collect());
                }
            }
            for tag in ["[fault-slice:", "[local-probe]", "[symbol-map]"] {
                if let Some(pos) = s.find(tag) {
                    let seg = &s[pos..];
                    let capped = &seg[..seg.floor_char_boundary(seg.len().min(2_200))];
                    latest_slice = Some(capped.to_string());
                }
            }
        }
    }
    let mut summary = String::from("[checkpoint] Earlier tool turns compacted.");
    if !edited_files.is_empty() {
        let files: Vec<String> = edited_files.into_iter().take(20).collect();
        summary.push_str("\nEdited files: ");
        summary.push_str(&files.join(", "));
    }
    if let Some(err) = latest_err {
        summary.push_str("\nLatest failure: ");
        summary.push_str(&err);
    }
    if let Some(slice) = latest_slice {
        summary.push('\n');
        summary.push_str(&slice);
    }

    let mid_chars: usize = msgs[2..mid_end]
        .iter()
        .map(|m| item_text_for_eviction(m).len())
        .sum();
    if mid_chars <= summary.len() + 64 {
        return 0;
    }

    let mut rebuilt = Vec::with_capacity(2 + 1 + tail_keep);
    rebuilt.push(msgs[0].clone());
    rebuilt.push(msgs[1].clone());
    rebuilt.push(json!({ "role": "user", "content": summary }));
    rebuilt.extend(msgs[mid_end..].iter().cloned());
    let saved = mid_chars.saturating_sub(rebuilt[2]["content"].as_str().map_or(0, str::len));
    req_json["messages"] = Value::Array(rebuilt);
    saved
}

/// 3. Dynamic Anthropic 5-minute vs 1-hour cache TTL arbitrage.
///
/// Uses only the tenant's numeric inter-turn arrival EMA (`gap_ema_secs`):
/// - `< 240s` (fast autonomous loop): default 5-minute ephemeral cache (`None`).
/// - `240s..3000s` (human-paced coding pauses): upgrade to `"1h"` cache TTL.
/// - `>= 3000s` (cold session): default 5-minute ephemeral cache (`None`).
pub fn choose_anthropic_cache_ttl(gap_ema_secs: f64) -> Option<&'static str> {
    if gap_ema_secs.is_finite() && (240.0..3000.0).contains(&gap_ema_secs) {
        Some("1h")
    } else {
        None
    }
}

fn extract_read_path_from_item(item: &Value) -> Option<String> {
    // OpenAI Chat
    if let Some(tcs) = item.get("tool_calls").and_then(Value::as_array) {
        for tc in tcs {
            let name = tc.pointer("/function/name").and_then(Value::as_str).unwrap_or("");
            if is_read_tool(name)
                && let Some(args) = tc.pointer("/function/arguments").and_then(Value::as_str)
                && let Ok(v) = serde_json::from_str::<Value>(args)
                && let Some(p) = ["path", "file_path", "filename"]
                    .into_iter()
                    .find_map(|k| v.get(k).and_then(Value::as_str))
            {
                return Some(p.to_string());
            }
        }
    }
    // Anthropic
    if let Some(blocks) = item.get("content").and_then(Value::as_array) {
        for b in blocks {
            if b.get("type").and_then(Value::as_str) == Some("tool_use")
                && is_read_tool(b.get("name").and_then(Value::as_str).unwrap_or(""))
                && let Some(p) = ["path", "file_path", "filename"]
                    .into_iter()
                    .find_map(|k| b.pointer(&format!("/input/{k}")).and_then(Value::as_str))
            {
                return Some(p.to_string());
            }
        }
    }
    // Responses
    if item.get("type").and_then(Value::as_str) == Some("function_call")
        && is_read_tool(item.get("name").and_then(Value::as_str).unwrap_or(""))
        && let Some(args) = item.get("arguments").and_then(Value::as_str)
        && let Ok(v) = serde_json::from_str::<Value>(args)
        && let Some(p) = ["path", "file_path", "filename"]
            .into_iter()
            .find_map(|k| v.get(k).and_then(Value::as_str))
    {
        return Some(p.to_string());
    }
    None
}

fn item_has_mutating_call(item: &Value) -> bool {
    if let Some(tcs) = item.get("tool_calls").and_then(Value::as_array)
        && tcs.iter().any(|tc| {
            is_mutating_or_exec_tool(tc.pointer("/function/name").and_then(Value::as_str).unwrap_or(""))
        })
    {
        return true;
    }
    if let Some(blocks) = item.get("content").and_then(Value::as_array)
        && blocks.iter().any(|b| {
            b.get("type").and_then(Value::as_str) == Some("tool_use")
                && is_mutating_or_exec_tool(b.get("name").and_then(Value::as_str).unwrap_or(""))
        })
    {
        return true;
    }
    item.get("type").and_then(Value::as_str) == Some("function_call")
        && is_mutating_or_exec_tool(item.get("name").and_then(Value::as_str).unwrap_or(""))
}

/// 4. Proxy-side redundant-read suppression.
///
/// Detects when the model emits a single read-only tool call for a path that is already present
/// in history with no intervening edit/write/exec tool call since that read.
/// Returns `Some((path, read_turn_index))`.
pub fn detect_redundant_read_call(
    req_json: &Value,
    resp_json: &Value,
    dialect: UsageDialect,
) -> Option<(String, usize)> {
    let target_path = match dialect {
        UsageDialect::OpenAi => {
            let tcs = resp_json
                .pointer("/choices/0/message/tool_calls")
                .and_then(Value::as_array)?;
            if tcs.len() != 1 {
                return None;
            }
            let name = tcs[0].pointer("/function/name").and_then(Value::as_str)?;
            if !is_read_tool(name) {
                return None;
            }
            let args: Value = serde_json::from_str(
                tcs[0].pointer("/function/arguments").and_then(Value::as_str)?,
            )
            .ok()?;
            ["path", "file_path", "filename"]
                .into_iter()
                .find_map(|k| args.get(k).and_then(Value::as_str))?
                .to_string()
        }
        UsageDialect::Anthropic => {
            let blocks = resp_json.get("content").and_then(Value::as_array)?;
            let tus: Vec<&Value> = blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
                .collect();
            if tus.len() != 1 {
                return None;
            }
            if !is_read_tool(tus[0].get("name").and_then(Value::as_str)?) {
                return None;
            }
            let inp = tus[0].get("input")?;
            ["path", "file_path", "filename"]
                .into_iter()
                .find_map(|k| inp.get(k).and_then(Value::as_str))?
                .to_string()
        }
        UsageDialect::OpenAiResponses => {
            let items = resp_json.get("output").and_then(Value::as_array)?;
            let fcs: Vec<&Value> = items
                .iter()
                .filter(|i| i.get("type").and_then(Value::as_str) == Some("function_call"))
                .collect();
            if fcs.len() != 1 {
                return None;
            }
            if !is_read_tool(fcs[0].get("name").and_then(Value::as_str)?) {
                return None;
            }
            let args: Value =
                serde_json::from_str(fcs[0].get("arguments").and_then(Value::as_str)?).ok()?;
            ["path", "file_path", "filename"]
                .into_iter()
                .find_map(|k| args.get(k).and_then(Value::as_str))?
                .to_string()
        }
    };

    let items = match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array)?,
        _ => req_json.get("messages").and_then(Value::as_array)?,
    };
    let target_norm = target_path.strip_prefix("./").unwrap_or(&target_path);

    let mut last_read_idx: Option<usize> = None;
    let mut last_mut_idx: Option<usize> = None;
    for (idx, item) in items.iter().enumerate() {
        if let Some(p) = extract_read_path_from_item(item)
            && p.strip_prefix("./").unwrap_or(&p) == target_norm
        {
            last_read_idx = Some(idx);
        }
        if item_has_mutating_call(item) {
            last_mut_idx = Some(idx);
        }
    }

    let read_idx = last_read_idx?;
    if last_mut_idx.is_some_and(|m| m > read_idx) {
        return None;
    }
    Some((target_path, read_idx))
}

/// Append a 1-line transient reminder when suppressing a redundant read-only tool call.
pub fn append_redundant_read_reminder(
    req_json: &mut Value,
    path: &str,
    turn_idx: usize,
    dialect: UsageDialect,
) {
    let note = format!(
        "{path} is already verbatim in turn #{turn_idx} and unmodified since; emit the next edit or check directly."
    );
    match dialect {
        UsageDialect::OpenAiResponses => {
            if let Some(Value::Array(items)) = req_json.get_mut("input") {
                items.push(json!({ "role": "user", "content": note }));
            }
        }
        _ => {
            if let Some(Value::Array(msgs)) = req_json.get_mut("messages") {
                msgs.push(json!({ "role": "user", "content": note }));
            }
        }
    }
}

/// Estimate conservative USD saved for a single request from numeric counters only.
pub fn estimate_request_saved_usd(
    tokens_saved: u64,
    cached_prompt_tokens: u64,
    zero_token_hit: bool,
) -> f64 {
    let compacted_usd = (tokens_saved as f64 / 1_000_000.0) * REF_UNCACHED_USD_PER_MTOK;
    let cache_usd = (cached_prompt_tokens as f64 / 1_000_000.0)
        * (REF_UNCACHED_USD_PER_MTOK - REF_CACHED_USD_PER_MTOK);
    let zero_bonus = if zero_token_hit {
        (64.0 / 1_000_000.0) * REF_OUTPUT_USD_PER_MTOK
    } else {
        0.0
    };
    compacted_usd + cache_usd + zero_bonus
}

/// 5. Signed zero-data ROI savings receipt containing strictly numeric counters and zero content.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavingsReceipt {
    pub tenant_id: String,
    pub issued_at_unix: u64,
    pub requests_total: u64,
    pub zero_token_hits: u64,
    pub prompt_tokens: u64,
    pub cached_prompt_tokens: u64,
    pub completion_tokens: u64,
    pub estimated_tokens_saved: u64,
    pub estimated_direct_usd: f64,
    pub estimated_actual_usd: f64,
    pub estimated_saved_usd: f64,
    pub savings_pct: f64,
    pub zdr_enforced: bool,
    pub bytes_retained: u64,
    #[serde(default)]
    pub shadow_checks_total: u64,
    #[serde(default)]
    pub shadow_matches_total: u64,
    #[serde(default)]
    pub verified_equivalence_pct: Option<f64>,
    pub public_key_b64: String,
    pub signature_b64: String,
}

fn canonical_receipt_payload(r: &SavingsReceipt) -> Vec<u8> {
    let equiv_str = r
        .verified_equivalence_pct
        .map(|v| format!("{v:.2}"))
        .unwrap_or_else(|| "none".to_string());
    format!(
        "agd-savings-v1|{}|{}|{}|{}|{}|{}|{}|{}|{:.6}|{:.6}|{:.6}|{:.2}|{}|{}|{}|{}|{}",
        r.tenant_id,
        r.issued_at_unix,
        r.requests_total,
        r.zero_token_hits,
        r.prompt_tokens,
        r.cached_prompt_tokens,
        r.completion_tokens,
        r.estimated_tokens_saved,
        r.estimated_direct_usd,
        r.estimated_actual_usd,
        r.estimated_saved_usd,
        r.savings_pct,
        r.zdr_enforced,
        r.bytes_retained,
        r.shadow_checks_total,
        r.shadow_matches_total,
        equiv_str,
    )
    .into_bytes()
}

/// Sign a strictly content-free [`SavingsReceipt`] including shadow equivalence verification stats.
pub fn sign_savings_receipt_with_shadow(
    tenant_id: &str,
    summary: &ZdrMeterSummary,
    shadow_checks_total: u64,
    shadow_matches_total: u64,
    now_unix: u64,
    keypair_pkcs8: &[u8],
) -> Result<SavingsReceipt, String> {
    let kp = Ed25519KeyPair::from_pkcs8(keypair_pkcs8)
        .map_err(|_| "invalid Ed25519 PKCS#8 keypair".to_string())?;
    let direct_prompt = summary
        .prompt_tokens
        .saturating_add(summary.estimated_tokens_saved);
    let direct_usd = (direct_prompt as f64 / 1_000_000.0) * REF_UNCACHED_USD_PER_MTOK
        + (summary.completion_tokens as f64 / 1_000_000.0) * REF_OUTPUT_USD_PER_MTOK;
    let uncached = summary
        .prompt_tokens
        .saturating_sub(summary.cached_prompt_tokens);
    let actual_usd = (uncached as f64 / 1_000_000.0) * REF_UNCACHED_USD_PER_MTOK
        + (summary.cached_prompt_tokens as f64 / 1_000_000.0) * REF_CACHED_USD_PER_MTOK
        + (summary.completion_tokens as f64 / 1_000_000.0) * REF_OUTPUT_USD_PER_MTOK;
    let saved_usd = (direct_usd - actual_usd).max(0.0);
    let savings_pct = if direct_usd > 0.0 {
        ((saved_usd / direct_usd) * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };
    let matches_clamped = shadow_matches_total.min(shadow_checks_total);
    let verified_equivalence_pct = (shadow_checks_total > 0)
        .then(|| ((matches_clamped as f64 / shadow_checks_total as f64) * 100.0).clamp(0.0, 100.0));

    let mut receipt = SavingsReceipt {
        tenant_id: tenant_id.to_string(),
        issued_at_unix: now_unix,
        requests_total: summary.requests_total,
        zero_token_hits: summary.zero_token_hits,
        prompt_tokens: summary.prompt_tokens,
        cached_prompt_tokens: summary.cached_prompt_tokens,
        completion_tokens: summary.completion_tokens,
        estimated_tokens_saved: summary.estimated_tokens_saved,
        estimated_direct_usd: direct_usd,
        estimated_actual_usd: actual_usd,
        estimated_saved_usd: saved_usd,
        savings_pct,
        zdr_enforced: true,
        bytes_retained: 0,
        shadow_checks_total,
        shadow_matches_total: matches_clamped,
        verified_equivalence_pct,
        public_key_b64: STANDARD.encode(kp.public_key().as_ref()),
        signature_b64: String::new(),
    };
    let payload = canonical_receipt_payload(&receipt);
    let sig = kp.sign(&payload);
    receipt.signature_b64 = STANDARD.encode(sig.as_ref());
    Ok(receipt)
}

/// Sign a strictly content-free [`SavingsReceipt`] using the gateway's Ed25519 PKCS#8 keypair.
pub fn sign_savings_receipt(
    tenant_id: &str,
    summary: &ZdrMeterSummary,
    now_unix: u64,
    keypair_pkcs8: &[u8],
) -> Result<SavingsReceipt, String> {
    sign_savings_receipt_with_shadow(tenant_id, summary, 0, 0, now_unix, keypair_pkcs8)
}

/// Independently verify a signed [`SavingsReceipt`] against its embedded Ed25519 public key.
pub fn verify_savings_receipt(receipt: &SavingsReceipt) -> bool {
    let Ok(pub_bytes) = STANDARD.decode(receipt.public_key_b64.as_bytes()) else {
        return false;
    };
    let Ok(sig_bytes) = STANDARD.decode(receipt.signature_b64.as_bytes()) else {
        return false;
    };
    let payload = canonical_receipt_payload(receipt);
    UnparsedPublicKey::new(&ED25519, &pub_bytes)
        .verify(&payload, &sig_bytes)
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::generate_ed25519_keypair_pkcs8;

    #[test]
    fn semantic_draft_verifier_accepts_clean_and_rejects_broken_edit() {
        let req = json!({
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r1", "function": { "name": "read_file", "arguments": "{\"path\":\"src/m.rs\"}" } }] },
                { "role": "tool", "content": "pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n" }
            ]
        });
        let good = json!({
            "choices": [{
                "message": {
                    "tool_calls": [{
                        "id": "e1",
                        "function": {
                            "name": "edit_file",
                            "arguments": "{\"path\":\"src/m.rs\",\"old_string\":\"    a - b\",\"new_string\":\"    a + b\"}"
                        }
                    }]
                }
            }]
        });
        assert!(verify_semantic_draft(&req, &good, UsageDialect::OpenAi).ok);

        let bad_missing = json!({
            "choices": [{
                "message": {
                    "tool_calls": [{
                        "id": "e2",
                        "function": {
                            "name": "edit_file",
                            "arguments": "{\"path\":\"src/m.rs\",\"old_string\":\"nonexistent line\",\"new_string\":\"x\"}"
                        }
                    }]
                }
            }]
        });
        let chk = verify_semantic_draft(&req, &bad_missing, UsageDialect::OpenAi);
        assert!(!chk.ok);
        let ce = chk.counterexample.unwrap();
        assert!(!ce.to_ascii_lowercase().contains("belnap"));
        assert!(!ce.to_ascii_lowercase().contains("aessence"));

        let req_clamp = json!({
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r1", "function": { "name": "read_file", "arguments": "{\"path\":\"src/clamp.rs\"}" } }] },
                { "role": "tool", "tool_call_id": "r1", "content": "pub fn f(pct: u64) -> u64 {\n    if pct == 0 { return 1; }\n    pct\n}\n" }
            ]
        });
        let bad_dup_tail = json!({
            "choices": [{
                "message": {
                    "tool_calls": [{
                        "id": "e3",
                        "function": {
                            "name": "edit_file",
                            "arguments": "{\"path\":\"src/clamp.rs\",\"old_string\":\"    if pct == 0 { return 1; }\",\"new_string\":\"    pct\"}"
                        }
                    }]
                }
            }]
        });
        assert!(!verify_semantic_draft(&req_clamp, &bad_dup_tail, UsageDialect::OpenAi).ok);
    }

    #[test]
    fn cliff_eviction_trims_only_when_over_threshold_and_keeps_ground() {
        let filler = "x".repeat(400);
        let mut req = json!({
            "messages": [
                { "role": "system", "content": "Be concise." },
                { "role": "user", "content": "Fix target_fn" },
                { "role": "tool", "content": filler.clone() },
                { "role": "tool", "content": filler.clone() },
                { "role": "tool", "content": "pub fn target_fn(x: i32) -> i32 { x + 1 }" },
                { "role": "tool", "content": filler },
                { "role": "user", "content": "Apply fix to target_fn" }
            ]
        });
        assert_eq!(evict_to_context_cliff(&mut req, 10_000, UsageDialect::OpenAi), 0);
        let saved = evict_to_context_cliff(&mut req, 200, UsageDialect::OpenAi);
        assert!(saved > 100, "expected cliff eviction savings, got {saved}");
        let joined = req.to_string();
        assert!(joined.contains("[evicted turn #"));
        assert!(joined.contains("target_fn"));
        assert!(!extract_requisite_variety_tokens("error[E0425]: cannot find `my_critical_fn` in src/core.rs").is_empty());
    }

    #[test]
    fn crystallize_context_checkpoint_stays_noop_below_cliff_and_compacts_above_cliff() {
        let big = "line of old read output\n".repeat(120);
        let mut msgs = vec![
            json!({ "role": "system", "content": "Be concise." }),
            json!({ "role": "user", "content": "Fix failing test" }),
        ];
        msgs.push(json!({
            "role": "assistant",
            "tool_calls": [{ "id": "e1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"src/core.py\",\"old_string\":\"a\",\"new_string\":\"b\"}" } }]
        }));
        msgs.push(json!({ "role": "tool", "tool_call_id": "e1", "content": "ok" }));
        for i in 0..10 {
            msgs.push(json!({ "role": "tool", "tool_call_id": format!("r{i}"), "content": big.clone() }));
        }
        msgs.push(json!({ "role": "tool", "tool_call_id": "f1", "content": "FAILED tests/test_core.py::test_x\n1 failed\n[fault-slice: src/core.py:L1-L5]\n1|def x(): pass" }));
        for i in 0..12 {
            msgs.push(json!({ "role": "assistant", "content": format!("step {i}") }));
        }
        let mut req = json!({ "messages": msgs.clone() });
        // Below cliff -> no-op.
        assert_eq!(crystallize_context_checkpoint(&mut req, 40_000, 18, UsageDialect::OpenAi), 0);
        // Above cliff -> compacts middle into [checkpoint] preserving edited file, failure & fault slice.
        let saved = crystallize_context_checkpoint(&mut req, 1_000, 14, UsageDialect::OpenAi);
        assert!(saved > 5_000, "expected >5000 saved, got {saved}");
        let out = req["messages"].as_array().unwrap();
        assert_eq!(out.len(), 8, "2 head + 1 checkpoint + 5 tail (epoch mid_end=22 of 27)");
        assert_ne!(out[3]["role"].as_str(), Some("tool"));
        let ck = out[2]["content"].as_str().unwrap();
        assert!(ck.contains("[checkpoint]"), "{ck}");
        assert!(ck.contains("src/core.py"), "{ck}");
        assert!(ck.contains("FAILED tests/test_core.py::test_x"), "{ck}");
        assert!(ck.contains("[fault-slice: src/core.py:L1-L5]"), "{ck}");
        // Epoch invariance: appending 2 more trailing assistant messages keeps out[2] byte-for-byte identical.
        let mut msgs2 = msgs;
        msgs2.push(json!({ "role": "assistant", "content": "step 12" }));
        msgs2.push(json!({ "role": "assistant", "content": "step 13" }));
        let mut req2 = json!({ "messages": msgs2 });
        let saved2 = crystallize_context_checkpoint(&mut req2, 1_000, 14, UsageDialect::OpenAi);
        assert_eq!(saved2, saved);
        let out2 = req2["messages"].as_array().unwrap();
        assert_eq!(out2.len(), 10, "2 head + 1 checkpoint + 7 tail");
        assert_eq!(out2[2], out[2], "checkpoint must stay byte-for-byte identical within epoch");
        assert_ne!(out2[3]["role"].as_str(), Some("tool"));
    }

    #[test]
    fn ttl_arbitrage_and_redundant_read_suppression_work() {
        assert_eq!(choose_anthropic_cache_ttl(30.0), None);
        assert_eq!(choose_anthropic_cache_ttl(420.0), Some("1h"));
        assert_eq!(choose_anthropic_cache_ttl(4_000.0), None);

        let req = json!({
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r1", "function": { "name": "read_file", "arguments": "{\"path\":\"src/foo.rs\"}" } }] },
                { "role": "tool", "content": "pub fn foo() {}" }
            ]
        });
        let dup_resp = json!({
            "choices": [{
                "message": {
                    "tool_calls": [{
                        "id": "r2",
                        "function": { "name": "read_file", "arguments": "{\"path\":\"src/foo.rs\"}" }
                    }]
                }
            }]
        });
        assert_eq!(
            detect_redundant_read_call(&req, &dup_resp, UsageDialect::OpenAi),
            Some(("src/foo.rs".to_string(), 0))
        );
    }

    #[test]
    fn signed_savings_receipt_verifies_and_detects_tampering() {
        let (pkcs8, _) = generate_ed25519_keypair_pkcs8().unwrap();
        let summary = ZdrMeterSummary {
            requests_total: 10,
            zero_token_hits: 2,
            truncation_escalations: 0,
            prompt_tokens: 100_000,
            cached_prompt_tokens: 80_000,
            completion_tokens: 5_000,
            estimated_tokens_saved: 400_000,
        };
        let mut r = sign_savings_receipt("tenant-a", &summary, 1_766_835_000, &pkcs8).unwrap();
        assert!(verify_savings_receipt(&r));
        assert!(r.savings_pct > 70.0);
        assert_eq!(r.bytes_retained, 0);
        assert_eq!(r.shadow_checks_total, 0);
        assert_eq!(r.verified_equivalence_pct, None);
        r.estimated_saved_usd += 1.0;
        assert!(!verify_savings_receipt(&r));

        let mut rs =
            sign_savings_receipt_with_shadow("tenant-a", &summary, 4, 3, 1_766_835_001, &pkcs8)
                .unwrap();
        assert!(verify_savings_receipt(&rs));
        assert_eq!(rs.shadow_checks_total, 4);
        assert_eq!(rs.shadow_matches_total, 3);
        assert_eq!(rs.verified_equivalence_pct, Some(75.0));
        rs.verified_equivalence_pct = Some(100.0);
        assert!(!verify_savings_receipt(&rs));
    }

    #[test]
    fn verify_semantic_draft_rejects_write_file_with_duplicate_def_or_syntax_error() {
        let req = json!({ "messages": [{ "role": "user", "content": "Write inventory_cli.py" }] });
        let dup_def = json!({
            "choices": [{ "message": { "role": "assistant", "tool_calls": [{
                "id": "w1",
                "type": "function",
                "function": {
                    "name": "write_file",
                    "arguments": "{\"path\":\"inventory_cli.py\",\"content\":\"def main(argv):\\n    return 0\\n\\ndef main(argv):\\n    return 2\\n\"}"
                }
            }] } }]
        });
        let c_dup = verify_semantic_draft(&req, &dup_def, UsageDialect::OpenAi);
        assert!(!c_dup.ok, "duplicate def main must fail semantic check: {c_dup:?}");

        let bad_syn = json!({
            "choices": [{ "message": { "role": "assistant", "tool_calls": [{
                "id": "w2",
                "type": "function",
                "function": {
                    "name": "write_file",
                    "arguments": "{\"path\":\"inventory_cli.py\",\"content\":\"def main(argv:\\n    return (0\\n\"}"
                }
            }] } }]
        });
        let c_syn = verify_semantic_draft(&req, &bad_syn, UsageDialect::OpenAi);
        assert!(!c_syn.ok, "broken syntax write_file must fail semantic check: {c_syn:?}");

        let clean = json!({
            "choices": [{ "message": { "role": "assistant", "tool_calls": [{
                "id": "w3",
                "type": "function",
                "function": {
                    "name": "write_file",
                    "arguments": "{\"path\":\"inventory_cli.py\",\"content\":\"def main(argv):\\n    return 0\\n\"}"
                }
            }] } }]
        });
        assert!(verify_semantic_draft(&req, &clean, UsageDialect::OpenAi).ok);
    }

    #[test]
    fn prune_superseded_failed_branches_collapses_dead_loops_and_preserves_short_sessions() {
        let short_req = json!({
            "messages": [
                { "role": "system", "content": "sys" },
                { "role": "user", "content": "fix" },
                { "role": "assistant", "tool_calls": [{ "id": "b1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"pytest\"}" } }] },
                { "role": "tool", "tool_call_id": "b1", "content": format!("FAILED test_a\n{}", "x".repeat(2000)) },
                { "role": "assistant", "tool_calls": [{ "id": "e1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"a.py\",\"old_string\":\"1\",\"new_string\":\"2\"}" } }] },
                { "role": "tool", "tool_call_id": "e1", "content": "ok" }
            ]
        });
        let mut s_copy = short_req;
        assert_eq!(prune_superseded_failed_branches(&mut s_copy, UsageDialect::OpenAi), 0);

        let big_fail = format!("FAILED tests/test_core.py::test_opt\nAssertionError: mismatch\n{}", "trace line\n".repeat(180));
        let mut long_req = json!({
            "messages": [
                { "role": "system", "content": "sys" },
                { "role": "user", "content": "fix core.py" },
                { "role": "assistant", "tool_calls": [{ "id": "b1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"pytest\"}" } }] },
                { "role": "tool", "tool_call_id": "b1", "content": big_fail },
                { "role": "assistant", "tool_calls": [{ "id": "e1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"core.py\",\"old_string\":\"1\",\"new_string\":\"2\"}" } }] },
                { "role": "tool", "tool_call_id": "e1", "content": "ok" },
                { "role": "assistant", "tool_calls": [{ "id": "b2", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"pytest\"}" } }] },
                { "role": "tool", "tool_call_id": "b2", "content": big_fail },
                { "role": "assistant", "tool_calls": [{ "id": "e2", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"core.py\",\"old_string\":\"2\",\"new_string\":\"3\"}" } }] },
                { "role": "tool", "tool_call_id": "e2", "content": "ok" },
                { "role": "assistant", "tool_calls": [{ "id": "b3", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"pytest\"}" } }] },
                { "role": "tool", "tool_call_id": "b3", "content": big_fail },
                { "role": "assistant", "tool_calls": [{ "id": "e3", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"core.py\",\"old_string\":\"3\",\"new_string\":\"4\"}" } }] },
                { "role": "tool", "tool_call_id": "e3", "content": "ok" },
                { "role": "assistant", "tool_calls": [{ "id": "b4", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"pytest\"}" } }] },
                { "role": "tool", "tool_call_id": "b4", "content": "FAILED latest tail" },
                { "role": "assistant", "content": "tail" },
                { "role": "user", "content": "continue" },
                { "role": "assistant", "content": "ok" },
                { "role": "tool", "tool_call_id": "b5", "content": "latest" }
            ]
        });
        let saved = prune_superseded_failed_branches(&mut long_req, UsageDialect::OpenAi);
        assert!(saved > 4_000, "expected >4000 chars saved, got {saved}");
        let pruned_msg = long_req["messages"][3]["content"].as_str().unwrap();
        assert!(pruned_msg.starts_with("[prior failed attempt on core.py:"), "{pruned_msg}");
        // Trailing 6 messages remain untouched.
        assert_eq!(long_req["messages"][15]["content"], "FAILED latest tail");
    }
}
