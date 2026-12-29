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

#[derive(Clone, Debug, Default)]
struct SchemaDelta {
    mod_stem: String,
    def_path: String,
    cls_name: String,
    const_to_field: Vec<(String, String)>,
    factory_to_ctor: Option<(String, String)>,
    helper_renames: Vec<(String, String)>,
    deleted_extras: Vec<String>,
}

fn is_all_caps_ident(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().any(|b| b.is_ascii_uppercase())
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn parse_py_def_sig(line: &str) -> Option<(String, usize)> {
    let t = line.trim_start();
    let rest = t.strip_prefix("def ")?;
    let (name, after) = rest.split_once('(')?;
    let name = name.trim();
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return None;
    }
    let (params, _) = after.split_once(')')?;
    let p_cnt = if params.trim().is_empty() {
        0
    } else {
        params.split(',').count()
    };
    Some((name.to_string(), p_cnt))
}

fn extract_dataclass_class_and_fields(text: &str) -> Option<(String, Vec<String>)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0usize;
    while i < lines.len() {
        let t = lines[i].trim();
        if t.starts_with("@dataclass") {
            let mut j = i + 1;
            while j < lines.len() && lines[j].trim().is_empty() {
                j += 1;
            }
            if j < lines.len()
                && let Some(after_cls) = lines[j].trim().strip_prefix("class ")
            {
                let header = after_cls.trim();
                let (cls_name, rest) = match header.split_once(':') {
                    Some((lhs, rhs)) => (lhs.split('(').next().unwrap_or(lhs).trim(), rhs.trim()),
                    None => continue,
                };
                if cls_name.is_empty() {
                    i = j + 1;
                    continue;
                }
                let mut fields = Vec::new();
                if !rest.is_empty() {
                    for part in rest.split(';') {
                        if let Some((fname, _)) = part.split_once(':') {
                            let fn_t = fname.trim();
                            if !fn_t.is_empty()
                                && fn_t
                                    .bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                            {
                                fields.push(fn_t.to_string());
                            }
                        }
                    }
                }
                let cls_indent = lines[j].len() - lines[j].trim_start().len();
                let mut k = j + 1;
                while k < lines.len() {
                    let lk = lines[k];
                    let tk = lk.trim();
                    if tk.is_empty() || tk.starts_with('#') {
                        k += 1;
                        continue;
                    }
                    let ind = lk.len() - lk.trim_start().len();
                    if ind <= cls_indent || tk.starts_with("def ") || tk.starts_with('@') {
                        break;
                    }
                    if let Some((fname, _)) = tk.split_once(':') {
                        let fn_t = fname.trim();
                        if !fn_t.is_empty()
                            && fn_t
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                        {
                            fields.push(fn_t.to_string());
                        }
                    }
                    k += 1;
                }
                if fields.len() >= 2 {
                    return Some((cls_name.to_string(), fields));
                }
            }
        }
        i += 1;
    }
    None
}

fn is_ascii_subseq(short: &str, long: &str) -> bool {
    if short.is_empty() || short.len() > long.len() {
        return false;
    }
    let mut it = long.bytes().map(|b| b.to_ascii_lowercase());
    for sb in short.bytes().map(|b| b.to_ascii_lowercase()) {
        if !it.any(|lb| lb == sb) {
            return false;
        }
    }
    true
}

fn extract_schema_deltas(
    req_json: &Value,
    dialect: UsageDialect,
    batch_edits: &[(String, String, String)],
    batch_writes: &[(String, String)],
) -> Vec<SchemaDelta> {
    let mut combined: Vec<(String, String, String)> = batch_edits.to_vec();
    if !batch_writes.is_empty() {
        let edited_norm: std::collections::HashSet<String> = batch_edits
            .iter()
            .map(|(p, _, _)| p.strip_prefix("./").unwrap_or(p).to_string())
            .collect();
        let history = collect_named_files_in_history(req_json, dialect);
        for (w_path, new_s) in batch_writes {
            if !w_path.ends_with(".py") {
                continue;
            }
            let w_norm = w_path.strip_prefix("./").unwrap_or(w_path);
            if edited_norm.contains(w_norm) {
                continue;
            }
            if let Some((_, old_s)) = history
                .iter()
                .find(|(hp, _)| hp.strip_prefix("./").unwrap_or(hp) == w_norm)
            {
                combined.push((w_path.clone(), old_s.clone(), new_s.clone()));
            }
        }
    }
    let mut out = Vec::new();
    for (path, old_s, new_s) in &combined {
        if !path.ends_with(".py") {
            continue;
        }
        let Some((cls_name, fields)) = extract_dataclass_class_and_fields(new_s) else {
            continue;
        };
        let p_norm = path.strip_prefix("./").unwrap_or(path);
        let mod_stem = p_norm
            .rsplit('/')
            .next()
            .unwrap_or(p_norm)
            .strip_suffix(".py")
            .unwrap_or("")
            .to_string();
        if mod_stem.is_empty() {
            continue;
        }

        let mut del_consts: Vec<String> = Vec::new();
        let mut seq_consts: Vec<(usize, String)> = Vec::new();
        let mut deleted_extras: Vec<String> = Vec::new();
        for line in old_s.lines() {
            let t = line.trim();
            if let Some((lhs, rhs)) = t.split_once("= range(") {
                let names: Vec<&str> = lhs.split(',').map(str::trim).collect();
                let n_str = rhs.trim_end_matches(')').trim();
                if let Ok(n) = n_str.parse::<usize>()
                    && n == names.len()
                    && names.iter().all(|s| is_all_caps_ident(s))
                    && !new_s.contains(t)
                {
                    del_consts = names.into_iter().map(str::to_string).collect();
                }
            } else if let Some((lhs, rhs)) = t.split_once('=') {
                let name = lhs.trim();
                let val_t = rhs.trim();
                if is_all_caps_ident(name) && !val_t.starts_with('=') {
                    let still_defined = new_s.lines().any(|nl| {
                        nl.trim()
                            .split_once('=')
                            .is_some_and(|(a, _)| a.trim() == name)
                    });
                    if !still_defined {
                        if let Ok(idx) = val_t.parse::<usize>() {
                            seq_consts.push((idx, name.to_string()));
                        } else if !deleted_extras.contains(&name.to_string()) {
                            deleted_extras.push(name.to_string());
                        }
                    }
                }
            }
        }
        if del_consts.is_empty() && seq_consts.len() >= 2 {
            seq_consts.sort_by_key(|(idx, _)| *idx);
            if seq_consts.iter().enumerate().all(|(i, (idx, _))| i == *idx) {
                del_consts = seq_consts.into_iter().map(|(_, n)| n).collect();
            }
        }
        let const_to_field: Vec<(String, String)> = if del_consts.len() == fields.len() {
            del_consts.into_iter().zip(fields).collect()
        } else {
            Vec::new()
        };

        let old_defs: Vec<(String, usize)> = old_s.lines().filter_map(parse_py_def_sig).collect();
        let new_defs: Vec<(String, usize)> = new_s.lines().filter_map(parse_py_def_sig).collect();
        let mut factory_to_ctor: Option<(String, String)> = None;
        let mut helper_renames: Vec<(String, String)> = Vec::new();
        for (on, op) in &old_defs {
            if new_defs.iter().any(|(nn, _)| nn == on) {
                continue;
            }
            if on.starts_with("make_") && factory_to_ctor.is_none() {
                factory_to_ctor = Some((on.clone(), cls_name.clone()));
                continue;
            }
            let pref = on.split_once('_').map(|(p, _)| p).unwrap_or("");
            if !pref.is_empty() {
                let cands: Vec<&str> = new_defs
                    .iter()
                    .filter(|(nn, np)| {
                        *np == *op
                            && !old_defs.iter().any(|(oo, _)| oo == nn)
                            && nn.split_once('_').map(|(p, _)| p) == Some(pref)
                    })
                    .map(|(nn, _)| nn.as_str())
                    .collect();
                if cands.len() == 1 {
                    helper_renames.push((on.clone(), cands[0].to_string()));
                } else if cands.len() > 1 {
                    let old_suf = on.split_once('_').map(|(_, s)| s).unwrap_or("");
                    let matched: Vec<&str> = cands
                        .iter()
                        .copied()
                        .filter(|nn| {
                            let ns = nn.split_once('_').map(|(_, s)| s).unwrap_or("");
                            !old_suf.is_empty() && (ns.starts_with(old_suf) || old_suf.starts_with(ns))
                        })
                        .collect();
                    let matched: Vec<&str> = if matched.is_empty() {
                        cands
                            .iter()
                            .copied()
                            .filter(|nn| {
                                let ns = nn.split_once('_').map(|(_, s)| s).unwrap_or("");
                                !old_suf.is_empty()
                                    && (is_ascii_subseq(old_suf, ns) || is_ascii_subseq(ns, old_suf))
                            })
                            .collect()
                    } else {
                        matched
                    };
                    if matched.len() == 1 {
                        helper_renames.push((on.clone(), matched[0].to_string()));
                    }
                }
            }
        }
        // 1-to-1 elimination pass: if a prefix+arity group has exactly one unmatched old helper
        // and one unmatched new helper, pair them cleanly.
        let mut unmatched_old_groups: std::collections::BTreeMap<(&str, usize), Vec<String>> =
            std::collections::BTreeMap::new();
        for (on, op) in &old_defs {
            if new_defs.iter().any(|(nn, _)| nn == on)
                || on.starts_with("make_")
                || helper_renames.iter().any(|(oh, _)| oh == on)
            {
                continue;
            }
            if let Some((pref, _)) = on.split_once('_')
                && !pref.is_empty()
            {
                unmatched_old_groups
                    .entry((pref, *op))
                    .or_default()
                    .push(on.clone());
            }
        }
        let mut unmatched_new_groups: std::collections::BTreeMap<(&str, usize), Vec<String>> =
            std::collections::BTreeMap::new();
        for (nn, np) in &new_defs {
            if old_defs.iter().any(|(oo, _)| oo == nn)
                || helper_renames.iter().any(|(_, nh)| nh == nn)
            {
                continue;
            }
            if let Some((pref, _)) = nn.split_once('_')
                && !pref.is_empty()
            {
                unmatched_new_groups
                    .entry((pref, *np))
                    .or_default()
                    .push(nn.clone());
            }
        }
        for (key, olds) in unmatched_old_groups {
            if olds.len() == 1
                && let Some(news) = unmatched_new_groups.get(&key)
                && news.len() == 1
            {
                helper_renames.push((olds[0].clone(), news[0].clone()));
            }
        }
        if const_to_field.is_empty()
            && factory_to_ctor.is_none()
            && helper_renames.is_empty()
            && deleted_extras.is_empty()
        {
            continue;
        }
        out.push(SchemaDelta {
            mod_stem,
            def_path: p_norm.to_string(),
            cls_name,
            const_to_field,
            factory_to_ctor,
            helper_renames,
            deleted_extras,
        });
    }
    out
}

