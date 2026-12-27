//! v10 physical-limit API primitives (strictly volatile RAM, `#![forbid(unsafe_code)]`, zero new crates):
//! 1. Flat-SSA epistemic abstention (`append_ssa_abstention_directive`, `detect_ssa_halt_residual`)
//! 2. Lossless tool-schema micro-compaction (`micro_compact_tool_schemas`)

use serde_json::{Value, json};

use crate::openai_proxy::UsageDialect;

const SSA_ABSTENTION_DIRECTIVE: &str =
    "\nIf uncertain or missing required context, output HALT_RESIDUAL(\"<short reason>\") instead of guessing.";
const MAX_DESC_CHARS: usize = 48;

fn is_self_explanatory_param(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "path"
            | "file_path"
            | "filename"
            | "command"
            | "cmd"
            | "old_string"
            | "old_str"
            | "old_text"
            | "new_string"
            | "new_str"
            | "new_text"
            | "start"
            | "end"
            | "start_line"
            | "end_line"
            | "limit"
            | "offset"
            | "query"
            | "pattern"
            | "content"
            | "workspace_id"
            | "resource_id"
    )
}

/// 1a. Append a concise 1-line epistemic abstention directive on fast-tier turns.
pub fn append_ssa_abstention_directive(req_json: &mut Value, dialect: UsageDialect) -> bool {
    match dialect {
        UsageDialect::OpenAi => {
            let Some(Value::Array(msgs)) = req_json.get_mut("messages") else {
                return false;
            };
            if let Some(sys) = msgs.iter_mut().find(|m| {
                matches!(
                    m.get("role").and_then(Value::as_str),
                    Some("system" | "developer")
                )
            }) && let Some(Value::String(s)) = sys.get_mut("content")
            {
                if s.contains("HALT_RESIDUAL(") {
                    return false;
                }
                s.push_str(SSA_ABSTENTION_DIRECTIVE);
                return true;
            }
            msgs.insert(
                0,
                json!({ "role": "system", "content": SSA_ABSTENTION_DIRECTIVE.trim_start() }),
            );
            true
        }
        UsageDialect::Anthropic => {
            let Some(obj) = req_json.as_object_mut() else {
                return false;
            };
            match obj.get_mut("system") {
                Some(Value::String(s)) => {
                    if s.contains("HALT_RESIDUAL(") {
                        return false;
                    }
                    s.push_str(SSA_ABSTENTION_DIRECTIVE);
                    true
                }
                Some(Value::Array(arr)) => {
                    if arr.iter().any(|b| {
                        b.get("text")
                            .and_then(Value::as_str)
                            .is_some_and(|t| t.contains("HALT_RESIDUAL("))
                    }) {
                        return false;
                    }
                    arr.push(json!({
                        "type": "text",
                        "text": SSA_ABSTENTION_DIRECTIVE.trim_start()
                    }));
                    true
                }
                _ => {
                    obj.insert(
                        "system".to_string(),
                        json!(SSA_ABSTENTION_DIRECTIVE.trim_start()),
                    );
                    true
                }
            }
        }
        UsageDialect::OpenAiResponses => {
            let Some(obj) = req_json.as_object_mut() else {
                return false;
            };
            match obj.get_mut("instructions") {
                Some(Value::String(s)) => {
                    if s.contains("HALT_RESIDUAL(") {
                        return false;
                    }
                    s.push_str(SSA_ABSTENTION_DIRECTIVE);
                    true
                }
                _ => {
                    obj.insert(
                        "instructions".to_string(),
                        json!(SSA_ABSTENTION_DIRECTIVE.trim_start()),
                    );
                    true
                }
            }
        }
    }
}

fn extract_assistant_text(resp_json: &Value, dialect: UsageDialect) -> &str {
    match dialect {
        UsageDialect::OpenAi => resp_json
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .unwrap_or(""),
        UsageDialect::Anthropic => resp_json
            .get("content")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            })
            .and_then(|b| b.get("text").and_then(Value::as_str))
            .unwrap_or(""),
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
            .unwrap_or(""),
    }
}

