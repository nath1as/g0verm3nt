//! v5 physical-limit API primitives (strictly volatile RAM, `#![forbid(unsafe_code)]`, zero new crates):
//! 1. Exact minimax adaptive triage (`aessence::decision::DecisionTable` + `Work`/`WorkStep`)
//! 2. One-turn conditional plan unrolling & edit+verify fusion (`aessence::plan_ir`)
//! 3. Three-way subtraction: existence drift auto-repair & practice graceful budget landing
//! 4. Lossless tabular factoring for homogeneous MCP JSON arrays (`{"_cols":[...],"_rows":[[...]]}`)

use std::collections::{BTreeMap, HashSet};

use aessence::decision::{DecisionTable, Work, WorkStep};
use aessence::plan_ir::{PlanStep, parse_plan_ir, validate_plan_ir};
use serde_json::{Value, json};

use crate::api_limits::rehydrate_compact_edit_tool_calls;
use crate::api_limits_v3::verify_semantic_draft;
use crate::api_limits_v4::estimate_actual_usd;
use crate::openai_proxy::{UsageDialect, ZdrMeterSummary};
use crate::proxy_accel::{
    find_all_file_contents_in_history_with_last, find_edit_tool_spec,
};

const MAX_TRIAGE_PROBES: usize = 10;
const MIN_TABULAR_LEN: usize = 4;
const BUDGET_CONSERVE_RATIO: f64 = 0.85;

/// Optimal next diagnostic probe chosen by exact minimax work planning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TriageProbe {
    pub path: String,
    pub symbol: Option<String>,
    pub est_cost: u64,
}

#[derive(Clone, Debug)]
struct CandidateDiag {
    path: String,
    symbol: Option<String>,
    is_primary_error: bool,
    mentions: u64,
    scenario_bits: u64,
}

fn is_code_ext(path: &str) -> bool {
    const EXTS: &[&str] = &[
        ".rs", ".py", ".ts", ".tsx", ".js", ".jsx", ".go", ".c", ".h", ".cc", ".cpp", ".java",
        ".toml", ".json",
    ];
    EXTS.iter().any(|ext| path.ends_with(ext))
}

fn is_valid_rel_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 160
        && !path.starts_with('/')
        && !path.contains("..")
        && !path.contains('\\')
        && !path.contains('\0')
        && is_code_ext(path)
}

fn extract_path_and_symbol(line: &str) -> Option<(String, Option<String>)> {
    let mut found_path: Option<String> = None;
    for raw in line.split(|c: char| {
        c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | '"' | '\'' | '`')
    }) {
        let stripped = raw.trim_start_matches("./").trim_end_matches(':');
        let path_part = stripped.split(':').next().unwrap_or("");
        if is_valid_rel_path(path_part) {
            found_path = Some(path_part.to_string());
            break;
        }
    }
    let path = found_path?;
    let mut symbol: Option<String> = None;
    let tokens: Vec<&str> = line.split_whitespace().collect();
    for pair in tokens.windows(2) {
        if matches!(pair[0], "in" | "fn" | "def" | "test" | "func") {
            let sym = pair[1]
                .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != ':');
            let sym = sym.trim_matches(':');
            if sym.len() >= 2 && sym.len() <= 64 {
                symbol = Some(sym.to_string());
                break;
            }
        }
    }
    Some((path, symbol))
}

fn latest_diagnostic_text(req_json: &Value, dialect: UsageDialect) -> Option<String> {
    let items = match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array)?,
        _ => req_json.get("messages").and_then(Value::as_array)?,
    };
    let last = items.last()?;
    match dialect {
        UsageDialect::OpenAi => {
            if matches!(last.get("role").and_then(Value::as_str), Some("tool" | "user")) {
                last.get("content").and_then(Value::as_str).map(str::to_string)
            } else {
                None
            }
        }
        UsageDialect::Anthropic => {
            if last.get("role").and_then(Value::as_str) != Some("user") {
                return None;
            }
            if let Some(s) = last.get("content").and_then(Value::as_str) {
                return Some(s.to_string());
            }
            let blocks = last.get("content").and_then(Value::as_array)?;
            let mut out = String::new();
            for b in blocks {
                if matches!(
                    b.get("type").and_then(Value::as_str),
                    Some("tool_result" | "text")
                ) {
                    if let Some(s) = b.get("content").and_then(Value::as_str) {
                        out.push_str(s);
                        out.push('\n');
                    } else if let Some(s) = b.get("text").and_then(Value::as_str) {
                        out.push_str(s);
                        out.push('\n');
                    }
                }
            }
            if out.is_empty() { None } else { Some(out) }
        }
        UsageDialect::OpenAiResponses => {
            if matches!(
                last.get("type").and_then(Value::as_str),
                Some("function_call_output")
            ) {
                last.get("output").and_then(Value::as_str).map(str::to_string)
            } else if last.get("role").and_then(Value::as_str) == Some("user") {
                last.get("content").and_then(Value::as_str).map(str::to_string)
            } else {
                None
            }
        }
    }
}

/// 1. Select the information-theoretically optimal next diagnostic probe using
///    `aessence::decision::DecisionTable::next_work`.
pub fn select_minimax_next_probe(req_json: &Value, dialect: UsageDialect) -> Option<TriageProbe> {
    let diag = latest_diagnostic_text(req_json, dialect)?;
    if diag.contains("<next_probe") {
        return None;
    }

    let mut scenarios_primary: Vec<bool> = Vec::new();
    let mut cands: BTreeMap<String, CandidateDiag> = BTreeMap::new();
    let mut path_order: Vec<String> = Vec::new();

    for line in diag.lines() {
        let lower = line.to_ascii_lowercase();
        let is_diag = lower.contains("error")
            || lower.contains("fail")
            || lower.contains("panic")
            || lower.contains("traceback")
            || lower.contains("assert")
            || lower.contains("-->")
            || lower.contains("file ");
        if !is_diag {
            continue;
        }
        let Some((path, symbol)) = extract_path_and_symbol(line) else {
            continue;
        };
        if !find_all_file_contents_in_history_with_last(req_json, dialect, &path, false).is_empty()
        {
            continue;
        }
        if scenarios_primary.len() >= 64 {
            break;
        }
        let is_primary = lower.contains("error[")
            || lower.contains("failed")
            || lower.contains("assertionerror")
            || lower.contains("panic")
            || lower.contains("typeerror")
            || lower.contains("referenceerror");
        let s_idx = scenarios_primary.len();
        scenarios_primary.push(is_primary);
        let bit = 1u64 << s_idx;

        if let Some(entry) = cands.get_mut(&path) {
            entry.mentions += 1;
            entry.is_primary_error |= is_primary;
            entry.scenario_bits |= bit;
            if entry.symbol.is_none() {
                entry.symbol = symbol;
            }
        } else if path_order.len() < MAX_TRIAGE_PROBES {
            path_order.push(path.clone());
            cands.insert(
                path.clone(),
                CandidateDiag {
                    path,
                    symbol,
                    is_primary_error: is_primary,
                    mentions: 1,
                    scenario_bits: bit,
                },
            );
        }
    }

    if path_order.len() < 2 || scenarios_primary.len() < 2 {
        return None;
    }

    let count = scenarios_primary.len();
    let allowed = u64::MAX >> (64 - count);
    let mut positive = 0u64;
    for (idx, &is_p) in scenarios_primary.iter().enumerate() {
        if is_p {
            positive |= 1u64 << idx;
        }
    }
    // Ensure a non-trivial bipartition so minimax work genuinely selects among probes.
    if positive == 0 || positive == allowed {
        positive = 0;
        for idx in (0..count).step_by(2) {
            positive |= 1u64 << idx;
        }
    }

    let mut goals = Vec::with_capacity(path_order.len());
    let mut yes_masks = Vec::with_capacity(path_order.len());
    let mut works = Vec::with_capacity(path_order.len());
    let mut probes = Vec::with_capacity(path_order.len());

    for (i, path) in path_order.iter().enumerate() {
        let c = cands.get(path)?;
        let bonus = (c.mentions.saturating_sub(1) * 20).min(60);
        let est_cost = 100u64.saturating_sub(bonus).max(20);
        goals.push(i);
        yes_masks.push(c.scenario_bits & allowed);
        works.push(Work {
            cost: est_cost,
            probes: vec![i],
        });
        probes.push(TriageProbe {
            path: c.path.clone(),
            symbol: c.symbol.clone(),
            est_cost,
        });
    }

    let table = DecisionTable::from_masks(count, goals, yes_masks, positive).ok()?;
    match table.next_work(&[], &works).ok()? {
        WorkStep::Ask { goal, .. } => probes.get(goal).cloned(),
        _ => probes.into_iter().min_by_key(|p| p.est_cost),
    }
}

