//! Next-generation physical-limit API primitives (strictly volatile RAM, `#![forbid(unsafe_code)]`):
//! 1. Automatic KV-Prefix Stabilizer (`X-Agd-Stabilize-Prefix: true`)
//! 2. Pre-flight cross-file contract conflict gate (`X-Agd-Epistemic-Guard: true`, opaque `<contract_conflict>`)
//! 3. Deterministic multi-site symbol-rename propagation (`X-Agd-Auto-Propagate: true`)
//! 4. Streaming SSE parity (`tool_use` / `function_call` transforms) & mid-stream repetition detector

use std::collections::BTreeMap;

use aessence::code_epistemology::{
    ContractStatus, check_belnap_contracts, verify_completion_syntax,
};
use serde_json::{Value, json};
use tokio::sync::mpsc::Receiver;
use zeroize::Zeroizing;

use crate::api_limits::{maybe_batch_parallel_reads, rehydrate_compact_edit_tool_calls};
use crate::openai_proxy::UsageDialect;

const MAX_VOLATILE_LINE_LEN: usize = 160;
const MAX_SNIPPET_COUNT: usize = 8;
const MAX_SNIPPET_TOTAL_CHARS: usize = 48_000;
const MAX_CONFLICT_FINDINGS: usize = 3;
const MAX_PROPAGATED_FILES: usize = 32;
const MAX_MATCH_LINES_PER_FILE: usize = 12;
const REPETITION_WINDOW_CHARS: usize = 32;

/// Controls which zero-extra-TTFT tool-call transforms run on streaming SSE responses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SseTransformFlags {
    pub compact_out: bool,
    pub auto_propagate: bool,
    pub enable_parallel_read_batch: bool,
    pub auto_verify: bool,
    pub repair_drift: bool,
}

impl SseTransformFlags {
    pub fn any(self) -> bool {
        self.compact_out
            || self.auto_propagate
            || self.enable_parallel_read_batch
            || self.auto_verify
            || self.repair_drift
    }
}

fn contains_iso_datetime(line: &str) -> bool {
    let b = line.as_bytes();
    if b.len() < 16 {
        return false;
    }
    for i in 0..=b.len() - 16 {
        // Match YYYY-MM-DDTHH:MM (or space separator).
        let is_digit = |idx: usize| b[idx].is_ascii_digit();
        if is_digit(i)
            && is_digit(i + 1)
            && is_digit(i + 2)
            && is_digit(i + 3)
            && b[i + 4] == b'-'
            && is_digit(i + 5)
            && is_digit(i + 6)
            && b[i + 7] == b'-'
            && is_digit(i + 8)
            && is_digit(i + 9)
            && matches!(b[i + 10], b'T' | b't' | b' ')
            && is_digit(i + 11)
            && is_digit(i + 12)
            && b[i + 13] == b':'
            && is_digit(i + 14)
            && is_digit(i + 15)
        {
            return true;
        }
    }
    false
}

fn is_volatile_meta_line(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() || t.len() > MAX_VOLATILE_LINE_LEN {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    const PREFIXES: &[&str] = &[
        "current time:",
        "current date:",
        "timestamp:",
        "date:",
        "request id:",
        "session id:",
        "gitstatus:",
        "git status:",
        "current open files:",
        "active file:",
        "cursor line:",
    ];
    PREFIXES.iter().any(|p| lower.starts_with(p)) || contains_iso_datetime(t)
}

fn extract_volatile_tagged_blocks(text: &mut String, extracted: &mut Vec<String>) -> bool {
    const TAGS: &[&str] = &[
        "git_status",
        "open_files",
        "ide_state",
        "cursor_position",
        "current_file",
    ];
    let mut changed = false;
    for tag in TAGS {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        while let Some(start) = text.find(&open) {
            let after_open = start + open.len();
            let Some(rel_end) = text[after_open..].find(&close) else {
                break;
            };
            let end = after_open + rel_end + close.len();
            let block = text[start..end].trim().to_string();
            if !block.is_empty() && block.len() <= 4_096 {
                extracted.push(block);
                text.replace_range(start..end, "");
                changed = true;
            } else {
                break;
            }
        }
    }
    changed
}

fn sort_required_arrays(v: &mut Value) {
    match v {
        Value::Object(map) => {
            if let Some(Value::Array(req)) = map.get_mut("required")
                && req.iter().all(Value::is_string)
            {
                req.sort_by(|a, b| a.as_str().unwrap_or("").cmp(b.as_str().unwrap_or("")));
            }
            for child in map.values_mut() {
                sort_required_arrays(child);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                sort_required_arrays(item);
            }
        }
        _ => {}
    }
}

fn tool_name_of(tool: &Value) -> &str {
    tool.pointer("/function/name")
        .and_then(Value::as_str)
        .or_else(|| tool.get("name").and_then(Value::as_str))
        .unwrap_or("")
}

fn extract_volatile_lines(text: &mut String, extracted: &mut Vec<String>) -> bool {
    let mut changed = extract_volatile_tagged_blocks(text, extracted);
    let mut kept = Vec::new();
    for line in text.lines() {
        if is_volatile_meta_line(line) {
            extracted.push(line.trim().to_string());
            changed = true;
        } else {
            kept.push(line);
        }
    }
    if changed {
        *text = kept.join("\n");
    }
    changed
}

fn append_to_last_user_message(req_json: &mut Value, block: &str, marker: &str, dialect: UsageDialect) {
    let items = match dialect {
        UsageDialect::OpenAiResponses => req_json.get_mut("input").and_then(Value::as_array_mut),
        _ => req_json.get_mut("messages").and_then(Value::as_array_mut),
    };
    let Some(items) = items else {
        return;
    };
    let Some(last_user) = items
        .iter_mut()
        .rev()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
    else {
        return;
    };
    match last_user.get_mut("content") {
        Some(Value::String(s)) => {
            if !s.contains(marker) {
                if !s.is_empty() {
                    s.push_str("\n\n");
                }
                s.push_str(block);
            }
        }
        Some(Value::Array(blocks)) => {
            let already = blocks.iter().any(|b| {
                b.get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.contains(marker))
            });
            if !already {
                let kind = if dialect == UsageDialect::OpenAiResponses {
                    "input_text"
                } else {
                    "text"
                };
                blocks.push(json!({ "type": kind, "text": block }));
            }
        }
        _ => {}
    }
}

/// 1. Automatic KV-Prefix Stabilizer:
///    - Deterministically sorts `tools[]` by name and any nested `required` string arrays.
///    - Hoists volatile single-line timestamps / request IDs / session IDs out of `system` /
///      `instructions` into a trailing `[session_meta]` block on the final `user` message.
///
/// Returns `true` if the request was modified.
pub fn stabilize_kv_prefix(req_json: &mut Value, dialect: UsageDialect) -> bool {
    let mut modified = false;

    if let Some(Value::Array(tools)) = req_json.get_mut("tools") {
        let orig_order: Vec<String> = tools.iter().map(|t| tool_name_of(t).to_string()).collect();
        tools.sort_by(|a, b| tool_name_of(a).cmp(tool_name_of(b)));
        let new_order: Vec<String> = tools.iter().map(|t| tool_name_of(t).to_string()).collect();
        if orig_order != new_order {
            modified = true;
        }
        for tool in tools.iter_mut() {
            let before = tool.clone();
            sort_required_arrays(tool);
            if *tool != before {
                modified = true;
            }
        }
    }

    let already_has_meta = {
        let items = match dialect {
            UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array),
            _ => req_json.get("messages").and_then(Value::as_array),
        };
        items.is_some_and(|arr| {
            arr.iter()
                .rev()
                .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
                .is_some_and(|m| m.to_string().contains("[session_meta]"))
        })
    };

    if !already_has_meta {
        let mut volatile = Vec::new();
        match dialect {
            UsageDialect::OpenAi => {
                if let Some(Value::Array(msgs)) = req_json.get_mut("messages") {
                    for m in msgs.iter_mut() {
                        if !matches!(
                            m.get("role").and_then(Value::as_str),
                            Some("system" | "developer")
                        ) {
                            continue;
                        }
                        if let Some(Value::String(s)) = m.get_mut("content")
                            && extract_volatile_lines(s, &mut volatile)
                        {
                            modified = true;
                        } else if let Some(Value::Array(blocks)) = m.get_mut("content") {
                            for b in blocks.iter_mut() {
                                if let Some(Value::String(s)) = b.get_mut("text")
                                    && extract_volatile_lines(s, &mut volatile)
                                {
                                    modified = true;
                                }
                            }
                        }
                    }
                }
            }
            UsageDialect::Anthropic => {
                if let Some(sys) = req_json.get_mut("system") {
                    match sys {
                        Value::String(s) => {
                            if extract_volatile_lines(s, &mut volatile) {
                                modified = true;
                            }
                        }
                        Value::Array(blocks) => {
                            for b in blocks.iter_mut() {
                                if let Some(Value::String(s)) = b.get_mut("text")
                                    && extract_volatile_lines(s, &mut volatile)
                                {
                                    modified = true;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            UsageDialect::OpenAiResponses => {
                if let Some(Value::String(s)) = req_json.get_mut("instructions")
                    && extract_volatile_lines(s, &mut volatile)
                {
                    modified = true;
                }
            }
        }

        if !volatile.is_empty() {
            let block = format!("[session_meta]\n{}", volatile.join("\n"));
            append_to_last_user_message(req_json, &block, "[session_meta]", dialect);
        }
    }

    modified
}

fn infer_file_hint(text: &str) -> Option<&'static str> {
    if text.contains("fn ") && (text.contains("->") || text.contains("pub fn ") || text.contains('{'))
    {
        Some("ctx.rs")
    } else if text.contains("def ") && text.contains(':') {
        Some("ctx.py")
    } else if text.contains("function ") || text.contains("export ") {
        Some("ctx.ts")
    } else if text.contains("func ") && text.contains('{') {
        Some("ctx.go")
    } else {
        None
    }
}

fn extract_path_from_prev_call(prev_item: &Value) -> Option<String> {
    // OpenAI Chat assistant.tool_calls[].function.arguments
    if let Some(tcs) = prev_item.get("tool_calls").and_then(Value::as_array) {
        for tc in tcs {
            if let Some(args_str) = tc.pointer("/function/arguments").and_then(Value::as_str)
                && let Ok(v) = serde_json::from_str::<Value>(args_str)
                && let Some(p) = ["path", "file_path", "filename"]
                    .into_iter()
                    .find_map(|k| v.get(k).and_then(Value::as_str))
            {
                return Some(p.to_string());
            }
        }
    }
    // Anthropic assistant.content[].tool_use.input
    if let Some(blocks) = prev_item.get("content").and_then(Value::as_array) {
        for b in blocks {
            if b.get("type").and_then(Value::as_str) == Some("tool_use")
                && let Some(p) = ["path", "file_path", "filename"]
                    .into_iter()
                    .find_map(|k| b.pointer(&format!("/input/{k}")).and_then(Value::as_str))
            {
                return Some(p.to_string());
            }
        }
    }
    // OpenAI Responses function_call.arguments
    if prev_item.get("type").and_then(Value::as_str) == Some("function_call")
        && let Some(args_str) = prev_item.get("arguments").and_then(Value::as_str)
        && let Ok(v) = serde_json::from_str::<Value>(args_str)
        && let Some(p) = ["path", "file_path", "filename"]
            .into_iter()
            .find_map(|k| v.get(k).and_then(Value::as_str))
    {
        return Some(p.to_string());
    }
    None
}

fn is_test_path(path: &str) -> bool {
    let pl = path.to_ascii_lowercase();
    let base = pl.rsplit('/').next().unwrap_or(&pl);
    pl.starts_with("tests/")
        || pl.contains("/tests/")
        || base.starts_with("test_")
        || base.ends_with("_test.py")
        || base.ends_with("_test.rs")
        || base.ends_with("_test.go")
}

fn collect_named_files_in_history(req_json: &Value, dialect: UsageDialect) -> Vec<(String, String)> {
    let items = match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array),
        _ => req_json.get("messages").and_then(Value::as_array),
    };
    let Some(items) = items else {
        return Vec::new();
    };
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
                | "list_files"
                | "ls"
                | "list_dir"
                | "glob"
                | "find_files"
                | "grep"
        )
    };
    let extract_path_str = |raw: &Value| -> Option<String> {
        ["path", "file_path", "filename"]
            .into_iter()
            .find_map(|k| raw.get(k).and_then(Value::as_str))
            .map(|p| p.strip_prefix("./").unwrap_or(p).to_string())
    };
    let mut call_meta: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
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

    let mut by_path: BTreeMap<String, String> = BTreeMap::new();
    for (idx, item) in items.iter().enumerate() {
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
            let Some(txt) = text else {
                continue;
            };
            if txt.lines().count() < 2 {
                continue;
            }
            if let Some(cid) = call_id
                && let Some((name, opt_path)) = call_meta.get(cid)
            {
                if is_non_file_name(name) {
                    continue;
                }
                if is_read_name(name)
                    && let Some(p) = opt_path
                    && !p.is_empty()
                {
                    by_path.insert(p.clone(), txt.to_string());
                    continue;
                }
            }
            if idx > 0
                && let Some(path) = extract_path_from_prev_call(&items[idx - 1])
                && !path.is_empty()
            {
                by_path.insert(path, txt.to_string());
            }
        }
    }
    by_path.into_iter().collect()
}

