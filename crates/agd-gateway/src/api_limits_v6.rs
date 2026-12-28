//! v6 Tier-A physical-limit API primitives (strictly volatile RAM, `#![forbid(unsafe_code)]`, zero new crates):
//! 1. KV-prefix leader serialization for parallel cold-cache subagent bursts (`PrefixCoalescePool`)
//! 2. Coherence-gated done/claim verification (`check_and_gate_unverified_edit`)
//! 3. Formal arithmetic/graph Turn-0 synthesis (`arith_synth`, `graph_synth`) & pure-guard equivalence gate
//! 4. Content-free online self-calibrating router (`OnlineRouterCalibrator`)
//! 5. Consistent-hash sticky replica pinning (`reorder_providers_sticky`) & Turn-0 MCP tool pruning

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use aessence::promises::lambda::arith_synth::{
    ArithAtom, ArithExpr, discover_bounded_int_fn,
};
use aessence::promises::lambda::graph_synth::discover_shortest_path_fn;
use aessence::verify::generate_arith_boundary_probes;
use serde_json::Value;
use tokio::sync::watch;

use crate::api_limits_v5::{
    append_native_tool_call, find_exec_tool_spec, find_previous_check_command,
};
use crate::jepa_router::{RequestFeatures, UpstreamProviderEntry};
use crate::openai_proxy::UsageDialect;

type PrefixKey = (String, [u8; 32]);

/// Guard held by a cold KV-prefix leader; dropping or calling [`Self::mark_warm`] wakes followers.
pub struct PrefixLeaderGuard {
    pool: Arc<PrefixCoalescePool>,
    key: PrefixKey,
    tx: Option<watch::Sender<bool>>,
}

impl PrefixLeaderGuard {
    pub fn mark_warm(mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(true);
        }
        let mut map = self.pool.inflight.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&self.key);
    }
}

impl Drop for PrefixLeaderGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(true);
        }
        let mut map = self.pool.inflight.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&self.key);
    }
}

pub enum PrefixRole {
    Leader(PrefixLeaderGuard),
    Follower(watch::Receiver<bool>),
}

/// 1. Volatile KV-prefix leader serialization pool (keyed strictly by `(tenant_id, blake3(prefix_key))`).
#[derive(Default)]
pub struct PrefixCoalescePool {
    inflight: Mutex<HashMap<PrefixKey, watch::Sender<bool>>>,
}

impl PrefixCoalescePool {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn hash_prefix(prefix_key: &str) -> [u8; 32] {
        let mut h = blake3::Hasher::new();
        h.update(b"agd-pfx-v1:");
        h.update(prefix_key.as_bytes());
        *h.finalize().as_bytes()
    }

    pub fn begin_prefix_flight(
        self: &Arc<Self>,
        tenant_id: &str,
        prefix_key: &str,
    ) -> PrefixRole {
        let key = (tenant_id.to_string(), Self::hash_prefix(prefix_key));
        let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = map.get(&key) {
            return PrefixRole::Follower(tx.subscribe());
        }
        let (tx, _rx) = watch::channel(false);
        map.insert(key.clone(), tx.clone());
        PrefixRole::Leader(PrefixLeaderGuard {
            pool: Arc::clone(self),
            key,
            tx: Some(tx),
        })
    }

    /// Cryptographically clear all in-flight prefix keys for `tenant_id` (T5 delete hook).
    pub fn purge_tenant(&self, tenant_id: &str) {
        let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|(t, _), _| t != tenant_id);
    }
}

/// Result of coherence-gated done/claim verification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoherenceCheckResult {
    pub implicated: bool,
    pub unverified_paths: Vec<String>,
    pub action_taken: bool,
}

fn is_edit_tool_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "edit" | "edit_file" | "str_replace_editor" | "replace_in_file" | "apply_edit" | "write_file"
    )
}

fn is_exec_tool_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "bash" | "run_command" | "shell" | "exec" | "execute" | "terminal"
    )
}

fn args_path_of(v: &Value) -> Option<String> {
    ["path", "file_path", "filename"]
        .into_iter()
        .find_map(|k| v.get(k).and_then(Value::as_str))
        .map(str::to_string)
}

fn args_cmd_of(v: &Value) -> Option<String> {
    ["command", "cmd", "command_line", "CommandLine"]
        .into_iter()
        .find_map(|k| v.get(k).and_then(Value::as_str))
        .map(str::to_string)
}

fn looks_like_check_cmd(cmd: &str) -> bool {
    let l = cmd.to_ascii_lowercase();
    ["pytest", "cargo test", "cargo check", "npm test", "pnpm test", "go test", "tsc --noemit"]
        .iter()
        .any(|p| l.contains(p))
}