/// Append a forward-only opaque 1-line `<next_probe ... />` postfix onto the final tool/user turn.
pub fn append_adaptive_triage_hint(req_json: &mut Value, dialect: UsageDialect) -> bool {
    let Some(probe) = select_minimax_next_probe(req_json, dialect) else {
        return false;
    };
    let tag = match probe.symbol.as_deref() {
        Some(sym) => format!("\n<next_probe path=\"{}\" symbol=\"{sym}\" />", probe.path),
        None => format!("\n<next_probe path=\"{}\" />", probe.path),
    };
    let items = match dialect {
        UsageDialect::OpenAiResponses => req_json.get_mut("input").and_then(Value::as_array_mut),
        _ => req_json.get_mut("messages").and_then(Value::as_array_mut),
    };
    let Some(last) = items.and_then(|a| a.last_mut()) else {
        return false;
    };
    match dialect {
        UsageDialect::OpenAi => {
            if let Some(Value::String(s)) = last.get_mut("content") {
                if s.contains("<next_probe") {
                    return false;
                }
                s.push_str(&tag);
                return true;
            }
        }
        UsageDialect::Anthropic => {
            if let Some(Value::Array(blocks)) = last.get_mut("content") {
                for b in blocks.iter_mut().rev() {
                    if matches!(
                        b.get("type").and_then(Value::as_str),
                        Some("tool_result" | "text")
                    ) {
                        if let Some(Value::String(s)) = b.get_mut("content") {
                            if s.contains("<next_probe") {
                                return false;
                            }
                            s.push_str(&tag);
                            return true;
                        }
                        if let Some(Value::String(s)) = b.get_mut("text") {
                            if s.contains("<next_probe") {
                                return false;
                            }
                            s.push_str(&tag);
                            return true;
                        }
                    }
                }
            } else if let Some(Value::String(s)) = last.get_mut("content") {
                if s.contains("<next_probe") {
                    return false;
                }
                s.push_str(&tag);
                return true;
            }
        }
        UsageDialect::OpenAiResponses => {
            if let Some(Value::String(s)) = last.get_mut("output") {
                if s.contains("<next_probe") {
                    return false;
                }
                s.push_str(&tag);
                return true;
            }
            if let Some(Value::String(s)) = last.get_mut("content") {
                if s.contains("<next_probe") {
                    return false;
                }
                s.push_str(&tag);
                return true;
            }
        }
    }
    false
}

pub(crate) struct SimpleToolSpec {
    pub(crate) name: String,
    pub(crate) arg_key: String,
}

fn find_read_tool_spec(req_json: &Value) -> Option<SimpleToolSpec> {
    let tools = req_json.get("tools").and_then(Value::as_array)?;
    for t in tools {
        let name = t
            .pointer("/function/name")
            .and_then(Value::as_str)
            .or_else(|| t.get("name").and_then(Value::as_str))?;
        let nl = name.to_ascii_lowercase();
        if !matches!(
            nl.as_str(),
            "read_file" | "view_file" | "read" | "open_file" | "cat"
        ) {
            continue;
        }
        let props = t
            .pointer("/function/parameters/properties")
            .or_else(|| t.pointer("/input_schema/properties"))
            .or_else(|| t.pointer("/parameters/properties"))
            .and_then(Value::as_object)?;
        if let Some(arg_key) = ["path", "file_path", "filename"]
            .into_iter()
            .find(|k| props.contains_key(*k))
        {
            return Some(SimpleToolSpec {
                name: name.to_string(),
                arg_key: arg_key.to_string(),
            });
        }
    }
    None
}

pub(crate) fn find_exec_tool_spec(req_json: &Value) -> Option<SimpleToolSpec> {
    let tools = req_json.get("tools").and_then(Value::as_array)?;
    for t in tools {
        let name = t
            .pointer("/function/name")
            .and_then(Value::as_str)
            .or_else(|| t.get("name").and_then(Value::as_str))?;
        let nl = name.to_ascii_lowercase();
        if !matches!(
            nl.as_str(),
            "bash" | "run_command" | "shell" | "exec" | "execute" | "terminal"
        ) {
            continue;
        }
        let props = t
            .pointer("/function/parameters/properties")
            .or_else(|| t.pointer("/input_schema/properties"))
            .or_else(|| t.pointer("/parameters/properties"))
            .and_then(Value::as_object)?;
        if let Some(arg_key) = ["command", "cmd", "command_line", "CommandLine"]
            .into_iter()
            .find(|k| props.contains_key(*k))
        {
            return Some(SimpleToolSpec {
                name: name.to_string(),
                arg_key: arg_key.to_string(),
            });
        }
    }
    None
}

fn extract_plan_block(text: &str) -> Option<&str> {
    if let Some(start) = text.find("```plan") {
        let after = &text[start + 7..];
        let after = after.strip_prefix('\r').unwrap_or(after);
        let after = after.strip_prefix('\n').unwrap_or(after);
        let end = after.find("```")?;
        return Some(after[..end].trim());
    }
    if let Some(start) = text.find("<plan>") {
        let after = &text[start + 6..];
        let end = after.find("</plan>")?;
        return Some(after[..end].trim());
    }
    None
}

fn extract_response_text(resp_json: &Value, dialect: UsageDialect) -> Option<String> {
    match dialect {
        UsageDialect::OpenAi => resp_json
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .map(str::to_string),
        UsageDialect::Anthropic => {
            let blocks = resp_json.get("content").and_then(Value::as_array)?;
            let mut out = String::new();
            for b in blocks {
                if b.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(t) = b.get("text").and_then(Value::as_str)
                {
                    out.push_str(t);
                }
            }
            if out.is_empty() { None } else { Some(out) }
        }
        UsageDialect::OpenAiResponses => {
            let items = resp_json.get("output").and_then(Value::as_array)?;
            for it in items {
                if it.get("type").and_then(Value::as_str) == Some("message")
                    && let Some(cs) = it.get("content").and_then(Value::as_array)
                {
                    for c in cs {
                        if let Some(t) = c.get("text").and_then(Value::as_str) {
                            return Some(t.to_string());
                        }
                    }
                }
            }
            None
        }
    }
}

