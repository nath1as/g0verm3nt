//! v8 structural API breakthroughs (strictly volatile RAM, `#![forbid(unsafe_code)]`):
//! 1. In-RAM virtual tool execution (`try_execute_virtual_tool_calls`, `append_virtual_tool_exchange`)
//! 2. Sampler-enforced `@L` compact edit schema (`enforce_fast_compact_edit_schema`)
//! 3. Shadow-verified observational equivalence (`ShadowEquivalenceTracker`, `are_responses_observationally_equivalent`)
//! 4. Zero-knowledge client-keyed delta wire transport (`EncryptedDeltaStore`)

use std::collections::BTreeMap;
use std::sync::Mutex;

use aessence::code_epistemology::verify_completion_against_context;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::api_limits::rehydrate_compact_edit_tool_calls;
use crate::openai_proxy::UsageDialect;
use crate::proxy_accel::find_all_file_contents_in_history_with_last;

/// Maximum internal virtual tool round-trips executed inside a single HTTP request.
pub const MAX_VIRTUAL_TOOL_HOPS: usize = 2;
/// Maximum lines returned by a single in-RAM virtual `read_file` call.
const MAX_VIRTUAL_READ_LINES: usize = 400;
/// Maximum matching lines returned by a single in-RAM virtual `grep` call.
const MAX_VIRTUAL_GREP_MATCHES: usize = 100;

/// TTL (seconds) for encrypted volatile delta-wire session checkpoints.
pub const DELTA_TTL_SECS: u64 = 300;
/// Maximum number of encrypted delta checkpoints retained in volatile RAM.
pub const MAX_DELTA_ENTRIES: usize = 256;
/// Minimum required byte length for client-supplied `X-Agd-Session-Key`.
pub const MIN_SESSION_KEY_LEN: usize = 16;

/// Output of one read-only tool call satisfied purely in volatile RAM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VirtualToolResult {
    pub call_id: String,
    pub tool_name: String,
    pub output: String,
}

#[derive(Clone, Debug)]
struct ExtractedCall {
    call_id: String,
    name: String,
    args: serde_json::Map<String, Value>,
}

fn is_read_tool(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "read_file" | "read" | "view_file" | "get_file" | "open_file"
    )
}

fn is_grep_tool(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "grep" | "rg" | "search" | "grep_search"
    )
}

fn is_edit_tool(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "edit_file" | "str_replace_editor" | "replace_in_file" | "edit"
    )
}

fn is_exec_tool(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "bash" | "shell" | "run_command"
    )
}

fn is_mutating_or_exec_tool(name: &str) -> bool {
    is_edit_tool(name)
        || is_exec_tool(name)
        || matches!(
            name.to_ascii_lowercase().as_str(),
            "write_file" | "apply_patch" | "write"
        )
}

fn normalize_path(p: &str) -> &str {
    p.strip_prefix("./").unwrap_or(p)
}

fn arg_str<'a>(args: &'a serde_json::Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| args.get(*k).and_then(Value::as_str))
}

