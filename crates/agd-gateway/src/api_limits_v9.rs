//! v9 physical-limit API primitives (strictly volatile RAM, `#![forbid(unsafe_code)]`, zero new crates):
//! 1. Zero-schema GBNF line-patch wire (`try_prepare_gbnf_patch_request`, `translate_gbnf_response_to_tool_calls`)
//! 2. Automatic thinking suppression on `PureFast` turns (`apply_fast_no_think_controls`)
//! 3. Goal-conditioned live file slicing (`focus_slice_large_code_tools` via `extract_minimal_ground_slice`)
//! 4. Zero-token in-RAM structured & AST query intercept (`try_zero_token_history_query`)
//! 5. Compiled diagnostic automaton (`try_compiled_diagnostic_probe_intercept` via `DecisionTable::compile`)

use std::collections::{BTreeMap, BTreeSet};

use aessence::code_epistemology::extract_minimal_ground_slice;
use aessence::code_scope_polyglot::extract_polyglot_model;
use aessence::decision::DecisionTable;
use agd_runtime::gbnf_patch::{LINE_PATCH_GBNF, parse_line_patch_dsl};
use serde_json::{Value, json};

use crate::api_limits_v3::verify_semantic_draft;
use crate::jepa_router::{RequestFeatures, RoutingRegime};
use crate::openai_proxy::UsageDialect;
use crate::proxy_accel::{
    SynthesizedToolCall, find_all_file_contents_in_history_with_last, find_edit_tool_spec,
};

const MIN_FOCUS_SLICE_BYTES: usize = 2_000;
const MIN_FOCUS_SLICE_FNS: usize = 6;
const MIN_FOCUS_SLICE_OMITTED_FNS: usize = 4;
const MAX_ZERO_TOK_QUERY_CHARS: usize = 220;
const MAX_AUTOMATON_PROBES: usize = 8;

/// Saved OpenAI request context while zero-schema GBNF line-patch mode is active.
#[derive(Clone, Debug)]
pub struct GbnfPatchContext {
    pub orig_tools: Value,
    pub orig_tool_choice: Option<Value>,
    pub orig_messages: Value,
    pub orig_reasoning_effort: Option<Value>,
    pub injected_no_think: bool,
    pub edit_tool_name: String,
    pub path_key: String,
    pub old_key: String,
    pub new_key: String,
}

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

pub(crate) fn first_user_text(req_json: &Value, dialect: UsageDialect) -> Option<String> {
    let items = match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array)?,
        _ => req_json.get("messages").and_then(Value::as_array)?,
    };
    for item in items.iter() {
        if item.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        if let Some(s) = item.get("content").and_then(Value::as_str) {
            return Some(s.to_string());
        }
        if let Some(blocks) = item.get("content").and_then(Value::as_array) {
            let mut out = String::new();
            for b in blocks {
                if b.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(t) = b.get("text").and_then(Value::as_str)
                {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(t);
                }
            }
            if !out.is_empty() {
                return Some(out);
            }
        }
    }
    None
}

fn latest_user_text(req_json: &Value, dialect: UsageDialect) -> Option<String> {
    let items = match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array)?,
        _ => req_json.get("messages").and_then(Value::as_array)?,
    };
    for item in items.iter().rev() {
        if item.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        if let Some(s) = item.get("content").and_then(Value::as_str) {
            return Some(s.to_string());
        }
        if let Some(blocks) = item.get("content").and_then(Value::as_array) {
            let mut out = String::new();
            for b in blocks {
                if b.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(t) = b.get("text").and_then(Value::as_str)
                {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(t);
                }
            }
            if !out.is_empty() {
                return Some(out);
            }
        }
    }
    None
}

fn latest_tool_output_text(req_json: &Value, dialect: UsageDialect) -> Option<String> {
    let items = match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array)?,
        _ => req_json.get("messages").and_then(Value::as_array)?,
    };
    for item in items.iter().rev() {
        match dialect {
            UsageDialect::OpenAi => {
                if item.get("role").and_then(Value::as_str) == Some("tool")
                    && let Some(s) = item.get("content").and_then(Value::as_str)
                {
                    return Some(s.to_string());
                }
            }
            UsageDialect::Anthropic => {
                if let Some(blocks) = item.get("content").and_then(Value::as_array) {
                    for b in blocks.iter().rev() {
                        if b.get("type").and_then(Value::as_str) == Some("tool_result")
                            && let Some(s) = b.get("content").and_then(Value::as_str)
                        {
                            return Some(s.to_string());
                        }
                    }
                }
            }
            UsageDialect::OpenAiResponses => {
                if item.get("type").and_then(Value::as_str) == Some("function_call_output")
                    && let Some(s) = item.get("output").and_then(Value::as_str)
                {
                    return Some(s.to_string());
                }
            }
        }
    }
    None
}

fn collect_read_tool_paths(req_json: &Value, dialect: UsageDialect) -> Vec<(String, String)> {
    // Returns `(call_id, path)` in history order.
    let mut out = Vec::new();
    let Some(items) = (match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array),
        _ => req_json.get("messages").and_then(Value::as_array),
    }) else {
        return out;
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
                    out.push((id.to_string(), p));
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
                    out.push((id.to_string(), p));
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
            out.push((id.to_string(), p));
        }
    }
    out
}

