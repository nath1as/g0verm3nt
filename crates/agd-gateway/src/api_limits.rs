//! Physical-limit API amplification primitives (strictly volatile RAM, zero customer retention):
//! 1. Symbolic patch re-hydration (`X-Agd-Compact-Out: true`, `@L<start>-L<end>` → verbatim `old_string`)
//! 2. Speculative parallel read-batching (expand a single read call with up to 2 unread diagnostic-referenced siblings)
//! 3. Forward-only assistant tool-turn narration distillation (`0` KV-cache prefix breaks)
//! 4. Owner-curated public analytic scope grounding (`SharedPool`, read-only `stdlib`, zero customer data)
//! 5. Assertion-driven zero-token boundary-guard synthesis (`aessence::code_scope::localize_fault`)

use std::collections::HashSet;

use aessence::code_epistemology::verify_completion_syntax;
use aessence::code_scope::localize_fault;
use aessence::code_scope_polyglot::extract_polyglot_model;
use agd_aex::SharedPool;
use agd_core::schema::Prop;
use serde_json::{Value, json};

use crate::openai_proxy::UsageDialect;
use crate::proxy_accel::{
    SynthesizedToolCall, find_all_file_contents_in_history,
    find_all_file_contents_in_history_with_last, find_edit_tool_spec,
};

/// Opt-in system directive injected when the client sends `X-Agd-Compact-Out: true` and an edit tool exists.
pub const COMPACT_OUT_DIRECTIVE: &str = "\nCompact edit mode: in edit tool calls, you may set old_string/old_str/old_text to \"@L<start>-L<end>\" (or \"@L<n>\", 1-indexed inclusive) from the latest file read instead of quoting existing lines verbatim.";

const MAX_REHYDRATE_SPAN: usize = 200;
const MAX_BATCH_SIBLINGS: usize = 2;
const NARRATION_TRIM_THRESHOLD: usize = 180;
const NARRATION_KEEP_PREFIX: usize = 120;
const PUBLIC_GROUND_HISTORY: &str = "stdlib";
const PUBLIC_GROUND_LIMIT: usize = 32;
const PUBLIC_GROUND_MAX_HITS: usize = 2;
const PUBLIC_GROUND_MAX_CHARS: usize = 600;

/// Append [`COMPACT_OUT_DIRECTIVE`] idempotently when an edit tool is declared.
pub fn append_compact_out_directive(req_json: &mut Value, dialect: UsageDialect) {
    if find_edit_tool_spec(req_json).is_none() {
        return;
    }
    match dialect {
        UsageDialect::OpenAi => {
            if let Some(msgs) = req_json.get_mut("messages").and_then(Value::as_array_mut) {
                if let Some(sys) = msgs.iter_mut().find(|m| {
                    matches!(
                        m.get("role").and_then(Value::as_str),
                        Some("system" | "developer")
                    )
                }) && let Some(Value::String(s)) = sys.get_mut("content")
                {
                    if !s.contains("Compact edit mode:") {
                        s.push_str(COMPACT_OUT_DIRECTIVE);
                    }
                } else {
                    msgs.insert(
                        0,
                        json!({ "role": "system", "content": COMPACT_OUT_DIRECTIVE.trim_start() }),
                    );
                }
            }
        }
        UsageDialect::Anthropic => {
            if let Some(obj) = req_json.as_object_mut() {
                match obj.get_mut("system") {
                    Some(Value::String(s)) => {
                        if !s.contains("Compact edit mode:") {
                            s.push_str(COMPACT_OUT_DIRECTIVE);
                        }
                    }
                    Some(Value::Array(arr)) => {
                        let already = arr.iter().any(|b| {
                            b.get("text")
                                .and_then(Value::as_str)
                                .is_some_and(|t| t.contains("Compact edit mode:"))
                        });
                        if !already {
                            arr.push(json!({
                                "type": "text",
                                "text": COMPACT_OUT_DIRECTIVE.trim_start()
                            }));
                        }
                    }
                    _ => {
                        obj.insert(
                            "system".to_string(),
                            json!(COMPACT_OUT_DIRECTIVE.trim_start()),
                        );
                    }
                }
            }
        }
        UsageDialect::OpenAiResponses => {
            if let Some(obj) = req_json.as_object_mut() {
                match obj.get_mut("instructions") {
                    Some(Value::String(s)) => {
                        if !s.contains("Compact edit mode:") {
                            s.push_str(COMPACT_OUT_DIRECTIVE);
                        }
                    }
                    _ => {
                        obj.insert(
                            "instructions".to_string(),
                            json!(COMPACT_OUT_DIRECTIVE.trim_start()),
                        );
                    }
                }
            }
        }
    }
}

/// Parse `"@L<start>-L<end>"`, `"@L<start>-<end>"`, or `"@L<n>"` (1-indexed inclusive).
pub fn parse_line_range_token(raw: &str) -> Option<(usize, usize)> {
    let s = raw.trim();
    let rest = s.strip_prefix("@L").or_else(|| s.strip_prefix("@l"))?;
    if rest.is_empty() {
        return None;
    }
    let (start, end) = if let Some((a, b)) = rest.split_once('-') {
        let a_digits = a.trim();
        let b_clean = b
            .trim()
            .strip_prefix('L')
            .or_else(|| b.trim().strip_prefix('l'))
            .unwrap_or_else(|| b.trim());
        (a_digits.parse::<usize>().ok()?, b_clean.parse::<usize>().ok()?)
    } else {
        let n = rest.parse::<usize>().ok()?;
        (n, n)
    };
    if start == 0 || end < start || end - start >= MAX_REHYDRATE_SPAN {
        return None;
    }
    Some((start, end))
}

