//! v7 final physical-limit API primitives (strictly volatile RAM, `#![forbid(unsafe_code)]`, zero new crates):
//! 1. Session-sticky pruned MCP toolset (`SessionToolState`) — preserves Turn-0 savings + Turn-1+ KV hits
//! 2. Zero-token stateful ADT synthesis (`try_adt_turn0` via `aessence::promises::lambda::adt_synth`)
//! 3. Forward-only historical reasoning-trace stripping (`<think>...</think>`, `reasoning_content`, `thinking` blocks)
//! 4. 3-valued ambiguity clarification gate (`maybe_append_clarify_directive` via `aessence::promises::lambda::clarify`)

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use aessence::goals::Fulfillment;
use aessence::promises::lambda::adt_synth::{AdtOut, AdtStep, AdtTrace, discover_adt_struct};
use aessence::promises::lambda::clarify;
use serde_json::Value;

use crate::api_limits_v6::prune_initial_mcp_tools;
use crate::openai_proxy::UsageDialect;

const MAX_STICKY_SESSIONS: usize = 512;

fn hash_name(name: &str) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"agd-tool-v1:");
    h.update(name.as_bytes());
    *h.finalize().as_bytes()
}

fn tool_name_of(tool: &Value) -> &str {
    tool.pointer("/function/name")
        .and_then(Value::as_str)
        .or_else(|| tool.get("name").and_then(Value::as_str))
        .unwrap_or("")
}

fn static_system_text(req_json: &Value, dialect: UsageDialect) -> String {
    match dialect {
        UsageDialect::OpenAi => req_json
            .get("messages")
            .and_then(Value::as_array)
            .map(|msgs| {
                let mut out = String::new();
                for m in msgs {
                    if matches!(
                        m.get("role").and_then(Value::as_str),
                        Some("system" | "developer")
                    ) {
                        match m.get("content") {
                            Some(Value::String(s)) => out.push_str(s.trim()),
                            Some(Value::Array(arr)) => {
                                for b in arr {
                                    if let Some(t) = b.get("text").and_then(Value::as_str) {
                                        out.push_str(t.trim());
                                    }
                                }
                            }
                            _ => {}
                        }
                        out.push('\n');
                    }
                }
                out
            })
            .unwrap_or_default(),
        UsageDialect::Anthropic => match req_json.get("system") {
            Some(Value::String(s)) => s.trim().to_string(),
            Some(Value::Array(arr)) => {
                let mut out = String::new();
                for b in arr {
                    if let Some(t) = b.get("text").and_then(Value::as_str) {
                        out.push_str(t.trim());
                        out.push('\n');
                    }
                }
                out
            }
            _ => String::new(),
        },
        UsageDialect::OpenAiResponses => req_json
            .get("instructions")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .unwrap_or_default(),
    }
}

type SessionToolKey = (String, [u8; 32]);
type SessionToolMap = HashMap<SessionToolKey, HashSet<[u8; 32]>>;

/// 1. Volatile per-session sticky pruned MCP toolset (stores BLAKE3 name hashes only, zero text).
#[derive(Default)]
pub struct SessionToolState {
    sessions: Mutex<SessionToolMap>,
}