fn has_edit_or_fix_intent(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "edit_file",
        "edit ",
        "replace ",
        "change ",
        "fix ",
        "patch ",
        "update ",
        "modify ",
        "rewrite ",
        "rename ",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

fn has_edit_or_code_synth_intent(req_json: &Value, dialect: UsageDialect) -> bool {
    let Some(user) = latest_user_text(req_json, dialect) else {
        return false;
    };
    let lower = user.to_ascii_lowercase();
    let explicit_readonly = [
        "do not edit",
        "do not modify",
        "without modifying",
        "without changing",
        "read-only",
        "answer only",
        "reply with",
    ]
    .iter()
    .any(|kw| lower.contains(kw));
    let strong_edit_verb = ["fix ", "implement ", "refactor ", "write a ", "write function"]
        .iter()
        .any(|kw| lower.contains(kw));
    if explicit_readonly && !strong_edit_verb {
        return false;
    }
    has_edit_or_fix_intent(&lower)
        || [
            "implement ",
            "write a ",
            "write function",
            "assert_eq!",
            "```",
            "refactor ",
            "debug ",
        ]
        .iter()
        .any(|kw| lower.contains(kw))
}

/// 1a. Zero-schema GBNF line-patch request transform (OpenAI Chat self-hosted endpoints).
///
/// Strips `tools[]` JSON schema entirely and attaches `LINE_PATCH_GBNF` when an edit turn
/// targets at least one code file already present in history.
pub fn try_prepare_gbnf_patch_request(req_json: &mut Value) -> Option<GbnfPatchContext> {
    let spec = find_edit_tool_spec(req_json)?;
    let user = latest_user_text(req_json, UsageDialect::OpenAi)?;
    if !has_edit_or_fix_intent(&user) {
        return None;
    }
    let read_paths = collect_read_tool_paths(req_json, UsageDialect::OpenAi);
    let has_code_file = read_paths.iter().any(|(_, p)| {
        is_code_ext(p)
            && !find_all_file_contents_in_history_with_last(req_json, UsageDialect::OpenAi, p, true)
                .is_empty()
    });
    if !has_code_file {
        return None;
    }

    let orig_tools = req_json.get("tools")?.clone();
    let orig_tool_choice = req_json.get("tool_choice").cloned();
    let orig_messages = req_json.get("messages")?.clone();
    let orig_reasoning_effort = req_json.get("reasoning_effort").cloned();
    let mut injected_no_think = false;

    let obj = req_json.as_object_mut()?;
    obj.remove("tools");
    obj.remove("tool_choice");
    obj.insert("grammar".to_string(), Value::String(LINE_PATCH_GBNF.to_string()));
    if !obj.contains_key("chat_template_kwargs") {
        obj.insert(
            "chat_template_kwargs".to_string(),
            json!({ "enable_thinking": false }),
        );
        // Qwen4 Jinja templates reject enable_thinking=false alongside reasoning_effort.
        obj.remove("reasoning_effort");
        injected_no_think = true;
    }

    let hint = "\nRespond ONLY with line patches in this exact format (using the 1-based line numbers shown above):\nF <path>\nL<line_no> <new_line>   (replace line)\nD<line_no>              (delete line)\nI<line_no> <new_line>   (insert after line; I0 = top)\nEND\n";
    let read_ids: BTreeSet<String> = read_paths.into_iter().map(|(id, _)| id).collect();
    if let Some(Value::Array(msgs)) = obj.get_mut("messages") {
        // Add 1-based line numbers only inside the private GBNF prompt copy so the model
        // never miscounts lines; `orig_req_for_rehydration` stays unnumbered for exact diffs.
        // Skip already-anchored sparse slices (`[omitted L` or leading `1: `).
        for m in msgs.iter_mut() {
            if m.get("role").and_then(Value::as_str) == Some("tool")
                && m.get("tool_call_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| read_ids.contains(id))
                && let Some(Value::String(content)) = m.get_mut("content")
                && !content.starts_with("1: ")
                && !content.contains("[stub:")
                && !content.contains("[omitted L")
                && !content.contains("[omitted unrelated file ")
            {
                let numbered: String = content
                    .lines()
                    .enumerate()
                    .map(|(i, l)| format!("{}: {l}", i + 1))
                    .collect::<Vec<_>>()
                    .join("\n");
                *content = numbered;
            }
        }
        if let Some(last_user) = msgs
            .iter_mut()
            .rev()
            .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
            && let Some(Value::String(s)) = last_user.get_mut("content")
        {
            s.push_str(hint);
        } else {
            return None;
        }
    } else {
        return None;
    }

    Some(GbnfPatchContext {
        orig_tools,
        orig_tool_choice,
        orig_messages,
        orig_reasoning_effort,
        injected_no_think,
        edit_tool_name: spec.tool_name,
        path_key: spec.path_key,
        old_key: spec.old_key,
        new_key: spec.new_key,
    })
}

/// Restore original `tools[]`, `tool_choice`, and `messages` when falling back from GBNF mode.
pub fn restore_gbnf_patch_request(req_json: &mut Value, ctx: &GbnfPatchContext) {
    let Some(obj) = req_json.as_object_mut() else {
        return;
    };
    obj.remove("grammar");
    if ctx.injected_no_think {
        obj.remove("chat_template_kwargs");
        if let Some(ref re) = ctx.orig_reasoning_effort {
            obj.insert("reasoning_effort".to_string(), re.clone());
        }
    }
    obj.insert("tools".to_string(), ctx.orig_tools.clone());
    if let Some(ref tc) = ctx.orig_tool_choice {
        obj.insert("tool_choice".to_string(), tc.clone());
    }
    obj.insert("messages".to_string(), ctx.orig_messages.clone());
}

fn leading_ws(s: &str) -> &str {
    let len = s.len() - s.trim_start().len();
    &s[..len]
}

fn apply_indent_if_omitted(orig_line: &str, new_line: &str) -> String {
    let orig_ws = leading_ws(orig_line);
    if !orig_ws.is_empty() && !new_line.is_empty() && leading_ws(new_line).is_empty() {
        format!("{orig_ws}{new_line}")
    } else {
        new_line.to_string()
    }
}

#[derive(Clone, Debug)]
enum PatchOp {
    Replace(String),
    Delete,
}

/// 1b. Translate a `LINE_PATCH_GBNF` completion into verified OpenAI `edit_file` tool calls.
///
/// Returns `None` if parsing fails, line bounds are invalid, `old_string` is non-unique even after
/// context expansion, or `verify_semantic_draft` rejects the resulting patch.
pub fn translate_gbnf_response_to_tool_calls(
    orig_req_json: &Value,
    resp_json: &Value,
    ctx: &GbnfPatchContext,
) -> Option<Value> {
    translate_gbnf_response_for_dialect(orig_req_json, resp_json, ctx, UsageDialect::OpenAi)
}

/// 1c. Multi-dialect GBNF patch translation supporting OpenAI Chat (`tool_calls`),
/// Anthropic (`tool_use`), and OpenAI Responses (`function_call`).
pub fn translate_gbnf_response_for_dialect(
    orig_req_json: &Value,
    resp_json: &Value,
    ctx: &GbnfPatchContext,
    dialect: UsageDialect,
) -> Option<Value> {
    let raw_text = resp_json
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)?;
    let patches = parse_line_patch_dsl(raw_text);
    if patches.is_empty() {
        return None;
    }

    let mut edits_by_path: BTreeMap<String, BTreeMap<usize, PatchOp>> = BTreeMap::new();
    let mut inserts_by_path: BTreeMap<String, BTreeMap<usize, Vec<String>>> = BTreeMap::new();
    let mut paths_set: BTreeSet<String> = BTreeSet::new();
    for p in patches {
        let norm = p.path.strip_prefix("./").unwrap_or(&p.path).to_string();
        paths_set.insert(norm.clone());
        if p.insert_after {
            inserts_by_path
                .entry(norm)
                .or_default()
                .entry(p.line_no)
                .or_default()
                .push(p.new_line);
        } else {
            let op = if p.delete {
                PatchOp::Delete
            } else {
                PatchOp::Replace(p.new_line)
            };
            edits_by_path.entry(norm).or_default().insert(p.line_no, op);
        }
    }

    let mut built_calls: Vec<(String, Value)> = Vec::new();
    let mut tc_idx = 0usize;
    for path in paths_set {
        let copies = find_all_file_contents_in_history_with_last(
            orig_req_json,
            UsageDialect::OpenAi,
            &path,
            true,
        );
        let file_text = copies.first()?;
        let lines: Vec<&str> = file_text.lines().collect();
        if lines.is_empty() {
            return None;
        }

        let edit_map_all = edits_by_path.remove(&path).unwrap_or_default();
        let insert_map_all = inserts_by_path.remove(&path).unwrap_or_default();

        // Collect every touched anchor line (I0 anchors onto line 1).
        let mut anchor_lines: BTreeSet<usize> = BTreeSet::new();
        for &lno in edit_map_all.keys() {
            if lno == 0 || lno > lines.len() {
                return None;
            }
            anchor_lines.insert(lno);
        }
        for &lno in insert_map_all.keys() {
            if lno > lines.len() {
                return None;
            }
            anchor_lines.insert(if lno == 0 { 1 } else { lno });
        }

        let mut hunks: Vec<Vec<usize>> = Vec::new();
        for lno in anchor_lines {
            if let Some(last_hunk) = hunks.last_mut()
                && last_hunk.last().is_some_and(|&prev| lno == prev + 1)
            {
                last_hunk.push(lno);
            } else {
                hunks.push(vec![lno]);
            }
        }

        for hunk in hunks {
            let mut start = *hunk.first()?;
            let mut end = *hunk.last()?;
            let include_top_insert = start == 1 && insert_map_all.contains_key(&0);

            let mut old_s = String::new();
            let mut new_s = String::new();
            let mut unique = false;
            for _expand in 0..=4 {
                old_s = lines[start - 1..end].join("\n");
                let mut new_lines: Vec<String> = Vec::new();
                if include_top_insert
                    && let Some(top) = insert_map_all.get(&0)
                {
                    new_lines.extend(top.iter().cloned());
                }
                for lno in start..=end {
                    let orig = lines[lno - 1];
                    match edit_map_all.get(&lno) {
                        Some(PatchOp::Delete) => {}
                        Some(PatchOp::Replace(rep)) => {
                            new_lines.push(apply_indent_if_omitted(orig, rep));
                        }
                        None => new_lines.push(orig.to_string()),
                    }
                    if let Some(after) = insert_map_all.get(&lno) {
                        for ins in after {
                            new_lines.push(apply_indent_if_omitted(orig, ins));
                        }
                    }
                }
                new_s = new_lines.join("\n");
                if !old_s.is_empty()
                    && !new_s.is_empty()
                    && file_text.matches(old_s.as_str()).count() == 1
                {
                    unique = true;
                    break;
                }
                if start > 1 {
                    start -= 1;
                }
                if end < lines.len() {
                    end += 1;
                }
            }
            if !unique {
                return None;
            }

            let mut args = serde_json::Map::new();
            args.insert(ctx.path_key.clone(), Value::String(path.clone()));
            args.insert(ctx.old_key.clone(), Value::String(old_s));
            args.insert(ctx.new_key.clone(), Value::String(new_s));
            built_calls.push((format!("call_gbnf_{tc_idx}"), Value::Object(args)));
            tc_idx += 1;
        }
    }

    if built_calls.is_empty() {
        return None;
    }

    // Build OpenAI canonical representation for semantic verification first.
    let oai_tool_calls: Vec<Value> = built_calls
        .iter()
        .map(|(id, args)| {
            json!({
                "id": id,
                "type": "function",
                "function": {
                    "name": ctx.edit_tool_name,
                    "arguments": serde_json::to_string(args).unwrap_or_default(),
                }
            })
        })
        .collect();
    let mut oai_translated = resp_json.clone();
    let msg = oai_translated
        .pointer_mut("/choices/0/message")?
        .as_object_mut()?;
    msg.insert("content".to_string(), Value::Null);
    msg.remove("reasoning_content");
    msg.insert("tool_calls".to_string(), Value::Array(oai_tool_calls));
    if let Some(choice) = oai_translated
        .pointer_mut("/choices/0")
        .and_then(Value::as_object_mut)
    {
        choice.insert("finish_reason".to_string(), json!("tool_calls"));
    }

    if !verify_semantic_draft(orig_req_json, &oai_translated, UsageDialect::OpenAi).ok {
        return None;
    }

    match dialect {
        UsageDialect::OpenAi => Some(oai_translated),
        UsageDialect::Anthropic => {
            let model = resp_json
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("auto");
            let pt = resp_json
                .pointer("/usage/prompt_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let ct = resp_json
                .pointer("/usage/completion_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let content: Vec<Value> = built_calls
                .into_iter()
                .map(|(id, args)| {
                    json!({
                        "type": "tool_use",
                        "id": id,
                        "name": ctx.edit_tool_name,
                        "input": args,
                    })
                })
                .collect();
            Some(json!({
                "id": "msg_gbnf",
                "type": "message",
                "role": "assistant",
                "model": model,
                "content": content,
                "stop_reason": "tool_use",
                "usage": { "input_tokens": pt, "output_tokens": ct }
            }))
        }
        UsageDialect::OpenAiResponses => {
            let model = resp_json
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("auto");
            let pt = resp_json
                .pointer("/usage/prompt_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let ct = resp_json
                .pointer("/usage/completion_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let output: Vec<Value> = built_calls
                .into_iter()
                .map(|(id, args)| {
                    json!({
                        "type": "function_call",
                        "call_id": id,
                        "name": ctx.edit_tool_name,
                        "arguments": serde_json::to_string(&args).unwrap_or_default(),
                    })
                })
                .collect();
            Some(json!({
                "id": "resp_gbnf",
                "object": "response",
                "model": model,
                "status": "completed",
                "output": output,
                "usage": {
                    "input_tokens": pt,
                    "output_tokens": ct,
                    "total_tokens": pt.saturating_add(ct)
                }
            }))
        }
    }
}

/// 1d. Emit a verified translated GBNF patch response as standard SSE tool-call deltas
/// for streaming OpenAI, Anthropic, or Responses callers.
pub fn build_gbnf_translated_sse(
    translated_resp: &Value,
    dialect: UsageDialect,
) -> Option<zeroize::Zeroizing<Vec<u8>>> {
    let model = translated_resp
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("auto");
    match dialect {
        UsageDialect::OpenAi => {
            let tcs = translated_resp
                .pointer("/choices/0/message/tool_calls")
                .and_then(Value::as_array)?;
            if tcs.is_empty() {
                return None;
            }
            let id = translated_resp
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("chatcmpl-gbnf");
            let mut out = String::new();
            for (idx, tc) in tcs.iter().enumerate() {
                let tc_id = tc.get("id").and_then(Value::as_str).unwrap_or("call_gbnf_0");
                let name = tc.pointer("/function/name").and_then(Value::as_str)?;
                let args = tc
                    .pointer("/function/arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("{}");
                let chunk = json!({
                    "id": id,
                    "object": "chat.completion.chunk",
                    "model": model,
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "role": if idx == 0 { Value::String("assistant".into()) } else { Value::Null },
                            "tool_calls": [{
                                "index": idx,
                                "id": tc_id,
                                "type": "function",
                                "function": { "name": name, "arguments": args }
                            }]
                        },
                        "finish_reason": Value::Null
                    }]
                });
                out.push_str("data: ");
                out.push_str(&chunk.to_string());
                out.push_str("\n\n");
            }
            let end_chunk = json!({
                "id": id,
                "object": "chat.completion.chunk",
                "model": model,
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
                "usage": translated_resp.get("usage").cloned().unwrap_or_else(|| json!({}))
            });
            out.push_str("data: ");
            out.push_str(&end_chunk.to_string());
            out.push_str("\n\ndata: [DONE]\n\n");
            Some(zeroize::Zeroizing::new(out.into_bytes()))
        }
        UsageDialect::Anthropic => {
            let blocks = translated_resp.get("content").and_then(Value::as_array)?;
            if blocks.is_empty() {
                return None;
            }
            let msg_id = translated_resp
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("msg_gbnf");
            let mut out = format!(
                "event: message_start\ndata: {}\n\n",
                json!({
                    "type": "message_start",
                    "message": { "id": msg_id, "type": "message", "role": "assistant", "model": model, "content": [], "usage": { "input_tokens": 0, "output_tokens": 0 } }
                })
            );
            for (idx, b) in blocks.iter().enumerate() {
                let id = b.get("id").and_then(Value::as_str).unwrap_or("call_gbnf_0");
                let name = b.get("name").and_then(Value::as_str)?;
                let inp = b.get("input").map(Value::to_string).unwrap_or_else(|| "{}".into());
                out.push_str(&format!(
                    "event: content_block_start\ndata: {}\n\nevent: content_block_delta\ndata: {}\n\nevent: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":{idx}}}\n\n",
                    json!({
                        "type": "content_block_start",
                        "index": idx,
                        "content_block": { "type": "tool_use", "id": id, "name": name, "input": {} }
                    }),
                    json!({
                        "type": "content_block_delta",
                        "index": idx,
                        "delta": { "type": "input_json_delta", "partial_json": inp }
                    })
                ));
            }
            out.push_str(&format!(
                "event: message_delta\ndata: {}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n",
                json!({ "type": "message_delta", "delta": { "stop_reason": "tool_use" }, "usage": { "output_tokens": 0 } })
            ));
            Some(zeroize::Zeroizing::new(out.into_bytes()))
        }
        UsageDialect::OpenAiResponses => {
            let done = json!({ "type": "response.completed", "response": translated_resp });
            Some(zeroize::Zeroizing::new(
                format!("event: response.completed\ndata: {done}\n\n").into_bytes(),
            ))
        }
    }
}

/// 2. Automatic thinking suppression on `PureFast` turns (avoids hidden `<think>` waste).
///
/// Returns `true` when `chat_template_kwargs` (OpenAI), `thinking` (Anthropic), or
/// `reasoning` (Responses) was injected or tightened.
pub fn apply_fast_no_think_controls(
    req_json: &mut Value,
    dialect: UsageDialect,
    model: &str,
    regime: RoutingRegime,
    features: &RequestFeatures,
    use_hosted_fast: bool,
    explicit_opt_in: bool,
) -> bool {
    let should_apply = explicit_opt_in
        || (regime == RoutingRegime::PureFast
            && features.error_severity == 0.0
            && !has_edit_or_code_synth_intent(req_json, dialect));
    if !should_apply {
        return false;
    }
    match dialect {
        UsageDialect::OpenAi => {
            let ml = model.to_ascii_lowercase();
            let is_code_synth = has_edit_or_code_synth_intent(req_json, dialect);
            if ml.contains("glm") && is_code_synth {
                return false;
            }
            let supports_toggle = use_hosted_fast
                || ml.contains("qwen")
                || ml.contains("deepseek")
                || ml.contains("qwq")
                || ml.contains("glm")
                || ml.contains("minimax")
                || ml.contains("kimi")
                || ml.contains("ergo");
            if supports_toggle
                && req_json.get("chat_template_kwargs").is_none()
                && let Some(obj) = req_json.as_object_mut()
            {
                // Qwen4 Jinja templates reject enable_thinking=false alongside reasoning_effort.
                obj.remove("reasoning_effort");
                obj.insert(
                    "chat_template_kwargs".to_string(),
                    json!({ "enable_thinking": false }),
                );
                return true;
            }
            false
        }
        UsageDialect::Anthropic => {
            if req_json.get("thinking").is_some()
                && let Some(obj) = req_json.as_object_mut()
            {
                obj.insert("thinking".to_string(), json!({ "type": "disabled" }));
                return true;
            }
            false
        }
        UsageDialect::OpenAiResponses => {
            if req_json.get("reasoning").is_some()
                && let Some(obj) = req_json.as_object_mut()
            {
                obj.insert("reasoning".to_string(), json!({ "effort": "minimal" }));
                return true;
            }
            false
        }
    }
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
    )
}