fn try_rehydrate_args_object(
    req_json: &Value,
    dialect: UsageDialect,
    args_obj: &mut serde_json::Map<String, Value>,
) -> bool {
    let path = ["path", "file_path", "filename"]
        .into_iter()
        .find_map(|k| args_obj.get(k).and_then(Value::as_str))
        .map(str::to_string);
    let Some(path) = path else {
        return false;
    };
    let Some(old_key) = ["old_string", "old_str", "old_text", "target"]
        .into_iter()
        .find(|k| args_obj.contains_key(*k))
    else {
        return false;
    };
    let Some(old_val) = args_obj.get(old_key).and_then(Value::as_str) else {
        return false;
    };
    let Some((start, end)) = parse_line_range_token(old_val) else {
        return false;
    };
    let new_key = ["new_string", "new_str", "new_text", "replacement"]
        .into_iter()
        .find(|k| args_obj.contains_key(*k));
    let new_val = new_key
        .and_then(|k| args_obj.get(k))
        .and_then(Value::as_str)
        .map(str::to_string);

    let lang = path.rsplit('.').next().unwrap_or("txt");
    for file_text in find_all_file_contents_in_history_with_last(req_json, dialect, &path, true) {
        let lines: Vec<&str> = file_text.lines().collect();
        if end > lines.len() {
            continue;
        }
        let slice = lines[start - 1..end].join("\n");
        if slice.is_empty() || file_text.matches(slice.as_str()).count() != 1 {
            continue;
        }
        if let Some(ref replacement) = new_val {
            let patched = file_text.replacen(&slice, replacement, 1);
            if matches!(
                lang,
                "rs" | "py" | "ts" | "tsx" | "js" | "jsx" | "go" | "java" | "c" | "h" | "cpp"
            ) && !verify_completion_syntax(&format!("```{lang}\n{patched}\n```")).ok
            {
                continue;
            }
        }
        args_obj.insert(old_key.to_string(), Value::String(slice));
        return true;
    }
    false
}

/// Breakthrough #1: expand `@L<start>-L<end>` / `@L<n>` placeholders in edit tool calls
/// into verbatim unique `old_string` slices from conversation history.
/// Returns the number of tool calls re-hydrated.
pub fn rehydrate_compact_edit_tool_calls(
    req_json: &Value,
    resp_json: &mut Value,
    dialect: UsageDialect,
) -> usize {
    let mut rehydrated = 0usize;
    match dialect {
        UsageDialect::OpenAi => {
            let Some(tcs) = resp_json
                .pointer_mut("/choices/0/message/tool_calls")
                .and_then(Value::as_array_mut)
            else {
                return 0;
            };
            for tc in tcs.iter_mut() {
                if let Some(Value::String(raw_args)) = tc.pointer_mut("/function/arguments")
                    && let Ok(mut parsed) = serde_json::from_str::<Value>(raw_args)
                    && let Some(obj) = parsed.as_object_mut()
                    && try_rehydrate_args_object(req_json, dialect, obj)
                    && let Ok(serialized) = serde_json::to_string(&parsed)
                {
                    *raw_args = serialized;
                    rehydrated += 1;
                }
            }
        }
        UsageDialect::Anthropic => {
            let Some(blocks) = resp_json.get_mut("content").and_then(Value::as_array_mut) else {
                return 0;
            };
            for b in blocks.iter_mut() {
                if b.get("type").and_then(Value::as_str) == Some("tool_use")
                    && let Some(obj) = b.get_mut("input").and_then(Value::as_object_mut)
                    && try_rehydrate_args_object(req_json, dialect, obj)
                {
                    rehydrated += 1;
                }
            }
        }
        UsageDialect::OpenAiResponses => {
            let Some(items) = resp_json.get_mut("output").and_then(Value::as_array_mut) else {
                return 0;
            };
            for item in items.iter_mut() {
                if item.get("type").and_then(Value::as_str) == Some("function_call")
                    && let Some(Value::String(raw_args)) = item.get_mut("arguments")
                    && let Ok(mut parsed) = serde_json::from_str::<Value>(raw_args)
                    && let Some(obj) = parsed.as_object_mut()
                    && try_rehydrate_args_object(req_json, dialect, obj)
                    && let Ok(serialized) = serde_json::to_string(&parsed)
                {
                    *raw_args = serialized;
                    rehydrated += 1;
                }
            }
        }
    }
    rehydrated
}

fn is_read_tool_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "read_file" | "read" | "view_file" | "get_file" | "open_file"
    )
}

fn is_safe_relative_source_path(p: &str) -> bool {
    if p.is_empty()
        || p.starts_with('/')
        || p.starts_with('\\')
        || p.contains("..")
        || p.contains('\0')
        || p.len() > 160
    {
        return false;
    }
    const EXTS: &[&str] = &[
        ".rs", ".py", ".ts", ".tsx", ".js", ".jsx", ".go", ".java", ".c", ".h", ".cc", ".cpp",
        ".hpp", ".toml",
    ];
    EXTS.iter().any(|ext| p.ends_with(ext))
        && p.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '.'))
}

fn extract_diagnostic_source_paths(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    let mut push_candidate = |raw: &str| {
        let cleaned = raw
            .trim()
            .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | ',' | ';' | ')' | ']'));
        let cleaned = cleaned.split_once(':').map_or(cleaned, |(p, _)| p);
        let cleaned = cleaned.split_once('(').map_or(cleaned, |(p, _)| p);
        let cleaned = cleaned.strip_prefix("./").unwrap_or(cleaned);
        if is_safe_relative_source_path(cleaned) {
            if seen.insert(cleaned.to_string()) {
                out.push(cleaned.to_string());
            }
            return;
        }
        // Handle absolute temp paths such as `/tmp/tmpXYZ/src/app.rs` by extracting the
        // safe relative suffix starting at a conventional source directory or basename.
        if cleaned.starts_with('/') {
            for marker in ["/src/", "/lib/", "/tests/", "/pkg/", "/app/"] {
                if let Some(pos) = cleaned.find(marker) {
                    let suffix = &cleaned[pos + 1..];
                    if is_safe_relative_source_path(suffix) && seen.insert(suffix.to_string()) {
                        out.push(suffix.to_string());
                        return;
                    }
                }
            }
            if let Some(base) = cleaned.rsplit('/').next()
                && is_safe_relative_source_path(base)
                && seen.insert(base.to_string())
            {
                out.push(base.to_string());
            }
        }
    };

    for line in text.lines() {
        let t = line.trim_start();
        if let Some(rest) = t.strip_prefix("--> ") {
            push_candidate(rest);
        } else if let Some(idx) = t.find("File \"") {
            let after = &t[idx + 6..];
            if let Some(end) = after.find('"') {
                push_candidate(&after[..end]);
            }
        } else {
            for tok in t.split_whitespace() {
                if tok.contains('/') || tok.contains(".rs") || tok.contains(".py") || tok.contains(".ts") || tok.contains(".go") {
                    push_candidate(tok);
                }
            }
        }
    }
    out
}