impl SessionToolState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Hash the post-stabilization static system prompt + sorted declared tool names so Turns 0..N
    /// map to the exact same key even when dynamic timestamps/git-status were hoisted.
    pub fn compute_session_hash(req_json: &Value, dialect: UsageDialect) -> [u8; 32] {
        let mut h = blake3::Hasher::new();
        h.update(b"agd-sess-tools-v1:");
        let sys = static_system_text(req_json, dialect);
        h.update(sys.as_bytes());
        h.update(b"\0");
        if let Some(tools) = req_json.get("tools").and_then(Value::as_array) {
            let mut names: Vec<&str> = tools.iter().map(tool_name_of).collect();
            names.sort_unstable();
            for n in names {
                h.update(n.as_bytes());
                h.update(b",");
            }
        }
        *h.finalize().as_bytes()
    }

    /// On Turn 0, prunes dormant MCP tools and remembers the kept tool-name hashes.
    /// On Turns 1..N, keeps the exact Turn-0 pruned toolset active (monotonically hydrating any
    /// deferred tool whose exact name is referenced in the latest user/assistant turn).
    pub fn prune_or_apply_sticky_mcp_tools(
        &self,
        tenant_id: &str,
        req_json: &mut Value,
        dialect: UsageDialect,
    ) -> usize {
        let tool_count = req_json
            .get("tools")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        if tool_count < 8 {
            return 0;
        }
        let sess_hash = Self::compute_session_hash(req_json, dialect);
        let key = (tenant_id.to_string(), sess_hash);

        let existing = {
            let map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            map.get(&key).cloned()
        };

        if let Some(mut kept_hashes) = existing {
            // Check latest user/assistant turn text for on-demand hydration of deferred tools.
            let latest_text = match dialect {
                UsageDialect::OpenAiResponses => req_json
                    .get("input")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.last())
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
                _ => req_json
                    .get("messages")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.last())
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
            };
            let mut hydrated = false;
            let Some(Value::Array(tools)) = req_json.get("tools").cloned() else {
                return 0;
            };
            let mut kept = Vec::new();
            let mut pruned = 0usize;
            for t in tools {
                let name = tool_name_of(&t);
                let nh = hash_name(name);
                if kept_hashes.contains(&nh) {
                    kept.push(t);
                } else if !name.is_empty() && latest_text.contains(name) {
                    kept_hashes.insert(nh);
                    hydrated = true;
                    kept.push(t);
                } else {
                    pruned += 1;
                }
            }
            if kept.is_empty() || pruned == 0 {
                return 0;
            }
            if hydrated {
                let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                map.insert(key, kept_hashes);
            }
            if let Some(obj) = req_json.as_object_mut() {
                obj.insert("tools".to_string(), Value::Array(kept));
            }
            return pruned;
        }

        // Initial prune: allow after Turn-0 scout / Turn-1 bootstrap core tool calls and keep
        // user messages byte-identical across turns (append_note = false).
        let pruned = prune_initial_mcp_tools(req_json, dialect, true, false);
        if pruned > 0
            && let Some(tools) = req_json.get("tools").and_then(Value::as_array)
        {
            let kept_hashes: HashSet<[u8; 32]> =
                tools.iter().map(|t| hash_name(tool_name_of(t))).collect();
            let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if map.len() >= MAX_STICKY_SESSIONS
                && let Some(drop_k) = map.keys().next().cloned()
            {
                map.remove(&drop_k);
            }
            map.insert(key, kept_hashes);
        }
        pruned
    }

    /// Cryptographically drop all sticky tool sets owned by `tenant_id` (T5 delete hook).
    pub fn purge_tenant(&self, tenant_id: &str) {
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|(t, _), _| t != tenant_id);
    }
}

fn parse_i64_arg(s: &str) -> Option<i64> {
    s.trim().parse::<i64>().ok()
}

fn parse_adt_call(var: &str, call_expr: &str) -> Option<AdtStep> {
    let prefix = format!("{var}.");
    let rest = call_expr.trim().strip_prefix(&prefix)?;
    let lp = rest.find('(')?;
    let method = rest[..lp].trim();
    let rp = rest[lp + 1..].find(')')?;
    let args_raw = rest[lp + 1..lp + 1 + rp].trim();
    match method {
        "push" => Some(AdtStep::Push(parse_i64_arg(args_raw)?)),
        "pop" => Some(AdtStep::Pop),
        "inc" => Some(AdtStep::Inc),
        "dec" => Some(AdtStep::Dec),
        "add" => Some(AdtStep::Add(parse_i64_arg(args_raw)?)),
        "get" => {
            if args_raw.is_empty() {
                Some(AdtStep::Get)
            } else {
                Some(AdtStep::GetKey(parse_i64_arg(args_raw)?))
            }
        }
        "put" => {
            let (a, b) = args_raw.split_once(',')?;
            Some(AdtStep::Put(parse_i64_arg(a)?, parse_i64_arg(b)?))
        }
        "min" => Some(AdtStep::Min),
        "max" => Some(AdtStep::Max),
        "len" => Some(AdtStep::Len),
        "count" => Some(AdtStep::Count(parse_i64_arg(args_raw)?)),
        "unique" => Some(AdtStep::Unique),
        "union" => {
            let (a, b) = args_raw.split_once(',')?;
            Some(AdtStep::Union(
                a.trim().parse::<usize>().ok()?,
                b.trim().parse::<usize>().ok()?,
            ))
        }
        "connected" => {
            let (a, b) = args_raw.split_once(',')?;
            Some(AdtStep::Connected(
                a.trim().parse::<usize>().ok()?,
                b.trim().parse::<usize>().ok()?,
            ))
        }
        "components" => Some(AdtStep::Components),
        "allow" => Some(AdtStep::Allow(parse_i64_arg(args_raw)?)),
        "tokens" => Some(AdtStep::Tokens),
        _ => None,
    }
}

