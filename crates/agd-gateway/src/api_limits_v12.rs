//! v12 commercial physical-limit zero-token primitives (strictly volatile RAM, `#![forbid(unsafe_code)]`, zero new crates):
//! 1. Zero-token Turn-0 parallel scout (`try_zero_token_turn0_scout`, `X-Agd-Auto-Scout: true`)
//! 2. Zero-token post-green completion (`try_zero_token_post_green_reply`, `X-Agd-Post-Green: true`)

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use crate::api_limits_v9::{first_user_text, is_broad_refactor_intent};
use crate::openai_proxy::UsageDialect;
use crate::proxy_accel::SynthesizedToolCall;

const MAX_SCOUT_CALLS: usize = 6;
const MAX_SCOUT_FILES: usize = 4;

const ALLOWLISTED_TEST_CMDS: &[&str] = &[
    "python3 run_tests.py",
    "python3 run_checks.py",
    "python3 -m unittest discover -s tests -q",
    "python3 -m unittest -q",
    "python3 -m unittest",
    "cargo test --offline",
    "cargo test",
    "pytest",
];

fn is_code_ext(path: &str) -> bool {
    const EXTS: &[&str] = &[".py", ".rs", ".ts", ".tsx", ".js", ".jsx", ".go"];
    EXTS.iter().any(|e| path.ends_with(e))
}

fn find_tool_name(req_json: &Value, candidates: &[&str]) -> Option<String> {
    let tools = req_json.get("tools").and_then(Value::as_array)?;
    for t in tools {
        let name = t
            .pointer("/function/name")
            .and_then(Value::as_str)
            .or_else(|| t.get("name").and_then(Value::as_str))?;
        let nl = name.to_ascii_lowercase();
        if candidates.iter().any(|c| nl == *c) {
            return Some(name.to_string());
        }
    }
    None
}

fn find_exec_arg_key(req_json: &Value, tool_name: &str) -> String {
    if let Some(tools) = req_json.get("tools").and_then(Value::as_array) {
        for t in tools {
            let n = t
                .pointer("/function/name")
                .and_then(Value::as_str)
                .or_else(|| t.get("name").and_then(Value::as_str))
                .unwrap_or("");
            if n == tool_name {
                let props = t
                    .pointer("/function/parameters/properties")
                    .or_else(|| t.pointer("/input_schema/properties"))
                    .or_else(|| t.pointer("/parameters/properties"))
                    .and_then(Value::as_object);
                if let Some(p) = props {
                    for k in ["command", "cmd", "CommandLine"] {
                        if p.contains_key(k) {
                            return k.to_string();
                        }
                    }
                }
            }
        }
    }
    "command".to_string()
}

fn find_read_path_key(req_json: &Value, tool_name: &str) -> String {
    if let Some(tools) = req_json.get("tools").and_then(Value::as_array) {
        for t in tools {
            let n = t
                .pointer("/function/name")
                .and_then(Value::as_str)
                .or_else(|| t.get("name").and_then(Value::as_str))
                .unwrap_or("");
            if n == tool_name {
                let props = t
                    .pointer("/function/parameters/properties")
                    .or_else(|| t.pointer("/input_schema/properties"))
                    .or_else(|| t.pointer("/parameters/properties"))
                    .and_then(Value::as_object);
                if let Some(p) = props {
                    for k in ["path", "file_path", "filename"] {
                        if p.contains_key(k) {
                            return k.to_string();
                        }
                    }
                }
            }
        }
    }
    "path".to_string()
}

fn is_turn0(req_json: &Value, dialect: UsageDialect) -> bool {
    let Some(items) = (match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array),
        _ => req_json.get("messages").and_then(Value::as_array),
    }) else {
        return false;
    };
    let mut has_user = false;
    for it in items {
        let role = it.get("role").and_then(Value::as_str).unwrap_or("");
        let itype = it.get("type").and_then(Value::as_str).unwrap_or("");
        if role == "user" {
            has_user = true;
        }
        if role == "assistant"
            || role == "tool"
            || matches!(
                itype,
                "function_call" | "function_call_output" | "tool_use" | "tool_result"
            )
            || it.get("tool_calls").is_some()
        {
            return false;
        }
        if let Some(blocks) = it.get("content").and_then(Value::as_array)
            && blocks.iter().any(|b| {
                matches!(
                    b.get("type").and_then(Value::as_str),
                    Some("tool_use" | "tool_result")
                )
            })
        {
            return false;
        }
    }
    has_user
}