fn arg_usize(args: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<usize> {
    keys.iter()
        .find_map(|k| args.get(*k).and_then(Value::as_u64))
        .map(|v| v as usize)
}

fn extract_response_calls(resp_json: &Value, dialect: UsageDialect) -> Option<Vec<ExtractedCall>> {
    let mut out = Vec::new();
    match dialect {
        UsageDialect::OpenAi => {
            let tcs = resp_json
                .pointer("/choices/0/message/tool_calls")
                .and_then(Value::as_array)?;
            for (idx, tc) in tcs.iter().enumerate() {
                let id = tc
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("vcall_{idx}"));
                let name = tc.pointer("/function/name").and_then(Value::as_str)?;
                let raw_args = tc
                    .pointer("/function/arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("{}");
                let parsed: Value = serde_json::from_str(raw_args).ok()?;
                let obj = parsed.as_object()?.clone();
                out.push(ExtractedCall {
                    call_id: id,
                    name: name.to_string(),
                    args: obj,
                });
            }
        }
        UsageDialect::Anthropic => {
            let blocks = resp_json.get("content").and_then(Value::as_array)?;
            for (idx, b) in blocks.iter().enumerate() {
                if b.get("type").and_then(Value::as_str) != Some("tool_use") {
                    continue;
                }
                let id = b
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("vcall_{idx}"));
                let name = b.get("name").and_then(Value::as_str)?;
                let obj = b.get("input")?.as_object()?.clone();
                out.push(ExtractedCall {
                    call_id: id,
                    name: name.to_string(),
                    args: obj,
                });
            }
        }
        UsageDialect::OpenAiResponses => {
            let items = resp_json.get("output").and_then(Value::as_array)?;
            for (idx, it) in items.iter().enumerate() {
                if it.get("type").and_then(Value::as_str) != Some("function_call") {
                    continue;
                }
                let id = it
                    .get("call_id")
                    .or_else(|| it.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("vcall_{idx}"));
                let name = it.get("name").and_then(Value::as_str)?;
                let raw_args = it
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("{}");
                let parsed: Value = serde_json::from_str(raw_args).ok()?;
                let obj = parsed.as_object()?.clone();
                out.push(ExtractedCall {
                    call_id: id,
                    name: name.to_string(),
                    args: obj,
                });
            }
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

fn item_mentions_path_read(item: &Value, target_norm: &str) -> bool {
    if let Some(tcs) = item.get("tool_calls").and_then(Value::as_array) {
        for tc in tcs {
            let name = tc
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            if is_read_tool(name)
                && let Some(raw) = tc.pointer("/function/arguments").and_then(Value::as_str)
                && let Ok(v) = serde_json::from_str::<Value>(raw)
                && let Some(p) = v
                    .as_object()
                    .and_then(|o| arg_str(o, &["path", "file_path", "filename"]))
                && normalize_path(p) == target_norm
            {
                return true;
            }
        }
    }
    if let Some(blocks) = item.get("content").and_then(Value::as_array) {
        for b in blocks {
            if b.get("type").and_then(Value::as_str) == Some("tool_use")
                && is_read_tool(b.get("name").and_then(Value::as_str).unwrap_or(""))
                && let Some(p) = b
                    .get("input")
                    .and_then(Value::as_object)
                    .and_then(|o| arg_str(o, &["path", "file_path", "filename"]))
                && normalize_path(p) == target_norm
            {
                return true;
            }
        }
    }
    if item.get("type").and_then(Value::as_str) == Some("function_call")
        && is_read_tool(item.get("name").and_then(Value::as_str).unwrap_or(""))
        && let Some(raw) = item.get("arguments").and_then(Value::as_str)
        && let Ok(v) = serde_json::from_str::<Value>(raw)
        && let Some(p) = v
            .as_object()
            .and_then(|o| arg_str(o, &["path", "file_path", "filename"]))
        && normalize_path(p) == target_norm
    {
        return true;
    }
    false
}

fn item_has_mutating_call(item: &Value) -> bool {
    if let Some(tcs) = item.get("tool_calls").and_then(Value::as_array)
        && tcs.iter().any(|tc| {
            is_mutating_or_exec_tool(
                tc.pointer("/function/name")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            )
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

fn item_contains_text(item: &Value, needle: &str) -> bool {
    if let Some(s) = item.get("content").and_then(Value::as_str)
        && s.contains(needle)
    {
        return true;
    }
    if let Some(s) = item.get("output").and_then(Value::as_str)
        && s.contains(needle)
    {
        return true;
    }
    if let Some(blocks) = item.get("content").and_then(Value::as_array) {
        for b in blocks {
            if b.get("text")
                .and_then(Value::as_str)
                .is_some_and(|s| s.contains(needle))
                || b.get("content")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.contains(needle))
            {
                return true;
            }
        }
    }
    false
}

fn latest_unmodified_file(req_json: &Value, dialect: UsageDialect, path: &str) -> Option<String> {
    let copies = find_all_file_contents_in_history_with_last(req_json, dialect, path, true);
    let content = copies.first()?.clone();
    if content.is_empty() {
        return None;
    }
    let items = match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array)?,
        _ => req_json.get("messages").and_then(Value::as_array)?,
    };
    let target_norm = normalize_path(path);
    let mut last_read_idx: Option<usize> = None;
    let mut last_mut_idx: Option<usize> = None;
    for (idx, item) in items.iter().enumerate() {
        if item_mentions_path_read(item, target_norm) || item_contains_text(item, target_norm) {
            last_read_idx = Some(idx);
        }
        if item_has_mutating_call(item) {
            last_mut_idx = Some(idx);
        }
    }
    // If a mutating/exec tool call happened after the last appearance/read of this file,
    // bail out so the harness reads real disk state.
    if let Some(m) = last_mut_idx
        && last_read_idx.is_none_or(|r| m > r)
    {
        return None;
    }
    Some(content)
}

fn strip_existing_line_prefix(line: &str) -> &str {
    let trimmed = line.trim_start();
    if let Some((num, rest)) = trimmed
        .split_once(':')
        .or_else(|| trimmed.split_once('|'))
        && !num.is_empty()
        && num.bytes().all(|b| b.is_ascii_digit())
        && (rest.starts_with(' ') || rest.starts_with('\t') || rest.is_empty())
    {
        return rest.strip_prefix(' ').unwrap_or(rest);
    }
    line
}

fn exec_virtual_read(content: &str, args: &serde_json::Map<String, Value>) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let start_1 = arg_usize(args, &["start", "start_line", "offset"])
        .unwrap_or(1)
        .max(1);
    let explicit_end = arg_usize(args, &["end", "end_line"]);
    let limit = arg_usize(args, &["limit", "count", "num_lines"]);
    let end_1 = explicit_end
        .or_else(|| limit.map(|n| start_1.saturating_add(n.saturating_sub(1))))
        .unwrap_or(lines.len())
        .min(lines.len());
    if start_1 > lines.len() {
        return "(end of file)".to_string();
    }
    let slice_end = end_1.min(start_1.saturating_add(MAX_VIRTUAL_READ_LINES - 1));
    let mut out = String::new();
    for (offset, line) in lines[start_1 - 1..slice_end].iter().enumerate() {
        let line_no = start_1 + offset;
        out.push_str(&format!("{line_no}: {}\n", strip_existing_line_prefix(line)));
    }
    if slice_end < end_1 {
        out.push_str("... [truncated]\n");
    }
    out
}

fn exec_virtual_grep(
    path: &str,
    content: &str,
    args: &serde_json::Map<String, Value>,
) -> Option<String> {
    let pattern = arg_str(args, &["pattern", "query"])?;
    if pattern.is_empty() {
        return None;
    }
    let ignore_case = args
        .get("case_insensitive")
        .or_else(|| args.get("ignore_case"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pat_lower = ignore_case.then(|| pattern.to_ascii_lowercase());
    let mut matches = Vec::new();
    for (idx, line) in content.lines().enumerate() {
        let clean = strip_existing_line_prefix(line);
        let hit = if let Some(ref pl) = pat_lower {
            clean.to_ascii_lowercase().contains(pl.as_str())
        } else {
            clean.contains(pattern)
        };
        if hit {
            matches.push(format!("{path}:{}: {clean}", idx + 1));
            if matches.len() >= MAX_VIRTUAL_GREP_MATCHES {
                matches.push("... [truncated]".to_string());
                break;
            }
        }
    }
    if matches.is_empty() {
        Some("(no matches)".to_string())
    } else {
        Some(matches.join("\n"))
    }
}

/// 1. In-RAM virtual tool execution (`X-Agd-Virtual-Tools: true`).
///
/// Satisfies read-only `read_file`/`view_file` and `grep`/`rg`/`search` calls purely from
/// already-present, unmodified in-history files in volatile RAM. Returns `None` if there are
/// zero tool calls, or if **any** call in the turn is mutating/unsupported/targeting a stale file.
pub fn try_execute_virtual_tool_calls(
    req_json: &Value,
    resp_json: &Value,
    dialect: UsageDialect,
) -> Option<Vec<VirtualToolResult>> {
    let calls = extract_response_calls(resp_json, dialect)?;
    let mut results = Vec::with_capacity(calls.len());
    for call in calls {
        let path = arg_str(&call.args, &["path", "file_path", "filename"])?;
        if path.is_empty() {
            return None;
        }
        let content = latest_unmodified_file(req_json, dialect, path)?;
        let output = if is_read_tool(&call.name) {
            exec_virtual_read(&content, &call.args)
        } else if is_grep_tool(&call.name) {
            exec_virtual_grep(path, &content, &call.args)?
        } else {
            return None;
        };
        results.push(VirtualToolResult {
            call_id: call.call_id,
            tool_name: call.name,
            output,
        });
    }
    Some(results)
}

/// Append a completed virtual tool call/result exchange onto `req_json` for an internal hop.
pub fn append_virtual_tool_exchange(
    req_json: &mut Value,
    resp_json: &Value,
    results: &[VirtualToolResult],
    dialect: UsageDialect,
) -> bool {
    if results.is_empty() {
        return false;
    }
    match dialect {
        UsageDialect::OpenAi => {
            let Some(asst_msg) = resp_json.pointer("/choices/0/message").cloned() else {
                return false;
            };
            let Some(Value::Array(msgs)) = req_json.get_mut("messages") else {
                return false;
            };
            msgs.push(asst_msg);
            for r in results {
                msgs.push(json!({
                    "role": "tool",
                    "tool_call_id": r.call_id,
                    "name": r.tool_name,
                    "content": r.output,
                }));
            }
            true
        }
        UsageDialect::Anthropic => {
            let Some(content) = resp_json.get("content").cloned() else {
                return false;
            };
            let Some(Value::Array(msgs)) = req_json.get_mut("messages") else {
                return false;
            };
            msgs.push(json!({ "role": "assistant", "content": content }));
            let blocks: Vec<Value> = results
                .iter()
                .map(|r| {
                    json!({
                        "type": "tool_result",
                        "tool_use_id": r.call_id,
                        "content": r.output,
                    })
                })
                .collect();
            msgs.push(json!({ "role": "user", "content": blocks }));
            true
        }
        UsageDialect::OpenAiResponses => {
            let Some(out_items) = resp_json.get("output").and_then(Value::as_array) else {
                return false;
            };
            let fcs: Vec<Value> = out_items
                .iter()
                .filter(|it| it.get("type").and_then(Value::as_str) == Some("function_call"))
                .cloned()
                .collect();
            if fcs.is_empty() {
                return false;
            }
            let Some(Value::Array(input)) = req_json.get_mut("input") else {
                return false;
            };
            for fc in fcs {
                input.push(fc);
            }
            for r in results {
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": r.call_id,
                    "output": r.output,
                }));
            }
            true
        }
    }
}

fn history_has_file_for_compact_edit(req_json: &Value, dialect: UsageDialect) -> bool {
    let items = match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array),
        _ => req_json.get("messages").and_then(Value::as_array),
    };
    let Some(items) = items else {
        return false;
    };
    for item in items {
        if (item.get("role").and_then(Value::as_str) == Some("tool")
            || item.get("type").and_then(Value::as_str) == Some("function_call_output"))
            && item
                .get("content")
                .or_else(|| item.get("output"))
                .and_then(Value::as_str)
                .is_some_and(|s| s.lines().count() >= 2 && s.len() >= 24)
        {
            return true;
        }
        if let Some(s) = item.get("content").and_then(Value::as_str)
            && (s.contains("```") || (s.lines().count() >= 3 && s.contains("1: ")))
        {
            return true;
        }
        if let Some(blocks) = item.get("content").and_then(Value::as_array) {
            for b in blocks {
                if b.get("type").and_then(Value::as_str) == Some("tool_result")
                    && b.get("content")
                        .and_then(Value::as_str)
                        .is_some_and(|s| s.lines().count() >= 2 && s.len() >= 24)
                {
                    return true;
                }
                if b.get("type").and_then(Value::as_str) == Some("text")
                    && b.get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|s| s.contains("```"))
                {
                    return true;
                }
            }
        }
    }
    false
}

