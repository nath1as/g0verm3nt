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

/// Minimum file line count required before emitting `<n>|` line-number prefixes (default).
pub const MIN_PIPE_NUMBER_LINES: usize = 50;

/// Model-aware `<n>|` line-number threshold:
/// - `Ergo`: `60` lines (avoids line-range miscounts / output bloat on small files)
/// - All other models (Kimi, DeepSeek, etc.): `50` lines (`MIN_PIPE_NUMBER_LINES`) so small
///   multi-file suites (16–38 lines) stay uniformly unnumbered without mixed conventions.
pub fn adaptive_pipe_line_threshold(model: &str) -> usize {
    if model.to_ascii_lowercase().contains("ergo") {
        60
    } else {
        MIN_PIPE_NUMBER_LINES
    }
}

/// Opt-in system directive injected when the client sends `X-Agd-Compact-Out: true` and an edit tool exists.
pub const COMPACT_OUT_DIRECTIVE: &str = "\nCompact edit mode: large read_file outputs are prefixed with `<n>|` (do NOT include `<n>|` in new_string). For `<n>|`-numbered files, set edit_file old_string to \"@L<start>-L<end>\" (or \"@L<n>\", 1-based inclusive); or \"@REPLACE_ALL:<text>\" for multi-site renames; for unnumbered files, pass verbatim old_string.";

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

fn is_code_ext_pipe(path: &str) -> bool {
    const EXTS: &[&str] = &[
        ".rs", ".py", ".ts", ".tsx", ".js", ".jsx", ".go", ".java", ".c", ".h", ".cc", ".cpp",
        ".hpp",
    ];
    EXTS.iter().any(|ext| path.ends_with(ext))
}

fn should_skip_pipe_numbering(text: &str, min_lines: usize) -> bool {
    text.is_empty()
        || text.lines().count() < min_lines
        || text.starts_with("1|")
        || text.starts_with("1: ")
        || text.contains("[unchanged:")
        || text.contains("[delta vs")
        || text.contains("[omitted L")
        || text.contains("[omitted unrelated")
}

fn prefix_pipe_line_numbers(text: &str) -> String {
    let trailing_nl = text.ends_with('\n');
    let mut out = String::with_capacity(text.len() + text.lines().count() * 4);
    for (idx, line) in text.lines().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&(idx + 1).to_string());
        out.push('|');
        out.push_str(line);
    }
    if trailing_nl {
        out.push('\n');
    }
    out
}

/// Forward-only 1-based `<n>|` line numbering on code `read_file` tool outputs using the default
/// [`MIN_PIPE_NUMBER_LINES`] threshold. Strictly KV-prefix invariant.
pub fn number_read_file_tool_outputs(req_json: &mut Value, dialect: UsageDialect) -> usize {
    number_read_file_tool_outputs_min_lines(req_json, dialect, MIN_PIPE_NUMBER_LINES)
}

/// Forward-only 1-based `<n>|` line numbering on code `read_file` tool outputs with an explicit
/// minimum line threshold `min_lines`. Strictly KV-prefix invariant.
pub fn number_read_file_tool_outputs_min_lines(
    req_json: &mut Value,
    dialect: UsageDialect,
    min_lines: usize,
) -> usize {
    let mut id_to_path: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    let extract_path = |v: &Value| {
        ["path", "file_path", "filename"]
            .into_iter()
            .find_map(|k| v.get(k).and_then(Value::as_str))
            .map(str::to_string)
    };
    if let Some(items) = match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array),
        _ => req_json.get("messages").and_then(Value::as_array),
    } {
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
                        && let Some(p) = extract_path(&v)
                        && is_code_ext_pipe(&p)
                    {
                        id_to_path.insert(id.to_string(), p);
                    }
                }
            }
            if let Some(blocks) = item.get("content").and_then(Value::as_array) {
                for b in blocks {
                    if b.get("type").and_then(Value::as_str) == Some("tool_use")
                        && is_read_tool_name(b.get("name").and_then(Value::as_str).unwrap_or(""))
                        && let Some(id) = b.get("id").and_then(Value::as_str)
                        && let Some(p) = b.get("input").and_then(extract_path)
                        && is_code_ext_pipe(&p)
                    {
                        id_to_path.insert(id.to_string(), p);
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
                && let Some(p) = extract_path(&v)
                && is_code_ext_pipe(&p)
            {
                id_to_path.insert(id.to_string(), p);
            }
        }
    }
    if id_to_path.is_empty() {
        return 0;
    }

    let Some(items) = (match dialect {
        UsageDialect::OpenAiResponses => req_json.get_mut("input").and_then(Value::as_array_mut),
        _ => req_json.get_mut("messages").and_then(Value::as_array_mut),
    }) else {
        return 0;
    };
    let mut numbered = 0usize;
    for item in items.iter_mut() {
        match dialect {
            UsageDialect::OpenAi => {
                if item.get("role").and_then(Value::as_str) == Some("tool")
                    && let Some(id) = item.get("tool_call_id").and_then(Value::as_str)
                    && id_to_path.contains_key(id)
                    && let Some(Value::String(s)) = item.get_mut("content")
                    && !should_skip_pipe_numbering(s, min_lines)
                    && !s.trim_start().starts_with("error:")
                {
                    *s = prefix_pipe_line_numbers(s);
                    numbered += 1;
                }
            }
            UsageDialect::Anthropic => {
                if let Some(Value::Array(blocks)) = item.get_mut("content") {
                    for b in blocks.iter_mut() {
                        if b.get("type").and_then(Value::as_str) == Some("tool_result")
                            && let Some(id) = b.get("tool_use_id").and_then(Value::as_str)
                            && id_to_path.contains_key(id)
                            && let Some(Value::String(s)) = b.get_mut("content")
                            && !should_skip_pipe_numbering(s, min_lines)
                            && !s.trim_start().starts_with("error:")
                        {
                            *s = prefix_pipe_line_numbers(s);
                            numbered += 1;
                        }
                    }
                }
            }
            UsageDialect::OpenAiResponses => {
                if item.get("type").and_then(Value::as_str) == Some("function_call_output")
                    && let Some(id) = item.get("call_id").and_then(Value::as_str)
                    && id_to_path.contains_key(id)
                    && let Some(Value::String(s)) = item.get_mut("output")
                    && !should_skip_pipe_numbering(s, min_lines)
                    && !s.trim_start().starts_with("error:")
                {
                    *s = prefix_pipe_line_numbers(s);
                    numbered += 1;
                }
            }
        }
    }
    numbered
}

/// If `s` has >= 1 non-empty line and EVERY non-empty line starts with `<ascii_digits>|`,
/// strip those prefixes and return `Some(stripped)`.
pub fn strip_line_pipe_prefixes(s: &str) -> Option<String> {
    let mut non_empty = 0usize;
    let mut out = Vec::new();
    for line in s.lines() {
        if line.is_empty() {
            out.push("");
            continue;
        }
        let digit_len = line.bytes().take_while(u8::is_ascii_digit).count();
        if digit_len == 0 || line.as_bytes().get(digit_len) != Some(&b'|') {
            return None;
        }
        non_empty += 1;
        out.push(&line[digit_len + 1..]);
    }
    if non_empty == 0 {
        return None;
    }
    let mut joined = out.join("\n");
    if s.ends_with('\n') {
        joined.push('\n');
    }
    Some(joined)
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
    let Some(old_val) = args_obj.get(old_key).and_then(Value::as_str).map(str::to_string) else {
        return false;
    };
    let new_key = ["new_string", "new_str", "new_text", "replacement"]
        .into_iter()
        .find(|k| args_obj.contains_key(*k));
    let raw_new_val = new_key
        .and_then(|k| args_obj.get(k))
        .and_then(Value::as_str)
        .map(str::to_string);
    let cleaned_new_val = raw_new_val
        .as_deref()
        .and_then(strip_line_pipe_prefixes)
        .or_else(|| raw_new_val.clone());

    let lang = path.rsplit('.').next().unwrap_or("txt");
    if let Some((start, end)) = parse_line_range_token(&old_val) {
        for file_text in find_all_file_contents_in_history_with_last(req_json, dialect, &path, true) {
            let lines: Vec<&str> = file_text.lines().collect();
            if end > lines.len() {
                continue;
            }
            let base_slice = lines[start - 1..end].join("\n");
            if base_slice.is_empty() {
                continue;
            }
            let (final_old, exp_start, exp_end) = if file_text.matches(base_slice.as_str()).count() == 1 {
                (base_slice, start, end)
            } else {
                // Context auto-expansion (±1..=3 lines) to disambiguate duplicate slices.
                let mut found = None;
                for ctx in 1..=3usize {
                    let es = start.saturating_sub(ctx).max(1);
                    let ee = (end + ctx).min(lines.len());
                    let cand = lines[es - 1..ee].join("\n");
                    if !cand.is_empty() && file_text.matches(cand.as_str()).count() == 1 {
                        found = Some((cand, es, ee));
                        break;
                    }
                }
                match found {
                    Some(v) => v,
                    None => continue,
                }
            };
            let final_new = cleaned_new_val.as_deref().map(|nv| {
                if exp_start == start && exp_end == end {
                    nv.to_string()
                } else {
                    let mut parts: Vec<String> = Vec::new();
                    for l in &lines[exp_start - 1..start - 1] {
                        parts.push((*l).to_string());
                    }
                    parts.push(nv.to_string());
                    for l in &lines[end..exp_end] {
                        parts.push((*l).to_string());
                    }
                    parts.join("\n")
                }
            });
            if let Some(ref replacement) = final_new {
                let patched = file_text.replacen(&final_old, replacement, 1);
                if matches!(
                    lang,
                    "rs" | "py" | "ts" | "tsx" | "js" | "jsx" | "go" | "java" | "c" | "h" | "cpp"
                ) && !verify_completion_syntax(&format!("```{lang}\n{patched}\n```")).ok
                {
                    continue;
                }
            }
            args_obj.insert(old_key.to_string(), Value::String(final_old));
            if let (Some(nk), Some(fnv)) = (new_key, final_new)
                && raw_new_val.as_deref() != Some(fnv.as_str())
            {
                args_obj.insert(nk.to_string(), Value::String(fnv));
            }
            return true;
        }
        return false;
    }

    // Case C: Multi-site DSL (`@REPLACE_ALL:<needle>` or `@REWRITE`).
    if let Some(needle) = old_val.strip_prefix("@REPLACE_ALL:")
        && !needle.is_empty()
        && let Some(ref replacement) = raw_new_val
        && let Some(nk) = new_key
    {
        for file_text in find_all_file_contents_in_history_with_last(req_json, dialect, &path, true) {
            if !file_text.contains(needle) {
                continue;
            }
            let patched = file_text.replace(needle, replacement);
            if patched == file_text {
                continue;
            }
            if matches!(
                lang,
                "rs" | "py" | "ts" | "tsx" | "js" | "jsx" | "go" | "java" | "c" | "h" | "cpp"
            ) && !verify_completion_syntax(&format!("```{lang}\n{patched}\n```")).ok
            {
                continue;
            }
            if let Some((old_span, new_span)) = minimal_changed_line_span(&file_text, &patched) {
                args_obj.insert(old_key.to_string(), Value::String(old_span));
                args_obj.insert(nk.to_string(), Value::String(new_span));
                return true;
            }
        }
        return false;
    }
    if old_val == "@REWRITE"
        && let Some(ref rules_raw) = raw_new_val
        && let Some(nk) = new_key
    {
        let rules: Vec<(&str, &str)> = rules_raw
            .lines()
            .filter_map(|l| {
                let (lhs, rhs) = l.split_once(" => ")?;
                if lhs.is_empty() {
                    None
                } else {
                    Some((lhs, rhs))
                }
            })
            .collect();
        if rules.is_empty() {
            return false;
        }
        for file_text in find_all_file_contents_in_history_with_last(req_json, dialect, &path, true) {
            let mut patched = file_text.clone();
            let mut changed = false;
            for &(lhs, rhs) in &rules {
                if patched.contains(lhs) {
                    patched = patched.replace(lhs, rhs);
                    changed = true;
                }
            }
            if !changed || patched == file_text {
                continue;
            }
            if matches!(
                lang,
                "rs" | "py" | "ts" | "tsx" | "js" | "jsx" | "go" | "java" | "c" | "h" | "cpp"
            ) && !verify_completion_syntax(&format!("```{lang}\n{patched}\n```")).ok
            {
                continue;
            }
            if let Some((old_span, new_span)) = minimal_changed_line_span(&file_text, &patched) {
                args_obj.insert(old_key.to_string(), Value::String(old_span));
                args_obj.insert(nk.to_string(), Value::String(new_span));
                return true;
            }
        }
        return false;
    }

    // Case D: Multi-hunk pointer DSL (`@BATCH_EDIT` with `===`-separated `@L<start>-L<end>` hunks).
    if old_val == "@BATCH_EDIT"
        && let Some(ref hunks_raw) = raw_new_val
        && let Some(nk) = new_key
    {
        let mut hunks: Vec<(usize, usize, String)> = Vec::new();
        for raw_block in hunks_raw.split("\n===\n") {
            let block = raw_block.trim_start_matches("===\n").trim_end_matches("\n===");
            let Some((hdr, body)) = block.split_once('\n') else {
                return false;
            };
            let Some((s, e)) = parse_line_range_token(hdr.trim()) else {
                return false;
            };
            hunks.push((s, e, body.to_string()));
        }
        if hunks.is_empty() {
            return false;
        }
        hunks.sort_by_key(|a| std::cmp::Reverse(a.0));
        // Reject overlapping ranges.
        for w in hunks.windows(2) {
            if w[1].1 >= w[0].0 {
                return false;
            }
        }
        for file_text in find_all_file_contents_in_history_with_last(req_json, dialect, &path, true) {
            let orig_lines: Vec<&str> = file_text.lines().collect();
            if hunks.iter().any(|(_, e, _)| *e > orig_lines.len()) {
                continue;
            }
            let min_l = hunks.iter().map(|(s, _, _)| *s).min().unwrap_or(1);
            let max_l = hunks.iter().map(|(_, e, _)| *e).max().unwrap_or(min_l);
            let mut new_lines: Vec<String> = orig_lines.iter().map(|s| (*s).to_string()).collect();
            for (s, e, body) in &hunks {
                let repl: Vec<String> = body.lines().map(str::to_string).collect();
                new_lines.splice((s - 1)..*e, repl);
            }
            let patched = new_lines.join("\n");
            if patched == file_text {
                continue;
            }
            if matches!(
                lang,
                "rs" | "py" | "ts" | "tsx" | "js" | "jsx" | "go" | "java" | "c" | "h" | "cpp"
            ) && !verify_completion_syntax(&format!("```{lang}\n{patched}\n```")).ok
            {
                continue;
            }
            let orig_span = orig_lines[(min_l - 1)..max_l].join("\n");
            if orig_span.is_empty() || file_text.matches(orig_span.as_str()).count() != 1 {
                continue;
            }
            if let Some((old_span, new_span)) = minimal_changed_line_span(&file_text, &patched) {
                args_obj.insert(old_key.to_string(), Value::String(old_span));
                args_obj.insert(nk.to_string(), Value::String(new_span));
                return true;
            }
        }
        return false;
    }

    // Case B: Model quoted verbatim lines that still carry `<n>|` prefixes.
    if let Some(clean_old) = strip_line_pipe_prefixes(&old_val) {
        for file_text in find_all_file_contents_in_history_with_last(req_json, dialect, &path, true) {
            if !file_text.contains(old_val.as_str()) && file_text.contains(clean_old.as_str()) {
                args_obj.insert(old_key.to_string(), Value::String(clean_old));
                if let (Some(nk), Some(ref rv)) = (new_key, raw_new_val)
                    && let Some(clean_new) = strip_line_pipe_prefixes(rv)
                {
                    args_obj.insert(nk.to_string(), Value::String(clean_new));
                }
                return true;
            }
        }
    }
    false
}