fn extract_strong_tokens(text: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for raw in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
        let lower = raw.to_ascii_lowercase();
        if lower.len() >= 4 && !is_stopword(&lower) && seen.insert(lower.clone()) {
            out.push(lower);
        }
    }
    out
}

fn slice_code_file_for_goal_with_opts(
    path: &str,
    text: &str,
    query: &str,
    diag: Option<&str>,
    number_lines: bool,
) -> Option<String> {
    if text.len() < MIN_FOCUS_SLICE_BYTES || !is_code_ext(path) {
        return None;
    }
    let model = extract_polyglot_model(&[(path, text)]);
    if model.functions.len() < MIN_FOCUS_SLICE_FNS {
        return None;
    }

    let mut keep_syms: BTreeSet<String> = BTreeSet::new();
    if let Some(slice) = extract_minimal_ground_slice(&[(path, text)], query, diag, 4_000) {
        for sym in slice.symbols {
            keep_syms.insert(sym.to_ascii_lowercase());
            if let Some((_, short)) = sym.rsplit_once("::") {
                keep_syms.insert(short.to_ascii_lowercase());
            }
        }
    }

    let mut tokens = extract_strong_tokens(query);
    if let Some(d) = diag {
        tokens.extend(extract_strong_tokens(d));
    }
    if tokens.is_empty() && keep_syms.is_empty() {
        return None;
    }

    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return None;
    }

    let mut fns = model.functions;
    fns.sort_by_key(|f| (f.start_line, f.end_line));

    let mut kept_fns = 0usize;
    let mut omitted_spans: Vec<(usize, usize)> = Vec::new();
    for f in &fns {
        if f.start_line == 0 || f.end_line < f.start_line || f.end_line > lines.len() {
            continue;
        }
        let sym_l = f.symbol.to_ascii_lowercase();
        let short_l = sym_l.rsplit_once("::").map(|(_, s)| s).unwrap_or(&sym_l);
        let body_l = lines[f.start_line - 1..f.end_line].join("\n").to_ascii_lowercase();
        let hit = keep_syms.contains(&sym_l)
            || keep_syms.contains(short_l)
            || tokens.iter().any(|t| sym_l.contains(t) || body_l.contains(t));
        if hit {
            kept_fns += 1;
        } else {
            omitted_spans.push((f.start_line, f.end_line));
        }
    }

    if kept_fns == 0 || omitted_spans.len() < MIN_FOCUS_SLICE_OMITTED_FNS {
        return None;
    }

    // Merge contiguous omitted function spans (separated by blank lines only).
    let mut merged: Vec<(usize, usize, usize)> = Vec::new();
    for (s, e) in omitted_spans {
        if let Some((_ms, me, cnt)) = merged.last_mut() {
            let between_blank = (*me < s)
                && lines[*me..s - 1].iter().all(|l| l.trim().is_empty());
            if s <= *me + 1 || between_blank {
                *me = (*me).max(e);
                *cnt += 1;
                continue;
            }
        }
        merged.push((s, e, 1));
    }

    let comment_prefix = if path.ends_with(".py") { "#" } else { "//" };
    let mut out = String::with_capacity(text.len() / 2);
    let mut cur_line = 1usize;
    for (s, e, cnt) in merged {
        while cur_line < s && cur_line <= lines.len() {
            if number_lines {
                out.push_str(&format!("{cur_line}: {}\n", lines[cur_line - 1]));
            } else {
                out.push_str(lines[cur_line - 1]);
                out.push('\n');
            }
            cur_line += 1;
        }
        out.push_str(&format!(
            "{comment_prefix} [omitted L{s}-L{e}: {cnt} unreferenced functions; use read_file(start,end) if needed]\n"
        ));
        cur_line = e + 1;
    }
    while cur_line <= lines.len() {
        if number_lines {
            out.push_str(&format!("{cur_line}: {}\n", lines[cur_line - 1]));
        } else {
            out.push_str(lines[cur_line - 1]);
            out.push('\n');
        }
        cur_line += 1;
    }

    let min_saving = if number_lines { 128 } else { 256 };
    if out.len().saturating_add(min_saving) < text.len() {
        Some(out)
    } else {
        None
    }
}