fn collect_unverified_edited_paths(req_json: &Value, dialect: UsageDialect) -> Vec<String> {
    let Some(items) = (match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array),
        _ => req_json.get("messages").and_then(Value::as_array),
    }) else {
        return Vec::new();
    };
    let mut dirty: Vec<String> = Vec::new();
    for item in items {
        match dialect {
            UsageDialect::OpenAi => {
                if item.get("role").and_then(Value::as_str) != Some("assistant") {
                    continue;
                }
                if let Some(tcs) = item.get("tool_calls").and_then(Value::as_array) {
                    for tc in tcs {
                        let name = tc.pointer("/function/name").and_then(Value::as_str).unwrap_or("");
                        let raw = tc.pointer("/function/arguments").and_then(Value::as_str).unwrap_or("");
                        if let Ok(v) = serde_json::from_str::<Value>(raw) {
                            if is_edit_tool_name(name)
                                && let Some(p) = args_path_of(&v)
                                && !dirty.contains(&p)
                            {
                                dirty.push(p);
                            } else if is_exec_tool_name(name)
                                && args_cmd_of(&v).is_some_and(|c| looks_like_check_cmd(&c))
                            {
                                dirty.clear();
                            }
                        }
                    }
                }
            }
            UsageDialect::Anthropic => {
                if item.get("role").and_then(Value::as_str) != Some("assistant") {
                    continue;
                }
                if let Some(blocks) = item.get("content").and_then(Value::as_array) {
                    for b in blocks {
                        if b.get("type").and_then(Value::as_str) != Some("tool_use") {
                            continue;
                        }
                        let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                        if let Some(inp) = b.get("input") {
                            if is_edit_tool_name(name)
                                && let Some(p) = args_path_of(inp)
                                && !dirty.contains(&p)
                            {
                                dirty.push(p);
                            } else if is_exec_tool_name(name)
                                && args_cmd_of(inp).is_some_and(|c| looks_like_check_cmd(&c))
                            {
                                dirty.clear();
                            }
                        }
                    }
                }
            }
            UsageDialect::OpenAiResponses => {
                if item.get("type").and_then(Value::as_str) != Some("function_call") {
                    continue;
                }
                let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                let raw = item.get("arguments").and_then(Value::as_str).unwrap_or("");
                if let Ok(v) = serde_json::from_str::<Value>(raw) {
                    if is_edit_tool_name(name)
                        && let Some(p) = args_path_of(&v)
                        && !dirty.contains(&p)
                    {
                        dirty.push(p);
                    } else if is_exec_tool_name(name)
                        && args_cmd_of(&v).is_some_and(|c| looks_like_check_cmd(&c))
                    {
                        dirty.clear();
                    }
                }
            }
        }
    }
    dirty
}

fn response_is_plain_done(resp_json: &Value, dialect: UsageDialect) -> bool {
    match dialect {
        UsageDialect::OpenAi => {
            let has_tc = resp_json
                .pointer("/choices/0/message/tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            let fr = resp_json
                .pointer("/choices/0/finish_reason")
                .and_then(Value::as_str)
                .unwrap_or("stop");
            !has_tc && fr == "stop"
        }
        UsageDialect::Anthropic => {
            let has_tu = resp_json
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
                });
            let sr = resp_json
                .get("stop_reason")
                .and_then(Value::as_str)
                .unwrap_or("end_turn");
            !has_tu && sr == "end_turn"
        }
        UsageDialect::OpenAiResponses => {
            let has_fc = resp_json
                .get("output")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .any(|i| i.get("type").and_then(Value::as_str) == Some("function_call"))
                });
            !has_fc
        }
    }
}

fn append_unverified_tag(resp_json: &mut Value, dialect: UsageDialect, paths: &[String]) -> bool {
    let tag = format!("\n<unverified_edit paths=\"{}\" />", paths.join(","));
    match dialect {
        UsageDialect::OpenAi => {
            if let Some(Value::String(s)) = resp_json.pointer_mut("/choices/0/message/content")
                && !s.contains("<unverified_edit")
            {
                s.push_str(&tag);
                return true;
            }
        }
        UsageDialect::Anthropic => {
            if let Some(blocks) = resp_json.get_mut("content").and_then(Value::as_array_mut) {
                for b in blocks.iter_mut().rev() {
                    if b.get("type").and_then(Value::as_str) == Some("text")
                        && let Some(Value::String(s)) = b.get_mut("text")
                        && !s.contains("<unverified_edit")
                    {
                        s.push_str(&tag);
                        return true;
                    }
                }
            }
        }
        UsageDialect::OpenAiResponses => {
            if let Some(items) = resp_json.get_mut("output").and_then(Value::as_array_mut) {
                for it in items.iter_mut().rev() {
                    if it.get("type").and_then(Value::as_str) == Some("message")
                        && let Some(cs) = it.get_mut("content").and_then(Value::as_array_mut)
                    {
                        for c in cs.iter_mut().rev() {
                            if let Some(Value::String(s)) = c.get_mut("text")
                                && !s.contains("<unverified_edit")
                            {
                                s.push_str(&tag);
                                return true;
                            }
                        }
                    }
                }
            }
        }
    }
    false
}