pub(crate) fn append_native_tool_call(
    resp_json: &mut Value,
    dialect: UsageDialect,
    call_id: &str,
    tool_name: &str,
    args_obj: Value,
) -> bool {
    match dialect {
        UsageDialect::OpenAi => {
            let Some(msg) = resp_json
                .pointer_mut("/choices/0/message")
                .and_then(Value::as_object_mut)
            else {
                return false;
            };
            let args_str = serde_json::to_string(&args_obj).unwrap_or_else(|_| "{}".to_string());
            let entry = json!({
                "id": call_id,
                "type": "function",
                "function": { "name": tool_name, "arguments": args_str }
            });
            match msg.get_mut("tool_calls") {
                Some(Value::Array(arr)) => arr.push(entry),
                _ => {
                    msg.insert("tool_calls".to_string(), json!([entry]));
                }
            }
            if let Some(choice) = resp_json
                .pointer_mut("/choices/0")
                .and_then(Value::as_object_mut)
            {
                choice.insert("finish_reason".to_string(), json!("tool_calls"));
            }
            true
        }
        UsageDialect::Anthropic => {
            let Some(blocks) = resp_json.get_mut("content").and_then(Value::as_array_mut) else {
                return false;
            };
            blocks.push(json!({
                "type": "tool_use",
                "id": call_id,
                "name": tool_name,
                "input": args_obj
            }));
            if let Some(obj) = resp_json.as_object_mut() {
                obj.insert("stop_reason".to_string(), json!("tool_use"));
            }
            true
        }
        UsageDialect::OpenAiResponses => {
            let Some(items) = resp_json.get_mut("output").and_then(Value::as_array_mut) else {
                return false;
            };
            let args_str = serde_json::to_string(&args_obj).unwrap_or_else(|_| "{}".to_string());
            items.push(json!({
                "type": "function_call",
                "id": call_id,
                "call_id": call_id,
                "name": tool_name,
                "arguments": args_str
            }));
            true
        }
    }
}

/// 2a. Unroll a validated `aessence::plan_ir` block (` ```plan ... ``` ` or `<plan>...</plan>`)
/// into native parallel tool calls in the same turn.
pub fn unroll_plan_ir_in_response(
    req_json: &Value,
    resp_json: &mut Value,
    dialect: UsageDialect,
) -> usize {
    let Some(text) = extract_response_text(resp_json, dialect) else {
        return 0;
    };
    let Some(plan_src) = extract_plan_block(&text) else {
        return 0;
    };
    let Ok(plan) = parse_plan_ir(plan_src) else {
        return 0;
    };
    if validate_plan_ir(&plan).is_err() {
        return 0;
    }

    let read_spec = find_read_tool_spec(req_json);
    let edit_spec = find_edit_tool_spec(req_json);
    let exec_spec = find_exec_tool_spec(req_json);

    let mut emitted = 0usize;
    for (idx, step) in plan.steps.iter().enumerate() {
        let call_id = format!("call_plan_{}", idx + 1);
        match step {
            PlanStep::Read { path, .. } => {
                if let Some(ref rs) = read_spec {
                    let mut m = serde_json::Map::new();
                    m.insert(rs.arg_key.clone(), Value::String(path.clone()));
                    if append_native_tool_call(resp_json, dialect, &call_id, &rs.name, Value::Object(m))
                    {
                        emitted += 1;
                    }
                }
            }
            PlanStep::Replace { path, old, new } => {
                if let Some(ref es) = edit_spec {
                    let mut m = serde_json::Map::new();
                    m.insert(es.path_key.clone(), Value::String(path.clone()));
                    m.insert(es.old_key.clone(), Value::String(old.clone()));
                    m.insert(es.new_key.clone(), Value::String(new.clone()));
                    if append_native_tool_call(
                        resp_json,
                        dialect,
                        &call_id,
                        &es.tool_name,
                        Value::Object(m),
                    ) {
                        emitted += 1;
                    }
                }
            }
            PlanStep::Check { cmd } => {
                if let Some(ref xs) = exec_spec {
                    let mut m = serde_json::Map::new();
                    m.insert(xs.arg_key.clone(), Value::String(cmd.clone()));
                    if append_native_tool_call(resp_json, dialect, &call_id, &xs.name, Value::Object(m))
                    {
                        emitted += 1;
                    }
                }
            }
            PlanStep::IfErr { .. } | PlanStep::Stop => break,
        }
    }
    if emitted > 0 {
        let _ = rehydrate_compact_edit_tool_calls(req_json, resp_json, dialect);
    }
    emitted
}

fn is_safe_readonly_check_cmd(cmd: &str) -> bool {
    let t = cmd.trim();
    if t.is_empty()
        || t.len() > 200
        || t.contains(';')
        || t.contains('|')
        || t.contains("&&")
        || t.contains("||")
        || t.contains('>')
        || t.contains('<')
        || t.contains('`')
        || t.contains("$(")
    {
        return false;
    }
    const SAFE_PREFIXES: &[&str] = &[
        "pytest",
        "python3 -m pytest",
        "python -m pytest",
        "python3 -m unittest",
        "python -m unittest",
        "python3 run_tests.py",
        "python3 run_checks.py",
        "python run_tests.py",
        "python run_checks.py",
        "cargo test",
        "cargo check",
        "cargo nextest",
        "npm test",
        "npm run test",
        "pnpm test",
        "vitest",
        "jest",
        "npx vitest",
        "npx jest",
        "go test",
        "tsc --noEmit",
    ];
    SAFE_PREFIXES.iter().any(|p| t.starts_with(p))
}

pub(crate) fn find_previous_check_command(
    req_json: &Value,
    dialect: UsageDialect,
    exec_name: &str,
) -> Option<String> {
    let items = match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array)?,
        _ => req_json.get("messages").and_then(Value::as_array)?,
    };
    let mut seen_assistant = 0usize;
    for item in items.iter().rev() {
        match dialect {
            UsageDialect::OpenAi => {
                if item.get("role").and_then(Value::as_str) != Some("assistant") {
                    continue;
                }
                seen_assistant += 1;
                if let Some(tcs) = item.get("tool_calls").and_then(Value::as_array) {
                    for tc in tcs {
                        let name = tc.pointer("/function/name").and_then(Value::as_str).unwrap_or("");
                        if !name.eq_ignore_ascii_case(exec_name) {
                            continue;
                        }
                        if let Some(raw_args) =
                            tc.pointer("/function/arguments").and_then(Value::as_str)
                            && let Ok(v) = serde_json::from_str::<Value>(raw_args)
                        {
                            for k in ["command", "cmd", "command_line", "CommandLine"] {
                                if let Some(cmd) = v.get(k).and_then(Value::as_str)
                                    && is_safe_readonly_check_cmd(cmd)
                                {
                                    return Some(cmd.to_string());
                                }
                            }
                        }
                    }
                }
                if seen_assistant >= 4 {
                    return None;
                }
            }
            UsageDialect::Anthropic => {
                if item.get("role").and_then(Value::as_str) != Some("assistant") {
                    continue;
                }
                seen_assistant += 1;
                if let Some(blocks) = item.get("content").and_then(Value::as_array) {
                    for b in blocks {
                        if b.get("type").and_then(Value::as_str) != Some("tool_use") {
                            continue;
                        }
                        let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                        if !name.eq_ignore_ascii_case(exec_name) {
                            continue;
                        }
                        if let Some(inp) = b.get("input") {
                            for k in ["command", "cmd", "command_line", "CommandLine"] {
                                if let Some(cmd) = inp.get(k).and_then(Value::as_str)
                                    && is_safe_readonly_check_cmd(cmd)
                                {
                                    return Some(cmd.to_string());
                                }
                            }
                        }
                    }
                }
                if seen_assistant >= 4 {
                    return None;
                }
            }
            UsageDialect::OpenAiResponses => {
                if item.get("type").and_then(Value::as_str) != Some("function_call") {
                    continue;
                }
                seen_assistant += 1;
                let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                if name.eq_ignore_ascii_case(exec_name)
                    && let Some(raw_args) = item.get("arguments").and_then(Value::as_str)
                    && let Ok(v) = serde_json::from_str::<Value>(raw_args)
                {
                    for k in ["command", "cmd", "command_line", "CommandLine"] {
                        if let Some(cmd) = v.get(k).and_then(Value::as_str)
                            && is_safe_readonly_check_cmd(cmd)
                        {
                            return Some(cmd.to_string());
                        }
                    }
                }
                if seen_assistant >= 4 {
                    return None;
                }
            }
        }
    }
    None
}