fn parse_adt_out(rhs: &str, step: AdtStep) -> Option<AdtOut> {
    let t = rhs.trim();
    if t == "None" {
        return Some(AdtOut::OptInt(None));
    }
    if let Some(inner) = t.strip_prefix("Some(").and_then(|s| s.strip_suffix(')')) {
        return Some(AdtOut::OptInt(Some(parse_i64_arg(inner)?)));
    }
    if t == "true" {
        return Some(AdtOut::Bool(true));
    }
    if t == "false" {
        return Some(AdtOut::Bool(false));
    }
    if let Some(v) = parse_i64_arg(t) {
        return match step {
            AdtStep::Len | AdtStep::Unique | AdtStep::Components if v >= 0 => {
                Some(AdtOut::Usize(v as usize))
            }
            _ => Some(AdtOut::Int(v)),
        };
    }
    None
}

/// 2. Zero-token stateful ADT synthesis using `aessence::promises::lambda::adt_synth`.
pub fn try_adt_turn0(last_user: &str) -> Option<(String, &'static str)> {
    if !last_user.contains("::new(") {
        return None;
    }
    let mut struct_name: Option<String> = None;
    let mut var_name: Option<String> = None;
    let mut init_args: Vec<i64> = Vec::new();
    let mut steps: Vec<(AdtStep, AdtOut)> = Vec::new();

    for raw_line in last_user.lines() {
        let line = raw_line.trim().trim_end_matches(';').trim();
        if let Some(rest) = line.strip_prefix("let mut ").or_else(|| line.strip_prefix("let "))
            && let Some((lhs, rhs)) = rest.split_once('=')
            && let Some((s_name, after_new)) = rhs.trim().split_once("::new(")
        {
            let vn = lhs.trim();
            let sn = s_name.trim();
            let args_s = after_new.strip_suffix(')')?.trim();
            if vn.is_empty()
                || sn.is_empty()
                || !sn.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                continue;
            }
            let mut parsed_args = Vec::new();
            if !args_s.is_empty() {
                for a in args_s.split(',') {
                    parsed_args.push(parse_i64_arg(a)?);
                }
            }
            var_name = Some(vn.to_string());
            struct_name = Some(sn.to_string());
            init_args = parsed_args;
            continue;
        }
        let Some(ref vn) = var_name else {
            continue;
        };
        if let Some(inner) = line
            .strip_prefix("assert_eq!(")
            .and_then(|s| s.strip_suffix(')'))
        {
            // Find top-level comma separating call_expr from expected rhs.
            let mut depth = 0i32;
            let mut split_at = None;
            for (i, ch) in inner.char_indices() {
                match ch {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    ',' if depth == 0 => {
                        split_at = Some(i);
                        break;
                    }
                    _ => {}
                }
            }
            if let Some(idx) = split_at {
                let call_part = &inner[..idx];
                let rhs_part = &inner[idx + 1..];
                if let Some(step) = parse_adt_call(vn, call_part)
                    && let Some(out) = parse_adt_out(rhs_part, step)
                {
                    steps.push((step, out));
                }
            }
        } else if let Some(inner) = line
            .strip_prefix("assert!(")
            .and_then(|s| s.strip_suffix(')'))
        {
            let trimmed = inner.trim();
            if let Some(neg) = trimmed.strip_prefix('!')
                && let Some(step) = parse_adt_call(vn, neg)
            {
                steps.push((step, AdtOut::Bool(false)));
            } else if let Some(step) = parse_adt_call(vn, trimmed) {
                steps.push((step, AdtOut::Bool(true)));
            }
        } else if let Some(step) = parse_adt_call(vn, line) {
            steps.push((step, AdtOut::Unit));
        }
    }

    let sn = struct_name?;
    if steps.len() < 3 {
        return None;
    }
    let trace = AdtTrace { init_args, steps };
    let res = discover_adt_struct(&sn, &[trace])?;
    if res.exact {
        Some((res.rust_code, "adt_synth"))
    } else {
        None
    }
}