fn minimal_changed_line_span(orig: &str, patched: &str) -> Option<(String, String)> {
    let ol: Vec<&str> = orig.lines().collect();
    let nl: Vec<&str> = patched.lines().collect();
    let mut pref = 0usize;
    while pref < ol.len() && pref < nl.len() && ol[pref] == nl[pref] {
        pref += 1;
    }
    let mut suff = 0usize;
    while suff < ol.len().saturating_sub(pref)
        && suff < nl.len().saturating_sub(pref)
        && ol[ol.len() - 1 - suff] == nl[nl.len() - 1 - suff]
    {
        suff += 1;
    }
    let o_end = ol.len().saturating_sub(suff);
    let n_end = nl.len().saturating_sub(suff);
    if pref >= o_end && pref >= n_end {
        return None;
    }
    let old_span = ol[pref..o_end].join("\n");
    let new_span = nl[pref..n_end].join("\n");
    if old_span.is_empty() || orig.matches(&old_span).count() != 1 {
        return None;
    }
    Some((old_span, new_span))
}

/// Breakthrough #1: expand `@L<start>-L<end>` / `@L<n>` / `@REPLACE_ALL:` / `@REWRITE`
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
        let cleaned = cleaned.split_once("::").map_or(cleaned, |(p, _)| p);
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
pub fn compact_completed_edit_tool_call_args(
    messages: &mut [Value],
    dialect: UsageDialect,
) -> usize {
    let is_ok_result = |is_err_flag: bool, text: &str| -> bool {
        if is_err_flag {
            return false;
        }
        let low = text.trim().to_ascii_lowercase();
        !low.starts_with("error")
            && !low.contains("old_string not found")
            && !low.contains("not found")
            && !low.contains("matched ")
            && !low.contains("edit failed")
            && !low.contains("traceback")
            && !low.contains("exception")
    };

    let mut succeeded_ids: HashSet<String> = HashSet::new();
    for msg in messages.iter() {
        match dialect {
            UsageDialect::OpenAi => {
                if msg.get("role").and_then(Value::as_str) == Some("tool")
                    && let Some(id) = msg.get("tool_call_id").and_then(Value::as_str)
                {
                    let txt = msg.get("content").and_then(Value::as_str).unwrap_or("");
                    if is_ok_result(false, txt) {
                        succeeded_ids.insert(id.to_string());
                    }
                }
            }
            UsageDialect::Anthropic => {
                if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                    for b in blocks {
                        if b.get("type").and_then(Value::as_str) == Some("tool_result")
                            && let Some(id) = b.get("tool_use_id").and_then(Value::as_str)
                        {
                            let err_flag = b.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                            let txt = b.get("content").and_then(Value::as_str).unwrap_or("");
                            if is_ok_result(err_flag, txt) {
                                succeeded_ids.insert(id.to_string());
                            }
                        }
                    }
                }
            }
            UsageDialect::OpenAiResponses => {
                if msg.get("type").and_then(Value::as_str) == Some("function_call_output")
                    && let Some(id) = msg.get("call_id").and_then(Value::as_str)
                {
                    let txt = msg.get("output").and_then(Value::as_str).unwrap_or("");
                    if is_ok_result(false, txt) {
                        succeeded_ids.insert(id.to_string());
                    }
                }
            }
        }
    }
    if succeeded_ids.is_empty() {
        return 0;
    }

    let is_edit_name = |n: &str| {
        matches!(
            n.to_ascii_lowercase().as_str(),
            "edit_file" | "write_file" | "str_replace" | "replace" | "patch" | "apply_patch"
        )
    };
    let compact_args_obj = |obj: &mut serde_json::Map<String, Value>| -> usize {
        let mut saved = 0usize;
        let old_k = ["old_string", "old_str", "old_text"]
            .into_iter()
            .find(|k| obj.contains_key(*k));
        let new_k = ["new_string", "new_str", "new_text"]
            .into_iter()
            .find(|k| obj.contains_key(*k));
        if let (Some(ok), Some(nk)) = (old_k, new_k)
            && let (Some(ov), Some(nv)) = (
                obj.get(ok).and_then(Value::as_str),
                obj.get(nk).and_then(Value::as_str),
            )
            && ov.len() + nv.len() > 800
            && !ov.starts_with("[applied:")
        {
            let o_lines = ov.lines().count();
            let n_lines = nv.lines().count();
            let o_stub = format!("[applied: {o_lines} lines]");
            let n_stub = format!("[applied: {n_lines} lines]");
            saved = saved.saturating_add((ov.len() + nv.len()).saturating_sub(o_stub.len() + n_stub.len()));
            obj.insert(ok.to_string(), Value::String(o_stub));
            obj.insert(nk.to_string(), Value::String(n_stub));
        }
        if let Some(cv) = obj.get("content").and_then(Value::as_str)
            && cv.len() > 800
            && !cv.starts_with("[wrote:")
        {
            let c_lines = cv.lines().count();
            let stub = format!("[wrote: {c_lines} lines, {} bytes]", cv.len());
            saved = saved.saturating_add(cv.len().saturating_sub(stub.len()));
            obj.insert("content".to_string(), Value::String(stub));
        }
        saved
    };

    let mut total_saved = 0usize;
    for msg in messages.iter_mut() {
        match dialect {
            UsageDialect::OpenAi => {
                if msg.get("role").and_then(Value::as_str) != Some("assistant") {
                    continue;
                }
                if let Some(tcs) = msg.get_mut("tool_calls").and_then(Value::as_array_mut) {
                    for tc in tcs {
                        let id = tc.get("id").and_then(Value::as_str).unwrap_or("");
                        if !succeeded_ids.contains(id) {
                            continue;
                        }
                        let name = tc
                            .pointer("/function/name")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if !is_edit_name(name) {
                            continue;
                        }
                        if let Some(Value::String(raw_args)) = tc.pointer_mut("/function/arguments")
                            && let Ok(mut parsed) = serde_json::from_str::<Value>(raw_args)
                            && let Some(obj) = parsed.as_object_mut()
                        {
                            let delta = compact_args_obj(obj);
                            if delta > 0
                                && let Ok(ser) = serde_json::to_string(&parsed)
                            {
                                *raw_args = ser;
                                total_saved = total_saved.saturating_add(delta);
                            }
                        }
                    }
                }
            }
            UsageDialect::Anthropic => {
                if msg.get("role").and_then(Value::as_str) != Some("assistant") {
                    continue;
                }
                if let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) {
                    for b in blocks {
                        if b.get("type").and_then(Value::as_str) != Some("tool_use") {
                            continue;
                        }
                        let id = b.get("id").and_then(Value::as_str).unwrap_or("");
                        if !succeeded_ids.contains(id) {
                            continue;
                        }
                        let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                        if !is_edit_name(name) {
                            continue;
                        }
                        if let Some(obj) = b.get_mut("input").and_then(Value::as_object_mut) {
                            total_saved = total_saved.saturating_add(compact_args_obj(obj));
                        }
                    }
                }
            }
            UsageDialect::OpenAiResponses => {
                if msg.get("type").and_then(Value::as_str) != Some("function_call") {
                    continue;
                }
                let id = msg.get("call_id").and_then(Value::as_str).unwrap_or("");
                if !succeeded_ids.contains(id) {
                    continue;
                }
                let name = msg.get("name").and_then(Value::as_str).unwrap_or("");
                if !is_edit_name(name) {
                    continue;
                }
                if let Some(Value::String(raw_args)) = msg.get_mut("arguments")
                    && let Ok(mut parsed) = serde_json::from_str::<Value>(raw_args)
                    && let Some(obj) = parsed.as_object_mut()
                {
                    let delta = compact_args_obj(obj);
                    if delta > 0
                        && let Ok(ser) = serde_json::to_string(&parsed)
                    {
                        *raw_args = ser;
                        total_saved = total_saved.saturating_add(delta);
                    }
                }
            }
        }
    }
    total_saved
}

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

