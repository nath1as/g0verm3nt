//! Parsing of streamed tool-call argument text from weak or non-conforming models.
//!
//! Every dialect hands the raw argument text here. A JSON object passes through unchanged. Anything
//! else is either repaired (a short list of unambiguous fixes, accepted only when the result
//! validates against the tool's input schema) or reported as malformed. Nothing here ever fails a
//! turn; the engine answers a malformed call with an error tool result.

use std::collections::HashMap;

use serde_json::{Map, Value};

use crate::schema::{MalformedArgs, ToolCall, ToolDef};

/// Result of interpreting raw argument text.
#[derive(Debug, Clone, PartialEq)]
pub enum ParsedArgs {
    /// Valid JSON object as sent.
    Ok(Value),
    /// Reconstructed by a safe repair that validates against the schema.
    Repaired(Value),
    /// Not a JSON object and not safely repairable.
    Malformed { raw: String, error: String },
}

/// Map of tool name to input schema for the tools offered on a request.
pub fn schema_map(tools: &[ToolDef]) -> HashMap<String, Value> {
    tools
        .iter()
        .map(|t| (t.name.clone(), t.input_schema.clone()))
        .collect()
}

/// Build a [`ToolCall`] from raw argument text.
pub fn tool_call_from_raw(
    id: String,
    name: String,
    raw: &str,
    schema: Option<&Value>,
) -> ToolCall {
    let (arguments, malformed, repaired) = match parse_tool_arguments(raw, schema) {
        ParsedArgs::Ok(v) => (v, None, false),
        ParsedArgs::Repaired(v) => (v, None, true),
        ParsedArgs::Malformed { raw, error } => (
            Value::Object(Map::new()),
            Some(MalformedArgs { raw, error }),
            false,
        ),
    };
    ToolCall {
        id,
        name,
        arguments,
        malformed,
        repaired,
    }
}

/// Interpret raw argument text. Empty text means "no arguments" (`{}`).
pub fn parse_tool_arguments(raw: &str, schema: Option<&Value>) -> ParsedArgs {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return ParsedArgs::Ok(Value::Object(Map::new()));
    }
    let error = match serde_json::from_str::<Value>(trimmed) {
        Ok(v @ Value::Object(_)) => return ParsedArgs::Ok(v),
        Ok(other) => format!("expected a JSON object, got {}", json_kind(&other)),
        Err(e) => e.to_string(),
    };
    if let Some(fixed) = repair(trimmed, schema) {
        return ParsedArgs::Repaired(fixed);
    }
    ParsedArgs::Malformed {
        raw: raw.to_string(),
        error,
    }
}

fn json_kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// Try the unambiguous repairs in order. A candidate counts only if it parses to an object that
/// validates against `schema`. Without a schema nothing is repaired.
fn repair(text: &str, schema: Option<&Value>) -> Option<Value> {
    let schema = schema?;
    if !text.starts_with('{') && !text.starts_with('\u{201c}') {
        return None;
    }
    let accept = |candidate: &str| -> Option<Value> {
        match serde_json::from_str::<Value>(candidate) {
            Ok(v @ Value::Object(_)) if validates(&v, schema) => Some(v),
            _ => None,
        }
    };

    // Smart double quotes used as string delimiters, then trailing commas.
    let straight: String = text
        .chars()
        .map(|c| if c == '\u{201c}' || c == '\u{201d}' { '"' } else { c })
        .collect();
    let uncommaed = strip_trailing_commas(&straight);
    for cand in [&straight, &uncommaed] {
        if let Some(v) = accept(cand) {
            return Some(v);
        }
    }
    // Missing final brace, only when the text ends on a value that is certainly complete.
    if !uncommaed.ends_with('}') {
        let body = uncommaed.trim_end().trim_end_matches(',').trim_end();
        if ends_on_complete_value(body) {
            if let Some(v) = accept(&format!("{body}}}")) {
                return Some(v);
            }
        }
    }
    repair_unquoted_string(&straight, schema).filter(|v| validates(v, schema))
}

/// Remove commas that directly precede `}` or `]` (outside strings).
fn strip_trailing_commas(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let (mut in_str, mut esc) = (false, false);
    for (i, &c) in chars.iter().enumerate() {
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        if c == '"' {
            in_str = true;
        } else if c == ',' {
            let next = chars[i + 1..].iter().find(|c| !c.is_whitespace());
            if matches!(next, Some('}') | Some(']')) {
                continue;
            }
        }
        out.push(c);
    }
    out
}

fn ends_on_complete_value(body: &str) -> bool {
    body.ends_with('"')
        || body.ends_with('}')
        || body.ends_with(']')
        || body.ends_with("true")
        || body.ends_with("false")
        || body.ends_with("null")
}

/// `{"key": raw text}` where `key` is a string-typed property: the value runs to the last `}`.
/// Refused when the text could hold more than one parameter or the value could be another JSON type.
fn repair_unquoted_string(text: &str, schema: &Value) -> Option<Value> {
    let inner = text.strip_prefix('{')?.trim_end().strip_suffix('}')?;
    let inner = inner.trim_start().strip_prefix('"')?;
    let (key, rest) = inner.split_once('"')?;
    let rest = rest.trim_start().strip_prefix(':')?.trim();
    if rest.is_empty()
        || rest.ends_with(',')
        || rest.contains('"')
        || rest.contains('\n')
        || rest.starts_with('{')
        || rest.starts_with('[')
        || serde_json::from_str::<Value>(rest).is_ok()
        || looks_like_next_pair(rest)
    {
        return None;
    }
    let ty = schema.pointer(&format!("/properties/{}/type", escape_pointer(key)))?;
    if ty != "string" {
        return None;
    }
    let mut obj = Map::new();
    obj.insert(key.to_string(), Value::String(rest.to_string()));
    Some(Value::Object(obj))
}