/// 2. Pre-Flight Cross-File Contract Conflict Gate (`0` KV-cache prefix breaks).
///
/// Emits a compact opaque `<contract_conflict>` block when cross-file contradictions exist.
/// Returns the number of contradiction findings injected.
pub fn inject_contract_conflict_warning(req_json: &mut Value, dialect: UsageDialect) -> usize {
    let items_opt = match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array),
        _ => req_json.get("messages").and_then(Value::as_array),
    };
    let Some(items) = items_opt else {
        return 0;
    };
    if items
        .iter()
        .rev()
        .take(3)
        .any(|m| m.to_string().contains("<contract_conflict>"))
    {
        return 0;
    }

    let mut snippets: Vec<(String, String)> = Vec::new();
    let mut total_chars = 0usize;
    for (idx, item) in items.iter().enumerate() {
        if snippets.len() >= MAX_SNIPPET_COUNT || total_chars >= MAX_SNIPPET_TOTAL_CHARS {
            break;
        }
        let role = item.get("role").and_then(Value::as_str).unwrap_or("");
        let mtype = item.get("type").and_then(Value::as_str).unwrap_or("");
        let raw_opt = if role == "tool" {
            item.get("content").and_then(Value::as_str)
        } else if mtype == "function_call_output" {
            item.get("output").and_then(Value::as_str)
        } else if role == "user" {
            if let Some(s) = item.get("content").and_then(Value::as_str) {
                Some(s)
            } else {
                item.get("content")
                    .and_then(Value::as_array)
                    .and_then(|blocks| {
                        blocks
                            .iter()
                            .rev()
                            .find(|b| {
                                b.get("type").and_then(Value::as_str) == Some("tool_result")
                            })
                            .and_then(|b| b.get("content").and_then(Value::as_str))
                    })
            }
        } else {
            None
        };
        let Some(txt) = raw_opt else {
            continue;
        };
        let Some(inferred) = infer_file_hint(txt) else {
            continue;
        };
        if total_chars + txt.len() > MAX_SNIPPET_TOTAL_CHARS {
            continue;
        }
        let name = if idx > 0 {
            extract_path_from_prev_call(&items[idx - 1])
                .unwrap_or_else(|| format!("file_{idx}_{inferred}"))
        } else {
            format!("file_{idx}_{inferred}")
        };
        total_chars += txt.len();
        snippets.push((name, txt.to_string()));
    }
    if snippets.is_empty() {
        return 0;
    }

    let refs: Vec<(&str, &str)> = snippets
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect();
    let report = check_belnap_contracts(&refs);
    let contradictions: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.status == ContractStatus::Contradiction)
        .take(MAX_CONFLICT_FINDINGS)
        .collect();
    if contradictions.is_empty() {
        return 0;
    }

    let mut lines = vec!["<contract_conflict>".to_string()];
    for f in &contradictions {
        let locs = if f.locations.is_empty() {
            String::new()
        } else {
            format!(" [{}]", f.locations.join(", "))
        };
        lines.push(format!("- `{}`: {}{}", f.symbol, f.detail, locs));
    }
    lines.push("</contract_conflict>".to_string());
    let warning = lines.join("\n");

    // Append forward-only to the final tool output if present, else final user message.
    let appended = match dialect {
        UsageDialect::OpenAi => req_json
            .get_mut("messages")
            .and_then(Value::as_array_mut)
            .and_then(|msgs| {
                msgs.iter_mut()
                    .rev()
                    .find(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
            })
            .and_then(|m| m.get_mut("content"))
            .and_then(|c| {
                if let Value::String(s) = c {
                    s.push_str("\n\n");
                    s.push_str(&warning);
                    Some(())
                } else {
                    None
                }
            })
            .is_some(),
        UsageDialect::Anthropic => req_json
            .get_mut("messages")
            .and_then(Value::as_array_mut)
            .and_then(|msgs| {
                for m in msgs.iter_mut().rev() {
                    if let Some(Value::Array(blocks)) = m.get_mut("content")
                        && let Some(tr) = blocks.iter_mut().rev().find(|b| {
                            b.get("type").and_then(Value::as_str) == Some("tool_result")
                        })
                        && let Some(Value::String(s)) = tr.get_mut("content")
                    {
                        s.push_str("\n\n");
                        s.push_str(&warning);
                        return Some(());
                    }
                }
                None
            })
            .is_some(),
        UsageDialect::OpenAiResponses => req_json
            .get_mut("input")
            .and_then(Value::as_array_mut)
            .and_then(|items| {
                items.iter_mut().rev().find(|i| {
                    i.get("type").and_then(Value::as_str) == Some("function_call_output")
                })
            })
            .and_then(|i| i.get_mut("output"))
            .and_then(|o| {
                if let Value::String(s) = o {
                    s.push_str("\n\n");
                    s.push_str(&warning);
                    Some(())
                } else {
                    None
                }
            })
            .is_some(),
    };

    if !appended {
        append_to_last_user_message(req_json, &warning, "<contract_conflict>", dialect);
    }

    contradictions.len()
}

fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn is_generic_ident(ident: &str) -> bool {
    matches!(
        ident,
        "init" | "main" | "test" | "data" | "item" | "value" | "result" | "error" | "index" | "count"
    )
}

fn tokenize_idents(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, ch) in s.char_indices() {
        if is_ident_char(ch) {
            if start.is_none() {
                start = Some(i);
            }
        } else if let Some(st) = start.take() {
            out.push(&s[st..i]);
        }
    }
    if let Some(st) = start {
        out.push(&s[st..]);
    }
    out
}

fn is_definition_snippet(s: &str) -> bool {
    const DEF_MARKERS: &[&str] = &[
        "fn ", "def ", "function ", "func ", "struct ", "class ", "type ",
    ];
    DEF_MARKERS.iter().any(|m| s.contains(m))
}

fn detect_single_symbol_rename(old_s: &str, new_s: &str) -> Option<(String, String)> {
    if !is_definition_snippet(old_s) || old_s == new_s {
        return None;
    }
    let old_toks = tokenize_idents(old_s);
    let new_toks = tokenize_idents(new_s);
    if old_toks.len() != new_toks.len() || old_toks.is_empty() {
        return None;
    }
    let mut diff: Option<(&str, &str)> = None;
    for (a, b) in old_toks.iter().zip(new_toks.iter()) {
        if a != b {
            if diff.is_some() {
                return None;
            }
            diff = Some((a, b));
        }
    }
    let (old_id, new_id) = diff?;
    if old_id.len() < 4
        || new_id.len() < 4
        || is_generic_ident(old_id)
        || is_generic_ident(new_id)
        || old_id.starts_with(|c: char| c.is_ascii_digit())
        || new_id.starts_with(|c: char| c.is_ascii_digit())
    {
        return None;
    }
    // Verify structural equality outside the single renamed identifier.
    if old_s.replace(old_id, new_id) != new_s {
        return None;
    }
    Some((old_id.to_string(), new_id.to_string()))
}

fn is_comment_line(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("//") || t.starts_with('#') || t.starts_with("/*") || t.starts_with('*')
}

fn replace_whole_word(line: &str, old_id: &str, new_id: &str) -> Option<String> {
    let mut out = String::with_capacity(line.len() + 16);
    let mut i = 0usize;
    let mut changed = false;
    while let Some(rel) = line[i..].find(old_id) {
        let start = i + rel;
        let end = start + old_id.len();
        let left_ok = start == 0
            || !line[..start]
                .chars()
                .last()
                .is_some_and(is_ident_char);
        let right_ok = end == line.len()
            || !line[end..].chars().next().is_some_and(is_ident_char);
        out.push_str(&line[i..start]);
        if left_ok && right_ok {
            out.push_str(new_id);
            changed = true;
        } else {
            out.push_str(old_id);
        }
        i = end;
    }
    if changed {
        out.push_str(&line[i..]);
        Some(out)
    } else {
        None
    }
}

fn is_skip_tests_prompt(req_json: &Value, dialect: UsageDialect) -> bool {
    crate::api_limits_v9::first_user_text(req_json, dialect).is_some_and(|u| {
        let ul = u.to_ascii_lowercase();
        ul.contains("do not edit the test") || ul.contains("do not change the test")
    })
}

fn verify_patched_syntax(path: &str, patched: &str) -> bool {
    let lang = path.rsplit('.').next().unwrap_or("txt");
    if matches!(
        lang,
        "rs" | "py" | "ts" | "tsx" | "js" | "jsx" | "go" | "java" | "c" | "h" | "cpp"
    ) {
        verify_completion_syntax(&format!("```{lang}\n{patched}\n```")).ok
    } else {
        true
    }
}

fn module_stem_of(path: &str) -> Option<String> {
    let p = path.strip_prefix("./").unwrap_or(path);
    let base = p.rsplit('/').next().unwrap_or(p);
    let stem = base
        .strip_suffix(".py")
        .or_else(|| base.strip_suffix(".rs"))?;
    if stem.is_empty() || !stem.chars().all(is_ident_char) {
        return None;
    }
    Some(stem.to_string())
}