/// 2. Coherence-gated done/claim check ("an implicated reply cannot pass").
///
/// Tracks `Edit(path)` events without a subsequent test/check event. If the model tries to emit
/// a plain-text stop while edited paths remain unverified, marks the turn `implicated` and either
/// appends the previous safe check command (when `auto_append_check` is true) or appends an opaque
/// `<unverified_edit paths="..." />` tag.
pub fn check_and_gate_unverified_edit(
    req_json: &Value,
    resp_json: &mut Value,
    dialect: UsageDialect,
    auto_append_check: bool,
) -> CoherenceCheckResult {
    let unverified_paths = collect_unverified_edited_paths(req_json, dialect);
    if unverified_paths.is_empty() || !response_is_plain_done(resp_json, dialect) {
        return CoherenceCheckResult {
            implicated: false,
            unverified_paths: Vec::new(),
            action_taken: false,
        };
    }

    if auto_append_check
        && let Some(exec_spec) = find_exec_tool_spec(req_json)
        && let Some(cmd) = find_previous_check_command(req_json, dialect, &exec_spec.name)
    {
        let mut args = serde_json::Map::new();
        args.insert(exec_spec.arg_key, Value::String(cmd));
        if append_native_tool_call(
            resp_json,
            dialect,
            "call_coherence_verify",
            &exec_spec.name,
            Value::Object(args),
        ) {
            return CoherenceCheckResult {
                implicated: true,
                unverified_paths,
                action_taken: true,
            };
        }
    }

    let tagged = append_unverified_tag(resp_json, dialect, &unverified_paths);
    CoherenceCheckResult {
        implicated: true,
        unverified_paths,
        action_taken: tagged,
    }
}

fn parse_i64_tok(s: &str) -> Option<i64> {
    s.trim().parse::<i64>().ok()
}

type BoundedIntWitnesses = (String, Vec<Vec<i64>>, Vec<Option<i64>>);
type ShortestPathWitness = (usize, Vec<(usize, usize)>, usize, usize, Option<usize>);
type ShortestPathWitnesses = (String, Vec<ShortestPathWitness>);

fn parse_bounded_int_witnesses(text: &str) -> Option<BoundedIntWitnesses> {
    let mut fn_name: Option<String> = None;
    let mut rows = Vec::new();
    let mut outs = Vec::new();
    for line in text.lines() {
        let Some(pos) = line.find("assert_eq!(") else {
            continue;
        };
        let rest = &line[pos + 11..];
        let Some(end_paren) = rest.find(");") else {
            continue;
        };
        let body = &rest[..end_paren];
        let Some(lp) = body.find('(') else {
            continue;
        };
        let name = body[..lp].trim();
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let Some(rp) = body[lp + 1..].find(')') else {
            continue;
        };
        let arg_s = &body[lp + 1..lp + 1 + rp];
        // Skip multi-arg / slice / graph calls here.
        if arg_s.contains('[') || arg_s.contains('&') {
            continue;
        }
        let args: Vec<i64> = arg_s
            .split(',')
            .filter_map(|t| {
                let s = t.trim();
                if s.is_empty() { None } else { parse_i64_tok(s) }
            })
            .collect();
        if args.is_empty() || args.len() > 2 || args.len() != arg_s.split(',').count() {
            continue;
        }
        let after_rp = body[lp + 1 + rp + 1..].trim();
        let Some(rhs) = after_rp.strip_prefix(',').map(str::trim) else {
            continue;
        };
        let out_opt = if rhs == "None" {
            Some(None)
        } else if let Some(inner) = rhs.strip_prefix("Some(").and_then(|s| s.strip_suffix(')')) {
            parse_i64_tok(inner).map(Some)
        } else {
            parse_i64_tok(rhs).map(Some)
        };
        let Some(out_val) = out_opt else {
            continue;
        };
        if let Some(ref existing) = fn_name {
            if existing != name {
                continue;
            }
        } else {
            fn_name = Some(name.to_string());
        }
        rows.push(args);
        outs.push(out_val);
    }
    let name = fn_name?;
    if rows.len() >= 3 && rows.iter().all(|r| r.len() == rows[0].len()) {
        Some((name, rows, outs))
    } else {
        None
    }
}

fn parse_edge_list(raw: &str) -> Option<Vec<(usize, usize)>> {
    let inner = raw.trim().strip_prefix("&[")?.strip_suffix(']')?.trim();
    if inner.is_empty() {
        return Some(Vec::new());
    }
    let mut edges = Vec::new();
    let mut cur = inner;
    while let Some(lp) = cur.find('(') {
        let rp = cur[lp + 1..].find(')')?;
        let pair = &cur[lp + 1..lp + 1 + rp];
        let (a, b) = pair.split_once(',')?;
        edges.push((a.trim().parse::<usize>().ok()?, b.trim().parse::<usize>().ok()?));
        cur = &cur[lp + 1 + rp + 1..];
    }
    Some(edges)
}