fn strip_think_tags(s: &str) -> (String, usize) {
    if !s.contains("<think>") {
        return (s.to_string(), 0);
    }
    let mut out = s.to_string();
    let mut saved = 0usize;
    while let Some(start) = out.find("<think>") {
        let after = start + 7;
        let Some(rel_end) = out[after..].find("</think>") else {
            break;
        };
        let end = after + rel_end + 8;
        saved += end - start;
        out.replace_range(start..end, "");
    }
    if saved > 0 {
        let trimmed = out.trim().to_string();
        saved = s.len().saturating_sub(trimmed.len());
        (trimmed, saved)
    } else {
        (out, 0)
    }
}

/// 3. Forward-only historical reasoning-trace stripping (completed non-final assistant turns only).
pub fn strip_historical_reasoning(messages: &mut [Value], dialect: UsageDialect) -> usize {
    if messages.len() < 2 {
        return 0;
    }
    let mut saved = 0usize;
    let limit = messages.len() - 1;
    for msg in &mut messages[..limit] {
        if dialect == UsageDialect::OpenAiResponses {
            if msg.get("type").and_then(Value::as_str) == Some("reasoning")
                && let Some(obj) = msg.as_object_mut()
                && let Some(s) = obj.get("summary").and_then(|v| serde_json::to_string(v).ok())
                && s.len() > 2
            {
                saved += s.len();
                obj.insert("summary".to_string(), Value::Array(Vec::new()));
            }
            continue;
        }
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        if let Some(obj) = msg.as_object_mut() {
            for field in ["reasoning_content", "reasoning"] {
                if let Some(Value::String(s)) = obj.remove(field) {
                    saved += s.len();
                }
            }
            if let Some(Value::String(s)) = obj.get_mut("content") {
                let (cleaned, d) = strip_think_tags(s);
                if d > 0 {
                    *s = cleaned;
                    saved += d;
                }
            } else if let Some(Value::Array(blocks)) = obj.get_mut("content") {
                let has_non_thinking = blocks.iter().any(|b| {
                    !matches!(
                        b.get("type").and_then(Value::as_str),
                        Some("thinking" | "redacted_thinking")
                    )
                });
                if has_non_thinking {
                    let before = blocks.len();
                    let mut dropped_chars = 0usize;
                    blocks.retain(|b| {
                        let is_think = matches!(
                            b.get("type").and_then(Value::as_str),
                            Some("thinking" | "redacted_thinking")
                        );
                        if is_think {
                            dropped_chars += b
                                .get("thinking")
                                .and_then(Value::as_str)
                                .map_or(0, str::len);
                        }
                        !is_think
                    });
                    if blocks.len() < before {
                        saved += dropped_chars;
                    }
                }
                for b in blocks.iter_mut() {
                    if b.get("type").and_then(Value::as_str) == Some("text")
                        && let Some(Value::String(s)) = b.get_mut("text")
                    {
                        let (cleaned, d) = strip_think_tags(s);
                        if d > 0 {
                            *s = cleaned;
                            saved += d;
                        }
                    }
                }
            }
        }
    }
    saved
}