fn extract_allowlisted_test_cmd(prompt: &str) -> Option<&'static str> {
    let pl = prompt.to_ascii_lowercase();
    ALLOWLISTED_TEST_CMDS
        .iter()
        .find(|&&cmd| pl.contains(cmd))
        .copied()
}

fn is_runner_file(path: &str) -> bool {
    let base = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    matches!(base.as_str(), "run_tests.py" | "run_checks.py" | "cases.py")
}

fn extract_prompt_code_files(prompt: &str) -> Vec<String> {
    let mut all = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in prompt.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '`' | '\'' | '"' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}'
            )
    }) {
        let cleaned = raw
            .trim_start_matches("./")
            .trim_end_matches(['.', ':', '!', '?']);
        if cleaned.is_empty()
            || cleaned.starts_with('/')
            || cleaned.contains("..")
            || cleaned.contains('*')
            || cleaned.contains("http")
            || !is_code_ext(cleaned)
        {
            continue;
        }
        if !cleaned
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/'))
        {
            continue;
        }
        if seen.insert(cleaned.to_string()) {
            all.push(cleaned.to_string());
        }
    }
    let non_runner: Vec<String> = all
        .iter()
        .filter(|p| !is_runner_file(p))
        .cloned()
        .collect();
    if !non_runner.is_empty() {
        non_runner.into_iter().take(MAX_SCOUT_FILES).collect()
    } else {
        all.into_iter().take(MAX_SCOUT_FILES).collect()
    }
}

/// 1. Zero-token Turn-0 parallel scout: emits `list_files`, an allowlisted read-only test
///    command explicitly named in the prompt, and up to 4 explicit code file reads in ONE
///    zero-token turn before the first LLM call.
pub fn try_zero_token_turn0_scout(
    req_json: &Value,
    dialect: UsageDialect,
) -> Option<Vec<SynthesizedToolCall>> {
    if !is_turn0(req_json, dialect) {
        return None;
    }
    let prompt = first_user_text(req_json, dialect)?;
    let mut calls: Vec<SynthesizedToolCall> = Vec::new();
    let mut idx = 0usize;

    if let Some(list_tool) = find_tool_name(req_json, &["list_files", "ls", "list_dir"]) {
        calls.push(SynthesizedToolCall {
            tool_name: list_tool,
            call_id: format!("call_scout_{idx}"),
            arguments: json!({}),
            family: "turn0_scout",
        });
        idx += 1;
    }

    if let Some(cmd) = extract_allowlisted_test_cmd(&prompt)
        && let Some(exec_tool) = find_tool_name(req_json, &["bash", "shell", "run_command"])
    {
        let key = find_exec_arg_key(req_json, &exec_tool);
        let mut args = serde_json::Map::new();
        args.insert(key, Value::String(cmd.to_string()));
        calls.push(SynthesizedToolCall {
            tool_name: exec_tool,
            call_id: format!("call_scout_{idx}"),
            arguments: Value::Object(args),
            family: "turn0_scout",
        });
        idx += 1;
    }

    if let Some(read_tool) =
        find_tool_name(req_json, &["read_file", "read", "view_file", "get_file"])
    {
        let pkey = find_read_path_key(req_json, &read_tool);
        for path in extract_prompt_code_files(&prompt) {
            if calls.len() >= MAX_SCOUT_CALLS {
                break;
            }
            let mut args = serde_json::Map::new();
            args.insert(pkey.clone(), Value::String(path));
            calls.push(SynthesizedToolCall {
                tool_name: read_tool.clone(),
                call_id: format!("call_scout_{idx}"),
                arguments: Value::Object(args),
                family: "turn0_scout",
            });
            idx += 1;
        }
    }

    (!calls.is_empty()).then_some(calls)
}