fn response_tool_names(resp_json: &Value, dialect: UsageDialect) -> Vec<String> {
    match dialect {
        UsageDialect::OpenAi => resp_json
            .pointer("/choices/0/message/tool_calls")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|tc| tc.pointer("/function/name").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        UsageDialect::Anthropic => resp_json
            .get("content")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
                    .filter_map(|b| b.get("name").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        UsageDialect::OpenAiResponses => resp_json
            .get("output")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter(|it| it.get("type").and_then(Value::as_str) == Some("function_call"))
                    .filter_map(|it| it.get("name").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
    }
}

fn infer_check_command_from_listing(listing: &str) -> Option<&'static str> {
    let mut has_cargo = false;
    let mut has_run_tests = false;
    let mut has_run_checks = false;
    let mut has_py_test = false;
    let mut has_go_mod = false;
    for raw in listing.lines() {
        let p = raw.trim().trim_start_matches("./");
        let base = p.rsplit('/').next().unwrap_or(p);
        if base == "run_tests.py" {
            has_run_tests = true;
        } else if base == "run_checks.py" {
            has_run_checks = true;
        } else if base == "Cargo.toml" {
            has_cargo = true;
        } else if base == "go.mod" {
            has_go_mod = true;
        } else if base.ends_with(".py") && (base.starts_with("test_") || base.ends_with("_test.py"))
        {
            has_py_test = true;
        }
    }
    if has_run_tests {
        Some("python3 run_tests.py")
    } else if has_run_checks {
        Some("python3 run_checks.py")
    } else if has_cargo {
        Some("cargo test --offline")
    } else if has_py_test {
        Some("python3 -m unittest -q")
    } else if has_go_mod {
        Some("go test ./...")
    } else {
        None
    }
}

fn infer_check_command_from_history(req_json: &Value, dialect: UsageDialect) -> Option<String> {
    if let Some(first_u) = crate::api_limits_v9::first_user_text(req_json, dialect)
        && let Some(cmd) = crate::api_limits_v12::extract_allowlisted_test_cmd(&first_u)
    {
        return Some(cmd.to_string());
    }
    let items = match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array)?,
        _ => req_json.get("messages").and_then(Value::as_array)?,
    };
    let mut list_ids: HashSet<String> = HashSet::new();
    for item in items {
        if let Some(tcs) = item.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                let name = tc
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if matches!(name.as_str(), "list_files" | "ls" | "list_dir")
                    && let Some(id) = tc.get("id").and_then(Value::as_str)
                {
                    list_ids.insert(id.to_string());
                }
            }
        }
        if let Some(blocks) = item.get("content").and_then(Value::as_array) {
            for b in blocks {
                if b.get("type").and_then(Value::as_str) == Some("tool_use")
                    && matches!(
                        b.get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_ascii_lowercase()
                            .as_str(),
                        "list_files" | "ls" | "list_dir"
                    )
                    && let Some(id) = b.get("id").and_then(Value::as_str)
                {
                    list_ids.insert(id.to_string());
                }
            }
        }
        if item.get("type").and_then(Value::as_str) == Some("function_call")
            && matches!(
                item.get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .as_str(),
                "list_files" | "ls" | "list_dir"
            )
            && let Some(id) = item
                .get("call_id")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
        {
            list_ids.insert(id.to_string());
        }
    }
    if list_ids.is_empty() {
        return None;
    }
    for item in items {
        let out_opt = match dialect {
            UsageDialect::OpenAi
                if item.get("role").and_then(Value::as_str) == Some("tool")
                    && item
                        .get("tool_call_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| list_ids.contains(id)) =>
            {
                item.get("content").and_then(Value::as_str)
            }
            UsageDialect::Anthropic => item.get("content").and_then(Value::as_array).and_then(|bs| {
                bs.iter()
                    .find(|b| {
                        b.get("type").and_then(Value::as_str) == Some("tool_result")
                            && b.get("tool_use_id")
                                .and_then(Value::as_str)
                                .is_some_and(|id| list_ids.contains(id))
                    })
                    .and_then(|b| b.get("content").and_then(Value::as_str))
            }),
            UsageDialect::OpenAiResponses
                if item.get("type").and_then(Value::as_str) == Some("function_call_output")
                    && item
                        .get("call_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| list_ids.contains(id)) =>
            {
                item.get("output").and_then(Value::as_str)
            }
            _ => None,
        };
        if let Some(txt) = out_opt
            && let Some(cmd) = infer_check_command_from_listing(txt)
        {
            return Some(cmd.to_string());
        }
    }
    None
}

fn collect_edit_and_fail_state(
    req_json: &Value,
    resp_json: &Value,
    dialect: UsageDialect,
) -> (HashSet<String>, bool) {
    let mut edited = HashSet::new();
    let mut saw_fail = false;
    let mut call_meta: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
    let norm_path = |p: &str| p.trim().trim_start_matches("./").to_string();
    let is_edit_name = |n: &str| {
        matches!(
            n.to_ascii_lowercase().as_str(),
            "edit_file" | "write_file" | "apply_patch" | "str_replace_editor" | "edit" | "write"
        )
    };
    let is_exec_name = |n: &str| {
        matches!(
            n.to_ascii_lowercase().as_str(),
            "bash" | "shell" | "run_command" | "exec" | "execute" | "terminal"
        )
    };
    let extract_path = |v: &Value| {
        ["path", "file_path", "filename"]
            .into_iter()
            .find_map(|k| v.get(k).and_then(Value::as_str))
            .map(norm_path)
    };

    if let Some(items) = match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array),
        _ => req_json.get("messages").and_then(Value::as_array),
    } {
        for item in items {
            if let Some(tcs) = item.get("tool_calls").and_then(Value::as_array) {
                for tc in tcs {
                    if let Some(id) = tc.get("id").and_then(Value::as_str)
                        && let Some(name) = tc.pointer("/function/name").and_then(Value::as_str)
                    {
                        let path = tc
                            .pointer("/function/arguments")
                            .and_then(Value::as_str)
                            .and_then(|s| serde_json::from_str::<Value>(s).ok())
                            .and_then(|v| extract_path(&v));
                        call_meta.insert(id.to_string(), (name.to_string(), path));
                    }
                }
            }
            if let Some(blocks) = item.get("content").and_then(Value::as_array) {
                for b in blocks {
                    if b.get("type").and_then(Value::as_str) == Some("tool_use")
                        && let Some(id) = b.get("id").and_then(Value::as_str)
                        && let Some(name) = b.get("name").and_then(Value::as_str)
                    {
                        let path = b.get("input").and_then(extract_path);
                        call_meta.insert(id.to_string(), (name.to_string(), path));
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
                let path = item
                    .get("arguments")
                    .and_then(Value::as_str)
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .and_then(|v| extract_path(&v));
                call_meta.insert(id.to_string(), (name.to_string(), path));
            }

            let results: Vec<(Option<&str>, Option<&str>)> = match dialect {
                UsageDialect::OpenAi
                    if item.get("role").and_then(Value::as_str) == Some("tool") =>
                {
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
            for (cid_opt, txt_opt) in results {
                let (Some(cid), Some(txt)) = (cid_opt, txt_opt) else {
                    continue;
                };
                let Some((name, path_opt)) = call_meta.get(cid) else {
                    continue;
                };
                let tl = txt.trim().to_ascii_lowercase();
                if is_edit_name(name)
                    && !tl.starts_with("error")
                    && !tl.starts_with("edit failed")
                    && let Some(p) = path_opt
                {
                    edited.insert(p.clone());
                } else if is_exec_name(name)
                    && (txt.contains("FAILED")
                        || txt.contains("AssertionError")
                        || txt.contains("Traceback")
                        || txt.contains("error[")
                        || txt.contains("panicked at")
                        || txt.contains("[exit 1")
                        || txt.contains("[exit 2")
                        || txt.contains("[exit 101"))
                {
                    saw_fail = true;
                }
            }
        }
    }

    // Also include edits emitted in the current response turn.
    match dialect {
        UsageDialect::OpenAi => {
            if let Some(tcs) = resp_json
                .pointer("/choices/0/message/tool_calls")
                .and_then(Value::as_array)
            {
                for tc in tcs {
                    let name = tc.pointer("/function/name").and_then(Value::as_str).unwrap_or("");
                    if is_edit_name(name)
                        && let Some(raw) = tc.pointer("/function/arguments").and_then(Value::as_str)
                        && let Ok(v) = serde_json::from_str::<Value>(raw)
                        && let Some(p) = extract_path(&v)
                    {
                        edited.insert(p);
                    }
                }
            }
        }
        UsageDialect::Anthropic => {
            if let Some(blocks) = resp_json.get("content").and_then(Value::as_array) {
                for b in blocks {
                    if b.get("type").and_then(Value::as_str) == Some("tool_use")
                        && is_edit_name(b.get("name").and_then(Value::as_str).unwrap_or(""))
                        && let Some(p) = b.get("input").and_then(extract_path)
                    {
                        edited.insert(p);
                    }
                }
            }
        }
        UsageDialect::OpenAiResponses => {
            if let Some(items) = resp_json.get("output").and_then(Value::as_array) {
                for it in items {
                    if it.get("type").and_then(Value::as_str) == Some("function_call")
                        && is_edit_name(it.get("name").and_then(Value::as_str).unwrap_or(""))
                        && let Some(raw) = it.get("arguments").and_then(Value::as_str)
                        && let Ok(v) = serde_json::from_str::<Value>(raw)
                        && let Some(p) = extract_path(&v)
                    {
                        edited.insert(p);
                    }
                }
            }
        }
    }

    (edited, saw_fail)
}

/// Return `(exec_tool_name, arg_key, cmd)` from recent assistant history or prompt/workspace inference.
pub(crate) fn infer_or_find_verify_command(
    req_json: &Value,
    dialect: UsageDialect,
) -> Option<(String, String, String)> {
    let exec_spec = find_exec_tool_spec(req_json)?;
    let cmd = find_previous_check_command(req_json, dialect, &exec_spec.name)
        .or_else(|| infer_check_command_from_history(req_json, dialect))?;
    Some((exec_spec.name, exec_spec.arg_key, cmd))
}

/// 2b. Speculative Edit+Verify Fusion (`X-Agd-Auto-Verify: true`):
/// when the model emits a clean verified edit and the preceding assistant turn ran a safe
/// read-only check command (or the prompt/workspace uniquely identifies one), append that
/// exact check command in the same turn.
pub fn maybe_fuse_edit_and_verify(
    req_json: &Value,
    resp_json: &mut Value,
    dialect: UsageDialect,
) -> usize {
    // Never interrupt broad multi-file refactors after editing one file.
    let first_u_opt = crate::api_limits_v9::first_user_text(req_json, dialect);
    if let Some(ref first_u) = first_u_opt
        && crate::api_limits_v9::is_broad_refactor_intent(first_u)
    {
        return 0;
    }
    let Some(exec_spec) = find_exec_tool_spec(req_json) else {
        return 0;
    };
    let names = response_tool_names(resp_json, dialect);
    let edit_name = find_edit_tool_spec(req_json).map(|s| s.tool_name);
    let has_edit = names.iter().any(|n| {
        edit_name.as_deref() == Some(n.as_str())
            || matches!(n.to_ascii_lowercase().as_str(), "write_file" | "write")
    });
    let has_exec = names.iter().any(|n| n == &exec_spec.name);
    if !has_edit || has_exec {
        return 0;
    }
    if !verify_semantic_draft(req_json, resp_json, dialect).ok {
        return 0;
    }

    // Safety guard: on non-failing multi-file tasks, only fuse once every named non-test code
    // file has been edited/written across history + current response.
    if let Some(ref first_u) = first_u_opt {
        let named = crate::api_limits_v12::extract_prompt_target_edit_files(first_u);
        if named.len() >= 2 {
            let (edited, saw_fail) = collect_edit_and_fail_state(req_json, resp_json, dialect);
            if !saw_fail && named.iter().any(|f| !edited.contains(f)) {
                return 0;
            }
        }
    }

    let Some(cmd) = find_previous_check_command(req_json, dialect, &exec_spec.name)
        .or_else(|| infer_check_command_from_history(req_json, dialect))
    else {
        return 0;
    };
    let mut args = serde_json::Map::new();
    args.insert(exec_spec.arg_key, Value::String(cmd));
    if append_native_tool_call(
        resp_json,
        dialect,
        "call_auto_verify",
        &exec_spec.name,
        Value::Object(args),
    ) {
        1
    } else {
        0
    }
}

fn leading_ws(s: &str) -> &str {
    let n = s.bytes().take_while(|b| *b == b' ' || *b == b'\t').count();
    &s[..n]
}

/// Find a UNIQUE indentation-normalized contiguous line-span match in `file_text`.
/// Returns `(exact_file_slice, old_indent, file_indent)`.
fn unique_indent_normalized_match(file_text: &str, needle: &str) -> Option<(String, String, String)> {
    let needle_lines: Vec<&str> = needle.lines().collect();
    if needle_lines.is_empty() || needle_lines.iter().all(|l| l.trim().is_empty()) {
        return None;
    }
    let needle_trimmed: Vec<&str> = needle_lines.iter().map(|l| l.trim()).collect();
    let file_lines: Vec<&str> = file_text.lines().collect();
    if needle_trimmed.len() > file_lines.len() {
        return None;
    }

    let mut match_idx: Option<usize> = None;
    let span = needle_trimmed.len();
    for i in 0..=file_lines.len() - span {
        let mut all_eq = true;
        for k in 0..span {
            if file_lines[i + k].trim() != needle_trimmed[k] {
                all_eq = false;
                break;
            }
        }
        if all_eq {
            if match_idx.is_some() {
                return None; // ambiguous (>= 2 matches): never guess
            }
            match_idx = Some(i);
        }
    }
    let idx = match_idx?;
    let exact = file_lines[idx..idx + span].join("\n");
    let old_indent = leading_ws(
        needle_lines
            .iter()
            .find(|l| !l.trim().is_empty())
            .copied()
            .unwrap_or(""),
    )
    .to_string();
    let file_indent = leading_ws(
        file_lines[idx..idx + span]
            .iter()
            .find(|l| !l.trim().is_empty())
            .copied()
            .unwrap_or(""),
    )
    .to_string();
    Some((exact, old_indent, file_indent))
}

fn reindent_uniform(new_s: &str, old_indent: &str, file_indent: &str) -> String {
    if old_indent == file_indent {
        return new_s.to_string();
    }
    let new_indent = leading_ws(
        new_s
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or(""),
    );
    if new_indent == file_indent || new_indent != old_indent {
        return new_s.to_string();
    }
    let mut out = Vec::new();
    for line in new_s.lines() {
        if line.trim().is_empty() {
            out.push(line.to_string());
        } else if let Some(rest) = line.strip_prefix(old_indent) {
            out.push(format!("{file_indent}{rest}"));
        } else {
            // Non-uniform indentation: leave untouched rather than mangling.
            return new_s.to_string();
        }
    }
    let mut joined = out.join("\n");
    if new_s.ends_with('\n') {
        joined.push('\n');
    }
    joined
}

fn introduces_py_top_level_return(orig: &str, candidate_new: &str, file_indent: &str) -> bool {
    if file_indent.is_empty() {
        return false;
    }
    let is_col0_return = |l: &str| {
        let trimmed = l.trim_end();
        trimmed == "return" || trimmed.starts_with("return ") || trimmed.starts_with("return\t")
    };
    let orig_col0 = orig.lines().filter(|l| is_col0_return(l)).count();
    let cand_col0 = candidate_new.lines().filter(|l| is_col0_return(l)).count();
    cand_col0 > orig_col0
}

fn snap_single_edit_obj(
    req_json: &Value,
    dialect: UsageDialect,
    obj: &mut serde_json::Map<String, Value>,
) -> bool {
    let path = ["path", "file_path", "filename"]
        .into_iter()
        .find_map(|k| obj.get(k).and_then(Value::as_str))
        .map(str::to_string);
    let old_key = ["old_string", "old_str", "old_text"]
        .into_iter()
        .find(|k| obj.contains_key(*k));
    let new_key = ["new_string", "new_str", "new_text"]
        .into_iter()
        .find(|k| obj.contains_key(*k));
    let (Some(path), Some(old_k), Some(new_k)) = (path, old_key, new_key) else {
        return false;
    };
    let Some(old_s) = obj.get(old_k).and_then(Value::as_str).map(str::to_string) else {
        return false;
    };
    if old_s.is_empty() || old_s.trim_start().starts_with("@L") || old_s.trim_start().starts_with("@l")
    {
        return false;
    }
    let history = find_all_file_contents_in_history_with_last(req_json, dialect, &path, true);
    let Some(latest) = history.first() else {
        return false;
    };
    if latest.contains(&old_s) {
        return false;
    }
    let Some((exact, old_indent, file_indent)) = unique_indent_normalized_match(latest, &old_s)
    else {
        return false;
    };
    let trailing_nl = old_s.ends_with('\n') && !exact.ends_with('\n');
    let snapped = if trailing_nl {
        format!("{exact}\n")
    } else {
        exact
    };
    if !latest.contains(&snapped) {
        return false;
    }
    let candidate_new = obj
        .get(new_k)
        .and_then(Value::as_str)
        .map(|ns| reindent_uniform(ns, &old_indent, &file_indent));
    if let Some(ref cn) = candidate_new {
        let lang = path.rsplit('.').next().unwrap_or("txt");
        if matches!(
            lang,
            "rs" | "py" | "ts" | "tsx" | "js" | "jsx" | "go" | "java" | "c" | "h" | "cpp"
        ) {
            if lang == "py" && introduces_py_top_level_return(&snapped, cn, &file_indent) {
                return false;
            }
            let patched = latest.replacen(&snapped, cn, 1);
            if !aessence::code_epistemology::verify_completion_syntax(&format!(
                "```{lang}\n{patched}\n```"
            ))
            .ok
            {
                return false;
            }
        }
    }
    obj.insert(old_k.to_string(), Value::String(snapped));
    if let Some(cn) = candidate_new {
        obj.insert(new_k.to_string(), Value::String(cn));
    }
    true
}

/// 3a. Existence drift auto-repair (0 tokens): snaps a mismatched `old_string` to the exact
/// unique indentation-normalized span in the latest in-history version of the file.
pub fn repair_edit_target_drift(
    req_json: &Value,
    resp_json: &mut Value,
    dialect: UsageDialect,
) -> usize {
    let mut repaired = 0usize;
    match dialect {
        UsageDialect::OpenAi => {
            if let Some(tcs) = resp_json
                .pointer_mut("/choices/0/message/tool_calls")
                .and_then(Value::as_array_mut)
            {
                for tc in tcs {
                    if let Some(raw_args) = tc
                        .pointer("/function/arguments")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        && let Ok(mut parsed) = serde_json::from_str::<Value>(&raw_args)
                        && let Some(obj) = parsed.as_object_mut()
                        && snap_single_edit_obj(req_json, dialect, obj)
                        && let Ok(fixed) = serde_json::to_string(&parsed)
                        && let Some(slot) = tc.pointer_mut("/function/arguments")
                    {
                        *slot = Value::String(fixed);
                        repaired += 1;
                    }
                }
            }
        }
        UsageDialect::Anthropic => {
            if let Some(blocks) = resp_json.get_mut("content").and_then(Value::as_array_mut) {
                for b in blocks {
                    if b.get("type").and_then(Value::as_str) == Some("tool_use")
                        && let Some(obj) = b.get_mut("input").and_then(Value::as_object_mut)
                        && snap_single_edit_obj(req_json, dialect, obj)
                    {
                        repaired += 1;
                    }
                }
            }
        }
        UsageDialect::OpenAiResponses => {
            if let Some(items) = resp_json.get_mut("output").and_then(Value::as_array_mut) {
                for it in items {
                    if it.get("type").and_then(Value::as_str) == Some("function_call")
                        && let Some(raw_args) = it.get("arguments").and_then(Value::as_str).map(str::to_string)
                        && let Ok(mut parsed) = serde_json::from_str::<Value>(&raw_args)
                        && let Some(obj) = parsed.as_object_mut()
                        && snap_single_edit_obj(req_json, dialect, obj)
                        && let Ok(fixed) = serde_json::to_string(&parsed)
                        && let Some(slot) = it.get_mut("arguments")
                    {
                        *slot = Value::String(fixed);
                        repaired += 1;
                    }
                }
            }
        }
    }
    repaired
}

/// 3b. Practice-side graceful budget landing decision for `X-Agd-Max-Usd`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BudgetAction {
    Normal,
    Conserve,
    Exceeded { spent: f64, cap: f64 },
}

pub fn evaluate_budget_action(summary: &ZdrMeterSummary, max_usd: f64) -> BudgetAction {
    if !max_usd.is_finite() || max_usd < 0.0 {
        return BudgetAction::Normal;
    }
    let spent = estimate_actual_usd(summary);
    if spent >= max_usd {
        BudgetAction::Exceeded {
            spent,
            cap: max_usd,
        }
    } else if max_usd > 0.0 && spent >= max_usd * BUDGET_CONSERVE_RATIO {
        BudgetAction::Conserve
    } else {
        BudgetAction::Normal
    }
}

/// 4. Losslessly factor homogeneous JSON object arrays (`len >= 4`, shared keys `>= 2`) into
///    compact columnar form `{"_cols":[...],"_rows":[[...],...]}` when strictly shorter.
pub fn factor_homogeneous_json_arrays(val: &mut Value) -> bool {
    let mut changed = false;
    match val {
        Value::Object(map) => {
            for v in map.values_mut() {
                changed |= factor_homogeneous_json_arrays(v);
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                changed |= factor_homogeneous_json_arrays(item);
            }
            if arr.len() >= MIN_TABULAR_LEN
                && arr.iter().all(Value::is_object)
                && let Some(first_obj) = arr[0].as_object()
                && first_obj.len() >= 2
            {
                let mut cols: Vec<String> = first_obj.keys().cloned().collect();
                cols.sort();
                let col_set: HashSet<&str> = cols.iter().map(String::as_str).collect();
                let homogeneous = arr[1..].iter().all(|el| {
                    el.as_object().is_some_and(|m| {
                        m.len() == cols.len() && m.keys().all(|k| col_set.contains(k.as_str()))
                    })
                });
                if homogeneous {
                    let orig_len = serde_json::to_string(arr).map(|s| s.len()).unwrap_or(usize::MAX);
                    let rows: Vec<Value> = arr
                        .iter()
                        .map(|el| {
                            let m = el.as_object().expect("checked object");
                            Value::Array(cols.iter().map(|k| m[k].clone()).collect())
                        })
                        .collect();
                    let factored = json!({ "_cols": cols, "_rows": rows });
                    if let Ok(new_s) = serde_json::to_string(&factored)
                        && new_s.len() < orig_len
                    {
                        *val = factored;
                        return true;
                    }
                }
            }
        }
        _ => {}
    }
    changed
}

/// Convenience helper: parse JSON, factor homogeneous arrays, and return minified JSON if smaller.
pub fn try_tabular_compact_json(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if !(trimmed.starts_with('{') || trimmed.starts_with('[')) {
        return None;
    }
    let mut parsed: Value = serde_json::from_str(trimmed).ok()?;
    let factored = factor_homogeneous_json_arrays(&mut parsed);
    if !factored {
        return None;
    }
    let out = serde_json::to_string(&parsed).ok()?;
    if out.len() < s.len() {
        Some(out)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimax_adaptive_triage_selects_optimal_probe_and_is_prefix_safe() {
        let mut req = json!({
            "messages": [
                { "role": "system", "content": "You are a coding assistant." },
                { "role": "user", "content": "Fix the failing tests." },
                {
                    "role": "tool",
                    "content": "FAILED tests/test_auth.py in verify_token\nerror[E0308] src/auth.rs:42 in parse_jwt\nerror[E0308] src/auth.rs:88 in check_exp\nfailed src/router.rs:19 in dispatch\n"
                }
            ]
        });
        let probe = select_minimax_next_probe(&req, UsageDialect::OpenAi).expect("expected probe");
        assert!(
            probe.path == "src/auth.rs"
                || probe.path == "tests/test_auth.py"
                || probe.path == "src/router.rs",
            "unexpected probe: {probe:?}"
        );
        let sys_before = req["messages"][0].clone();
        assert!(append_adaptive_triage_hint(&mut req, UsageDialect::OpenAi));
        assert_eq!(req["messages"][0], sys_before, "KV prefix must stay intact");
        assert!(
            req["messages"][2]["content"]
                .as_str()
                .unwrap()
                .contains("<next_probe path=")
        );
        // Idempotent on second call.
        assert!(!append_adaptive_triage_hint(&mut req, UsageDialect::OpenAi));
    }

    #[test]
    fn plan_ir_unrolling_and_edit_verify_fusion_work_across_dialects() {
        let req = json!({
            "tools": [
                { "type": "function", "function": { "name": "read_file", "parameters": { "properties": { "path": { "type": "string" } } } } },
                { "type": "function", "function": { "name": "edit_file", "parameters": { "properties": { "path": { "type": "string" }, "old_string": { "type": "string" }, "new_string": { "type": "string" } } } } },
                { "type": "function", "function": { "name": "bash", "parameters": { "properties": { "command": { "type": "string" } } } } }
            ],
            "messages": [
                { "role": "user", "content": "Fix bug" },
                { "role": "assistant", "tool_calls": [{ "id": "c0", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"cargo test --lib\"}" } }] },
                { "role": "tool", "content": "pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n" }
            ]
        });
        let mut resp_plan = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "```plan\nread \"src/lib.rs\"\nreplace \"src/lib.rs\" \"a - b\" \"a + b\"\ncheck \"cargo test --lib\"\n```"
                },
                "finish_reason": "stop"
            }]
        });
        let n = unroll_plan_ir_in_response(&req, &mut resp_plan, UsageDialect::OpenAi);
        assert_eq!(n, 3);
        assert_eq!(
            resp_plan["choices"][0]["message"]["tool_calls"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        assert_eq!(resp_plan["choices"][0]["finish_reason"], "tool_calls");

        let mut resp_edit = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "e1",
                        "type": "function",
                        "function": {
                            "name": "edit_file",
                            "arguments": "{\"path\":\"src/lib.rs\",\"old_string\":\"a - b\",\"new_string\":\"a + b\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });
        assert_eq!(
            maybe_fuse_edit_and_verify(&req, &mut resp_edit, UsageDialect::OpenAi),
            1
        );
        let tcs = resp_edit["choices"][0]["message"]["tool_calls"]
            .as_array()
            .unwrap();
        assert_eq!(tcs.len(), 2);
        assert_eq!(tcs[1]["function"]["name"], "bash");
        assert!(tcs[1]["function"]["arguments"].as_str().unwrap().contains("cargo test --lib"));
    }

    #[test]
    fn edit_verify_fusion_supports_python_runners_workspace_inference_and_multifile_guard() {
        assert!(is_safe_readonly_check_cmd("python3 -m unittest -q"));
        assert!(is_safe_readonly_check_cmd("python3 run_checks.py"));
        assert!(is_safe_readonly_check_cmd("python3 run_tests.py"));

        // Workspace-inferred `unittest` fusion when no previous bash command ran.
        let req_ws = json!({
            "tools": [
                { "type": "function", "function": { "name": "list_files", "parameters": { "properties": {} } } },
                { "type": "function", "function": { "name": "read_file", "parameters": { "properties": { "path": { "type": "string" } } } } },
                { "type": "function", "function": { "name": "edit_file", "parameters": { "properties": { "path": { "type": "string" }, "old_string": { "type": "string" }, "new_string": { "type": "string" } } } } },
                { "type": "function", "function": { "name": "bash", "parameters": { "properties": { "command": { "type": "string" } } } } }
            ],
            "messages": [
                { "role": "user", "content": "The unit tests fail. Fix textutil.py." },
                { "role": "assistant", "tool_calls": [
                    { "id": "l1", "type": "function", "function": { "name": "list_files", "arguments": "{}" } },
                    { "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"textutil.py\"}" } }
                ] },
                { "role": "tool", "tool_call_id": "l1", "content": "textutil.py\ntest_textutil.py" },
                { "role": "tool", "tool_call_id": "r1", "content": "def slugify(a):\n    return a\n" }
            ]
        });
        let mut resp_edit = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{ "id": "e1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"textutil.py\",\"old_string\":\"return a\",\"new_string\":\"return a.strip()\"}" } }]
                },
                "finish_reason": "tool_calls"
            }]
        });
        assert_eq!(maybe_fuse_edit_and_verify(&req_ws, &mut resp_edit, UsageDialect::OpenAi), 1);
        let tcs = resp_edit["choices"][0]["message"]["tool_calls"].as_array().unwrap();
        assert_eq!(tcs.len(), 2);
        assert!(tcs[1]["function"]["arguments"].as_str().unwrap().contains("python3 -m unittest -q"));

        // Non-failing multi-file task must NOT fuse until all named non-test code files are edited.
        let req_multi = json!({
            "tools": req_ws["tools"].clone(),
            "messages": [
                { "role": "user", "content": "Move parse_duration from `cli.py` into new module `durations.py`, and update `scheduler.py`." },
                { "role": "assistant", "tool_calls": [
                    { "id": "l1", "type": "function", "function": { "name": "list_files", "arguments": "{}" } },
                    { "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"cli.py\"}" } },
                    { "id": "r2", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"scheduler.py\"}" } }
                ] },
                { "role": "tool", "tool_call_id": "l1", "content": "cli.py\nscheduler.py\ntest_cli.py" },
                { "role": "tool", "tool_call_id": "r1", "content": "def parse_duration(s):\n    return s\n" },
                { "role": "tool", "tool_call_id": "r2", "content": "from cli import parse_duration\n" }
            ]
        });
        let mut resp_partial = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{ "id": "e1", "type": "function", "function": { "name": "write_file", "arguments": "{\"path\":\"durations.py\",\"content\":\"def f(): pass\"}" } }]
                },
                "finish_reason": "tool_calls"
            }]
        });
        assert_eq!(maybe_fuse_edit_and_verify(&req_multi, &mut resp_partial, UsageDialect::OpenAi), 0);

        let mut resp_complete = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [
                        { "id": "e1", "type": "function", "function": { "name": "write_file", "arguments": "{\"path\":\"durations.py\",\"content\":\"def parse_duration(s): return s\"}" } },
                        { "id": "e2", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"cli.py\",\"old_string\":\"def parse_duration(s):\\n    return s\",\"new_string\":\"from durations import parse_duration\"}" } },
                        { "id": "e3", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"scheduler.py\",\"old_string\":\"from cli import parse_duration\",\"new_string\":\"from durations import parse_duration\"}" } }
                    ]
                },
                "finish_reason": "tool_calls"
            }]
        });
        assert_eq!(maybe_fuse_edit_and_verify(&req_multi, &mut resp_complete, UsageDialect::OpenAi), 1);
    }

    #[test]
    fn existence_drift_snaps_unique_indentation_mismatch_and_skips_ambiguous() {
        let req = json!({
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"src/app.rs\"}" } }] },
                { "role": "tool", "content": "pub fn run() {\n    let x = 1;\n    let y = 2;\n    println!(\"{}\", x + y);\n}\n" }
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
                            "arguments": "{\"path\":\"src/app.rs\",\"old_string\":\"  let x = 1;\\n  let y = 2;\",\"new_string\":\"  let x = 10;\\n  let y = 20;\"}"
                        }
                    }]
                }
            }]
        });
        assert_eq!(
            repair_edit_target_drift(&req, &mut resp, UsageDialect::OpenAi),
            1
        );
        let args: Value = serde_json::from_str(
            resp["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(args["old_string"], "    let x = 1;\n    let y = 2;");
        assert_eq!(args["new_string"], "    let x = 10;\n    let y = 20;");

        // Ambiguous duplicate span must NOT be snapped.
        let ambig_req = json!({
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"src/dup.rs\"}" } }] },
                { "role": "tool", "content": "fn a() {\n    let z = 0;\n}\nfn b() {\n    let z = 0;\n}\n" }
            ]
        });
        let mut ambig_resp = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "e1",
                        "type": "function",
                        "function": {
                            "name": "edit_file",
                            "arguments": "{\"path\":\"src/dup.rs\",\"old_string\":\"let z = 0;\",\"new_string\":\"let z = 1;\"}"
                        }
                    }]
                }
            }]
        });
        assert_eq!(
            repair_edit_target_drift(&ambig_req, &mut ambig_resp, UsageDialect::OpenAi),
            0
        );
    }

    #[test]
    fn existence_drift_never_double_indents_or_dedents_return_to_column_zero() {
        // Case A: model uses 6 spaces on old_string (file has 4), already includes file_indent (4) on new_string.
        let req_a = json!({
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"inventory_cli.py\"}" } }] },
                { "role": "tool", "tool_call_id": "r1", "content": "def main():\n    raise NotImplementedError\n" }
            ]
        });
        let mut resp_a = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "e1",
                        "type": "function",
                        "function": {
                            "name": "edit_file",
                            "arguments": "{\"path\":\"inventory_cli.py\",\"old_string\":\"      raise NotImplementedError\",\"new_string\":\"    return 0\"}"
                        }
                    }]
                }
            }]
        });
        assert_eq!(repair_edit_target_drift(&req_a, &mut resp_a, UsageDialect::OpenAi), 1);
        let args_a: Value = serde_json::from_str(
            resp_a["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(args_a["old_string"], "    raise NotImplementedError");
        assert_eq!(args_a["new_string"], "    return 0");

        // Case B: mismatched indentation shifting `return` to column 0 must be refused.
        let req_b = json!({
            "messages": [
                { "role": "assistant", "tool_calls": [{ "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"inventory_cli.py\"}" } }] },
                { "role": "tool", "tool_call_id": "r1", "content": "def main():\n    x = 1\n    return x\n" }
            ]
        });
        let mut resp_b = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "e1",
                        "type": "function",
                        "function": {
                            "name": "edit_file",
                            "arguments": "{\"path\":\"inventory_cli.py\",\"old_string\":\"        x = 1\\n        return x\",\"new_string\":\"return 0\"}"
                        }
                    }]
                }
            }]
        });
        assert_eq!(repair_edit_target_drift(&req_b, &mut resp_b, UsageDialect::OpenAi), 0);
    }

    #[test]
    fn budget_action_transitions_normal_conserve_exceeded() {
        let s = ZdrMeterSummary {
            prompt_tokens: 1_000_000, // $3.00 at reference rate
            ..ZdrMeterSummary::default()
        };
        assert_eq!(evaluate_budget_action(&s, 10.0), BudgetAction::Normal);
        assert_eq!(evaluate_budget_action(&s, 3.40), BudgetAction::Conserve);
        assert_eq!(
            evaluate_budget_action(&s, 2.50),
            BudgetAction::Exceeded {
                spent: 3.0,
                cap: 2.5
            }
        );
    }

    #[test]
    fn tabular_json_array_factoring_cuts_mcp_payload_losslessly() {
        let items: Vec<Value> = (0..12)
            .map(|i| {
                json!({
                    "issue_id": i,
                    "repository": "acme/gateway",
                    "severity": "warning",
                    "status": "open",
                    "assignee_handle": "alice"
                })
            })
            .collect();
        let raw = serde_json::to_string(&json!({ "issues": items })).unwrap();
        let compact = try_tabular_compact_json(&raw).expect("expected tabular compaction");
        assert!(
            compact.len() * 2 < raw.len(),
            "expected >50% reduction: {} -> {}",
            raw.len(),
            compact.len()
        );
        let v: Value = serde_json::from_str(&compact).unwrap();
        let cols = v["issues"]["_cols"].as_array().unwrap();
        let rows = v["issues"]["_rows"].as_array().unwrap();
        assert_eq!(cols.len(), 5);
        assert_eq!(rows.len(), 12);
    }
}