fn has_boolean_mismatch_failure(diag: &str) -> bool {
    let dl = diag.to_ascii_lowercase();
    (dl.contains("allowed=false") && dl.contains("expected allowed=true"))
        || (dl.contains("allowed=true") && dl.contains("expected allowed=false"))
        || (dl.contains("expected true") && dl.contains("got false"))
        || (dl.contains("expected false") && dl.contains("got true"))
        || dl.contains("false != true")
        || dl.contains("true != false")
        || (dl.contains("left: false") && dl.contains("right: true"))
        || (dl.contains("left: true") && dl.contains("right: false"))
}

fn parse_simple_inequality(text: &str) -> Option<(String, &'static str, String)> {
    // Check 2-char operators before 1-char operators.
    for op in [">=", "<=", ">", "<"] {
        if let Some((lhs_raw, rhs_raw)) = text.split_once(op) {
            let lhs = lhs_raw
                .rsplit([':', ',', ';', '(', ' ', '\t'])
                .take(3)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join(" ");
            // Take the contiguous expression immediately adjacent to `op` cleanly.
            let lhs_trim = lhs_raw.trim_end();
            let lhs_expr = lhs_trim
                .rsplit([':', ';', ',', '(', '[', '"', '\''])
                .next()
                .unwrap_or("")
                .trim();
            let lhs_clean = lhs_expr
                .split_whitespace()
                .rev()
                .take_while(|t| !matches!(*t, "if" | "with" | "when" | "where" | "that" | "and" | "or" | "for" | "is" | "a" | "an"))
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join(" ");
            let rhs_trim = rhs_raw.trim_start();
            let rhs_clean = rhs_trim
                .split([' ', '\t', ',', ';', ':', ')', ']', '"', '\'', '.'])
                .next()
                .unwrap_or("")
                .trim();
            let _ = lhs;
            if !lhs_clean.is_empty()
                && !rhs_clean.is_empty()
                && lhs_clean.len() <= 32
                && rhs_clean.len() <= 24
                && rhs_clean
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            {
                return Some((lhs_clean, op, rhs_clean.to_string()));
            }
        }
    }
    None
}

fn exact_complement_and_wrong_strictness(spec_op: &str) -> (&'static str, &'static str) {
    match spec_op {
        ">=" => ("<", "<="),
        "<=" => (">", ">="),
        ">" => ("<=", "<"),
        "<" => (">=", ">"),
        _ => ("", ""),
    }
}

fn is_test_source_path(path: &str) -> bool {
    let pl = path.to_ascii_lowercase();
    let base = pl.rsplit('/').next().unwrap_or(&pl);
    pl.starts_with("tests/")
        || pl.contains("/tests/")
        || base.starts_with("test_")
        || base.ends_with("_test.py")
        || base.ends_with("_test.rs")
        || base.ends_with("_test.go")
}

fn try_boolean_boundary_contradiction_fix(
    loaded: &[(String, String)],
    last_diag: &str,
) -> Option<(String, String, String)> {
    if !has_boolean_mismatch_failure(last_diag) {
        return None;
    }
    const EXCLUSION_CUES: &[&str] = &[
        "expired",
        "dropped",
        "excluded",
        "rejected",
        "outside",
        "half-open",
        "strictly",
    ];
    let mut candidates: Vec<(String, String, String)> = Vec::new();
    for (path, file_text) in loaded {
        if is_test_source_path(path) {
            continue;
        }
        let lines: Vec<&str> = file_text.lines().collect();
        let mut specs: Vec<(String, &'static str, String)> = Vec::new();
        let mut in_docstring = false;
        let mut code_lines: Vec<String> = Vec::new();

        for (idx, raw) in lines.iter().enumerate() {
            let trimmed = raw.trim();
            let toggle_dq = trimmed.matches("\"\"\"").count();
            let toggle_sq = trimmed.matches("'''").count();
            let is_doc_or_comment = in_docstring
                || toggle_dq > 0
                || toggle_sq > 0
                || trimmed.starts_with('#')
                || trimmed.starts_with("//")
                || trimmed.starts_with("/*")
                || trimmed.starts_with('*');
            if is_doc_or_comment {
                let mut window_l = trimmed.to_ascii_lowercase();
                if idx > 0 {
                    window_l.push(' ');
                    window_l.push_str(&lines[idx - 1].to_ascii_lowercase());
                }
                if idx + 1 < lines.len() {
                    window_l.push(' ');
                    window_l.push_str(&lines[idx + 1].to_ascii_lowercase());
                }
                if EXCLUSION_CUES.iter().any(|c| window_l.contains(c))
                    && let Some(sp) = parse_simple_inequality(trimmed)
                {
                    specs.push(sp);
                }
            } else {
                code_lines.push((*raw).to_string());
            }
            if toggle_dq % 2 == 1 || toggle_sq % 2 == 1 {
                in_docstring = !in_docstring;
            }
        }

        for (lhs, spec_op, rhs) in specs {
            let (complement_op, wrong_op) = exact_complement_and_wrong_strictness(spec_op);
            if complement_op.is_empty() {
                continue;
            }
            let wrong_expr = format!("{lhs} {wrong_op} {rhs}");
            let fixed_expr = format!("{lhs} {complement_op} {rhs}");
            for cl in &code_lines {
                if cl.contains(&wrong_expr) && file_text.matches(cl.as_str()).count() == 1 {
                    let fixed_line = cl.replacen(&wrong_expr, &fixed_expr, 1);
                    let entry = (path.clone(), cl.clone(), fixed_line);
                    if !candidates.contains(&entry) {
                        candidates.push(entry);
                    }
                }
            }
        }
    }
    if candidates.len() != 1 {
        return None;
    }
    let (path, old_s, new_s) = candidates.pop()?;
    let (_, file_text) = loaded.iter().find(|(p, _)| p == &path)?;
    let patched = file_text.replacen(&old_s, &new_s, 1);
    let lang = path.rsplit('.').next().unwrap_or("txt");
    if !verify_completion_syntax(&format!("```{lang}\n{patched}\n```")).ok {
        return None;
    }
    Some((path, old_s, new_s))
}

fn trailing_tool_outputs_and_edit_state(
    req_json: &Value,
    dialect: UsageDialect,
) -> (Vec<String>, bool) {
    let Some(items) = (match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array),
        _ => req_json.get("messages").and_then(Value::as_array),
    }) else {
        return (Vec::new(), false);
    };

    let mut edit_ids = HashSet::new();
    let mut edit_succeeded = false;
    let is_edit_name = |n: &str| {
        matches!(
            n.to_ascii_lowercase().as_str(),
            "edit_file" | "write_file" | "apply_patch" | "str_replace_editor" | "edit" | "write"
        )
    };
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

        let pairs: Vec<(Option<&str>, Option<&str>)> = match dialect {
            UsageDialect::OpenAi if item.get("role").and_then(Value::as_str) == Some("tool") => {
                vec![(
                    item.get("tool_call_id").and_then(Value::as_str),
                    item.get("content").and_then(Value::as_str),
                )]
            }
            UsageDialect::Anthropic => item
                .get("content")
                .and_then(Value::as_array)
                .map(|bs| {
                    bs.iter()
                        .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                        .map(|b| {
                            (
                                b.get("tool_use_id").and_then(Value::as_str),
                                b.get("content").and_then(Value::as_str),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default(),
            UsageDialect::OpenAiResponses
                if item.get("type").and_then(Value::as_str) == Some("function_call_output") =>
            {
                vec![(
                    item.get("call_id").and_then(Value::as_str),
                    item.get("output").and_then(Value::as_str),
                )]
            }
            _ => Vec::new(),
        };
        for (cid_opt, txt_opt) in pairs {
            if let (Some(cid), Some(txt)) = (cid_opt, txt_opt)
                && edit_ids.contains(cid)
            {
                let tl = txt.trim().to_ascii_lowercase();
                if !tl.starts_with("error") && !tl.starts_with("edit failed") {
                    edit_succeeded = true;
                }
            }
        }
    }

    // When no edit has succeeded yet, collect ALL pre-edit tool outputs in reverse chronological
    // order so Turn-0 `cargo test` / `unittest` failures remain visible after Turn-1 `read_file`
    // bootstrap batches.
    let mut trailing = Vec::new();
    if edit_succeeded {
        return (trailing, true);
    }
    for item in items.iter().rev() {
        match dialect {
            UsageDialect::OpenAi => {
                if item.get("role").and_then(Value::as_str) == Some("tool")
                    && let Some(s) = item.get("content").and_then(Value::as_str)
                {
                    trailing.push(s.to_string());
                }
            }
            UsageDialect::Anthropic => {
                if item.get("role").and_then(Value::as_str) == Some("user")
                    && let Some(blocks) = item.get("content").and_then(Value::as_array)
                {
                    for b in blocks.iter().rev() {
                        if b.get("type").and_then(Value::as_str) == Some("tool_result")
                            && let Some(s) = b.get("content").and_then(Value::as_str)
                        {
                            trailing.push(s.to_string());
                        }
                    }
                }
            }
            UsageDialect::OpenAiResponses => {
                if item.get("type").and_then(Value::as_str) == Some("function_call_output")
                    && let Some(s) = item.get("output").and_then(Value::as_str)
                {
                    trailing.push(s.to_string());
                }
            }
        }
    }
    (trailing, false)
}

fn parse_last_py_traceback_frame(diag: &str) -> Option<(String, usize)> {
    let mut last_frame: Option<(String, usize)> = None;
    for line in diag.lines() {
        let t = line.trim_start();
        if let Some(rest) = t.strip_prefix("File \"")
            && let Some((path, after_path)) = rest.split_once("\", line ")
        {
            let line_num: String = after_path
                .bytes()
                .take_while(u8::is_ascii_digit)
                .map(|b| b as char)
                .collect();
            if let Ok(n) = line_num.parse::<usize>()
                && n > 0
                && !path.is_empty()
                && !path.contains('<')
            {
                let norm = path.strip_prefix("./").unwrap_or(path).to_string();
                last_frame = Some((norm, n));
            }
        }
    }
    last_frame
}

fn parse_py_nameerror_symbol(diag: &str) -> Option<String> {
    for line in diag.lines().rev() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("NameError: name '")
            && let Some((sym, _)) = rest.split_once("' is not defined")
            && !sym.is_empty()
            && sym.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Some(sym.to_string());
        }
    }
    None
}

fn parse_py_keyerror_key(diag: &str) -> Option<String> {
    for line in diag.lines().rev() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("KeyError: ") {
            let trimmed = rest.trim();
            if let Some(inner) = trimmed
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
                .or_else(|| {
                    trimmed
                        .strip_prefix('"')
                        .and_then(|s| s.strip_suffix('"'))
                })
                && !inner.is_empty()
                && inner
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            {
                return Some(inner.to_string());
            }
        }
    }
    None
}

fn py_file_matches_frame(canon_path: &str, frame_path: &str) -> bool {
    let cp = canon_path.strip_prefix("./").unwrap_or(canon_path);
    let fp = frame_path.strip_prefix("./").unwrap_or(frame_path);
    cp == fp || fp.ends_with(&format!("/{cp}")) || cp.ends_with(&format!("/{fp}"))
}

fn py_file_defines_top_level_symbol(content: &str, sym: &str) -> bool {
    content.lines().any(|line| {
        if line.starts_with(' ') || line.starts_with('\t') {
            return false;
        }
        for prefix in ["def ", "async def ", "class "] {
            if let Some(rest) = line.strip_prefix(prefix) {
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if name == sym {
                    return true;
                }
            }
        }
        if let Some(rest) = line.strip_prefix(sym) {
            let r = rest.trim_start();
            if r.starts_with('=') && !r.starts_with("==") {
                return true;
            }
        }
        false
    })
}