fn balanced_delims(s: &str) -> bool {
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let mut brace = 0i32;
    let mut quote: Option<char> = None;
    let mut esc = false;
    for ch in s.chars() {
        if let Some(q) = quote {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '#' => break,
            '\'' | '"' => quote = Some(ch),
            '(' => paren += 1,
            ')' => {
                paren -= 1;
                if paren < 0 {
                    return false;
                }
            }
            '[' => bracket += 1,
            ']' => {
                bracket -= 1;
                if bracket < 0 {
                    return false;
                }
            }
            '{' => brace += 1,
            '}' => {
                brace -= 1;
                if brace < 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    quote.is_none() && paren == 0 && bracket == 0 && brace == 0
}

fn replace_ident_calls(line: &str, old_fn: &str, new_fn: &str) -> String {
    let needle = format!("{old_fn}(");
    if !line.contains(&needle) {
        return line.to_string();
    }
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len() + 8);
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    let mut esc = false;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            out.push(b as char);
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'#' {
            out.push_str(&line[i..]);
            break;
        }
        if b == b'\'' || b == b'"' {
            quote = Some(b);
            out.push(b as char);
            i += 1;
            continue;
        }
        if line[i..].starts_with(&needle) {
            let prev_ok = i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'_'
                    || bytes[i - 1] == b'.');
            if prev_ok {
                out.push_str(new_fn);
                out.push('(');
                i += needle.len();
                continue;
            }
        }
        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_record_ident(name: &str) -> bool {
    matches!(
        name,
        "r" | "rec" | "row" | "record" | "best" | "left" | "right" | "a" | "b"
    )
}

fn is_simple_py_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Rewrite bare positional record subscripts (`r[0]` -> `r.sku`) and exact-arity
/// record tuple unpacking (`sku, title, qty, price, cat = r` -> `... = r.sku, ...`)
/// on a single Python line, skipping quotes, comments, imports, and `split`/`argv` lines.
fn rewrite_record_bare_subscripts_and_unpack(line: &str, fields: &[String]) -> String {
    if fields.len() < 3 {
        return line.to_string();
    }
    let trimmed = line.trim_start();
    if trimmed.is_empty()
        || trimmed.starts_with('#')
        || trimmed.starts_with("from ")
        || trimmed.starts_with("import ")
        || trimmed.starts_with("def ")
        || trimmed.starts_with("class ")
        || line.contains("argv[")
        || line.contains("parts[")
        || line.contains("cols[")
        || line.contains("lines[")
        || line.contains("tokens[")
        || line.contains("split(")
    {
        return line.to_string();
    }

    // 1. Exact-arity tuple unpacking: `<v0>, <v1>, ..., <v_{N-1}> = <rec_var>`
    let indent = &line[..line.len() - trimmed.len()];
    let (code_part, comment_part) = match trimmed.split_once('#') {
        Some((c, rest)) => (c.trim_end(), Some(rest)),
        None => (trimmed.trim_end(), None),
    };
    if let Some((lhs, rhs)) = code_part.split_once('=')
        && !rhs.starts_with('=')
        && !lhs.ends_with('!')
        && !lhs.ends_with('<')
        && !lhs.ends_with('>')
    {
        let rhs_t = rhs.trim();
        let lhs_vars: Vec<&str> = lhs.split(',').map(str::trim).collect();
        if lhs_vars.len() == fields.len()
            && is_record_ident(rhs_t)
            && lhs_vars.iter().all(|v| is_simple_py_ident(v))
        {
            let rhs_attrs: Vec<String> = fields.iter().map(|f| format!("{rhs_t}.{f}")).collect();
            let mut out = format!("{indent}{} = {}", lhs_vars.join(", "), rhs_attrs.join(", "));
            if let Some(c) = comment_part {
                out.push_str("  #");
                out.push_str(c);
            }
            return out;
        }
    }

    // 2. Bare positional record subscripts outside plain strings and comments,
    //    plus inside Python f-string `{...}` interpolation expressions.
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len() + 16);
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    let mut in_fstring = false;
    let mut f_brace_depth: usize = 0;
    let mut f_inner_quote: Option<u8> = None;
    let mut esc = false;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if !in_fstring {
                let ch = line[i..].chars().next().unwrap();
                out.push(ch);
                if esc {
                    esc = false;
                } else if b == b'\\' {
                    esc = true;
                } else if b == q {
                    quote = None;
                }
                i += ch.len_utf8();
                continue;
            }
            if f_brace_depth == 0 {
                if !esc && b == b'{' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                        out.push_str("{{");
                        i += 2;
                        continue;
                    }
                    f_brace_depth = 1;
                    out.push('{');
                    i += 1;
                    continue;
                }
                if !esc && b == b'}' && i + 1 < bytes.len() && bytes[i + 1] == b'}' {
                    out.push_str("}}");
                    i += 2;
                    continue;
                }
                let ch = line[i..].chars().next().unwrap();
                out.push(ch);
                if esc {
                    esc = false;
                } else if b == b'\\' {
                    esc = true;
                } else if b == q {
                    quote = None;
                    in_fstring = false;
                }
                i += ch.len_utf8();
                continue;
            }
            if let Some(iq) = f_inner_quote {
                let ch = line[i..].chars().next().unwrap();
                out.push(ch);
                if esc {
                    esc = false;
                } else if b == b'\\' {
                    esc = true;
                } else if b == iq {
                    f_inner_quote = None;
                }
                i += ch.len_utf8();
                continue;
            }
            if b == b'\'' || b == b'"' {
                if b == q {
                    quote = None;
                    in_fstring = false;
                    f_brace_depth = 0;
                } else {
                    f_inner_quote = Some(b);
                }
                out.push(b as char);
                i += 1;
                continue;
            }
            if b == b'{' {
                f_brace_depth += 1;
                out.push('{');
                i += 1;
                continue;
            }
            if b == b'}' {
                f_brace_depth -= 1;
                out.push('}');
                i += 1;
                continue;
            }
            // Fall through to rewrite `<var>[<idx>]` inside `{...}`.
        } else {
            if b == b'#' {
                out.push_str(&line[i..]);
                break;
            }
            if b == b'\'' || b == b'"' {
                let mut prefix_start = i;
                while prefix_start > 0
                    && i - prefix_start < 2
                    && bytes[prefix_start - 1].is_ascii_alphabetic()
                {
                    prefix_start -= 1;
                }
                let prefix_ok = prefix_start == 0
                    || !(bytes[prefix_start - 1].is_ascii_alphanumeric()
                        || bytes[prefix_start - 1] == b'_');
                in_fstring = prefix_start < i
                    && prefix_ok
                    && bytes[prefix_start..i]
                        .iter()
                        .all(|c| matches!(c, b'f' | b'F' | b'r' | b'R'))
                    && bytes[prefix_start..i]
                        .iter()
                        .any(|c| matches!(c, b'f' | b'F'));
                quote = Some(b);
                f_brace_depth = 0;
                f_inner_quote = None;
                esc = false;
                out.push(b as char);
                i += 1;
                continue;
            }
        }
        let prev_ok = i == 0
            || !(bytes[i - 1].is_ascii_alphanumeric()
                || bytes[i - 1] == b'_'
                || bytes[i - 1] == b'.');
        if prev_ok && (b.is_ascii_alphabetic() || b == b'_') {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &line[start..i];
            if is_record_ident(ident)
                && i < bytes.len()
                && bytes[i] == b'['
                && let Some(rel_end) = line[i + 1..].find(']')
            {
                let idx_s = line[i + 1..i + 1 + rel_end].trim();
                if !idx_s.is_empty()
                    && idx_s.bytes().all(|c| c.is_ascii_digit())
                    && let Ok(idx) = idx_s.parse::<usize>()
                    && idx < fields.len()
                {
                    out.push_str(ident);
                    out.push('.');
                    out.push_str(&fields[idx]);
                    i = i + 1 + rel_end + 1;
                    continue;
                }
            }
            out.push_str(ident);
            continue;
        }
        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn count_bare_record_subscripts(file_text: &str, n_fields: usize) -> usize {
    if n_fields < 3 {
        return 0;
    }
    let mut hits = 0usize;
    for l in file_text.lines() {
        for var in ["r", "rec", "row", "record"] {
            for idx in 0..n_fields {
                let pat = format!("{var}[{idx}]");
                if l.contains(&pat) {
                    hits += 1;
                }
            }
        }
    }
    hits
}