/// 2. Sampler-enforced `@L` compact edit schema for fast endpoints (`llama-server`/vLLM/SGLang).
///
/// Tightens `old_string`/`old_str`/`old_text`/`target` on edit tools to match
/// `^@L[0-9]+(-L[0-9]+)?$` when at least one file/code block is already present in history.
pub fn enforce_fast_compact_edit_schema(req_json: &mut Value, dialect: UsageDialect) -> usize {
    if !history_has_file_for_compact_edit(req_json, dialect) {
        return 0;
    }
    let Some(Value::Array(tools)) = req_json.get_mut("tools") else {
        return 0;
    };
    let mut updated = 0usize;
    for tool in tools {
        let (name_opt, props_opt) = match dialect {
            UsageDialect::OpenAi => (
                tool.pointer("/function/name")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                tool.pointer_mut("/function/parameters/properties")
                    .and_then(Value::as_object_mut),
            ),
            UsageDialect::Anthropic => (
                tool.get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                tool.pointer_mut("/input_schema/properties")
                    .and_then(Value::as_object_mut),
            ),
            UsageDialect::OpenAiResponses => (
                tool.get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                tool.pointer_mut("/parameters/properties")
                    .and_then(Value::as_object_mut),
            ),
        };
        let Some(name) = name_opt else {
            continue;
        };
        if !is_edit_tool(&name) {
            continue;
        }
        let Some(props) = props_opt else {
            continue;
        };
        for key in ["old_string", "old_str", "old_text", "target"] {
            if let Some(prop_val) = props.get_mut(key) {
                *prop_val = json!({
                    "type": "string",
                    "pattern": "^@L[0-9]+(-L[0-9]+)?$",
                    "maxLength": 24,
                    "description": "Line range pointer @L<start>-L<end> from file in history"
                });
                updated += 1;
                break;
            }
        }
    }
    updated
}