fn try_nameerror_import_fix(
    loaded: &[(String, String)],
    last_diag: &str,
) -> Option<(String, String, String)> {
    let sym = parse_py_nameerror_symbol(last_diag)?;
    let (frame_path, _line_no) = parse_last_py_traceback_frame(last_diag)?;
    let (target_path, target_text) = loaded
        .iter()
        .find(|(p, _)| p.ends_with(".py") && py_file_matches_frame(p, &frame_path))?;
    if is_test_source_path(target_path) {
        return None;
    }
    let providers: Vec<&String> = loaded
        .iter()
        .filter(|(p, txt)| {
            p.ends_with(".py")
                && p != target_path
                && !is_test_source_path(p)
                && py_file_defines_top_level_symbol(txt, &sym)
        })
        .map(|(p, _)| p)
        .collect();
    if providers.len() != 1 {
        return None;
    }
    let prov = providers[0].strip_prefix("./").unwrap_or(providers[0]);
    let mod_stem = prov
        .strip_suffix(".py")?
        .replace('/', ".");
    if mod_stem.is_empty()
        || !mod_stem
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.'))
    {
        return None;
    }
    let import_line = format!("from {mod_stem} import {sym}");
    if target_text.contains(&import_line) {
        return None;
    }

    // Insert after the last top-level import line, or before the first non-docstring line.
    let lines: Vec<&str> = target_text.lines().collect();
    let mut last_import_idx: Option<usize> = None;
    let mut in_doc = false;
    let mut first_code_idx: Option<usize> = None;
    for (idx, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        let dq = t.matches("\"\"\"").count();
        let sq = t.matches("'''").count();
        if in_doc || dq > 0 || sq > 0 {
            if dq % 2 == 1 || sq % 2 == 1 {
                in_doc = !in_doc;
            }
            continue;
        }
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if first_code_idx.is_none() {
            first_code_idx = Some(idx);
        }
        if !raw.starts_with(' ')
            && !raw.starts_with('\t')
            && (raw.starts_with("import ") || raw.starts_with("from "))
        {
            last_import_idx = Some(idx);
        } else if last_import_idx.is_some() {
            break;
        }
    }
    let (old_line, new_lines) = if let Some(li) = last_import_idx {
        let anchor = lines[li];
        if target_text.matches(anchor).count() != 1 {
            return None;
        }
        (anchor.to_string(), format!("{anchor}\n{import_line}"))
    } else {
        let ci = first_code_idx?;
        let anchor = lines[ci];
        if target_text.matches(anchor).count() != 1 {
            return None;
        }
        (anchor.to_string(), format!("{import_line}\n{anchor}"))
    };
    let patched = target_text.replacen(&old_line, &new_lines, 1);
    if !verify_completion_syntax(&format!("```py\n{patched}\n```")).ok {
        return None;
    }
    Some((target_path.clone(), old_line, new_lines))
}

fn find_witnessed_default_for_key(
    loaded: &[(String, String)],
    target_text: &str,
    key: &str,
    user_prompt: &str,
) -> Option<String> {
    let key_upper = key.to_ascii_uppercase().replace('-', "_");
    let exact_const = format!("DEFAULT_{key_upper}");
    let retry_const = format!("DEFAULT_RETRY_{key_upper}");
    let is_valid_py_default = |v: &str| {
        !v.is_empty()
            && v.len() <= 24
            && (v.parse::<i64>().is_ok()
                || v.parse::<f64>().is_ok()
                || matches!(v, "None" | "True" | "False" | "\"\"" | "''" | "[]" | "{}"))
    };

    // 1. Top-level constant in the same file (e.g. DEFAULT_LIMIT = 3 or DEFAULT_RETRY_LIMIT = 3).
    for line in target_text.lines() {
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        if let Some((lhs, rhs)) = line.split_once('=') {
            let name = lhs.trim();
            let val = rhs.split('#').next().unwrap_or("").trim();
            if (name == exact_const || name == retry_const) && is_valid_py_default(val) {
                return Some(name.to_string());
            }
        }
    }
    // 2. Sibling loaded file calling `.get('<key>', <val>)` or `.get("<key>", <val>)`.
    let mut sib_defaults: Vec<String> = Vec::new();
    for (_, txt) in loaded {
        for pat in [format!(".get('{key}', "), format!(".get(\"{key}\", ")] {
            let mut search = txt.as_str();
            while let Some(pos) = search.find(&pat) {
                let after = &search[pos + pat.len()..];
                if let Some((raw_val, _)) = after.split_once(')') {
                    let val = raw_val.trim();
                    if is_valid_py_default(val) && !sib_defaults.contains(&val.to_string()) {
                        sib_defaults.push(val.to_string());
                    }
                }
                search = after;
            }
        }
    }
    if sib_defaults.len() == 1 {
        return sib_defaults.pop();
    }
    // 3. Explicit default stated in user prompt (e.g. "default limit of 3" or "limit defaults to 0").
    let key_l = key.to_ascii_lowercase();
    for src in [user_prompt, target_text] {
        for line in src.lines() {
            let ll = line.to_ascii_lowercase();
            if !ll.contains(&key_l) {
                continue;
            }
            for cue in ["defaults to ", "default to ", "default of ", "default="] {
                if let Some(pos) = ll.find(cue) {
                    let after = line[pos + cue.len()..].trim_start();
                    let tok = after
                        .split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ')' | '.' | '"'))
                        .next()
                        .unwrap_or("");
                    if is_valid_py_default(tok) {
                        return Some(tok.to_string());
                    }
                }
            }
        }
    }
    None
}

fn parse_py_dict_literal_keys(text: &str, dict_name: &str) -> Option<Vec<String>> {
    for line in text.lines() {
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        let Some(rest) = line.strip_prefix(dict_name) else {
            continue;
        };
        let r = rest.trim_start();
        let Some(after_eq) = r.strip_prefix('=') else {
            continue;
        };
        let val = after_eq.trim_start();
        if !val.starts_with('{') {
            continue;
        }
        let Some(close) = val.find('}') else {
            continue;
        };
        let inner = &val[1..close];
        let mut keys = Vec::new();
        for entry in inner.split(',') {
            let Some((raw_k, _)) = entry.split_once(':') else {
                continue;
            };
            let k = raw_k.trim();
            if let Some(unq) = k
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .or_else(|| k.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                && !unq.is_empty()
                && unq
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
                && !keys.contains(&unq.to_string())
            {
                keys.push(unq.to_string());
            }
        }
        if !keys.is_empty() {
            return Some(keys);
        }
    }
    None
}

fn try_keyerror_dict_key_fix(
    loaded: &[(String, String)],
    last_diag: &str,
) -> Option<(String, String, String)> {
    let missing = parse_py_keyerror_key(last_diag)?;
    let (frame_path, line_no) = parse_last_py_traceback_frame(last_diag)?;
    let (target_path, target_text) = loaded
        .iter()
        .find(|(p, _)| p.ends_with(".py") && py_file_matches_frame(p, &frame_path))?;
    if is_test_source_path(target_path) {
        return None;
    }
    let lines: Vec<&str> = target_text.lines().collect();
    if line_no == 0 || line_no > lines.len() {
        return None;
    }
    let orig = lines[line_no - 1];
    if target_text.matches(orig).count() != 1 {
        return None;
    }
    let (sub_old, quote) = if orig.contains(&format!("['{missing}']")) {
        (format!("['{missing}']"), '\'')
    } else if orig.contains(&format!("[\"{missing}\"]")) {
        (format!("[\"{missing}\"]"), '"')
    } else {
        return None;
    };
    if orig.matches(&sub_old).count() != 1 {
        return None;
    }
    let br_pos = orig.find(&sub_old)?;
    let before = &orig[..br_pos];
    let id_len = before
        .bytes()
        .rev()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
        .count();
    if id_len == 0 {
        return None;
    }
    let dict_name = &before[before.len() - id_len..];

    let mut unused_keys: Vec<String> = Vec::new();
    for (p, txt) in loaded {
        if !p.ends_with(".py") || is_test_source_path(p) {
            continue;
        }
        let Some(keys) = parse_py_dict_literal_keys(txt, dict_name) else {
            continue;
        };
        for k in keys {
            if k == missing {
                continue;
            }
            let used = target_text.contains(&format!("[\"{k}\"]"))
                || target_text.contains(&format!("['{k}']"))
                || target_text.contains(&format!(".get(\"{k}\""))
                || target_text.contains(&format!(".get('{k}'"));
            if !used && !unused_keys.contains(&k) {
                unused_keys.push(k);
            }
        }
    }
    if unused_keys.len() != 1 {
        return None;
    }
    let replacement = unused_keys.pop()?;
    let sub_new = format!("[{quote}{replacement}{quote}]");
    let fixed = orig.replacen(&sub_old, &sub_new, 1);
    let patched = target_text.replacen(orig, &fixed, 1);
    if !verify_completion_syntax(&format!("```py\n{patched}\n```")).ok {
        return None;
    }
    Some((target_path.clone(), orig.to_string(), fixed))
}

fn try_keyerror_witnessed_default_fix(
    loaded: &[(String, String)],
    last_diag: &str,
    user_prompt: &str,
) -> Option<(String, String, String)> {
    let key = parse_py_keyerror_key(last_diag)?;
    let (frame_path, line_no) = parse_last_py_traceback_frame(last_diag)?;
    let (target_path, target_text) = loaded
        .iter()
        .find(|(p, _)| p.ends_with(".py") && py_file_matches_frame(p, &frame_path))?;
    if is_test_source_path(target_path) {
        return None;
    }
    let lines: Vec<&str> = target_text.lines().collect();
    if line_no == 0 || line_no > lines.len() {
        return None;
    }
    let orig = lines[line_no - 1];
    if target_text.matches(orig).count() != 1 {
        return None;
    }
    let default_expr = find_witnessed_default_for_key(loaded, target_text, &key, user_prompt)?;
    let (sub_old, quote) = if orig.contains(&format!("['{key}']")) {
        (format!("['{key}']"), '\'')
    } else if orig.contains(&format!("[\"{key}\"]")) {
        (format!("[\"{key}\"]"), '"')
    } else {
        return None;
    };
    if orig.matches(&sub_old).count() != 1 {
        return None;
    }
    let sub_new = format!(".get({quote}{key}{quote}, {default_expr})");
    let fixed = orig.replacen(&sub_old, &sub_new, 1);
    let patched = target_text.replacen(orig, &fixed, 1);
    if !verify_completion_syntax(&format!("```py\n{patched}\n```")).ok {
        return None;
    }
    Some((target_path.clone(), orig.to_string(), fixed))
}

fn collapse_char_runs(s: &str, ch: char) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_was_ch = false;
    for c in s.chars() {
        if c == ch {
            if !prev_was_ch {
                out.push(c);
                prev_was_ch = true;
            }
        } else {
            out.push(c);
            prev_was_ch = false;
        }
    }
    out
}

fn parse_py_str_assertion_mismatch(diag: &str) -> Option<(String, String)> {
    for line in diag.lines() {
        let t = line.trim();
        let rest = t
            .strip_prefix("AssertionError: ")
            .unwrap_or(t);
        if let Some((lhs, rhs)) = rest.split_once(" != ") {
            let unq = |s: &str| {
                let s = s.trim();
                s.strip_prefix('\'')
                    .and_then(|x| x.strip_suffix('\''))
                    .or_else(|| s.strip_prefix('"').and_then(|x| x.strip_suffix('"')))
                    .map(str::to_string)
            };
            if let (Some(got), Some(exp)) = (unq(lhs), unq(rhs))
                && got != exp
                && !got.is_empty()
                && !exp.is_empty()
            {
                return Some((got, exp));
            }
        }
    }
    None
}