fn parse_shortest_path_witnesses(text: &str) -> Option<ShortestPathWitnesses> {
    let mut fn_name: Option<String> = None;
    let mut witnesses = Vec::new();
    for line in text.lines() {
        let Some(pos) = line.find("assert_eq!(") else {
            continue;
        };
        let rest = &line[pos + 11..];
        let Some(end_paren) = rest.find(");") else {
            continue;
        };
        let body = &rest[..end_paren];
        let Some(lp) = body.find('(') else {
            continue;
        };
        let name = body[..lp].trim();
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let after_lp = &body[lp + 1..];
        let Some(lb) = after_lp.find("&[") else {
            continue;
        };
        let Some(rb) = after_lp[lb..].find(']') else {
            continue;
        };
        let n_part = after_lp[..lb].trim().trim_end_matches(',').trim();
        let Ok(n_nodes) = n_part.parse::<usize>() else {
            continue;
        };
        let edges = parse_edge_list(&after_lp[lb..lb + rb + 1])?;
        let tail = after_lp[lb + rb + 1..].trim().trim_start_matches(',').trim();
        let Some(rp) = tail.find(')') else {
            continue;
        };
        let sd: Vec<&str> = tail[..rp].split(',').map(str::trim).collect();
        if sd.len() != 2 {
            continue;
        }
        let (Ok(src), Ok(dst)) = (sd[0].parse::<usize>(), sd[1].parse::<usize>()) else {
            continue;
        };
        let rhs = tail[rp + 1..].trim().strip_prefix(',')?.trim();
        let want = if rhs == "None" {
            None
        } else if let Some(inner) = rhs.strip_prefix("Some(").and_then(|s| s.strip_suffix(')')) {
            Some(inner.trim().parse::<usize>().ok()?)
        } else {
            continue;
        };
        if let Some(ref existing) = fn_name {
            if existing != name {
                continue;
            }
        } else {
            fn_name = Some(name.to_string());
        }
        witnesses.push((n_nodes, edges, src, dst, want));
    }
    let name = fn_name?;
    if witnesses.len() >= 2 {
        Some((name, witnesses))
    } else {
        None
    }
}

/// 3a. Expanded Turn-0 synthesis using `arith_synth::discover_bounded_int_fn` and
/// `graph_synth::discover_shortest_path_fn`.
pub fn try_arith_or_graph_turn0(last_user: &str) -> Option<(String, &'static str)> {
    if !last_user.contains("assert_eq!(") {
        return None;
    }
    if let Some((name, witnesses)) = parse_shortest_path_witnesses(last_user)
        && let Some(res) = discover_shortest_path_fn(&name, &witnesses)
    {
        return Some((res.rust_fn, "graph_bfs"));
    }
    if let Some((name, rows, outs)) = parse_bounded_int_witnesses(last_user) {
        let param_names: Vec<&str> = if rows[0].len() == 1 {
            vec!["x"]
        } else {
            vec!["x", "y"]
        };
        if let Some(res) = discover_bounded_int_fn(&param_names, &rows, &outs)
            && res.exact
        {
            return Some((res.to_rust_fn(&name, &param_names, "i64"), "arith_bounded"));
        }
    }
    None
}

fn parse_single_arith_atom(s: &str) -> Option<(String, ArithAtom)> {
    let t = s.trim().trim_start_matches('(').trim_end_matches(')').trim();
    if let Some((lhs, rhs)) = t.split_once("%")
        && let Some((mod_s, rem_s)) = rhs.split_once("==")
    {
        let var = lhs.trim();
        let modulus = parse_i64_tok(mod_s)?;
        let rem = parse_i64_tok(rem_s)?;
        if modulus > 0 && var.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Some((
                var.to_string(),
                ArithAtom::ModEq {
                    var: 0,
                    modulus,
                    rem,
                },
            ));
        }
    }
    for (op, ctor) in [
        (">=", 0u8),
        ("<=", 1),
        ("==", 2),
        ("!=", 3),
        (">", 4),
        ("<", 5),
    ] {
        if let Some((lhs, rhs)) = t.split_once(op) {
            let var = lhs.trim();
            if var.is_empty() || !var.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                continue;
            }
            let bound = parse_i64_tok(rhs)?;
            let atom = match ctor {
                0 => ArithAtom::Ge { var: 0, bound },
                1 => ArithAtom::Le { var: 0, bound },
                2 => ArithAtom::Eq { var: 0, val: bound },
                3 => return Some((var.to_string(), ArithAtom::Eq { var: 0, val: bound })),
                4 => ArithAtom::Gt { var: 0, bound },
                _ => ArithAtom::Lt { var: 0, bound },
            };
            return Some((var.to_string(), atom));
        }
    }
    None
}

fn parse_arith_guard_expr(src: &str) -> Option<(String, ArithExpr)> {
    let s = src.trim().trim_end_matches(';').trim();
    let s = s.strip_prefix("if ").map(str::trim).unwrap_or(s);
    let s = s.trim_end_matches('{').trim();
    if let Some((a, b)) = s.split_once("&&") {
        let (v1, e1) = parse_arith_guard_expr(a)?;
        let (v2, e2) = parse_arith_guard_expr(b)?;
        if v1 != v2 {
            return None;
        }
        return Some((v1, ArithExpr::And(Box::new(e1), Box::new(e2))));
    }
    if let Some((a, b)) = s.split_once("||") {
        let (v1, e1) = parse_arith_guard_expr(a)?;
        let (v2, e2) = parse_arith_guard_expr(b)?;
        if v1 != v2 {
            return None;
        }
        return Some((v1, ArithExpr::Or(Box::new(e1), Box::new(e2))));
    }
    if s.contains("!=") {
        let (v, atom) = parse_single_arith_atom(s)?;
        return Some((v, ArithExpr::Not(Box::new(ArithExpr::Atom(atom)))));
    }
    let (v, atom) = parse_single_arith_atom(s)?;
    Some((v, ArithExpr::Atom(atom)))
}