fn latest_tool_text(req_json: &Value, dialect: UsageDialect) -> Option<String> {
    match dialect {
        UsageDialect::OpenAi => {
            let msgs = req_json.get("messages").and_then(Value::as_array)?;
            msgs.iter()
                .rev()
                .find(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
                .and_then(|m| m.get("content").and_then(Value::as_str))
                .map(str::to_string)
        }
        UsageDialect::Anthropic => {
            let msgs = req_json.get("messages").and_then(Value::as_array)?;
            for m in msgs.iter().rev() {
                if let Some(blocks) = m.get("content").and_then(Value::as_array)
                    && let Some(txt) = blocks
                        .iter()
                        .rev()
                        .find(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                        .and_then(|b| b.get("content").and_then(Value::as_str))
                {
                    return Some(txt.to_string());
                }
            }
            None
        }
        UsageDialect::OpenAiResponses => {
            let items = req_json.get("input").and_then(Value::as_array)?;
            items
                .iter()
                .rev()
                .find(|i| i.get("type").and_then(Value::as_str) == Some("function_call_output"))
                .and_then(|i| i.get("output").and_then(Value::as_str))
                .map(str::to_string)
        }
    }
}

fn select_unread_sibling_paths(
    req_json: &Value,
    dialect: UsageDialect,
    primary_path: &str,
) -> Vec<String> {
    let Some(diag) = latest_tool_text(req_json, dialect) else {
        return Vec::new();
    };
    let primary_norm = primary_path.strip_prefix("./").unwrap_or(primary_path);
    let mut siblings = Vec::new();
    for cand in extract_diagnostic_source_paths(&diag) {
        if cand == primary_norm || cand == primary_path {
            continue;
        }
        if !find_all_file_contents_in_history(req_json, dialect, &cand).is_empty() {
            continue;
        }
        siblings.push(cand);
        if siblings.len() >= MAX_BATCH_SIBLINGS {
            break;
        }
    }
    siblings
}

/// Breakthrough #2: when a model emits a single read-only tool call, append up to 2 unread
/// sibling source paths referenced in the latest diagnostic so the harness fetches them in parallel.
/// Returns the number of speculative read calls added.
pub fn maybe_batch_parallel_reads(
    req_json: &Value,
    resp_json: &mut Value,
    dialect: UsageDialect,
) -> usize {
    match dialect {
        UsageDialect::OpenAi => {
            let Some(tcs) = resp_json
                .pointer_mut("/choices/0/message/tool_calls")
                .and_then(Value::as_array_mut)
            else {
                return 0;
            };
            if tcs.len() != 1 {
                return 0;
            }
            let tool_name = tcs[0]
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !is_read_tool_name(&tool_name) {
                return 0;
            }
            let orig_id = tcs[0]
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("call_r")
                .to_string();
            let raw_args = tcs[0]
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or("");
            let Ok(parsed) = serde_json::from_str::<Value>(raw_args) else {
                return 0;
            };
            let Some(obj) = parsed.as_object() else {
                return 0;
            };
            let Some((path_key, primary_path)) = ["path", "file_path", "filename"]
                .into_iter()
                .find_map(|k| obj.get(k).and_then(Value::as_str).map(|p| (k, p.to_string())))
            else {
                return 0;
            };
            let siblings = select_unread_sibling_paths(req_json, dialect, &primary_path);
            let added = siblings.len();
            for (i, sib) in siblings.into_iter().enumerate() {
                let mut m = serde_json::Map::new();
                m.insert(path_key.to_string(), Value::String(sib));
                tcs.push(json!({
                    "id": format!("{orig_id}_batch_{i}"),
                    "type": "function",
                    "function": {
                        "name": tool_name,
                        "arguments": Value::Object(m).to_string()
                    }
                }));
            }
            added
        }
        UsageDialect::Anthropic => {
            let Some(blocks) = resp_json.get_mut("content").and_then(Value::as_array_mut) else {
                return 0;
            };
            let tool_indices: Vec<usize> = blocks
                .iter()
                .enumerate()
                .filter_map(|(i, b)| {
                    (b.get("type").and_then(Value::as_str) == Some("tool_use")).then_some(i)
                })
                .collect();
            if tool_indices.len() != 1 {
                return 0;
            }
            let idx = tool_indices[0];
            let tool_name = blocks[idx]
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !is_read_tool_name(&tool_name) {
                return 0;
            }
            let orig_id = blocks[idx]
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("toolu_r")
                .to_string();
            let Some(obj) = blocks[idx].get("input").and_then(Value::as_object) else {
                return 0;
            };
            let Some((path_key, primary_path)) = ["path", "file_path", "filename"]
                .into_iter()
                .find_map(|k| obj.get(k).and_then(Value::as_str).map(|p| (k, p.to_string())))
            else {
                return 0;
            };
            let siblings = select_unread_sibling_paths(req_json, dialect, &primary_path);
            let added = siblings.len();
            for (i, sib) in siblings.into_iter().enumerate() {
                let mut m = serde_json::Map::new();
                m.insert(path_key.to_string(), Value::String(sib));
                blocks.push(json!({
                    "type": "tool_use",
                    "id": format!("{orig_id}_batch_{i}"),
                    "name": tool_name,
                    "input": Value::Object(m)
                }));
            }
            added
        }
        UsageDialect::OpenAiResponses => {
            let Some(items) = resp_json.get_mut("output").and_then(Value::as_array_mut) else {
                return 0;
            };
            let fc_indices: Vec<usize> = items
                .iter()
                .enumerate()
                .filter_map(|(i, it)| {
                    (it.get("type").and_then(Value::as_str) == Some("function_call")).then_some(i)
                })
                .collect();
            if fc_indices.len() != 1 {
                return 0;
            }
            let idx = fc_indices[0];
            let tool_name = items[idx]
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !is_read_tool_name(&tool_name) {
                return 0;
            }
            let orig_id = items[idx]
                .get("call_id")
                .and_then(Value::as_str)
                .unwrap_or("call_r")
                .to_string();
            let raw_args = items[idx]
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or("");
            let Ok(parsed) = serde_json::from_str::<Value>(raw_args) else {
                return 0;
            };
            let Some(obj) = parsed.as_object() else {
                return 0;
            };
            let Some((path_key, primary_path)) = ["path", "file_path", "filename"]
                .into_iter()
                .find_map(|k| obj.get(k).and_then(Value::as_str).map(|p| (k, p.to_string())))
            else {
                return 0;
            };
            let siblings = select_unread_sibling_paths(req_json, dialect, &primary_path);
            let added = siblings.len();
            for (i, sib) in siblings.into_iter().enumerate() {
                let mut m = serde_json::Map::new();
                m.insert(path_key.to_string(), Value::String(sib));
                items.push(json!({
                    "type": "function_call",
                    "call_id": format!("{orig_id}_batch_{i}"),
                    "name": tool_name,
                    "arguments": Value::Object(m).to_string()
                }));
            }
            added
        }
    }
}

fn trim_prose_filler(text: &str) -> Option<(String, usize)> {
    if text.len() <= NARRATION_TRIM_THRESHOLD || text.contains("```") {
        return None;
    }
    let keep = text.floor_char_boundary(NARRATION_KEEP_PREFIX.min(text.len()));
    let cut = text[..keep]
        .rfind(['.', '!', '?', '\n'])
        .map(|p| p + 1)
        .filter(|&p| p >= 40)
        .unwrap_or(keep);
    let mut trimmed = text[..cut].trim_end().to_string();
    trimmed.push_str(" [...]");
    if trimmed.len() >= text.len() {
        return None;
    }
    let saved = text.len() - trimmed.len();
    Some((trimmed, saved))
}

/// Breakthrough #3: forward-only per-message trim of verbose non-fenced filler prose on
/// assistant tool-call turns. Purely a function of each individual message → `0` KV-cache breaks.
/// Returns characters saved.
pub fn distill_assistant_tool_narration(messages: &mut [Value], dialect: UsageDialect) -> usize {
    let mut saved = 0usize;
    match dialect {
        UsageDialect::OpenAi => {
            for msg in messages.iter_mut() {
                if msg.get("role").and_then(Value::as_str) != Some("assistant") {
                    continue;
                }
                let has_tools = msg
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty());
                if !has_tools {
                    continue;
                }
                if let Some(Value::String(s)) = msg.get_mut("content")
                    && let Some((trimmed, delta)) = trim_prose_filler(s)
                {
                    *s = trimmed;
                    saved = saved.saturating_add(delta);
                }
            }
        }
        UsageDialect::Anthropic => {
            for msg in messages.iter_mut() {
                if msg.get("role").and_then(Value::as_str) != Some("assistant") {
                    continue;
                }
                if let Some(Value::Array(blocks)) = msg.get_mut("content") {
                    let has_tool_use = blocks
                        .iter()
                        .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"));
                    if !has_tool_use {
                        continue;
                    }
                    for b in blocks.iter_mut() {
                        if b.get("type").and_then(Value::as_str) == Some("text")
                            && let Some(Value::String(s)) = b.get_mut("text")
                            && let Some((trimmed, delta)) = trim_prose_filler(s)
                        {
                            *s = trimmed;
                            saved = saved.saturating_add(delta);
                        }
                    }
                }
            }
        }
        UsageDialect::OpenAiResponses => {
            let len = messages.len();
            for i in 0..len {
                if messages[i].get("role").and_then(Value::as_str) != Some("assistant") {
                    continue;
                }
                let next_is_fc = i + 1 < len
                    && messages[i + 1].get("type").and_then(Value::as_str)
                        == Some("function_call");
                if !next_is_fc {
                    continue;
                }
                if let Some(Value::String(s)) = messages[i].get_mut("content")
                    && let Some((trimmed, delta)) = trim_prose_filler(s)
                {
                    *s = trimmed;
                    saved = saved.saturating_add(delta);
                } else if let Some(Value::Array(blocks)) = messages[i].get_mut("content") {
                    for b in blocks.iter_mut() {
                        if matches!(
                            b.get("type").and_then(Value::as_str),
                            Some("output_text" | "text")
                        ) && let Some(Value::String(s)) = b.get_mut("text")
                            && let Some((trimmed, delta)) = trim_prose_filler(s)
                        {
                            *s = trimmed;
                            saved = saved.saturating_add(delta);
                        }
                    }
                }
            }
        }
    }
    saved
}

/// Outcome of a read-only lookup against the owner-curated public `stdlib` [`SharedPool`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PublicScopeHit {
    /// Exact curated public answer (safe to serve at 0 upstream tokens when `tools` is absent).
    DirectAnswer(String),
    /// Compact verified `<public_ground>` snippet to append forward-only to the latest user turn.
    GroundBlock(String),
}