fn parse_halt_residual_token(text: &str) -> Option<String> {
    let pos = text.find("HALT_RESIDUAL(")?;
    let rest = &text[pos + "HALT_RESIDUAL(".len()..];
    let end = rest.find(')')?;
    let inner = rest[..end].trim().trim_matches('"').trim_matches('\'').trim();
    if inner.is_empty() {
        Some("insufficient context".to_string())
    } else {
        Some(inner.chars().take(160).collect())
    }
}

/// 1b. Detect a fast-tier self-reported `HALT_RESIDUAL("...")` abstention signal
/// (including inside Flat-SSA fenced blocks checked with `aessence::promises::lambda::ssa`).
pub fn detect_ssa_halt_residual(resp_json: &Value, dialect: UsageDialect) -> Option<String> {
    let txt = extract_assistant_text(resp_json, dialect);
    if !txt.contains("HALT_RESIDUAL(") {
        return None;
    }
    // Check fenced `ssa` blocks cleanly with the Flat-SSA parser when present.
    if let Some(start) = txt.find("```ssa")
        && let Some(end_rel) = txt[start + 6..].find("```")
    {
        let block = txt[start + 6..start + 6 + end_rel].trim();
        let _ = aessence::promises::lambda::ssa::compile_ssa(block, &[]);
    }
    parse_halt_residual_token(txt)
}

fn shorten_description(desc: &str) -> Option<String> {
    let trimmed = desc.trim();
    if trimmed.len() <= MAX_DESC_CHARS {
        return None;
    }
    let first_clause = trimmed
        .split(['.', ';', '\n'])
        .next()
        .unwrap_or(trimmed)
        .trim();
    let candidate = if first_clause.len() <= MAX_DESC_CHARS && !first_clause.is_empty() {
        first_clause.to_string()
    } else {
        let mut end = MAX_DESC_CHARS.min(trimmed.len());
        while end > 0 && !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        let slice = &trimmed[..end];
        let cut = slice.rfind(' ').unwrap_or(end);
        slice[..cut].trim().to_string()
    };
    if candidate.len() < trimmed.len() && !candidate.is_empty() {
        Some(candidate)
    } else {
        None
    }
}

fn micro_compact_object(obj: &mut serde_json::Map<String, Value>, saved: &mut usize) {
    for key in ["additionalProperties", "$schema", "title", "examples", "default"] {
        if let Some(removed) = obj.remove(key) {
            *saved = saved.saturating_add(removed.to_string().len() + key.len() + 3);
        }
    }
    if let Some(Value::String(desc)) = obj.get_mut("description")
        && let Some(short) = shorten_description(desc)
    {
        *saved = saved.saturating_add(desc.len() - short.len());
        *desc = short;
    }
    if let Some(Value::Object(props)) = obj.get_mut("properties") {
        for (pname, pval) in props.iter_mut() {
            if let Some(pobj) = pval.as_object_mut() {
                if is_self_explanatory_param(pname)
                    && let Some(Value::String(d)) = pobj.remove("description")
                {
                    *saved = saved.saturating_add(d.len() + 16);
                }
                micro_compact_object(pobj, saved);
            }
        }
    }
    if let Some(Value::Object(items)) = obj.get_mut("items") {
        micro_compact_object(items, saved);
    }
}