fn extract_top_level_defs(text: &str, is_py: bool) -> std::collections::BTreeSet<String> {
    let mut defs = std::collections::BTreeSet::new();
    for line in text.lines() {
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        let rest = if is_py {
            line.strip_prefix("def ")
                .or_else(|| line.strip_prefix("async def "))
                .or_else(|| line.strip_prefix("class "))
        } else {
            line.strip_prefix("pub fn ")
                .or_else(|| line.strip_prefix("pub async fn "))
                .or_else(|| line.strip_prefix("pub struct "))
                .or_else(|| line.strip_prefix("pub enum "))
        };
        if let Some(r) = rest {
            let sym: String = r.chars().take_while(|c| is_ident_char(*c)).collect();
            if sym.len() >= 3 && !is_generic_ident(&sym) {
                defs.insert(sym);
            }
        }
    }
    defs
}

fn collect_moved_symbols_from_batch(
    edits: &[(String, String, String)],
    writes: &[(String, String)],
) -> Vec<(String, String, String)> {
    // Returns Vec<(old_mod, new_mod, sym)> for Python/Rust top-level symbols removed from one file
    // and defined in another file in the same response batch.
    let mut removed: Vec<(String, String, bool)> = Vec::new();
    let mut added: Vec<(String, String, bool)> = Vec::new();
    for (path, old_s, new_s) in edits {
        let is_py = path.ends_with(".py");
        let is_rs = path.ends_with(".rs");
        if !is_py && !is_rs {
            continue;
        }
        let old_defs = extract_top_level_defs(old_s, is_py);
        let new_defs = extract_top_level_defs(new_s, is_py);
        for sym in old_defs.difference(&new_defs) {
            removed.push((path.clone(), sym.clone(), is_py));
        }
        for sym in new_defs.difference(&old_defs) {
            added.push((path.clone(), sym.clone(), is_py));
        }
    }
    for (path, content) in writes {
        let is_py = path.ends_with(".py");
        let is_rs = path.ends_with(".rs");
        if !is_py && !is_rs {
            continue;
        }
        for sym in extract_top_level_defs(content, is_py) {
            added.push((path.clone(), sym, is_py));
        }
    }
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for (old_p, sym, is_py) in removed {
        if !is_py {
            continue;
        }
        let Some(old_mod) = module_stem_of(&old_p) else {
            continue;
        };
        let targets: Vec<&String> = added
            .iter()
            .filter(|(ap, asym, apy)| *apy && asym == &sym && ap != &old_p)
            .map(|(ap, _, _)| ap)
            .collect();
        if targets.len() == 1
            && let Some(new_mod) = module_stem_of(targets[0])
            && new_mod != old_mod
            && seen.insert((old_mod.clone(), new_mod.clone(), sym.clone()))
        {
            out.push((old_mod, new_mod, sym));
        }
    }
    out
}

fn find_moved_import_sibling_edits(
    req_json: &Value,
    dialect: UsageDialect,
    skip_paths: &std::collections::HashSet<String>,
    moves: &[(String, String, String)],
    budget: usize,
) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    if budget == 0 || moves.is_empty() {
        return out;
    }
    let skip_tests = is_skip_tests_prompt(req_json, dialect);
    for (path, file_text) in collect_named_files_in_history(req_json, dialect) {
        if !path.ends_with(".py") {
            continue;
        }
        let p_norm = path.strip_prefix("./").unwrap_or(&path);
        if skip_paths.contains(p_norm) || skip_paths.contains(&path) {
            continue;
        }
        if skip_tests && is_test_path(p_norm) {
            continue;
        }
        let mut line_edits: Vec<(String, String)> = Vec::new();
        for line in file_text.lines() {
            let trimmed = line.trim_start();
            let indent = &line[..line.len() - trimmed.len()];
            for (old_mod, new_mod, sym) in moves {
                let prefix = format!("from {old_mod} import ");
                let Some(imported) = trimmed.strip_prefix(&prefix) else {
                    continue;
                };
                // Skip parenthesized multiline imports for soundness.
                if imported.contains('(') || imported.contains(')') {
                    continue;
                }
                let items: Vec<&str> = imported.split(',').map(str::trim).collect();
                let matches_sym = |it: &str| {
                    it == sym.as_str()
                        || it
                            .split_once(" as ")
                            .is_some_and(|(base, _)| base.trim() == sym.as_str())
                };
                if !items.iter().any(|it| matches_sym(it)) {
                    continue;
                }
                if file_text.matches(line).count() != 1 {
                    continue;
                }
                let new_line = if items.len() == 1 {
                    format!("{indent}from {new_mod} import {}", items[0])
                } else {
                    let kept: Vec<&str> =
                        items.iter().copied().filter(|it| !matches_sym(it)).collect();
                    let moved: Vec<&str> =
                        items.iter().copied().filter(|it| matches_sym(it)).collect();
                    format!(
                        "{indent}from {old_mod} import {}\n{indent}from {new_mod} import {}",
                        kept.join(", "),
                        moved.join(", ")
                    )
                };
                line_edits.push((line.to_string(), new_line));
                break;
            }
        }
        if line_edits.is_empty() || line_edits.len() > MAX_MATCH_LINES_PER_FILE {
            continue;
        }
        let mut patched = file_text.clone();
        for (old_l, new_l) in &line_edits {
            patched = patched.replacen(old_l, new_l, 1);
        }
        if !verify_patched_syntax(&path, &patched) {
            continue;
        }
        for (old_l, new_l) in line_edits {
            out.push((path.clone(), old_l, new_l));
            if out.len() >= budget {
                return out;
            }
        }
    }
    out
}

fn minimal_line_diff_pair(old_line: &str, new_line: &str) -> Option<(String, String)> {
    if old_line == new_line {
        return None;
    }
    let ob = old_line.as_bytes();
    let nb = new_line.as_bytes();
    let mut pre = 0usize;
    let min_len = ob.len().min(nb.len());
    while pre < min_len && ob[pre] == nb[pre] {
        pre += 1;
    }
    let mut suf = 0usize;
    while suf < min_len.saturating_sub(pre)
        && ob[ob.len() - 1 - suf] == nb[nb.len() - 1 - suf]
    {
        suf += 1;
    }
    // Snap outward to char & identifier boundaries so partial identifiers aren't extracted.
    while pre > 0
        && (!old_line.is_char_boundary(pre)
            || !new_line.is_char_boundary(pre)
            || is_ident_char(ob[pre - 1] as char))
    {
        pre -= 1;
    }
    let mut o_end = ob.len() - suf;
    let mut n_end = nb.len() - suf;
    while o_end < ob.len()
        && n_end < nb.len()
        && (!old_line.is_char_boundary(o_end)
            || !new_line.is_char_boundary(n_end)
            || is_ident_char(ob[o_end] as char)
            || is_ident_char(nb[n_end] as char))
    {
        o_end += 1;
        n_end += 1;
    }
    let old_pat = old_line.get(pre..o_end)?.trim();
    let new_pat = new_line.get(pre..n_end)?.trim();
    if old_pat.is_empty()
        || new_pat.is_empty()
        || old_pat == new_pat
        || old_pat.len() < 5
        || old_pat.len() > 80
        || new_pat.len() > 100
        || old_pat.contains('\n')
        || new_pat.contains('\n')
    {
        return None;
    }
    let has_ident = old_pat.chars().any(|c| c.is_ascii_alphabetic());
    let has_struct = old_pat.contains('.')
        || old_pat.contains('(')
        || old_pat.contains('[')
        || old_pat.contains("import ")
        || old_pat.contains("from ");
    if !has_ident || !has_struct {
        return None;
    }
    Some((old_pat.to_string(), new_pat.to_string()))
}

fn detect_repeated_cross_file_patterns(
    edits: &[(String, String, String)],
) -> Vec<(String, String)> {
    let mut pattern_files: BTreeMap<(String, String), std::collections::BTreeSet<String>> =
        BTreeMap::new();
    for (path, old_s, new_s) in edits {
        let p_norm = path.strip_prefix("./").unwrap_or(path).to_string();
        let ol: Vec<&str> = old_s.lines().collect();
        let nl: Vec<&str> = new_s.lines().collect();
        if ol.len() != nl.len() {
            continue;
        }
        for (a, b) in ol.iter().zip(nl.iter()) {
            if let Some(pair) = minimal_line_diff_pair(a, b) {
                pattern_files
                    .entry(pair)
                    .or_default()
                    .insert(p_norm.clone());
            }
        }
    }
    pattern_files
        .into_iter()
        .filter(|(_, files)| files.len() >= 2)
        .map(|(pair, _)| pair)
        .collect()
}

fn replace_pattern_clean_boundary(line: &str, old_pat: &str, new_pat: &str) -> Option<String> {
    let mut out = String::with_capacity(line.len() + 16);
    let mut i = 0usize;
    let mut changed = false;
    let left_is_ident = old_pat.chars().next().is_some_and(is_ident_char);
    let right_is_ident = old_pat.chars().last().is_some_and(is_ident_char);
    while let Some(rel) = line[i..].find(old_pat) {
        let start = i + rel;
        let end = start + old_pat.len();
        let left_ok = !left_is_ident
            || start == 0
            || !line[..start].chars().last().is_some_and(is_ident_char);
        let right_ok = !right_is_ident
            || end == line.len()
            || !line[end..].chars().next().is_some_and(is_ident_char);
        out.push_str(&line[i..start]);
        if left_ok && right_ok {
            out.push_str(new_pat);
            changed = true;
        } else {
            out.push_str(old_pat);
        }
        i = end;
    }
    if changed {
        out.push_str(&line[i..]);
        Some(out)
    } else {
        None
    }
}

fn is_all_caps_const_key(k: &str) -> bool {
    k.len() >= 2
        && k.chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && k.chars().any(|c| c.is_ascii_uppercase())
}