fn escape_pointer(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

/// True when `rest` contains `, name:` which suggests further parameters follow.
fn looks_like_next_pair(rest: &str) -> bool {
    let mut parts = rest.split(',').skip(1);
    parts.any(|p| {
        let p = p.trim_start();
        let ident: String = p
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        !ident.is_empty() && p[ident.len()..].trim_start().starts_with(':')
    })
}

/// Minimal validation of an argument object against a tool input schema: required keys present
/// and top-level property types match. Unknown keywords are ignored.
pub fn validates(args: &Value, schema: &Value) -> bool {
    let Some(obj) = args.as_object() else {
        return false;
    };
    if let Some(req) = schema.get("required").and_then(Value::as_array) {
        if req
            .iter()
            .filter_map(Value::as_str)
            .any(|k| !obj.contains_key(k))
        {
            return false;
        }
    }
    if let Some(props) = schema.get("properties").and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(ty) = props.get(k).and_then(|p| p.get("type")) {
                if !type_matches(v, ty) {
                    return false;
                }
            }
        }
    }
    true
}

fn type_matches(v: &Value, ty: &Value) -> bool {
    match ty {
        Value::String(t) => match t.as_str() {
            "string" => v.is_string(),
            "integer" => v.is_i64() || v.is_u64(),
            "number" => v.is_number(),
            "boolean" => v.is_boolean(),
            "array" => v.is_array(),
            "object" => v.is_object(),
            "null" => v.is_null(),
            _ => true,
        },
        Value::Array(ts) => ts.iter().any(|t| type_matches(v, t)),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Value {
        json!({"type":"object","properties":{"path":{"type":"string"},"n":{"type":"integer"}},"required":["path"]})
    }

    fn malformed(raw: &str) -> bool {
        matches!(
            parse_tool_arguments(raw, Some(&schema())),
            ParsedArgs::Malformed { .. }
        )
    }

    #[test]
    fn valid_object_and_empty_pass_through() {
        assert_eq!(
            parse_tool_arguments(r#"{"path":"a"}"#, Some(&schema())),
            ParsedArgs::Ok(json!({"path":"a"}))
        );
        assert_eq!(parse_tool_arguments("  ", None), ParsedArgs::Ok(json!({})));
    }

    #[test]
    fn array_scalar_and_garbage_are_malformed() {
        assert!(malformed(r#"["a"]"#));
        assert!(malformed("42"));
        assert!(malformed("null"));
        assert!(malformed("not json"));
        match parse_tool_arguments(r#"["a"]"#, None) {
            ParsedArgs::Malformed { raw, error } => {
                assert_eq!(raw, r#"["a"]"#);
                assert!(error.contains("array"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn truncated_object_is_malformed() {
        assert!(malformed(r#"{"path": "/tm"#));
        assert!(malformed(r#"{"path": "a", "n": "#));
        assert!(malformed(r#"{"path": "a", "n": 12"#)); // number may be cut short
    }

    #[test]
    fn repairs_trailing_commas() {
        assert_eq!(
            parse_tool_arguments(r#"{"path": "a", "n": 1,}"#, Some(&schema())),
            ParsedArgs::Repaired(json!({"path":"a","n":1}))
        );
    }

    #[test]
    fn repairs_smart_quotes() {
        assert_eq!(
            parse_tool_arguments("{\u{201c}path\u{201d}: \u{201c}a b\u{201d}}", Some(&schema())),
            ParsedArgs::Repaired(json!({"path":"a b"}))
        );
    }

    #[test]
    fn repairs_missing_final_brace_after_complete_value() {
        assert_eq!(
            parse_tool_arguments(r#"{"path": "a""#, Some(&schema())),
            ParsedArgs::Repaired(json!({"path":"a"}))
        );
    }

    #[test]
    fn repairs_unquoted_string_for_string_param() {
        assert_eq!(
            parse_tool_arguments("{\"path\": /tmp/x y}", Some(&schema())),
            ParsedArgs::Repaired(json!({"path":"/tmp/x y"}))
        );
    }

    #[test]
    fn unquoted_string_not_repaired_when_ambiguous_or_wrong_type() {
        // integer-typed property
        assert!(malformed("{\"n\": abc}"));
        // looks like more parameters
        assert!(malformed("{\"path\": /a, n: 3}"));
        // value contains a quote
        assert!(malformed("{\"path\": /a \"b}"));
        // unknown property: required key missing
        assert!(malformed("{\"other\": /a}"));
    }

    #[test]
    fn repair_requires_schema_validation() {
        // trailing comma but required key absent
        assert!(malformed(r#"{"n": 1,}"#));
        // wrong type
        assert!(malformed(r#"{"path": 5,}"#));
        // no schema: never repaired
        assert!(matches!(
            parse_tool_arguments(r#"{"path": "a",}"#, None),
            ParsedArgs::Malformed { .. }
        ));
    }
}