/// 3b. Pure single-variable guard refactor equivalence gate using
/// `aessence::verify::generate_arith_boundary_probes`.
///
/// Returns `Some(counterexample_message)` when `old_s` and `new_s` are both pure arithmetic guards
/// over the same variable and disagree on a boundary probe.
pub fn check_arith_guard_edit_equivalence(old_s: &str, new_s: &str) -> Option<String> {
    if old_s.contains('\n') || new_s.contains('\n') {
        return None;
    }
    let (v_old, e_old) = parse_arith_guard_expr(old_s)?;
    let (v_new, e_new) = parse_arith_guard_expr(new_s)?;
    if v_old != v_new {
        return None;
    }
    let mut probes = generate_arith_boundary_probes(&e_old);
    for p in generate_arith_boundary_probes(&e_new) {
        if !probes.contains(&p) {
            probes.push(p);
        }
    }
    probes.sort_unstable();
    for p in probes {
        let o = e_old.eval(&[p]);
        let n = e_new.eval(&[p]);
        if o != n {
            return Some(format!(
                "guard equivalence mismatch at {v_old}={p}: old={o}, new={n}"
            ));
        }
    }
    None
}

/// Map structural request features into 4 content-free buckets (`0..4`).
pub fn feature_bucket(f: &RequestFeatures) -> u8 {
    if f.total_chars > 20_000 || f.turn_count >= 8 || f.error_severity >= 1.0 {
        3
    } else if f.tool_count > 0 || f.turn_count >= 3 {
        2
    } else if f.total_chars > 2_000 || f.code_snippet_count > 0 {
        1
    } else {
        0
    }
}

#[derive(Clone, Debug)]
struct BucketStats {
    pass_ema: f32,
    samples: u64,
    ttft_ema_ms: f64,
}

impl Default for BucketStats {
    fn default() -> Self {
        Self {
            pass_ema: 0.85,
            samples: 0,
            ttft_ema_ms: 0.0,
        }
    }
}

/// 4. Strictly content-free online self-calibrating router threshold adapter (volatile RAM only).
#[derive(Default)]
pub struct OnlineRouterCalibrator {
    buckets: Mutex<BTreeMap<(String, u8), BucketStats>>,
}

impl OnlineRouterCalibrator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_outcome(
        &self,
        model_id: &str,
        bucket: u8,
        escalated_or_failed: bool,
        ttft_ms: f64,
    ) {
        if model_id.is_empty() {
            return;
        }
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let st = map
            .entry((model_id.to_string(), bucket.min(3)))
            .or_default();
        let obs = if escalated_or_failed { 0.0f32 } else { 1.0f32 };
        st.pass_ema = st.pass_ema * 0.8 + obs * 0.2;
        st.samples = st.samples.saturating_add(1);
        if ttft_ms.is_finite() && ttft_ms >= 0.0 {
            st.ttft_ema_ms = if st.ttft_ema_ms == 0.0 {
                ttft_ms
            } else {
                st.ttft_ema_ms * 0.7 + ttft_ms * 0.3
            };
        }
    }

    /// Adjustment added to the `PureFast` / `SpeculativeDraft` threshold:
    /// negative widens fast routing when proven safe, positive tightens toward standard tier.
    pub fn threshold_delta(&self, model_id: &str, bucket: u8) -> f32 {
        let map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let Some(st) = map.get(&(model_id.to_string(), bucket.min(3))) else {
            return 0.0;
        };
        if st.samples < 4 {
            return 0.0;
        }
        if st.pass_ema >= 0.95 {
            -0.08
        } else if st.pass_ema <= 0.75 {
            0.15
        } else {
            // Linear interpolation between (0.75 -> +0.15) and (0.95 -> -0.08).
            let t = (st.pass_ema - 0.75) / 0.20;
            0.15 * (1.0 - t) + (-0.08) * t
        }
    }

    pub fn purge_all(&self) {
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        map.clear();
    }
}

/// 5a. Deterministic consistent-hash slot selection for sticky KV-replica pinning.
pub fn select_sticky_provider_index(tenant_id: &str, cache_key: &str, count: usize) -> usize {
    if count <= 1 {
        return 0;
    }
    let mut h = blake3::Hasher::new();
    h.update(b"agd-sticky-v1:");
    h.update(tenant_id.as_bytes());
    h.update(b"\0");
    h.update(cache_key.as_bytes());
    let b = h.finalize();
    let raw = u64::from_le_bytes(b.as_bytes()[0..8].try_into().unwrap_or([0; 8]));
    (raw as usize) % count
}