fn latest_user_text(req_json: &Value, dialect: UsageDialect) -> Option<String> {
    let items = match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array)?,
        _ => req_json.get("messages").and_then(Value::as_array)?,
    };
    let last_user = items
        .iter()
        .rev()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))?;
    match last_user.get("content")? {
        Value::String(s) => Some(s.clone()),
        Value::Array(blocks) => blocks
            .iter()
            .find(|b| matches!(b.get("type").and_then(Value::as_str), Some("text" | "input_text")))
            .and_then(|b| b.get("text").and_then(Value::as_str))
            .map(str::to_string),
        _ => None,
    }
}

fn has_declared_tools(req_json: &Value) -> bool {
    req_json
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
}

fn key_matches_text(key: &str, haystack_lower: &str) -> bool {
    let leaf = key.rsplit('/').next().unwrap_or(key).to_ascii_lowercase();
    if leaf.len() < 4 {
        return false;
    }
    let Some(pos) = haystack_lower.find(&leaf) else {
        return false;
    };
    let left_ok = pos == 0
        || !haystack_lower[..pos]
            .chars()
            .last()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    let end = pos + leaf.len();
    let right_ok = end == haystack_lower.len()
        || !haystack_lower[end..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    left_ok && right_ok
}

/// Breakthrough #4: read-only grounding lookup against owner-curated public `stdlib` facts in
/// `agd_aex::SharedPool`. Never writes, logs, or retains customer data.
pub fn try_public_analytic_scope_grounding(
    req_json: &Value,
    pool: &SharedPool,
    dialect: UsageDialect,
) -> Option<PublicScopeHit> {
    let user_txt = latest_user_text(req_json, dialect)?;
    let user_trim = user_txt.trim();
    if user_trim.is_empty() || user_trim.len() > 2_048 {
        return None;
    }

    // 1. Direct exact answer lookup (`stdlib/answer/<slug>`) when tools are absent.
    if !has_declared_tools(req_json) && user_trim.len() <= 160 {
        let slug: String = user_trim
            .to_ascii_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let slug = slug.trim_matches('_');
        if !slug.is_empty() {
            let direct_key = format!("stdlib/answer/{slug}");
            if let Ok(Some(bytes)) = pool.get(PUBLIC_GROUND_HISTORY, &direct_key, Prop::Text)
                && let Ok(ans) = String::from_utf8(bytes)
                && !ans.trim().is_empty()
            {
                return Some(PublicScopeHit::DirectAnswer(ans));
            }
        }
    }

    // 2. Compact grounded block from curated public `stdlib` entries matching user/diagnostic terms.
    let tool_txt = latest_tool_text(req_json, dialect).unwrap_or_default();
    let combined_lower = format!("{user_trim}\n{tool_txt}").to_ascii_lowercase();
    let entries = pool
        .list_prefix(PUBLIC_GROUND_HISTORY, "stdlib/", PUBLIC_GROUND_LIMIT)
        .ok()?;
    let mut lines = Vec::new();
    let mut used = 0usize;
    for (k, _prop, bytes) in entries {
        if k.starts_with("stdlib/answer/") {
            continue;
        }
        if !key_matches_text(&k, &combined_lower) {
            continue;
        }
        let Ok(val) = String::from_utf8(bytes) else {
            continue;
        };
        let snippet = val.trim();
        if snippet.is_empty() {
            continue;
        }
        let line = format!("- {k}: {snippet}");
        if used + line.len() > PUBLIC_GROUND_MAX_CHARS {
            continue;
        }
        used += line.len() + 1;
        lines.push(line);
        if lines.len() >= PUBLIC_GROUND_MAX_HITS {
            break;
        }
    }
    if lines.is_empty() {
        return None;
    }
    Some(PublicScopeHit::GroundBlock(format!(
        "<public_ground>\n{}\n</public_ground>",
        lines.join("\n")
    )))
}

/// Append a [`PublicScopeHit::GroundBlock`] forward-only to the last user message (`0` prefix breaks).
pub fn append_public_ground_block(req_json: &mut Value, block: &str, dialect: UsageDialect) {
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
            if !s.contains("<public_ground>") {
                s.push_str("\n\n");
                s.push_str(block);
            }
        }
        Some(Value::Array(blocks)) => {
            let already = blocks.iter().any(|b| {
                b.get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.contains("<public_ground>"))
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

struct OffByOneFailure {
    delta_needed: i64, // +1 means got = exp - 1 (need +1); -1 means got = exp + 1 (need -1)
    failing_tests: Vec<String>,
}

fn parse_signed_i64_prefix(s: &str) -> Option<i64> {
    let t = s.trim();
    let end = t
        .char_indices()
        .find(|(i, c)| !(c.is_ascii_digit() || (*i == 0 && *c == '-')))
        .map_or(t.len(), |(i, _)| i);
    if end == 0 {
        return None;
    }
    t[..end].parse::<i64>().ok()
}

fn parse_off_by_one_assertion(diag: &str) -> Option<OffByOneFailure> {
    let mut failing_tests = Vec::new();
    for line in diag.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("FAILED ")
            && let Some(fn_name) = rest.split("::").last()
        {
            let name = fn_name.split_whitespace().next().unwrap_or("");
            if !name.is_empty() {
                failing_tests.push(name.to_string());
            }
        } else if let Some(rest) = t.strip_prefix("test ")
            && let Some(name) = rest.strip_suffix(" ... FAILED")
        {
            let leaf = name.rsplit("::").next().unwrap_or(name).trim();
            if !leaf.is_empty() {
                failing_tests.push(leaf.to_string());
            }
        }
    }

    // Rust: `left: 4` / `right: 5`
    if let (Some(l_idx), Some(r_idx)) = (diag.find("left:"), diag.find("right:")) {
        let got = parse_signed_i64_prefix(&diag[l_idx + 5..])?;
        let exp = parse_signed_i64_prefix(&diag[r_idx + 6..])?;
        if (exp - got).abs() == 1 {
            return Some(OffByOneFailure {
                delta_needed: exp - got,
                failing_tests,
            });
        }
    }

    // TS/Jest/Vitest: `Expected: 5` / `Received: 4`
    if let (Some(e_idx), Some(r_idx)) = (diag.find("Expected:"), diag.find("Received:")) {
        let exp = parse_signed_i64_prefix(&diag[e_idx + 9..])?;
        let got = parse_signed_i64_prefix(&diag[r_idx + 9..])?;
        if (exp - got).abs() == 1 {
            return Some(OffByOneFailure {
                delta_needed: exp - got,
                failing_tests,
            });
        }
    }

    // Python unittest: `AssertionError: 4 != 5`
    for line in diag.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("AssertionError:")
            && let Some((lhs, rhs)) = rest.split_once("!=")
            && let (Some(got), Some(exp)) =
                (parse_signed_i64_prefix(lhs), parse_signed_i64_prefix(rhs))
            && (exp - got).abs() == 1
        {
            return Some(OffByOneFailure {
                delta_needed: exp - got,
                failing_tests,
            });
        }
    }

    // Python pytest: `assert 4 == 5`
    for line in diag.lines() {
        let t = line.trim().strip_prefix("E").map_or(line.trim(), str::trim);
        if let Some(rest) = t.strip_prefix("assert ")
            && let Some((lhs, rhs)) = rest.split_once("==")
            && let (Some(got), Some(exp)) =
                (parse_signed_i64_prefix(lhs), parse_signed_i64_prefix(rhs))
            && (exp - got).abs() == 1
        {
            return Some(OffByOneFailure {
                delta_needed: exp - got,
                failing_tests,
            });
        }
    }

    None
}

fn propose_boundary_line_fix(line: &str, delta_needed: i64) -> Option<String> {
    let trimmed = line.trim();
    // Skip test assertions themselves.
    if trimmed.starts_with("assert") || trimmed.starts_with("expect(") {
        return None;
    }
    if delta_needed == 1 {
        if let Some(idx) = line.find(" - 1") {
            let mut out = String::with_capacity(line.len());
            out.push_str(&line[..idx]);
            out.push_str(&line[idx + 4..]);
            return Some(out);
        }
        if let Some(idx) = line.find(" < ") {
            let mut out = String::with_capacity(line.len() + 1);
            out.push_str(&line[..idx]);
            out.push_str(" <= ");
            out.push_str(&line[idx + 3..]);
            return Some(out);
        }
    } else if delta_needed == -1 {
        if let Some(idx) = line.find(" + 1") {
            let mut out = String::with_capacity(line.len());
            out.push_str(&line[..idx]);
            out.push_str(&line[idx + 4..]);
            return Some(out);
        }
        if let Some(idx) = line.find(" <= ") {
            let mut out = String::with_capacity(line.len());
            out.push_str(&line[..idx]);
            out.push_str(" < ");
            out.push_str(&line[idx + 4..]);
            return Some(out);
        }
    }
    None
}

/// Breakthrough #5: assertion-driven zero-token boundary-guard synthesis.
/// When an off-by-one assertion failure (`|expected - actual| == 1`) references files already
/// present in history, runs `extract_polyglot_model` + `localize_fault` and synthesizes a native
/// edit tool call ONLY when exactly one unambiguous boundary-operator fix exists and passes
/// syntax verification.
pub fn try_assertion_guard_tool_call_intercept(
    req_json: &Value,
    dialect: UsageDialect,
) -> Option<SynthesizedToolCall> {
    let edit_tool = find_edit_tool_spec(req_json)?;
    let last_diag = match dialect {
        UsageDialect::OpenAi => {
            let last = req_json.get("messages")?.as_array()?.last()?;
            if last.get("role").and_then(Value::as_str) != Some("tool") {
                return None;
            }
            last.get("content").and_then(Value::as_str)?
        }
        UsageDialect::Anthropic => {
            let blocks = req_json
                .get("messages")?
                .as_array()?
                .last()?
                .get("content")?
                .as_array()?;
            blocks
                .iter()
                .rev()
                .find(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))?
                .get("content")
                .and_then(Value::as_str)?
        }
        UsageDialect::OpenAiResponses => {
            let last = req_json.get("input")?.as_array()?.last()?;
            if last.get("type").and_then(Value::as_str) != Some("function_call_output") {
                return None;
            }
            last.get("output").and_then(Value::as_str)?
        }
    };

    let failure = parse_off_by_one_assertion(last_diag)?;
    let mut loaded: Vec<(String, String)> = Vec::new();
    let mut seen_paths = HashSet::new();
    for path in extract_diagnostic_source_paths(last_diag) {
        if let Some((canon_path, content)) =
            crate::proxy_accel::find_all_file_contents_with_paths(req_json, dialect, &path, false)
                .into_iter()
                .next()
            && seen_paths.insert(canon_path.clone())
        {
            loaded.push((canon_path, content));
        }
    }
    if loaded.is_empty() {
        // Fallback for unittest/cargo test outputs that only print the test file path:
        // scan all explicitly read code files in history (strict uniqueness still applies).
        let items = match dialect {
            UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array),
            _ => req_json.get("messages").and_then(Value::as_array),
        };
        if let Some(arr) = items {
            let mut read_ids: Vec<(String, String)> = Vec::new();
            for item in arr {
                if let Some(tcs) = item.get("tool_calls").and_then(Value::as_array) {
                    for tc in tcs {
                        let name = tc
                            .pointer("/function/name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        if matches!(name.as_str(), "read_file" | "read" | "view_file" | "get_file" | "open_file")
                            && let Some(id) = tc.get("id").and_then(Value::as_str)
                            && let Some(raw) = tc.pointer("/function/arguments").and_then(Value::as_str)
                            && let Ok(v) = serde_json::from_str::<Value>(raw)
                            && let Some(p) = ["path", "file_path", "filename"]
                                .into_iter()
                                .find_map(|k| v.get(k).and_then(Value::as_str))
                            && is_safe_relative_source_path(p.strip_prefix("./").unwrap_or(p))
                        {
                            read_ids.push((id.to_string(), p.strip_prefix("./").unwrap_or(p).to_string()));
                        }
                    }
                }
            }
            for item in arr {
                if item.get("role").and_then(Value::as_str) == Some("tool")
                    && let Some(cid) = item.get("tool_call_id").and_then(Value::as_str)
                    && let Some((_, p)) = read_ids.iter().find(|(id, _)| id == cid)
                    && let Some(txt) = item.get("content").and_then(Value::as_str)
                    && seen_paths.insert(p.clone())
                {
                    loaded.push((p.clone(), txt.to_string()));
                }
            }
        }
    }
    if loaded.is_empty() {
        return None;
    }

    let file_refs: Vec<(&str, &str)> = loaded
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect();
    let model = extract_polyglot_model(&file_refs);
    let fail_refs: Vec<&str> = failure.failing_tests.iter().map(String::as_str).collect();
    let loc = localize_fault(&model, &fail_refs, last_diag);

    let mut candidates: Vec<(String, String, String)> = Vec::new();
    for fault in &loc.ranked {
        let Some((_, file_text)) = loaded.iter().find(|(p, _)| p == &fault.file) else {
            continue;
        };
        let lines: Vec<&str> = file_text.lines().collect();
        if fault.line == 0 || fault.line > lines.len() {
            continue;
        }
        let orig = lines[fault.line - 1];
        if let Some(fixed) = propose_boundary_line_fix(orig, failure.delta_needed)
            && file_text.matches(orig).count() == 1
        {
            candidates.push((fault.file.clone(), orig.to_string(), fixed));
        }
    }

    // Fallback: if fault localization ranked no boundary line directly, require a unique match
    // across the single loaded non-test source file.
    if candidates.is_empty() && loaded.len() == 1 {
        let (path, file_text) = &loaded[0];
        for line in file_text.lines() {
            if let Some(fixed) = propose_boundary_line_fix(line, failure.delta_needed)
                && file_text.matches(line).count() == 1
            {
                candidates.push((path.clone(), line.to_string(), fixed));
            }
        }
    }

    // Strict uniqueness: never guess when 0 or >1 boundary fixes match.
    if candidates.len() != 1 {
        return None;
    }
    let (path, old_string, new_string) = candidates.pop()?;
    let (_, file_text) = loaded.iter().find(|(p, _)| p == &path)?;
    let patched = file_text.replacen(&old_string, &new_string, 1);
    let lang = path.rsplit('.').next().unwrap_or("txt");
    if !verify_completion_syntax(&format!("```{lang}\n{patched}\n```")).ok {
        return None;
    }

    let mut args = serde_json::Map::new();
    args.insert(edit_tool.path_key, Value::String(path));
    args.insert(edit_tool.old_key, Value::String(old_string));
    args.insert(edit_tool.new_key, Value::String(new_string));
    Some(SynthesizedToolCall {
        tool_name: edit_tool.tool_name,
        call_id: "call_aess_bg_1".to_string(),
        arguments: Value::Object(args),
        family: "assertion_boundary_guard_synth",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_aex::SharedPoolCurator;

    #[test]
    fn rehydrate_compact_edit_expands_line_ranges_across_all_dialects() {
        let file = "pub fn add(a: i32, b: i32) -> i32 {\n    let sum = a - b;\n    sum\n}";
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
                { "role": "assistant", "tool_calls": [{ "id": "c1", "function": { "name": "read_file", "arguments": "{\"path\":\"src/math.rs\"}" } }] },
                { "role": "tool", "content": file }
            ]
        });

        let mut resp = json!({
            "choices": [{
                "message": {
                    "tool_calls": [{
                        "id": "c2",
                        "type": "function",
                        "function": {
                            "name": "edit_file",
                            "arguments": "{\"path\":\"src/math.rs\",\"old_string\":\"@L2\",\"new_string\":\"    let sum = a + b;\"}"
                        }
                    }]
                }
            }]
        });
        assert_eq!(
            rehydrate_compact_edit_tool_calls(&req, &mut resp, UsageDialect::OpenAi),
            1
        );
        let args: Value = serde_json::from_str(
            resp["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(args["old_string"], "    let sum = a - b;");

        // Reject ambiguous / out-of-bounds ranges.
        assert_eq!(parse_line_range_token("@L0"), None);
        assert_eq!(parse_line_range_token("@L5-L2"), None);
        assert_eq!(parse_line_range_token("@L1-L250"), None);
        assert_eq!(parse_line_range_token("plain text"), None);
    }

    #[test]
    fn speculative_parallel_read_batching_appends_up_to_two_unread_siblings() {
        let req = json!({
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r0", "function": { "name": "read_file", "arguments": "{\"path\":\"src/already.rs\"}" } }] },
                { "role": "tool", "content": "line 1\nline 2" },
                { "role": "tool", "content": "error[E0308]: mismatch\n --> src/a.rs:10:5\n --> src/b.rs:20:5\n --> src/c.rs:30:5\n --> src/already.rs:1:1\n --> ../escape.rs:1:1" }
            ]
        });
        let mut resp = json!({
            "choices": [{
                "message": {
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": { "name": "read_file", "arguments": "{\"path\":\"src/a.rs\"}" }
                    }]
                }
            }]
        });
        let added = maybe_batch_parallel_reads(&req, &mut resp, UsageDialect::OpenAi);
        assert_eq!(added, 2);
        let tcs = resp["choices"][0]["message"]["tool_calls"].as_array().unwrap();
        assert_eq!(tcs.len(), 3);
        assert!(tcs[1]["function"]["arguments"].as_str().unwrap().contains("src/b.rs"));
        assert!(tcs[2]["function"]["arguments"].as_str().unwrap().contains("src/c.rs"));
    }

    #[test]
    fn assistant_tool_narration_distill_is_forward_only_and_prefix_safe() {
        let verbose = "Let me carefully examine this module and inspect every single detail of the implementation before making a minimal targeted edit to resolve the issue properly. ".repeat(3);
        let mut t1 = vec![json!({
            "role": "assistant",
            "content": verbose.clone(),
            "tool_calls": [{ "id": "1", "function": { "name": "read_file", "arguments": "{}" } }]
        })];
        let saved1 = distill_assistant_tool_narration(&mut t1, UsageDialect::OpenAi);
        assert!(saved1 > 200);
        let mut t2 = vec![
            json!({
                "role": "assistant",
                "content": verbose,
                "tool_calls": [{ "id": "1", "function": { "name": "read_file", "arguments": "{}" } }]
            }),
            json!({ "role": "tool", "content": "ok" }),
        ];
        distill_assistant_tool_narration(&mut t2, UsageDialect::OpenAi);
        assert_eq!(t1[0], t2[0], "prefix must stay byte-identical");
    }

    #[test]
    fn public_analytic_scope_grounding_is_readonly_and_serves_direct_and_block() {
        let tmp = std::env::temp_dir().join(format!(
            "agd-public-scope-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let mut curator = SharedPoolCurator::open_local(&tmp).unwrap();
        curator
            .publish(
                "stdlib",
                "stdlib/answer/what_is_zdr",
                Prop::Text,
                b"Zero Data Retention keeps payloads in volatile RAM only.",
            )
            .unwrap();
        curator
            .publish(
                "stdlib",
                "stdlib/rust/e0308",
                Prop::Text,
                b"Check borrowed vs owned String/&str conversions.",
            )
            .unwrap();
        drop(curator);

        let pool = SharedPool::open_local(&tmp).unwrap();
        let req_direct = json!({
            "messages": [{ "role": "user", "content": "What is ZDR?" }]
        });
        assert_eq!(
            try_public_analytic_scope_grounding(&req_direct, &pool, UsageDialect::OpenAi),
            Some(PublicScopeHit::DirectAnswer(
                "Zero Data Retention keeps payloads in volatile RAM only.".to_string()
            ))
        );

        let req_block = json!({
            "tools": [{ "type": "function", "function": { "name": "bash" } }],
            "messages": [
                { "role": "user", "content": "Fix error E0308 in lib.rs" }
            ]
        });
        match try_public_analytic_scope_grounding(&req_block, &pool, UsageDialect::OpenAi) {
            Some(PublicScopeHit::GroundBlock(b)) => {
                assert!(b.contains("<public_ground>"));
                assert!(b.contains("stdlib/rust/e0308"));
            }
            other => panic!("expected GroundBlock, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn assertion_guard_synthesizes_unambiguous_off_by_one_edit() {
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
                { "role": "assistant", "tool_calls": [{ "id": "c1", "function": { "name": "read_file", "arguments": "{\"path\":\"src/bound.py\"}" } }] },
                { "role": "tool", "content": "def count_items(n):\n    total = 0\n    i = 0\n    while i < n:\n        total = total + 1\n        i = i + 1\n    return total\n" },
                { "role": "assistant", "tool_calls": [{ "id": "c2", "function": { "name": "bash", "arguments": "{\"cmd\":\"pytest\"}" } }] },
                { "role": "tool", "content": "FAILED src/bound.py::test_count_items\nE       assert 4 == 5" }
            ]
        });
        let call = try_assertion_guard_tool_call_intercept(&req, UsageDialect::OpenAi);
        // Either succeeds cleanly on the `<` → `<=` guard or refuses if ambiguous (`+ 1` on `total`? no, delta is +1 so only `<` matches!).
        let tc = call.expect("should synthesize unique off-by-one <= fix");
        assert_eq!(tc.family, "assertion_boundary_guard_synth");
        assert_eq!(tc.arguments["old_string"], "    while i < n:");
        assert_eq!(tc.arguments["new_string"], "    while i <= n:");
    }

    #[test]
    fn rehydrate_multiline_range_passes_tool_call_verification() {
        let mut lines: Vec<String> = (1..=14).map(|i| format!("let v{i} = {i};")).collect();
        lines.insert(0, "pub fn calc() -> i32 {".to_string());
        lines.push("v10 + v11 + v12".to_string());
        lines.push("}".to_string());
        let file = lines.join("\n");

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
                { "role": "assistant", "tool_calls": [{ "id": "r1", "function": { "name": "read_file", "arguments": "{\"path\":\"src/calc.rs\"}" } }] },
                { "role": "tool", "content": file }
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
                            "arguments": "{\"path\":\"src/calc.rs\",\"old_string\":\"@L10-L12\",\"new_string\":\"let v9 = 90;\\nlet v10 = 100;\\nlet v11 = 110;\"}"
                        }
                    }]
                }
            }]
        });

        // Before re-hydration, "@L10-L12" (len == 8) fails corpus verification.
        let mut unhydrated = resp.clone();
        let (_, valid_before) = crate::proxy_accel::repair_nonstream_tool_calls(
            &req,
            &mut unhydrated,
            UsageDialect::OpenAi,
        );
        assert!(!valid_before);

        // Re-hydrating before verification makes the tool call pass with all_valid == true.
        assert_eq!(
            rehydrate_compact_edit_tool_calls(&req, &mut resp, UsageDialect::OpenAi),
            1
        );
        let (_, valid_after) = crate::proxy_accel::repair_nonstream_tool_calls(
            &req,
            &mut resp,
            UsageDialect::OpenAi,
        );
        assert!(valid_after);
    }
}