/// 3. Goal-conditioned live file slicing (`X-Agd-Focus-Slice: true`).
///
/// Collapses unreferenced function bodies in large code tool results while preserving imports,
/// structs, and all goal/diagnostic-relevant functions verbatim. Callers MUST retain an unsliced
/// clone of `req_json` for `@L` rehydration, virtual tool execution, and draft verification.
pub fn focus_slice_large_code_tools(req_json: &mut Value, dialect: UsageDialect) -> usize {
    focus_slice_large_code_tools_anchored(req_json, dialect, false)
}

/// Returns `true` when the user prompt requests a broad cross-module or whole-file refactor
/// where hiding unreferenced symbols would break migration completeness.
pub(crate) fn is_broad_refactor_intent(query: &str) -> bool {
    let l = query.to_ascii_lowercase();
    [
        "migrate",
        "every module",
        "all files",
        "all functions",
        "each module",
        "every file",
        "across ",
        "change the representation",
        "dataclass",
        "throughout",
        "refactor",
        "rename ",
    ]
    .iter()
    .any(|kw| l.contains(kw))
}

/// 3b. Line-anchored sparse slicing that preserves original 1-based line numbers on kept lines
/// (`{line_no}: {text}`) so GBNF `L<n>`/`D<n>`/`I<n>` patches compose cleanly with slicing.
/// When `number_lines == false` (commercial non-GBNF mode), uses ONLY the immutable first user
/// message so historical tool outputs never mutate between turns (strict KV-prefix invariance).
pub fn focus_slice_large_code_tools_anchored(
    req_json: &mut Value,
    dialect: UsageDialect,
    number_lines: bool,
) -> usize {
    let query = if number_lines {
        latest_user_text(req_json, dialect)
    } else {
        first_user_text(req_json, dialect)
    };
    let Some(query) = query else {
        return 0;
    };
    if is_broad_refactor_intent(&query) {
        return 0;
    }
    let diag = if number_lines {
        latest_tool_output_text(req_json, dialect).filter(|t| {
            let l = t.to_ascii_lowercase();
            l.contains("error") || l.contains("failed") || l.contains("panic") || l.contains("assert")
        })
    } else {
        None
    };
    let id_to_path: BTreeMap<String, String> =
        collect_read_tool_paths(req_json, dialect).into_iter().collect();
    if id_to_path.is_empty() {
        return 0;
    }

    let Some(items) = (match dialect {
        UsageDialect::OpenAiResponses => req_json.get_mut("input").and_then(Value::as_array_mut),
        _ => req_json.get_mut("messages").and_then(Value::as_array_mut),
    }) else {
        return 0;
    };

    let mut saved = 0usize;
    for item in items.iter_mut() {
        match dialect {
            UsageDialect::OpenAi => {
                if item.get("role").and_then(Value::as_str) == Some("tool")
                    && let Some(id) = item.get("tool_call_id").and_then(Value::as_str)
                    && let Some(path) = id_to_path.get(id)
                    && let Some(Value::String(content)) = item.get_mut("content")
                    && !content.contains("[omitted unrelated file ")
                    && let Some(sliced) = slice_code_file_for_goal_with_opts(
                        path,
                        content,
                        &query,
                        diag.as_deref(),
                        number_lines,
                    )
                {
                    saved = saved.saturating_add(content.len().saturating_sub(sliced.len()));
                    *content = sliced;
                }
            }
            UsageDialect::Anthropic => {
                if let Some(blocks) = item.get_mut("content").and_then(Value::as_array_mut) {
                    for b in blocks.iter_mut() {
                        if b.get("type").and_then(Value::as_str) == Some("tool_result")
                            && let Some(id) = b.get("tool_use_id").and_then(Value::as_str)
                            && let Some(path) = id_to_path.get(id)
                            && let Some(Value::String(content)) = b.get_mut("content")
                            && !content.contains("[omitted unrelated file ")
                            && let Some(sliced) = slice_code_file_for_goal_with_opts(
                                path,
                                content,
                                &query,
                                diag.as_deref(),
                                number_lines,
                            )
                        {
                            saved = saved.saturating_add(content.len().saturating_sub(sliced.len()));
                            *content = sliced;
                        }
                    }
                }
            }
            UsageDialect::OpenAiResponses => {
                if item.get("type").and_then(Value::as_str) == Some("function_call_output")
                    && let Some(id) = item.get("call_id").and_then(Value::as_str)
                    && let Some(path) = id_to_path.get(id)
                    && let Some(Value::String(output)) = item.get_mut("output")
                    && !output.contains("[omitted unrelated file ")
                    && let Some(sliced) = slice_code_file_for_goal_with_opts(
                        path,
                        output,
                        &query,
                        diag.as_deref(),
                        number_lines,
                    )
                {
                    saved = saved.saturating_add(output.len().saturating_sub(sliced.len()));
                    *output = sliced;
                }
            }
        }
    }
    saved
}

