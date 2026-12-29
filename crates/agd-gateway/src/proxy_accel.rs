//! Pack A & B volatile-RAM acceleration primitives for `agd-gateway`:
//! - Lossless MCP cross-tool JSON-Schema minification & repeated-clause factoring
//! - Stateless repeat-loop / thrashing circuit breaker (forward-only postfix, 0 prefix breaks)
//! - Zero-token native tool-call synthesis for unambiguous compiler typo diagnostics (`tools` present)
//! - Non-streaming & streaming buffered tool-call JSON auto-repair + fast→standard cascade

use std::collections::{BTreeMap, HashMap, HashSet};

use aessence::code_epistemology::{
    repair_json_tool_args, verify_completion_against_context, verify_completion_syntax,
};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::openai_proxy::{
    ProxyError, SseUsageScanner, UpstreamOpenAiConfig, UsageDialect, compute_prompt_cache_key,
    post_upstream_sse_stream,
};

const MAX_SSE_PROBE_BYTES: usize = 262_144;
const SSE_TEXT_FLUSH_THRESHOLD: usize = 512;

/// Native zero-token synthesized edit tool call ready to emit in JSON or SSE.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SynthesizedToolCall {
    pub tool_name: String,
    pub call_id: String,
    pub arguments: Value,
    pub family: &'static str,
}

fn strip_redundant_schema_meta(v: &mut Value, parent_key: Option<&str>) -> usize {
    let mut saved = 0usize;
    match v {
        Value::Object(map) => {
            if let Some(val) = map.remove("$schema") {
                saved = saved.saturating_add(val.to_string().len() + 10);
            }
            if let Some(examples) = map.get("examples")
                && examples.to_string().len() > 120
                && let Some(removed) = map.remove("examples")
            {
                saved = saved.saturating_add(removed.to_string().len() + 12);
            }
            if let (Some(pk), Some(Value::String(title))) = (parent_key, map.get("title")) {
                let norm_pk = pk.to_ascii_lowercase().replace('_', "");
                let norm_t = title.to_ascii_lowercase().replace([' ', '_'], "");
                if norm_pk == norm_t {
                    saved = saved.saturating_add(title.len() + 10);
                    map.remove("title");
                }
            }
            let keys: Vec<String> = map.keys().cloned().collect();
            for k in keys {
                if let Some(child) = map.get_mut(&k) {
                    saved = saved.saturating_add(strip_redundant_schema_meta(child, Some(&k)));
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                saved = saved.saturating_add(strip_redundant_schema_meta(item, None));
            }
        }
        _ => {}
    }
    saved
}

fn extract_tool_description_mut(tool: &mut Value) -> Option<&mut String> {
    let has_fn_desc = tool
        .pointer("/function/description")
        .and_then(Value::as_str)
        .is_some();
    if has_fn_desc {
        match tool.pointer_mut("/function/description") {
            Some(Value::String(s)) => Some(s),
            _ => None,
        }
    } else {
        match tool.get_mut("description") {
            Some(Value::String(s)) => Some(s),
            _ => None,
        }
    }
}

fn split_clauses(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for (idx, ch) in text.char_indices() {
        if ch == '\n' || ch == '.' {
            let end = idx + ch.len_utf8();
            let seg = text[start..end].trim();
            if !seg.is_empty() {
                out.push(seg);
            }
            start = end;
        }
    }
    let tail = text[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

/// Strip redundant JSON-Schema metadata (`$schema`, long `examples`, redundant `title`) and,
/// when `tools.len() >= 4`, hoist identical repeated description clauses (`>= 60` chars,
/// appearing in `>= 3` tools) by keeping the first occurrence verbatim and replacing later
/// occurrences with `[See shared rule #N]`.
pub fn factor_mcp_tool_schemas(req_json: &mut Value) -> usize {
    let Some(tools) = req_json.get_mut("tools").and_then(Value::as_array_mut) else {
        return 0;
    };
    let mut saved = 0usize;
    for tool in tools.iter_mut() {
        saved = saved.saturating_add(strip_redundant_schema_meta(tool, None));
    }
    if tools.len() < 4 {
        return saved;
    }

    // Count distinct tools containing each long clause.
    let mut clause_counts: HashMap<String, usize> = HashMap::new();
    for tool in tools.iter() {
        let desc = tool
            .pointer("/function/description")
            .and_then(Value::as_str)
            .or_else(|| tool.get("description").and_then(Value::as_str))
            .unwrap_or("");
        let mut seen_in_tool: HashSet<String> = HashSet::new();
        for clause in split_clauses(desc) {
            if clause.len() >= 60 {
                seen_in_tool.insert(clause.to_string());
            }
        }
        for c in seen_in_tool {
            *clause_counts.entry(c).or_insert(0) += 1;
        }
    }

    let mut shared_rules: BTreeMap<String, usize> = BTreeMap::new();
    let mut sorted_clauses: Vec<(String, usize)> = clause_counts
        .into_iter()
        .filter(|(_, count)| *count >= 3)
        .collect();
    sorted_clauses.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));

    for (idx, (clause, _)) in sorted_clauses.into_iter().enumerate() {
        shared_rules.insert(clause, idx + 1);
    }
    if shared_rules.is_empty() {
        return saved;
    }

    let mut kept_first: HashSet<usize> = HashSet::new();
    for tool in tools.iter_mut() {
        let Some(desc) = extract_tool_description_mut(tool) else {
            continue;
        };
        let orig_len = desc.len();
        let mut updated = desc.clone();
        for (clause, rule_id) in &shared_rules {
            if !updated.contains(clause.as_str()) {
                continue;
            }
            if kept_first.insert(*rule_id) {
                continue;
            }
            let marker = format!("[See shared rule #{rule_id}]");
            if marker.len() < clause.len() {
                updated = updated.replace(clause.as_str(), &marker);
            }
        }
        if updated.len() < orig_len {
            saved = saved.saturating_add(orig_len - updated.len());
            *desc = updated;
        }
    }

    saved
}

fn text_has_error(text: &str) -> bool {
    const PATS: &[&str] = &[
        "error",
        "ERROR",
        "FAILED",
        "Traceback",
        "panic",
        "TypeError",
        "SyntaxError",
        "NameError",
        "TS",
    ];
    PATS.iter().any(|p| text.contains(p))
}

fn error_fingerprint(text: &str) -> Option<[u8; 32]> {
    let err_line = text.lines().find(|l| {
        let t = l.trim();
        t.contains("error[")
            || t.contains("error:")
            || t.contains("error TS")
            || t.contains("FAILED")
            || t.contains("NameError")
            || t.contains("TypeError")
            || t.contains("AssertionError")
    })?;
    let mut h = blake3::Hasher::new();
    h.update(err_line.trim().as_bytes());
    Some(*h.finalize().as_bytes())
}

fn extract_openai_call_hashes(msg: &Value) -> Vec<[u8; 32]> {
    let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for tc in tcs {
        let name = tc.pointer("/function/name").and_then(Value::as_str).unwrap_or("");
        let args = tc
            .pointer("/function/arguments")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !name.is_empty() {
            let mut h = blake3::Hasher::new();
            h.update(name.as_bytes());
            h.update(b"\0");
            h.update(args.trim().as_bytes());
            out.push(*h.finalize().as_bytes());
        }
    }
    out
}

fn has_two_cycle_oscillation(seq: &[[u8; 32]]) -> bool {
    let n = seq.len();
    n >= 3 && seq[n - 3] == seq[n - 1] && seq[n - 3] != seq[n - 2]
}

/// Statelessly detect repeated identical failing tool calls, identical error fingerprints,
/// or 2-cycle spin-glass oscillation (`A -> B -> A`) across the incoming conversation history.
/// When triggered, appends a 1-line **forward-only** postfix hint to the final tool output
/// (`0` KV-cache prefix breaks) and returns `true`.
pub fn detect_and_break_repeat_loop(req_json: &mut Value, dialect: UsageDialect) -> bool {
    const HINT: &str =
        "\n[Loop detected: identical failing tool call repeated; change strategy before retrying (if edit_file failed to match, call write_file with the full updated file).]";
    const OSC_HINT: &str =
        "\n<conflict_oscillation>Oscillating between two conflicting states (A -> B -> A); address both constraints jointly before editing.</conflict_oscillation>";

    match dialect {
        UsageDialect::OpenAi => {
            let Some(msgs) = req_json.get_mut("messages").and_then(Value::as_array_mut) else {
                return false;
            };
            let start = msgs.len().saturating_sub(8);
            let mut call_counts: HashMap<[u8; 32], usize> = HashMap::new();
            let mut call_seq: Vec<[u8; 32]> = Vec::new();
            let mut saw_error = false;
            let mut err_fps: Vec<[u8; 32]> = Vec::new();
            let mut last_tool_idx: Option<usize> = None;

            for (i, m) in msgs.iter().enumerate().skip(start) {
                let role = m.get("role").and_then(Value::as_str).unwrap_or("");
                if role == "assistant" {
                    for h in extract_openai_call_hashes(m) {
                        *call_counts.entry(h).or_insert(0) += 1;
                        call_seq.push(h);
                    }
                } else if role == "tool" {
                    last_tool_idx = Some(i);
                    let txt = m.get("content").and_then(Value::as_str).unwrap_or("");
                    if text_has_error(txt) {
                        saw_error = true;
                    }
                    if let Some(fp) = error_fingerprint(txt) {
                        err_fps.push(fp);
                    }
                }
            }
            let dup_call = saw_error && call_counts.values().any(|&c| c >= 2);
            let dup_err = err_fps.len() >= 3
                && err_fps[err_fps.len() - 3..]
                    .windows(2)
                    .all(|w| w[0] == w[1]);
            let oscillated =
                has_two_cycle_oscillation(&err_fps) || (saw_error && has_two_cycle_oscillation(&call_seq));
            if (dup_call || dup_err)
                && let Some(idx) = last_tool_idx
                && let Some(Value::String(s)) = msgs[idx].get_mut("content")
            {
                if !s.contains("[Loop detected:") {
                    s.push_str(HINT);
                }
                return true;
            }
            if oscillated
                && let Some(idx) = last_tool_idx
                && let Some(Value::String(s)) = msgs[idx].get_mut("content")
            {
                if !s.contains("<conflict_oscillation>") {
                    s.push_str(OSC_HINT);
                }
                return true;
            }
            false
        }
        UsageDialect::Anthropic => {
            let Some(msgs) = req_json.get_mut("messages").and_then(Value::as_array_mut) else {
                return false;
            };
            let start = msgs.len().saturating_sub(8);
            let mut call_counts: HashMap<[u8; 32], usize> = HashMap::new();
            let mut call_seq: Vec<[u8; 32]> = Vec::new();
            let mut saw_error = false;
            let mut err_fps: Vec<[u8; 32]> = Vec::new();
            let mut last_tool_pos: Option<(usize, usize)> = None;

            for (mi, m) in msgs.iter().enumerate().skip(start) {
                if let Some(blocks) = m.get("content").and_then(Value::as_array) {
                    for (bi, b) in blocks.iter().enumerate() {
                        match b.get("type").and_then(Value::as_str) {
                            Some("tool_use") => {
                                let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                                let inp = b.get("input").map(Value::to_string).unwrap_or_default();
                                if !name.is_empty() {
                                    let mut h = blake3::Hasher::new();
                                    h.update(name.as_bytes());
                                    h.update(b"\0");
                                    h.update(inp.as_bytes());
                                    let d = *h.finalize().as_bytes();
                                    *call_counts.entry(d).or_insert(0) += 1;
                                    call_seq.push(d);
                                }
                            }
                            Some("tool_result") => {
                                last_tool_pos = Some((mi, bi));
                                let txt = b.get("content").and_then(Value::as_str).unwrap_or("");
                                if text_has_error(txt) {
                                    saw_error = true;
                                }
                                if let Some(fp) = error_fingerprint(txt) {
                                    err_fps.push(fp);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            let dup_call = saw_error && call_counts.values().any(|&c| c >= 2);
            let dup_err = err_fps.len() >= 3
                && err_fps[err_fps.len() - 3..]
                    .windows(2)
                    .all(|w| w[0] == w[1]);
            let oscillated =
                has_two_cycle_oscillation(&err_fps) || (saw_error && has_two_cycle_oscillation(&call_seq));
            if (dup_call || dup_err)
                && let Some((mi, bi)) = last_tool_pos
                && let Some(Value::Array(blocks)) = msgs[mi].get_mut("content")
                && let Some(Value::String(s)) = blocks[bi].get_mut("content")
            {
                if !s.contains("[Loop detected:") {
                    s.push_str(HINT);
                }
                return true;
            }
            if oscillated
                && let Some((mi, bi)) = last_tool_pos
                && let Some(Value::Array(blocks)) = msgs[mi].get_mut("content")
                && let Some(Value::String(s)) = blocks[bi].get_mut("content")
            {
                if !s.contains("<conflict_oscillation>") {
                    s.push_str(OSC_HINT);
                }
                return true;
            }
            false
        }
        UsageDialect::OpenAiResponses => {
            let Some(items) = req_json.get_mut("input").and_then(Value::as_array_mut) else {
                return false;
            };
            let start = items.len().saturating_sub(8);
            let mut call_counts: HashMap<[u8; 32], usize> = HashMap::new();
            let mut call_seq: Vec<[u8; 32]> = Vec::new();
            let mut saw_error = false;
            let mut err_fps: Vec<[u8; 32]> = Vec::new();
            let mut last_out_idx: Option<usize> = None;

            for (i, item) in items.iter().enumerate().skip(start) {
                match item.get("type").and_then(Value::as_str) {
                    Some("function_call") => {
                        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                        let args = item.get("arguments").and_then(Value::as_str).unwrap_or("");
                        if !name.is_empty() {
                            let mut h = blake3::Hasher::new();
                            h.update(name.as_bytes());
                            h.update(b"\0");
                            h.update(args.trim().as_bytes());
                            let d = *h.finalize().as_bytes();
                            *call_counts.entry(d).or_insert(0) += 1;
                            call_seq.push(d);
                        }
                    }
                    Some("function_call_output") => {
                        last_out_idx = Some(i);
                        let txt = item.get("output").and_then(Value::as_str).unwrap_or("");
                        if text_has_error(txt) {
                            saw_error = true;
                        }
                        if let Some(fp) = error_fingerprint(txt) {
                            err_fps.push(fp);
                        }
                    }
                    _ => {}
                }
            }
            let dup_call = saw_error && call_counts.values().any(|&c| c >= 2);
            let dup_err = err_fps.len() >= 3
                && err_fps[err_fps.len() - 3..]
                    .windows(2)
                    .all(|w| w[0] == w[1]);
            let oscillated =
                has_two_cycle_oscillation(&err_fps) || (saw_error && has_two_cycle_oscillation(&call_seq));
            if (dup_call || dup_err)
                && let Some(idx) = last_out_idx
                && let Some(Value::String(s)) = items[idx].get_mut("output")
            {
                if !s.contains("[Loop detected:") {
                    s.push_str(HINT);
                }
                return true;
            }
            if oscillated
                && let Some(idx) = last_out_idx
                && let Some(Value::String(s)) = items[idx].get_mut("output")
            {
                if !s.contains("<conflict_oscillation>") {
                    s.push_str(OSC_HINT);
                }
                return true;
            }
            false
        }
    }
}

fn collect_declared_tool_names(req_json: &Value) -> HashSet<String> {
    let mut set = HashSet::new();
    let Some(tools) = req_json.get("tools").and_then(Value::as_array) else {
        return set;
    };
    for t in tools {
        if let Some(name) = t
            .pointer("/function/name")
            .and_then(Value::as_str)
            .or_else(|| t.get("name").and_then(Value::as_str))
        {
            set.insert(name.to_string());
        }
    }
    set
}

fn is_edit_or_write_tool_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "edit_file"
            | "write_file"
            | "apply_patch"
            | "str_replace_editor"
            | "edit"
            | "write"
            | "replace"
            | "replace_in_file"
    )
}

fn collect_modified_paths_in_history(req_json: &Value, dialect: UsageDialect) -> HashSet<String> {
    let mut set = HashSet::new();
    let items = match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array),
        _ => req_json.get("messages").and_then(Value::as_array),
    };
    let Some(items) = items else {
        return set;
    };
    let insert_path = |set: &mut HashSet<String>, v: &Value| {
        if let Some(p) = ["path", "file_path", "filename"]
            .into_iter()
            .find_map(|k| v.get(k).and_then(Value::as_str))
        {
            let norm = p.trim().trim_start_matches("./");
            if !norm.is_empty() {
                set.insert(norm.to_string());
            }
        }
    };
    for m in items {
        if let Some(tcs) = m.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                let name = tc
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if is_edit_or_write_tool_name(name)
                    && let Some(raw) = tc.pointer("/function/arguments").and_then(Value::as_str)
                    && let Ok(v) = serde_json::from_str::<Value>(raw)
                {
                    insert_path(&mut set, &v);
                }
            }
        }
        if let Some(blocks) = m.get("content").and_then(Value::as_array) {
            for b in blocks {
                if b.get("type").and_then(Value::as_str) == Some("tool_use")
                    && is_edit_or_write_tool_name(b.get("name").and_then(Value::as_str).unwrap_or(""))
                    && let Some(inp) = b.get("input")
                {
                    insert_path(&mut set, inp);
                }
            }
        }
        if m.get("type").and_then(Value::as_str) == Some("function_call")
            && is_edit_or_write_tool_name(m.get("name").and_then(Value::as_str).unwrap_or(""))
            && let Some(raw) = m.get("arguments").and_then(Value::as_str)
            && let Ok(v) = serde_json::from_str::<Value>(raw)
        {
            insert_path(&mut set, &v);
        }
    }
    set
}

fn collect_prior_tool_corpus(req_json: &Value, dialect: UsageDialect) -> String {
    let mut out = String::new();
    let items = match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array),
        _ => req_json.get("messages").and_then(Value::as_array),
    };
    let Some(items) = items else {
        return out;
    };
    let append_written_text = |out: &mut String, v: &Value| {
        for k in ["new_string", "new_str", "new_text", "replacement", "content"] {
            if let Some(s) = v.get(k).and_then(Value::as_str) {
                out.push_str(s);
                out.push('\n');
            }
        }
    };
    for m in items {
        if let Some(s) = m.get("content").and_then(Value::as_str) {
            out.push_str(s);
            out.push('\n');
        } else if let Some(blocks) = m.get("content").and_then(Value::as_array) {
            for b in blocks {
                if let Some(s) = b.get("content").and_then(Value::as_str) {
                    out.push_str(s);
                    out.push('\n');
                }
                if let Some(s) = b.get("text").and_then(Value::as_str) {
                    out.push_str(s);
                    out.push('\n');
                }
                if b.get("type").and_then(Value::as_str) == Some("tool_use")
                    && is_edit_or_write_tool_name(b.get("name").and_then(Value::as_str).unwrap_or(""))
                    && let Some(inp) = b.get("input")
                {
                    append_written_text(&mut out, inp);
                }
            }
        }
        if let Some(s) = m.get("output").and_then(Value::as_str) {
            out.push_str(s);
            out.push('\n');
        }
        if let Some(tcs) = m.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                let name = tc
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if is_edit_or_write_tool_name(name)
                    && let Some(raw) = tc.pointer("/function/arguments").and_then(Value::as_str)
                    && let Ok(v) = serde_json::from_str::<Value>(raw)
                {
                    append_written_text(&mut out, &v);
                }
            }
        }
        if m.get("type").and_then(Value::as_str) == Some("function_call")
            && is_edit_or_write_tool_name(m.get("name").and_then(Value::as_str).unwrap_or(""))
            && let Some(raw) = m.get("arguments").and_then(Value::as_str)
            && let Ok(v) = serde_json::from_str::<Value>(raw)
        {
            append_written_text(&mut out, &v);
        }
    }
    out
}