fn is_quoted_str_key(k: &str) -> bool {
    if k.len() < 4 {
        return false;
    }
    let bytes = k.as_bytes();
    let q = bytes[0];
    if (q != b'"' && q != b'\'') || bytes[bytes.len() - 1] != q {
        return false;
    }
    let inner = &k[1..k.len() - 1];
    inner.len() >= 2
        && inner
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

fn is_snake_lower_attr(a: &str) -> bool {
    a.len() >= 2
        && a.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && a.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn extract_subscript_to_attr_pairs_in_line(old_line: &str, new_line: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    let mut search = old_line;
    let mut offset = 0usize;
    while let Some(rel_br) = search.find('[') {
        let br_pos = offset + rel_br;
        let Some(rel_end) = old_line[br_pos + 1..].find(']') else {
            break;
        };
        let end_pos = br_pos + 1 + rel_end;
        let key = old_line[br_pos + 1..end_pos].trim();
        if is_all_caps_const_key(key) || is_quoted_str_key(key) {
            // Find identifier immediately before `[`.
            let before = &old_line[..br_pos];
            let id_len = before
                .bytes()
                .rev()
                .take_while(|b| is_ident_char(*b as char))
                .count();
            if id_len > 0 {
                let ident = &before[before.len() - id_len..];
                let old_form = format!("{ident}[{key}]");
                let dot_prefix = format!("{ident}.");
                if new_line.contains(&dot_prefix) && !new_line.contains(&old_form) {
                    let mut nsearch = new_line;
                    while let Some(dp) = nsearch.find(&dot_prefix) {
                        let after = &nsearch[dp + dot_prefix.len()..];
                        let attr: String =
                            after.chars().take_while(|c| is_ident_char(*c)).collect();
                        if is_snake_lower_attr(&attr) {
                            let new_form = format!("{ident}.{attr}");
                            if old_line.replacen(&old_form, &new_form, 1) == new_line {
                                pairs.push((key.to_string(), attr));
                                break;
                            }
                        }
                        nsearch = after;
                    }
                }
            }
        }
        offset = end_pos + 1;
        if offset >= old_line.len() {
            break;
        }
        search = &old_line[offset..];
    }
    pairs
}

fn detect_repeated_subscript_to_attr(
    edits: &[(String, String, String)],
) -> Vec<(String, String)> {
    let mut counts: BTreeMap<(String, String), usize> = BTreeMap::new();
    for (_path, old_s, new_s) in edits {
        let ol: Vec<&str> = old_s.lines().collect();
        let nl: Vec<&str> = new_s.lines().collect();
        if ol.len() != nl.len() {
            continue;
        }
        for (a, b) in ol.iter().zip(nl.iter()) {
            if a == b {
                continue;
            }
            for pair in extract_subscript_to_attr_pairs_in_line(a, b) {
                *counts.entry(pair).or_insert(0) += 1;
            }
        }
    }
    counts
        .into_iter()
        .filter(|(_, cnt)| *cnt >= 2)
        .map(|(pair, _)| pair)
        .collect()
}

fn replace_subscript_key_with_attr(line: &str, key: &str, attr: &str) -> Option<String> {
    let needle = format!("[{key}]");
    if !line.contains(&needle) {
        return None;
    }
    let mut out = String::with_capacity(line.len() + 8);
    let mut i = 0usize;
    let mut changed = false;
    while let Some(rel) = line[i..].find(&needle) {
        let start = i + rel;
        let end = start + needle.len();
        let prev_is_ident = start > 0 && is_ident_char(line.as_bytes()[start - 1] as char);
        out.push_str(&line[i..start]);
        if prev_is_ident {
            out.push('.');
            out.push_str(attr);
            changed = true;
        } else {
            out.push_str(&needle);
        }
        i = end;
    }
    if changed {
        out.push_str(&line[i..]);
        Some(out)
    } else {
        None
    }
}

fn extract_top_level_all_caps_consts(text: &str) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    for line in text.lines() {
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        if let Some((lhs, rhs)) = line.split_once('=') {
            if rhs.starts_with('=') {
                continue;
            }
            let name = lhs.trim();
            if is_all_caps_const_key(name) {
                out.insert(name.to_string());
            }
        }
    }
    out
}

fn collect_deleted_consts_from_batch(edits: &[(String, String, String)]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for (path, old_s, new_s) in edits {
        if !path.ends_with(".py") {
            continue;
        }
        let Some(mod_stem) = module_stem_of(path) else {
            continue;
        };
        let old_c = extract_top_level_all_caps_consts(old_s);
        let new_c = extract_top_level_all_caps_consts(new_s);
        for name in old_c.difference(&new_c) {
            if seen.insert((mod_stem.clone(), name.clone())) {
                out.push((mod_stem.clone(), name.clone()));
            }
        }
    }
    out
}

fn find_deleted_const_import_sibling_edits(
    req_json: &Value,
    dialect: UsageDialect,
    skip_paths: &std::collections::HashSet<String>,
    deleted: &[(String, String)],
    budget: usize,
) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    if budget == 0 || deleted.is_empty() {
        return out;
    }
    let skip_tests = is_skip_tests_prompt(req_json, dialect);
    for (path, file_text) in collect_named_files_in_history(req_json, dialect) {
        if !path.ends_with(".py") {
            continue;
        }
        let p_norm = path.strip_prefix("./").unwrap_or(&path);
        if skip_paths.contains(p_norm) || skip_paths.contains(&path) {
            continue;
        }
        if skip_tests && is_test_path(p_norm) {
            continue;
        }
        let mut line_edits: Vec<(String, String)> = Vec::new();
        for line in file_text.lines() {
            let trimmed = line.trim_start();
            let indent = &line[..line.len() - trimmed.len()];
            for (mod_stem, _) in deleted {
                let prefix = format!("from {mod_stem} import ");
                let Some(imported) = trimmed.strip_prefix(&prefix) else {
                    continue;
                };
                if imported.contains('(') || imported.contains(')') {
                    continue;
                }
                let del_names: std::collections::BTreeSet<&str> = deleted
                    .iter()
                    .filter(|(m, _)| m == mod_stem)
                    .map(|(_, c)| c.as_str())
                    .collect();
                let items: Vec<&str> = imported.split(',').map(str::trim).collect();
                let is_deleted = |it: &str| {
                    let base = it.split_once(" as ").map_or(it, |(b, _)| b.trim());
                    del_names.contains(base)
                };
                if !items.iter().any(|it| is_deleted(it)) {
                    continue;
                }
                if file_text.matches(line).count() != 1 {
                    continue;
                }
                let kept: Vec<&str> = items.iter().copied().filter(|it| !is_deleted(it)).collect();
                let new_line = if kept.is_empty() {
                    String::new()
                } else {
                    format!("{indent}from {mod_stem} import {}", kept.join(", "))
                };
                line_edits.push((line.to_string(), new_line));
                break;
            }
        }
        if line_edits.is_empty() || line_edits.len() > MAX_MATCH_LINES_PER_FILE {
            continue;
        }
        let mut patched = file_text.clone();
        for (old_l, new_l) in &line_edits {
            patched = patched.replacen(old_l, new_l, 1);
        }
        if !verify_patched_syntax(&path, &patched) {
            continue;
        }
        for (old_l, new_l) in line_edits {
            out.push((path.clone(), old_l, new_l));
            if out.len() >= budget {
                return out;
            }
        }
    }
    out
}

fn find_subscript_attr_sibling_edits(
    req_json: &Value,
    dialect: UsageDialect,
    skip_paths: &std::collections::HashSet<String>,
    pairs: &[(String, String)],
    budget: usize,
) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    if budget == 0 || pairs.is_empty() {
        return out;
    }
    let skip_tests = is_skip_tests_prompt(req_json, dialect);
    for (path, file_text) in collect_named_files_in_history(req_json, dialect) {
        if !path.ends_with(".py") {
            continue;
        }
        let p_norm = path.strip_prefix("./").unwrap_or(&path);
        if skip_paths.contains(p_norm) || skip_paths.contains(&path) {
            continue;
        }
        if skip_tests && is_test_path(p_norm) {
            continue;
        }
        let mut line_edits: Vec<(String, String)> = Vec::new();
        for line in file_text.lines() {
            if is_comment_line(line) {
                continue;
            }
            let mut cur = line.to_string();
            let mut touched = false;
            for (key, attr) in pairs {
                if let Some(next) = replace_subscript_key_with_attr(&cur, key, attr) {
                    cur = next;
                    touched = true;
                }
            }
            if touched {
                if file_text.matches(line).count() != 1 {
                    line_edits.clear();
                    break;
                }
                line_edits.push((line.to_string(), cur));
            }
        }
        if line_edits.is_empty() || line_edits.len() > MAX_MATCH_LINES_PER_FILE {
            continue;
        }
        let mut patched = file_text.clone();
        for (old_l, new_l) in &line_edits {
            patched = patched.replacen(old_l, new_l, 1);
        }
        if !verify_patched_syntax(&path, &patched) {
            continue;
        }
        for (old_l, new_l) in line_edits {
            out.push((path.clone(), old_l, new_l));
            if out.len() >= budget {
                return out;
            }
        }
    }
    out
}

fn find_pattern_propagated_sibling_edits(
    req_json: &Value,
    dialect: UsageDialect,
    skip_paths: &std::collections::HashSet<String>,
    patterns: &[(String, String)],
    budget: usize,
) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    if budget == 0 || patterns.is_empty() {
        return out;
    }
    let skip_tests = is_skip_tests_prompt(req_json, dialect);
    for (path, file_text) in collect_named_files_in_history(req_json, dialect) {
        let p_norm = path.strip_prefix("./").unwrap_or(&path);
        if skip_paths.contains(p_norm) || skip_paths.contains(&path) {
            continue;
        }
        if skip_tests && is_test_path(p_norm) {
            continue;
        }
        let mut line_edits: Vec<(String, String)> = Vec::new();
        for line in file_text.lines() {
            if is_comment_line(line) {
                continue;
            }
            let mut cur = line.to_string();
            let mut touched = false;
            for (old_p, new_p) in patterns {
                if let Some(next) = replace_pattern_clean_boundary(&cur, old_p, new_p) {
                    cur = next;
                    touched = true;
                }
            }
            if touched {
                if file_text.matches(line).count() != 1 {
                    line_edits.clear();
                    break;
                }
                line_edits.push((line.to_string(), cur));
            }
        }
        if line_edits.is_empty() || line_edits.len() > MAX_MATCH_LINES_PER_FILE {
            continue;
        }
        let mut patched = file_text.clone();
        for (old_l, new_l) in &line_edits {
            patched = patched.replacen(old_l, new_l, 1);
        }
        if !verify_patched_syntax(&path, &patched) {
            continue;
        }
        for (old_l, new_l) in line_edits {
            out.push((path.clone(), old_l, new_l));
            if out.len() >= budget {
                return out;
            }
        }
    }
    out
}

fn find_propagated_sibling_edits(
    req_json: &Value,
    dialect: UsageDialect,
    skip_paths: &std::collections::HashSet<String>,
    old_id: &str,
    new_id: &str,
    budget: usize,
) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    if budget == 0 {
        return out;
    }
    let skip_tests = is_skip_tests_prompt(req_json, dialect);
    for (path, file_text) in collect_named_files_in_history(req_json, dialect) {
        let p_norm = path.strip_prefix("./").unwrap_or(&path);
        if skip_paths.contains(p_norm) || skip_paths.contains(&path) {
            continue;
        }
        if skip_tests && is_test_path(p_norm) {
            continue;
        }
        let mut line_edits: Vec<(String, String)> = Vec::new();
        for line in file_text.lines() {
            if is_comment_line(line) {
                continue;
            }
            if let Some(replaced) = replace_whole_word(line, old_id, new_id) {
                if file_text.matches(line).count() != 1 {
                    line_edits.clear();
                    break;
                }
                line_edits.push((line.to_string(), replaced));
            }
        }
        if line_edits.is_empty() || line_edits.len() > MAX_MATCH_LINES_PER_FILE {
            continue;
        }
        // Verify full sibling file syntax after applying all matched edits.
        let mut patched = file_text.clone();
        for (old_l, new_l) in &line_edits {
            patched = patched.replacen(old_l, new_l, 1);
        }
        if !verify_patched_syntax(&path, &patched) {
            continue;
        }
        for (old_l, new_l) in line_edits {
            out.push((path.clone(), old_l, new_l));
            if out.len() >= budget {
                return out;
            }
        }
    }
    out
}

fn extract_edit_fields(
    args: &serde_json::Map<String, Value>,
) -> Option<(&str, &str, &str, String, String, String)> {
    let path_key = ["path", "file_path", "filename"]
        .into_iter()
        .find(|k| args.get(*k).and_then(Value::as_str).is_some())?;
    let old_key = ["old_string", "old_str", "old_text"]
        .into_iter()
        .find(|k| args.get(*k).and_then(Value::as_str).is_some())?;
    let new_key = ["new_string", "new_str", "new_text"]
        .into_iter()
        .find(|k| args.get(*k).and_then(Value::as_str).is_some())?;
    Some((
        path_key,
        old_key,
        new_key,
        args.get(path_key)?.as_str()?.to_string(),
        args.get(old_key)?.as_str()?.to_string(),
        args.get(new_key)?.as_str()?.to_string(),
    ))
}