fn json_item_count(v: &Value) -> Option<usize> {
    if let Some(arr) = v.as_array() {
        return Some(arr.len());
    }
    if let Some(rows) = v.get("_rows").and_then(Value::as_array) {
        return Some(rows.len());
    }
    None
}

fn count_json_noun(v: &Value, noun: &str) -> Option<usize> {
    let noun_l = noun.trim().to_ascii_lowercase();
    let stem = noun_l.strip_suffix('s').unwrap_or(&noun_l);
    if let Some(arr) = v.as_array() {
        return Some(arr.len());
    }
    let obj = v.as_object()?;
    if let Some(rows) = obj.get("_rows").and_then(Value::as_array) {
        return Some(rows.len());
    }
    let mut matches = Vec::new();
    for (k, val) in obj {
        let kl = k.to_ascii_lowercase();
        let k_stem = kl.strip_suffix('s').unwrap_or(&kl);
        if (kl == noun_l || k_stem == stem || kl.contains(stem))
            && let Some(cnt) = json_item_count(val)
        {
            matches.push(cnt);
        }
    }
    if matches.len() == 1 {
        Some(matches[0])
    } else {
        None
    }
}

fn parse_failed_test_count(text: &str) -> Option<usize> {
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        if !(lower.contains("failed")
            && (lower.contains("test result:")
                || lower.contains("passed")
                || lower.contains("===")))
        {
            continue;
        }
        let tokens: Vec<&str> = lower.split_whitespace().collect();
        for pair in tokens.windows(2) {
            if (pair[1] == "failed" || pair[1] == "failed;" || pair[1] == "failed,")
                && let Ok(n) = pair[0].parse::<usize>()
            {
                return Some(n);
            }
        }
    }
    None
}