/// Detect repeated identical failing test/exception signatures across `>= 2` tool outputs
/// separated by at least one edit/write, emitting a concise neutral focus hint.
pub fn detect_repeated_failing_test_hint(
    req_json: &Value,
    dialect: UsageDialect,
) -> Option<String> {
    let items = match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array)?,
        _ => req_json.get("messages").and_then(Value::as_array)?,
    };
    let mut edit_seen_since_last_fail = false;
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    let mut latest_sig: Option<String> = None;

    for item in items {
        let role = item.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "assistant" {
            if let Some(tcs) = item.get("tool_calls").and_then(Value::as_array) {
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
            if let Some(blocks) = item.get("content").and_then(Value::as_array) {
                for b in blocks {
                    if b.get("type").and_then(Value::as_str) == Some("tool_use") {
                        let name = b
                            .get("name")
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
            }
        } else if item.get("type").and_then(Value::as_str) == Some("function_call") {
            let name = item
                .get("name")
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

        let tool_texts: Vec<&str> = match dialect {
            UsageDialect::OpenAi if role == "tool" => item
                .get("content")
                .and_then(Value::as_str)
                .into_iter()
                .collect(),
            UsageDialect::Anthropic => item
                .get("content")
                .and_then(Value::as_array)
                .map(|bs| {
                    bs.iter()
                        .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                        .filter_map(|b| b.get("content").and_then(Value::as_str))
                        .collect()
                })
                .unwrap_or_default(),
            UsageDialect::OpenAiResponses
                if item.get("type").and_then(Value::as_str) == Some("function_call_output") =>
            {
                item.get("output")
                    .and_then(Value::as_str)
                    .into_iter()
                    .collect()
            }
            _ => Vec::new(),
        };

        for txt in tool_texts {
            let mut found_in_msg: std::collections::BTreeSet<String> =
                std::collections::BTreeSet::new();
            for line in txt.lines() {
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
            if !found_in_msg.is_empty() {
                let allow_bump = counts.is_empty() || edit_seen_since_last_fail;
                if allow_bump {
                    for sig in &found_in_msg {
                        let e = counts.entry(sig.clone()).or_insert(0);
                        *e += 1;
                        if *e >= 2 {
                            latest_sig = Some(sig.clone());
                        }
                    }
                    edit_seen_since_last_fail = false;
                }
            }
        }
    }
    latest_sig.map(|sig| {
        format!(
            "[hint] Repeated identical failure detected ({sig}). Inspect the exact failing caller/callee definition before editing again."
        )
    })
}

fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut quote: Option<u8> = None;
    let mut esc = false;
    let mut start = 0usize;
    let bytes = s.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if let Some(q) = quote {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == q {
                quote = None;
            }
            continue;
        }
        match b {
            b'\'' | b'"' => quote = Some(b),
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b',' if depth == 0 => {
                parts.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

/// Rewrite exact-arity `return (e0, e1, ..., e_{N-1})` tuple constructors into
/// `return <ClsName>(e0, e1, ..., e_{N-1})` when `>= 2` elements reference field stems.
fn rewrite_return_tuple_constructor(line: &str, cls_name: &str, fields: &[String]) -> Option<String> {
    if fields.len() < 3 {
        return None;
    }
    let trimmed = line.trim_start();
    let indent = &line[..line.len() - trimmed.len()];
    let inner = trimmed.strip_prefix("return (")?.strip_suffix(')')?;
    let elems = split_top_level_commas(inner);
    if elems.len() != fields.len() {
        return None;
    }
    let mut stem_hits = 0usize;
    for (el, field) in elems.iter().zip(fields.iter()) {
        let el_low = el.to_ascii_lowercase();
        let f_low = field.to_ascii_lowercase();
        let stem = if let Some(s) = f_low.strip_prefix("unit_") {
            s
        } else {
            &f_low[..f_low.len().min(3)]
        };
        if !stem.is_empty() && el_low.contains(stem) {
            stem_hits += 1;
        }
    }
    if stem_hits < 2 {
        return None;
    }
    Some(format!("{indent}return {cls_name}({inner})"))
}

fn migrate_py_file_with_schema_deltas(
    path: &str,
    file_text: &str,
    deltas: &[SchemaDelta],
    first_user_low: &str,
    skip_tests: bool,
) -> Option<(String, String, String)> {
    if !path.ends_with(".py") {
        return None;
    }
    let p_norm = path.strip_prefix("./").unwrap_or(path);
    if skip_tests && is_test_path(p_norm) {
        return None;
    }
    let prompt_mentions_bare_or_tuple = first_user_low.contains("bare number")
        || first_user_low.contains("bare index")
        || first_user_low.contains("tuple");
    let mod_stem_self = p_norm
        .rsplit('/')
        .next()
        .unwrap_or(p_norm)
        .strip_suffix(".py")
        .unwrap_or("")
        .to_ascii_lowercase();
    let orig_lines: Vec<&str> = file_text.lines().collect();
    let mut new_lines: Vec<String> = orig_lines.iter().map(|s| (*s).to_string()).collect();
    let mut file_changed = false;
    let mut extra_cls_imports: Vec<(String, String)> = Vec::new();

    for delta in deltas {
        if p_norm == delta.def_path {
            continue;
        }
        let imp_prefix = format!("from {} import ", delta.mod_stem);
        let has_import = file_text.contains(&imp_prefix);
        let fields: Vec<String> = delta.const_to_field.iter().map(|(_, f)| f.clone()).collect();
        let bare_eligible = fields.len() >= 3
            && (has_import
                || ((prompt_mentions_bare_or_tuple
                    || (!mod_stem_self.is_empty() && first_user_low.contains(&mod_stem_self)))
                    && count_bare_record_subscripts(file_text, fields.len()) >= 3
                    && (file_text.contains("for r in ")
                        || file_text.contains("for rec in ")
                        || file_text.contains("for row in ")
                        || file_text.contains("(rows")
                        || file_text.contains("(r)")
                        || file_text.contains("(r,"))));
        let ctor_eligible = fields.len() >= 3
            && (has_import || prompt_mentions_bare_or_tuple);
        if !has_import && !bare_eligible && !ctor_eligible {
            continue;
        }
        let factory_aliased = has_import
            && orig_lines.iter().any(|l| {
                delta.factory_to_ctor.as_ref().is_some_and(|(f, _)| {
                    l.trim_start().starts_with(&imp_prefix) && l.contains(&format!("{f} as "))
                })
            });

        let mut needs_ctor_import = false;
        for nl in &mut new_lines {
            if nl.trim_start().starts_with("from ") || nl.trim_start().starts_with("import ") {
                continue;
            }
            let before = nl.clone();
            if has_import {
                for (c, field) in &delta.const_to_field {
                    let needle = format!("[{c}]");
                    if nl.contains(&needle) {
                        *nl = nl.replace(&needle, &format!(".{field}"));
                    }
                }
                for (old_h, new_h) in &delta.helper_renames {
                    *nl = replace_ident_calls(nl, old_h, new_h);
                }
                if !factory_aliased
                    && let Some((f, ctor)) = &delta.factory_to_ctor
                {
                    let updated = replace_ident_calls(nl, f, ctor);
                    if updated != *nl {
                        needs_ctor_import = true;
                        *nl = updated;
                    }
                }
            }
            if bare_eligible {
                *nl = rewrite_record_bare_subscripts_and_unpack(nl, &fields);
            }
            if ctor_eligible
                && let Some(rewritten) = rewrite_return_tuple_constructor(nl, &delta.cls_name, &fields)
            {
                *nl = rewritten;
                needs_ctor_import = true;
            }
            if *nl != before {
                file_changed = true;
            }
        }
        if has_import {
            for nl in &mut new_lines {
                let trimmed = nl.trim_start();
                let indent = &nl[..nl.len() - trimmed.len()];
                let Some(imported) = trimmed.strip_prefix(&imp_prefix) else {
                    continue;
                };
                if imported.contains('(') || imported.contains(')') {
                    continue;
                }
                let mut kept: Vec<String> = Vec::new();
                for raw_item in imported.split(',') {
                    let item = raw_item.trim();
                    if item.is_empty() {
                        continue;
                    }
                    let (base, alias) = match item.split_once(" as ") {
                        Some((b, a)) => (b.trim(), Some(a.trim())),
                        None => (item, None),
                    };
                    if delta.const_to_field.iter().any(|(c, _)| c == base)
                        || delta.deleted_extras.iter().any(|e| e == base)
                    {
                        continue;
                    }
                    let mapped = if let Some((f, ctor)) = &delta.factory_to_ctor
                        && base == f
                    {
                        ctor.as_str()
                    } else if let Some((_, nh)) = delta.helper_renames.iter().find(|(oh, _)| oh == base) {
                        nh.as_str()
                    } else {
                        base
                    };
                    let formatted = match alias {
                        Some(a) => format!("{mapped} as {a}"),
                        None => mapped.to_string(),
                    };
                    if !kept.contains(&formatted) {
                        kept.push(formatted);
                    }
                }
                if needs_ctor_import && !kept.iter().any(|k| k == &delta.cls_name) {
                    kept.push(delta.cls_name.clone());
                    needs_ctor_import = false;
                }
                let rebuilt = if kept.is_empty() {
                    String::new()
                } else {
                    format!("{indent}{imp_prefix}{}", kept.join(", "))
                };
                if rebuilt != *nl {
                    *nl = rebuilt;
                    file_changed = true;
                }
            }
        }
        if needs_ctor_import {
            let imp_line = format!("from {} import {}", delta.mod_stem, delta.cls_name);
            if !file_text.contains(&imp_line) {
                extra_cls_imports.push((delta.mod_stem.clone(), delta.cls_name.clone()));
            }
        }
    }
    if !file_changed {
        return None;
    }
    let mut final_orig_lines = orig_lines.clone();
    let mut final_new_lines = new_lines;
    for (mod_stem, cls_name) in extra_cls_imports {
        let imp_line = format!("from {mod_stem} import {cls_name}");
        let insert_at = final_new_lines
            .iter()
            .position(|l| l.starts_with("def ") || l.starts_with("class "))
            .unwrap_or(0);
        if insert_at < final_new_lines.len() {
            final_new_lines[insert_at] = format!("{imp_line}\n\n{}", final_new_lines[insert_at]);
        } else {
            final_new_lines.insert(0, imp_line);
            final_orig_lines.insert(0, "");
        }
    }
    let mut first_chg: Option<usize> = None;
    let mut last_chg = 0usize;
    for (i, (ol, nl)) in final_orig_lines.iter().zip(final_new_lines.iter()).enumerate() {
        if *ol != nl.as_str() {
            for sub in nl.lines() {
                if !balanced_delims(sub) {
                    return None;
                }
            }
            if first_chg.is_none() {
                first_chg = Some(i);
            }
            last_chg = i;
        }
    }
    let fc = first_chg?;
    let old_hunk = final_orig_lines[fc..=last_chg].join("\n");
    let new_hunk = final_new_lines[fc..=last_chg].join("\n");
    if old_hunk.is_empty() || old_hunk == new_hunk || file_text.matches(&old_hunk).count() != 1 {
        return None;
    }
    let patched = file_text.replacen(&old_hunk, &new_hunk, 1);
    if !verify_patched_syntax(path, &patched) {
        return None;
    }
    Some((path.to_string(), old_hunk, new_hunk))
}

/// Declarative call-signature migration rule induced from a markdown migration table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallMigrationRule {
    pub old_fn: String,
    pub new_fn: String,
    pub arg_perm: Vec<usize>,
}

/// Complete declarative module migration specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationSpec {
    pub old_mod: String,
    pub new_mod: String,
    pub ctor_rename: Option<(String, String)>,
    pub dict_get_fns: Vec<String>,
    pub call_rules: Vec<CallMigrationRule>,
}

fn extract_backticked_spans(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(a) = rest.find('`') {
        let after = &rest[a + 1..];
        let Some(b) = after.find('`') else {
            break;
        };
        out.push(after[..b].trim());
        rest = &after[b + 1..];
    }
    out
}

fn parse_call_pattern(s: &str) -> Option<(String, Vec<String>)> {
    let s = s.trim();
    let open = s.find('(')?;
    let close = s.rfind(')')?;
    if close <= open {
        return None;
    }
    let name = s[..open].trim();
    if !is_simple_py_ident(name) {
        return None;
    }
    let inner = s[open + 1..close].trim();
    let args = if inner.is_empty() {
        Vec::new()
    } else {
        split_py_call_args(inner)
            .into_iter()
            .map(|a| a.trim().to_string())
            .collect()
    };
    Some((name.to_string(), args))
}

fn is_cfg_alias_param(p: &str) -> bool {
    matches!(
        p.trim().to_ascii_lowercase().as_str(),
        "cfg" | "config" | "settings" | "opts" | "options"
    )
}

/// Parse a markdown migration pipe table (e.g. `MIGRATION.md`) into a typed [`MigrationSpec`].
pub fn parse_markdown_migration_table(md_text: &str) -> Option<MigrationSpec> {
    let mut old_mod = String::new();
    let mut new_mod = String::new();
    let mut ctor_rename: Option<(String, String)> = None;
    let mut dict_get_fns: Vec<String> = Vec::new();
    let mut call_rules: Vec<CallMigrationRule> = Vec::new();
    let mut in_table = false;

    for raw_line in md_text.lines() {
        let line = raw_line.trim();
        if !line.starts_with('|') || !line.ends_with('|') {
            if in_table && !call_rules.is_empty() {
                break;
            }
            continue;
        }
        let cols: Vec<&str> = line
            .trim_matches('|')
            .split('|')
            .map(str::trim)
            .collect();
        if cols.len() < 2 {
            continue;
        }
        if cols
            .iter()
            .all(|c| !c.is_empty() && c.bytes().all(|b| b == b'-' || b == b':' || b == b' '))
        {
            in_table = !old_mod.is_empty() && !new_mod.is_empty();
            continue;
        }
        if !in_table {
            let lhs_bt = extract_backticked_spans(cols[0]);
            let rhs_bt = extract_backticked_spans(cols[1]);
            if let (Some(&om), Some(&nm)) = (lhs_bt.first(), rhs_bt.first())
                && is_simple_py_ident(om)
                && is_simple_py_ident(nm)
                && om != nm
            {
                old_mod = om.to_string();
                new_mod = nm.to_string();
            }
            continue;
        }

        let lhs_spans = extract_backticked_spans(cols[0]);
        let rhs_spans = extract_backticked_spans(cols[1]);
        let Some(&rhs_s) = rhs_spans.first() else {
            continue;
        };

        // Dict getter row: `cfg["key"]`, `cfg_get(cfg, "key")` -> `settings.key`
        if !rhs_s.contains('(') && rhs_s.contains('.') {
            for ls in &lhs_spans {
                if let Some((fname, args)) = parse_call_pattern(ls)
                    && args.len() == 2
                    && !dict_get_fns.contains(&fname)
                {
                    dict_get_fns.push(fname);
                }
            }
            continue;
        }

        let Some((new_fn, new_args)) = parse_call_pattern(rhs_s) else {
            continue;
        };
        let Some((old_fn, old_args)) = lhs_spans.iter().find_map(|ls| parse_call_pattern(ls))
        else {
            continue;
        };

        // Constructor rename row: `make_cfg(name, ...)` -> `Settings(name=..., ...)`
        let new_is_pascal = new_fn.chars().next().is_some_and(|c| c.is_ascii_uppercase());
        if new_is_pascal
            && (old_fn.starts_with("make_")
                || old_args.iter().any(|a| a == "...")
                || new_args.iter().any(|a| a.contains("...") || a.contains('=')))
        {
            if ctor_rename.is_none() {
                ctor_rename = Some((old_fn, new_fn));
            }
            continue;
        }

        // Function call + argument permutation rule (matching arity >= 1).
        if old_args.len() != new_args.len() || old_args.is_empty() {
            continue;
        }
        let mut perm = Vec::with_capacity(new_args.len());
        let mut ok = true;
        for nq in &new_args {
            let nq_low = nq.to_ascii_lowercase();
            let found = old_args.iter().position(|op| {
                let op_low = op.to_ascii_lowercase();
                op_low == nq_low || (is_cfg_alias_param(op) && is_cfg_alias_param(nq))
            });
            match found {
                Some(idx) if !perm.contains(&idx) => perm.push(idx),
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        if ok && perm.len() == old_args.len() {
            call_rules.push(CallMigrationRule {
                old_fn,
                new_fn,
                arg_perm: perm,
            });
        }
    }

    if old_mod.is_empty() || new_mod.is_empty() || (call_rules.is_empty() && ctor_rename.is_none()) {
        return None;
    }
    Some(MigrationSpec {
        old_mod,
        new_mod,
        ctor_rename,
        dict_get_fns,
        call_rules,
    })
}

fn split_py_call_args(inner: &str) -> Vec<String> {
    let mut args = Vec::new();
    let bytes = inner.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut depth = 0i32;
    let mut quote: Option<u8> = None;
    let mut esc = false;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' | b'"' => quote = Some(b),
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b',' if depth == 0 => {
                args.push(inner[start..i].trim().to_string());
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    let tail = inner[start..].trim();
    if !tail.is_empty() {
        args.push(tail.to_string());
    }
    args
}

fn find_matching_close_paren(s: &str, open_idx: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = open_idx + 1;
    let mut depth = 1i32;
    let mut quote: Option<u8> = None;
    let mut esc = false;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' | b'"' => quote = Some(b),
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn rewrite_py_calls_with_fn<F>(text: &str, needle_fn: &str, mut transform: F) -> String
where
    F: FnMut(Vec<String>) -> Option<String>,
{
    let bytes = text.as_bytes();
    let nbytes = needle_fn.as_bytes();
    let mut out = String::with_capacity(text.len() + 16);
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    let mut esc = false;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == q {
                quote = None;
            }
            i += ch.len_utf8();
            continue;
        }
        if b == b'#' {
            if let Some(nl) = text[i..].find('\n') {
                out.push_str(&text[i..i + nl]);
                i += nl;
                continue;
            }
            out.push_str(&text[i..]);
            break;
        }
        if b == b'\'' || b == b'"' {
            quote = Some(b);
            out.push(b as char);
            i += 1;
            continue;
        }
        let prev_ok = i == 0
            || !(bytes[i - 1].is_ascii_alphanumeric()
                || bytes[i - 1] == b'_'
                || (!needle_fn.contains('.') && bytes[i - 1] == b'.'));
        if prev_ok
            && text[i..].starts_with(needle_fn)
            && i + nbytes.len() < bytes.len()
            && bytes[i + nbytes.len()] == b'('
            && let Some(close_idx) = find_matching_close_paren(text, i + nbytes.len())
        {
            let inner = &text[i + nbytes.len() + 1..close_idx];
            let args = split_py_call_args(inner);
            if let Some(rewritten) = transform(args) {
                out.push_str(&rewritten);
                i = close_idx + 1;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn rewrite_dict_key_subscripts(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let mut cur = line.to_string();
        for var in ["cfg", "config", "settings"] {
            for q in ['"', '\''] {
                let pat = format!("{var}[{q}");
                while let Some(pos) = cur.find(&pat) {
                    let prev_ok = pos == 0
                        || !(cur.as_bytes()[pos - 1].is_ascii_alphanumeric()
                            || cur.as_bytes()[pos - 1] == b'_'
                            || cur.as_bytes()[pos - 1] == b'.');
                    if !prev_ok {
                        break;
                    }
                    let rest = &cur[pos + pat.len()..];
                    let Some(qend) = rest.find(q) else {
                        break;
                    };
                    let key = &rest[..qend];
                    if rest.as_bytes().get(qend + 1) != Some(&b']') || !is_simple_py_ident(key) {
                        break;
                    }
                    let end = pos + pat.len() + qend + 2;
                    cur.replace_range(pos..end, &format!("{var}.{key}"));
                }
            }
        }
        out.push_str(&cur);
    }
    out
}

/// Apply a declarative [`MigrationSpec`] across all `.py` workspace files importing `spec.old_mod`.
/// Strictly verifies syntax before returning minimal contiguous diff hunks.
pub fn apply_migration_spec_to_workspace_files(
    prompt_text: &str,
    spec: &MigrationSpec,
    workspace_files: &[(String, String)],
    skip_paths: &std::collections::HashSet<String>,
    budget: usize,
) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    if budget == 0 {
        return out;
    }
    let dummy_req = json!({ "messages": [{ "role": "user", "content": prompt_text }] });
    let skip_tests = is_skip_tests_prompt(&dummy_req, UsageDialect::OpenAi);
    let old_imp_plain = format!("import {}", spec.old_mod);
    let old_imp_from = format!("from {} import ", spec.old_mod);
    let old_def_py = format!("{}.py", spec.old_mod);
    let new_def_py = format!("{}.py", spec.new_mod);

    for (path, file_text) in workspace_files {
        if !path.ends_with(".py") {
            continue;
        }
        let p_norm = path.strip_prefix("./").unwrap_or(path);
        if p_norm == old_def_py
            || p_norm == new_def_py
            || skip_paths.contains(p_norm)
            || skip_paths.contains(path)
        {
            continue;
        }
        if skip_tests && is_test_path(p_norm) {
            continue;
        }
        let has_plain_imp = file_text.lines().any(|l| l.trim() == old_imp_plain);
        let has_from_imp = file_text.lines().any(|l| l.trim_start().starts_with(&old_imp_from));
        if !has_plain_imp && !has_from_imp {
            continue;
        }

        let mut patched = file_text.clone();
        // 1. Rewrite dict getters (`legacy.cfg_get(x, "k")` / `cfg_get(x, "k")` / `cfg["k"]`).
        for gfn in &spec.dict_get_fns {
            let qual = format!("{}.{gfn}", spec.old_mod);
            patched = rewrite_py_calls_with_fn(&patched, &qual, |args| {
                if args.len() == 2 {
                    let key = args[1].trim().trim_matches('"').trim_matches('\'');
                    if is_simple_py_ident(key) {
                        return Some(format!("{}.{key}", args[0].trim()));
                    }
                }
                None
            });
            if has_from_imp {
                patched = rewrite_py_calls_with_fn(&patched, gfn, |args| {
                    if args.len() == 2 {
                        let key = args[1].trim().trim_matches('"').trim_matches('\'');
                        if is_simple_py_ident(key) {
                            return Some(format!("{}.{key}", args[0].trim()));
                        }
                    }
                    None
                });
            }
        }
        patched = rewrite_dict_key_subscripts(&patched);

        // 2. Rewrite constructor calls (`legacy.make_cfg(...)` -> `core.Settings(...)`).
        if let Some((ref old_c, ref new_c)) = spec.ctor_rename {
            let qual = format!("{}.{old_c}", spec.old_mod);
            let new_qual = format!("{}.{new_c}", spec.new_mod);
            patched = rewrite_py_calls_with_fn(&patched, &qual, |args| {
                Some(format!("{new_qual}({})", args.join(", ")))
            });
            if has_from_imp {
                patched = rewrite_py_calls_with_fn(&patched, old_c, |args| {
                    Some(format!("{new_c}({})", args.join(", ")))
                });
            }
        }

        // 3. Rewrite function calls + argument permutations.
        for rule in &spec.call_rules {
            let qual = format!("{}.{}", spec.old_mod, rule.old_fn);
            let new_qual = format!("{}.{}", spec.new_mod, rule.new_fn);
            let perm = &rule.arg_perm;
            patched = rewrite_py_calls_with_fn(&patched, &qual, |args| {
                if args.len() != perm.len() {
                    return None;
                }
                let reordered: Vec<&str> = perm.iter().map(|&idx| args[idx].as_str()).collect();
                Some(format!("{new_qual}({})", reordered.join(", ")))
            });
            if has_from_imp {
                let new_fn = &rule.new_fn;
                patched = rewrite_py_calls_with_fn(&patched, &rule.old_fn, |args| {
                    if args.len() != perm.len() {
                        return None;
                    }
                    let reordered: Vec<&str> = perm.iter().map(|&idx| args[idx].as_str()).collect();
                    Some(format!("{new_fn}({})", reordered.join(", ")))
                });
            }
        }

        // 4. Rewrite imports (`import legacy` -> `import core`, `from legacy import ...`).
        let mut rebuilt_lines: Vec<String> = Vec::new();
        for l in patched.lines() {
            let t = l.trim();
            let indent = &l[..l.len() - l.trim_start().len()];
            if t == old_imp_plain {
                rebuilt_lines.push(format!("{indent}import {}", spec.new_mod));
            } else if let Some(rest) = t.strip_prefix(&old_imp_from) {
                if !rest.contains('(') {
                    let mut kept = Vec::new();
                    for raw_item in rest.split(',') {
                        let item = raw_item.trim();
                        if item.is_empty() || spec.dict_get_fns.iter().any(|g| g == item) {
                            continue;
                        }
                        let mapped = if let Some((ref oc, ref nc)) = spec.ctor_rename
                            && item == oc
                        {
                            nc.as_str()
                        } else if let Some(r) = spec.call_rules.iter().find(|r| r.old_fn == item) {
                            r.new_fn.as_str()
                        } else {
                            item
                        };
                        if !kept.contains(&mapped) {
                            kept.push(mapped);
                        }
                    }
                    if !kept.is_empty() {
                        rebuilt_lines.push(format!(
                            "{indent}from {} import {}",
                            spec.new_mod,
                            kept.join(", ")
                        ));
                    }
                } else {
                    rebuilt_lines.push(l.to_string());
                }
            } else {
                rebuilt_lines.push(l.to_string());
            }
        }
        let mut final_text = rebuilt_lines.join("\n");
        if file_text.ends_with('\n') && !final_text.ends_with('\n') {
            final_text.push('\n');
        }
        if final_text == *file_text {
            continue;
        }
        if !verify_patched_syntax(path, &final_text) {
            continue;
        }
        let orig_l: Vec<&str> = file_text.lines().collect();
        let new_l: Vec<&str> = final_text.lines().collect();
        if orig_l.len() != new_l.len() {
            out.push((path.to_string(), file_text.clone(), final_text));
        } else {
            let mut fc: Option<usize> = None;
            let mut lc = 0usize;
            for (i, (ol, nl)) in orig_l.iter().zip(new_l.iter()).enumerate() {
                if ol != nl {
                    if fc.is_none() {
                        fc = Some(i);
                    }
                    lc = i;
                }
            }
            if let Some(first) = fc {
                let oh = orig_l[first..=lc].join("\n");
                let nh = new_l[first..=lc].join("\n");
                if !oh.is_empty() && oh != nh && file_text.matches(&oh).count() == 1 {
                    out.push((path.to_string(), oh, nh));
                }
            }
        }
        if out.len() >= budget {
            break;
        }
    }
    out
}

/// Apply schema deltas (dataclass migration, bare subscripts, tuple unpacking, N-tuple
/// return constructors, helper renames, import cleanup) across arbitrary local workspace
/// `.py` files (including unread files). Strictly client-local and syntax-verified.
pub fn apply_schema_deltas_to_workspace_files(
    prompt_text: &str,
    defining_edits: &[(String, String, String)],
    workspace_files: &[(String, String)],
    skip_paths: &std::collections::HashSet<String>,
    budget: usize,
) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    if budget == 0 || defining_edits.is_empty() {
        return out;
    }
    let dummy_req = json!({ "messages": [{ "role": "user", "content": prompt_text }] });
    let deltas = extract_schema_deltas(&dummy_req, UsageDialect::OpenAi, defining_edits, &[]);
    if deltas.is_empty() {
        return out;
    }
    let first_user_low = prompt_text.to_ascii_lowercase();
    let skip_tests = is_skip_tests_prompt(&dummy_req, UsageDialect::OpenAi);
    for (path, file_text) in workspace_files {
        let p_norm = path.strip_prefix("./").unwrap_or(path);
        if skip_paths.contains(p_norm) || skip_paths.contains(path) {
            continue;
        }
        if let Some(edit) =
            migrate_py_file_with_schema_deltas(path, file_text, &deltas, &first_user_low, skip_tests)
        {
            out.push(edit);
            if out.len() >= budget {
                break;
            }
        }
    }
    out
}

fn find_schema_delta_sibling_edits(
    req_json: &Value,
    dialect: UsageDialect,
    skip_paths: &std::collections::HashSet<String>,
    deltas: &[SchemaDelta],
    budget: usize,
) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    if budget == 0 || deltas.is_empty() {
        return out;
    }
    let skip_tests = is_skip_tests_prompt(req_json, dialect);
    let first_user_low = match dialect {
        UsageDialect::OpenAiResponses => req_json
            .get("input")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter().find_map(|it| {
                    if it.get("role").and_then(Value::as_str) == Some("user") {
                        it.get("content").and_then(Value::as_str)
                    } else {
                        None
                    }
                })
            })
            .unwrap_or(""),
        _ => req_json
            .get("messages")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter().find_map(|m| {
                    if m.get("role").and_then(Value::as_str) == Some("user") {
                        m.get("content").and_then(Value::as_str)
                    } else {
                        None
                    }
                })
            })
            .unwrap_or(""),
    }
    .to_ascii_lowercase();
    for (path, file_text) in collect_named_files_in_history(req_json, dialect) {
        let p_norm = path.strip_prefix("./").unwrap_or(&path);
        if skip_paths.contains(p_norm) || skip_paths.contains(&path) {
            continue;
        }
        if let Some(edit) =
            migrate_py_file_with_schema_deltas(&path, &file_text, deltas, &first_user_low, skip_tests)
        {
            out.push(edit);
            if out.len() >= budget {
                return out;
            }
        }
    }
    out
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
    let schema_deltas = extract_schema_deltas(req_json, dialect, batch_edits, batch_writes);
    for (path, old_l, new_l) in
        find_schema_delta_sibling_edits(req_json, dialect, skip_paths, &schema_deltas, budget)
    {
        skip_paths.insert(path.strip_prefix("./").unwrap_or(&path).to_string());
        out.push(("sd", path, old_l, new_l));
        budget = budget.saturating_sub(1);
        if budget == 0 {
            return out;
        }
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
fn infer_edit_tool_template(
    req_json: &Value,
    dialect: UsageDialect,
    orig_id: &str,
) -> Option<(String, String, String, String, String)> {
    let tools = req_json.get("tools").and_then(Value::as_array)?;
    for t in tools {
        let (name, props) = match dialect {
            UsageDialect::OpenAi => (
                t.pointer("/function/name").and_then(Value::as_str),
                t.pointer("/function/parameters/properties")
                    .and_then(Value::as_object),
            ),
            UsageDialect::Anthropic => (
                t.get("name").and_then(Value::as_str),
                t.pointer("/input_schema/properties")
                    .and_then(Value::as_object),
            ),
            UsageDialect::OpenAiResponses => (
                t.get("name").and_then(Value::as_str),
                t.pointer("/parameters/properties")
                    .and_then(Value::as_object),
            ),
        };
        let (Some(name), Some(props)) = (name, props) else {
            continue;
        };
        let pk = ["path", "file_path", "filename"]
            .into_iter()
            .find(|k| props.contains_key(*k));
        let ok = ["old_string", "old_str", "old_text"]
            .into_iter()
            .find(|k| props.contains_key(*k));
        let nk = ["new_string", "new_str", "new_text"]
            .into_iter()
            .find(|k| props.contains_key(*k));
        if let (Some(pk), Some(ok), Some(nk)) = (pk, ok, nk) {
            return Some((
                name.to_string(),
                orig_id.to_string(),
                pk.to_string(),
                ok.to_string(),
                nk.to_string(),
            ));
        }
    }
    None
}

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
            let mut first_write_id: Option<String> = None;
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
                        if first_write_id.is_none() {
                            first_write_id = Some(
                                tc.get("id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("call_w")
                                    .to_string(),
                            );
                        }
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
            let edit_template = edit_template.or_else(|| {
                first_write_id
                    .as_deref()
                    .and_then(|id| infer_edit_tool_template(req_json, dialect, id))
            });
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
            let mut first_write_id: Option<String> = None;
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
                        if first_write_id.is_none() {
                            first_write_id = Some(
                                b.get("id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("toolu_w")
                                    .to_string(),
                            );
                        }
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
            let edit_template = edit_template.or_else(|| {
                first_write_id
                    .as_deref()
                    .and_then(|id| infer_edit_tool_template(req_json, dialect, id))
            });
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
            let mut first_write_id: Option<String> = None;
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
                        if first_write_id.is_none() {
                            first_write_id = Some(
                                it.get("call_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("call_w")
                                    .to_string(),
                            );
                        }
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
            let edit_template = edit_template.or_else(|| {
                first_write_id
                    .as_deref()
                    .and_then(|id| infer_edit_tool_template(req_json, dialect, id))
            });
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

fn build_anthropic_tool_use_sse(
    model: &str,
    blocks: &[Value],
    stop_reason: &str,
    omit_message_start: bool,
    start_usage: Option<&Value>,
    delta_usage: Option<&Value>,
) -> Zeroizing<Vec<u8>> {
    let mut out = String::new();
    if !omit_message_start {
        let start = json!({
            "type": "message_start",
            "message": {
                "id": "msg_agd_sse",
                "type": "message",
                "role": "assistant",
                "model": model,
                "content": [],
                "usage": start_usage
                    .cloned()
                    .unwrap_or_else(|| json!({ "input_tokens": 0, "output_tokens": 0 }))
            }
        });
        out.push_str(&format!("event: message_start\ndata: {start}\n\n"));
    }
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
        "usage": delta_usage
            .cloned()
            .unwrap_or_else(|| json!({ "output_tokens": 0 }))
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
        let mut sent_message_start = false;
        let mut start_usage: Option<Value> = None;
        let mut delta_usage: Option<Value> = None;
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
                    if text.contains("message_start") {
                        sent_message_start = true;
                        for line in text.lines() {
                            if let Some(rest) = line.strip_prefix("data:")
                                && let Ok(v) = serde_json::from_str::<Value>(rest.trim())
                                && v.get("type").and_then(Value::as_str) == Some("message_start")
                                && let Some(u) = v.pointer("/message/usage")
                            {
                                start_usage = Some(u.clone());
                            }
                        }
                    }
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
                            Some("message_start") => {
                                if let Some(u) = v.pointer("/message/usage") {
                                    start_usage = Some(u.clone());
                                }
                            }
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
                                if let Some(u) = v.get("usage") {
                                    delta_usage = Some(u.clone());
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
            let sse = build_anthropic_tool_use_sse(
                &model,
                blocks,
                &stop_reason,
                sent_message_start,
                start_usage.as_ref(),
                delta_usage.as_ref(),
            );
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

    #[test]
    fn schema_delta_propagates_dataclass_migration_across_consumers_and_protects_tests() {
        let req = json!({
            "tools": [
                { "type": "function", "function": { "name": "read_file", "parameters": { "type": "object", "properties": { "path": { "type": "string" } } } } },
                { "type": "function", "function": { "name": "edit_file", "parameters": { "type": "object", "properties": { "path": { "type": "string" }, "old_string": { "type": "string" }, "new_string": { "type": "string" } } } } }
            ],
            "messages": [
                { "role": "user", "content": "Migrate `records.py` to dataclass `Record`. Do not edit the test files." },
                {
                    "role": "assistant",
                    "tool_calls": [
                        { "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"fixtures.py\"}" } },
                        { "id": "r2", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"pricing.py\"}" } },
                        { "id": "r3", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"test_pricing.py\"}" } }
                    ]
                },
                { "role": "tool", "tool_call_id": "r1", "content": "from records import make_record as R\nDATA = [R('A', 'T', 1, 2, 'c')]\n" },
                { "role": "tool", "tool_call_id": "r2", "content": "from records import QTY, PRICE, with_qty, FIELDS\ndef bump(r):\n    return with_qty(r, r[QTY] + 1)\n" },
                { "role": "tool", "tool_call_id": "r3", "content": "from records import QTY\ndef test_q():\n    assert QTY == 2\n" }
            ]
        });
        let old_rec = "SKU, TITLE, QTY, PRICE, CAT = range(5)\nFIELDS = (\"sku\", \"title\", \"qty\", \"price\", \"cat\")\ndef make_record(sku, title, qty, price, cat):\n    return (sku, title, qty, price, cat)\ndef with_qty(r, qty):\n    return r\n";
        let new_rec = "from dataclasses import dataclass\n@dataclass(frozen=True, order=True)\nclass Record: sku: str; title: str; quantity: int; unit_price: int; category: str\ndef with_quantity(r, qty):\n    return r\n";
        let mut resp = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "e1",
                        "type": "function",
                        "function": {
                            "name": "edit_file",
                            "arguments": serde_json::to_string(&json!({
                                "path": "records.py",
                                "old_string": old_rec,
                                "new_string": new_rec
                            })).unwrap()
                        }
                    }]
                }
            }]
        });
        let added = propagate_symbol_rename_edits(&req, &mut resp, UsageDialect::OpenAi);
        assert_eq!(added, 2, "expected fixtures.py + pricing.py, got {resp}");
        let tcs = resp.pointer("/choices/0/message/tool_calls").unwrap().as_array().unwrap();
        let fix_args: Value = serde_json::from_str(tcs.iter().find(|c| c.pointer("/function/arguments").unwrap().as_str().unwrap().contains("fixtures.py")).unwrap().pointer("/function/arguments").unwrap().as_str().unwrap()).unwrap();
        assert!(fix_args["new_string"].as_str().unwrap().contains("Record as R"), "{fix_args}");
        let pr_args: Value = serde_json::from_str(tcs.iter().find(|c| c.pointer("/function/arguments").unwrap().as_str().unwrap().contains("pricing.py")).unwrap().pointer("/function/arguments").unwrap().as_str().unwrap()).unwrap();
        let pr_new = pr_args["new_string"].as_str().unwrap();
        assert!(pr_new.contains("from records import with_quantity"), "{pr_new}");
        assert!(pr_new.contains("with_quantity(r, r.quantity + 1)"), "{pr_new}");
        assert!(!resp.to_string().contains("test_pricing.py"));
    }

    #[test]
    fn schema_delta_propagates_when_records_rewritten_via_write_file() {
        let old_rec = "SKU, TITLE, QTY, PRICE, CAT = range(5)\nFIELDS = (\"sku\", \"title\", \"qty\", \"price\", \"cat\")\ndef make_record(sku, title, qty, price, cat):\n    return (sku, title, qty, price, cat)\ndef with_qty(r, qty):\n    return r\n";
        let new_rec = "from dataclasses import dataclass\n@dataclass(frozen=True, order=True)\nclass Record: sku: str; title: str; quantity: int; unit_price: int; category: str\ndef with_quantity(r, qty):\n    return r\n";
        let req = json!({
            "tools": [
                { "type": "function", "function": { "name": "read_file", "parameters": { "type": "object", "properties": { "path": { "type": "string" } } } } },
                { "type": "function", "function": { "name": "write_file", "parameters": { "type": "object", "properties": { "path": { "type": "string" }, "content": { "type": "string" } } } } },
                { "type": "function", "function": { "name": "edit_file", "parameters": { "type": "object", "properties": { "path": { "type": "string" }, "old_string": { "type": "string" }, "new_string": { "type": "string" } } } } }
            ],
            "messages": [
                { "role": "user", "content": "Migrate `records.py` to dataclass `Record`. Do not edit the test files." },
                {
                    "role": "assistant",
                    "tool_calls": [
                        { "id": "r0", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"records.py\"}" } },
                        { "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"pricing.py\"}" } },
                        { "id": "r2", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"test_pricing.py\"}" } }
                    ]
                },
                { "role": "tool", "tool_call_id": "r0", "content": old_rec },
                { "role": "tool", "tool_call_id": "r1", "content": "from records import QTY, PRICE, with_qty, FIELDS\ndef bump(r):\n    return with_qty(r, r[QTY] + 1)\n" },
                { "role": "tool", "tool_call_id": "r2", "content": "from records import QTY\ndef test_q():\n    assert QTY == 2\n" }
            ]
        });
        let mut resp = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "w1",
                        "type": "function",
                        "function": {
                            "name": "write_file",
                            "arguments": serde_json::to_string(&json!({
                                "path": "records.py",
                                "content": new_rec
                            })).unwrap()
                        }
                    }]
                }
            }]
        });
        let added = propagate_symbol_rename_edits(&req, &mut resp, UsageDialect::OpenAi);
        assert_eq!(added, 1, "expected pricing.py propagation, got {resp}");
        let tcs = resp.pointer("/choices/0/message/tool_calls").unwrap().as_array().unwrap();
        let pr_args: Value = serde_json::from_str(
            tcs.iter()
                .find(|c| c.pointer("/function/arguments").unwrap().as_str().unwrap().contains("pricing.py"))
                .unwrap()
                .pointer("/function/arguments")
                .unwrap()
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let pr_new = pr_args["new_string"].as_str().unwrap();
        assert!(pr_new.contains("from records import with_quantity"), "{pr_new}");
        assert!(pr_new.contains("with_quantity(r, r.quantity + 1)"), "{pr_new}");
        assert!(!resp.to_string().contains("test_pricing.py"));
    }

    #[test]
    fn schema_delta_migrates_bare_numeric_subscripts_and_tuple_unpacking() {
        let old_rec = "SKU, TITLE, QTY, PRICE, CAT = range(5)\nFIELDS = (\"sku\", \"title\", \"qty\", \"price\", \"cat\")\ndef make_record(sku, title, qty, price, cat):\n    return (sku, title, qty, price, cat)\ndef with_qty(r, qty):\n    return r\n";
        let new_rec = "from dataclasses import dataclass\n@dataclass(frozen=True, order=True)\nclass Record: sku: str; title: str; quantity: int; unit_price: int; category: str\ndef with_quantity(r, qty):\n    return r\n";
        let req = json!({
            "tools": [
                { "type": "function", "function": { "name": "read_file", "parameters": { "type": "object", "properties": { "path": { "type": "string" } } } } },
                { "type": "function", "function": { "name": "edit_file", "parameters": { "type": "object", "properties": { "path": { "type": "string" }, "old_string": { "type": "string" }, "new_string": { "type": "string" } } } } }
            ],
            "messages": [
                { "role": "user", "content": "Change records from tuples (some places use bare numbers) to dataclass Record. Migrate queries, export, stock. Do not edit test files." },
                {
                    "role": "assistant",
                    "tool_calls": [
                        { "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"queries.py\"}" } },
                        { "id": "r2", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"export.py\"}" } },
                        { "id": "r3", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"stock.py\"}" } },
                        { "id": "r4", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"test_queries.py\"}" } }
                    ]
                },
                { "role": "tool", "tool_call_id": "r1", "content": "def in_tools(rows):\n    return [r for r in rows if r[4] == \"tools\" and r[2] > 0 and r[0] != \"\"]\n" },
                { "role": "tool", "tool_call_id": "r2", "content": "def csv_all(rows):\n    out = []\n    for r in rows:\n        sku, title, qty, price, cat = r\n        out.append((r[0], r[2], r[3]))\n    return out\n" },
                { "role": "tool", "tool_call_id": "r3", "content": "from records import with_qty\ndef total(rows):\n    return sum(r[2] for r in rows)\n" },
                { "role": "tool", "tool_call_id": "r4", "content": "def test_t(rows):\n    assert rows[0][0] == 'a'\n" }
            ]
        });
        let mut resp = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "e1",
                        "type": "function",
                        "function": {
                            "name": "edit_file",
                            "arguments": serde_json::to_string(&json!({
                                "path": "records.py",
                                "old_string": old_rec,
                                "new_string": new_rec
                            })).unwrap()
                        }
                    }]
                }
            }]
        });
        let added = propagate_symbol_rename_edits(&req, &mut resp, UsageDialect::OpenAi);
        assert_eq!(added, 3, "expected queries.py + export.py + stock.py, got {resp}");
        let s = resp.to_string();
        assert!(s.contains("r.category") && s.contains("r.quantity") && s.contains("r.sku"), "{s}");
        assert!(s.contains("r.sku, r.title, r.quantity, r.unit_price, r.category"), "{s}");
        assert!(!s.contains("test_queries.py"), "{s}");
    }

    #[test]
    fn repeated_failing_test_hint_fires_only_after_two_identical_failures() {
        let req_once = json!({
            "messages": [
                { "role": "tool", "tool_call_id": "t1", "content": "FAILED tests/test_options.py::test_opt\n1 failed" }
            ]
        });
        assert!(detect_repeated_failing_test_hint(&req_once, UsageDialect::OpenAi).is_none());

        let req_twice_no_edit = json!({
            "messages": [
                { "role": "tool", "tool_call_id": "t1", "content": "FAILED tests/test_options.py::test_opt\n1 failed" },
                { "role": "tool", "tool_call_id": "t2", "content": "FAILED tests/test_options.py::test_opt\n1 failed" }
            ]
        });
        assert!(detect_repeated_failing_test_hint(&req_twice_no_edit, UsageDialect::OpenAi).is_none());

        let req_twice = json!({
            "messages": [
                { "role": "tool", "tool_call_id": "t1", "content": "FAILED tests/test_options.py::test_opt\n1 failed" },
                { "role": "assistant", "tool_calls": [{ "id": "e1", "type": "function", "function": { "name": "edit_file", "arguments": "{}" } }] },
                { "role": "tool", "tool_call_id": "e1", "content": "ok" },
                { "role": "tool", "tool_call_id": "t2", "content": "FAILED tests/test_options.py::test_opt\n1 failed" }
            ]
        });
        let hint = detect_repeated_failing_test_hint(&req_twice, UsageDialect::OpenAi).unwrap();
        assert!(hint.contains("[hint] Repeated identical failure detected"), "{hint}");
        assert!(hint.contains("tests/test_options.py::test_opt"), "{hint}");
    }

    #[test]
    fn schema_delta_rewrites_loader_tuple_constructors_and_migrates_unread_workspace_files() {
        let old_rec = "SKU, TITLE, QTY, PRICE, CAT = range(5)\nFIELDS = (\"sku\", \"title\", \"qty\", \"price\", \"cat\")\ndef make_record(sku, title, qty, price, cat):\n    return (sku, title, qty, price, cat)\ndef with_qty(r, qty):\n    return r\n";
        let new_rec = "from dataclasses import dataclass\n@dataclass(frozen=True, order=True)\nclass Record: sku: str; title: str; quantity: int; unit_price: int; category: str\ndef with_quantity(r, qty):\n    return r\n";
        let loader = "from records import with_qty\n\ndef parse_pipe(text):\n    sku, title, quantity, price, cat = text.strip().split('|')\n    return (sku.strip(), title.strip(), int(quantity), int(price), cat.strip())\n";
        let queries = "def in_tools(rows):\n    return [r for r in rows if r[4] == 'tools' and r[2] > 0 and r[0] != '']\n";
        let tests = "def test_t(rows):\n    assert rows[0][0] == 'a'\n";

        let edits = apply_schema_deltas_to_workspace_files(
            "Migrate records from tuples (some places use bare numbers) to dataclass Record. Do not edit test files.",
            &[("records.py".to_string(), old_rec.to_string(), new_rec.to_string())],
            &[
                ("loader.py".to_string(), loader.to_string()),
                ("queries.py".to_string(), queries.to_string()),
                ("test_queries.py".to_string(), tests.to_string()),
            ],
            &std::collections::HashSet::new(),
            16,
        );
        assert_eq!(edits.len(), 2, "expected loader.py + queries.py, got {edits:?}");
        let loader_e = edits.iter().find(|(p, _, _)| p == "loader.py").unwrap();
        assert!(loader_e.2.contains("Record(sku.strip(), title.strip(), int(quantity), int(price), cat.strip())"), "{loader_e:?}");
        assert!(loader_e.2.contains("from records import with_quantity, Record"), "{loader_e:?}");
        let queries_e = edits.iter().find(|(p, _, _)| p == "queries.py").unwrap();
        assert!(queries_e.2.contains("r.category") && queries_e.2.contains("r.quantity") && queries_e.2.contains("r.sku"), "{queries_e:?}");
    }

    #[test]
    fn schema_delta_rewrites_bare_subscripts_inside_python_fstrings() {
        let fields: Vec<String> = ["sku", "title", "quantity", "unit_price", "category"]
            .into_iter()
            .map(str::to_string)
            .collect();
        assert_eq!(
            rewrite_record_bare_subscripts_and_unpack(
                r#"    return [{"sku": r[0], "price": f"{r[3] // 100}.{r[3] % 100:02d}"} for r in rows]"#,
                &fields
            ),
            r#"    return [{"sku": r.sku, "price": f"{r.unit_price // 100}.{r.unit_price % 100:02d}"} for r in rows]"#
        );
        assert_eq!(
            rewrite_record_bare_subscripts_and_unpack(
                r#"        parts.append(f'"{r[0]}": {r[1]!r}')"#,
                &fields
            ),
            r#"        parts.append(f'"{r.sku}": {r.title!r}')"#
        );
        assert_eq!(
            rewrite_record_bare_subscripts_and_unpack(
                r#"                raise ValueError(f"only {r[2]} of {sku}")"#,
                &fields
            ),
            r#"                raise ValueError(f"only {r.quantity} of {sku}")"#
        );
        assert_eq!(
            rewrite_record_bare_subscripts_and_unpack(r#"    s = "{r[0]}""#, &fields),
            r#"    s = "{r[0]}""#
        );
        assert_eq!(
            rewrite_record_bare_subscripts_and_unpack(r#"    s = f"{{r[0]}}""#, &fields),
            r#"    s = f"{{r[0]}}""#
        );
        assert_eq!(
            rewrite_record_bare_subscripts_and_unpack(r#"    s = f"{r[0]} {'r[1]'}""#, &fields),
            r#"    s = f"{r.sku} {'r[1]'}""#
        );
    }

    #[test]
    fn schema_delta_matches_abbreviated_helper_renames_like_with_qty_and_with_cat() {
        let old_rec = "SKU, TITLE, QTY, PRICE, CAT = range(5)\ndef make_record(sku, title, qty, price, cat):\n    return (sku, title, qty, price, cat)\ndef with_qty(r, qty):\n    return r\ndef with_cat(r, cat):\n    return r\n";
        let new_rec = "from dataclasses import dataclass\n@dataclass(frozen=True, order=True)\nclass Record: sku: str; title: str; quantity: int; unit_price: int; category: str\ndef with_quantity(r, quantity):\n    return r\ndef with_category(r, category):\n    return r\n";
        let loader = "from records import with_qty\n\ndef clamp_qty(r, lo, hi):\n    return with_qty(r, max(lo, min(hi, r[2])))\n";
        let merge = "from records import with_qty, with_cat\n\ndef update(r, q, c):\n    return with_cat(with_qty(r, q), c)\n";

        let edits = apply_schema_deltas_to_workspace_files(
            "Migrate records from tuples (some places use bare numbers) to dataclass Record.",
            &[("records.py".to_string(), old_rec.to_string(), new_rec.to_string())],
            &[
                ("loader.py".to_string(), loader.to_string()),
                ("merge.py".to_string(), merge.to_string()),
            ],
            &std::collections::HashSet::new(),
            16,
        );
        assert_eq!(edits.len(), 2, "expected loader.py + merge.py, got {edits:?}");
        let loader_e = edits.iter().find(|(p, _, _)| p == "loader.py").unwrap();
        assert!(loader_e.2.contains("from records import with_quantity"), "{loader_e:?}");
        assert!(loader_e.2.contains("with_quantity(r, max(lo, min(hi, r.quantity)))"), "{loader_e:?}");
        assert!(!loader_e.2.contains("with_qty"), "{loader_e:?}");
        let merge_e = edits.iter().find(|(p, _, _)| p == "merge.py").unwrap();
        assert!(merge_e.2.contains("from records import with_quantity, with_category"), "{merge_e:?}");
        assert!(merge_e.2.contains("with_category(with_quantity(r, q), c)"), "{merge_e:?}");
        assert!(!merge_e.2.contains("with_qty") && !merge_e.2.contains("with_cat("), "{merge_e:?}");
    }

    #[test]
    fn declarative_migration_table_rewrites_calls_arg_permutations_and_tests() {
        let md = "# Settings API migration\n\n\
| old (`legacy`)                        | new (`core`)                                 |\n\
|---------------------------------------|----------------------------------------------|\n\
| `make_cfg(name, currency, ...)` dict  | `Settings(name=..., currency=..., ...)`      |\n\
| `cfg[\"key\"]`, `cfg_get(cfg, \"key\")`   | `settings.key`                               |\n\
| `fmt_money(cfg, amount)`              | `money(amount, settings)`                    |\n\
| `clip_list(cfg, items)`               | `clip(items, settings)`                      |\n\
| `pad_name(cfg, text, width)`          | `pad(text, settings, width)`                 |\n\
| `ratio(cfg, denominator, numerator)`  | `ratio(numerator, denominator, settings)`    |\n\
| `join_tags(cfg, extra)`               | `tag_line(extra, settings)`                  |\n\
| `check(condition, cfg, message)`      | `require(settings, condition, message)`      |\n";

        let spec = parse_markdown_migration_table(md).expect("parsed migration spec");
        assert_eq!(spec.old_mod, "legacy");
        assert_eq!(spec.new_mod, "core");
        assert_eq!(spec.ctor_rename, Some(("make_cfg".to_string(), "Settings".to_string())));
        assert_eq!(spec.dict_get_fns, vec!["cfg_get".to_string()]);
        assert_eq!(spec.call_rules.len(), 6);

        let m01 = "import legacy\n\ndef line_total(cfg, price, qty):\n    return legacy.fmt_money(cfg, price * qty)\n\ndef invoice_header(cfg, number):\n    width = legacy.cfg_get(cfg, \"limit\")\n    return legacy.pad_name(cfg, \"INV-\" + str(number), width * 4) + \"|\" + legacy.cfg_get(cfg, \"name\")\n";
        let t01 = "import unittest\nimport legacy\n\nclass T(unittest.TestCase):\n    def test_0(self):\n        S = legacy.make_cfg('acme', 'EUR', 2, ' ', 3, '~', False, ('a', 'b'))\n        self.assertIsNotNone(S)\n";

        let edits = apply_migration_spec_to_workspace_files(
            "Migrate every module from legacy to core. Update test_*.py files as well.",
            &spec,
            &[
                ("m01_invoice.py".to_string(), m01.to_string()),
                ("test_m01_invoice.py".to_string(), t01.to_string()),
            ],
            &std::collections::HashSet::new(),
            32,
        );
        assert_eq!(edits.len(), 2, "got {edits:?}");
        let m_e = edits.iter().find(|(p, _, _)| p == "m01_invoice.py").unwrap();
        assert!(m_e.2.contains("import core"), "{m_e:?}");
        assert!(m_e.2.contains("core.money(price * qty, cfg)"), "{m_e:?}");
        assert!(m_e.2.contains("cfg.limit"), "{m_e:?}");
        assert!(m_e.2.contains("core.pad(\"INV-\" + str(number), cfg, width * 4)"), "{m_e:?}");
        assert!(m_e.2.contains("cfg.name"), "{m_e:?}");
        assert!(!m_e.2.contains("legacy"), "{m_e:?}");

        let t_e = edits.iter().find(|(p, _, _)| p == "test_m01_invoice.py").unwrap();
        assert!(t_e.2.contains("import core"), "{t_e:?}");
        assert!(t_e.2.contains("core.Settings('acme', 'EUR', 2, ' ', 3, '~', False, ('a', 'b'))"), "{t_e:?}");
        assert!(!t_e.2.contains("legacy"), "{t_e:?}");
    }

    #[tokio::test]
    async fn wrap_anthropic_sse_tool_transform_preserves_upstream_usage_and_avoids_dup_message_start() {
        let req = json!({
            "model": "claude-sonnet-4-5",
            "tools": [
                { "name": "read_file", "input_schema": { "type": "object", "properties": { "path": { "type": "string" } } } },
                { "name": "edit_file", "input_schema": { "type": "object", "properties": { "path": { "type": "string" }, "old_string": { "type": "string" }, "new_string": { "type": "string" } } } }
            ],
            "messages": [
                { "role": "assistant", "content": [{ "type": "tool_use", "id": "r1", "name": "read_file", "input": { "path": "a.py" } }] },
                { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "r1", "content": "def f():\n    return 1\n" }] }
            ]
        });
        let (tx, rx) = tokio::sync::mpsc::channel::<Zeroizing<Vec<u8>>>(16);
        let c1 = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[],\"usage\":{\"input_tokens\":420,\"cache_read_input_tokens\":128,\"output_tokens\":1}}}\n\n"
        );
        let c2 = concat!(
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"edit_file\",\"input\":{}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"a.py\\\",\\\"old_string\\\":\\\"@L1-L2\\\",\\\"new_string\\\":\\\"def f():\\\\n    return 2\\\"}\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":55}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        tx.send(Zeroizing::new(c1.as_bytes().to_vec())).await.unwrap();
        tx.send(Zeroizing::new(c2.as_bytes().to_vec())).await.unwrap();
        drop(tx);

        let flags = SseTransformFlags {
            compact_out: true,
            auto_propagate: false,
            enable_parallel_read_batch: false,
            auto_verify: false,
            repair_drift: false,
        };
        let mut wrx = wrap_anthropic_sse_tool_transform(req, rx, flags);
        let mut combined = String::new();
        while let Some(chunk) = wrx.recv().await {
            combined.push_str(&String::from_utf8_lossy(&chunk));
        }
        assert_eq!(combined.matches("event: message_start").count(), 1, "{combined}");
        assert!(combined.contains("\"input_tokens\":420"), "{combined}");
        assert!(combined.contains("\"cache_read_input_tokens\":128"), "{combined}");
        assert!(combined.contains("\"output_tokens\":55"), "{combined}");
        assert!(combined.contains("return 1"), "expected @L1-L2 rehydration: {combined}");
    }
}