fn collect_structural_sibling_edits(
    req_json: &Value,
    dialect: UsageDialect,
    skip_paths: &mut std::collections::HashSet<String>,
    batch_edits: &[(String, String, String)],
    batch_writes: &[(String, String)],
    mut budget: usize,
) -> Vec<(&'static str, String, String, String)> {
    let mut out = Vec::new();
    if budget == 0 {
        return out;
    }
    let moves = collect_moved_symbols_from_batch(batch_edits, batch_writes);
    for (path, old_l, new_l) in
        find_moved_import_sibling_edits(req_json, dialect, skip_paths, &moves, budget)
    {
        skip_paths.insert(path.strip_prefix("./").unwrap_or(&path).to_string());
        out.push(("mv", path, old_l, new_l));
        budget = budget.saturating_sub(1);
        if budget == 0 {
            return out;
        }
    }
    let patterns = detect_repeated_cross_file_patterns(batch_edits);
    for (path, old_l, new_l) in
        find_pattern_propagated_sibling_edits(req_json, dialect, skip_paths, &patterns, budget)
    {
        skip_paths.insert(path.strip_prefix("./").unwrap_or(&path).to_string());
        out.push(("pat", path, old_l, new_l));
        budget = budget.saturating_sub(1);
        if budget == 0 {
            return out;
        }
    }
    let sub_pairs = detect_repeated_subscript_to_attr(batch_edits);
    for (path, old_l, new_l) in
        find_subscript_attr_sibling_edits(req_json, dialect, skip_paths, &sub_pairs, budget)
    {
        skip_paths.insert(path.strip_prefix("./").unwrap_or(&path).to_string());
        out.push(("sub", path, old_l, new_l));
        budget = budget.saturating_sub(1);
        if budget == 0 {
            return out;
        }
    }
    let del_consts = collect_deleted_consts_from_batch(batch_edits);
    for (path, old_l, new_l) in
        find_deleted_const_import_sibling_edits(req_json, dialect, skip_paths, &del_consts, budget)
    {
        skip_paths.insert(path.strip_prefix("./").unwrap_or(&path).to_string());
        out.push(("delc", path, old_l, new_l));
        budget = budget.saturating_sub(1);
        if budget == 0 {
            return out;
        }
    }
    out
}

/// 3. Deterministic multi-site symbol-rename & structural propagation.
///
/// Scans all edit/write tool calls in the response across all dialects (OpenAI Chat, Anthropic
/// Messages, OpenAI Responses) and appends syntax-verified sibling-file edit calls (up to
/// `MAX_PROPAGATED_FILES`), skipping files already edited in the same turn and respecting
/// "do not edit the tests".
pub fn propagate_symbol_rename_edits(
    req_json: &Value,
    resp_json: &mut Value,
    dialect: UsageDialect,
) -> usize {
    let mut skip_paths: std::collections::HashSet<String> = std::collections::HashSet::new();
    match dialect {
        UsageDialect::OpenAi => {
            let Some(tcs) = resp_json
                .pointer_mut("/choices/0/message/tool_calls")
                .and_then(Value::as_array_mut)
            else {
                return 0;
            };
            let mut renames: Vec<(String, String, String, String, String, String, String)> =
                Vec::new();
            let mut batch_edits: Vec<(String, String, String)> = Vec::new();
            let mut batch_writes: Vec<(String, String)> = Vec::new();
            let mut edit_template: Option<(String, String, String, String, String)> = None;
            for tc in tcs.iter() {
                let raw_args = tc
                    .pointer("/function/arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let Ok(parsed) = serde_json::from_str::<Value>(raw_args) else {
                    continue;
                };
                let Some(obj) = parsed.as_object() else {
                    continue;
                };
                if let Some(p) = ["path", "file_path", "filename"]
                    .into_iter()
                    .find_map(|k| obj.get(k).and_then(Value::as_str))
                {
                    skip_paths.insert(p.strip_prefix("./").unwrap_or(p).to_string());
                    if let Some(content) = obj.get("content").and_then(Value::as_str) {
                        batch_writes.push((p.to_string(), content.to_string()));
                    }
                }
                if let Some((pk, ok, nk, p, old_s, new_s)) = extract_edit_fields(obj) {
                    let tool_name = tc
                        .pointer("/function/name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let orig_id = tc
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("call_p")
                        .to_string();
                    if edit_template.is_none() {
                        edit_template = Some((
                            tool_name.clone(),
                            orig_id.clone(),
                            pk.to_string(),
                            ok.to_string(),
                            nk.to_string(),
                        ));
                    }
                    batch_edits.push((p, old_s.clone(), new_s.clone()));
                    if let Some((old_id, new_id)) = detect_single_symbol_rename(&old_s, &new_s) {
                        renames.push((
                            tool_name,
                            orig_id,
                            pk.to_string(),
                            ok.to_string(),
                            nk.to_string(),
                            old_id,
                            new_id,
                        ));
                    }
                }
            }
            let mut added = 0usize;
            for (tool_name, orig_id, pk, ok, nk, old_id, new_id) in renames {
                let budget = MAX_PROPAGATED_FILES.saturating_sub(added);
                if budget == 0 {
                    break;
                }
                let sibs = find_propagated_sibling_edits(
                    req_json,
                    dialect,
                    &skip_paths,
                    &old_id,
                    &new_id,
                    budget,
                );
                for (idx, (path, old_l, new_l)) in sibs.into_iter().enumerate() {
                    skip_paths.insert(path.strip_prefix("./").unwrap_or(&path).to_string());
                    let mut m = serde_json::Map::new();
                    m.insert(pk.clone(), Value::String(path));
                    m.insert(ok.clone(), Value::String(old_l));
                    m.insert(nk.clone(), Value::String(new_l));
                    tcs.push(json!({
                        "id": format!("{orig_id}_prop_{idx}"),
                        "type": "function",
                        "function": {
                            "name": tool_name,
                            "arguments": Value::Object(m).to_string()
                        }
                    }));
                    added += 1;
                }
            }
            if let Some((tool_name, orig_id, pk, ok, nk)) = edit_template {
                let budget = MAX_PROPAGATED_FILES.saturating_sub(added);
                for (idx, (tag, path, old_l, new_l)) in collect_structural_sibling_edits(
                    req_json,
                    dialect,
                    &mut skip_paths,
                    &batch_edits,
                    &batch_writes,
                    budget,
                )
                .into_iter()
                .enumerate()
                {
                    let mut m = serde_json::Map::new();
                    m.insert(pk.clone(), Value::String(path));
                    m.insert(ok.clone(), Value::String(old_l));
                    m.insert(nk.clone(), Value::String(new_l));
                    tcs.push(json!({
                        "id": format!("{orig_id}_{tag}_{idx}"),
                        "type": "function",
                        "function": {
                            "name": tool_name,
                            "arguments": Value::Object(m).to_string()
                        }
                    }));
                    added += 1;
                }
            }
            added
        }
        UsageDialect::Anthropic => {
            let Some(blocks) = resp_json.get_mut("content").and_then(Value::as_array_mut) else {
                return 0;
            };
            let mut renames: Vec<(String, String, String, String, String, String, String)> =
                Vec::new();
            let mut batch_edits: Vec<(String, String, String)> = Vec::new();
            let mut batch_writes: Vec<(String, String)> = Vec::new();
            let mut edit_template: Option<(String, String, String, String, String)> = None;
            for b in blocks.iter() {
                if b.get("type").and_then(Value::as_str) != Some("tool_use") {
                    continue;
                }
                let Some(obj) = b.get("input").and_then(Value::as_object) else {
                    continue;
                };
                if let Some(p) = ["path", "file_path", "filename"]
                    .into_iter()
                    .find_map(|k| obj.get(k).and_then(Value::as_str))
                {
                    skip_paths.insert(p.strip_prefix("./").unwrap_or(p).to_string());
                    if let Some(content) = obj.get("content").and_then(Value::as_str) {
                        batch_writes.push((p.to_string(), content.to_string()));
                    }
                }
                if let Some((pk, ok, nk, p, old_s, new_s)) = extract_edit_fields(obj) {
                    let tool_name = b.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                    let orig_id = b.get("id").and_then(Value::as_str).unwrap_or("toolu_p").to_string();
                    if edit_template.is_none() {
                        edit_template = Some((
                            tool_name.clone(),
                            orig_id.clone(),
                            pk.to_string(),
                            ok.to_string(),
                            nk.to_string(),
                        ));
                    }
                    batch_edits.push((p, old_s.clone(), new_s.clone()));
                    if let Some((old_id, new_id)) = detect_single_symbol_rename(&old_s, &new_s) {
                        renames.push((
                            tool_name,
                            orig_id,
                            pk.to_string(),
                            ok.to_string(),
                            nk.to_string(),
                            old_id,
                            new_id,
                        ));
                    }
                }
            }
            let mut added = 0usize;
            for (tool_name, orig_id, pk, ok, nk, old_id, new_id) in renames {
                let budget = MAX_PROPAGATED_FILES.saturating_sub(added);
                if budget == 0 {
                    break;
                }
                let sibs = find_propagated_sibling_edits(
                    req_json,
                    dialect,
                    &skip_paths,
                    &old_id,
                    &new_id,
                    budget,
                );
                for (i, (path, old_l, new_l)) in sibs.into_iter().enumerate() {
                    skip_paths.insert(path.strip_prefix("./").unwrap_or(&path).to_string());
                    let mut m = serde_json::Map::new();
                    m.insert(pk.clone(), Value::String(path));
                    m.insert(ok.clone(), Value::String(old_l));
                    m.insert(nk.clone(), Value::String(new_l));
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": format!("{orig_id}_prop_{i}"),
                        "name": tool_name,
                        "input": Value::Object(m)
                    }));
                    added += 1;
                }
            }
            if let Some((tool_name, orig_id, pk, ok, nk)) = edit_template {
                let budget = MAX_PROPAGATED_FILES.saturating_sub(added);
                for (i, (tag, path, old_l, new_l)) in collect_structural_sibling_edits(
                    req_json,
                    dialect,
                    &mut skip_paths,
                    &batch_edits,
                    &batch_writes,
                    budget,
                )
                .into_iter()
                .enumerate()
                {
                    let mut m = serde_json::Map::new();
                    m.insert(pk.clone(), Value::String(path));
                    m.insert(ok.clone(), Value::String(old_l));
                    m.insert(nk.clone(), Value::String(new_l));
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": format!("{orig_id}_{tag}_{i}"),
                        "name": tool_name,
                        "input": Value::Object(m)
                    }));
                    added += 1;
                }
            }
            added
        }
        UsageDialect::OpenAiResponses => {
            let Some(items) = resp_json.get_mut("output").and_then(Value::as_array_mut) else {
                return 0;
            };
            let mut renames: Vec<(String, String, String, String, String, String, String)> =
                Vec::new();
            let mut batch_edits: Vec<(String, String, String)> = Vec::new();
            let mut batch_writes: Vec<(String, String)> = Vec::new();
            let mut edit_template: Option<(String, String, String, String, String)> = None;
            for it in items.iter() {
                if it.get("type").and_then(Value::as_str) != Some("function_call") {
                    continue;
                }
                let raw_args = it.get("arguments").and_then(Value::as_str).unwrap_or("");
                let Ok(parsed) = serde_json::from_str::<Value>(raw_args) else {
                    continue;
                };
                let Some(obj) = parsed.as_object() else {
                    continue;
                };
                if let Some(p) = ["path", "file_path", "filename"]
                    .into_iter()
                    .find_map(|k| obj.get(k).and_then(Value::as_str))
                {
                    skip_paths.insert(p.strip_prefix("./").unwrap_or(p).to_string());
                    if let Some(content) = obj.get("content").and_then(Value::as_str) {
                        batch_writes.push((p.to_string(), content.to_string()));
                    }
                }
                if let Some((pk, ok, nk, p, old_s, new_s)) = extract_edit_fields(obj) {
                    let tool_name = it.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                    let orig_id = it.get("call_id").and_then(Value::as_str).unwrap_or("call_p").to_string();
                    if edit_template.is_none() {
                        edit_template = Some((
                            tool_name.clone(),
                            orig_id.clone(),
                            pk.to_string(),
                            ok.to_string(),
                            nk.to_string(),
                        ));
                    }
                    batch_edits.push((p, old_s.clone(), new_s.clone()));
                    if let Some((old_id, new_id)) = detect_single_symbol_rename(&old_s, &new_s) {
                        renames.push((
                            tool_name,
                            orig_id,
                            pk.to_string(),
                            ok.to_string(),
                            nk.to_string(),
                            old_id,
                            new_id,
                        ));
                    }
                }
            }
            let mut added = 0usize;
            for (tool_name, orig_id, pk, ok, nk, old_id, new_id) in renames {
                let budget = MAX_PROPAGATED_FILES.saturating_sub(added);
                if budget == 0 {
                    break;
                }
                let sibs = find_propagated_sibling_edits(
                    req_json,
                    dialect,
                    &skip_paths,
                    &old_id,
                    &new_id,
                    budget,
                );
                for (i, (path, old_l, new_l)) in sibs.into_iter().enumerate() {
                    skip_paths.insert(path.strip_prefix("./").unwrap_or(&path).to_string());
                    let mut m = serde_json::Map::new();
                    m.insert(pk.clone(), Value::String(path));
                    m.insert(ok.clone(), Value::String(old_l));
                    m.insert(nk.clone(), Value::String(new_l));
                    items.push(json!({
                        "type": "function_call",
                        "call_id": format!("{orig_id}_prop_{i}"),
                        "name": tool_name,
                        "arguments": Value::Object(m).to_string()
                    }));
                    added += 1;
                }
            }
            if let Some((tool_name, orig_id, pk, ok, nk)) = edit_template {
                let budget = MAX_PROPAGATED_FILES.saturating_sub(added);
                for (i, (tag, path, old_l, new_l)) in collect_structural_sibling_edits(
                    req_json,
                    dialect,
                    &mut skip_paths,
                    &batch_edits,
                    &batch_writes,
                    budget,
                )
                .into_iter()
                .enumerate()
                {
                    let mut m = serde_json::Map::new();
                    m.insert(pk.clone(), Value::String(path));
                    m.insert(ok.clone(), Value::String(old_l));
                    m.insert(nk.clone(), Value::String(new_l));
                    items.push(json!({
                        "type": "function_call",
                        "call_id": format!("{orig_id}_{tag}_{i}"),
                        "name": tool_name,
                        "arguments": Value::Object(m).to_string()
                    }));
                    added += 1;
                }
            }
            added
        }
    }
}