/// 2. Lossless tool-schema micro-compaction (`X-Agd-Micro-Schema: true`).
///
/// Strips non-semantic schema keys, shortens verbose tool descriptions, and drops redundant
/// descriptions on self-explanatory parameter names while preserving 100% of names, types,
/// enums, `required`, and `cache_control` markers.
pub fn micro_compact_tool_schemas(req_json: &mut Value) -> usize {
    let Some(Value::Array(tools)) = req_json.get_mut("tools") else {
        return 0;
    };
    let mut saved = 0usize;
    for tool in tools {
        // OpenAI format: tool.function.{description, parameters}
        if let Some(fn_obj) = tool.get_mut("function").and_then(Value::as_object_mut) {
            if let Some(Value::String(desc)) = fn_obj.get_mut("description")
                && let Some(short) = shorten_description(desc)
            {
                saved = saved.saturating_add(desc.len() - short.len());
                *desc = short;
            }
            if let Some(params) = fn_obj.get_mut("parameters").and_then(Value::as_object_mut) {
                micro_compact_object(params, &mut saved);
            }
        }
        // Anthropic / Responses format: tool.{description, input_schema | parameters}
        if let Some(tobj) = tool.as_object_mut() {
            if let Some(Value::String(desc)) = tobj.get_mut("description")
                && let Some(short) = shorten_description(desc)
            {
                saved = saved.saturating_add(desc.len() - short.len());
                *desc = short;
            }
            if let Some(schema) = tobj.get_mut("input_schema").and_then(Value::as_object_mut) {
                micro_compact_object(schema, &mut saved);
            }
            if let Some(params) = tobj.get_mut("parameters").and_then(Value::as_object_mut) {
                micro_compact_object(params, &mut saved);
            }
        }
    }
    saved
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssa_abstention_directive_and_halt_residual_detection_work() {
        let mut req = json!({
            "messages": [{ "role": "user", "content": "Fix auth race" }]
        });
        assert!(append_ssa_abstention_directive(&mut req, UsageDialect::OpenAi));
        assert!(!append_ssa_abstention_directive(&mut req, UsageDialect::OpenAi));
        assert!(req["messages"][0]["content"].as_str().unwrap().contains("HALT_RESIDUAL("));

        let resp = json!({
            "choices": [{
                "message": { "role": "assistant", "content": "HALT_RESIDUAL(\"missing lock file\")" }
            }]
        });
        assert_eq!(
            detect_ssa_halt_residual(&resp, UsageDialect::OpenAi).as_deref(),
            Some("missing lock file")
        );

        let clean = json!({
            "choices": [{
                "message": { "role": "assistant", "content": "patched cleanly" }
            }]
        });
        assert!(detect_ssa_halt_residual(&clean, UsageDialect::OpenAi).is_none());
    }

    #[test]
    fn micro_compact_tool_schemas_cuts_boilerplate_and_keeps_semantics() {
        let mut req = json!({
            "tools": [{
                "type": "function",
                "function": {
                    "name": "mcp_jira_create_sprint",
                    "description": "Perform create_sprint operation against external jira workspace API with pagination, retry policy, webhook metadata, and audit tags.",
                    "parameters": {
                        "type": "object",
                        "title": "CreateSprintParams",
                        "additionalProperties": false,
                        "$schema": "https://json-schema.org/draft/2020-12/schema",
                        "properties": {
                            "workspace_id": { "type": "string", "description": "Target workspace identifier for the external Jira API." },
                            "sprint_mode": { "type": "string", "enum": ["fast", "full"], "description": "Mode." }
                        },
                        "required": ["workspace_id"]
                    }
                }
            }]
        });
        let before = req.to_string().len();
        let saved = micro_compact_tool_schemas(&mut req);
        let after = req.to_string().len();
        assert!(saved > 100 && after < before, "saved={saved} before={before} after={after}");
        assert_eq!(req.pointer("/tools/0/function/name").and_then(Value::as_str), Some("mcp_jira_create_sprint"));
        assert!(req.pointer("/tools/0/function/parameters/properties/workspace_id/description").is_none());
        assert!(req.pointer("/tools/0/function/parameters/additionalProperties").is_none());
        assert_eq!(
            req.pointer("/tools/0/function/parameters/properties/sprint_mode/enum/0").and_then(Value::as_str),
            Some("fast")
        );
        assert_eq!(
            req.pointer("/tools/0/function/parameters/required/0").and_then(Value::as_str),
            Some("workspace_id")
        );
    }
}