fn verify_tool_call_args_against_request(
    tool_name: &str,
    args_str: &str,
    declared_tools: &HashSet<String>,
    corpus: &str,
    modified_paths: &HashSet<String>,
) -> bool {
    if !declared_tools.is_empty() && !declared_tools.contains(tool_name) {
        return false;
    }
    let Ok(parsed) = serde_json::from_str::<Value>(args_str) else {
        return false;
    };
    if let Some(obj) = parsed.as_object() {
        let target_norm = ["path", "file_path", "filename"]
            .into_iter()
            .find_map(|k| obj.get(k).and_then(Value::as_str))
            .map(|p| p.trim().trim_start_matches("./"));
        let is_previously_modified = target_norm.is_some_and(|tp| {
            let base = tp.rsplit('/').next().unwrap_or(tp);
            modified_paths.iter().any(|mp| {
                mp == tp || mp.ends_with(&format!("/{tp}")) || tp.ends_with(&format!("/{mp}")) || mp.rsplit('/').next().unwrap_or(mp) == base
            })
        });
        for key in ["old_string", "old_str", "old_text"] {
            if let Some(Value::String(old)) = obj.get(key)
                && old.len() >= 8
                && !corpus.is_empty()
                && !corpus.contains(old.as_str())
                && !is_previously_modified
            {
                return false;
            }
        }
    }
    true
}

/// Repair malformed tool-call JSON arguments in-place on a non-streaming response and check
/// whether any tool call fails schema/grounding verification.
/// Returns `(repairs_applied, all_valid)`.
pub fn repair_nonstream_tool_calls(
    req_json: &Value,
    resp_json: &mut Value,
    dialect: UsageDialect,
) -> (usize, bool) {
    let declared = collect_declared_tool_names(req_json);
    let corpus = collect_prior_tool_corpus(req_json, dialect);
    let modified_paths = collect_modified_paths_in_history(req_json, dialect);
    let mut repairs = 0usize;
    let mut all_valid = true;

    match dialect {
        UsageDialect::OpenAi => {
            let Some(tcs) = resp_json
                .pointer_mut("/choices/0/message/tool_calls")
                .and_then(Value::as_array_mut)
            else {
                return (0, true);
            };
            for tc in tcs.iter_mut() {
                let name = tc
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if let Some(Value::String(args)) = tc.pointer_mut("/function/arguments") {
                    if serde_json::from_str::<Value>(args).is_err() {
                        if let Some(repaired) = repair_json_tool_args(args) {
                            *args = repaired;
                            repairs += 1;
                        } else {
                            all_valid = false;
                        }
                    }
                    if !verify_tool_call_args_against_request(
                        &name,
                        args,
                        &declared,
                        &corpus,
                        &modified_paths,
                    ) {
                        all_valid = false;
                    }
                } else {
                    all_valid = false;
                }
            }
            (repairs, all_valid)
        }
        UsageDialect::OpenAiResponses => {
            let Some(items) = resp_json.get_mut("output").and_then(Value::as_array_mut) else {
                return (0, true);
            };
            for item in items.iter_mut() {
                if item.get("type").and_then(Value::as_str) != Some("function_call") {
                    continue;
                }
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if let Some(Value::String(args)) = item.get_mut("arguments") {
                    if serde_json::from_str::<Value>(args).is_err() {
                        if let Some(repaired) = repair_json_tool_args(args) {
                            *args = repaired;
                            repairs += 1;
                        } else {
                            all_valid = false;
                        }
                    }
                    if !verify_tool_call_args_against_request(
                        &name,
                        args,
                        &declared,
                        &corpus,
                        &modified_paths,
                    ) {
                        all_valid = false;
                    }
                } else {
                    all_valid = false;
                }
            }
            (repairs, all_valid)
        }
        UsageDialect::Anthropic => (0, true),
    }
}

#[derive(Default)]
struct SseToolAccum {
    id: String,
    name: String,
    arguments: String,
}

fn build_repaired_tool_call_sse(
    id: &str,
    model: &str,
    calls: &[SseToolAccum],
    finish_reason: &str,
    usage: Option<&Value>,
) -> Zeroizing<Vec<u8>> {
    build_repaired_tool_call_sse_extra(id, model, calls, finish_reason, usage, None)
}

fn build_repaired_tool_call_sse_extra(
    id: &str,
    model: &str,
    calls: &[SseToolAccum],
    finish_reason: &str,
    usage: Option<&Value>,
    split_usage: Option<&Value>,
) -> Zeroizing<Vec<u8>> {
    let mut out = String::new();
    for (idx, tc) in calls.iter().enumerate() {
        let chunk = json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": 0,
            "model": model,
            "choices": [{
                "index": 0,
                "delta": {
                    "role": if idx == 0 { Value::String("assistant".to_string()) } else { Value::Null },
                    "tool_calls": [{
                        "index": idx,
                        "id": if tc.id.is_empty() { format!("call_r_{idx}") } else { tc.id.clone() },
                        "type": "function",
                        "function": {
                            "name": tc.name,
                            "arguments": tc.arguments
                        }
                    }]
                },
                "finish_reason": null
            }]
        });
        out.push_str(&format!("data: {chunk}\n\n"));
    }
    let done = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": 0,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": finish_reason
        }]
    });
    out.push_str(&format!("data: {done}\n\n"));
    if let Some(u) = usage {
        let mut usage_chunk = json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": 0,
            "model": model,
            "choices": [],
            "usage": u
        });
        if let Some(su) = split_usage {
            usage_chunk["agd_split_usage"] = su.clone();
        }
        out.push_str(&format!("data: {usage_chunk}\n\n"));
    }
    out.push_str("data: [DONE]\n\n");
    Zeroizing::new(out.into_bytes())
}

/// Emit an OpenAI Chat SSE stream for already-assembled JSON `tool_calls` with honest
/// optional `usage` and `agd_split_usage` metadata.
pub(crate) fn build_json_tool_calls_sse_with_split(
    id: &str,
    model: &str,
    tool_calls: &[Value],
    finish_reason: &str,
    usage: Option<&Value>,
    split_usage: Option<&Value>,
) -> Zeroizing<Vec<u8>> {
    let acc: Vec<SseToolAccum> = tool_calls
        .iter()
        .map(|tc| SseToolAccum {
            id: tc.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
            name: tc
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            arguments: tc
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}")
                .to_string(),
        })
        .collect();
    build_repaired_tool_call_sse_extra(id, model, &acc, finish_reason, usage, split_usage)
}

/// Streaming buffered tool-call speculative cascade + in-flight JSON auto-repair for OpenAI
/// `/v1/chat/completions` when `tier_route == "fast"`.
/// Returns `(status, content_type, rx, selected_model, route, escalated)`.
#[allow(clippy::too_many_arguments)]
pub async fn maybe_cascade_or_repair_openai_sse(
    endpoint_url: &str,
    cfg: &UpstreamOpenAiConfig,
    tenant_id: String,
    usage_ledger: Option<std::sync::Arc<crate::openai_proxy::ZdrMeterLedger>>,
    req_json: &Value,
    selected_model: String,
    fast_rx: tokio::sync::mpsc::Receiver<Zeroizing<Vec<u8>>>,
    fast_status: u16,
    fast_ct: String,
) -> Result<
    (
        u16,
        String,
        tokio::sync::mpsc::Receiver<Zeroizing<Vec<u8>>>,
        String,
        String,
        bool,
    ),
    ProxyError,