/// Deterministic hash-based shadow sampling decision (`0.0..=1.0`).
pub fn should_shadow_sample(tenant_id: &str, req_body_hash: &[u8; 32], sample_rate: f64) -> bool {
    if !sample_rate.is_finite() || sample_rate <= 0.0 {
        return false;
    }
    if sample_rate >= 1.0 {
        return true;
    }
    let mut h = blake3::Hasher::new();
    h.update(b"agd-shadow-v1:");
    h.update(tenant_id.as_bytes());
    h.update(req_body_hash);
    let digest = h.finalize();
    let mut first8 = [0u8; 8];
    first8.copy_from_slice(&digest.as_bytes()[..8]);
    let frac = (u64::from_le_bytes(first8) as f64) / (u64::MAX as f64);
    frac < sample_rate
}

fn normalize_ws_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect()
}

fn extract_assistant_text(resp_json: &Value, dialect: UsageDialect) -> String {
    match dialect {
        UsageDialect::OpenAi => resp_json
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        UsageDialect::Anthropic => resp_json
            .get("content")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            })
            .and_then(|b| b.get("text").and_then(Value::as_str))
            .unwrap_or("")
            .to_string(),
        UsageDialect::OpenAiResponses => resp_json
            .get("output")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|i| i.get("type").and_then(Value::as_str) == Some("message"))
            })
            .and_then(|m| m.get("content").and_then(Value::as_array))
            .and_then(|c| c.first())
            .and_then(|b| b.get("text").and_then(Value::as_str))
            .unwrap_or("")
            .to_string(),
    }
}

fn extract_fenced_blocks(text: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut in_fence = false;
    let mut cur = String::new();
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            if in_fence {
                blocks.push(normalize_ws_lines(&cur).join("\n"));
                cur.clear();
                in_fence = false;
            } else {
                in_fence = true;
            }
            continue;
        }
        if in_fence {
            cur.push_str(line);
            cur.push('\n');
        }
    }
    blocks
}

fn canonical_edit_effect(
    req_json: &Value,
    dialect: UsageDialect,
    path: &str,
    old_s: &str,
    new_s: &str,
) -> Vec<String> {
    let copies = find_all_file_contents_in_history_with_last(req_json, dialect, path, true);
    if let Some(base) = copies.first()
        && !old_s.is_empty()
        && base.contains(old_s)
    {
        return normalize_ws_lines(&base.replacen(old_s, new_s, 1));
    }
    let mut fallback = normalize_ws_lines(old_s);
    fallback.push("---".to_string());
    fallback.extend(normalize_ws_lines(new_s));
    fallback
}