fn try_regex_run_quantifier_fix(
    loaded: &[(String, String)],
    last_diag: &str,
) -> Option<(String, String, String)> {
    let (got, exp) = parse_py_str_assertion_mismatch(last_diag)?;
    // Detect which delimiter char repeats in `got` and collapses cleanly into `exp`.
    let mut delim_chars: Vec<char> = Vec::new();
    let mut prev: Option<char> = None;
    for c in got.chars() {
        if prev == Some(c) && !c.is_alphanumeric() && !delim_chars.contains(&c) {
            delim_chars.push(c);
        }
        prev = Some(c);
    }
    let matched_delim = delim_chars
        .into_iter()
        .find(|&ch| collapse_char_runs(&got, ch) == exp)?;
    let delim_str = matched_delim.to_string();

    let mut candidates: Vec<(String, String, String)> = Vec::new();
    for (path, text) in loaded {
        if !path.ends_with(".py") || is_test_source_path(path) {
            continue;
        }
        let tl = text.to_ascii_lowercase();
        let has_run_cue = tl.contains("run of")
            || tl.contains("runs of")
            || tl.contains("consecutive");
        if !has_run_cue {
            continue;
        }
        for line in text.lines() {
            if !line.contains("re.sub(") {
                continue;
            }
            if !line.contains(&format!("\"{delim_str}\""))
                && !line.contains(&format!("'{delim_str}'"))
            {
                continue;
            }
            // Look for `r"[...]"` or `r'[...]'` where `]` is NOT followed by `+`, `*`, or `{`.
            let Some(pos) = line.find("r\"[").or_else(|| line.find("r'[")) else {
                continue;
            };
            let quote = line.as_bytes()[pos + 1] as char;
            let after_open = &line[pos + 3..];
            let Some(close_rel) = after_open.find(']') else {
                continue;
            };
            let after_close = &after_open[close_rel + 1..];
            if !after_close.starts_with(quote) {
                continue;
            }
            let insert_idx = pos + 3 + close_rel + 1;
            if text.matches(line).count() != 1 {
                continue;
            }
            let mut fixed = String::with_capacity(line.len() + 1);
            fixed.push_str(&line[..insert_idx]);
            fixed.push('+');
            fixed.push_str(&line[insert_idx..]);
            candidates.push((path.clone(), line.to_string(), fixed));
        }
    }
    if candidates.len() != 1 {
        return None;
    }
    let (path, old_s, new_s) = candidates.pop()?;
    let (_, text) = loaded.iter().find(|(p, _)| p == &path)?;
    let patched = text.replacen(&old_s, &new_s, 1);
    if !verify_completion_syntax(&format!("```py\n{patched}\n```")).ok {
        return None;
    }
    Some((path, old_s, new_s))
}

fn parse_truncated_int_mismatch(diag: &str) -> Option<(i64, i64)> {
    // Match `left: 66` + `right: 67` or `AssertionError: 66 != 67`
    let mut left_val: Option<i64> = None;
    let mut right_val: Option<i64> = None;
    for line in diag.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("left:").or_else(|| t.strip_prefix("left =")) {
            let tok = rest.split_whitespace().next().unwrap_or("").trim_end_matches(',');
            if let Ok(v) = tok.parse::<i64>() {
                left_val = Some(v);
            }
        } else if let Some(rest) = t.strip_prefix("right:").or_else(|| t.strip_prefix("right =")) {
            let tok = rest.split_whitespace().next().unwrap_or("").trim_end_matches(',');
            if let Ok(v) = tok.parse::<i64>() {
                right_val = Some(v);
            }
        } else if let Some(rest) = t.strip_prefix("AssertionError: ")
            && let Some((a, b)) = rest.split_once(" != ")
            && let (Ok(x), Ok(y)) = (a.trim().parse::<i64>(), b.trim().parse::<i64>())
        {
            return (x >= 1 && y == x + 1).then_some((x, y));
        }
    }
    if let (Some(l), Some(r)) = (left_val, right_val)
        && l >= 1
        && r == l + 1
    {
        return Some((l, r));
    }
    None
}

fn try_integer_round_to_nearest_fix(
    loaded: &[(String, String)],
    last_diag: &str,
) -> Option<(String, String, String)> {
    let (_got, _exp) = parse_truncated_int_mismatch(last_diag)?;
    let mut candidates: Vec<(String, String, String)> = Vec::new();

    for (path, text) in loaded {
        let is_rs = path.ends_with(".rs");
        let is_py = path.ends_with(".py");
        if (!is_rs && !is_py) || is_test_source_path(path) {
            continue;
        }
        let op = if is_rs { " / " } else { " // " };
        let lines: Vec<&str> = text.lines().collect();
        let mut active_fn: Option<String> = None;
        let mut active_doc_l = String::new();
        let mut pending_doc_l = String::new();

        for (idx, raw) in lines.iter().enumerate() {
            let t = raw.trim();
            if is_rs && t.starts_with("///") {
                pending_doc_l.push(' ');
                pending_doc_l.push_str(&t.to_ascii_lowercase());
                continue;
            }
            if is_rs
                && let Some(rest) = t.strip_prefix("pub fn ").or_else(|| t.strip_prefix("fn "))
            {
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                active_fn = (!name.is_empty()).then_some(name);
                active_doc_l = std::mem::take(&mut pending_doc_l);
                continue;
            }
            if is_py && let Some(rest) = t.strip_prefix("def ") {
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                active_fn = (!name.is_empty()).then_some(name);
                let mut doc = String::new();
                for look in lines.iter().skip(idx + 1).take(4) {
                    let lt = look.trim();
                    if lt.contains("\"\"\"") || lt.contains("'''") || lt.starts_with('#') {
                        doc.push(' ');
                        doc.push_str(&lt.to_ascii_lowercase());
                    }
                }
                active_doc_l = doc;
                continue;
            }
            if is_rs && !t.is_empty() && !t.starts_with("#[") && !t.starts_with("//") {
                pending_doc_l.clear();
            }
            if active_fn.is_none() || t.starts_with("//") || t.starts_with('#') {
                continue;
            }
            let has_round_cue = (active_doc_l.contains("round") && active_doc_l.contains("nearest"))
                || active_doc_l.contains("halves round up")
                || active_doc_l.contains("half up");
            if !has_round_cue {
                continue;
            }
            let fn_name = active_fn.as_deref().unwrap_or("");
            let fn_called_in_loaded_test = !fn_name.is_empty()
                && loaded
                    .iter()
                    .any(|(p, t)| is_test_source_path(p) && t.contains(&format!("{fn_name}(")));
            if !fn_name.is_empty()
                && !last_diag.contains(fn_name)
                && !fn_called_in_loaded_test
            {
                continue;
            }
            if t.contains(op) && !t.contains(" + ") && !t.contains("return ") {
                let expr = t.trim_end_matches(';').trim();
                if let Some((num_s, den_s)) = expr.split_once(op) {
                    let num = num_s.trim();
                    let den = den_s.trim();
                    let valid_den = !den.is_empty()
                        && den.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                    if !num.is_empty()
                        && valid_den
                        && !num.contains('(')
                        && text.matches(*raw).count() == 1
                    {
                        let indent = &raw[..raw.len() - raw.trim_start().len()];
                        let semi = if is_rs && t.ends_with(';') { ";" } else { "" };
                        let fixed = format!("{indent}({num} + {den}{op}2){op}{den}{semi}");
                        candidates.push((path.clone(), (*raw).to_string(), fixed));
                    }
                }
            }
        }
    }
    if candidates.len() != 1 {
        return None;
    }
    let (path, old_s, new_s) = candidates.pop()?;
    let (_, text) = loaded.iter().find(|(p, _)| p == &path)?;
    let patched = text.replacen(&old_s, &new_s, 1);
    let lang = if path.ends_with(".rs") { "rs" } else { "py" };
    if !verify_completion_syntax(&format!("```{lang}\n{patched}\n```")).ok {
        return None;
    }
    Some((path, old_s, new_s))
}

fn find_rust_pub_fn_block(src: &str, fn_name: &str) -> Option<String> {
    let marker = format!("pub fn {fn_name}(");
    let start = src.find(&marker)?;
    // Walk to matching closing brace.
    let brace_open = start + src[start..].find('{')?;
    let mut depth = 0i32;
    let mut end_idx = None;
    for (i, ch) in src[brace_open..].char_indices() {
        if ch == '{' {
            depth += 1;
        } else if ch == '}' {
            depth -= 1;
            if depth == 0 {
                end_idx = Some(brace_open + i + 1);
                break;
            }
        }
    }
    let end = end_idx?;
    let block = &src[start..end];
    (src.matches(block).count() == 1).then(|| block.to_string())
}

fn try_lambda_test_assertion_synth_fix(
    loaded: &[(String, String)],
    last_diag: &str,
) -> Option<(String, String, String)> {
    // Gather assert_eq! lines from loaded Rust test files and failing diagnostic.
    let mut test_blob = String::new();
    for (path, text) in loaded {
        if path.ends_with(".rs") && is_test_source_path(path) {
            test_blob.push_str(text);
            test_blob.push('\n');
        }
    }
    test_blob.push_str(last_diag);
    if !test_blob.contains("assert_eq!(") {
        return None;
    }
    let (synth_fn, _fam) = crate::api_limits_v11::try_v11_lambda_turn0(&test_blob)?;
    let sig_start = synth_fn.find("fn ")?;
    let after_fn = &synth_fn[sig_start + 3..];
    let fn_name: String = after_fn
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    if fn_name.is_empty() {
        return None;
    }
    let mut candidates: Vec<(String, String, String)> = Vec::new();
    for (path, text) in loaded {
        if !path.ends_with(".rs") || is_test_source_path(path) {
            continue;
        }
        if let Some(old_block) = find_rust_pub_fn_block(text, &fn_name) {
            let new_block = if old_block.trim_start().starts_with("pub ")
                && !synth_fn.trim_start().starts_with("pub ")
            {
                format!("pub {}", synth_fn.trim())
            } else {
                synth_fn.trim().to_string()
            };
            if old_block.trim() != new_block.trim() {
                candidates.push((path.clone(), old_block, new_block));
            }
        }
    }
    if candidates.len() != 1 {
        return None;
    }
    let (path, old_s, new_s) = candidates.pop()?;
    let (_, text) = loaded.iter().find(|(p, _)| p == &path)?;
    let patched = text.replacen(&old_s, &new_s, 1);
    if !verify_completion_syntax(&format!("```rs\n{patched}\n```")).ok {
        return None;
    }
    Some((path, old_s, new_s))
}