> {
    maybe_cascade_or_transform_openai_sse(
        endpoint_url,
        cfg,
        tenant_id,
        usage_ledger,
        req_json,
        req_json,
        selected_model,
        fast_rx,
        fast_status,
        fast_ct,
        crate::api_limits_v2::SseTransformFlags::default(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
fn transform_openai_calls(
    req_json: &Value,
    stream_id: &str,
    model: &str,
    calls: &mut Vec<SseToolAccum>,
    flags: crate::api_limits_v2::SseTransformFlags,
    declared: &HashSet<String>,
    corpus: &str,
    modified_paths: &HashSet<String>,
) -> (bool, bool) {
    let mut synthetic = json!({
        "id": stream_id,
        "model": model,
        "choices": [{
            "message": {
                "role": "assistant",
                "tool_calls": calls.iter().enumerate().map(|(i, tc)| json!({
                    "id": if tc.id.is_empty() { format!("call_r_{i}") } else { tc.id.clone() },
                    "type": "function",
                    "function": {
                        "name": tc.name,
                        "arguments": tc.arguments
                    }
                })).collect::<Vec<_>>()
            }
        }]
    });
    let mut changed = 0usize;
    if flags.compact_out {
        changed += crate::api_limits::rehydrate_compact_edit_tool_calls(
            req_json,
            &mut synthetic,
            UsageDialect::OpenAi,
        );
    }
    let mut syntax_ok = !calls.is_empty();
    if let Some(tcs) = synthetic
        .pointer_mut("/choices/0/message/tool_calls")
        .and_then(Value::as_array_mut)
    {
        for tc in tcs.iter_mut() {
            let name = tc
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if let Some(Value::String(args)) = tc.pointer_mut("/function/arguments") {
                if serde_json::from_str::<Value>(args).is_err() {
                    if let Some(fixed) = repair_json_tool_args(args) {
                        *args = fixed;
                        changed += 1;
                    } else {
                        syntax_ok = false;
                    }
                }
            } else {
                syntax_ok = false;
            }
            if !declared.is_empty() && !declared.contains(&name) {
                syntax_ok = false;
            }
        }
    }
    if flags.compact_out && changed > 0 && !syntax_ok {
        changed += crate::api_limits::rehydrate_compact_edit_tool_calls(
            req_json,
            &mut synthetic,
            UsageDialect::OpenAi,
        );
        if let Some(tcs) = synthetic
            .pointer("/choices/0/message/tool_calls")
            .and_then(Value::as_array)
        {
            syntax_ok = !tcs.is_empty()
                && tcs.iter().all(|tc| {
                    let name = tc.pointer("/function/name").and_then(Value::as_str).unwrap_or("");
                    let args = tc.pointer("/function/arguments").and_then(Value::as_str).unwrap_or("");
                    (declared.is_empty() || declared.contains(name))
                        && serde_json::from_str::<Value>(args).is_ok()
                });
        }
    }
    // Repair indentation/target drift BEFORE corpus verification so snapped edits aren't falsely escalated.
    if syntax_ok && flags.repair_drift {
        changed += crate::api_limits_v5::repair_edit_target_drift(
            req_json,
            &mut synthetic,
            UsageDialect::OpenAi,
        );
    }
    // Verify after re-hydration & drift repair so `@L<start>-L<end>` and snapped edits pass cleanly.
    let mut all_valid = syntax_ok;
    if syntax_ok
        && let Some(tcs) = synthetic
            .pointer("/choices/0/message/tool_calls")
            .and_then(Value::as_array)
    {
        all_valid = !tcs.is_empty();
        for tc in tcs {
            let name = tc
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let args = tc
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !verify_tool_call_args_against_request(name, args, declared, corpus, modified_paths)
            {
                all_valid = false;
            }
        }
    }
    if all_valid {
        if flags.enable_parallel_read_batch {
            changed += crate::api_limits::maybe_batch_parallel_reads(
                req_json,
                &mut synthetic,
                UsageDialect::OpenAi,
            );
        }
        if flags.auto_propagate {
            changed += crate::api_limits_v2::propagate_symbol_rename_edits(
                req_json,
                &mut synthetic,
                UsageDialect::OpenAi,
            );
        }
        if flags.auto_verify {
            changed += crate::api_limits_v5::maybe_fuse_edit_and_verify(
                req_json,
                &mut synthetic,
                UsageDialect::OpenAi,
            );
        }
        if !crate::api_limits_v3::verify_semantic_draft(
            req_json,
            &synthetic,
            UsageDialect::OpenAi,
        )
        .ok
        {
            all_valid = false;
        }
    }
    if changed > 0
        && let Some(tcs) = synthetic
            .pointer("/choices/0/message/tool_calls")
            .and_then(Value::as_array)
    {
        *calls = tcs
            .iter()
            .map(|tc| SseToolAccum {
                id: tc
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                name: tc
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                arguments: tc
                    .pointer("/function/arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            })
            .collect();
    }
    (changed > 0, all_valid)
}

/// Streaming speculative cascade with **mid-stream early-abort** (hallucinated tool name
/// or degenerate repetition loop) and live SSE tool-call transforms (`@L` re-hydration,
/// JSON repair, parallel read-batching, multi-site rename propagation).
#[allow(clippy::too_many_arguments)]
pub async fn maybe_cascade_or_transform_openai_sse(
    endpoint_url: &str,
    cfg: &UpstreamOpenAiConfig,
    tenant_id: String,
    usage_ledger: Option<std::sync::Arc<crate::openai_proxy::ZdrMeterLedger>>,
    req_json: &Value,
    optimized_req_for_escalation: &Value,
    selected_model: String,
    fast_rx: tokio::sync::mpsc::Receiver<Zeroizing<Vec<u8>>>,
    fast_status: u16,
    fast_ct: String,
    flags: crate::api_limits_v2::SseTransformFlags,
) -> Result<
    (
        u16,
        String,
        tokio::sync::mpsc::Receiver<Zeroizing<Vec<u8>>>,
        String,
        String,
        bool,
    ),
    ProxyError,
> {
    if !(200..300).contains(&fast_status) {
        return Ok((
            fast_status,
            fast_ct,
            fast_rx,
            selected_model,
            "fast".to_string(),
            false,
        ));
    }

    let declared = collect_declared_tool_names(req_json);
    let corpus = collect_prior_tool_corpus(req_json, UsageDialect::OpenAi);
    let modified_paths = collect_modified_paths_in_history(req_json, UsageDialect::OpenAi);

    let mut rx = fast_rx;
    let mut buffered: Vec<Zeroizing<Vec<u8>>> = Vec::new();
    let mut raw_bytes: usize = 0;
    let mut sse_tail = String::new();
    let mut stream_id = String::from("chatcmpl-fast");
    let mut text_acc = String::new();
    let mut tool_acc: BTreeMap<usize, SseToolAccum> = BTreeMap::new();
    let mut finish_reason: Option<String> = None;
    let mut last_usage: Option<Value> = None;
    let mut saw_tool_call = false;
    let mut stream_ended = false;
    let mut early_abort = false;

    while let Some(chunk) = rx.recv().await {
        raw_bytes = raw_bytes.saturating_add(chunk.len());
        if let Ok(s) = std::str::from_utf8(&chunk) {
            sse_tail.push_str(s);
            while let Some(pos) = sse_tail.find('\n') {
                let line = sse_tail[..pos].trim_end_matches('\r').to_string();
                sse_tail.drain(..=pos);
                if let Some(rest) = line.strip_prefix("data:") {
                    let payload = rest.trim();
                    if payload == "[DONE]" {
                        stream_ended = true;
                        continue;
                    }
                    if let Ok(v) = serde_json::from_str::<Value>(payload) {
                        if let Some(id) = v.get("id").and_then(Value::as_str) {
                            stream_id = id.to_string();
                        }
                        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
                            last_usage = Some(u.clone());
                        }
                        if let Some(fr) = v
                            .pointer("/choices/0/finish_reason")
                            .and_then(Value::as_str)
                        {
                            finish_reason = Some(fr.to_string());
                        }
                        if let Some(c) = v
                            .pointer("/choices/0/delta/content")
                            .and_then(Value::as_str)
                        {
                            text_acc.push_str(c);
                        }
                        if let Some(tcs) = v
                            .pointer("/choices/0/delta/tool_calls")
                            .and_then(Value::as_array)
                        {
                            saw_tool_call = true;
                            for tc in tcs {
                                let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0)
                                    as usize;
                                let entry = tool_acc.entry(idx).or_default();
                                if let Some(id) = tc.get("id").and_then(Value::as_str) {
                                    entry.id = id.to_string();
                                }
                                if let Some(name) =
                                    tc.pointer("/function/name").and_then(Value::as_str)
                                {
                                    entry.name.push_str(name);
                                }
                                if let Some(args) =
                                    tc.pointer("/function/arguments").and_then(Value::as_str)
                                {
                                    entry.arguments.push_str(args);
                                    // Early-abort as soon as a hallucinated tool name is complete.
                                    if !entry.name.is_empty()
                                        && !declared.is_empty()
                                        && !declared.contains(&entry.name)
                                    {
                                        early_abort = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        buffered.push(chunk);

        if early_abort
            || (!saw_tool_call && crate::api_limits_v2::has_degenerate_repetition(&text_acc))
        {
            early_abort = true;
            break;
        }

        // Plain-text low-TTFT flush once past threshold with no tool calls.
        if !saw_tool_call && text_acc.len() >= SSE_TEXT_FLUSH_THRESHOLD {
            let (out_tx, out_rx) = tokio::sync::mpsc::channel(64);
            tokio::spawn(async move {
                for b in buffered {
                    if out_tx.send(b).await.is_err() {
                        return;
                    }
                }
                while let Some(c) = rx.recv().await {
                    if out_tx.send(c).await.is_err() {
                        return;
                    }
                }
            });
            return Ok((
                fast_status,
                fast_ct,
                out_rx,
                selected_model,
                "fast".to_string(),
                false,
            ));
        }

        if stream_ended || finish_reason.is_some() || raw_bytes >= MAX_SSE_PROBE_BYTES {
            break;
        }
    }

    let build_escalated_req = || {
        const SSA_LINE: &str = "\nIf uncertain or missing required context, output HALT_RESIDUAL(\"<short reason>\") instead of guessing.";
        const SSA_TRIM: &str = "If uncertain or missing required context, output HALT_RESIDUAL(\"<short reason>\") instead of guessing.";
        let mut escalated = optimized_req_for_escalation.clone();
        escalated["model"] = Value::String(cfg.default_model.clone());
        if let Some(msgs) = escalated.get_mut("messages").and_then(Value::as_array_mut) {
            for m in msgs.iter_mut() {
                if matches!(m.get("role").and_then(Value::as_str), Some("system" | "developer"))
                    && let Some(Value::String(s)) = m.get_mut("content")
                    && s.contains("HALT_RESIDUAL(")
                {
                    *s = s.replace(SSA_LINE, "").replace(SSA_TRIM, "");
                }
            }
        }
        if let Some(obj) = escalated.as_object_mut() {
            obj.remove("enable_thinking");
            obj.remove("chat_template_kwargs");
            if cfg.inject_prompt_cache_key {
                let key = compute_prompt_cache_key(&tenant_id, &Value::Object(obj.clone()));
                obj.insert("prompt_cache_key".to_string(), Value::String(key));
            }
        }
        escalated
    };

    if early_abort {
        // Close upstream fast socket immediately and replay on standard model.
        drop(rx);
        drop(buffered);
        let escalated = build_escalated_req();
        let scanner = SseUsageScanner::new(tenant_id, usage_ledger);
        let (st2, ct2, rx2) =
            post_upstream_sse_stream(endpoint_url, cfg.api_key.as_ref(), &escalated, scanner)
                .await?;
        let rx_wrapped = if flags.any() {
            wrap_openai_sse_tool_transform(
                req_json.clone(),
                cfg.default_model.clone(),
                rx2,
                flags,
            )
        } else {
            rx2
        };
        return Ok((
            st2,
            ct2,
            rx_wrapped,
            cfg.default_model.clone(),
            "standard".to_string(),
            true,
        ));
    }

    if saw_tool_call {
        let mut calls: Vec<SseToolAccum> = tool_acc.into_values().collect();
        let (repaired_any, all_valid) = transform_openai_calls(
            req_json,
            &stream_id,
            &selected_model,
            &mut calls,
            flags,
            &declared,
            &corpus,
            &modified_paths,
        );
        if all_valid {
            let (out_tx, out_rx) = tokio::sync::mpsc::channel(16);
            if repaired_any {
                if last_usage.is_none() && !stream_ended {
                    for _ in 0..4 {
                        match tokio::time::timeout(std::time::Duration::from_millis(150), rx.recv()).await {
                            Ok(Some(tc)) => {
                                if let Ok(s) = std::str::from_utf8(&tc) {
                                    sse_tail.push_str(s);
                                    while let Some(pos) = sse_tail.find('\n') {
                                        let line = sse_tail[..pos].trim_end_matches('\r').to_string();
                                        sse_tail.drain(..=pos);
                                        if let Some(rest) = line.strip_prefix("data:") {
                                            let p = rest.trim();
                                            if p == "[DONE]" {
                                                stream_ended = true;
                                            } else if let Ok(v) = serde_json::from_str::<Value>(p)
                                                && let Some(u) = v.get("usage").filter(|u| u.is_object())
                                            {
                                                last_usage = Some(u.clone());
                                            }
                                        }
                                    }
                                }
                                if last_usage.is_some() || stream_ended {
                                    break;
                                }
                            }
                            _ => break,
                        }
                    }
                }
                let fr = finish_reason.as_deref().unwrap_or("tool_calls");
                let rewritten = build_repaired_tool_call_sse(
                    &stream_id,
                    &selected_model,
                    &calls,
                    fr,
                    last_usage.as_ref(),
                );
                let _ = out_tx.send(rewritten).await;
            } else {
                tokio::spawn(async move {
                    for b in buffered {
                        if out_tx.send(b).await.is_err() {
                            return;
                        }
                    }
                    while let Some(c) = rx.recv().await {
                        if out_tx.send(c).await.is_err() {
                            return;
                        }
                    }
                });
            }
            return Ok((
                fast_status,
                fast_ct,
                out_rx,
                selected_model,
                "fast".to_string(),
                false,
            ));
        }
    } else if !text_acc.is_empty() && stream_ended {
        let ok = verify_completion_against_context(&text_acc, &[]).ok
            && finish_reason.as_deref() != Some("length");
        if ok {
            let (out_tx, out_rx) = tokio::sync::mpsc::channel(16);
            tokio::spawn(async move {
                for b in buffered {
                    if out_tx.send(b).await.is_err() {
                        return;
                    }
                }
            });
            return Ok((
                fast_status,
                fast_ct,
                out_rx,
                selected_model,
                "fast".to_string(),
                false,
            ));
        }
    } else {
        // Incomplete or empty probe; forward as-is rather than wasting a replay.
        let (out_tx, out_rx) = tokio::sync::mpsc::channel(64);
        tokio::spawn(async move {
            for b in buffered {
                if out_tx.send(b).await.is_err() {
                    return;
                }
            }
            while let Some(c) = rx.recv().await {
                if out_tx.send(c).await.is_err() {
                    return;
                }
            }
        });
        return Ok((
            fast_status,
            fast_ct,
            out_rx,
            selected_model,
            "fast".to_string(),
            false,
        ));
    }

    // Drop fast stream silently and replay on standard model.
    drop(rx);
    drop(buffered);
    let escalated = build_escalated_req();
    let scanner = SseUsageScanner::new(tenant_id, usage_ledger);
    let (st2, ct2, rx2) =
        post_upstream_sse_stream(endpoint_url, cfg.api_key.as_ref(), &escalated, scanner).await?;
    let rx_wrapped = if flags.any() {
        wrap_openai_sse_tool_transform(
            req_json.clone(),
            cfg.default_model.clone(),
            rx2,
            flags,
        )
    } else {
        rx2
    };
    Ok((
        st2,
        ct2,
        rx_wrapped,
        cfg.default_model.clone(),
        "standard".to_string(),
        true,
    ))
}

/// Zero-extra-TTFT OpenAI Chat SSE wrapper for non-cascade streams (`PureFast` / `standard`).
/// Plain-text chunks flush immediately; only `tool_calls` deltas are buffered for transforms.
pub fn wrap_openai_sse_tool_transform(
    req_json: Value,
    model: String,
    mut upstream_rx: tokio::sync::mpsc::Receiver<Zeroizing<Vec<u8>>>,
    flags: crate::api_limits_v2::SseTransformFlags,
) -> tokio::sync::mpsc::Receiver<Zeroizing<Vec<u8>>> {
    if !flags.any() {
        return upstream_rx;
    }
    let (out_tx, out_rx) = tokio::sync::mpsc::channel::<Zeroizing<Vec<u8>>>(64);
    let declared = collect_declared_tool_names(&req_json);
    let corpus = collect_prior_tool_corpus(&req_json, UsageDialect::OpenAi);
    let modified_paths = collect_modified_paths_in_history(&req_json, UsageDialect::OpenAi);

    tokio::spawn(async move {
        let mut buffering_tools = false;
        let mut buffered: Vec<Zeroizing<Vec<u8>>> = Vec::new();
        let mut tail = String::new();
        let mut stream_id = String::from("chatcmpl-agd");
        let mut tool_acc: BTreeMap<usize, SseToolAccum> = BTreeMap::new();
        let mut finish_reason: Option<String> = None;
        let mut last_usage: Option<Value> = None;

        while let Some(chunk) = upstream_rx.recv().await {
            if !buffering_tools {
                let text = String::from_utf8_lossy(&chunk);
                if text.contains("\"tool_calls\"") {
                    buffering_tools = true;
                } else {
                    if out_tx.send(chunk).await.is_err() {
                        return;
                    }
                    continue;
                }
            }
            if let Ok(s) = std::str::from_utf8(&chunk) {
                tail.push_str(s);
                while let Some(pos) = tail.find('\n') {
                    let line = tail[..pos].trim_end_matches('\r').to_string();
                    tail.drain(..=pos);
                    if let Some(rest) = line.strip_prefix("data:") {
                        let p = rest.trim();
                        if p == "[DONE]" {
                            continue;
                        }
                        if let Ok(v) = serde_json::from_str::<Value>(p) {
                            if let Some(id) = v.get("id").and_then(Value::as_str) {
                                stream_id = id.to_string();
                            }
                            if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
                                last_usage = Some(u.clone());
                            }
                            if let Some(fr) = v
                                .pointer("/choices/0/finish_reason")
                                .and_then(Value::as_str)
                            {
                                finish_reason = Some(fr.to_string());
                            }
                            if let Some(tcs) = v
                                .pointer("/choices/0/delta/tool_calls")
                                .and_then(Value::as_array)
                            {
                                for tc in tcs {
                                    let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0)
                                        as usize;
                                    let entry = tool_acc.entry(idx).or_default();
                                    if let Some(id) = tc.get("id").and_then(Value::as_str) {
                                        entry.id = id.to_string();
                                    }
                                    if let Some(name) =
                                        tc.pointer("/function/name").and_then(Value::as_str)
                                    {
                                        entry.name.push_str(name);
                                    }
                                    if let Some(args) =
                                        tc.pointer("/function/arguments").and_then(Value::as_str)
                                    {
                                        entry.arguments.push_str(args);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            buffered.push(chunk);
        }

        if !buffering_tools {
            return;
        }
        let mut calls: Vec<SseToolAccum> = tool_acc.into_values().collect();
        let (changed, all_valid) = transform_openai_calls(
            &req_json,
            &stream_id,
            &model,
            &mut calls,
            flags,
            &declared,
            &corpus,
            &modified_paths,
        );
        if changed && all_valid {
            let fr = finish_reason.as_deref().unwrap_or("tool_calls");
            let rewritten =
                build_repaired_tool_call_sse(&stream_id, &model, &calls, fr, last_usage.as_ref());
            let _ = out_tx.send(rewritten).await;
        } else {
            for b in buffered {
                if out_tx.send(b).await.is_err() {
                    break;
                }
            }
        }
    });

    out_rx
}

pub(crate) struct EditToolSpec {
    pub(crate) tool_name: String,
    pub(crate) path_key: String,
    pub(crate) old_key: String,
    pub(crate) new_key: String,
}

pub(crate) fn find_edit_tool_spec(req_json: &Value) -> Option<EditToolSpec> {
    let tools = req_json.get("tools").and_then(Value::as_array)?;
    for t in tools {
        let name = t
            .pointer("/function/name")
            .and_then(Value::as_str)
            .or_else(|| t.get("name").and_then(Value::as_str))?;
        let nl = name.to_ascii_lowercase();
        let is_edit_name = matches!(
            nl.as_str(),
            "edit" | "str_replace_editor" | "edit_file" | "replace_in_file" | "apply_edit"
        );
        let props = t
            .pointer("/function/parameters/properties")
            .or_else(|| t.pointer("/input_schema/properties"))
            .or_else(|| t.pointer("/parameters/properties"))
            .and_then(Value::as_object)?;
        let path_key = ["path", "file_path", "filename"]
            .into_iter()
            .find(|k| props.contains_key(*k));
        let old_key = ["old_string", "old_str", "old_text", "target"]
            .into_iter()
            .find(|k| props.contains_key(*k));
        let new_key = ["new_string", "new_str", "new_text", "replacement"]
            .into_iter()
            .find(|k| props.contains_key(*k));
        if let (Some(pk), Some(ok), Some(nk)) = (path_key, old_key, new_key)
            && (is_edit_name || props.contains_key("old_string") || props.contains_key("old_str"))
        {
            return Some(EditToolSpec {
                tool_name: name.to_string(),
                path_key: pk.to_string(),
                old_key: ok.to_string(),
                new_key: nk.to_string(),
            });
        }
    }
    None
}

struct CompilerTypoFix {
    path: String,
    line: usize,
    old_ident: String,
    new_ident: String,
    family: &'static str,
}

fn extract_between<'a>(s: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let i = s.find(start)? + start.len();
    let j = s[i..].find(end)?;
    Some(&s[i..i + j])
}

fn parse_compiler_typo_fix(diag: &str) -> Option<CompilerTypoFix> {
    // 1. Rust: error[E0425] / E0599 / E0412 / E0609 with `--> path:line:col` and `similar name exists: \`new\``
    if diag.contains("error[E0425]")
        || diag.contains("error[E0599]")
        || diag.contains("error[E0412]")
        || diag.contains("error[E0609]")
    {
        let old_ident = extract_between(diag, "cannot find value `", "`")
            .or_else(|| extract_between(diag, "cannot find function `", "`"))
            .or_else(|| extract_between(diag, "cannot find type `", "`"))
            .or_else(|| extract_between(diag, "cannot find struct `", "`"))
            .or_else(|| extract_between(diag, "cannot find macro `", "`"))
            .or_else(|| extract_between(diag, "no method named `", "`"))
            .or_else(|| extract_between(diag, "no field `", "`"))?
            .to_string();
        let new_ident = extract_between(diag, "similar name exists: `", "`")
            .or_else(|| extract_between(diag, "a function with a similar name exists: `", "`"))
            .or_else(|| extract_between(diag, "a type with a similar name exists: `", "`"))
            .or_else(|| extract_between(diag, "a struct with a similar name exists: `", "`"))
            .or_else(|| extract_between(diag, "a method with a similar name exists: `", "`"))
            .or_else(|| extract_between(diag, "a field with a similar name exists: `", "`"))?
            .to_string();
        let loc_line = diag.lines().find(|l| l.trim_start().starts_with("--> "))?;
        let loc = loc_line.trim_start().strip_prefix("--> ")?.trim();
        let mut parts = loc.split(':');
        let path = parts.next()?.trim().to_string();
        let line: usize = parts.next()?.trim().parse().ok()?;
        return Some(CompilerTypoFix {
            path,
            line,
            old_ident,
            new_ident,
            family: "rust_typo_tool_synth",
        });
    }

    // 2. Python: File "path", line N + NameError: name 'old' is not defined. Did you mean: 'new'?
    if diag.contains("NameError:") && diag.contains("Did you mean:") {
        let old_ident = extract_between(diag, "name '", "'")?.to_string();
        let new_ident = extract_between(diag, "Did you mean: '", "'")?.to_string();
        let file_line = diag.lines().rev().find(|l| l.contains("File \"") && l.contains(", line "))?;
        let path = extract_between(file_line, "File \"", "\"")?.to_string();
        let after_line = file_line.split(", line ").nth(1)?;
        let line_digits: String = after_line.chars().take_while(|c| c.is_ascii_digit()).collect();
        let line: usize = line_digits.parse().ok()?;
        return Some(CompilerTypoFix {
            path,
            line,
            old_ident,
            new_ident,
            family: "py_typo_tool_synth",
        });
    }

    // 3. TypeScript: path(line,col): error TS2552: Cannot find name 'old'. Did you mean 'new'?
    if diag.contains("error TS2552:") && diag.contains("Did you mean '") {
        let ts_line = diag.lines().find(|l| l.contains("error TS2552:"))?;
        let old_ident = extract_between(ts_line, "Cannot find name '", "'")?.to_string();
        let new_ident = extract_between(ts_line, "Did you mean '", "'")?.to_string();
        let (path, line) = if let Some((p, rest)) = ts_line.split_once('(') {
            let l_str = rest.split(',').next()?.trim();
            (p.trim().to_string(), l_str.parse::<usize>().ok()?)
        } else {
            let mut parts = ts_line.split(':');
            let p = parts.next()?.trim().to_string();
            let l = parts.next()?.trim().parse::<usize>().ok()?;
            (p, l)
        };
        return Some(CompilerTypoFix {
            path,
            line,
            old_ident,
            new_ident,
            family: "ts_typo_tool_synth",
        });
    }

    // 4. TypeScript TS2551 property typo: `path(line,col): error TS2551: Property 'old' does not exist ... Did you mean 'new'?`
    if diag.contains("error TS2551:") && diag.contains("Did you mean '") {
        let ts_line = diag.lines().find(|l| l.contains("error TS2551:"))?;
        let old_ident = extract_between(ts_line, "Property '", "'")?.to_string();
        let new_ident = extract_between(ts_line, "Did you mean '", "'")?.to_string();
        let (path, line) = if let Some((p, rest)) = ts_line.split_once('(') {
            let l_str = rest.split(',').next()?.trim();
            (p.trim().to_string(), l_str.parse::<usize>().ok()?)
        } else {
            let mut parts = ts_line.split(':');
            let p = parts.next()?.trim().to_string();
            let l = parts.next()?.trim().parse::<usize>().ok()?;
            (p, l)
        };
        return Some(CompilerTypoFix {
            path,
            line,
            old_ident,
            new_ident,
            family: "ts_prop_typo_synth",
        });
    }

    // 5. Python AttributeError typo: `AttributeError: '...' object has no attribute 'old'. Did you mean: 'new'?`
    if diag.contains("AttributeError:") && diag.contains("Did you mean:") {
        let old_ident = extract_between(diag, "has no attribute '", "'")?.to_string();
        let new_ident = extract_between(diag, "Did you mean: '", "'")?.to_string();
        let file_line = diag
            .lines()
            .rev()
            .find(|l| l.contains("File \"") && l.contains(", line "))?;
        let path = extract_between(file_line, "File \"", "\"")?.to_string();
        let after_line = file_line.split(", line ").nth(1)?;
        let line_digits: String = after_line
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        let line: usize = line_digits.parse().ok()?;
        return Some(CompilerTypoFix {
            path,
            line,
            old_ident,
            new_ident,
            family: "py_attr_typo_synth",
        });
    }

    None
}

/// Match a diagnostic path (possibly absolute like `/tmp/xyz/src/app.rs`) against a
/// canonical history path (like `src/app.rs` or `./src/app.rs`).
pub(crate) fn paths_match_suffix(history_path: &str, diag_path: &str) -> bool {
    let h = history_path.trim().strip_prefix("./").unwrap_or(history_path.trim());
    let d = diag_path.trim().strip_prefix("./").unwrap_or(diag_path.trim());
    if h.is_empty() || d.is_empty() {
        return false;
    }
    if h == d {
        return true;
    }
    if d.ends_with(&format!("/{h}")) || h.ends_with(&format!("/{d}")) {
        return true;
    }
    let hb = h.rsplit('/').next().unwrap_or(h);
    let db = d.rsplit('/').next().unwrap_or(d);
    hb == db && !hb.is_empty()
}

/// Strip forward-only synthetic enrichment suffixes appended by the local shim or gateway
/// so file history matching, drift snapping, and syntax verification see clean source text.
pub(crate) fn strip_synthetic_enrichment_suffix(text: &str) -> &str {
    const MARKERS: &[&str] = &[
        "\n[local-hint:",
        "\n[symbol-map]",
        "\n[fault-slice:",
        "\n[local-probe",
        "\n[Loop detected:",
        "\n<next_probe",
        "\n<conflict_oscillation>",
    ];
    for lead in [
        "[local-hint:",
        "[symbol-map]",
        "[fault-slice:",
        "[local-probe",
        "[Loop detected:",
        "<next_probe",
        "<conflict_oscillation>",
    ] {
        if text.starts_with(lead) {
            return "";
        }
    }
    let mut earliest: Option<usize> = None;
    for marker in MARKERS {
        if let Some(pos) = text.find(marker) {
            earliest = Some(earliest.map_or(pos, |e| e.min(pos)));
        }
    }
    match earliest {
        Some(pos) => &text[..pos],
        None => text,
    }
}

pub(crate) fn find_all_file_contents_with_paths(
    req_json: &Value,
    dialect: UsageDialect,
    target_path: &str,
    include_last: bool,
) -> Vec<(String, String)> {
    let mut primary = Vec::new();
    let mut fallback = Vec::new();
    let Some(items) = (match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array),
        _ => req_json.get("messages").and_then(Value::as_array),
    }) else {
        return primary;
    };
    let basename = target_path.rsplit('/').next().unwrap_or(target_path);

    let is_read_name = |name: &str| {
        matches!(
            name.to_ascii_lowercase().as_str(),
            "read_file" | "read" | "view_file" | "get_file" | "open_file"
        )
    };
    let is_non_file_name = |name: &str| {
        matches!(
            name.to_ascii_lowercase().as_str(),
            "bash"
                | "shell"
                | "run_command"
                | "edit_file"
                | "write_file"
                | "apply_patch"
                | "str_replace_editor"
                | "edit"
                | "write"
                | "replace_in_file"
                | "list_files"
                | "ls"
                | "list_dir"
                | "glob"
                | "find_files"
                | "grep"
        )
    };

    // Map tool call IDs -> (tool_name, optional_path) so bash/edit outputs are never mistaken for file reads.
    let mut call_meta: std::collections::BTreeMap<String, (String, Option<String>)> =
        std::collections::BTreeMap::new();
    let extract_path_str = |raw: &Value| -> Option<String> {
        ["path", "file_path", "filename"]
            .into_iter()
            .find_map(|k| raw.get(k).and_then(Value::as_str))
            .map(|p| p.strip_prefix("./").unwrap_or(p).to_string())
    };
    for item in items {
        if let Some(tcs) = item.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                if let Some(id) = tc.get("id").and_then(Value::as_str)
                    && let Some(name) = tc.pointer("/function/name").and_then(Value::as_str)
                {
                    let p = tc
                        .pointer("/function/arguments")
                        .and_then(Value::as_str)
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        .and_then(|v| extract_path_str(&v));
                    call_meta.insert(id.to_string(), (name.to_string(), p));
                }
            }
        }
        if let Some(blocks) = item.get("content").and_then(Value::as_array) {
            for b in blocks {
                if b.get("type").and_then(Value::as_str) == Some("tool_use")
                    && let Some(id) = b.get("id").and_then(Value::as_str)
                    && let Some(name) = b.get("name").and_then(Value::as_str)
                {
                    let p = b.get("input").and_then(extract_path_str);
                    call_meta.insert(id.to_string(), (name.to_string(), p));
                }
            }
        }
        if item.get("type").and_then(Value::as_str) == Some("function_call")
            && let Some(id) = item
                .get("call_id")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
            && let Some(name) = item.get("name").and_then(Value::as_str)
        {
            let p = item
                .get("arguments")
                .and_then(Value::as_str)
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .and_then(|v| extract_path_str(&v));
            call_meta.insert(id.to_string(), (name.to_string(), p));
        }
    }

    let len = items.len();
    for (idx, item) in items.iter().enumerate().rev() {
        if !include_last && idx + 1 == len {
            continue;
        }
        let pairs: Vec<(Option<&str>, Option<&str>)> = match dialect {
            UsageDialect::OpenAi => {
                if item.get("role").and_then(Value::as_str) != Some("tool") {
                    continue;
                }
                vec![(
                    item.get("tool_call_id").and_then(Value::as_str),
                    item.get("content").and_then(Value::as_str),
                )]
            }
            UsageDialect::Anthropic => {
                let Some(blocks) = item.get("content").and_then(Value::as_array) else {
                    continue;
                };
                blocks
                    .iter()
                    .rev()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                    .map(|b| {
                        (
                            b.get("tool_use_id").and_then(Value::as_str),
                            b.get("content").and_then(Value::as_str),
                        )
                    })
                    .collect()
            }
            UsageDialect::OpenAiResponses => {
                if item.get("type").and_then(Value::as_str) != Some("function_call_output") {
                    continue;
                }
                vec![(
                    item.get("call_id").and_then(Value::as_str),
                    item.get("output").and_then(Value::as_str),
                )]
            }
        };
        for (call_id, text) in pairs {
            let Some(raw_txt) = text else {
                continue;
            };
            let txt = strip_synthetic_enrichment_suffix(raw_txt);
            if txt.lines().count() < 2 {
                continue;
            }

            if let Some(cid) = call_id
                && let Some((name, opt_path)) = call_meta.get(cid)
            {
                if is_non_file_name(name) {
                    continue;
                }
                if is_read_name(name) {
                    if let Some(hp) = opt_path.as_deref()
                        && paths_match_suffix(hp, target_path)
                    {
                        primary.push((hp.to_string(), txt.to_string()));
                    }
                    continue;
                }
            }

            let prev_mentions_path = idx > 0
                && serde_json::to_string(&items[idx - 1])
                    .is_ok_and(|s| s.contains(target_path) || s.contains(basename));
            if prev_mentions_path || txt.contains(target_path) {
                fallback.push((target_path.to_string(), txt.to_string()));
            }
        }
    }
    primary.extend(fallback);
    primary
}

pub(crate) fn find_all_file_contents_in_history_with_last(
    req_json: &Value,
    dialect: UsageDialect,
    target_path: &str,
    include_last: bool,
) -> Vec<String> {
    find_all_file_contents_with_paths(req_json, dialect, target_path, include_last)
        .into_iter()
        .map(|(_, content)| content)
        .collect()
}

pub(crate) fn find_all_file_contents_in_history(
    req_json: &Value,
    dialect: UsageDialect,
    target_path: &str,
) -> Vec<String> {
    find_all_file_contents_in_history_with_last(req_json, dialect, target_path, false)
}

fn find_file_content_in_history(req_json: &Value, dialect: UsageDialect, target_path: &str) -> Option<String> {
    find_all_file_contents_in_history(req_json, dialect, target_path)
        .into_iter()
        .next()
}

fn replace_ident_once(line: &str, old_ident: &str, new_ident: &str) -> Option<String> {
    let mut offset = 0usize;
    while let Some(rel) = line[offset..].find(old_ident) {
        let start = offset + rel;
        let end = start + old_ident.len();
        let left_ok = start == 0
            || !line[..start]
                .chars()
                .last()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let right_ok = end == line.len()
            || !line[end..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        if left_ok && right_ok {
            let mut replaced = String::with_capacity(line.len() + new_ident.len());
            replaced.push_str(&line[..start]);
            replaced.push_str(new_ident);
            replaced.push_str(&line[end..]);
            return Some(replaced);
        }
        offset = end;
    }
    None
}

struct DirectPatchFix {
    path: String,
    old_string: String,
    new_string: String,
    family: &'static str,
}

fn parse_direct_compiler_patch(
    diag: &str,
    req_json: &Value,
    dialect: UsageDialect,
) -> Option<DirectPatchFix> {
    // 1. Rust missing import: E0433 / E0412 / E0425 with `help: consider importing ...: \`use <path>;\``
    if (diag.contains("error[E0433]")
        || diag.contains("error[E0412]")
        || diag.contains("error[E0425]"))
        && diag.contains("consider importing")
        && let Some(use_stmt) = extract_between(diag, "use ", ";")
    {
        let use_line = format!("use {};", use_stmt.trim());
        let loc_line = diag.lines().find(|l| l.trim_start().starts_with("--> "))?;
        let path = loc_line
            .trim_start()
            .strip_prefix("--> ")?
            .split(':')
            .next()?
            .trim()
            .to_string();
        let file_text = find_file_content_in_history(req_json, dialect, &path)?;
        if file_text.contains(&use_line) {
            return None;
        }
        let lines: Vec<&str> = file_text.lines().collect();
        let anchor_idx = lines.iter().position(|l| {
            let t = l.trim();
            !t.is_empty() && !t.starts_with("//") && !t.starts_with("#!")
        })?;
        let anchor = lines[anchor_idx];
        if file_text.matches(anchor).count() == 1 {
            return Some(DirectPatchFix {
                path,
                old_string: anchor.to_string(),
                new_string: format!("{use_line}\n{anchor}"),
                family: "rust_use_import_synth",
            });
        }
    }

    // 2. Rust missing mut: E0384 / E0596 with `consider making this binding mutable: \`mut <var>\``
    if (diag.contains("error[E0384]") || diag.contains("error[E0596]"))
        && let Some(var_name) = extract_between(diag, "consider making this binding mutable: `mut ", "`")
    {
        let loc_line = diag.lines().find(|l| l.trim_start().starts_with("--> "))?;
        let path = loc_line
            .trim_start()
            .strip_prefix("--> ")?
            .split(':')
            .next()?
            .trim()
            .to_string();
        let file_text = find_file_content_in_history(req_json, dialect, &path)?;
        let needle = format!("let {var_name}");
        let replacement = format!("let mut {var_name}");
        if file_text.matches(&needle).count() == 1
            && let Some(line) = file_text.lines().find(|l| l.contains(&needle))
        {
            return Some(DirectPatchFix {
                path,
                old_string: line.to_string(),
                new_string: line.replacen(&needle, &replacement, 1),
                family: "rust_mut_synth",
            });
        }
    }

    // 3. Rust E0308 unambiguous `.to_string()`, `.as_str()`, or `&<expr>` borrow suggestion.
    if diag.contains("error[E0308]")
        && let Some(loc_line) = diag.lines().find(|l| l.trim_start().starts_with("--> "))
    {
        let loc = loc_line.trim_start().strip_prefix("--> ")?.trim();
        let mut parts = loc.split(':');
        let path = parts.next()?.trim().to_string();
        let line_no: usize = parts.next()?.trim().parse().ok()?;
        let file_text = find_file_content_in_history(req_json, dialect, &path)?;
        let lines: Vec<&str> = file_text.lines().collect();
        if line_no >= 1 && line_no <= lines.len() {
            let line = lines[line_no - 1];
            if let Some(expr) = extract_between(diag, "consider borrowing here: `&", "`")
                && line.matches(expr).count() == 1
                && file_text.matches(line).count() == 1
            {
                return Some(DirectPatchFix {
                    path,
                    old_string: line.to_string(),
                    new_string: line.replacen(expr, &format!("&{expr}"), 1),
                    family: "rust_borrow_synth",
                });
            }
            for method in [".to_string()", ".as_str()"] {
                if diag.contains(method)
                    && let Some(expr) = extract_between(diag, "try using a conversion method: `", "`")
                    && expr.ends_with(method)
                {
                    let base = expr.strip_suffix(method)?;
                    if !base.is_empty()
                        && line.matches(base).count() == 1
                        && file_text.matches(line).count() == 1
                    {
                        return Some(DirectPatchFix {
                            path,
                            old_string: line.to_string(),
                            new_string: line.replacen(base, expr, 1),
                            family: "rust_conv_synth",
                        });
                    }
                }
            }
        }
    }

    // 4. Python missing stdlib import: NameError without "Did you mean".
    if diag.contains("NameError:") && !diag.contains("Did you mean:")
        && let Some(sym) = extract_between(diag, "name '", "'")
    {
        let import_line = match sym {
            "json" | "re" | "os" | "sys" | "math" | "time" => format!("import {sym}"),
            "Path" => "from pathlib import Path".to_string(),
            "defaultdict" => "from collections import defaultdict".to_string(),
            _ => return None,
        };
        let file_line = diag.lines().rev().find(|l| l.contains("File \"") && l.contains(", line "))?;
        let path = extract_between(file_line, "File \"", "\"")?.to_string();
        let file_text = find_file_content_in_history(req_json, dialect, &path)?;
        if file_text.contains(&import_line) {
            return None;
        }
        let first_line = file_text.lines().find(|l| !l.trim().is_empty())?;
        if file_text.matches(first_line).count() == 1 {
            return Some(DirectPatchFix {
                path,
                old_string: first_line.to_string(),
                new_string: format!("{import_line}\n{first_line}"),
                family: "py_stdlib_import_synth",
            });
        }
    }

    // 5. Go unused import: `path.go:line:col: imported and not used: "<pkg>"`
    if diag.contains("imported and not used:")
        && let Some(line) = diag.lines().find(|l| l.contains("imported and not used:"))
    {
        let mut parts = line.split(':');
        let path = parts.next()?.trim().to_string();
        let line_no: usize = parts.next()?.trim().parse().ok()?;
        let file_text = find_file_content_in_history(req_json, dialect, &path)?;
        let lines: Vec<&str> = file_text.lines().collect();
        if line_no >= 1 && line_no <= lines.len() {
            let target = lines[line_no - 1];
            if file_text.matches(target).count() == 1 && target.contains('"') {
                return Some(DirectPatchFix {
                    path,
                    old_string: format!("{target}\n"),
                    new_string: String::new(),
                    family: "go_unused_import_synth",
                });
            }
        }
    }

    // 6. Rust E0308 extra semicolon: `help: remove this semicolon to return this value`
    if diag.contains("error[E0308]")
        && diag.contains("remove this semicolon")
        && let Some(loc_line) = diag.lines().find(|l| l.trim_start().starts_with("--> "))
    {
        let loc = loc_line.trim_start().strip_prefix("--> ")?.trim();
        let mut parts = loc.split(':');
        let path = parts.next()?.trim().to_string();
        let line_no: usize = parts.next()?.trim().parse().ok()?;
        let file_text = find_file_content_in_history(req_json, dialect, &path)?;
        let lines: Vec<&str> = file_text.lines().collect();
        if line_no >= 1 && line_no <= lines.len() {
            let target = lines[line_no - 1];
            if let Some(stripped) = target.trim_end().strip_suffix(';')
                && file_text.matches(target).count() == 1
            {
                return Some(DirectPatchFix {
                    path,
                    old_string: target.to_string(),
                    new_string: stripped.to_string(),
                    family: "rust_remove_semicolon_synth",
                });
            }
        }
    }

    // 7. Rust E0599 trait-in-scope import: `the following trait is implemented` + `use <path>;`
    if diag.contains("error[E0599]")
        && diag.contains("the following trait is implemented")
        && let Some(use_stmt) = extract_between(diag, "use ", ";")
    {
        let use_line = format!("use {};", use_stmt.trim());
        let loc_line = diag.lines().find(|l| l.trim_start().starts_with("--> "))?;
        let path = loc_line
            .trim_start()
            .strip_prefix("--> ")?
            .split(':')
            .next()?
            .trim()
            .to_string();
        let file_text = find_file_content_in_history(req_json, dialect, &path)?;
        if !file_text.contains(&use_line)
            && let Some(anchor) = file_text.lines().find(|l| {
                let t = l.trim();
                !t.is_empty() && !t.starts_with("//") && !t.starts_with("#!")
            })
            && file_text.matches(anchor).count() == 1
        {
            return Some(DirectPatchFix {
                path,
                old_string: anchor.to_string(),
                new_string: format!("{use_line}\n{anchor}"),
                family: "rust_trait_import_synth",
            });
        }
    }

    // 8. Rust E0277 compiler-suggested derive: `consider annotating \`<Type>\` with \`#[derive(...)]\``
    if diag.contains("error[E0277]")
        && diag.contains("consider annotating `")
        && let Some(type_name) = extract_between(diag, "consider annotating `", "`")
        && let Some(derive_attr) = extract_between(diag, "with `#[derive(", ")]`")
    {
        let loc_line = diag.lines().find(|l| l.trim_start().starts_with("--> "))?;
        let path = loc_line
            .trim_start()
            .strip_prefix("--> ")?
            .split(':')
            .next()?
            .trim()
            .to_string();
        let file_text = find_file_content_in_history(req_json, dialect, &path)?;
        let derive_line = format!("#[derive({derive_attr})]");
        if let Some(decl_line) = file_text.lines().find(|l| {
            let t = l.trim();
            t.contains(&format!("struct {type_name}")) || t.contains(&format!("enum {type_name}"))
        }) && file_text.matches(decl_line).count() == 1
            && !file_text.contains(&derive_line)
        {
            return Some(DirectPatchFix {
                path,
                old_string: decl_line.to_string(),
                new_string: format!("{derive_line}\n{decl_line}"),
                family: "rust_derive_synth",
            });
        }
    }

    // 9. TypeScript TS6133 unused import line.
    if diag.contains("error TS6133:")
        && diag.contains("is declared but its value is never read")
        && let Some(ts_line) = diag.lines().find(|l| l.contains("error TS6133:"))
    {
        let (path, line_no) = if let Some((p, rest)) = ts_line.split_once('(') {
            (p.trim().to_string(), rest.split(',').next()?.trim().parse::<usize>().ok()?)
        } else {
            let mut parts = ts_line.split(':');
            (parts.next()?.trim().to_string(), parts.next()?.trim().parse::<usize>().ok()?)
        };
        let file_text = find_file_content_in_history(req_json, dialect, &path)?;
        let lines: Vec<&str> = file_text.lines().collect();
        if line_no >= 1 && line_no <= lines.len() {
            let target = lines[line_no - 1];
            if target.trim_start().starts_with("import ")
                && file_text.matches(target).count() == 1
            {
                return Some(DirectPatchFix {
                    path,
                    old_string: format!("{target}\n"),
                    new_string: String::new(),
                    family: "ts_unused_import_synth",
                });
            }
        }
    }

    // 10. TypeScript TS2322 missing `await` (`Type 'Promise<` ... `is not assignable to type`).
    if diag.contains("error TS2322:")
        && diag.contains("Type 'Promise<")
        && diag.contains("is not assignable to type")
        && let Some(ts_line) = diag.lines().find(|l| l.contains("error TS2322:"))
    {
        let (path, line_no) = if let Some((p, rest)) = ts_line.split_once('(') {
            (p.trim().to_string(), rest.split(',').next()?.trim().parse::<usize>().ok()?)
        } else {
            let mut parts = ts_line.split(':');
            (parts.next()?.trim().to_string(), parts.next()?.trim().parse::<usize>().ok()?)
        };
        let file_text = find_file_content_in_history(req_json, dialect, &path)?;
        let lines: Vec<&str> = file_text.lines().collect();
        if line_no >= 1 && line_no <= lines.len() {
            let target = lines[line_no - 1];
            if !target.contains("await ") && file_text.matches(target).count() == 1 {
                let fixed = if let Some(idx) = target.find("= ") {
                    format!("{}await {}", &target[..idx + 2], &target[idx + 2..])
                } else {
                    let idx = target.find("return ")?;
                    format!("{}await {}", &target[..idx + 7], &target[idx + 7..])
                };
                return Some(DirectPatchFix {
                    path,
                    old_string: target.to_string(),
                    new_string: fixed,
                    family: "ts_missing_await_synth",
                });
            }
        }
    }

    // 11. Python SyntaxError: expected ':' on header line.
    if diag.contains("SyntaxError: expected ':'")
        && let Some(file_line) = diag
            .lines()
            .rev()
            .find(|l| l.contains("File \"") && l.contains(", line "))
    {
        let path = extract_between(file_line, "File \"", "\"")?.to_string();
        let after_line = file_line.split(", line ").nth(1)?;
        let line_digits: String = after_line
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        let line_no: usize = line_digits.parse().ok()?;
        let file_text = find_file_content_in_history(req_json, dialect, &path)?;
        let lines: Vec<&str> = file_text.lines().collect();
        if line_no >= 1 && line_no <= lines.len() {
            let target = lines[line_no - 1];
            let trimmed = target.trim_start();
            let is_header = ["def ", "if ", "elif ", "else", "for ", "while ", "class "]
                .iter()
                .any(|p| trimmed.starts_with(p));
            if is_header
                && !target.trim_end().ends_with(':')
                && file_text.matches(target).count() == 1
            {
                return Some(DirectPatchFix {
                    path,
                    old_string: target.to_string(),
                    new_string: format!("{}:", target.trim_end()),
                    family: "py_missing_colon_synth",
                });
            }
        }
    }

    // 12. JSON trailing comma before `}` or `]` on `.json` files.
    if diag.to_ascii_lowercase().contains("trailing comma")
        && let Some(path) = diag
            .split_whitespace()
            .map(|t| t.trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | ',' | ';' | ':' | '(' | ')')))
            .find(|t| t.ends_with(".json"))
    {
        let path = path.to_string();
        let file_text = find_file_content_in_history(req_json, dialect, &path)?;
        if let Some(idx) = file_text.find(",\n}")
            && serde_json::from_str::<Value>(&file_text.replacen(",\n}", "\n}", 1)).is_ok()
            && file_text[idx..].starts_with(",\n}")
        {
            return Some(DirectPatchFix {
                path,
                old_string: ",\n}".to_string(),
                new_string: "\n}".to_string(),
                family: "json_trailing_comma_synth",
            });
        }
    }

    None
}

/// Break the "tools-present" barrier: when the latest tool message contains an unambiguous
/// single-site compiler typo diagnostic (Rust `E0425`/`E0599`, Python `NameError`, TS `TS2552`),
/// missing Rust `use` / `mut` / borrow / conversion, Python stdlib import, or Go unused import,
/// AND the full file content is already in `messages`/`input` AND the edit tool schema matches,
/// synthesize a verified native edit tool call at **0 upstream tokens**.
fn is_short_user_fix_request(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() || t.len() > 240 {
        return false;
    }
    let l = t.to_ascii_lowercase();
    if ["why", "explain", "summarize", "describe", "how many", "what line", "list functions"]
        .iter()
        .any(|kw| l.contains(kw))
    {
        return false;
    }
    ["fix", "edit", "patch", "error", "compile", "test", "pass", "fail", "bug", "update"]
        .iter()
        .any(|kw| l.contains(kw))
}

fn extract_diagnostic_with_lookback(req_json: &Value, dialect: UsageDialect) -> Option<String> {
    let items = match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array)?,
        _ => req_json.get("messages").and_then(Value::as_array)?,
    };
    let last = items.last()?;
    let direct_tool = |item: &Value| -> Option<String> {
        match dialect {
            UsageDialect::OpenAi => (item.get("role").and_then(Value::as_str) == Some("tool"))
                .then(|| item.get("content").and_then(Value::as_str))
                .flatten()
                .map(str::to_string),
            UsageDialect::Anthropic => {
                let blocks = item.get("content").and_then(Value::as_array)?;
                blocks
                    .iter()
                    .rev()
                    .find(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))?
                    .get("content")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            }
            UsageDialect::OpenAiResponses => (item.get("type").and_then(Value::as_str)
                == Some("function_call_output"))
            .then(|| item.get("output").and_then(Value::as_str))
            .flatten()
            .map(str::to_string),
        }
    };
    if let Some(d) = direct_tool(last) {
        return Some(d);
    }
    // 2-message lookback for real harnesses that append a short user fix instruction after tool failure.
    if items.len() >= 2 && last.get("role").and_then(Value::as_str) == Some("user") {
        let user_txt = last
            .get("content")
            .and_then(Value::as_str)
            .or_else(|| {
                last.get("content")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(|b| b.get("text").and_then(Value::as_str))
            })
            .unwrap_or("");
        if is_short_user_fix_request(user_txt) {
            return direct_tool(&items[items.len() - 2]);
        }
    }
    None
}

pub fn try_zero_token_tool_call_intercept(
    req_json: &Value,
    dialect: UsageDialect,
) -> Option<SynthesizedToolCall> {
    let edit_tool = find_edit_tool_spec(req_json)?;
    let last_diag_owned = extract_diagnostic_with_lookback(req_json, dialect)?;
    let last_diag = last_diag_owned.as_str();

    if let Some(dp) = parse_direct_compiler_patch(last_diag, req_json, dialect)
        && let Some(file_text) = find_file_content_in_history(req_json, dialect, &dp.path)
        && file_text.matches(dp.old_string.as_str()).count() == 1
    {
        let patched = file_text.replacen(&dp.old_string, &dp.new_string, 1);
        let lang = dp.path.rsplit('.').next().unwrap_or("rs");
        let syntax_ok = if lang == "json" {
            serde_json::from_str::<Value>(&patched).is_ok()
        } else {
            verify_completion_syntax(&format!("```{lang}\n{patched}\n```")).ok
        };
        if syntax_ok {
            let mut args = serde_json::Map::new();
            args.insert(edit_tool.path_key, Value::String(dp.path));
            args.insert(edit_tool.old_key, Value::String(dp.old_string));
            args.insert(edit_tool.new_key, Value::String(dp.new_string));
            return Some(SynthesizedToolCall {
                tool_name: edit_tool.tool_name,
                call_id: "call_aess_t0_1".to_string(),
                arguments: Value::Object(args),
                family: dp.family,
            });
        }
    }

    if let Some(fix) = parse_compiler_typo_fix(last_diag)
        && fix.line > 0
    {
        for (canonical_path, file_text) in
            find_all_file_contents_with_paths(req_json, dialect, &fix.path, false)
        {
            let lines: Vec<&str> = file_text.lines().collect();
            if fix.line > lines.len() {
                continue;
            }
            let target_idx = fix.line - 1;
            let Some(new_line) = replace_ident_once(lines[target_idx], &fix.old_ident, &fix.new_ident)
            else {
                continue;
            };

            // Build minimal unique 1–3 line window.
            let mut old_string = lines[target_idx].to_string();
            let mut new_string = new_line.clone();
            if file_text.matches(old_string.as_str()).count() != 1 {
                let start = target_idx.saturating_sub(1);
                let end = (target_idx + 2).min(lines.len());
                old_string = lines[start..end].join("\n");
                let mut new_window: Vec<String> =
                    lines[start..end].iter().map(|s| s.to_string()).collect();
                new_window[target_idx - start] = new_line;
                new_string = new_window.join("\n");
                if file_text.matches(old_string.as_str()).count() != 1 {
                    continue;
                }
            }

            let patched = file_text.replacen(&old_string, &new_string, 1);
            let lang = canonical_path.rsplit('.').next().unwrap_or("rs");
            let fenced = format!("```{lang}\n{patched}\n```");
            if !verify_completion_syntax(&fenced).ok {
                continue;
            }

            let mut args = serde_json::Map::new();
            args.insert(edit_tool.path_key, Value::String(canonical_path));
            args.insert(edit_tool.old_key, Value::String(old_string));
            args.insert(edit_tool.new_key, Value::String(new_string));

            return Some(SynthesizedToolCall {
                tool_name: edit_tool.tool_name,
                call_id: "call_aess_t0_1".to_string(),
                arguments: Value::Object(args),
                family: fix.family,
            });
        }
    }

    if let Some(tc) = crate::api_limits::try_assertion_guard_tool_call_intercept(req_json, dialect) {
        return Some(tc);
    }
    // Also retry assertion-guard intercept after stripping a trailing short user fix message.
    let mut trimmed = req_json.clone();
    let arr_key = match dialect {
        UsageDialect::OpenAiResponses => "input",
        _ => "messages",
    };
    if let Some(Value::Array(items)) = trimmed.get_mut(arr_key)
        && items.len() >= 2
        && items.last().and_then(|m| m.get("role").and_then(Value::as_str)) == Some("user")
    {
        items.pop();
        return crate::api_limits::try_assertion_guard_tool_call_intercept(&trimmed, dialect);
    }
    None
}

/// Format 1 or more [`SynthesizedToolCall`] items as a non-streaming JSON response.
pub fn build_tool_calls_json(
    model: &str,
    calls: &[SynthesizedToolCall],
    dialect: UsageDialect,
) -> Value {
    match dialect {
        UsageDialect::OpenAi => {
            let tcs: Vec<Value> = calls
                .iter()
                .map(|call| {
                    json!({
                        "id": call.call_id,
                        "type": "function",
                        "function": {
                            "name": call.tool_name,
                            "arguments": call.arguments.to_string()
                        }
                    })
                })
                .collect();
            json!({
                "id": "chatcmpl-aess-tc",
                "object": "chat.completion",
                "created": 0,
                "model": model,
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": tcs
                    },
                    "finish_reason": "tool_calls"
                }],
                "usage": { "prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0 }
            })
        }
        UsageDialect::Anthropic => {
            let content: Vec<Value> = calls
                .iter()
                .map(|call| {
                    json!({
                        "type": "tool_use",
                        "id": call.call_id,
                        "name": call.tool_name,
                        "input": call.arguments
                    })
                })
                .collect();
            json!({
                "id": "msg_aess_tc",
                "type": "message",
                "role": "assistant",
                "model": model,
                "content": content,
                "stop_reason": "tool_use",
                "usage": { "input_tokens": 0, "output_tokens": 0 }
            })
        }
        UsageDialect::OpenAiResponses => {
            let output: Vec<Value> = calls
                .iter()
                .map(|call| {
                    json!({
                        "type": "function_call",
                        "call_id": call.call_id,
                        "name": call.tool_name,
                        "arguments": call.arguments.to_string()
                    })
                })
                .collect();
            json!({
                "id": "resp_aess_tc",
                "object": "response",
                "model": model,
                "status": "completed",
                "output": output,
                "usage": { "input_tokens": 0, "output_tokens": 0, "total_tokens": 0 }
            })
        }
    }
}

/// Format 1 or more [`SynthesizedToolCall`] items as an SSE stream.
pub fn build_tool_calls_sse(
    model: &str,
    calls: &[SynthesizedToolCall],
    dialect: UsageDialect,
) -> Zeroizing<Vec<u8>> {
    match dialect {
        UsageDialect::OpenAi => {
            let accums: Vec<SseToolAccum> = calls
                .iter()
                .map(|call| SseToolAccum {
                    id: call.call_id.clone(),
                    name: call.tool_name.clone(),
                    arguments: call.arguments.to_string(),
                })
                .collect();
            build_repaired_tool_call_sse("chatcmpl-aess-tc", model, &accums, "tool_calls", None)
        }
        UsageDialect::Anthropic => {
            let start = json!({
                "type": "message_start",
                "message": { "id": "msg_aess_tc", "type": "message", "role": "assistant", "model": model, "content": [], "usage": { "input_tokens": 0, "output_tokens": 0 } }
            });
            let mut sse = format!("event: message_start\ndata: {start}\n\n");
            for (idx, call) in calls.iter().enumerate() {
                let block_start = json!({
                    "type": "content_block_start",
                    "index": idx,
                    "content_block": { "type": "tool_use", "id": call.call_id, "name": call.tool_name, "input": {} }
                });
                let delta = json!({
                    "type": "content_block_delta",
                    "index": idx,
                    "delta": { "type": "input_json_delta", "partial_json": call.arguments.to_string() }
                });
                sse.push_str(&format!(
                    "event: content_block_start\ndata: {block_start}\n\nevent: content_block_delta\ndata: {delta}\n\nevent: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":{idx}}}\n\n"
                ));
            }
            let msg_delta = json!({
                "type": "message_delta",
                "delta": { "stop_reason": "tool_use" },
                "usage": { "output_tokens": 0 }
            });
            sse.push_str(&format!(
                "event: message_delta\ndata: {msg_delta}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
            ));
            Zeroizing::new(sse.into_bytes())
        }
        UsageDialect::OpenAiResponses => {
            let resp = build_tool_calls_json(model, calls, UsageDialect::OpenAiResponses);
            let done = json!({ "type": "response.completed", "response": resp });
            let sse = format!("event: response.completed\ndata: {done}\n\n");
            Zeroizing::new(sse.into_bytes())
        }
    }
}

/// Format a [`SynthesizedToolCall`] as a non-streaming JSON response for the given dialect.
pub fn build_tool_call_json(model: &str, call: &SynthesizedToolCall, dialect: UsageDialect) -> Value {
    build_tool_calls_json(model, std::slice::from_ref(call), dialect)
}

/// Format a [`SynthesizedToolCall`] as an SSE stream for the given dialect.
pub fn build_tool_call_sse(
    model: &str,
    call: &SynthesizedToolCall,
    dialect: UsageDialect,
) -> Zeroizing<Vec<u8>> {
    build_tool_calls_sse(model, std::slice::from_ref(call), dialect)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factor_mcp_tool_schemas_strips_meta_and_hoists_repeated_clauses() {
        let shared = "Always verify permissions before executing any workspace mutation or network request.";
        let mut req = json!({
            "tools": (0..6).map(|i| json!({
                "type": "function",
                "function": {
                    "name": format!("tool_{i}"),
                    "description": format!("Action {i}. {shared}"),
                    "parameters": {
                        "$schema": "https://json-schema.org/draft/2020-12/schema",
                        "type": "object",
                        "properties": {
                            "target_path": {
                                "type": "string",
                                "title": "Target Path",
                                "examples": ["a very long example string one", "a very long example string two", "a very long example string three", "a very long example string four"]
                            }
                        }
                    }
                }
            })).collect::<Vec<_>>()
        });
        let saved = factor_mcp_tool_schemas(&mut req);
        assert!(saved > 500, "expected substantial MCP savings, got {saved}");
        let d0 = req["tools"][0]["function"]["description"].as_str().unwrap();
        let d1 = req["tools"][1]["function"]["description"].as_str().unwrap();
        assert!(d0.contains(shared), "first tool keeps rule verbatim: {d0}");
        assert!(d1.contains("[See shared rule #1]"), "later tools reference shared rule: {d1}");
        assert!(req["tools"][0]["function"]["parameters"].get("$schema").is_none());
    }

    #[test]
    fn detect_and_break_repeat_loop_adds_postfix_only_to_last_tool() {
        let mut req = json!({
            "messages": [
                { "role": "system", "content": "sys" },
                { "role": "assistant", "tool_calls": [{ "id": "1", "function": { "name": "bash", "arguments": "{\"cmd\":\"cargo test\"}" } }] },
                { "role": "tool", "content": "error[E0308]: mismatched types" },
                { "role": "assistant", "tool_calls": [{ "id": "2", "function": { "name": "bash", "arguments": "{\"cmd\":\"cargo test\"}" } }] },
                { "role": "tool", "content": "error[E0308]: mismatched types" }
            ]
        });
        assert!(detect_and_break_repeat_loop(&mut req, UsageDialect::OpenAi));
        assert_eq!(req["messages"][0]["content"], "sys");
        assert_eq!(req["messages"][2]["content"], "error[E0308]: mismatched types");
        assert!(
            req["messages"][4]["content"]
                .as_str()
                .unwrap()
                .contains("[Loop detected:")
        );
    }

    #[test]
    fn zero_token_tool_call_intercept_fixes_rust_python_and_ts_typos() {
        let rust_req = json!({
            "tools": [{
                "type": "function",
                "function": {
                    "name": "edit_file",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "old_string": { "type": "string" },
                            "new_string": { "type": "string" }
                        }
                    }
                }
            }],
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "c1", "function": { "name": "read_file", "arguments": "{\"path\":\"src/lib.rs\"}" } }] },
                { "role": "tool", "content": "pub fn compute(value: i32) -> i32 {\n    let res = valu + 1;\n    res\n}" },
                { "role": "assistant", "tool_calls": [{ "id": "c2", "function": { "name": "bash", "arguments": "{\"cmd\":\"cargo check\"}" } }] },
                { "role": "tool", "content": "error[E0425]: cannot find value `valu` in this scope\n --> src/lib.rs:2:15\nhelp: a local variable with a similar name exists: `value`" }
            ]
        });
        let call = try_zero_token_tool_call_intercept(&rust_req, UsageDialect::OpenAi)
            .expect("should synthesize Rust typo fix");
        assert_eq!(call.tool_name, "edit_file");
        assert_eq!(call.arguments["new_string"], "    let res = value + 1;");
        let sse = build_tool_call_sse("gpt-4.1", &call, UsageDialect::OpenAi);
        assert!(String::from_utf8_lossy(&sse).contains("let res = value + 1;"));

        let py_req = json!({
            "tools": [{
                "name": "Edit",
                "input_schema": {
                    "type": "object",
                    "properties": {
                        "file_path": { "type": "string" },
                        "old_string": { "type": "string" },
                        "new_string": { "type": "string" }
                    }
                }
            }],
            "messages": [
                { "role": "assistant", "content": [{ "type": "tool_use", "id": "1", "name": "Read", "input": { "file_path": "app.py" } }] },
                { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "1", "content": "def f(total):\n    return totl + 1\n" }] },
                { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "2", "content": "Traceback (most recent call last):\n  File \"app.py\", line 2, in f\nNameError: name 'totl' is not defined. Did you mean: 'total'?" }] }
            ]
        });
        let py_call = try_zero_token_tool_call_intercept(&py_req, UsageDialect::Anthropic)
            .expect("should synthesize Python typo fix");
        assert_eq!(py_call.arguments["new_string"], "    return total + 1");
    }

    #[test]
    fn nonstream_tool_call_repair_fixes_malformed_json_and_flags_hallucinated_tool() {
        let req = json!({
            "tools": [{ "type": "function", "function": { "name": "edit_file" } }],
            "messages": [{ "role": "tool", "content": "pub fn run() {\n    let x = 1;\n}" }]
        });
        let mut resp = json!({
            "choices": [{
                "message": {
                    "tool_calls": [{
                        "id": "1",
                        "function": {
                            "name": "edit_file",
                            "arguments": "{\"old_string\": \"let x = 1;\",}"
                        }
                    }]
                }
            }]
        });
        let (repaired, valid) =
            repair_nonstream_tool_calls(&req, &mut resp, UsageDialect::OpenAi);
        assert_eq!(repaired, 1);
        assert!(valid);

        let mut bad = json!({
            "choices": [{
                "message": {
                    "tool_calls": [{
                        "id": "1",
                        "function": { "name": "ghost_tool", "arguments": "{}" }
                    }]
                }
            }]
        });
        let (_, valid_bad) = repair_nonstream_tool_calls(&req, &mut bad, UsageDialect::OpenAi);
        assert!(!valid_bad);
    }

    #[tokio::test]
    async fn streaming_cascade_repairs_malformed_json_and_escalates_hallucinated_tool() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let req = json!({
            "model": "fast-model",
            "stream": true,
            "tools": [{ "type": "function", "function": { "name": "edit_file" } }],
            "messages": [{ "role": "tool", "content": "pub fn run() {\n    let x = 1;\n}" }]
        });

        // Case A: malformed trailing comma in fast SSE tool_call -> repaired in-flight on fast route.
        let (tx_a, rx_a) = tokio::sync::mpsc::channel(8);
        let sse_bad_json = concat!(
            "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"t1\",\"function\":{\"name\":\"edit_file\",\"arguments\":\"{\\\"old_string\\\":\\\"let x = 1;\\\",}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        tx_a.send(Zeroizing::new(sse_bad_json.as_bytes().to_vec()))
            .await
            .unwrap();
        drop(tx_a);

        let cfg = UpstreamOpenAiConfig {
            default_model: "frontier-model".to_string(),
            fast_model: Some("fast-model".to_string()),
            allow_loopback: true,
            ..UpstreamOpenAiConfig::default()
        };
        let (st_a, _, mut out_a, model_a, route_a, esc_a) = maybe_cascade_or_repair_openai_sse(
            "http://127.0.0.1:9/v1/chat/completions",
            &cfg,
            "t".to_string(),
            None,
            &req,
            "fast-model".to_string(),
            rx_a,
            200,
            "text/event-stream".to_string(),
        )
        .await
        .unwrap();
        assert_eq!(st_a, 200);
        assert_eq!(route_a, "fast");
        assert_eq!(model_a, "fast-model");
        assert!(!esc_a);
        let mut collected_a = String::new();
        while let Some(chunk) = out_a.recv().await {
            collected_a.push_str(&String::from_utf8_lossy(&chunk));
        }
        assert!(
            collected_a.contains(r#"\"old_string\":\"let x = 1;\""#),
            "expected repaired json in SSE: {collected_a}"
        );

        // Case B: hallucinated tool name -> drop fast stream and replay on default_model.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let req_text = String::from_utf8_lossy(&buf).to_string();
            assert!(
                req_text.contains("frontier-model"),
                "expected escalated model in upstream body: {req_text}"
            );
            let sse = "data: {\"id\":\"c2\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"safe\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let (tx_b, rx_b) = tokio::sync::mpsc::channel(8);
        let sse_halluc = concat!(
            "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"t1\",\"function\":{\"name\":\"ghost_tool\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        tx_b.send(Zeroizing::new(sse_halluc.as_bytes().to_vec()))
            .await
            .unwrap();
        drop(tx_b);

        let url = format!("http://{addr}/v1/chat/completions");
        let (st_b, _, mut out_b, model_b, route_b, esc_b) = maybe_cascade_or_repair_openai_sse(
            &url,
            &cfg,
            "t".to_string(),
            None,
            &req,
            "fast-model".to_string(),
            rx_b,
            200,
            "text/event-stream".to_string(),
        )
        .await
        .unwrap();
        assert_eq!(st_b, 200);
        assert_eq!(route_b, "standard");
        assert_eq!(model_b, "frontier-model");
        assert!(esc_b);
        let mut collected_b = String::new();
        while let Some(chunk) = out_b.recv().await {
            collected_b.push_str(&String::from_utf8_lossy(&chunk));
        }
        assert!(collected_b.contains("safe"), "{collected_b}");
        let _ = srv.await;
    }

    #[test]
    fn expanded_zero_token_tool_call_fixers_and_responses_json_repair() {
        let edit_tools = json!([{
            "type": "function",
            "function": {
                "name": "edit_file",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "old_string": { "type": "string" },
                        "new_string": { "type": "string" }
                    }
                }
            }
        }]);

        // 1. Rust missing `use`
        let rs_use = json!({
            "tools": edit_tools,
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "1", "function": { "name": "read_file", "arguments": "{\"path\":\"src/lib.rs\"}" } }] },
                { "role": "tool", "content": "pub fn mk() -> HashMap<i32, i32> {\n    HashMap::new()\n}\n" },
                { "role": "tool", "content": "error[E0412]: cannot find type `HashMap` in this scope\n --> src/lib.rs:1:16\nhelp: consider importing this struct: `use std::collections::HashMap;`" }
            ]
        });
        let c1 = try_zero_token_tool_call_intercept(&rs_use, UsageDialect::OpenAi).expect("rust use");
        assert_eq!(c1.family, "rust_use_import_synth");
        assert!(c1.arguments["new_string"].as_str().unwrap().contains("use std::collections::HashMap;"));

        // 2. Rust missing `mut`
        let rs_mut = json!({
            "tools": edit_tools,
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "1", "function": { "name": "read_file", "arguments": "{\"path\":\"src/lib.rs\"}" } }] },
                { "role": "tool", "content": "pub fn inc() -> i32 {\n    let count = 0;\n    count += 1;\n    count\n}\n" },
                { "role": "tool", "content": "error[E0384]: cannot assign twice to immutable variable `count`\n --> src/lib.rs:3:5\nhelp: consider making this binding mutable: `mut count`" }
            ]
        });
        let c2 = try_zero_token_tool_call_intercept(&rs_mut, UsageDialect::OpenAi).expect("rust mut");
        assert_eq!(c2.family, "rust_mut_synth");
        assert!(c2.arguments["new_string"].as_str().unwrap().contains("let mut count = 0;"));

        // 3. Python missing stdlib import
        let py_imp = json!({
            "tools": edit_tools,
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "1", "function": { "name": "read_file", "arguments": "{\"path\":\"app.py\"}" } }] },
                { "role": "tool", "content": "def parse(s):\n    return json.loads(s)\n" },
                { "role": "tool", "content": "Traceback:\n  File \"app.py\", line 2, in parse\nNameError: name 'json' is not defined" }
            ]
        });
        let c3 = try_zero_token_tool_call_intercept(&py_imp, UsageDialect::OpenAi).expect("py import");
        assert_eq!(c3.family, "py_stdlib_import_synth");
        assert!(c3.arguments["new_string"].as_str().unwrap().contains("import json"));

        // 4. Go unused import
        let go_imp = json!({
            "tools": edit_tools,
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "1", "function": { "name": "read_file", "arguments": "{\"path\":\"main.go\"}" } }] },
                { "role": "tool", "content": "package main\nimport (\n    \"fmt\"\n    \"os\"\n)\nfunc main() { fmt.Println(\"hi\") }\n" },
                { "role": "tool", "content": "main.go:4:5: imported and not used: \"os\"" }
            ]
        });
        let c4 = try_zero_token_tool_call_intercept(&go_imp, UsageDialect::OpenAi).expect("go unused");
        assert_eq!(c4.family, "go_unused_import_synth");
        assert_eq!(c4.arguments["new_string"], "");

        // 5. OpenAI Responses `function_call` JSON repair
        let resp_req = json!({
            "tools": [{ "name": "edit_file" }],
            "input": [{ "type": "function_call_output", "output": "let x = 1;" }]
        });
        let mut resp_out = json!({
            "output": [{
                "type": "function_call",
                "name": "edit_file",
                "arguments": "{\"old_string\":\"let x = 1;\",}"
            }]
        });
        let (rep, ok) = repair_nonstream_tool_calls(&resp_req, &mut resp_out, UsageDialect::OpenAiResponses);
        assert_eq!(rep, 1);
        assert!(ok);
    }

    #[tokio::test]
    async fn large_rust_file_e0425_hits_zero_token_before_ast_folding() {
        let mut rust_src = String::from("// header\nuse std::fmt;\n\n");
        for i in 0..8 {
            rust_src.push_str(&format!("pub fn unrelated_{i}(x: i32) -> i32 {{\n"));
            for j in 0..10 {
                rust_src.push_str(&format!("    let _u{j} = x + {j};\n"));
            }
            rust_src.push_str("    x\n}\n\n");
        }
        rust_src.push_str("pub fn compute(value: i32) -> i32 {\n    let res = valu + 1;\n    res\n}\n");
        let err_line = rust_src
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains("valu + 1"))
            .unwrap()
            .0
            + 1;
        let rust_edited = rust_src.replace("let res = valu + 1;", "let res = value + 1;");

        let req = serde_json::to_vec(&json!({
            "model": "qwen4-35b-a3b",
            "tools": [{
                "type": "function",
                "function": {
                    "name": "edit_file",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "old_string": { "type": "string" },
                            "new_string": { "type": "string" }
                        }
                    }
                }
            }],
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "c1", "function": { "name": "read_file", "arguments": "{\"path\":\"src/lib.rs\"}" } }] },
                { "role": "tool", "content": rust_src },
                { "role": "assistant", "tool_calls": [{ "id": "c2", "function": { "name": "read_file", "arguments": "{\"path\":\"src/lib.rs\"}" } }] },
                { "role": "tool", "content": rust_edited },
                { "role": "assistant", "tool_calls": [{ "id": "c3", "function": { "name": "bash", "arguments": "{\"cmd\":\"cargo check\"}" } }] },
                { "role": "tool", "content": format!("error[E0425]: cannot find value `valu` in this scope\n --> src/lib.rs:{err_line}:15\nhelp: a local variable with a similar name exists: `value`") }
            ]
        }))
        .unwrap();

        let resp = crate::openai_proxy::handle_chat_completion(
            &req,
            &UpstreamOpenAiConfig::default(),
            crate::openai_proxy::PrivacyPolicy::strict_zdr(),
            crate::openai_proxy::ProxyRequestMeta {
                tenant_id: "t".to_string(),
                usage_ledger: None,
                auto_routing: true,
                concise: true,
                ..crate::openai_proxy::ProxyRequestMeta::default()
            },
        )
        .await
        .unwrap();
        assert!(resp.zero_token_hit, "expected 0-token hit before AST fold");
        assert_eq!(resp.status, 200);
    }

    #[tokio::test]
    async fn sse_early_abort_triggers_on_repetition_and_wrapper_rehydrates_compact_out() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = tokio::io::AsyncReadExt::read(&mut s, &mut buf).await;
                let body = "data: {\"id\":\"ok2\",\"choices\":[{\"delta\":{\"content\":\"clean standard\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });
        let cfg = UpstreamOpenAiConfig {
            default_model: "std".to_string(),
            fast_model: Some("fast".to_string()),
            allow_loopback: true,
            ..UpstreamOpenAiConfig::default()
        };
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let loop_text = "Stuck repeating output phrase here! ".repeat(5);
        tx.send(Zeroizing::new(
            format!("data: {{\"id\":\"bad\",\"choices\":[{{\"delta\":{{\"content\":\"{loop_text}\"}}}}]}}\n\n")
                .into_bytes(),
        ))
        .await
        .unwrap();
        // Deliberately keep tx open? No, close after sending so test never hangs if not aborted.
        drop(tx);
        let (_, _, mut out_rx, model, route, escalated) = maybe_cascade_or_transform_openai_sse(
            &format!("http://{addr}/v1/chat/completions"),
            &cfg,
            "t".to_string(),
            None,
            &json!({ "model": "fast", "messages": [{ "role": "user", "content": "hi" }] }),
            &json!({ "model": "fast", "messages": [{ "role": "user", "content": "hi" }] }),
            "fast".to_string(),
            rx,
            200,
            "text/event-stream".to_string(),
            crate::api_limits_v2::SseTransformFlags::default(),
        )
        .await
        .unwrap();
        assert!(escalated);
        assert_eq!(model, "std");
        assert_eq!(route, "standard");
        let chunk = out_rx.recv().await.unwrap();
        assert!(String::from_utf8_lossy(&chunk).contains("clean standard"));

        // Non-cascade SSE wrapper re-hydrates @L2 compact edit & batches unread sibling read.
        let req = json!({
            "tools": [{
                "type": "function",
                "function": {
                    "name": "edit_file",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "old_string": { "type": "string" },
                            "new_string": { "type": "string" }
                        }
                    }
                }
            }],
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r1", "function": { "name": "read_file", "arguments": "{\"path\":\"src/m.rs\"}" } }] },
                { "role": "tool", "content": "pub fn add(a: i32, b: i32) -> i32 {\n    let s = a - b;\n    s\n}" }
            ]
        });
        let (tx2, rx2) = tokio::sync::mpsc::channel(4);
        let delta = json!({
            "id": "w1",
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "e1",
                        "type": "function",
                        "function": {
                            "name": "edit_file",
                            "arguments": "{\"path\":\"src/m.rs\",\"old_string\":\"@L2\",\"new_string\":\"    let s = a + b;\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });
        tx2.send(Zeroizing::new(format!("data: {delta}\n\ndata: [DONE]\n\n").into_bytes()))
            .await
            .unwrap();
        drop(tx2);
        let mut wrx = wrap_openai_sse_tool_transform(
            req,
            "std".to_string(),
            rx2,
            crate::api_limits_v2::SseTransformFlags {
                compact_out: true,
                auto_propagate: false,
                enable_parallel_read_batch: false,
                auto_verify: false,
                repair_drift: false,
            },
        );
        let wchunk = wrx.recv().await.unwrap();
        assert!(String::from_utf8_lossy(&wchunk).contains("let s = a - b;"));
    }

    #[tokio::test]
    async fn wrap_openai_sse_tool_transform_preserves_upstream_usage_when_rewriting_tool_calls() {
        let req = json!({
            "tools": [{
                "type": "function",
                "function": {
                    "name": "edit_file",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "old_string": { "type": "string" },
                            "new_string": { "type": "string" }
                        }
                    }
                }
            }],
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"src/m.rs\"}" } }] },
                { "role": "tool", "tool_call_id": "r1", "content": "1|fn f() {\n2|    let s = a + b;\n3|}\n" }
            ]
        });
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let delta = json!({
            "id": "chatcmpl-u1",
            "object": "chat.completion.chunk",
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "tool_calls": [{
                        "index": 0,
                        "id": "e1",
                        "type": "function",
                        "function": {
                            "name": "edit_file",
                            "arguments": "{\"path\":\"src/m.rs\",\"old_string\":\"@L2\",\"new_string\":\"    let s = a - b;\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });
        let usage_chunk = json!({
            "id": "chatcmpl-u1",
            "object": "chat.completion.chunk",
            "choices": [],
            "usage": {
                "prompt_tokens": 1234,
                "completion_tokens": 56,
                "prompt_tokens_details": { "cached_tokens": 896 }
            }
        });
        tx.send(Zeroizing::new(format!("data: {delta}\n\n").into_bytes()))
            .await
            .unwrap();
        tx.send(Zeroizing::new(format!("data: {usage_chunk}\n\ndata: [DONE]\n\n").into_bytes()))
            .await
            .unwrap();
        drop(tx);
        let mut wrx = wrap_openai_sse_tool_transform(
            req,
            "std".to_string(),
            rx,
            crate::api_limits_v2::SseTransformFlags {
                compact_out: true,
                auto_propagate: false,
                enable_parallel_read_batch: false,
                auto_verify: false,
                repair_drift: false,
            },
        );
        let wchunk = wrx.recv().await.unwrap();
        let text = String::from_utf8_lossy(&wchunk);
        assert!(text.contains("let s = a - b;"), "{text}");
        assert!(text.contains("\"prompt_tokens\":1234"), "{text}");
        assert!(text.contains("\"completion_tokens\":56"), "{text}");
        assert!(text.contains("\"cached_tokens\":896"), "{text}");
    }

    #[test]
    fn rust_e0425_cannot_find_function_synthesizes_zero_token_fix() {
        let req = json!({
            "tools": [{
                "type": "function",
                "function": {
                    "name": "edit_file",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "old_string": { "type": "string" },
                            "new_string": { "type": "string" }
                        }
                    }
                }
            }],
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"src/app.rs\"}" } }] },
                { "role": "tool", "content": "fn compute_total(x: i32) -> i32 { x + 1 }\nfn run() { let _ = comput_total(5); }\n" },
                { "role": "assistant", "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"cargo check\"}" } }] },
                { "role": "tool", "content": "error[E0425]: cannot find function `comput_total` in this scope\n --> src/app.rs:2:20\nhelp: a function with a similar name exists: `compute_total`" }
            ]
        });
        let hit = try_zero_token_tool_call_intercept(&req, UsageDialect::OpenAi)
            .expect("expected E0425 function typo fix");
        let args_s = hit.arguments.to_string();
        assert!(args_s.contains("comput_total"), "{args_s}");
        assert!(args_s.contains("compute_total"), "{args_s}");
    }

    #[test]
    fn expanded_v4_zero_token_fixers_cover_rust_ts_python_and_json() {
        let tools = json!([{
            "type": "function",
            "function": {
                "name": "edit_file",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "old_string": { "type": "string" },
                        "new_string": { "type": "string" }
                    }
                }
            }
        }]);
        let run_case = |path: &str, file: &str, diag: &str| {
            let req = json!({
                "tools": tools,
                "messages": [
                    { "role": "assistant", "tool_calls": [{ "id": "r1", "function": { "name": "read_file", "arguments": json!({ "path": path }).to_string() } }] },
                    { "role": "tool", "content": file },
                    { "role": "assistant", "tool_calls": [{ "id": "c1", "function": { "name": "bash", "arguments": "{\"cmd\":\"check\"}" } }] },
                    { "role": "tool", "content": diag }
                ]
            });
            try_zero_token_tool_call_intercept(&req, UsageDialect::OpenAi)
        };

        let semi = run_case(
            "src/a.rs",
            "pub fn f() -> i32 {\n    42;\n}\n",
            "error[E0308]: mismatched types\n --> src/a.rs:2:5\nhelp: remove this semicolon to return this value",
        )
        .unwrap();
        assert_eq!(semi.family, "rust_remove_semicolon_synth");
        assert_eq!(semi.arguments["new_string"], "    42");

        let derive = run_case(
            "src/s.rs",
            "pub struct Foo {\n    x: i32,\n}\n",
            "error[E0277]: `Foo` doesn't implement `Debug`\n --> src/s.rs:1:1\nhelp: consider annotating `Foo` with `#[derive(Debug)]`",
        )
        .unwrap();
        assert_eq!(derive.family, "rust_derive_synth");
        assert!(derive.arguments["new_string"].as_str().unwrap().starts_with("#[derive(Debug)]"));

        let ts_prop = run_case(
            "src/u.ts",
            "export function get(u: { name: string }) {\n    return u.nmae;\n}\n",
            "src/u.ts(2,14): error TS2551: Property 'nmae' does not exist on type '{ name: string; }'. Did you mean 'name'?",
        )
        .unwrap();
        assert_eq!(ts_prop.family, "ts_prop_typo_synth");
        assert_eq!(ts_prop.arguments["new_string"], "    return u.name;");

        let ts_await = run_case(
            "src/p.ts",
            "async function run() {\n    const x = fetchData();\n    return x;\n}\n",
            "src/p.ts(2,11): error TS2322: Type 'Promise<string>' is not assignable to type 'string'.",
        )
        .unwrap();
        assert_eq!(ts_await.family, "ts_missing_await_synth");
        assert_eq!(ts_await.arguments["new_string"], "    const x = await fetchData();");

        let py_colon = run_case(
            "app.py",
            "def greet(name)\n    return name\n",
            "  File \"app.py\", line 1\n    def greet(name)\nSyntaxError: expected ':'",
        )
        .unwrap();
        assert_eq!(py_colon.family, "py_missing_colon_synth");
        assert_eq!(py_colon.arguments["new_string"], "def greet(name):");

        let json_tc = run_case(
            "cfg.json",
            "{\n  \"a\": 1,\n}",
            "parse error in cfg.json: trailing comma before closing brace",
        )
        .unwrap();
        assert_eq!(json_tc.family, "json_trailing_comma_synth");
        assert_eq!(json_tc.arguments["new_string"], "\n}");
    }

    #[test]
    fn detect_and_break_repeat_loop_catches_two_cycle_oscillation() {
        let mut req = json!({
            "messages": [
                { "role": "system", "content": "sys" },
                { "role": "tool", "content": "error[E0308]: expected i32, found u32" },
                { "role": "tool", "content": "error[E0308]: expected u32, found i32" },
                { "role": "tool", "content": "error[E0308]: expected i32, found u32" }
            ]
        });
        assert!(detect_and_break_repeat_loop(&mut req, UsageDialect::OpenAi));
        assert_eq!(req["messages"][0]["content"], "sys");
        assert_eq!(req["messages"][1]["content"], "error[E0308]: expected i32, found u32");
        let last = req["messages"][3]["content"].as_str().unwrap();
        assert!(last.contains("<conflict_oscillation>"), "{last}");
        assert!(!last.to_ascii_lowercase().contains("belnap"));
        assert!(!last.to_ascii_lowercase().contains("aessence"));
    }

    #[test]
    fn zero_token_tool_call_intercept_supports_trailing_user_fix_lookback() {
        let req_rs = json!({
            "tools": [{
                "type": "function",
                "function": {
                    "name": "edit_file",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "old_string": { "type": "string" },
                            "new_string": { "type": "string" }
                        },
                        "required": ["path", "old_string", "new_string"]
                    }
                }
            }],
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r0", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"src/app.rs\"}" } }] },
                { "role": "tool", "tool_call_id": "r0", "content": "pub fn compute_total(x: i32) -> i32 { x + 1 }\npub fn run() -> i32 { comput_total(5) }\n" },
                { "role": "assistant", "tool_calls": [{ "id": "b0", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"rustc --test src/app.rs\"}" } }] },
                { "role": "tool", "tool_call_id": "b0", "content": "error[E0425]: cannot find function `comput_total` in this scope\n --> src/app.rs:2:23\nhelp: a function with a similar name exists: `compute_total`" },
                { "role": "user", "content": "Fix the compile error in src/app.rs so tests pass. Call edit_file." }
            ]
        });
        let tc = try_zero_token_tool_call_intercept(&req_rs, UsageDialect::OpenAi)
            .expect("must intercept rust E0425 behind trailing user fix message");
        assert_eq!(tc.tool_name, "edit_file");
        assert!(tc.arguments["new_string"].as_str().unwrap().contains("compute_total"));

        let req_py = json!({
            "tools": req_rs["tools"].clone(),
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r0", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"src/bound.py\"}" } }] },
                { "role": "tool", "tool_call_id": "r0", "content": "def count_items(n):\n    total = 0\n    i = 0\n    while i < n:\n        total = total + 1\n        i = i + 1\n    return total\n" },
                { "role": "assistant", "tool_calls": [{ "id": "b0", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"python3 -m unittest\"}" } }] },
                { "role": "tool", "tool_call_id": "b0", "content": "FAILED src/bound.py::test_count_items\nE       assert 4 == 5" },
                { "role": "user", "content": "Fix the off-by-one bug in src/bound.py. Call edit_file." }
            ]
        });
        let tc_py = try_zero_token_tool_call_intercept(&req_py, UsageDialect::OpenAi)
            .expect("must intercept python off-by-one behind trailing user fix message");
        assert_eq!(tc_py.tool_name, "edit_file");
        assert!(tc_py.arguments["new_string"].as_str().unwrap().contains("while i <= n:"));
    }

    #[test]
    fn file_history_strips_local_hint_and_reads_all_anthropic_parallel_tool_results() {
        let req_oai = json!({
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"inventory_cli.py\"}" } }] },
                { "role": "tool", "tool_call_id": "r1", "content": "def main(argv):\n    raise NotImplementedError\n[local-hint: validate every invalid, boundary, and wrong-type input]" }
            ]
        });
        let found = find_all_file_contents_in_history_with_last(&req_oai, UsageDialect::OpenAi, "inventory_cli.py", true);
        assert_eq!(found.len(), 1);
        assert!(!found[0].contains("[local-hint:"), "hint leaked into file history: {}", found[0]);
        assert!(found[0].contains("raise NotImplementedError"));

        let req_anth = json!({
            "messages": [
                { "role": "assistant", "content": [
                    { "type": "tool_use", "id": "t1", "name": "read_file", "input": { "path": "a.py" } },
                    { "type": "tool_use", "id": "t2", "name": "read_file", "input": { "path": "b.py" } }
                ]},
                { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "t1", "content": "def a():\n    return 1\n" },
                    { "type": "tool_result", "tool_use_id": "t2", "content": "def b():\n    return 2\n[local-hint: check b]" }
                ]}
            ]
        });
        let fa = find_all_file_contents_in_history_with_last(&req_anth, UsageDialect::Anthropic, "a.py", true);
        let fb = find_all_file_contents_in_history_with_last(&req_anth, UsageDialect::Anthropic, "b.py", true);
        assert_eq!(fa.len(), 1);
        assert_eq!(fb.len(), 1);
        assert!(fa[0].contains("def a():"));
        assert!(fb[0].contains("def b():") && !fb[0].contains("[local-hint:"));
    }

    #[tokio::test]
    async fn sse_cascade_escalation_uses_optimized_payload_and_wraps_standard_tool_stream() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel::<String>();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&buf[..n]).to_string();
                let _ = seen_tx.send(req_str);
                let body = concat!(
                    "data: {\"id\":\"std1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"tc_1\",\"type\":\"function\",\"function\":{\"name\":\"edit_file\",\"arguments\":\"{\\\"path\\\":\\\"a.py\\\",\\\"old_string\\\":\\\"@L1-L2\\\",\\\"new_string\\\":\\\"def f():\\\\n    return 2\\\"}\"}}]}}]}\n\n",
                    "data: {\"id\":\"std1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                    "data: {\"id\":\"std1\",\"choices\":[],\"usage\":{\"prompt_tokens\":310,\"completion_tokens\":22,\"total_tokens\":332}}\n\n",
                    "data: [DONE]\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });
        let cfg = UpstreamOpenAiConfig {
            default_model: "std".to_string(),
            fast_model: Some("fast".to_string()),
            allow_loopback: true,
            ..UpstreamOpenAiConfig::default()
        };
        let orig_req = json!({
            "model": "fast",
            "tools": [
                { "type": "function", "function": { "name": "edit_file", "parameters": { "type": "object", "properties": { "path": { "type": "string" }, "old_string": { "type": "string" }, "new_string": { "type": "string" } } } } },
                { "type": "function", "function": { "name": "jira_search", "parameters": { "type": "object", "properties": {} } } }
            ],
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"a.py\"}" } }] },
                { "role": "tool", "tool_call_id": "r1", "content": "def f():\n    return 1\n" }
            ]
        });
        let opt_req = json!({
            "model": "fast",
            "enable_thinking": false,
            "chat_template_kwargs": { "thinking": false },
            "tools": [
                { "type": "function", "function": { "name": "edit_file", "parameters": { "type": "object", "properties": { "path": { "type": "string" }, "old_string": { "type": "string" }, "new_string": { "type": "string" } } } } }
            ],
            "messages": [
                { "role": "system", "content": "Be concise.\nIf uncertain or missing required context, output HALT_RESIDUAL(\"<short reason>\") instead of guessing." },
                { "role": "assistant", "tool_calls": [{ "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"a.py\"}" } }] },
                { "role": "tool", "tool_call_id": "r1", "content": "def f():\n    return 1\n" }
            ]
        });
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tx.send(Zeroizing::new(
            b"data: {\"id\":\"f1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"bad\",\"type\":\"function\",\"function\":{\"name\":\"hallucinated_tool\",\"arguments\":\"{}\"}}]}}]}\n\n".to_vec(),
        ))
        .await
        .unwrap();
        drop(tx);
        let flags = crate::api_limits_v2::SseTransformFlags {
            compact_out: true,
            auto_propagate: false,
            enable_parallel_read_batch: false,
            auto_verify: false,
            repair_drift: false,
        };
        let (_, _, mut out_rx, model, route, escalated) = maybe_cascade_or_transform_openai_sse(
            &format!("http://{addr}/v1/chat/completions"),
            &cfg,
            "t".to_string(),
            None,
            &orig_req,
            &opt_req,
            "fast".to_string(),
            rx,
            200,
            "text/event-stream".to_string(),
            flags,
        )
        .await
        .unwrap();
        assert!(escalated);
        assert_eq!(model, "std");
        assert_eq!(route, "standard");

        let sent_to_std = seen_rx.await.unwrap();
        assert!(!sent_to_std.contains("jira_search"), "expected pruned optimized payload: {sent_to_std}");
        assert!(!sent_to_std.contains("enable_thinking"), "expected thinking override stripped: {sent_to_std}");
        assert!(!sent_to_std.contains("chat_template_kwargs"), "expected chat_template_kwargs stripped: {sent_to_std}");
        assert!(!sent_to_std.contains("HALT_RESIDUAL("), "expected SSA abstention directive stripped: {sent_to_std}");

        let mut combined = String::new();
        while let Some(c) = out_rx.recv().await {
            combined.push_str(&String::from_utf8_lossy(&c));
        }
        assert!(combined.contains("return 1"), "expected @L1-L2 rehydration on escalated stream: {combined}");
        assert!(combined.contains("\"prompt_tokens\":310"), "expected honest usage preserved: {combined}");
    }

    #[tokio::test]
    async fn sse_cascade_accepts_large_valid_fast_tool_call_above_16kb_without_false_escalation() {
        let cfg = UpstreamOpenAiConfig {
            default_model: "std".to_string(),
            fast_model: Some("fast".to_string()),
            allow_loopback: true,
            ..UpstreamOpenAiConfig::default()
        };
        let orig_req = json!({
            "model": "fast",
            "tools": [
                { "type": "function", "function": { "name": "write_file", "parameters": { "type": "object", "properties": { "path": { "type": "string" }, "content": { "type": "string" } } } } }
            ],
            "messages": [{ "role": "user", "content": "Write helper.py" }]
        });
        let (tx, rx) = tokio::sync::mpsc::channel(256);
        tx.send(Zeroizing::new(
            b"data: {\"id\":\"f_big\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"tc_big\",\"type\":\"function\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"helper.py\\\",\\\"content\\\":\\\"\"}}]}}]}\n\n".to_vec(),
        ))
        .await
        .unwrap();
        let mut total_bytes = 0usize;
        for i in 0..200 {
            let chunk = format!(
                "data: {{\"id\":\"f_big\",\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"function\":{{\"arguments\":\"x{i} = {i}\\\\n\"}}}}]}}}}]}}\n\n"
            );
            total_bytes += chunk.len();
            tx.send(Zeroizing::new(chunk.into_bytes())).await.unwrap();
        }
        assert!(total_bytes > 20_000, "fixture must exceed old 16KB probe cap: {total_bytes}");
        tx.send(Zeroizing::new(
            b"data: {\"id\":\"f_big\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n".to_vec(),
        ))
        .await
        .unwrap();
        tx.send(Zeroizing::new(
            b"data: {\"id\":\"f_big\",\"choices\":[],\"usage\":{\"prompt_tokens\":500,\"completion_tokens\":125,\"total_tokens\":625}}\n\n".to_vec(),
        ))
        .await
        .unwrap();
        tx.send(Zeroizing::new(b"data: [DONE]\n\n".to_vec())).await.unwrap();
        drop(tx);

        let flags = crate::api_limits_v2::SseTransformFlags {
            compact_out: true,
            auto_propagate: false,
            enable_parallel_read_batch: false,
            auto_verify: false,
            repair_drift: false,
        };
        let (_, _, mut out_rx, model, route, escalated) = maybe_cascade_or_transform_openai_sse(
            "http://127.0.0.1:9/v1/chat/completions",
            &cfg,
            "t".to_string(),
            None,
            &orig_req,
            &orig_req,
            "fast".to_string(),
            rx,
            200,
            "text/event-stream".to_string(),
            flags,
        )
        .await
        .unwrap();
        assert!(!escalated, "valid >16KB fast tool call must not escalate");
        assert_eq!(model, "fast");
        assert_eq!(route, "fast");
        let mut combined = String::new();
        while let Some(c) = out_rx.recv().await {
            combined.push_str(&String::from_utf8_lossy(&c));
        }
        assert!(combined.contains("\"completion_tokens\":125"), "{combined}");
    }

    #[test]
    fn transform_openai_calls_snaps_drifted_edit_before_verify_and_tracks_followup_edits() {
        let req = json!({
            "tools": [
                { "type": "function", "function": { "name": "edit_file", "parameters": { "type": "object", "properties": { "path": { "type": "string" }, "old_string": { "type": "string" }, "new_string": { "type": "string" } } } } }
            ],
            "messages": [
                { "role": "user", "content": "Fix greet.py" },
                { "role": "assistant", "tool_calls": [{ "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"greet.py\"}" } }] },
                { "role": "tool", "tool_call_id": "r1", "content": "def greet(name):\n    return 'hi ' + name\n" }
            ]
        });
        let declared = collect_declared_tool_names(&req);
        let corpus = collect_prior_tool_corpus(&req, UsageDialect::OpenAi);
        let modified = collect_modified_paths_in_history(&req, UsageDialect::OpenAi);
        let mut calls = vec![SseToolAccum {
            id: "e1".to_string(),
            name: "edit_file".to_string(),
            arguments: json!({
                "path": "greet.py",
                "old_string": "        return 'hi ' + name",
                "new_string": "        return 'hello ' + name"
            })
            .to_string(),
        }];
        let flags = crate::api_limits_v2::SseTransformFlags {
            compact_out: false,
            auto_propagate: false,
            enable_parallel_read_batch: false,
            auto_verify: false,
            repair_drift: true,
        };
        let (changed, all_valid) = transform_openai_calls(
            &req,
            "s1",
            "fast",
            &mut calls,
            flags,
            &declared,
            &corpus,
            &modified,
        );
        assert!(changed && all_valid, "drifted edit should snap before verify: changed={changed} valid={all_valid} args={}", calls[0].arguments);
        assert!(calls[0].arguments.contains("    return 'hello ' + name"), "{}", calls[0].arguments);

        // Follow-up edit referencing text produced by a prior edit_file passes corpus grounding.
        let req_followup = json!({
            "tools": [
                { "type": "function", "function": { "name": "edit_file", "parameters": { "type": "object", "properties": { "path": { "type": "string" }, "old_string": { "type": "string" }, "new_string": { "type": "string" } } } } }
            ],
            "messages": [
                { "role": "user", "content": "Update greet.py again" },
                { "role": "assistant", "tool_calls": [{ "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"greet.py\"}" } }] },
                { "role": "tool", "tool_call_id": "r1", "content": "def greet(name):\n    return 'hi ' + name\n" },
                { "role": "assistant", "tool_calls": [{ "id": "e1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"greet.py\",\"old_string\":\"    return 'hi ' + name\",\"new_string\":\"    return 'welcome ' + name\"}" } }] },
                { "role": "tool", "tool_call_id": "e1", "content": "ok" }
            ]
        });
        let declared_f = collect_declared_tool_names(&req_followup);
        let corpus_f = collect_prior_tool_corpus(&req_followup, UsageDialect::OpenAi);
        let modified_f = collect_modified_paths_in_history(&req_followup, UsageDialect::OpenAi);
        assert!(verify_tool_call_args_against_request(
            "edit_file",
            &json!({"path":"greet.py","old_string":"    return 'welcome ' + name","new_string":"    return 'yo ' + name"}).to_string(),
            &declared_f,
            &corpus_f,
            &modified_f,
        ));
    }

    #[test]
    fn transform_openai_calls_rejects_unmodified_broken_write_file_draft() {
        let req = json!({
            "tools": [
                { "type": "function", "function": { "name": "write_file", "parameters": { "type": "object", "properties": { "path": { "type": "string" }, "content": { "type": "string" } } } } }
            ],
            "messages": [{ "role": "user", "content": "Write bad.py" }]
        });
        let declared = collect_declared_tool_names(&req);
        let corpus = collect_prior_tool_corpus(&req, UsageDialect::OpenAi);
        let modified = collect_modified_paths_in_history(&req, UsageDialect::OpenAi);
        let mut calls = vec![SseToolAccum {
            id: "w1".to_string(),
            name: "write_file".to_string(),
            arguments: json!({ "path": "bad.py", "content": "def f(\n    return 1\n" }).to_string(),
        }];
        let flags = crate::api_limits_v2::SseTransformFlags {
            compact_out: false,
            auto_propagate: false,
            enable_parallel_read_batch: false,
            auto_verify: false,
            repair_drift: false,
        };
        let (changed, all_valid) = transform_openai_calls(
            &req,
            "s2",
            "fast",
            &mut calls,
            flags,
            &declared,
            &corpus,
            &modified,
        );
        assert!(!changed && !all_valid, "broken unmodified write_file must fail semantic draft check");
    }
}