/// 4. Zero-token in-RAM structured & AST query intercept (`X-Agd-Zero-Token-Queries: true`).
///
/// Strictly conservative: only answers unambiguous read-only count/location/symbol-list queries
/// directly from in-history JSON, test summaries, or polyglot AST models.
pub fn try_zero_token_history_query(req_json: &Value, dialect: UsageDialect) -> Option<String> {
    let user = latest_user_text(req_json, dialect)?;
    let trimmed = user.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_ZERO_TOK_QUERY_CHARS {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if [
        "fix",
        "edit",
        "patch",
        "write",
        "implement",
        "refactor",
        "explain",
        "why",
        "summarize",
        "change",
        "update",
        "replace",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
    {
        return None;
    }

    // Case C: Failing test count.
    if lower.contains("how many tests failed")
        && let Some(tool_txt) = latest_tool_output_text(req_json, dialect)
        && let Some(n) = parse_failed_test_count(&tool_txt)
    {
        return Some(n.to_string());
    }

    // Case A: JSON array / tabular `_rows` count.
    if let Some(pos) = lower.find("how many ")
        && let Some(tool_txt) = latest_tool_output_text(req_json, dialect)
        && let Ok(val) = serde_json::from_str::<Value>(tool_txt.trim())
    {
        let rest = &lower[pos + 9..];
        let noun = rest
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .find(|w| !w.is_empty())?;
        if let Some(n) = count_json_noun(&val, noun) {
            return Some(n.to_string());
        }
    }

    // Case B1: Symbol definition line lookup via polyglot AST extractor.
    let sym_query = if let Some(p) = lower.find("what line is ") {
        let rest = trimmed[p + 13..].trim();
        rest.split(|c: char| c.is_whitespace() || matches!(c, '?' | '`' | '\'' | '"' | '.'))
            .find(|w| !w.is_empty())
            .map(str::to_string)
    } else if let Some(p) = lower.find("where is ") {
        let rest = trimmed[p + 9..].trim();
        rest.split(|c: char| c.is_whitespace() || matches!(c, '?' | '`' | '\'' | '"' | '.'))
            .find(|w| !w.is_empty())
            .map(str::to_string)
    } else {
        None
    };
    if let Some(sym) = sym_query
        && sym.len() >= 2
        && sym.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
    {
        let mut seen = BTreeSet::new();
        let mut hits = Vec::new();
        for (_, path) in collect_read_tool_paths(req_json, dialect).into_iter().rev() {
            if !is_code_ext(&path) || !seen.insert(path.clone()) {
                continue;
            }
            if let Some(content) =
                find_all_file_contents_in_history_with_last(req_json, dialect, &path, true).first()
            {
                let model = extract_polyglot_model(&[(path.as_str(), content.as_str())]);
                for f in model.functions {
                    let short = f.symbol.rsplit_once("::").map(|(_, s)| s).unwrap_or(&f.symbol);
                    if f.symbol == sym || short == sym {
                        hits.push(format!("{}:{}-{}", f.file, f.start_line, f.end_line));
                    }
                }
            }
        }
        if hits.len() == 1 {
            return Some(hits.remove(0));
        }
    }

    // Case B2: List functions in the latest code file.
    if lower.contains("list functions") || lower.contains("list all functions") {
        let path = collect_read_tool_paths(req_json, dialect)
            .into_iter()
            .rev()
            .map(|(_, p)| p)
            .find(|p| is_code_ext(p))?;
        let content =
            find_all_file_contents_in_history_with_last(req_json, dialect, &path, true)
                .into_iter()
                .next()?;
        let model = extract_polyglot_model(&[(path.as_str(), content.as_str())]);
        if !model.functions.is_empty() {
            let listing: Vec<String> = model
                .functions
                .iter()
                .take(100)
                .map(|f| format!("{} (L{}-L{})", f.symbol, f.start_line, f.end_line))
                .collect();
            return Some(listing.join("\n"));
        }
    }

    None
}

fn find_read_tool_name(req_json: &Value) -> Option<String> {
    let tools = req_json.get("tools").and_then(Value::as_array)?;
    for t in tools {
        let name = t
            .pointer("/function/name")
            .and_then(Value::as_str)
            .or_else(|| t.get("name").and_then(Value::as_str))?;
        if is_read_tool_name(name) {
            return Some(name.to_string());
        }
    }
    None
}

fn parse_path_and_line(line: &str) -> Option<(String, Option<usize>)> {
    for raw in line.split(|c: char| {
        c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | '"' | '\'' | '`')
    }) {
        let stripped = raw.trim_start_matches("./").trim_end_matches(':');
        let mut parts = stripped.split(':');
        let raw_path = parts.next().unwrap_or("");
        if raw_path.is_empty() || raw_path.contains("..") {
            continue;
        }
        let path_part = if raw_path.starts_with('/') {
            let mut found = None;
            for marker in ["/src/", "/lib/", "/tests/", "/pkg/", "/app/"] {
                if let Some(pos) = raw_path.find(marker) {
                    found = Some(&raw_path[pos + 1..]);
                    break;
                }
            }
            found.or_else(|| raw_path.rsplit('/').next()).unwrap_or("")
        } else {
            raw_path
        };
        if path_part.is_empty()
            || path_part.starts_with('/')
            || path_part.contains('*')
            || !is_code_ext(path_part)
        {
            continue;
        }
        let line_no = parts
            .next()
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|&n| n > 0);
        return Some((path_part.to_string(), line_no));
    }
    None
}

fn last_item_is_tool_output(req_json: &Value, dialect: UsageDialect) -> Option<String> {
    let items = match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array)?,
        _ => req_json.get("messages").and_then(Value::as_array)?,
    };
    let last = items.last()?;
    match dialect {
        UsageDialect::OpenAi => (last.get("role").and_then(Value::as_str) == Some("tool"))
            .then(|| last.get("content").and_then(Value::as_str))
            .flatten()
            .map(str::to_string),
        UsageDialect::Anthropic => {
            if last.get("role").and_then(Value::as_str) != Some("user") {
                return None;
            }
            let blocks = last.get("content").and_then(Value::as_array)?;
            let last_b = blocks.last()?;
            (last_b.get("type").and_then(Value::as_str) == Some("tool_result"))
                .then(|| last_b.get("content").and_then(Value::as_str))
                .flatten()
                .map(str::to_string)
        }
        UsageDialect::OpenAiResponses => (last.get("type").and_then(Value::as_str)
            == Some("function_call_output"))
        .then(|| last.get("output").and_then(Value::as_str))
        .flatten()
        .map(str::to_string),
    }
}

/// 5. Compiled diagnostic automaton (`X-Agd-Diag-Automaton: true`).
///
/// Uses `aessence::decision::DecisionTable::compile` (`ScopedFunction`) to verify a sufficient
/// probe set over unread failing files and directly synthesizes 1..=3 parallel full `read_file`
/// tool calls at 0 LLM tokens. Only triggers when the very last message is a failing tool
/// diagnostic output mentioning unread code files.
pub fn try_compiled_diagnostic_probe_batch(
    req_json: &Value,
    dialect: UsageDialect,
) -> Option<Vec<SynthesizedToolCall>> {
    let diag = last_item_is_tool_output(req_json, dialect)?;
    let lower = diag.to_ascii_lowercase();
    if !(lower.contains("error")
        || lower.contains("failed")
        || lower.contains("panic")
        || lower.contains("traceback")
        || lower.contains("assertionerror"))
    {
        return None;
    }
    let read_tool_name = find_read_tool_name(req_json)?;
    let mut already_read: BTreeSet<String> = BTreeSet::new();
    for (_, p) in collect_read_tool_paths(req_json, dialect) {
        already_read.insert(p.clone());
        if let Some(base) = p.rsplit('/').next() {
            already_read.insert(base.to_string());
        }
    }

    let mut cands: BTreeMap<String, (Option<usize>, bool, u64)> = BTreeMap::new();
    let mut order = Vec::new();
    for line in diag.lines() {
        let ll = line.to_ascii_lowercase();
        if !(ll.contains("error")
            || ll.contains("fail")
            || ll.contains("panic")
            || ll.contains("-->")
            || ll.contains("traceback")
            || ll.contains("assert")
            || ll.contains("file \""))
        {
            continue;
        }
        let Some((path, line_no)) = parse_path_and_line(line) else {
            continue;
        };
        let base = path.rsplit('/').next().unwrap_or(&path);
        if already_read.contains(&path) || already_read.contains(base) {
            continue;
        }
        let is_primary = ll.contains("error[") || ll.contains("panic") || ll.contains("failed");
        let entry = cands.entry(path.clone()).or_insert_with(|| {
            order.push(path);
            (line_no, is_primary, 0)
        });
        if entry.0.is_none() && line_no.is_some() {
            entry.0 = line_no;
        }
        entry.1 |= is_primary;
        entry.2 = entry.2.saturating_add(1);
    }

    if order.is_empty() {
        return None;
    }
    order.truncate(MAX_AUTOMATON_PROBES);
    let selected_indices: Vec<usize> = if order.len() >= 2 {
        let n = order.len();
        let count = n + 1;
        let goals: Vec<usize> = (0..n).collect();
        let yes_masks: Vec<u64> = (0..n).map(|i| 1u64 << (i + 1)).collect();
        let positive: u64 = (1u64 << count) - 2;
        let table = DecisionTable::from_masks(count, goals.clone(), yes_masks, positive).ok()?;
        let compiled = table.compile(&goals).ok()?;
        if compiled.probes().is_empty() {
            return None;
        }
        let mut ranked = compiled.probes().to_vec();
        ranked.sort_by_key(|&idx| {
            let p = &order[idx];
            let (_, is_prim, mentions) = cands[p];
            (std::cmp::Reverse(is_prim as u8), std::cmp::Reverse(mentions), idx)
        });
        ranked.into_iter().take(3).collect()
    } else {
        vec![0]
    };

    let calls: Vec<SynthesizedToolCall> = selected_indices
        .into_iter()
        .enumerate()
        .map(|(i, idx)| SynthesizedToolCall {
            tool_name: read_tool_name.clone(),
            call_id: format!("call_diag_probe_{i}"),
            arguments: json!({ "path": order[idx] }),
            family: "diag_automaton",
        })
        .collect();
    (!calls.is_empty()).then_some(calls)
}