/// Rotate the top near-tie effective-cost replica group (`<= $0.05/1M` spread) so multi-turn
/// sessions stick to the same warm KV-cache GPU replica.
pub fn reorder_providers_sticky(
    ranked: &mut [&UpstreamProviderEntry],
    tenant_id: &str,
    cache_key: &str,
    cache_hit_ratio: f64,
    out_to_in_ratio: f64,
) {
    if ranked.len() < 2 || cache_key.is_empty() {
        return;
    }
    let h = cache_hit_ratio.clamp(0.0, 1.0);
    let r = out_to_in_ratio.max(0.0);
    let eff = |p: &UpstreamProviderEntry| {
        (1.0 - h) * p.input_usd_per_mtok
            + h * p.cached_input_usd_per_mtok
            + r * p.output_usd_per_mtok
    };
    let best = eff(ranked[0]);
    let mut tie_len = 1usize;
    while tie_len < ranked.len() && (eff(ranked[tie_len]) - best).abs() <= 0.05 {
        tie_len += 1;
    }
    if tie_len >= 2 {
        let pick = select_sticky_provider_index(tenant_id, cache_key, tie_len);
        ranked[..tie_len].rotate_left(pick);
    }
}

fn tool_name_of(tool: &Value) -> &str {
    tool.pointer("/function/name")
        .and_then(Value::as_str)
        .or_else(|| tool.get("name").and_then(Value::as_str))
        .unwrap_or("")
}

fn tool_desc_of(tool: &Value) -> &str {
    tool.pointer("/function/description")
        .and_then(Value::as_str)
        .or_else(|| tool.get("description").and_then(Value::as_str))
        .unwrap_or("")
}

pub(crate) fn is_core_coding_tool(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    const EXTERNAL_PREFIXES: &[&str] = &[
        "jira_",
        "slack_",
        "sentry_",
        "notion_",
        "linear_",
        "github_",
        "datadog_",
        "prometheus_",
        "pagerduty_",
        "calendar_",
        "confluence_",
        "mcp_",
    ];
    if EXTERNAL_PREFIXES.iter().any(|p| l.starts_with(p)) {
        return false;
    }
    if matches!(l.as_str(), "ls" | "rg" | "find" | "cat") {
        return true;
    }
    [
        "read",
        "write",
        "edit",
        "str_replace",
        "apply_patch",
        "replace_in_file",
        "bash",
        "shell",
        "run_command",
        "exec",
        "terminal",
        "list_files",
        "list_dir",
        "glob",
        "find_files",
        "find_by_name",
        "grep",
        "ripgrep",
        "code_search",
        "file_search",
        "search_code",
        "view_file",
        "get_file",
        "open_file",
        "create_file",
    ]
    .iter()
    .any(|k| l.contains(k))
}

fn collect_history_tool_call_names(req_json: &Value, dialect: UsageDialect) -> Vec<String> {
    let mut names = Vec::new();
    let Some(items) = (match dialect {
        UsageDialect::OpenAiResponses => req_json.get("input").and_then(Value::as_array),
        _ => req_json.get("messages").and_then(Value::as_array),
    }) else {
        return names;
    };
    for item in items {
        if let Some(tcs) = item.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                if let Some(n) = tc.pointer("/function/name").and_then(Value::as_str) {
                    names.push(n.to_string());
                }
            }
        }
        if let Some(blocks) = item.get("content").and_then(Value::as_array) {
            for b in blocks {
                if b.get("type").and_then(Value::as_str) == Some("tool_use")
                    && let Some(n) = b.get("name").and_then(Value::as_str)
                {
                    names.push(n.to_string());
                }
            }
        }
        if item.get("type").and_then(Value::as_str) == Some("function_call")
            && let Some(n) = item.get("name").and_then(Value::as_str)
        {
            names.push(n.to_string());
        }
    }
    names
}

fn lexical_tokens(text: &str) -> HashSet<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|w| w.len() >= 3)
        .map(str::to_ascii_lowercase)
        .collect()
}

/// 5b. Turn-0-only lazy MCP tool pruning (`X-Agd-Prune-Tools: true`).
///
/// Never runs after Turn 0 (zero mid-session KV-prefix breaks). Keeps core coding tools plus the
/// top 4 lexical matches against the user query; summarizes deferred tools in 1 line.
pub fn prune_turn0_mcp_tools(req_json: &mut Value, dialect: UsageDialect) -> usize {
    prune_initial_mcp_tools(req_json, dialect, false, true)
}