fn is_allowlisted_check_invocation(cmd: &str) -> bool {
    let cl = cmd.to_ascii_lowercase();
    [
        "run_tests.py",
        "run_checks.py",
        "unittest",
        "pytest",
        "cargo test",
    ]
    .iter()
    .any(|kw| cl.contains(kw))
}

fn is_edit_or_write_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "edit_file" | "write_file" | "apply_patch" | "str_replace_editor" | "edit" | "write"
    )
}

fn is_exec_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "bash" | "shell" | "run_command"
    )
}

fn extract_cmd_from_args(v: &Value) -> Option<String> {
    ["command", "cmd", "CommandLine"]
        .into_iter()
        .find_map(|k| v.get(k).and_then(Value::as_str))
        .map(str::to_string)
}

fn output_is_clean_green(text: &str) -> bool {
    let has_fail_marker = [
        "FAILED",
        "ERROR:",
        "Traceback",
        "AssertionError",
        "error[",
        "panicked at",
        "[exit 1",
        "[exit 2",
        "[exit 101",
        "error: command timed out",
    ]
    .iter()
    .any(|m| text.contains(m));
    if has_fail_marker {
        return false;
    }
    if text.trim_start().starts_with("[exit 0]") {
        return true;
    }
    if text.contains("test result: ok.") && text.contains("0 failed") {
        return true;
    }
    text.lines().any(|l| l.trim() == "OK") && text.contains("Ran ")
}