/// 3. Structural observational equivalence check between fast-tier and standard-tier responses.
///
/// Re-hydrates `@L` compact edit pointers on private clones before comparing post-patch files,
/// so a 4-token `@L` edit and an equivalent verbatim edit compare as equal.
pub fn are_responses_observationally_equivalent(
    req_json: &Value,
    fast_resp: &Value,
    std_resp: &Value,
    dialect: UsageDialect,
) -> bool {
    let mut fast_clone = fast_resp.clone();
    let mut std_clone = std_resp.clone();
    let _ = rehydrate_compact_edit_tool_calls(req_json, &mut fast_clone, dialect);
    let _ = rehydrate_compact_edit_tool_calls(req_json, &mut std_clone, dialect);

    let fast_calls = extract_response_calls(&fast_clone, dialect);
    let std_calls = extract_response_calls(&std_clone, dialect);
    match (fast_calls, std_calls) {
        (Some(fc), Some(sc)) => {
            if fc.len() != sc.len() {
                return false;
            }
            for (a, b) in fc.iter().zip(sc.iter()) {
                if !a.name.eq_ignore_ascii_case(&b.name) {
                    return false;
                }
                if is_edit_tool(&a.name) {
                    let pa = arg_str(&a.args, &["path", "file_path", "filename"]).unwrap_or("");
                    let pb = arg_str(&b.args, &["path", "file_path", "filename"]).unwrap_or("");
                    if normalize_path(pa) != normalize_path(pb) {
                        return false;
                    }
                    let oa = arg_str(&a.args, &["old_string", "old_str", "old_text", "target"])
                        .unwrap_or("");
                    let ob = arg_str(&b.args, &["old_string", "old_str", "old_text", "target"])
                        .unwrap_or("");
                    let na =
                        arg_str(&a.args, &["new_string", "new_str", "new_text", "replacement"])
                            .unwrap_or("");
                    let nb =
                        arg_str(&b.args, &["new_string", "new_str", "new_text", "replacement"])
                            .unwrap_or("");
                    let ea = canonical_edit_effect(req_json, dialect, pa, oa, na);
                    let eb = canonical_edit_effect(req_json, dialect, pb, ob, nb);
                    if ea != eb {
                        return false;
                    }
                } else if is_exec_tool(&a.name) {
                    let ca = arg_str(&a.args, &["command", "cmd", "CommandLine"])
                        .unwrap_or("")
                        .trim();
                    let cb = arg_str(&b.args, &["command", "cmd", "CommandLine"])
                        .unwrap_or("")
                        .trim();
                    if ca != cb {
                        return false;
                    }
                } else if is_read_tool(&a.name) {
                    let pa = arg_str(&a.args, &["path", "file_path", "filename"]).unwrap_or("");
                    let pb = arg_str(&b.args, &["path", "file_path", "filename"]).unwrap_or("");
                    if normalize_path(pa) != normalize_path(pb) {
                        return false;
                    }
                    if arg_usize(&a.args, &["start", "start_line", "offset"])
                        != arg_usize(&b.args, &["start", "start_line", "offset"])
                        || arg_usize(&a.args, &["end", "end_line"])
                            != arg_usize(&b.args, &["end", "end_line"])
                    {
                        return false;
                    }
                } else if a.args != b.args {
                    return false;
                }
            }
            true
        }
        (None, None) => {
            let ta = extract_assistant_text(&fast_clone, dialect);
            let tb = extract_assistant_text(&std_clone, dialect);
            let ba = extract_fenced_blocks(&ta);
            let bb = extract_fenced_blocks(&tb);
            if !ba.is_empty() && !bb.is_empty() {
                if ba == bb {
                    return true;
                }
                if verify_completion_against_context(&ta, &[]).ok
                    && verify_completion_against_context(&tb, &[]).ok
                    && ba.len() == bb.len()
                {
                    let headers_match = ba.iter().zip(bb.iter()).all(|(x, y)| {
                        let hx = x
                            .lines()
                            .find(|l| {
                                l.contains("fn ") || l.contains("def ") || l.contains("function ")
                            });
                        let hy = y
                            .lines()
                            .find(|l| {
                                l.contains("fn ") || l.contains("def ") || l.contains("function ")
                            });
                        hx.is_some() && hx == hy && x == y
                    });
                    return headers_match;
                }
                return false;
            }
            let na: String = ta
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_ascii_lowercase();
            let nb: String = tb
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_ascii_lowercase();
            na == nb
        }
        _ => false,
    }
}

/// Strictly content-free per-tenant shadow equivalence counters (volatile RAM only).
#[derive(Default)]
pub struct ShadowEquivalenceTracker {
    tenants: Mutex<BTreeMap<String, (u64, u64)>>,
}

impl ShadowEquivalenceTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&self, tenant_id: &str, equivalent: bool) {
        let mut map = self.tenants.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(tenant_id.to_string()).or_insert((0, 0));
        entry.0 = entry.0.saturating_add(1);
        if equivalent {
            entry.1 = entry.1.saturating_add(1);
        }
    }

    pub fn summarize(&self, tenant_id: &str) -> (u64, u64) {
        let map = self.tenants.lock().unwrap_or_else(|e| e.into_inner());
        map.get(tenant_id).copied().unwrap_or((0, 0))
    }

    pub fn purge_tenant(&self, tenant_id: &str) {
        let mut map = self.tenants.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(tenant_id);
    }
}