/// Initial MCP tool pruning shared by `prune_turn0_mcp_tools` and `SessionToolState`.
/// When `allow_core_history` is true, allows pruning even after Turn-0 scout / Turn-1 bootstrap
/// as long as every prior tool call in history is a core coding tool.
/// Always builds lexical query tokens from `first_user_text` for KV-prefix invariance.
pub(crate) fn prune_initial_mcp_tools(
    req_json: &mut Value,
    dialect: UsageDialect,
    allow_core_history: bool,
    append_note: bool,
) -> usize {
    let tool_count = req_json
        .get("tools")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if tool_count < 8 {
        return 0;
    }

    let (non_sys, has_tool_hist) = match dialect {
        UsageDialect::OpenAiResponses => {
            let Some(items) = req_json.get("input").and_then(Value::as_array) else {
                return 0;
            };
            let has_th = items.iter().any(|it| {
                matches!(
                    it.get("type").and_then(Value::as_str),
                    Some("function_call" | "function_call_output")
                )
            });
            let ns = items
                .iter()
                .filter(|it| {
                    let role = it.get("role").and_then(Value::as_str).unwrap_or("");
                    role != "system" && role != "developer"
                })
                .count();
            (ns, has_th)
        }
        _ => {
            let Some(msgs) = req_json.get("messages").and_then(Value::as_array) else {
                return 0;
            };
            let has_th = msgs.iter().any(|m| {
                m.get("role").and_then(Value::as_str) == Some("tool")
                    || m.get("tool_calls").is_some()
                    || m.get("content").and_then(Value::as_array).is_some_and(|arr| {
                        arr.iter().any(|b| {
                            matches!(
                                b.get("type").and_then(Value::as_str),
                                Some("tool_use" | "tool_result")
                            )
                        })
                    })
            });
            let ns = msgs
                .iter()
                .filter(|m| {
                    let role = m.get("role").and_then(Value::as_str).unwrap_or("");
                    role != "system" && role != "developer"
                })
                .count();
            (ns, has_th)
        }
    };

    if has_tool_hist {
        if !allow_core_history {
            return 0;
        }
        let hist_names = collect_history_tool_call_names(req_json, dialect);
        if hist_names.is_empty() || !hist_names.iter().all(|n| is_core_coding_tool(n)) {
            return 0;
        }
    } else if non_sys > 2 {
        return 0;
    }

    let query_text = crate::api_limits_v9::first_user_text(req_json, dialect).unwrap_or_default();
    let q_toks = lexical_tokens(&query_text);
    let Some(Value::Array(tools)) = req_json.get("tools").cloned() else {
        return 0;
    };

    let mut kept_indices = HashSet::new();
    let mut scored_extra: Vec<(usize, usize)> = Vec::new();
    for (idx, t) in tools.iter().enumerate() {
        let name = tool_name_of(t);
        if is_core_coding_tool(name) {
            kept_indices.insert(idx);
        } else {
            let mut t_toks = lexical_tokens(name);
            t_toks.extend(lexical_tokens(tool_desc_of(t)));
            let overlap = t_toks.intersection(&q_toks).count();
            scored_extra.push((overlap, idx));
        }
    }
    scored_extra.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    for (overlap, idx) in scored_extra.into_iter().take(4) {
        if overlap > 0 {
            kept_indices.insert(idx);
        }
    }
    if kept_indices.is_empty() || kept_indices.len() >= tools.len() {
        return 0;
    }

    let mut kept = Vec::with_capacity(kept_indices.len());
    let mut deferred_names = Vec::new();
    for (idx, t) in tools.into_iter().enumerate() {
        if kept_indices.contains(&idx) {
            kept.push(t);
        } else {
            let name = tool_name_of(&t);
            if !name.is_empty() {
                deferred_names.push(name.to_string());
            }
        }
    }
    let pruned = deferred_names.len();
    if pruned == 0 {
        return 0;
    }
    if let Some(obj) = req_json.as_object_mut() {
        obj.insert("tools".to_string(), Value::Array(kept));
    }
    if append_note {
        let note = format!(
            "\n[available_tools_deferred: {}]",
            deferred_names.join(", ")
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
        }
    }
    pruned
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    #[tokio::test]
    async fn prefix_coalesce_holds_follower_until_leader_warms_and_purges_tenant() {
        let pool = Arc::new(PrefixCoalescePool::new());
        let leader = pool.begin_prefix_flight("t1", "pk-abc");
        let follower = pool.begin_prefix_flight("t1", "pk-abc");
        let (guard, mut rx) = match (leader, follower) {
            (PrefixRole::Leader(g), PrefixRole::Follower(r)) => (g, r),
            _ => panic!("expected leader and follower"),
        };

        let waiter = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_millis(500), rx.changed())
                .await
                .is_ok()
        });
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(!waiter.is_finished(), "follower must wait while prefix is cold");
        guard.mark_warm();
        assert!(waiter.await.unwrap(), "follower should wake once leader warms");

        // Purge clears tenant safely.
        pool.purge_tenant("t1");
        assert!(matches!(
            pool.begin_prefix_flight("t1", "pk-abc"),
            PrefixRole::Leader(_)
        ));
    }

    #[test]
    fn coherence_gate_flags_unverified_edit_and_auto_appends_check() {
        let req = json!({
            "tools": [
                { "type": "function", "function": { "name": "edit_file", "parameters": { "properties": { "path": { "type": "string" } } } } },
                { "type": "function", "function": { "name": "bash", "parameters": { "properties": { "command": { "type": "string" } } } } }
            ],
            "messages": [
                { "role": "user", "content": "Fix lib.rs" },
                { "role": "assistant", "tool_calls": [{ "id": "b1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"cargo test --lib\"}" } }] },
                { "role": "tool", "content": "FAILED" },
                { "role": "assistant", "tool_calls": [{ "id": "e1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"src/lib.rs\"}" } }] },
                { "role": "tool", "content": "ok" }
            ]
        });

        let mut resp_tag = json!({
            "choices": [{
                "message": { "role": "assistant", "content": "Done!" },
                "finish_reason": "stop"
            }]
        });
        let r1 = check_and_gate_unverified_edit(&req, &mut resp_tag, UsageDialect::OpenAi, false);
        assert!(r1.implicated);
        assert_eq!(r1.unverified_paths, vec!["src/lib.rs"]);
        assert!(resp_tag["choices"][0]["message"]["content"].as_str().unwrap().contains("<unverified_edit"));

        let mut resp_auto = json!({
            "choices": [{
                "message": { "role": "assistant", "content": "Done!" },
                "finish_reason": "stop"
            }]
        });
        let r2 = check_and_gate_unverified_edit(&req, &mut resp_auto, UsageDialect::OpenAi, true);
        assert!(r2.implicated && r2.action_taken);
        assert_eq!(resp_auto["choices"][0]["message"]["tool_calls"][0]["function"]["name"], "bash");
    }

    #[test]
    fn arith_and_graph_turn0_and_guard_equivalence_counterexample_work() {
        let arith_spec = "Write bounded:\nassert_eq!(dbl(0), 0);\nassert_eq!(dbl(2), 4);\nassert_eq!(dbl(5), 10);\n";
        let (code, fam) = try_arith_or_graph_turn0(arith_spec).expect("arith synth");
        assert_eq!(fam, "arith_bounded");
        assert!(code.contains("pub fn dbl"), "{code}");

        let graph_spec = concat!(
            "assert_eq!(hops(3, &[(0, 1), (1, 2)], 0, 2), Some(2));\n",
            "assert_eq!(hops(3, &[(0, 1)], 0, 2), None);\n"
        );
        let (gcode, gfam) = try_arith_or_graph_turn0(graph_spec).expect("graph synth");
        assert_eq!(gfam, "graph_bfs");
        assert!(gcode.contains("pub fn hops"), "{gcode}");

        let ce = check_arith_guard_edit_equivalence("x >= 0 && x <= 10", "x > 0 && x <= 10")
            .expect("expected counterexample");
        assert!(ce.contains("x=0"), "{ce}");
        assert!(check_arith_guard_edit_equivalence("x >= 1 && x <= 10", "x > 0 && x <= 10").is_none());
    }

    #[test]
    fn online_router_calibrator_widens_on_passes_and_tightens_on_escalations() {
        let cal = OnlineRouterCalibrator::new();
        assert_eq!(cal.threshold_delta("fast-m", 0), 0.0);
        for _ in 0..8 {
            cal.record_outcome("fast-m", 0, false, 45.0);
        }
        assert!(cal.threshold_delta("fast-m", 0) < 0.0, "expected wider fast routing");

        for _ in 0..10 {
            cal.record_outcome("fast-m", 1, true, 120.0);
        }
        assert!(cal.threshold_delta("fast-m", 1) > 0.0, "expected tighter routing");
    }

    #[test]
    fn sticky_hash_pins_same_session_and_turn0_prunes_irrelevant_mcp_tools() {
        let idx1 = select_sticky_provider_index("t1", "sess-42", 4);
        let idx2 = select_sticky_provider_index("t1", "sess-42", 4);
        assert_eq!(idx1, idx2);

        let mut req = json!({
            "tools": [
                { "type": "function", "function": { "name": "read_file", "description": "Read file" } },
                { "type": "function", "function": { "name": "edit_file", "description": "Edit file" } },
                { "type": "function", "function": { "name": "sentry_list_issues", "description": "List Sentry crash issues" } },
                { "type": "function", "function": { "name": "jira_create_sprint", "description": "Create Jira sprint" } },
                { "type": "function", "function": { "name": "slack_post_emoji", "description": "React with emoji in Slack" } },
                { "type": "function", "function": { "name": "notion_archive_page", "description": "Archive Notion page" } },
                { "type": "function", "function": { "name": "linear_close_cycle", "description": "Close Linear cycle" } },
                { "type": "function", "function": { "name": "calendar_book_room", "description": "Book conference room" } }
            ],
            "messages": [
                { "role": "user", "content": "Check Sentry issues and edit the crashing file" }
            ]
        });
        let pruned = prune_turn0_mcp_tools(&mut req, UsageDialect::OpenAi);
        assert!(pruned >= 4, "expected >=4 irrelevant MCP tools pruned, got {pruned}");
        let kept_names: Vec<&str> = req["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t.pointer("/function/name").and_then(Value::as_str))
            .collect();
        assert!(kept_names.contains(&"read_file"));
        assert!(kept_names.contains(&"edit_file"));
        assert!(kept_names.contains(&"sentry_list_issues"));
        assert!(!kept_names.contains(&"calendar_book_room"));
        assert!(req["messages"][0]["content"].as_str().unwrap().contains("available_tools_deferred"));
    }

    #[test]
    fn core_coding_tool_rejects_external_saas_search_tools() {
        assert!(!is_core_coding_tool("jira_search"));
        assert!(!is_core_coding_tool("slack_search"));
        assert!(!is_core_coding_tool("notion_search"));
        assert!(!is_core_coding_tool("sentry_list_issues"));
        assert!(is_core_coding_tool("list_files"));
        assert!(is_core_coding_tool("read_file"));
        assert!(is_core_coding_tool("edit_file"));
        assert!(is_core_coding_tool("write_file"));
        assert!(is_core_coding_tool("bash"));
        assert!(is_core_coding_tool("grep"));
        assert!(is_core_coding_tool("ls"));
        assert!(is_core_coding_tool("code_search"));
    }
}