/// Breakthrough #5: assertion-driven zero-token boundary-guard synthesis.
/// Scans all trailing tool outputs (supporting parallel Turn-0 scout batches) when no edit
/// has succeeded yet, synthesizing a unique verified fix for off-by-one assertions,
/// docstring-vs-code boolean boundary contradictions, unique missing Python imports (`NameError`),
/// witnessed `KeyError` defaults, regex run-collapse quantifiers, integer round-to-nearest
/// formulas, or exact `aessence::promises::lambda` assertion-driven Rust implementations.
pub fn try_assertion_guard_tool_call_intercept(
    req_json: &Value,
    dialect: UsageDialect,
) -> Option<SynthesizedToolCall> {
    let edit_tool = find_edit_tool_spec(req_json)?;
    let (trailing_outputs, edit_succeeded) = trailing_tool_outputs_and_edit_state(req_json, dialect);
    if edit_succeeded || trailing_outputs.is_empty() {
        return None;
    }

    let last_diag = trailing_outputs.iter().find(|t| {
        parse_off_by_one_assertion(t).is_some()
            || has_boolean_mismatch_failure(t)
            || parse_py_nameerror_symbol(t).is_some()
            || parse_py_keyerror_key(t).is_some()
            || parse_py_str_assertion_mismatch(t).is_some()
            || parse_truncated_int_mismatch(t).is_some()
            || (t.contains("left:") && t.contains("right:"))
    })?;
    let failure_opt = parse_off_by_one_assertion(last_diag);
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
    // Always also gather explicitly read source & test files when handling NameError/KeyError,
    // regex/rounding mismatches, or lambda assertion synthesis.
    if loaded.is_empty()
        || parse_py_nameerror_symbol(last_diag).is_some()
        || parse_py_keyerror_key(last_diag).is_some()
        || parse_py_str_assertion_mismatch(last_diag).is_some()
        || parse_truncated_int_mismatch(last_diag).is_some()
        || (last_diag.contains("left:") && last_diag.contains("right:"))
    {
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

    // Check high-precision formal spec-vs-code repairs before generic off-by-one guards.
    if parse_truncated_int_mismatch(last_diag).is_some()
        && let Some((path, old_string, new_string)) =
            try_integer_round_to_nearest_fix(&loaded, last_diag)
    {
        let mut args = serde_json::Map::new();
        args.insert(edit_tool.path_key, Value::String(path));
        args.insert(edit_tool.old_key, Value::String(old_string));
        args.insert(edit_tool.new_key, Value::String(new_string));
        return Some(SynthesizedToolCall {
            tool_name: edit_tool.tool_name,
            call_id: "call_aess_round_1".to_string(),
            arguments: Value::Object(args),
            family: "integer_round_nearest_synth",
        });
    }
    if parse_py_str_assertion_mismatch(last_diag).is_some()
        && let Some((path, old_string, new_string)) =
            try_regex_run_quantifier_fix(&loaded, last_diag)
    {
        let mut args = serde_json::Map::new();
        args.insert(edit_tool.path_key, Value::String(path));
        args.insert(edit_tool.old_key, Value::String(old_string));
        args.insert(edit_tool.new_key, Value::String(new_string));
        return Some(SynthesizedToolCall {
            tool_name: edit_tool.tool_name,
            call_id: "call_aess_regex_1".to_string(),
            arguments: Value::Object(args),
            family: "regex_run_quantifier_synth",
        });
    }
    if let Some((path, old_string, new_string)) =
        try_lambda_test_assertion_synth_fix(&loaded, last_diag)
    {
        let mut args = serde_json::Map::new();
        args.insert(edit_tool.path_key, Value::String(path));
        args.insert(edit_tool.old_key, Value::String(old_string));
        args.insert(edit_tool.new_key, Value::String(new_string));
        return Some(SynthesizedToolCall {
            tool_name: edit_tool.tool_name,
            call_id: "call_aess_lambda_1".to_string(),
            arguments: Value::Object(args),
            family: "lambda_assertion_synth",
        });
    }

    let Some(failure) = failure_opt else {
        if parse_py_nameerror_symbol(last_diag).is_some()
            && let Some((path, old_string, new_string)) =
                try_nameerror_import_fix(&loaded, last_diag)
        {
            let mut args = serde_json::Map::new();
            args.insert(edit_tool.path_key, Value::String(path));
            args.insert(edit_tool.old_key, Value::String(old_string));
            args.insert(edit_tool.new_key, Value::String(new_string));
            return Some(SynthesizedToolCall {
                tool_name: edit_tool.tool_name,
                call_id: "call_aess_imp_1".to_string(),
                arguments: Value::Object(args),
                family: "nameerror_import_synth",
            });
        }
        if parse_py_keyerror_key(last_diag).is_some() {
            if let Some((path, old_string, new_string)) =
                try_keyerror_dict_key_fix(&loaded, last_diag)
            {
                let mut args = serde_json::Map::new();
                args.insert(edit_tool.path_key, Value::String(path));
                args.insert(edit_tool.old_key, Value::String(old_string));
                args.insert(edit_tool.new_key, Value::String(new_string));
                return Some(SynthesizedToolCall {
                    tool_name: edit_tool.tool_name,
                    call_id: "call_aess_dk_1".to_string(),
                    arguments: Value::Object(args),
                    family: "keyerror_dict_key_synth",
                });
            }
            let user_prompt =
                crate::api_limits_v9::first_user_text(req_json, dialect).unwrap_or_default();
            if let Some((path, old_string, new_string)) =
                try_keyerror_witnessed_default_fix(&loaded, last_diag, &user_prompt)
            {
                let mut args = serde_json::Map::new();
                args.insert(edit_tool.path_key, Value::String(path));
                args.insert(edit_tool.old_key, Value::String(old_string));
                args.insert(edit_tool.new_key, Value::String(new_string));
                return Some(SynthesizedToolCall {
                    tool_name: edit_tool.tool_name,
                    call_id: "call_aess_key_1".to_string(),
                    arguments: Value::Object(args),
                    family: "keyerror_witnessed_default_synth",
                });
            }
        }
        let (path, old_string, new_string) =
            try_boolean_boundary_contradiction_fix(&loaded, last_diag)?;
        let mut args = serde_json::Map::new();
        args.insert(edit_tool.path_key, Value::String(path));
        args.insert(edit_tool.old_key, Value::String(old_string));
        args.insert(edit_tool.new_key, Value::String(new_string));
        return Some(SynthesizedToolCall {
            tool_name: edit_tool.tool_name,
            call_id: "call_aess_bool_bg_1".to_string(),
            arguments: Value::Object(args),
            family: "boolean_boundary_contradiction_synth",
        });
    };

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

    #[test]
    fn pipe_numbering_context_expansion_and_prefix_stripping_work() {
        let short_code = "def a():\n    return 0\ndef b():\n    return 0\ndef c():\n    return 1\n";
        let mut long_code = String::new();
        for i in 1..=55 {
            long_code.push_str(&format!("def f_{i}():\n    return {i}\n"));
        }
        let mut req = json!({
            "tools": [
                { "type": "function", "function": { "name": "read_file", "parameters": { "properties": { "path": { "type": "string" } } } } },
                { "type": "function", "function": { "name": "list_files", "parameters": { "properties": {} } } }
            ],
            "messages": [
                { "role": "assistant", "tool_calls": [
                    { "id": "r_short", "function": { "name": "read_file", "arguments": "{\"path\":\"short.py\"}" } },
                    { "id": "r_long", "function": { "name": "read_file", "arguments": "{\"path\":\"long.py\"}" } },
                    { "id": "l1", "function": { "name": "list_files", "arguments": "{}" } }
                ] },
                { "role": "tool", "tool_call_id": "r_short", "content": short_code },
                { "role": "tool", "tool_call_id": "r_long", "content": long_code },
                { "role": "tool", "tool_call_id": "l1", "content": "short.py\nlong.py\ntest_m.py" }
            ]
        });
        assert_eq!(number_read_file_tool_outputs(&mut req, UsageDialect::OpenAi), 1);
        assert_eq!(req["messages"][1]["content"].as_str().unwrap(), short_code);
        assert!(req["messages"][2]["content"].as_str().unwrap().starts_with("1|def f_1():\n2|"));
        assert_eq!(req["messages"][3]["content"], "short.py\nlong.py\ntest_m.py");
        assert_eq!(number_read_file_tool_outputs(&mut req, UsageDialect::OpenAi), 0);

        // Rehydrate against unnumbered history: duplicate line `@L4` auto-expands ±1 line
        // and accidental `<n>|` prefix on `new_string` is stripped cleanly.
        let orig = json!({
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r1", "function": { "name": "read_file", "arguments": "{\"path\":\"m.py\"}" } }] },
                { "role": "tool", "tool_call_id": "r1", "content": short_code }
            ]
        });
        let mut resp_at = json!({
            "choices": [{ "message": { "tool_calls": [{
                "id": "e1", "type": "function",
                "function": { "name": "edit_file", "arguments": "{\"path\":\"m.py\",\"old_string\":\"@L4\",\"new_string\":\"4|    return 42\"}" }
            }] } }]
        });
        assert_eq!(rehydrate_compact_edit_tool_calls(&orig, &mut resp_at, UsageDialect::OpenAi), 1);
        let a1: Value = serde_json::from_str(resp_at["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(a1["old_string"], "def b():\n    return 0\ndef c():");
        assert_eq!(a1["new_string"], "def b():\n    return 42\ndef c():");

        // Verbatim edit that accidentally kept `<n>|` prefixes gets cleaned too.
        let mut resp_pipe = json!({
            "choices": [{ "message": { "tool_calls": [{
                "id": "e2", "type": "function",
                "function": { "name": "edit_file", "arguments": "{\"path\":\"m.py\",\"old_string\":\"5|def c():\\n6|    return 1\",\"new_string\":\"5|def c():\\n6|    return 2\"}" }
            }] } }]
        });
        assert_eq!(rehydrate_compact_edit_tool_calls(&orig, &mut resp_pipe, UsageDialect::OpenAi), 1);
        let a2: Value = serde_json::from_str(resp_pipe["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(a2["old_string"], "def c():\n    return 1");
        assert_eq!(a2["new_string"], "def c():\n    return 2");
    }

    #[test]
    fn boolean_boundary_contradiction_works_on_parallel_scout_batch_and_rejects_ambiguous() {
        let limiter_src = concat!(
            "def allow_request(timestamps, now, window, limit):\n",
            "    \"\"\"The window is half-open: a timestamp t with now - t >= window has expired and is dropped.\"\"\"\n",
            "    recent = [t for t in timestamps if now - t <= window]\n",
            "    timestamps[:] = recent\n",
            "    return len(recent) < limit\n",
        );
        let req = json!({
            "tools": [
                { "type": "function", "function": { "name": "list_files", "parameters": { "properties": {} } } },
                { "type": "function", "function": { "name": "bash", "parameters": { "properties": { "command": { "type": "string" } } } } },
                { "type": "function", "function": { "name": "read_file", "parameters": { "properties": { "path": { "type": "string" } } } } },
                { "type": "function", "function": { "name": "edit_file", "parameters": { "properties": { "path": { "type": "string" }, "old_string": { "type": "string" }, "new_string": { "type": "string" } } } } }
            ],
            "messages": [
                { "role": "user", "content": "Run python3 run_checks.py and fix limiter.py." },
                { "role": "assistant", "tool_calls": [
                    { "id": "call_scout_0", "function": { "name": "list_files", "arguments": "{}" } },
                    { "id": "call_scout_1", "function": { "name": "bash", "arguments": "{\"command\":\"python3 run_checks.py\"}" } },
                    { "id": "call_scout_2", "function": { "name": "read_file", "arguments": "{\"path\":\"limiter.py\"}" } }
                ] },
                { "role": "tool", "tool_call_id": "call_scout_0", "content": "limiter.py\nrun_checks.py" },
                { "role": "tool", "tool_call_id": "call_scout_1", "content": "[FAIL 410/450] allow_request([10.0, 15.0], now=20.0, window=10.0, limit=2) -> allowed=False, expected allowed=True" },
                { "role": "tool", "tool_call_id": "call_scout_2", "content": limiter_src }
            ]
        });
        let tc = try_assertion_guard_tool_call_intercept(&req, UsageDialect::OpenAi).expect("should synthesize bool boundary fix");
        assert_eq!(tc.arguments["path"], "limiter.py");
        assert_eq!(tc.arguments["new_string"], "    recent = [t for t in timestamps if now - t < window]");

        // After an edit already succeeded, must NOT fire again.
        let mut after_edit = req.clone();
        after_edit["messages"].as_array_mut().unwrap().push(json!({
            "role": "assistant",
            "tool_calls": [{ "id": "e1", "function": { "name": "edit_file", "arguments": "{\"path\":\"limiter.py\"}" } }]
        }));
        after_edit["messages"].as_array_mut().unwrap().push(json!({
            "role": "tool", "tool_call_id": "e1", "content": "ok"
        }));
        assert!(try_assertion_guard_tool_call_intercept(&after_edit, UsageDialect::OpenAi).is_none());

        // Ambiguous two-line contradiction must return None.
        let ambig_src = concat!(
            "def f(timestamps, now, window):\n",
            "    \"\"\"Timestamp t with now - t >= window has expired.\"\"\"\n",
            "    a = [t for t in timestamps if now - t <= window]\n",
            "    b = [t for t in timestamps if now - t <= window]\n",
            "    return a or b\n",
        );
        let mut ambig = req.clone();
        ambig["messages"][4]["content"] = json!(ambig_src);
        assert!(try_assertion_guard_tool_call_intercept(&ambig, UsageDialect::OpenAi).is_none());
    }

    #[test]
    fn nameerror_import_and_witnessed_keyerror_synthesis_stay_sound() {
        let tools = json!([
            { "type": "function", "function": { "name": "read_file", "parameters": { "properties": { "path": { "type": "string" } } } } },
            { "type": "function", "function": { "name": "edit_file", "parameters": { "properties": { "path": { "type": "string" }, "old_string": { "type": "string" }, "new_string": { "type": "string" } } } } }
        ]);
        // 1. Unique missing Python import.
        let req_ne = json!({
            "tools": tools.clone(),
            "messages": [
                { "role": "user", "content": "Fix app.py." },
                { "role": "assistant", "tool_calls": [
                    { "id": "r1", "function": { "name": "read_file", "arguments": "{\"path\":\"app.py\"}" } },
                    { "id": "r2", "function": { "name": "read_file", "arguments": "{\"path\":\"helpers.py\"}" } },
                    { "id": "b1", "function": { "name": "bash", "arguments": "{\"command\":\"pytest\"}" } }
                ] },
                { "role": "tool", "tool_call_id": "r1", "content": "import os\n\ndef run():\n    return clamp_val(3)\n" },
                { "role": "tool", "tool_call_id": "r2", "content": "def clamp_val(x):\n    return max(0, x)\n" },
                { "role": "tool", "tool_call_id": "b1", "content": "Traceback (most recent call last):\n  File \"app.py\", line 4, in run\n    return clamp_val(3)\nNameError: name 'clamp_val' is not defined" }
            ]
        });
        let tc_ne = try_assertion_guard_tool_call_intercept(&req_ne, UsageDialect::OpenAi).expect("NameError import fix");
        assert_eq!(tc_ne.arguments["path"], "app.py");
        assert_eq!(tc_ne.arguments["new_string"], "import os\nfrom helpers import clamp_val");

        // 2. Witnessed KeyError default (DEFAULT_LIMIT = 3 in same file).
        let req_ke_ok = json!({
            "tools": tools.clone(),
            "messages": [
                { "role": "user", "content": "Fix worker.py." },
                { "role": "assistant", "tool_calls": [
                    { "id": "r1", "function": { "name": "read_file", "arguments": "{\"path\":\"worker.py\"}" } },
                    { "id": "b1", "function": { "name": "bash", "arguments": "{\"command\":\"pytest\"}" } }
                ] },
                { "role": "tool", "tool_call_id": "r1", "content": "DEFAULT_LIMIT = 3\n\ndef run(cfg):\n    return cfg['limit']\n" },
                { "role": "tool", "tool_call_id": "b1", "content": "Traceback (most recent call last):\n  File \"worker.py\", line 4, in run\n    return cfg['limit']\nKeyError: 'limit'" }
            ]
        });
        let tc_ke = try_assertion_guard_tool_call_intercept(&req_ke_ok, UsageDialect::OpenAi).expect("witnessed KeyError fix");
        assert_eq!(tc_ke.arguments["new_string"], "    return cfg.get('limit', DEFAULT_LIMIT)");

        // 3. Unwitnessed KeyError MUST return None (never guess defaults).
        let req_ke_no = json!({
            "tools": tools,
            "messages": [
                { "role": "user", "content": "Fix worker.py." },
                { "role": "assistant", "tool_calls": [
                    { "id": "r1", "function": { "name": "read_file", "arguments": "{\"path\":\"worker.py\"}" } },
                    { "id": "b1", "function": { "name": "bash", "arguments": "{\"command\":\"pytest\"}" } }
                ] },
                { "role": "tool", "tool_call_id": "r1", "content": "def run(cfg):\n    return cfg['limit']\n" },
                { "role": "tool", "tool_call_id": "b1", "content": "Traceback (most recent call last):\n  File \"worker.py\", line 2, in run\n    return cfg['limit']\nKeyError: 'limit'" }
            ]
        });
        assert!(try_assertion_guard_tool_call_intercept(&req_ke_no, UsageDialect::OpenAi).is_none());
    }

    #[test]
    fn adaptive_pipe_threshold_matches_model_tier() {
        assert_eq!(adaptive_pipe_line_threshold("hf:moonshotai/Kimi-K3.1-Pro"), 50);
        assert_eq!(adaptive_pipe_line_threshold("hf:deepseek-ai/DeepSeek-V4.1-Flash-1214"), 50);
        assert_eq!(adaptive_pipe_line_threshold("hf:Amazon-FMR/Ergo"), 60);
        assert_eq!(adaptive_pipe_line_threshold("custom/unknown-local"), 50);

        let lines_55 = (1..=55).map(|i| format!("x_{i} = {i}")).collect::<Vec<_>>().join("\n");
        let make_req = || {
            json!({
                "tools": [{ "type": "function", "function": { "name": "read_file", "parameters": { "properties": { "path": { "type": "string" } } } } }],
                "messages": [
                    { "role": "assistant", "tool_calls": [{ "id": "r1", "function": { "name": "read_file", "arguments": "{\"path\":\"m.py\"}" } }] },
                    { "role": "tool", "tool_call_id": "r1", "content": lines_55 }
                ]
            })
        };
        let mut r_kimi = make_req();
        assert_eq!(number_read_file_tool_outputs_min_lines(&mut r_kimi, UsageDialect::OpenAi, 50), 1);
        assert!(r_kimi["messages"][1]["content"].as_str().unwrap().starts_with("1|x_1 = 1"));
        let mut r_ergo = make_req();
        assert_eq!(number_read_file_tool_outputs_min_lines(&mut r_ergo, UsageDialect::OpenAi, 60), 0);
    }

    #[test]
    fn regex_run_round_nearest_and_lambda_assertion_repairs_stay_sound() {
        let tools = json!([
            { "type": "function", "function": { "name": "read_file", "parameters": { "properties": { "path": { "type": "string" } } } } },
            { "type": "function", "function": { "name": "edit_file", "parameters": { "properties": { "path": { "type": "string" }, "old_string": { "type": "string" }, "new_string": { "type": "string" } } } } }
        ]);
        // 1. Regex run-collapse fix.
        let py_src = "import re\n\ndef slugify(text: str) -> str:\n    \"\"\"Replace each run of non-alphanumeric characters with one dash.\"\"\"\n    text = text.lower()\n    text = re.sub(r\"[^a-z0-9]\", \"-\", text)\n    return text.strip(\"-\")\n";
        let req_re = json!({
            "tools": tools.clone(),
            "messages": [
                { "role": "user", "content": "Fix failing test." },
                { "role": "assistant", "tool_calls": [
                    { "id": "r1", "function": { "name": "read_file", "arguments": "{\"path\":\"textutil.py\"}" } },
                    { "id": "b1", "function": { "name": "bash", "arguments": "{\"command\":\"python3 -m unittest -q\"}" } }
                ] },
                { "role": "tool", "tool_call_id": "r1", "content": py_src },
                { "role": "tool", "tool_call_id": "b1", "content": "FAIL: test_runs\nAssertionError: 'hello---world' != 'hello-world'" }
            ]
        });
        let tc_re = try_assertion_guard_tool_call_intercept(&req_re, UsageDialect::OpenAi).expect("regex run fix");
        assert_eq!(tc_re.arguments["new_string"], "    text = re.sub(r\"[^a-z0-9]+\", \"-\", text)");

        // Negative: without run cue, must NOT fire.
        let mut req_re_no = req_re.clone();
        req_re_no["messages"][2]["content"] = json!(py_src.replace("each run of", "every"));
        assert!(try_assertion_guard_tool_call_intercept(&req_re_no, UsageDialect::OpenAi).is_none());

        // 2. Rust integer round-to-nearest fix with realistic cargo test name (not fn name).
        let rs_src = "/// `part` as a percentage of `total`, rounded to the nearest whole percent (halves round up).\npub fn percent_of(part: u32, total: u32) -> u32 {\n    if total == 0 {\n        return 0;\n    }\n    part * 100 / total\n}\n";
        let rs_test = "use percent_demo::percent_of;\n#[test]\nfn rounds_to_nearest() {\n    assert_eq!(percent_of(2, 3), 67);\n}\n";
        let req_rd = json!({
            "tools": tools.clone(),
            "messages": [
                { "role": "user", "content": "Fix cargo test." },
                { "role": "assistant", "tool_calls": [
                    { "id": "r1", "function": { "name": "read_file", "arguments": "{\"path\":\"src/lib.rs\"}" } },
                    { "id": "r2", "function": { "name": "read_file", "arguments": "{\"path\":\"tests/percent.rs\"}" } },
                    { "id": "b1", "function": { "name": "bash", "arguments": "{\"command\":\"cargo test\"}" } }
                ] },
                { "role": "tool", "tool_call_id": "r1", "content": rs_src },
                { "role": "tool", "tool_call_id": "r2", "content": rs_test },
                { "role": "tool", "tool_call_id": "b1", "content": "thread 'rounds_to_nearest' panicked at tests/percent.rs:13:5\nassertion `left == right` failed\n  left: 66\n right: 67" }
            ]
        });
        let tc_rd = try_assertion_guard_tool_call_intercept(&req_rd, UsageDialect::OpenAi).expect("round nearest fix");
        assert_eq!(tc_rd.arguments["new_string"], "    (part * 100 + total / 2) / total");

        // Negative: without round cue, must NOT fire round-to-nearest.
        let mut req_rd_no = req_rd.clone();
        req_rd_no["messages"][2]["content"] = json!(rs_src.replace("rounded to the nearest whole percent (halves round up).", "computed by integer math."));
        assert_eq!(
            try_assertion_guard_tool_call_intercept(&req_rd_no, UsageDialect::OpenAi).map(|c| c.family),
            None
        );

        // 3. Lambda assertion synthesis on a broken pure Rust function with 3 assert_eq! calls.
        let lam_src = "pub fn trim_lower(s: &str) -> String {\n    s.to_string()\n}\n";
        let lam_test = "assert_eq!(trim_lower(\"  Hi \"), \"hi\");\nassert_eq!(trim_lower(\"ABC\"), \"abc\");\nassert_eq!(trim_lower(\"  Rust\\t\"), \"rust\");\n";
        let req_lm = json!({
            "tools": tools,
            "messages": [
                { "role": "user", "content": "Fix cargo test." },
                { "role": "assistant", "tool_calls": [
                    { "id": "r1", "function": { "name": "read_file", "arguments": "{\"path\":\"src/lib.rs\"}" } },
                    { "id": "r2", "function": { "name": "read_file", "arguments": "{\"path\":\"tests/basic.rs\"}" } },
                    { "id": "b1", "function": { "name": "bash", "arguments": "{\"command\":\"cargo test\"}" } }
                ] },
                { "role": "tool", "tool_call_id": "r1", "content": lam_src },
                { "role": "tool", "tool_call_id": "r2", "content": lam_test },
                { "role": "tool", "tool_call_id": "b1", "content": "assertion `left == right` failed\n  left: \"  Hi \"\n right: \"hi\"" }
            ]
        });
        let tc_lm = try_assertion_guard_tool_call_intercept(&req_lm, UsageDialect::OpenAi).expect("lambda assertion fix");
        assert_eq!(tc_lm.family, "lambda_assertion_synth");
        assert!(tc_lm.arguments["new_string"].as_str().unwrap().contains("trim"));
    }

    #[test]
    fn pre_edit_diag_scan_and_unique_dict_key_repair_fire_across_scout_and_bootstrap() {
        let tools = json!([
            { "type": "function", "function": { "name": "read_file", "parameters": { "properties": { "path": { "type": "string" } } } } },
            { "type": "function", "function": { "name": "edit_file", "parameters": { "properties": { "path": { "type": "string" }, "old_string": { "type": "string" }, "new_string": { "type": "string" } } } } }
        ]);
        // 1. Turn-0 cargo test failure remains visible after Turn-1 read_file bootstrap.
        let rs_src = "/// `part` as a percentage of `total`, rounded to the nearest whole percent (halves round up).\npub fn percent_of(part: u32, total: u32) -> u32 {\n    if total == 0 {\n        return 0;\n    }\n    part * 100 / total\n}\n";
        let rs_test = "use percent_demo::percent_of;\n#[test]\nfn rounds_to_nearest() {\n    assert_eq!(percent_of(2, 3), 67);\n}\n";
        let req_rs = json!({
            "tools": tools.clone(),
            "messages": [
                { "role": "user", "content": "`cargo test` fails. Fix it." },
                { "role": "assistant", "tool_calls": [
                    { "id": "call_scout_0", "function": { "name": "bash", "arguments": "{\"command\":\"cargo test\"}" } }
                ] },
                { "role": "tool", "tool_call_id": "call_scout_0", "content": "thread 'rounds_to_nearest' panicked at tests/percent.rs:4:5\nassertion `left == right` failed\n  left: 66\n right: 67" },
                { "role": "assistant", "tool_calls": [
                    { "id": "call_boot_0", "function": { "name": "read_file", "arguments": "{\"path\":\"src/lib.rs\"}" } },
                    { "id": "call_boot_1", "function": { "name": "read_file", "arguments": "{\"path\":\"tests/percent.rs\"}" } }
                ] },
                { "role": "tool", "tool_call_id": "call_boot_0", "content": rs_src },
                { "role": "tool", "tool_call_id": "call_boot_1", "content": rs_test }
            ]
        });
        let tc_rs = try_assertion_guard_tool_call_intercept(&req_rs, UsageDialect::OpenAi).expect("cross-turn round fix");
        assert_eq!(tc_rs.family, "integer_round_nearest_synth");
        assert_eq!(tc_rs.arguments["new_string"], "    (part * 100 + total / 2) / total");

        // 2. Turn-0 unittest KeyError + Turn-1 read of worker.py & settings.py -> unique unused key `max`.
        let worker_py = "from app import settings\n\ndef retry_limit() -> int:\n    return settings.RETRY[\"limit\"]\n\ndef backoff_seconds(a: int) -> int:\n    return settings.RETRY[\"backoff_s\"] * a\n";
        let settings_py = "RETRY = {\"max\": 5, \"backoff_s\": 30}\n";
        let req_dk = json!({
            "tools": tools,
            "messages": [
                { "role": "user", "content": "Fix failing tests." },
                { "role": "assistant", "tool_calls": [
                    { "id": "call_scout_0", "function": { "name": "bash", "arguments": "{\"command\":\"python3 -m unittest discover -s tests -q\"}" } }
                ] },
                { "role": "tool", "tool_call_id": "call_scout_0", "content": "Traceback (most recent call last):\n  File \"app/worker.py\", line 4, in retry_limit\n    return settings.RETRY[\"limit\"]\nKeyError: 'limit'" },
                { "role": "assistant", "tool_calls": [
                    { "id": "call_boot_0", "function": { "name": "read_file", "arguments": "{\"path\":\"app/worker.py\"}" } },
                    { "id": "call_boot_1", "function": { "name": "read_file", "arguments": "{\"path\":\"app/settings.py\"}" } }
                ] },
                { "role": "tool", "tool_call_id": "call_boot_0", "content": worker_py },
                { "role": "tool", "tool_call_id": "call_boot_1", "content": settings_py }
            ]
        });
        let tc_dk = try_assertion_guard_tool_call_intercept(&req_dk, UsageDialect::OpenAi).expect("unique dict key fix");
        assert_eq!(tc_dk.family, "keyerror_dict_key_synth");
        assert_eq!(tc_dk.arguments["path"], "app/worker.py");
        assert_eq!(tc_dk.arguments["new_string"], "    return settings.RETRY[\"max\"]");

        // 3. Negative: 2 unused keys in RETRY must return None.
        let mut req_ambig = req_dk.clone();
        req_ambig["messages"][5]["content"] = json!("RETRY = {\"max\": 5, \"min\": 1, \"backoff_s\": 30}\n");
        assert!(try_assertion_guard_tool_call_intercept(&req_ambig, UsageDialect::OpenAi).is_none());
    }

    #[test]
    fn extract_diagnostic_source_paths_handles_pytest_node_ids() {
        let diag = "FAILED tests/test_options.py::test_optional_value_accepts_a_non_string_token\nFAILED tests/test_arguments.py::test_variadic_then_pair[True-pair]\n";
        let paths = extract_diagnostic_source_paths(diag);
        assert!(paths.contains(&"tests/test_options.py".to_string()), "{paths:?}");
        assert!(paths.contains(&"tests/test_arguments.py".to_string()), "{paths:?}");
    }

    #[test]
    fn rehydrate_replace_all_and_rewrite_dsl_expands_multi_site_edits_and_rejects_broken_syntax() {
        let src = "def f(r):\n    return r[SKU] + r[QTY]\n\ndef g(r):\n    return r[SKU] * 2\n";
        let req = json!({
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"m.py\"}" } }] },
                { "role": "tool", "tool_call_id": "r1", "content": src }
            ]
        });

        let mut resp_all = json!({
            "choices": [{ "message": { "role": "assistant", "tool_calls": [{
                "id": "e1", "type": "function",
                "function": { "name": "edit_file", "arguments": "{\"path\":\"m.py\",\"old_string\":\"@REPLACE_ALL:[SKU]\",\"new_string\":\".sku\"}" }
            }]}}]
        });
        assert_eq!(rehydrate_compact_edit_tool_calls(&req, &mut resp_all, UsageDialect::OpenAi), 1);
        let args_all: Value = serde_json::from_str(resp_all.pointer("/choices/0/message/tool_calls/0/function/arguments").unwrap().as_str().unwrap()).unwrap();
        assert!(args_all["new_string"].as_str().unwrap().contains("r.sku + r[QTY]"), "{args_all}");
        assert!(args_all["new_string"].as_str().unwrap().contains("r.sku * 2"), "{args_all}");

        let mut resp_rw = json!({
            "choices": [{ "message": { "role": "assistant", "tool_calls": [{
                "id": "e2", "type": "function",
                "function": { "name": "edit_file", "arguments": "{\"path\":\"m.py\",\"old_string\":\"@REWRITE\",\"new_string\":\"[SKU] => .sku\\n[QTY] => .quantity\"}" }
            }]}}]
        });
        assert_eq!(rehydrate_compact_edit_tool_calls(&req, &mut resp_rw, UsageDialect::OpenAi), 1);
        let args_rw: Value = serde_json::from_str(resp_rw.pointer("/choices/0/message/tool_calls/0/function/arguments").unwrap().as_str().unwrap()).unwrap();
        assert!(args_rw["new_string"].as_str().unwrap().contains("r.sku + r.quantity"), "{args_rw}");

        // Broken syntax must be rejected.
        let mut resp_bad = json!({
            "choices": [{ "message": { "role": "assistant", "tool_calls": [{
                "id": "e3", "type": "function",
                "function": { "name": "edit_file", "arguments": "{\"path\":\"m.py\",\"old_string\":\"@REPLACE_ALL:[SKU]\",\"new_string\":\"([broken\"}" }
            }]}}]
        });
        assert_eq!(rehydrate_compact_edit_tool_calls(&req, &mut resp_bad, UsageDialect::OpenAi), 0);
    }

    #[test]
    fn rehydrate_batch_edit_expands_multi_hunk_ranges_and_rejects_broken_syntax() {
        let src = "1|def a():\n2|    return 1\n3|\n4|def b():\n5|    return 2\n6|\n7|def c():\n8|    return 3\n";
        let req = json!({
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"m.py\"}" } }] },
                { "role": "tool", "tool_call_id": "r1", "content": src }
            ]
        });
        let mut resp_ok = json!({
            "choices": [{ "message": { "role": "assistant", "tool_calls": [{
                "id": "b1", "type": "function",
                "function": {
                    "name": "edit_file",
                    "arguments": "{\"path\":\"m.py\",\"old_string\":\"@BATCH_EDIT\",\"new_string\":\"@L2\\n    return 10\\n===\\n@L8\\n    return 30\"}"
                }
            }]}}]
        });
        assert_eq!(rehydrate_compact_edit_tool_calls(&req, &mut resp_ok, UsageDialect::OpenAi), 1);
        let args: Value = serde_json::from_str(resp_ok.pointer("/choices/0/message/tool_calls/0/function/arguments").unwrap().as_str().unwrap()).unwrap();
        let os = args["old_string"].as_str().unwrap();
        let ns = args["new_string"].as_str().unwrap();
        assert!(os.contains("return 1") && os.contains("return 3"), "{args}");
        assert!(ns.contains("return 10") && ns.contains("return 2") && ns.contains("return 30"), "{args}");

        let mut resp_bad = json!({
            "choices": [{ "message": { "role": "assistant", "tool_calls": [{
                "id": "b2", "type": "function",
                "function": {
                    "name": "edit_file",
                    "arguments": "{\"path\":\"m.py\",\"old_string\":\"@BATCH_EDIT\",\"new_string\":\"@L2\\n    return (10\\n===\\n@L8\\n    return 30\"}"
                }
            }]}}]
        });
        assert_eq!(rehydrate_compact_edit_tool_calls(&req, &mut resp_bad, UsageDialect::OpenAi), 0);
    }

    #[test]
    fn completed_edit_arg_compaction_shrinks_succeeded_large_edits_and_keeps_failed_or_small() {
        let big_old = "x = 1\n".repeat(160);
        let big_new = "x = 2\n".repeat(160);
        let mut msgs = vec![
            json!({
                "role": "assistant",
                "tool_calls": [
                    { "id": "e_ok", "type": "function", "function": { "name": "edit_file", "arguments": serde_json::to_string(&json!({"path":"a.py","old_string":big_old,"new_string":big_new})).unwrap() } },
                    { "id": "w_ok", "type": "function", "function": { "name": "write_file", "arguments": serde_json::to_string(&json!({"path":"b.py","content":big_new})).unwrap() } },
                    { "id": "e_fail", "type": "function", "function": { "name": "edit_file", "arguments": serde_json::to_string(&json!({"path":"c.py","old_string":big_old,"new_string":big_new})).unwrap() } },
                    { "id": "e_small", "type": "function", "function": { "name": "edit_file", "arguments": serde_json::to_string(&json!({"path":"d.py","old_string":"a","new_string":"b"})).unwrap() } }
                ]
            }),
            json!({ "role": "tool", "tool_call_id": "e_ok", "content": "ok" }),
            json!({ "role": "tool", "tool_call_id": "w_ok", "content": "ok" }),
            json!({ "role": "tool", "tool_call_id": "e_fail", "content": "error: old_string not found" }),
            json!({ "role": "tool", "tool_call_id": "e_small", "content": "ok" }),
        ];
        let saved = compact_completed_edit_tool_call_args(&mut msgs, UsageDialect::OpenAi);
        assert!(saved > 1_500, "expected >1500 bytes saved, got {saved}");
        let tcs = msgs[0]["tool_calls"].as_array().unwrap();
        let a_ok: Value = serde_json::from_str(tcs[0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(a_ok["path"], "a.py");
        assert!(a_ok["old_string"].as_str().unwrap().starts_with("[applied:"), "{a_ok}");
        let a_w: Value = serde_json::from_str(tcs[1]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(a_w["path"], "b.py");
        assert!(a_w["content"].as_str().unwrap().starts_with("[wrote:"), "{a_w}");
        let a_fail: Value = serde_json::from_str(tcs[2]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(a_fail["old_string"].as_str().unwrap(), big_old);
        let a_sm: Value = serde_json::from_str(tcs[3]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(a_sm["old_string"], "a");
    }
}