/// Errors produced by [`EncryptedDeltaStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeltaError {
    InvalidSessionKey,
    BaseNotFoundOrExpired,
    AuthFailed,
    InvalidPayload(String),
}

struct EncryptedEntry {
    nonce: [u8; 12],
    ciphertext: Zeroizing<Vec<u8>>,
    expires_at: u64,
}

/// 4. Zero-knowledge client-keyed encrypted delta-wire store (strictly volatile RAM).
///
/// Each checkpoint is encrypted with AES-256-GCM under a key derived from the caller's
/// `X-Agd-Session-Key` and tenant ID. Without the caller's key header, even a raw RAM dump
/// contains only authenticated ciphertext.
pub struct EncryptedDeltaStore {
    entries: Mutex<BTreeMap<(String, String), EncryptedEntry>>,
    rng: SystemRandom,
}

impl Default for EncryptedDeltaStore {
    fn default() -> Self {
        Self::new()
    }
}

impl EncryptedDeltaStore {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(BTreeMap::new()),
            rng: SystemRandom::new(),
        }
    }

    fn derive_aead_key(tenant_id: &str, session_key: &str) -> Result<LessSafeKey, DeltaError> {
        if session_key.len() < MIN_SESSION_KEY_LEN {
            return Err(DeltaError::InvalidSessionKey);
        }
        let mut material = Zeroizing::new(Vec::with_capacity(tenant_id.len() + 1 + session_key.len()));
        material.extend_from_slice(tenant_id.as_bytes());
        material.push(b':');
        material.extend_from_slice(session_key.as_bytes());
        let raw_key = Zeroizing::new(blake3::derive_key("agd-zk-delta-wire-v1", &material));
        let unbound = UnboundKey::new(&AES_256_GCM, &raw_key[..])
            .map_err(|_| DeltaError::InvalidSessionKey)?;
        Ok(LessSafeKey::new(unbound))
    }

    fn aad_bytes(tenant_id: &str, digest: &str) -> Vec<u8> {
        format!("{tenant_id}|{digest}").into_bytes()
    }

    fn evict_expired_and_cap(map: &mut BTreeMap<(String, String), EncryptedEntry>, now_secs: u64) {
        map.retain(|_, v| v.expires_at >= now_secs);
        while map.len() >= MAX_DELTA_ENTRIES {
            let oldest = map
                .iter()
                .min_by_key(|(_, v)| v.expires_at)
                .map(|(k, _)| k.clone());
            if let Some(k) = oldest {
                map.remove(&k);
            } else {
                break;
            }
        }
    }

    /// Encrypt and store a base session JSON object; returns `(session_digest, encrypted_bytes)`.
    pub fn put_session(
        &self,
        tenant_id: &str,
        session_key: &str,
        base_json: &Value,
        now_secs: u64,
    ) -> Result<(String, usize), DeltaError> {
        if !base_json.is_object() {
            return Err(DeltaError::InvalidPayload(
                "session payload must be a JSON object".to_string(),
            ));
        }
        let key = Self::derive_aead_key(tenant_id, session_key)?;
        let mut plaintext = Zeroizing::new(
            serde_json::to_vec(base_json)
                .map_err(|e| DeltaError::InvalidPayload(e.to_string()))?,
        );
        let mut nonce_bytes = [0u8; 12];
        self.rng
            .fill(&mut nonce_bytes)
            .map_err(|_| DeltaError::InvalidPayload("rng failure".to_string()))?;

        // Domain-separated opaque digest bound to tenant + nonce + payload (prevents cross-tenant equality leak).
        let mut dh = blake3::Hasher::new();
        dh.update(b"agd-delta-id:");
        dh.update(tenant_id.as_bytes());
        dh.update(&nonce_bytes);
        dh.update(&plaintext);
        let digest = dh.finalize().to_hex()[..32].to_string();

        let aad_buf = Self::aad_bytes(tenant_id, &digest);
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        key.seal_in_place_append_tag(nonce, Aad::from(&aad_buf), &mut *plaintext)
            .map_err(|_| DeltaError::InvalidPayload("aead encrypt failed".to_string()))?;
        let enc_len = plaintext.len();

        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        Self::evict_expired_and_cap(&mut map, now_secs);
        map.insert(
            (tenant_id.to_string(), digest.clone()),
            EncryptedEntry {
                nonce: nonce_bytes,
                ciphertext: plaintext,
                expires_at: now_secs.saturating_add(DELTA_TTL_SECS),
            },
        );
        Ok((digest, enc_len))
    }

    /// Decrypt `base_digest`, merge `delta_json` onto it, store the new encrypted checkpoint,
    /// and return `(merged_request_json, next_digest)`.
    pub fn expand_and_advance(
        &self,
        tenant_id: &str,
        session_key: &str,
        base_digest: &str,
        delta_json: &Value,
        now_secs: u64,
    ) -> Result<(Value, String), DeltaError> {
        if !delta_json.is_object() {
            return Err(DeltaError::InvalidPayload(
                "delta payload must be a JSON object".to_string(),
            ));
        }
        let key = Self::derive_aead_key(tenant_id, session_key)?;
        let (nonce_bytes, mut ct_copy) = {
            let map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = map.get(&(tenant_id.to_string(), base_digest.to_string())) else {
                return Err(DeltaError::BaseNotFoundOrExpired);
            };
            if now_secs > entry.expires_at {
                return Err(DeltaError::BaseNotFoundOrExpired);
            }
            (entry.nonce, Zeroizing::new(entry.ciphertext.to_vec()))
        };

        let aad_buf = Self::aad_bytes(tenant_id, base_digest);
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let pt_slice = key
            .open_in_place(nonce, Aad::from(&aad_buf), &mut ct_copy)
            .map_err(|_| DeltaError::AuthFailed)?;
        let mut merged: Value = serde_json::from_slice(pt_slice)
            .map_err(|e| DeltaError::InvalidPayload(e.to_string()))?;

        let Some(merged_obj) = merged.as_object_mut() else {
            return Err(DeltaError::InvalidPayload("stored base not an object".to_string()));
        };
        let Some(delta_obj) = delta_json.as_object() else {
            return Err(DeltaError::InvalidPayload("delta not an object".to_string()));
        };

        let mut merged_messages = false;
        let mut merged_input = false;
        if let Some(Value::Array(d_msgs)) = delta_obj.get("messages")
            && let Some(Value::Array(b_msgs)) = merged_obj.get_mut("messages")
        {
            b_msgs.extend(d_msgs.iter().cloned());
            merged_messages = true;
        } else if let Some(Value::Array(d_in)) = delta_obj.get("input")
            && let Some(Value::Array(b_in)) = merged_obj.get_mut("input")
        {
            b_in.extend(d_in.iter().cloned());
            merged_input = true;
        }

        for (k, v) in delta_obj {
            if (k == "messages" && merged_messages) || (k == "input" && merged_input) {
                continue;
            }
            merged_obj.insert(k.clone(), v.clone());
        }

        let (next_digest, _) = self.put_session(tenant_id, session_key, &merged, now_secs)?;
        Ok((merged, next_digest))
    }

    /// Purge every encrypted checkpoint belonging to `tenant_id` (T5 delete guarantee).
    pub fn purge_tenant(&self, tenant_id: &str) {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|(t, _), _| t != tenant_id);
    }

    #[cfg(test)]
    fn raw_ciphertext_for(&self, tenant_id: &str, digest: &str) -> Option<Vec<u8>> {
        let map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&(tenant_id.to_string(), digest.to_string()))
            .map(|e| e.ciphertext.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_read_and_grep_execute_in_ram_and_bail_on_modified_or_mixed() {
        let req = json!({
            "messages": [
                {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "r1",
                        "function": { "name": "read_file", "arguments": "{\"path\":\"src/lib.rs\"}" }
                    }]
                },
                {
                    "role": "tool",
                    "content": "pub fn alpha() -> i32 {\n    1\n}\npub fn beta() -> i32 {\n    2\n}\n"
                }
            ]
        });
        let read_resp = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [
                        { "id": "r2", "function": { "name": "read_file", "arguments": "{\"path\":\"src/lib.rs\",\"start\":4,\"end\":6}" } },
                        { "id": "g1", "function": { "name": "grep", "arguments": "{\"path\":\"src/lib.rs\",\"pattern\":\"alpha\"}" } }
                    ]
                }
            }]
        });
        let res = try_execute_virtual_tool_calls(&req, &read_resp, UsageDialect::OpenAi).unwrap();
        assert_eq!(res.len(), 2);
        assert!(res[0].output.contains("4: pub fn beta()"));
        assert!(res[1].output.contains("src/lib.rs:1: pub fn alpha()"));

        let mut expanded = req.clone();
        assert!(append_virtual_tool_exchange(&mut expanded, &read_resp, &res, UsageDialect::OpenAi));
        assert_eq!(expanded["messages"].as_array().unwrap().len(), 5);

        // Mixed read + edit must bail out.
        let mixed = json!({
            "choices": [{
                "message": {
                    "tool_calls": [
                        { "id": "r3", "function": { "name": "read_file", "arguments": "{\"path\":\"src/lib.rs\"}" } },
                        { "id": "e1", "function": { "name": "edit_file", "arguments": "{\"path\":\"src/lib.rs\",\"old_string\":\"1\",\"new_string\":\"3\"}" } }
                    ]
                }
            }]
        });
        assert!(try_execute_virtual_tool_calls(&req, &mixed, UsageDialect::OpenAi).is_none());

        // Modified file (mutating tool call after read) must bail out.
        let mut stale_req = req;
        stale_req["messages"].as_array_mut().unwrap().push(json!({
            "role": "assistant",
            "tool_calls": [{ "id": "e0", "function": { "name": "edit_file", "arguments": "{\"path\":\"src/lib.rs\",\"old_string\":\"1\",\"new_string\":\"9\"}" } }]
        }));
        assert!(try_execute_virtual_tool_calls(&stale_req, &read_resp, UsageDialect::OpenAi).is_none());
    }

    #[test]
    fn enforce_fast_compact_edit_schema_tightens_only_when_file_present() {
        let mut no_file = json!({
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
            "messages": [{ "role": "user", "content": "Hi" }]
        });
        assert_eq!(enforce_fast_compact_edit_schema(&mut no_file, UsageDialect::OpenAi), 0);
        assert!(no_file.pointer("/tools/0/function/parameters/properties/old_string/pattern").is_none());

        let mut with_file = no_file;
        with_file["messages"].as_array_mut().unwrap().push(json!({
            "role": "tool",
            "content": "1: pub fn foo() {\n2:     println!(\"hi\");\n3: }\n"
        }));
        assert_eq!(enforce_fast_compact_edit_schema(&mut with_file, UsageDialect::OpenAi), 1);
        assert_eq!(
            with_file.pointer("/tools/0/function/parameters/properties/old_string/pattern").and_then(Value::as_str),
            Some("^@L[0-9]+(-L[0-9]+)?$")
        );
    }

    #[test]
    fn observational_equivalence_matches_compact_pointer_and_verbatim_edit() {
        let req = json!({
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r1", "function": { "name": "read_file", "arguments": "{\"path\":\"src/lib.rs\"}" } }] },
                { "role": "tool", "content": "pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n" }
            ]
        });
        let fast = json!({
            "choices": [{
                "message": {
                    "tool_calls": [{
                        "id": "e1",
                        "function": {
                            "name": "edit_file",
                            "arguments": "{\"path\":\"src/lib.rs\",\"old_string\":\"@L2\",\"new_string\":\"    a + b\"}"
                        }
                    }]
                }
            }]
        });
        let std_r = json!({
            "choices": [{
                "message": {
                    "tool_calls": [{
                        "id": "e2",
                        "function": {
                            "name": "edit_file",
                            "arguments": "{\"path\":\"src/lib.rs\",\"old_string\":\"    a - b\",\"new_string\":\"    a + b\"}"
                        }
                    }]
                }
            }]
        });
        let wrong = json!({
            "choices": [{
                "message": {
                    "tool_calls": [{
                        "id": "e3",
                        "function": {
                            "name": "edit_file",
                            "arguments": "{\"path\":\"src/lib.rs\",\"old_string\":\"    a - b\",\"new_string\":\"    a * b\"}"
                        }
                    }]
                }
            }]
        });
        assert!(are_responses_observationally_equivalent(&req, &fast, &std_r, UsageDialect::OpenAi));
        assert!(!are_responses_observationally_equivalent(&req, &fast, &wrong, UsageDialect::OpenAi));

        let tracker = ShadowEquivalenceTracker::new();
        tracker.record("t1", true);
        tracker.record("t1", false);
        assert_eq!(tracker.summarize("t1"), (2, 1));
        tracker.purge_tenant("t1");
        assert_eq!(tracker.summarize("t1"), (0, 0));
        assert!(!should_shadow_sample("t1", &[1u8; 32], 0.0));
        assert!(should_shadow_sample("t1", &[1u8; 32], 1.0));
    }

    #[test]
    fn encrypted_delta_store_hides_canary_enforces_key_and_purges() {
        let store = EncryptedDeltaStore::new();
        let key = "0123456789abcdef0123456789abcdef";
        let wrong_key = "fedcba9876543210fedcba9876543210";
        let canary = "CANARY_ZK_RAM_SECRET_9911";
        let base = json!({
            "model": "qwen4-35b-a3b",
            "tools": [{ "type": "function", "function": { "name": "read_file" } }],
            "messages": [{ "role": "user", "content": format!("Base context with {canary}") }]
        });
        let (d0, enc_len) = store.put_session("tenant-a", key, &base, 1_000).unwrap();
        assert!(enc_len > 16);

        // Plaintext canary must never appear inside stored encrypted bytes.
        let ct = store.raw_ciphertext_for("tenant-a", &d0).unwrap();
        assert!(!ct.windows(canary.len()).any(|w| w == canary.as_bytes()));

        // Wrong key and cross-tenant attempts must fail.
        let delta = json!({
            "messages": [{ "role": "user", "content": "Follow-up turn" }]
        });
        assert_eq!(
            store.expand_and_advance("tenant-a", wrong_key, &d0, &delta, 1_005),
            Err(DeltaError::AuthFailed)
        );
        assert_eq!(
            store.expand_and_advance("tenant-b", key, &d0, &delta, 1_005),
            Err(DeltaError::BaseNotFoundOrExpired)
        );
        assert_eq!(
            store.expand_and_advance("tenant-a", "short", &d0, &delta, 1_005),
            Err(DeltaError::InvalidSessionKey)
        );

        // Correct key expands and advances cleanly while keeping tools.
        let (merged, d1) = store
            .expand_and_advance("tenant-a", key, &d0, &delta, 1_010)
            .unwrap();
        assert_ne!(d0, d1);
        assert_eq!(merged["messages"].as_array().unwrap().len(), 2);
        assert_eq!(merged["tools"].as_array().unwrap().len(), 1);

        // Expiry check.
        assert_eq!(
            store.expand_and_advance("tenant-a", key, &d1, &delta, 1_010 + DELTA_TTL_SECS + 1),
            Err(DeltaError::BaseNotFoundOrExpired)
        );

        // T5 purge wipes tenant entries completely.
        store.purge_tenant("tenant-a");
        assert_eq!(
            store.expand_and_advance("tenant-a", key, &d1, &delta, 1_015),
            Err(DeltaError::BaseNotFoundOrExpired)
        );
    }
}