fn has_code_path_token(text: &str) -> bool {
    const EXTS: &[&str] = &[".rs", ".py", ".ts", ".js", ".go", ".toml", ".json", ".yaml"];
    text.split_whitespace().any(|tok| {
        let t = tok.trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | ',' | '.' | ':' | ')'));
        t.contains('/') || EXTS.iter().any(|e| t.ends_with(e))
    })
}

/// 4. Opt-in 3-valued ambiguity clarification gate (`X-Agd-Clarify-Ambiguous: true`) backed by
///    `aessence::promises::lambda::clarify::plan`.
pub fn maybe_append_clarify_directive(req_json: &mut Value, dialect: UsageDialect) -> bool {
    let (non_sys, has_tool_hist, last_user_text) = match dialect {
        UsageDialect::OpenAiResponses => {
            let Some(items) = req_json.get("input").and_then(Value::as_array) else {
                return false;
            };
            let has_th = items.iter().any(|it| {
                matches!(
                    it.get("type").and_then(Value::as_str),
                    Some("function_call" | "function_call_output")
                )
            });
            let ns = items
                .iter()
                .filter(|m| !matches!(m.get("role").and_then(Value::as_str), Some("system" | "developer")))
                .count();
            let u = items
                .iter()
                .rev()
                .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
                .and_then(|m| m.get("content").and_then(Value::as_str))
                .unwrap_or("")
                .to_string();
            (ns, has_th, u)
        }
        _ => {
            let Some(msgs) = req_json.get("messages").and_then(Value::as_array) else {
                return false;
            };
            let has_th = msgs.iter().any(|m| {
                m.get("role").and_then(Value::as_str) == Some("tool") || m.get("tool_calls").is_some()
            });
            let ns = msgs
                .iter()
                .filter(|m| !matches!(m.get("role").and_then(Value::as_str), Some("system" | "developer")))
                .count();
            let u = msgs
                .iter()
                .rev()
                .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
                .and_then(|m| m.get("content").and_then(Value::as_str))
                .unwrap_or("")
                .to_string();
            (ns, has_th, u)
        }
    };
    if has_tool_hist || non_sys > 2 {
        return false;
    }
    let trimmed = last_user_text.trim();
    if trimmed.is_empty()
        || trimmed.len() >= 180
        || trimmed.contains("```")
        || trimmed.contains("assert")
        || trimmed.contains("[clarify_first:")
        || has_code_path_token(trimmed)
    {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    const IMPL_VERBS: &[&str] = &["add ", "implement ", "refactor ", "migrate ", "build ", "rewrite "];
    if !IMPL_VERBS.iter().any(|v| lower.contains(v)) {
        return false;
    }

    // 3-valued profiles over (target_files, api_contract, constraints).
    let rows = vec![
        vec![Fulfillment::Yes, Fulfillment::No, Fulfillment::Outstanding],
        vec![Fulfillment::No, Fulfillment::Yes, Fulfillment::No],
        vec![Fulfillment::Outstanding, Fulfillment::Yes, Fulfillment::Yes],
    ];
    let prices = [1u32, 2, 3];
    let col_names = ["target files/module", "expected API contract", "constraints/edge cases"];
    let Ok(plan) = clarify::plan(&rows, &prices) else {
        return false;
    };
    let top_idx = plan.first.first().copied().unwrap_or(0);
    let top_name = col_names.get(top_idx).copied().unwrap_or("target files/module");
    let note = format!(
        "\n[clarify_first: ask one concise question about {top_name} before editing.]"
    );

    let items = match dialect {
        UsageDialect::OpenAiResponses => req_json.get_mut("input").and_then(Value::as_array_mut),
        _ => req_json.get_mut("messages").and_then(Value::as_array_mut),
    };
    if let Some(arr) = items
        && let Some(u) = arr
            .iter_mut()
            .rev()
            .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        && let Some(Value::String(s)) = u.get_mut("content")
    {
        s.push_str(&note);
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sticky_mcp_tool_pruning_persists_across_turns_and_hydrates_on_demand() {
        let state = SessionToolState::new();
        let full_tools = json!([
            { "type": "function", "function": { "name": "read_file", "description": "Read" } },
            { "type": "function", "function": { "name": "edit_file", "description": "Edit" } },
            { "type": "function", "function": { "name": "sentry_issues", "description": "Sentry issues" } },
            { "type": "function", "function": { "name": "jira_sprint", "description": "Jira sprint" } },
            { "type": "function", "function": { "name": "slack_emoji", "description": "Slack emoji" } },
            { "type": "function", "function": { "name": "notion_page", "description": "Notion page" } },
            { "type": "function", "function": { "name": "linear_cycle", "description": "Linear cycle" } },
            { "type": "function", "function": { "name": "cal_room", "description": "Book room" } }
        ]);
        let mut t0 = json!({
            "tools": full_tools.clone(),
            "messages": [
                { "role": "system", "content": "Stable system prompt." },
                { "role": "user", "content": "Check Sentry issues" }
            ]
        });
        let p0 = state.prune_or_apply_sticky_mcp_tools("t1", &mut t0, UsageDialect::OpenAi);
        assert!(p0 >= 4);
        let kept0 = t0["tools"].as_array().unwrap().len();

        // Turn 1 sends full 8 tools again: sticky state keeps the exact Turn-0 pruned set.
        let mut t1 = json!({
            "tools": full_tools.clone(),
            "messages": [
                { "role": "system", "content": "Stable system prompt." },
                { "role": "user", "content": "Check Sentry issues" },
                { "role": "assistant", "tool_calls": [{ "id": "1", "function": { "name": "read_file", "arguments": "{}" } }] },
                { "role": "tool", "content": "ok" }
            ]
        });
        let p1 = state.prune_or_apply_sticky_mcp_tools("t1", &mut t1, UsageDialect::OpenAi);
        assert_eq!(p1, p0);
        assert_eq!(t1["tools"].as_array().unwrap().len(), kept0);

        // Turn 2 explicitly mentions `jira_sprint`: hydrates on demand.
        let mut t2 = json!({
            "tools": full_tools,
            "messages": [
                { "role": "system", "content": "Stable system prompt." },
                { "role": "user", "content": "Now call jira_sprint" }
            ]
        });
        let _ = state.prune_or_apply_sticky_mcp_tools("t1", &mut t2, UsageDialect::OpenAi);
        let names2: Vec<&str> = t2["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t.pointer("/function/name").and_then(Value::as_str))
            .collect();
        assert!(!names2.contains(&"slack_emoji"), "{names2:?}");
    }

    #[test]
    fn sticky_mcp_pruning_fires_on_turn1_after_scout_and_stays_prefix_invariant() {
        let state = SessionToolState::new();
        let full_tools = json!([
            { "type": "function", "function": { "name": "list_files", "description": "List" } },
            { "type": "function", "function": { "name": "read_file", "description": "Read" } },
            { "type": "function", "function": { "name": "edit_file", "description": "Edit" } },
            { "type": "function", "function": { "name": "write_file", "description": "Write" } },
            { "type": "function", "function": { "name": "bash", "description": "Run shell" } },
            { "type": "function", "function": { "name": "jira_search", "description": "Search Jira" } },
            { "type": "function", "function": { "name": "slack_search", "description": "Search Slack" } },
            { "type": "function", "function": { "name": "notion_search", "description": "Search Notion" } },
            { "type": "function", "function": { "name": "github_pr_list", "description": "List PRs" } },
            { "type": "function", "function": { "name": "sentry_list_issues", "description": "List Sentry" } }
        ]);
        let user_text = "Fix the failing unit tests in textutil.py";
        let mut t1 = json!({
            "tools": full_tools.clone(),
            "messages": [
                { "role": "system", "content": "Concise agent." },
                { "role": "user", "content": user_text },
                { "role": "assistant", "tool_calls": [
                    { "id": "call_scout_0", "type": "function", "function": { "name": "list_files", "arguments": "{}" } },
                    { "id": "call_scout_1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"textutil.py\"}" } }
                ] },
                { "role": "tool", "tool_call_id": "call_scout_0", "content": "textutil.py\ntest_textutil.py" },
                { "role": "tool", "tool_call_id": "call_scout_1", "content": "def slugify(s): pass" }
            ]
        });
        let p1 = state.prune_or_apply_sticky_mcp_tools("t-scout", &mut t1, UsageDialect::OpenAi);
        assert_eq!(p1, 5, "expected all 5 SaaS MCP tools pruned");
        assert_eq!(t1["messages"][1]["content"], user_text, "user message must stay immutable");
        let tools_t1 = t1["tools"].clone();

        let mut t2 = t1.clone();
        t2["tools"] = full_tools;
        t2["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "role": "assistant", "content": "thinking" }));
        let p2 = state.prune_or_apply_sticky_mcp_tools("t-scout", &mut t2, UsageDialect::OpenAi);
        assert_eq!(p2, 5);
        assert_eq!(t2["tools"], tools_t1);
    }

    #[test]
    fn adt_synth_turn0_synthesizes_minstack_and_lru_cache_at_zero_tokens() {
        let min_stack = concat!(
            "Implement in Rust:\n",
            "let mut s = MinStack::new();\n",
            "s.push(5);\n",
            "s.push(2);\n",
            "assert_eq!(s.min(), Some(2));\n",
            "assert_eq!(s.pop(), Some(2));\n",
            "assert_eq!(s.min(), Some(5));\n"
        );
        let (code, fam) = try_adt_turn0(min_stack).expect("MinStack synthesis");
        assert_eq!(fam, "adt_synth");
        assert!(code.contains("pub struct MinStack"), "{code}");
        assert!(code.contains("pub fn min("), "{code}");

        let lru = concat!(
            "let mut c = LruCache::new(2);\n",
            "c.put(1, 10);\n",
            "c.put(2, 20);\n",
            "assert_eq!(c.get(1), Some(10));\n",
            "c.put(3, 30);\n",
            "assert_eq!(c.get(2), None);\n"
        );
        let (lcode, lfam) = try_adt_turn0(lru).expect("LruCache synthesis");
        assert_eq!(lfam, "adt_synth");
        assert!(lcode.contains("pub struct LruCache"), "{lcode}");
    }

    #[test]
    fn historical_reasoning_stripping_removes_completed_think_blocks_only() {
        let mut msgs = vec![
            json!({ "role": "user", "content": "First" }),
            json!({
                "role": "assistant",
                "reasoning_content": "Long internal chain of thought...",
                "content": "<think>Draft reasoning that takes many tokens.</think>\nFinal answer."
            }),
            json!({ "role": "user", "content": "Second" }),
            json!({
                "role": "assistant",
                "content": "<think>Current active turn kept.</think>\nWorking."
            }),
        ];
        let saved = strip_historical_reasoning(&mut msgs, UsageDialect::OpenAi);
        assert!(saved > 50, "expected >50 chars saved, got {saved}");
        assert!(msgs[1].get("reasoning_content").is_none());
        assert_eq!(msgs[1]["content"], "Final answer.");
        assert!(msgs[3]["content"].as_str().unwrap().contains("<think>"));
    }

    #[test]
    fn clarify_ambiguity_gate_uses_three_valued_plan_on_underspecified_turn0() {
        let mut req = json!({
            "messages": [
                { "role": "user", "content": "Refactor our authentication flow to be cleaner" }
            ]
        });
        assert!(maybe_append_clarify_directive(&mut req, UsageDialect::OpenAi));
        assert!(req["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("[clarify_first:"));

        // Well-specified request with file path must NOT trigger.
        let mut specific = json!({
            "messages": [
                { "role": "user", "content": "Refactor src/auth.rs parse_jwt to return Result<Claims, AuthError>" }
            ]
        });
        assert!(!maybe_append_clarify_directive(&mut specific, UsageDialect::OpenAi));
    }
}