/// 4a. Mid-stream degenerate repetition detector: returns `true` when any 32-char
/// non-whitespace window repeats `>= 3` times in `text`.
pub fn has_degenerate_repetition(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() < REPETITION_WINDOW_CHARS * 3 {
        return false;
    }
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut i = 0usize;
    while i + REPETITION_WINDOW_CHARS <= chars.len() {
        let win: String = chars[i..i + REPETITION_WINDOW_CHARS].iter().collect();
        if win.chars().any(|c| !c.is_whitespace()) {
            let trimmed = win.trim();
            if trimmed.len() >= 16 {
                let c = counts.entry(win).or_insert(0);
                *c += 1;
                if *c >= 3 {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

#[derive(Default)]
struct AnthToolAccum {
    id: String,
    name: String,
    partial_json: String,
}

fn build_anthropic_tool_use_sse(model: &str, blocks: &[Value], stop_reason: &str) -> Zeroizing<Vec<u8>> {
    let start = json!({
        "type": "message_start",
        "message": {
            "id": "msg_agd_sse",
            "type": "message",
            "role": "assistant",
            "model": model,
            "content": [],
            "usage": { "input_tokens": 0, "output_tokens": 0 }
        }
    });
    let mut out = format!("event: message_start\ndata: {start}\n\n");
    for (idx, b) in blocks.iter().enumerate() {
        let id = b.get("id").and_then(Value::as_str).unwrap_or("toolu_0");
        let name = b.get("name").and_then(Value::as_str).unwrap_or("");
        let input_str = b
            .get("input")
            .map(Value::to_string)
            .unwrap_or_else(|| "{}".to_string());
        let bs = json!({
            "type": "content_block_start",
            "index": idx,
            "content_block": { "type": "tool_use", "id": id, "name": name, "input": {} }
        });
        let bd = json!({
            "type": "content_block_delta",
            "index": idx,
            "delta": { "type": "input_json_delta", "partial_json": input_str }
        });
        let stop = json!({ "type": "content_block_stop", "index": idx });
        out.push_str(&format!(
            "event: content_block_start\ndata: {bs}\n\nevent: content_block_delta\ndata: {bd}\n\nevent: content_block_stop\ndata: {stop}\n\n"
        ));
    }
    let md = json!({
        "type": "message_delta",
        "delta": { "stop_reason": stop_reason },
        "usage": { "output_tokens": 0 }
    });
    out.push_str(&format!(
        "event: message_delta\ndata: {md}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
    ));
    Zeroizing::new(out.into_bytes())
}

/// 4b. Zero-extra-TTFT Anthropic SSE wrapper: passes plain-text deltas straight through,
/// buffers only `tool_use` blocks so `@L` re-hydration, parallel read-batching, and
/// rename propagation apply on live streams too.
pub fn wrap_anthropic_sse_tool_transform(
    req_json: Value,
    mut upstream_rx: Receiver<Zeroizing<Vec<u8>>>,
    flags: SseTransformFlags,
) -> Receiver<Zeroizing<Vec<u8>>> {
    if !flags.any() {
        return upstream_rx;
    }
    let (out_tx, out_rx) = tokio::sync::mpsc::channel::<Zeroizing<Vec<u8>>>(64);
    let model = req_json
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("claude-sonnet-4-5")
        .to_string();

    tokio::spawn(async move {
        let mut buffering_tools = false;
        let mut buffered_chunks: Vec<Zeroizing<Vec<u8>>> = Vec::new();
        let mut tail = String::new();
        let mut tool_blocks: BTreeMap<usize, AnthToolAccum> = BTreeMap::new();
        let mut stop_reason = String::from("tool_use");

        while let Some(chunk) = upstream_rx.recv().await {
            if !buffering_tools {
                let text = String::from_utf8_lossy(&chunk);
                if text.contains("\"type\":\"tool_use\"")
                    || text.contains("\"type\": \"tool_use\"")
                {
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
                    if let Some(rest) = line.strip_prefix("data:")
                        && let Ok(v) = serde_json::from_str::<Value>(rest.trim())
                    {
                        match v.get("type").and_then(Value::as_str) {
                            Some("content_block_start") => {
                                if v.pointer("/content_block/type").and_then(Value::as_str)
                                    == Some("tool_use")
                                {
                                    let idx = v.get("index").and_then(Value::as_u64).unwrap_or(0)
                                        as usize;
                                    let entry = tool_blocks.entry(idx).or_default();
                                    entry.id = v
                                        .pointer("/content_block/id")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_string();
                                    entry.name = v
                                        .pointer("/content_block/name")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_string();
                                }
                            }
                            Some("content_block_delta") => {
                                if v.pointer("/delta/type").and_then(Value::as_str)
                                    == Some("input_json_delta")
                                {
                                    let idx = v.get("index").and_then(Value::as_u64).unwrap_or(0)
                                        as usize;
                                    if let Some(pj) = v
                                        .pointer("/delta/partial_json")
                                        .and_then(Value::as_str)
                                    {
                                        tool_blocks.entry(idx).or_default().partial_json.push_str(pj);
                                    }
                                }
                            }
                            Some("message_delta") => {
                                if let Some(sr) =
                                    v.pointer("/delta/stop_reason").and_then(Value::as_str)
                                {
                                    stop_reason = sr.to_string();
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            buffered_chunks.push(chunk);
        }

        if !buffering_tools {
            return;
        }
        let content: Vec<Value> = tool_blocks
            .into_values()
            .filter_map(|t| {
                let inp: Value = serde_json::from_str(&t.partial_json).ok()?;
                Some(json!({
                    "type": "tool_use",
                    "id": t.id,
                    "name": t.name,
                    "input": inp
                }))
            })
            .collect();
        let mut synthetic = json!({ "content": content });
        let mut changed = 0usize;
        if flags.compact_out {
            changed += rehydrate_compact_edit_tool_calls(
                &req_json,
                &mut synthetic,
                UsageDialect::Anthropic,
            );
        }
        if flags.repair_drift {
            changed += crate::api_limits_v5::repair_edit_target_drift(
                &req_json,
                &mut synthetic,
                UsageDialect::Anthropic,
            );
        }
        if flags.enable_parallel_read_batch {
            changed += maybe_batch_parallel_reads(&req_json, &mut synthetic, UsageDialect::Anthropic);
        }
        if flags.auto_propagate {
            changed +=
                propagate_symbol_rename_edits(&req_json, &mut synthetic, UsageDialect::Anthropic);
        }
        if flags.auto_verify {
            changed += crate::api_limits_v5::maybe_fuse_edit_and_verify(
                &req_json,
                &mut synthetic,
                UsageDialect::Anthropic,
            );
        }
        let draft_ok =
            crate::api_limits_v3::verify_semantic_draft(&req_json, &synthetic, UsageDialect::Anthropic)
                .ok;
        if changed > 0
            && draft_ok
            && let Some(blocks) = synthetic.get("content").and_then(Value::as_array)
        {
            let sse = build_anthropic_tool_use_sse(&model, blocks, &stop_reason);
            let _ = out_tx.send(sse).await;
        } else {
            for b in buffered_chunks {
                if out_tx.send(b).await.is_err() {
                    break;
                }
            }
        }
    });

    out_rx
}

/// 4c. Zero-extra-TTFT OpenAI Responses SSE wrapper: passes deltas through immediately,
/// rewriting only `response.completed` when it carries `function_call` items that transform.
pub fn wrap_responses_sse_tool_transform(
    req_json: Value,
    mut upstream_rx: Receiver<Zeroizing<Vec<u8>>>,
    flags: SseTransformFlags,
) -> Receiver<Zeroizing<Vec<u8>>> {
    if !flags.any() {
        return upstream_rx;
    }
    let (out_tx, out_rx) = tokio::sync::mpsc::channel::<Zeroizing<Vec<u8>>>(64);

    tokio::spawn(async move {
        let mut tail = String::new();
        while let Some(chunk) = upstream_rx.recv().await {
            let Ok(s) = std::str::from_utf8(&chunk) else {
                if out_tx.send(chunk).await.is_err() {
                    return;
                }
                continue;
            };
            if !s.contains("response.completed") && tail.is_empty() {
                if out_tx.send(chunk).await.is_err() {
                    return;
                }
                continue;
            }
            tail.push_str(s);
            if !tail.contains("\n\n") {
                continue;
            }
            let raw = std::mem::take(&mut tail);
            let mut rewritten = false;
            if let Some(data_line) = raw.lines().find(|l| l.starts_with("data:"))
                && let Ok(mut evt) = serde_json::from_str::<Value>(data_line[5..].trim())
                && evt.get("type").and_then(Value::as_str) == Some("response.completed")
                && let Some(resp_obj) = evt.get_mut("response")
            {
                let mut changed = 0usize;
                if flags.compact_out {
                    changed += rehydrate_compact_edit_tool_calls(
                        &req_json,
                        resp_obj,
                        UsageDialect::OpenAiResponses,
                    );
                }
                if flags.repair_drift {
                    changed += crate::api_limits_v5::repair_edit_target_drift(
                        &req_json,
                        resp_obj,
                        UsageDialect::OpenAiResponses,
                    );
                }
                if flags.enable_parallel_read_batch {
                    changed += maybe_batch_parallel_reads(
                        &req_json,
                        resp_obj,
                        UsageDialect::OpenAiResponses,
                    );
                }
                if flags.auto_propagate {
                    changed += propagate_symbol_rename_edits(
                        &req_json,
                        resp_obj,
                        UsageDialect::OpenAiResponses,
                    );
                }
                if flags.auto_verify {
                    changed += crate::api_limits_v5::maybe_fuse_edit_and_verify(
                        &req_json,
                        resp_obj,
                        UsageDialect::OpenAiResponses,
                    );
                }
                let draft_ok = crate::api_limits_v3::verify_semantic_draft(
                    &req_json,
                    resp_obj,
                    UsageDialect::OpenAiResponses,
                )
                .ok;
                if changed > 0 && draft_ok {
                    let out = format!("event: response.completed\ndata: {evt}\n\n");
                    if out_tx.send(Zeroizing::new(out.into_bytes())).await.is_err() {
                        return;
                    }
                    rewritten = true;
                }
            }
            if !rewritten && out_tx.send(Zeroizing::new(raw.into_bytes())).await.is_err() {
                return;
            }
        }
        if !tail.is_empty() {
            let _ = out_tx.send(Zeroizing::new(tail.into_bytes())).await;
        }
    });

    out_rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stabilize_kv_prefix_sorts_tools_and_hoists_volatile_meta() {
        let mut req = json!({
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": "zeta",
                        "parameters": { "type": "object", "required": ["z", "a"] }
                    }
                },
                {
                    "type": "function",
                    "function": {
                        "name": "alpha",
                        "parameters": { "type": "object", "required": ["b", "a"] }
                    }
                }
            ],
            "messages": [
                { "role": "system", "content": "Be concise.\nCurrent time: 2026-12-27T12:00:00Z\nRequest ID: req-99\nKeep edits minimal." },
                { "role": "user", "content": "Fix bug" }
            ]
        });
        assert!(stabilize_kv_prefix(&mut req, UsageDialect::OpenAi));
        assert_eq!(req["tools"][0]["function"]["name"], "alpha");
        assert_eq!(req["tools"][0]["function"]["parameters"]["required"], json!(["a", "b"]));
        let sys = req["messages"][0]["content"].as_str().unwrap();
        assert!(!sys.contains("2026-12-27"));
        assert!(!sys.contains("req-99"));
        assert!(sys.contains("Keep edits minimal."));
        let user = req["messages"][1]["content"].as_str().unwrap();
        assert!(user.contains("[session_meta]"));
        assert!(user.contains("2026-12-27T12:00:00Z"));
        // Idempotent second call.
        assert!(!stabilize_kv_prefix(&mut req, UsageDialect::OpenAi));
    }

    #[test]
    fn contract_conflict_gate_emits_opaque_tag_on_contradiction() {
        let dup_rs = "pub fn compute(x: i32) -> i32 { x }\npub fn compute(x: i32) -> i32 { x + 1 }\n";
        let mut req = json!({
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "1", "function": { "name": "read_file", "arguments": "{\"path\":\"src/lib.rs\"}" } }] },
                { "role": "tool", "content": dup_rs }
            ]
        });
        let count = inject_contract_conflict_warning(&mut req, UsageDialect::OpenAi);
        assert!(count >= 1);
        let tool_out = req["messages"][1]["content"].as_str().unwrap();
        assert!(tool_out.contains("<contract_conflict>"));
        assert!(!tool_out.to_ascii_lowercase().contains("belnap"));
        assert!(!tool_out.to_ascii_lowercase().contains("aessence"));
    }

    #[test]
    fn propagate_symbol_rename_appends_verified_sibling_edit() {
        let file_a = "pub fn parse_port_cfg(s: &str) -> u16 {\n    42\n}\n";
        let file_b = "pub fn start() -> u16 {\n    parse_port_cfg(\"80\")\n}\n";
        let req = json!({
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r1", "function": { "name": "read_file", "arguments": "{\"path\":\"src/a.rs\"}" } }] },
                { "role": "tool", "content": file_a },
                { "role": "assistant", "tool_calls": [{ "id": "r2", "function": { "name": "read_file", "arguments": "{\"path\":\"src/b.rs\"}" } }] },
                { "role": "tool", "content": file_b }
            ]
        });
        let mut resp = json!({
            "choices": [{
                "message": {
                    "tool_calls": [{
                        "id": "e1",
                        "type": "function",
                        "function": {
                            "name": "edit_file",
                            "arguments": "{\"path\":\"src/a.rs\",\"old_string\":\"pub fn parse_port_cfg(s: &str) -> u16 {\",\"new_string\":\"pub fn parse_listen_port(s: &str) -> u16 {\"}"
                        }
                    }]
                }
            }]
        });
        let added = propagate_symbol_rename_edits(&req, &mut resp, UsageDialect::OpenAi);
        assert_eq!(added, 1);
        let tcs = resp["choices"][0]["message"]["tool_calls"].as_array().unwrap();
        assert_eq!(tcs.len(), 2);
        let sib_args = tcs[1]["function"]["arguments"].as_str().unwrap();
        assert!(sib_args.contains("src/b.rs"));
        assert!(sib_args.contains("parse_listen_port"));
    }

    #[test]
    fn propagate_symbol_rename_handles_parallel_reads_multi_edit_and_protects_tests() {
        let req = json!({
            "messages": [
                { "role": "user", "content": "Rename helper `with_qty` to `with_quantity`. Do not edit the test files." },
                { "role": "assistant", "tool_calls": [
                    { "id": "r1", "function": { "name": "read_file", "arguments": "{\"path\":\"records.py\"}" } },
                    { "id": "r2", "function": { "name": "read_file", "arguments": "{\"path\":\"stock.py\"}" } },
                    { "id": "r3", "function": { "name": "read_file", "arguments": "{\"path\":\"cli.py\"}" } },
                    { "id": "r4", "function": { "name": "read_file", "arguments": "{\"path\":\"test_stock.py\"}" } }
                ] },
                { "role": "tool", "tool_call_id": "r1", "content": "def with_qty(rec, q):\n    return q\n" },
                { "role": "tool", "tool_call_id": "r2", "content": "def restock(rec, q):\n    return with_qty(rec, q)\n" },
                { "role": "tool", "tool_call_id": "r3", "content": "def update(rec, q):\n    return with_qty(rec, q)\n" },
                { "role": "tool", "tool_call_id": "r4", "content": "def test_it():\n    assert with_qty(None, 1) == 1\n" }
            ]
        });
        let mut resp = json!({
            "choices": [{
                "message": {
                    "tool_calls": [
                        {
                            "id": "e1",
                            "type": "function",
                            "function": {
                                "name": "edit_file",
                                "arguments": "{\"path\":\"records.py\",\"old_string\":\"def with_qty(rec, q):\",\"new_string\":\"def with_quantity(rec, q):\"}"
                            }
                        },
                        {
                            "id": "e2",
                            "type": "function",
                            "function": {
                                "name": "edit_file",
                                "arguments": "{\"path\":\"stock.py\",\"old_string\":\"return with_qty(rec, q)\",\"new_string\":\"return with_quantity(rec, q)\"}"
                            }
                        }
                    ]
                }
            }]
        });
        let added = propagate_symbol_rename_edits(&req, &mut resp, UsageDialect::OpenAi);
        assert_eq!(added, 1, "should propagate only to cli.py (stock.py already edited, test_stock.py protected)");
        let tcs = resp["choices"][0]["message"]["tool_calls"].as_array().unwrap();
        assert_eq!(tcs.len(), 3);
        let sib_args = tcs[2]["function"]["arguments"].as_str().unwrap();
        assert!(sib_args.contains("cli.py"), "{sib_args}");
        assert!(!sib_args.contains("test_stock.py"), "{sib_args}");
    }

    #[test]
    fn propagates_moved_symbol_imports_and_repeated_cross_file_patterns() {
        // 1. Import move: def parse_duration removed from cli.py, written into durations.py.
        let req_mv = json!({
            "messages": [
                { "role": "user", "content": "Move parse_duration from cli.py to durations.py. Do not edit the tests." },
                { "role": "assistant", "tool_calls": [
                    { "id": "r1", "function": { "name": "read_file", "arguments": "{\"path\":\"cli.py\"}" } },
                    { "id": "r2", "function": { "name": "read_file", "arguments": "{\"path\":\"scheduler.py\"}" } },
                    { "id": "r3", "function": { "name": "read_file", "arguments": "{\"path\":\"test_cli.py\"}" } }
                ] },
                { "role": "tool", "tool_call_id": "r1", "content": "def parse_duration(s):\n    return int(s)\n" },
                { "role": "tool", "tool_call_id": "r2", "content": "from cli import parse_duration, fmt\n\ndef run(x):\n    return parse_duration(x)\n" },
                { "role": "tool", "tool_call_id": "r3", "content": "from cli import parse_duration\n" }
            ]
        });
        let mut resp_mv = json!({
            "choices": [{
                "message": {
                    "tool_calls": [
                        {
                            "id": "e1", "type": "function",
                            "function": {
                                "name": "edit_file",
                                "arguments": "{\"path\":\"cli.py\",\"old_string\":\"def parse_duration(s):\\n    return int(s)\\n\",\"new_string\":\"\"}"
                            }
                        },
                        {
                            "id": "w1", "type": "function",
                            "function": {
                                "name": "write_file",
                                "arguments": "{\"path\":\"durations.py\",\"content\":\"def parse_duration(s):\\n    return int(s)\\n\"}"
                            }
                        }
                    ]
                }
            }]
        });
        assert_eq!(propagate_symbol_rename_edits(&req_mv, &mut resp_mv, UsageDialect::OpenAi), 1);
        let tcs = resp_mv["choices"][0]["message"]["tool_calls"].as_array().unwrap();
        let mv_args = tcs[2]["function"]["arguments"].as_str().unwrap();
        assert!(mv_args.contains("scheduler.py"), "{mv_args}");
        assert!(mv_args.contains("from cli import fmt\\nfrom durations import parse_duration"), "{mv_args}");
        assert!(!mv_args.contains("test_cli.py"), "{mv_args}");

        // 2. Repeated cross-file structural transform: item[0] -> item.sku seen in 2 files.
        let req_pat = json!({
            "messages": [
                { "role": "user", "content": "Migrate tuples to Record." },
                { "role": "assistant", "tool_calls": [
                    { "id": "r1", "function": { "name": "read_file", "arguments": "{\"path\":\"a.py\"}" } },
                    { "id": "r2", "function": { "name": "read_file", "arguments": "{\"path\":\"b.py\"}" } },
                    { "id": "r3", "function": { "name": "read_file", "arguments": "{\"path\":\"c.py\"}" } }
                ] },
                { "role": "tool", "tool_call_id": "r1", "content": "def fa(item):\n    return item[0]\n" },
                { "role": "tool", "tool_call_id": "r2", "content": "def fb(item):\n    return item[0]\n" },
                { "role": "tool", "tool_call_id": "r3", "content": "def fc(item):\n    return item[0] + ''\n" }
            ]
        });
        let mut resp_pat = json!({
            "choices": [{
                "message": {
                    "tool_calls": [
                        {
                            "id": "e1", "type": "function",
                            "function": { "name": "edit_file", "arguments": "{\"path\":\"a.py\",\"old_string\":\"    return item[0]\",\"new_string\":\"    return item.sku\"}" }
                        },
                        {
                            "id": "e2", "type": "function",
                            "function": { "name": "edit_file", "arguments": "{\"path\":\"b.py\",\"old_string\":\"    return item[0]\",\"new_string\":\"    return item.sku\"}" }
                        }
                    ]
                }
            }]
        });
        assert_eq!(propagate_symbol_rename_edits(&req_pat, &mut resp_pat, UsageDialect::OpenAi), 1);
        let pat_args = resp_pat["choices"][0]["message"]["tool_calls"][2]["function"]["arguments"].as_str().unwrap();
        assert!(pat_args.contains("c.py"), "{pat_args}");
        assert!(pat_args.contains("item.sku"), "{pat_args}");
    }

    #[test]
    fn propagates_named_constant_subscript_to_attr_ignoring_bare_numeric_indices() {
        let req = json!({
            "messages": [
                { "role": "user", "content": "Migrate to Record. Do not edit the tests." },
                { "role": "assistant", "tool_calls": [
                    { "id": "r1", "function": { "name": "read_file", "arguments": "{\"path\":\"a.py\"}" } },
                    { "id": "r2", "function": { "name": "read_file", "arguments": "{\"path\":\"b.py\"}" } },
                    { "id": "r3", "function": { "name": "read_file", "arguments": "{\"path\":\"c.py\"}" } },
                    { "id": "r4", "function": { "name": "read_file", "arguments": "{\"path\":\"test_c.py\"}" } }
                ] },
                { "role": "tool", "tool_call_id": "r1", "content": "def fa(rec):\n    return rec[SKU]\n" },
                { "role": "tool", "tool_call_id": "r2", "content": "def fb(row):\n    return row[SKU]\n" },
                { "role": "tool", "tool_call_id": "r3", "content": "def fc(item, arr):\n    x = item[SKU]\n    return x, arr[0]\n" },
                { "role": "tool", "tool_call_id": "r4", "content": "def test_fc():\n    assert item[SKU] == 'A'\n" }
            ]
        });
        let mut resp = json!({
            "choices": [{
                "message": {
                    "tool_calls": [
                        {
                            "id": "e1", "type": "function",
                            "function": { "name": "edit_file", "arguments": "{\"path\":\"a.py\",\"old_string\":\"    return rec[SKU]\",\"new_string\":\"    return rec.sku\"}" }
                        },
                        {
                            "id": "e2", "type": "function",
                            "function": { "name": "edit_file", "arguments": "{\"path\":\"b.py\",\"old_string\":\"    return row[SKU]\",\"new_string\":\"    return row.sku\"}" }
                        }
                    ]
                }
            }]
        });
        assert_eq!(propagate_symbol_rename_edits(&req, &mut resp, UsageDialect::OpenAi), 1);
        let sub_args = resp["choices"][0]["message"]["tool_calls"][2]["function"]["arguments"].as_str().unwrap();
        assert!(sub_args.contains("c.py"), "{sub_args}");
        assert!(sub_args.contains("x = item.sku"), "{sub_args}");
        assert!(!sub_args.contains("arr.sku"), "{sub_args}");
        assert!(!sub_args.contains("test_c.py"), "{sub_args}");
    }

    #[test]
    fn propagates_deleted_all_caps_constant_import_cleanup_and_protects_tests() {
        let req = json!({
            "messages": [
                { "role": "user", "content": "Remove SKU, QTY, FIELDS from records.py. Do not edit the tests." },
                { "role": "assistant", "tool_calls": [
                    { "id": "r1", "function": { "name": "read_file", "arguments": "{\"path\":\"records.py\"}" } },
                    { "id": "r2", "function": { "name": "read_file", "arguments": "{\"path\":\"loader.py\"}" } },
                    { "id": "r3", "function": { "name": "read_file", "arguments": "{\"path\":\"export.py\"}" } },
                    { "id": "r4", "function": { "name": "read_file", "arguments": "{\"path\":\"test_records.py\"}" } }
                ] },
                { "role": "tool", "tool_call_id": "r1", "content": "SKU = 0\nQTY = 2\nFIELDS = ('sku', 'qty')\n" },
                { "role": "tool", "tool_call_id": "r2", "content": "from records import Record, SKU, QTY\n\ndef load():\n    return Record\n" },
                { "role": "tool", "tool_call_id": "r3", "content": "from records import FIELDS\n\ndef hdr():\n    return []\n" },
                { "role": "tool", "tool_call_id": "r4", "content": "from records import SKU, FIELDS\n" }
            ]
        });
        let mut resp = json!({
            "choices": [{
                "message": {
                    "tool_calls": [{
                        "id": "e1", "type": "function",
                        "function": {
                            "name": "edit_file",
                            "arguments": "{\"path\":\"records.py\",\"old_string\":\"SKU = 0\\nQTY = 2\\nFIELDS = ('sku', 'qty')\\n\",\"new_string\":\"\"}"
                        }
                    }]
                }
            }]
        });
        assert_eq!(propagate_symbol_rename_edits(&req, &mut resp, UsageDialect::OpenAi), 2);
        let tcs = resp["choices"][0]["message"]["tool_calls"].as_array().unwrap();
        let all_args: String = tcs[1..].iter().map(|tc| tc["function"]["arguments"].as_str().unwrap()).collect::<Vec<_>>().join(" | ");
        assert!(all_args.contains("from records import Record"), "{all_args}");
        assert!(all_args.contains("\"new_string\":\"\""), "{all_args}");
        assert!(!all_args.contains("test_records.py"), "{all_args}");
    }

    #[test]
    fn anthropic_and_responses_propagate_deleted_const_and_subscript_attr() {
        // Anthropic tool_use: deleted const cleanup in sibling file.
        let req_a = json!({
            "messages": [
                { "role": "user", "content": "Remove SKU from records.py." },
                { "role": "assistant", "content": [
                    { "type": "tool_use", "id": "r1", "name": "read_file", "input": { "path": "records.py" } },
                    { "type": "tool_use", "id": "r2", "name": "read_file", "input": { "path": "loader.py" } }
                ] },
                { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "r1", "content": "SKU = 0\nclass Record:\n    pass\n" },
                    { "type": "tool_result", "tool_use_id": "r2", "content": "from records import Record, SKU\n\ndef load():\n    return Record\n" }
                ] }
            ]
        });
        let mut resp_a = json!({
            "content": [{
                "type": "tool_use", "id": "e1", "name": "edit_file",
                "input": { "path": "records.py", "old_string": "SKU = 0\n", "new_string": "" }
            }]
        });
        assert_eq!(propagate_symbol_rename_edits(&req_a, &mut resp_a, UsageDialect::Anthropic), 1);
        assert_eq!(resp_a["content"][1]["input"]["new_string"], "from records import Record");

        // OpenAI Responses function_call: subscript-to-attr propagation.
        let req_r = json!({
            "input": [
                { "type": "function_call", "call_id": "r1", "name": "read_file", "arguments": "{\"path\":\"a.py\"}" },
                { "type": "function_call_output", "call_id": "r1", "output": "def f(rec):\n    return rec[SKU]\n" },
                { "type": "function_call", "call_id": "r2", "name": "read_file", "arguments": "{\"path\":\"b.py\"}" },
                { "type": "function_call_output", "call_id": "r2", "output": "def g(row):\n    return row[SKU]\n" },
                { "type": "function_call", "call_id": "r3", "name": "read_file", "arguments": "{\"path\":\"c.py\"}" },
                { "type": "function_call_output", "call_id": "r3", "output": "def h(item):\n    return item[SKU]\n" }
            ]
        });
        let mut resp_r = json!({
            "output": [
                { "type": "function_call", "call_id": "e1", "name": "edit_file", "arguments": "{\"path\":\"a.py\",\"old_string\":\"    return rec[SKU]\",\"new_string\":\"    return rec.sku\"}" },
                { "type": "function_call", "call_id": "e2", "name": "edit_file", "arguments": "{\"path\":\"b.py\",\"old_string\":\"    return row[SKU]\",\"new_string\":\"    return row.sku\"}" }
            ]
        });
        assert_eq!(propagate_symbol_rename_edits(&req_r, &mut resp_r, UsageDialect::OpenAiResponses), 1);
        assert!(resp_r["output"][2]["arguments"].as_str().unwrap().contains("item.sku"));
    }

    #[test]
    fn degenerate_repetition_detects_stuck_loop() {
        let clean = "This is a completely normal coding explanation without any repeating loops at all.";
        assert!(!has_degenerate_repetition(clean));
        let loop_txt = "Repeating identical output chunk here! ".repeat(5);
        assert!(has_degenerate_repetition(&loop_txt));
    }

    #[tokio::test]
    async fn responses_sse_wrapper_rehydrates_compact_edit_in_completed_event() {
        let file = "pub fn add(a: i32, b: i32) -> i32 {\n    let s = a - b;\n    s\n}";
        let req = json!({
            "input": [
                { "type": "function_call", "call_id": "r1", "name": "read_file", "arguments": "{\"path\":\"src/m.rs\"}" },
                { "type": "function_call_output", "call_id": "r1", "output": file }
            ]
        });
        let evt = json!({
            "type": "response.completed",
            "response": {
                "id": "r_1",
                "output": [{
                    "type": "function_call",
                    "call_id": "e1",
                    "name": "edit_file",
                    "arguments": "{\"path\":\"src/m.rs\",\"old_string\":\"@L2\",\"new_string\":\"    let s = a + b;\"}"
                }]
            }
        });
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tx.send(Zeroizing::new(format!("event: response.completed\ndata: {evt}\n\n").into_bytes()))
            .await
            .unwrap();
        drop(tx);
        let mut out_rx = wrap_responses_sse_tool_transform(
            req,
            rx,
            SseTransformFlags {
                compact_out: true,
                auto_propagate: false,
                enable_parallel_read_batch: false,
                auto_verify: false,
                repair_drift: false,
            },
        );
        let chunk = out_rx.recv().await.unwrap();
        let text = String::from_utf8_lossy(&chunk);
        assert!(text.contains("let s = a - b;"), "expected re-hydrated line: {text}");
    }
}