/// Single-call wrapper preserving existing `try_compiled_diagnostic_probe_intercept` callers.
pub fn try_compiled_diagnostic_probe_intercept(
    req_json: &Value,
    dialect: UsageDialect,
) -> Option<SynthesizedToolCall> {
    try_compiled_diagnostic_probe_batch(req_json, dialect)
        .and_then(|mut v| (!v.is_empty()).then(|| v.remove(0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gbnf_patch_prepares_translates_indents_and_restores_on_invalid() {
        let orig_file = "pub fn compute(a: i32, b: i32) -> i32 {\n    if a > 0 {\n        return a - b;\n    }\n    0\n}\n";
        let mut req = json!({
            "model": "qwen4-fast",
            "tools": [
                {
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
                }
            ],
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"src/app.rs\"}" } }] },
                { "role": "tool", "tool_call_id": "r1", "content": orig_file },
                { "role": "user", "content": "Fix src/app.rs to return a + b instead of a - b." }
            ]
        });
        let orig_req = req.clone();
        let ctx = try_prepare_gbnf_patch_request(&mut req).expect("should activate GBNF mode");
        assert!(req.get("tools").is_none());
        assert_eq!(req.get("grammar").and_then(Value::as_str), Some(LINE_PATCH_GBNF));
        assert_eq!(req.pointer("/chat_template_kwargs/enable_thinking").and_then(Value::as_bool), Some(false));

        let gbnf_resp = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "role": "assistant",
                    "content": "F src/app.rs\nL3 return a + b;\nEND\n"
                }
            }]
        });
        let translated = translate_gbnf_response_to_tool_calls(&orig_req, &gbnf_resp, &ctx)
            .expect("should translate valid patch");
        assert_eq!(translated.pointer("/choices/0/finish_reason").and_then(Value::as_str), Some("tool_calls"));
        let args: Value = serde_json::from_str(
            translated.pointer("/choices/0/message/tool_calls/0/function/arguments").and_then(Value::as_str).unwrap()
        ).unwrap();
        assert_eq!(args["path"], "src/app.rs");
        assert_eq!(args["old_string"], "        return a - b;");
        assert_eq!(args["new_string"], "        return a + b;");

        // Invalid syntax patch must be rejected cleanly.
        let bad_resp = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": { "role": "assistant", "content": "F src/app.rs\nL3 return {{{;\nEND\n" }
            }]
        });
        assert!(translate_gbnf_response_to_tool_calls(&orig_req, &bad_resp, &ctx).is_none());

        restore_gbnf_patch_request(&mut req, &ctx);
        assert!(req.get("tools").is_some());
        assert!(req.get("grammar").is_none());
        assert!(req.get("chat_template_kwargs").is_none());
    }

    #[test]
    fn no_think_fast_applies_across_dialects_and_skips_errors() {
        let ok_feat = RequestFeatures {
            turn_count: 1,
            total_chars: 100,
            tool_count: 0,
            code_snippet_count: 0,
            belnap_both_count: 0,
            belnap_neither_count: 0,
            error_severity: 0.0,
            deep_cue_score: 0.0,
            repeat_loop: false,
            has_log_or_traceback: false,
        };
        let mut oai = json!({ "messages": [{ "role": "user", "content": "How many issues?" }] });
        assert!(apply_fast_no_think_controls(&mut oai, UsageDialect::OpenAi, "qwen4-35b-a3b", RoutingRegime::PureFast, &ok_feat, true, false));
        assert_eq!(oai.pointer("/chat_template_kwargs/enable_thinking").and_then(Value::as_bool), Some(false));

        let err_feat = RequestFeatures { error_severity: 1.0, ..ok_feat };
        let mut oai_err = json!({ "messages": [{ "role": "user", "content": "error[E0308]" }] });
        assert!(!apply_fast_no_think_controls(&mut oai_err, UsageDialect::OpenAi, "qwen4-35b-a3b", RoutingRegime::PureFast, &err_feat, true, false));

        let mut anth = json!({ "thinking": { "type": "enabled", "budget_tokens": 1024 }, "messages": [{ "role": "user", "content": "Count items." }] });
        assert!(apply_fast_no_think_controls(&mut anth, UsageDialect::Anthropic, "claude-sonnet-4-5", RoutingRegime::PureFast, &ok_feat, false, false));
        assert_eq!(anth.pointer("/thinking/type").and_then(Value::as_str), Some("disabled"));

        let mut resp = json!({ "reasoning": { "effort": "medium" }, "input": [{ "role": "user", "content": "Count items." }] });
        assert!(apply_fast_no_think_controls(&mut resp, UsageDialect::OpenAiResponses, "gpt-5", RoutingRegime::PureFast, &ok_feat, false, false));
        assert_eq!(resp.pointer("/reasoning/effort").and_then(Value::as_str), Some("minimal"));

        let mut glm_synth = json!({ "messages": [{ "role": "user", "content": "Implement roman.py" }] });
        assert!(!apply_fast_no_think_controls(&mut glm_synth, UsageDialect::OpenAi, "hf:zai-org/GLM-5.3-Flash", RoutingRegime::PureFast, &ok_feat, false, true));
        let mut glm_query = json!({ "messages": [{ "role": "user", "content": "How many issues?" }] });
        assert!(apply_fast_no_think_controls(&mut glm_query, UsageDialect::OpenAi, "hf:zai-org/GLM-5.3-Flash", RoutingRegime::PureFast, &ok_feat, false, true));
    }

    #[test]
    fn focus_slice_collapses_unreferenced_functions_in_large_rust_file() {
        let mut lines = vec![
            "//! Config module.".to_string(),
            "use std::net::SocketAddr;".to_string(),
            "".to_string(),
        ];
        for i in 0..60 {
            lines.push(format!(
                "pub fn helper_check_{i}(val: usize) -> bool {{\n    let limit = {};\n    val > 0 && val <= limit\n}}",
                i * 10 + 100
            ));
        }
        lines.push("pub fn parse_listen_port(raw: &str) -> Result<u16, String> {\n    let port = raw.trim().parse::<u16>().map_err(|_| \"bad\".to_string())?;\n    if port == 0 { return Err(\"port must be > 0\".to_string()); }\n    Ok(port)\n}".to_string());
        let big = lines.join("\n");
        let orig_len = big.len();
        let mut req = json!({
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"src/config.rs\"}" } }] },
                { "role": "tool", "tool_call_id": "r1", "content": big },
                { "role": "user", "content": "What error does parse_listen_port return for port 0?" }
            ]
        });
        let saved = focus_slice_large_code_tools(&mut req, UsageDialect::OpenAi);
        assert!(saved > orig_len / 2, "expected >50% slice savings, got {saved}/{orig_len}");
        let sliced = req.pointer("/messages/1/content").and_then(Value::as_str).unwrap();
        assert!(sliced.contains("parse_listen_port"));
        assert!(sliced.contains("port must be > 0"));
        assert!(sliced.contains("[omitted L"));
    }

    #[test]
    fn zero_token_history_queries_handle_json_tabular_ast_and_tests() {
        let req_json = json!({
            "messages": [
                { "role": "tool", "content": "{\"project\":\"gw\",\"issues\":[{\"id\":1},{\"id\":2},{\"id\":3}]}" },
                { "role": "user", "content": "How many issues are listed? Reply with the count only." }
            ]
        });
        assert_eq!(try_zero_token_history_query(&req_json, UsageDialect::OpenAi).as_deref(), Some("3"));

        let req_tab = json!({
            "messages": [
                { "role": "tool", "content": "{\"_cols\":[\"id\",\"sev\"],\"_rows\":[[1,\"err\"],[2,\"warn\"]]}" },
                { "role": "user", "content": "How many issues are in the list?" }
            ]
        });
        assert_eq!(try_zero_token_history_query(&req_tab, UsageDialect::OpenAi).as_deref(), Some("2"));

        let req_ast = json!({
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r1", "function": { "name": "read_file", "arguments": "{\"path\":\"src/lib.rs\"}" } }] },
                { "role": "tool", "tool_call_id": "r1", "content": "pub fn alpha() -> i32 {\n    1\n}\npub fn target_fn() -> i32 {\n    2\n}\n" },
                { "role": "user", "content": "What line is target_fn defined on?" }
            ]
        });
        assert_eq!(
            try_zero_token_history_query(&req_ast, UsageDialect::OpenAi).as_deref(),
            Some("src/lib.rs:4-6")
        );

        let req_list = json!({
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r1", "function": { "name": "read_file", "arguments": "{\"path\":\"src/lib.rs\"}" } }] },
                { "role": "tool", "tool_call_id": "r1", "content": "pub fn alpha() -> i32 { 1 }\npub fn beta() -> i32 { 2 }\n" },
                { "role": "user", "content": "List all functions." }
            ]
        });
        let listed = try_zero_token_history_query(&req_list, UsageDialect::OpenAi).unwrap();
        assert!(listed.contains("alpha") && listed.contains("beta"));

        let req_test = json!({
            "messages": [
                { "role": "tool", "content": "test result: FAILED. 10 passed; 4 failed; 0 ignored;" },
                { "role": "user", "content": "How many tests failed?" }
            ]
        });
        assert_eq!(try_zero_token_history_query(&req_test, UsageDialect::OpenAi).as_deref(), Some("4"));

        let req_edit = json!({
            "messages": [
                { "role": "tool", "content": "{\"issues\":[1,2]}" },
                { "role": "user", "content": "Fix and count how many issues failed." }
            ]
        });
        assert!(try_zero_token_history_query(&req_edit, UsageDialect::OpenAi).is_none());
    }

    #[test]
    fn compiled_diagnostic_automaton_synthesizes_probe_only_on_trailing_tool_error() {
        let req = json!({
            "tools": [{ "type": "function", "function": { "name": "read_file" } }],
            "messages": [
                { "role": "user", "content": "Run tests." },
                {
                    "role": "tool",
                    "content": "error[E0308]: mismatched types\n --> src/config.rs:72:9\nerror[E0308]: mismatched types\n --> src/server.rs:19:5\nFAILED src/config.rs::test_port"
                }
            ]
        });
        let tc = try_compiled_diagnostic_probe_intercept(&req, UsageDialect::OpenAi)
            .expect("should synthesize diagnostic read_file probe");
        assert_eq!(tc.tool_name, "read_file");
        assert_eq!(tc.family, "diag_automaton");
        assert_eq!(tc.arguments["path"], "src/config.rs");
        assert!(tc.arguments.get("start").is_none());
        let batch = try_compiled_diagnostic_probe_batch(&req, UsageDialect::OpenAi)
            .expect("should batch both failing files");
        assert_eq!(batch.len(), 2);

        let mut req_with_user = req;
        req_with_user["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "role": "user", "content": "Summarize the root error." }));
        assert!(try_compiled_diagnostic_probe_intercept(&req_with_user, UsageDialect::OpenAi).is_none());
    }

    #[test]
    fn gbnf_patch_ignores_trailing_bash_error_output_and_slices_read_file() {
        let code = "pub fn compute_total(x: i32) -> i32 { x + 1 }\npub fn run() -> i32 { comput_total(5) }\n";
        let mut req = json!({
            "model": "auto",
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
                { "role": "tool", "tool_call_id": "r0", "content": code },
                { "role": "assistant", "tool_calls": [{ "id": "b0", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"rustc --test src/app.rs\"}" } }] },
                { "role": "tool", "tool_call_id": "b0", "content": "error[E0425]: cannot find function `comput_total`\n --> /tmp/x/src/app.rs:2:23\n" },
                { "role": "user", "content": "Fix the compile error in src/app.rs." }
            ]
        });
        let orig = req.clone();
        let ctx = try_prepare_gbnf_patch_request(&mut req).expect("gbnf active");
        let gbnf_resp = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": { "role": "assistant", "content": "F src/app.rs\nL2 pub fn run() -> i32 { compute_total(5) }\nEND\n" }
            }]
        });
        let translated = translate_gbnf_response_to_tool_calls(&orig, &gbnf_resp, &ctx)
            .expect("must slice read_file rather than bash log");
        let args: Value = serde_json::from_str(
            translated.pointer("/choices/0/message/tool_calls/0/function/arguments").and_then(Value::as_str).unwrap()
        ).unwrap();
        assert_eq!(args["old_string"], "pub fn run() -> i32 { comput_total(5) }");
        assert_eq!(args["new_string"], "pub fn run() -> i32 { compute_total(5) }");
    }

    #[test]
    fn gbnf_patch_translates_delete_op_with_context() {
        let code = "pub fn clamp_pct(pct: u64) -> u64 {\n    if pct > 100 {\n        return 100;\n    }\n    if pct == 0 { return 1; }\n    pct\n}\n";
        let mut req = json!({
            "model": "auto",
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
                { "role": "assistant", "tool_calls": [{ "id": "r0", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"src/clamp.rs\"}" } }] },
                { "role": "tool", "tool_call_id": "r0", "content": code },
                { "role": "user", "content": "Fix src/clamp.rs by deleting line 5." }
            ]
        });
        let orig = req.clone();
        let ctx = try_prepare_gbnf_patch_request(&mut req).expect("gbnf active");
        let gbnf_resp = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": { "role": "assistant", "content": "F src/clamp.rs\nD5\nEND\n" }
            }]
        });
        let translated = translate_gbnf_response_to_tool_calls(&orig, &gbnf_resp, &ctx)
            .expect("must translate pure delete hunk");
        let args: Value = serde_json::from_str(
            translated.pointer("/choices/0/message/tool_calls/0/function/arguments").and_then(Value::as_str).unwrap()
        ).unwrap();
        let old_s = args["old_string"].as_str().unwrap();
        let new_s = args["new_string"].as_str().unwrap();
        assert!(old_s.contains("if pct == 0 { return 1; }"));
        assert!(!new_s.contains("if pct == 0"));
        assert!(!new_s.is_empty());
        let patched = code.replacen(old_s, new_s, 1);
        assert!(patched.contains("    pct\n"));
    }

    #[test]
    fn broad_refactor_intent_skips_focus_slicing_and_subtraction() {
        assert!(is_broad_refactor_intent(
            "Migrate every module to a frozen dataclass."
        ));
        assert!(is_broad_refactor_intent("Refactor pricing across modules"));
        assert!(!is_broad_refactor_intent("Fix parse_listen_port for port 0"));
        let pad_fns: String = (0..12)
            .map(|i| {
                format!(
                    "pub fn helper_{i}(x: i64) -> i64 {{\n    let y = x + {i};\n    y * 2\n}}\n\n"
                )
            })
            .collect();
        let mut req = json!({
            "messages": [
                { "role": "user", "content": "Migrate every module to a dataclass" },
                { "role": "assistant", "tool_calls": [{ "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"src/lib.rs\"}" } }] },
                { "role": "tool", "tool_call_id": "r1", "content": pad_fns },
                { "role": "user", "content": "Migrate every module to a dataclass" }
            ]
        });
        assert_eq!(
            focus_slice_large_code_tools_anchored(&mut req, UsageDialect::OpenAi, false),
            0
        );
    }
}