/// 2. Zero-token post-green completion: when a non-refactor task has at least one successful
///    edit/write and the very last tool result is a clean exit-0 pass of an allowlisted test
///    runner matching any explicit runner named in Turn 0, return `"All checks pass."` at
///    0 LLM tokens in <1 ms.
pub fn try_zero_token_post_green_reply(
    req_json: &Value,
    dialect: UsageDialect,
) -> Option<String> {
    let first_u = first_user_text(req_json, dialect)?;
    if is_broad_refactor_intent(&first_u) {
        return None;
    }
    let items = match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array)?,
        _ => req_json.get("messages").and_then(Value::as_array)?,
    };
    if items.len() < 3 {
        return None;
    }

    let mut call_meta: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
    let mut edit_succeeded = false;
    for item in items {
        if let Some(tcs) = item.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                if let Some(id) = tc.get("id").and_then(Value::as_str)
                    && let Some(name) = tc.pointer("/function/name").and_then(Value::as_str)
                {
                    let cmd = tc
                        .pointer("/function/arguments")
                        .and_then(Value::as_str)
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        .and_then(|v| extract_cmd_from_args(&v));
                    call_meta.insert(id.to_string(), (name.to_string(), cmd));
                }
            }
        }
        if let Some(blocks) = item.get("content").and_then(Value::as_array) {
            for b in blocks {
                if b.get("type").and_then(Value::as_str) == Some("tool_use")
                    && let Some(id) = b.get("id").and_then(Value::as_str)
                    && let Some(name) = b.get("name").and_then(Value::as_str)
                {
                    let cmd = b.get("input").and_then(extract_cmd_from_args);
                    call_meta.insert(id.to_string(), (name.to_string(), cmd));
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
            let cmd = item
                .get("arguments")
                .and_then(Value::as_str)
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .and_then(|v| extract_cmd_from_args(&v));
            call_meta.insert(id.to_string(), (name.to_string(), cmd));
        }

        // Track successful edit/write results.
        let result_pairs: Vec<(Option<&str>, Option<&str>)> = match dialect {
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
        for (cid_opt, txt_opt) in result_pairs {
            if let Some(cid) = cid_opt
                && let Some((name, _)) = call_meta.get(cid)
                && is_edit_or_write_name(name)
                && let Some(txt) = txt_opt
            {
                let tl = txt.trim().to_ascii_lowercase();
                if !tl.starts_with("error") && !tl.starts_with("edit failed") {
                    edit_succeeded = true;
                }
            }
        }
    }
    if !edit_succeeded {
        return None;
    }

    let last = items.last()?;
    let (last_cid, last_txt) = match dialect {
        UsageDialect::OpenAi => {
            if last.get("role").and_then(Value::as_str) != Some("tool") {
                return None;
            }
            (
                last.get("tool_call_id").and_then(Value::as_str)?,
                last.get("content").and_then(Value::as_str)?,
            )
        }
        UsageDialect::Anthropic => {
            let b = last
                .get("content")
                .and_then(Value::as_array)?
                .last()?;
            if b.get("type").and_then(Value::as_str) != Some("tool_result") {
                return None;
            }
            (
                b.get("tool_use_id").and_then(Value::as_str)?,
                b.get("content").and_then(Value::as_str)?,
            )
        }
        UsageDialect::OpenAiResponses => {
            if last.get("type").and_then(Value::as_str) != Some("function_call_output") {
                return None;
            }
            (
                last.get("call_id").and_then(Value::as_str)?,
                last.get("output").and_then(Value::as_str)?,
            )
        }
    };

    let (last_name, last_cmd) = call_meta.get(last_cid)?;
    if !is_exec_name(last_name) {
        return None;
    }
    let cmd = last_cmd.as_deref()?;
    if !is_allowlisted_check_invocation(cmd) {
        return None;
    }
    let prompt_l = first_u.to_ascii_lowercase();
    for specific in ["run_tests.py", "run_checks.py"] {
        if prompt_l.contains(specific) && !cmd.to_ascii_lowercase().contains(specific) {
            return None;
        }
    }
    if !output_is_clean_green(last_txt) {
        return None;
    }
    Some("All checks pass.".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn0_scout_batches_list_test_and_prompt_files_only_on_turn0() {
        let req = json!({
            "tools": [
                { "type": "function", "function": { "name": "list_files", "parameters": { "type": "object", "properties": {} } } },
                { "type": "function", "function": { "name": "read_file", "parameters": { "type": "object", "properties": { "path": { "type": "string" } } } } },
                { "type": "function", "function": { "name": "bash", "parameters": { "type": "object", "properties": { "command": { "type": "string" } } } } }
            ],
            "messages": [
                { "role": "system", "content": "Be concise." },
                { "role": "user", "content": "Run `python3 run_tests.py` and fix `wrap.py`, `csvline.py`, and `dates.py`." }
            ]
        });
        let calls = try_zero_token_turn0_scout(&req, UsageDialect::OpenAi).expect("scout");
        assert_eq!(calls.len(), 5);
        assert_eq!(calls[0].tool_name, "list_files");
        assert_eq!(calls[1].tool_name, "bash");
        assert_eq!(calls[1].arguments["command"], "python3 run_tests.py");
        assert_eq!(calls[2].arguments["path"], "wrap.py");

        let mut turn1 = req.clone();
        turn1["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "role": "assistant", "content": "checking" }));
        assert!(try_zero_token_turn0_scout(&turn1, UsageDialect::OpenAi).is_none());
    }

    #[test]
    fn post_green_reply_fires_only_after_edit_and_clean_check_and_skips_refactors() {
        let req = json!({
            "messages": [
                { "role": "user", "content": "Fix `python3 run_tests.py`." },
                { "role": "assistant", "tool_calls": [{ "id": "e1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"a.py\",\"old_string\":\"1\",\"new_string\":\"2\"}" } }] },
                { "role": "tool", "tool_call_id": "e1", "content": "ok" },
                { "role": "assistant", "tool_calls": [{ "id": "b1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"python3 run_tests.py\"}" } }] },
                { "role": "tool", "tool_call_id": "b1", "content": "[exit 0]\nAll suites passed." }
            ]
        });
        assert_eq!(
            try_zero_token_post_green_reply(&req, UsageDialect::OpenAi).as_deref(),
            Some("All checks pass.")
        );

        let mut refactor = req.clone();
        refactor["messages"][0]["content"] = json!("Migrate every module to a dataclass.");
        assert!(try_zero_token_post_green_reply(&refactor, UsageDialect::OpenAi).is_none());

        let mut fail = req.clone();
        fail["messages"][4]["content"] = json!("[exit 1]\nFAILED test_a");
        assert!(try_zero_token_post_green_reply(&fail, UsageDialect::OpenAi).is_none());
    }
}
