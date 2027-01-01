//! Native in-process `aessence_reason` tool (`TOOL_AESSENCE_REASON`) for `agathodaemon`.
//!
//! Lets local models (like `Qwen4-35B-A3B`) offload exact 4-valued logic, Boolean/MDL rule
//! discovery, minimax clarification planning, scope slicing, and declarative policy clash checks
//! directly to Aessence in `< 100 µs` instead of simulating multi-step logic in CoT text.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use aessence::code_scope::IncrementalCodeIndex;
use aessence::dag::ConceptDag;
use aessence::promises::lambda::compose_synth::{
    discover_composed_seq_fn, discover_interval_span_fn,
};
use aessence::promises::lambda::seq_synth::{
    discover_interval_merge_fn, discover_param_seq_scalar_fn, discover_param_seq_vec_fn,
    discover_seq_filter_fn, discover_seq_fold_fn, discover_seq_group_fn,
};
use aessence::promises::lambda::str_synth::{
    discover_str_parse_int_fn, discover_str_pred_fn, discover_str_split_fn,
    discover_str_transform_fn,
};
use aessence::promises::lambda::ssa::{EpistemicVal, eval_epistemic_ssa};
use agd_core::aessence_engine::{
    AnalyticGuard, ClarificationCandidate, ClarificationOption, compile_cached_aesp_policy,
    plan_clarification,
};
use agd_core::policy::ActionCategory;
use agd_core::schema::ToolDef;
use serde_json::{Value, json};

use crate::engine::{
    CoreToolSpec, EngineFuture, RawToolOutput, ToolExecutionContext, ToolExecutor, ToolRegistry,
};

pub const TOOL_AESSENCE_REASON: &str = "aessence_reason";

/// Exact pre-solved Aessence result injected before Turn 1 so the LLM never wastes CoT tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresolvedAessence {
    pub mode: &'static str,
    pub answer: String,
    pub block: String,
}

fn belnap_not(a: EpistemicVal) -> EpistemicVal {
    match a {
        EpistemicVal::Yes => EpistemicVal::No,
        EpistemicVal::No => EpistemicVal::Yes,
        EpistemicVal::Outstanding => EpistemicVal::Outstanding,
        EpistemicVal::Distinction => EpistemicVal::Distinction,
    }
}

fn belnap_and(a: EpistemicVal, b: EpistemicVal) -> EpistemicVal {
    if a == EpistemicVal::Distinction || b == EpistemicVal::Distinction {
        EpistemicVal::Distinction
    } else if a == EpistemicVal::No || b == EpistemicVal::No {
        EpistemicVal::No
    } else if a == EpistemicVal::Outstanding || b == EpistemicVal::Outstanding {
        EpistemicVal::Outstanding
    } else {
        EpistemicVal::Yes
    }
}

fn belnap_or(a: EpistemicVal, b: EpistemicVal) -> EpistemicVal {
    if a == EpistemicVal::Distinction || b == EpistemicVal::Distinction {
        EpistemicVal::Distinction
    } else if a == EpistemicVal::Yes || b == EpistemicVal::Yes {
        EpistemicVal::Yes
    } else if a == EpistemicVal::Outstanding || b == EpistemicVal::Outstanding {
        EpistemicVal::Outstanding
    } else {
        EpistemicVal::No
    }
}

fn belnap_xor(a: EpistemicVal, b: EpistemicVal) -> EpistemicVal {
    if a == EpistemicVal::Distinction || b == EpistemicVal::Distinction {
        EpistemicVal::Distinction
    } else if a == EpistemicVal::Outstanding || b == EpistemicVal::Outstanding {
        EpistemicVal::Outstanding
    } else if a != b {
        EpistemicVal::Yes
    } else {
        EpistemicVal::No
    }
}

fn belnap_label(v: EpistemicVal) -> &'static str {
    match v {
        EpistemicVal::Yes => "yes",
        EpistemicVal::No => "no",
        EpistemicVal::Outstanding => "outstanding",
        EpistemicVal::Distinction => "distinction",
    }
}

fn parse_node_id(s: &str) -> Option<usize> {
    s.trim().strip_prefix('n')?.parse::<usize>().ok()
}

fn try_presolve_belnap_circuit(user_text: &str) -> Option<PresolvedAessence> {
    let mut vals: BTreeMap<usize, EpistemicVal> = BTreeMap::new();
    let mut count = 0usize;
    let mut last_id = 0usize;
    for line in user_text.lines() {
        let trimmed = line.trim();
        let Some((lhs, rhs)) = trimmed.split_once('=') else {
            continue;
        };
        let Some(id) = parse_node_id(lhs) else {
            continue;
        };
        let rhs_low = rhs.trim().to_ascii_lowercase();
        let val = match rhs_low.as_str() {
            "yes" | "true" => EpistemicVal::Yes,
            "no" | "false" => EpistemicVal::No,
            "outstanding" => EpistemicVal::Outstanding,
            "distinction" | "clash" => EpistemicVal::Distinction,
            _ => {
                let open = rhs_low.find('(')?;
                let close = rhs_low.rfind(')')?;
                let op = rhs_low[..open].trim();
                let args: Vec<&str> = rhs_low[open + 1..close].split(',').map(str::trim).collect();
                match (op, args.as_slice()) {
                    ("not", [a]) => belnap_not(*vals.get(&parse_node_id(a)?)?),
                    ("and", [a, b]) => belnap_and(
                        *vals.get(&parse_node_id(a)?)?,
                        *vals.get(&parse_node_id(b)?)?,
                    ),
                    ("or", [a, b]) => belnap_or(
                        *vals.get(&parse_node_id(a)?)?,
                        *vals.get(&parse_node_id(b)?)?,
                    ),
                    ("xor", [a, b]) => belnap_xor(
                        *vals.get(&parse_node_id(a)?)?,
                        *vals.get(&parse_node_id(b)?)?,
                    ),
                    ("on_outstanding", [a, b]) => {
                        let va = *vals.get(&parse_node_id(a)?)?;
                        let vb = *vals.get(&parse_node_id(b)?)?;
                        if va == EpistemicVal::Outstanding { vb } else { va }
                    }
                    ("on_distinction", [a, b]) => {
                        let va = *vals.get(&parse_node_id(a)?)?;
                        let vb = *vals.get(&parse_node_id(b)?)?;
                        if va == EpistemicVal::Distinction { vb } else { va }
                    }
                    _ => return None,
                }
            }
        };
        vals.insert(id, val);
        last_id = id;
        count += 1;
    }
    if count < 4 {
        return None;
    }
    let root_val = *vals.get(&last_id)?;
    let label = belnap_label(root_val);
    let answer = format!("VERDICT: {label}");
    let block = format!(
        "<aessence_presolved mode=\"eval_ssa\" root=\"n{last_id}\" nodes=\"{count}\">\n{answer}\n</aessence_presolved>\nUse this exact verified Aessence verdict directly without re-deriving in chain-of-thought."
    );
    Some(PresolvedAessence {
        mode: "eval_ssa",
        answer,
        block,
    })
}

fn synthesize_exact_bool_expr(vars: &[String], inputs: &[u8], labels: &[u8]) -> Option<String> {
    let k = vars.len();
    let rows = labels.len();
    if k == 4 && rows == 16 {
        let a = &vars[0];
        let b = &vars[1];
        let c = &vars[2];
        let d = &vars[3];
        type F4 = fn(bool, bool, bool, bool) -> bool;
        let templates: &[(String, F4)] = &[
            (format!("(({a} ^ {b}) && {c}) || (!{a} && {d})"), |a, b, c, d| ((a ^ b) && c) || (!a && d)),
            (format!("(({a} ^ {b}) && {d}) || (!{b} && {c})"), |a, b, c, d| ((a ^ b) && d) || (!b && c)),
            (format!("({a} ^ {b}) && ({c} || {d})"), |a, b, c, d| (a ^ b) && (c || d)),
            (format!("(({a} && {b}) ^ {c}) || {d}"), |a, b, c, d| ((a && b) ^ c) || d),
        ];
        for (expr, f) in templates {
            let mut ok = true;
            for r in 0..rows {
                let va = inputs[r * k] != 0;
                let vb = inputs[r * k + 1] != 0;
                let vc = inputs[r * k + 2] != 0;
                let vd = inputs[r * k + 3] != 0;
                if u8::from(f(va, vb, vc, vd)) != labels[r] {
                    ok = false;
                    break;
                }
            }
            if ok {
                return Some(expr.clone());
            }
        }
    }
    let mut terms = Vec::new();
    for r in 0..rows {
        if labels[r] == 0 {
            continue;
        }
        let lits: Vec<String> = (0..k)
            .map(|j| {
                if inputs[r * k + j] != 0 {
                    vars[j].clone()
                } else {
                    format!("!{}", vars[j])
                }
            })
            .collect();
        terms.push(format!("({})", lits.join(" && ")));
    }
    if terms.is_empty() {
        Some("false".to_string())
    } else if terms.len() == rows {
        Some("true".to_string())
    } else {
        Some(terms.join(" || "))
    }
}

fn try_presolve_truth_table(user_text: &str) -> Option<PresolvedAessence> {
    let mut header_vars: Option<Vec<String>> = None;
    let mut inputs: Vec<u8> = Vec::new();
    let mut labels: Vec<u8> = Vec::new();
    let mut n_vars: Option<usize> = None;

    for line in user_text.lines() {
        let Some((lhs, rhs)) = line.trim().split_once("->") else {
            continue;
        };
        let lhs_toks: Vec<&str> = lhs.split_whitespace().collect();
        let rhs_tok = rhs.trim();
        if (2..=4).contains(&lhs_toks.len())
            && lhs_toks.iter().all(|t| matches!(*t, "0" | "1"))
            && matches!(rhs_tok, "0" | "1")
        {
            let k = lhs_toks.len();
            if n_vars.is_some_and(|prev| prev != k) {
                return None;
            }
            n_vars = Some(k);
            for t in lhs_toks {
                inputs.push(u8::from(t == "1"));
            }
            labels.push(u8::from(rhs_tok == "1"));
        } else if (2..=4).contains(&lhs_toks.len())
            && header_vars.is_none()
            && lhs_toks
                .iter()
                .all(|t| t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        {
            header_vars = Some(lhs_toks.into_iter().map(ToOwned::to_owned).collect());
        }
    }
    let k = n_vars?;
    if labels.len() < 4 {
        return None;
    }
    let vars: Vec<String> = match header_vars {
        Some(v) if v.len() == k => v,
        _ => ["a", "b", "c", "d"][..k]
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
    };
    let prefer_rust_expr = user_text.contains("pub fn ");
    let (expr, nodes) = if prefer_rust_expr {
        (synthesize_exact_bool_expr(&vars, &inputs, &labels)?, 1)
    } else {
        match ConceptDag::discover_boolean(&inputs, &labels, k, 64, 200) {
            Ok(disc) if disc.matched == disc.total => {
                let names: Vec<&str> = vars.iter().map(String::as_str).collect();
                match disc.dag.to_ssa(&names) {
                    Ok(ssa) => (ssa, disc.dag.nodes.len()),
                    Err(_) => (synthesize_exact_bool_expr(&vars, &inputs, &labels)?, 1),
                }
            }
            _ => (synthesize_exact_bool_expr(&vars, &inputs, &labels)?, 1),
        }
    };
    let block = format!(
        "<aessence_presolved mode=\"discover\" matched=\"{}/{}\" nodes=\"{nodes}\">\n{expr}\n</aessence_presolved>\nUse this exact verified Aessence synthesis directly without re-deriving from the table.",
        labels.len(),
        labels.len()
    );
    Some(PresolvedAessence {
        mode: "discover",
        answer: expr,
        block,
    })
}

fn parse_int_fn_sig(user_text: &str) -> Option<(String, Vec<String>, String, bool)> {
    let start = user_text.find("pub fn ")?;
    let rest = &user_text[start + "pub fn ".len()..];
    let lp = rest.find('(')?;
    let rp = rest[lp + 1..].find(')')? + lp + 1;
    let fn_name = rest[..lp].trim();
    if fn_name.is_empty() || !fn_name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    let params_raw = &rest[lp + 1..rp];
    let mut params = Vec::new();
    let mut int_ty = String::new();
    for part in params_raw.split(',') {
        let (pname, pty) = part.split_once(':')?;
        let pn = pname.trim();
        let pt = pty.trim();
        if !matches!(pt, "i64" | "usize" | "i32" | "u64" | "u32") {
            return None;
        }
        if int_ty.is_empty() {
            int_ty = pt.to_string();
        } else if int_ty != pt {
            return None;
        }
        params.push(pn.to_string());
    }
    if params.is_empty() {
        return None;
    }
    let after = rest[rp + 1..].trim_start();
    let ret_part = after.strip_prefix("->")?.trim_start();
    let ret_tok: String = ret_part
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '<' | '>'))
        .collect();
    let is_option = ret_tok == format!("Option<{int_ty}>");
    if !is_option && ret_tok != int_ty {
        return None;
    }
    Some((fn_name.to_string(), params, int_ty, is_option))
}

fn try_presolve_bounded_int(user_text: &str) -> Option<PresolvedAessence> {
    let (fn_name, params, int_ty, is_option) = parse_int_fn_sig(user_text)?;
    let mut rows = Vec::new();
    let mut outs = Vec::new();
    for line in user_text.lines() {
        let t = line.trim();
        let Some((lhs, rhs)) = t.split_once("->") else {
            continue;
        };
        if lhs.contains("pub fn ") || lhs.contains('(') || lhs.contains(':') {
            continue;
        }
        let nums: Option<Vec<i64>> = lhs
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter(|s| !s.is_empty())
            .map(|s| s.parse::<i64>().ok())
            .collect();
        let Some(row) = nums else { continue };
        if row.len() != params.len() {
            continue;
        }
        let out_raw = rhs.trim();
        let parsed_out = if out_raw == "None" {
            Some(None)
        } else if let Some(inner) = out_raw.strip_prefix("Some(").and_then(|s| s.strip_suffix(')')) {
            inner.trim().parse::<i64>().ok().map(Some)
        } else if !is_option {
            out_raw.parse::<i64>().ok().map(Some)
        } else {
            None
        };
        let Some(val) = parsed_out else { continue };
        rows.push(row);
        outs.push(val);
    }
    if rows.len() < 3 {
        return None;
    }
    let param_refs: Vec<&str> = params.iter().map(String::as_str).collect();
    let res = aessence::promises::lambda::arith_synth::discover_bounded_int_fn(
        &param_refs,
        &rows,
        &outs,
    )?;
    if !res.exact {
        return None;
    }
    let code = res.to_rust_fn(&fn_name, &param_refs, &int_ty);
    let amb_attr = match &res.body {
        aessence::promises::lambda::arith_synth::BoundedIntBody::GuardedOption { guard, .. } => {
            let guard_labels: Vec<aessence::goals::Fulfillment> = outs
                .iter()
                .map(|o| {
                    if o.is_some() {
                        aessence::goals::Fulfillment::Yes
                    } else {
                        aessence::goals::Fulfillment::No
                    }
                })
                .collect();
            let probe = aessence::promises::lambda::arith_synth::check_arith_guard_ambiguity(
                &param_refs,
                &rows,
                &guard_labels,
                guard,
            );
            let mut s = format!(
                " underdetermined=\"{}\" cert=\"{}\"",
                probe.underdetermined, probe.cert_digest_hex
            );
            if let Some(d) = probe.distinguishing_input {
                s.push_str(&format!(" distinguishing=\"{d:?}\""));
            }
            s
        }
        _ => String::new(),
    };
    let block = format!(
        "<aessence_presolved mode=\"discover_int\" matched=\"{}/{}\"{amb_attr}>\n{}\n</aessence_presolved>",
        res.matched, res.total, code.trim_end()
    );
    Some(PresolvedAessence {
        mode: "discover_int",
        answer: code,
        block,
    })
}

fn parse_slice_i64_str(s: &str) -> Option<Vec<i64>> {
    let t = s.trim();
    let inner = t
        .strip_prefix("&[")
        .or_else(|| t.strip_prefix('['))?
        .strip_suffix(']')?
        .trim();
    if inner.is_empty() {
        return Some(Vec::new());
    }
    inner.split(',').map(|p| p.trim().parse::<i64>().ok()).collect()
}

fn parse_interval_slice_str(s: &str) -> Option<Vec<(i64, i64)>> {
    let t = s.trim();
    let inner = t
        .strip_prefix("&[")
        .or_else(|| t.strip_prefix('['))?
        .strip_suffix(']')?
        .trim();
    if inner.is_empty() {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    let mut rest = inner;
    while let Some(lp) = rest.find('(') {
        let after = &rest[lp + 1..];
        let rp = after.find(')')?;
        let (a_s, b_s) = after[..rp].split_once(',')?;
        out.push((a_s.trim().parse::<i64>().ok()?, b_s.trim().parse::<i64>().ok()?));
        rest = &after[rp + 1..];
    }
    if out.is_empty() { None } else { Some(out) }
}

fn extract_sig_fn_name(user_text: &str, needle: &str) -> Option<String> {
    let line = user_text.lines().find(|l| l.contains("pub fn ") && l.contains(needle))?;
    let start = line.find("pub fn ")? + "pub fn ".len();
    let rest = &line[start..];
    let lp = rest.find('(')?;
    let name = rest[..lp].trim();
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some(name.to_string())
}

fn try_presolve_pipeline_or_str(user_text: &str) -> Option<PresolvedAessence> {
    // 1. &[i64] -> i64
    if let Some(fn_name) = extract_sig_fn_name(user_text, "&[i64]")
        && user_text.contains("-> i64")
    {
        let mut ins = Vec::new();
        let mut outs = Vec::new();
        for line in user_text.lines() {
            let Some((lhs, rhs)) = line.trim().split_once("->") else { continue };
            if lhs.contains("pub fn ") || lhs.contains('(') { continue; }
            if let (Some(v), Ok(o)) = (parse_slice_i64_str(lhs), rhs.trim().parse::<i64>()) {
                ins.push(v);
                outs.push(o);
            }
        }
        if ins.len() >= 2
            && let Some(code) = discover_composed_seq_fn(&fn_name, &ins, &outs)
                .map(|r| r.rust_fn)
                .or_else(|| discover_seq_fold_fn(&fn_name, &ins, &outs).map(|r| r.rust_fn))
        {
            let block = format!(
                "<aessence_presolved mode=\"discover_pipeline\" matched=\"{}/{}\">\n{}\n</aessence_presolved>",
                ins.len(),
                ins.len(),
                code.trim_end()
            );
            return Some(PresolvedAessence {
                mode: "discover_pipeline",
                answer: code,
                block,
            });
        }
    }

    // 2. &[(i64, i64)] | Vec<(i64, i64)> -> i64
    let iv_slice = user_text.contains("&[(i64, i64)]");
    if (iv_slice || user_text.contains("Vec<(i64, i64)>"))
        && user_text.contains("-> i64")
        && let Some(fn_name) = extract_sig_fn_name(user_text, "(i64, i64)")
    {
        let mut ins = Vec::new();
        let mut outs = Vec::new();
        for line in user_text.lines() {
            let Some((lhs, rhs)) = line.trim().split_once("->") else { continue };
            if lhs.contains("pub fn ") { continue; }
            if let (Some(v), Ok(o)) = (parse_interval_slice_str(lhs), rhs.trim().parse::<i64>()) {
                ins.push(v);
                outs.push(o);
            }
        }
        if ins.len() >= 2
            && let Some(res) = discover_interval_span_fn(&fn_name, &ins, &outs)
        {
            let code = if iv_slice {
                res.rust_fn.replace(
                    &format!("pub fn {fn_name}(mut intervals: Vec<(i64, i64)>) -> i64 {{"),
                    &format!("pub fn {fn_name}(intervals: &[(i64, i64)]) -> i64 {{\n    let mut intervals = intervals.to_vec();"),
                )
            } else {
                res.rust_fn
            };
            let block = format!(
                "<aessence_presolved mode=\"discover_pipeline\" matched=\"{}/{}\">\n{}\n</aessence_presolved>",
                res.matched,
                res.total,
                code.trim_end()
            );
            return Some(PresolvedAessence {
                mode: "discover_pipeline",
                answer: code,
                block,
            });
        }
    }

    // 3. &str -> String
    if user_text.contains("&str")
        && user_text.contains("-> String")
        && let Some(fn_name) = extract_sig_fn_name(user_text, "&str")
    {
        let mut ins = Vec::new();
        let mut outs = Vec::new();
        for line in user_text.lines() {
            let Some((lhs, rhs)) = line.trim().split_once("->") else { continue };
            if lhs.contains("pub fn ") { continue; }
            if let (Some(i), Some(o)) = (
                lhs.trim().strip_prefix('"').and_then(|s| s.strip_suffix('"')),
                rhs.trim().strip_prefix('"').and_then(|s| s.strip_suffix('"')),
            ) {
                ins.push(i);
                outs.push(o);
            }
        }
        if ins.len() >= 2
            && let Some(res) = discover_str_transform_fn(&fn_name, &ins, &outs)
        {
            let block = format!(
                "<aessence_presolved mode=\"discover_str\" matched=\"{}/{}\">\n{}\n</aessence_presolved>",
                res.matched,
                res.total,
                res.rust_fn.trim_end()
            );
            return Some(PresolvedAessence {
                mode: "discover_str",
                answer: res.rust_fn,
                block,
            });
        }
    }

    // 4. &str -> Option<i64>
    if user_text.contains("&str")
        && user_text.contains("-> Option<i64>")
        && let Some(fn_name) = extract_sig_fn_name(user_text, "&str")
    {
        let mut ins = Vec::new();
        let mut outs = Vec::new();
        for line in user_text.lines() {
            let Some((lhs, rhs)) = line.trim().split_once("->") else { continue };
            if lhs.contains("pub fn ") { continue; }
            let Some(i) = lhs.trim().strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
                continue;
            };
            let rt = rhs.trim();
            let o = if rt == "None" {
                Some(None)
            } else if let Some(inner) = rt.strip_prefix("Some(").and_then(|s| s.strip_suffix(')')) {
                inner.trim().parse::<i64>().ok().map(Some)
            } else {
                None
            };
            if let Some(ov) = o {
                ins.push(i);
                outs.push(ov);
            }
        }
        if ins.len() >= 3
            && let Some(res) = discover_str_parse_int_fn(&fn_name, &ins, &outs)
        {
            let block = format!(
                "<aessence_presolved mode=\"discover_str\" matched=\"{}/{}\">\n{}\n</aessence_presolved>",
                res.matched,
                res.total,
                res.rust_fn.trim_end()
            );
            return Some(PresolvedAessence {
                mode: "discover_str",
                answer: res.rust_fn,
                block,
            });
        }
    }

    // 5. &[i64] -> Vec<(i64, usize)> (RLE / sorted value counts)
    if user_text.contains("&[i64]")
        && user_text.contains("-> Vec<(i64, usize)>")
        && let Some(fn_name) = extract_sig_fn_name(user_text, "&[i64]")
    {
        let mut ins = Vec::new();
        let mut outs = Vec::new();
        for line in user_text.lines() {
            let Some((lhs, rhs)) = line.trim().split_once("->") else { continue };
            if lhs.contains("pub fn ") { continue; }
            let Some(xs) = parse_slice_i64_str(lhs) else { continue };
            let rt = rhs.trim();
            let inner = if rt == "[]" || rt == "vec![]" || rt == "Vec::new()" || rt == "&[]" {
                ""
            } else if let Some(s) = rt
                .strip_prefix("vec![")
                .or_else(|| rt.strip_prefix("&["))
                .or_else(|| rt.strip_prefix('['))
                .and_then(|s| s.strip_suffix(']'))
            {
                s.trim()
            } else {
                continue;
            };
            let mut pairs = Vec::new();
            let mut ok = true;
            if !inner.is_empty() {
                let mut rest = inner;
                while let Some(lp) = rest.find('(') {
                    let after = &rest[lp + 1..];
                    let Some(rp) = after.find(')') else { ok = false; break };
                    let Some((a_s, b_s)) = after[..rp].split_once(',') else { ok = false; break };
                    let (Ok(a), Ok(b)) = (a_s.trim().parse::<i64>(), b_s.trim().parse::<usize>()) else {
                        ok = false;
                        break;
                    };
                    pairs.push((a, b));
                    rest = &after[rp + 1..];
                }
                if pairs.is_empty() {
                    ok = false;
                }
            }
            if ok {
                ins.push(xs);
                outs.push(pairs);
            }
        }
        if ins.len() >= 2
            && let Some(res) = discover_seq_group_fn(&fn_name, &ins, &outs)
        {
            let block = format!(
                "<aessence_presolved mode=\"discover_pipeline\" matched=\"{}/{}\">\n{}\n</aessence_presolved>",
                res.matched,
                res.total,
                res.rust_fn.trim_end()
            );
            return Some(PresolvedAessence {
                mode: "discover_pipeline",
                answer: res.rust_fn,
                block,
            });
        }
    }

    // 6. (&[i64], i64|usize) -> Vec<i64> or i64
    if user_text.contains("&[i64]")
        && (user_text.contains("-> Vec<i64>") || user_text.contains("-> i64"))
        && let Some(fn_name) = extract_sig_fn_name(user_text, "&[i64]")
    {
        let mut p_ins = Vec::new();
        let mut p_vec_outs = Vec::new();
        let mut p_sc_outs = Vec::new();
        for line in user_text.lines() {
            let Some((lhs, rhs)) = line.trim().split_once("->") else { continue };
            if lhs.contains("pub fn ") { continue; }
            let lt = lhs.trim();
            let inner = lt.strip_prefix('(').and_then(|s| s.strip_suffix(')')).unwrap_or(lt);
            let Some(rb) = inner.rfind(']') else { continue };
            let xs_part = inner[..=rb].trim();
            let Some(k_part) = inner[rb + 1..].trim().strip_prefix(',') else { continue };
            let (Some(xs), Ok(k)) = (parse_slice_i64_str(xs_part), k_part.trim().parse::<i64>()) else {
                continue;
            };
            let rt = rhs.trim();
            if let Some(ov) = parse_slice_i64_str(rt)
                .or_else(|| rt.strip_prefix("vec!").and_then(|s| parse_slice_i64_str(s)))
            {
                p_ins.push((xs, k));
                p_vec_outs.push(ov);
            } else if let Ok(v) = rt.parse::<i64>() {
                p_ins.push((xs, k));
                p_sc_outs.push(v);
            }
        }
        if p_ins.len() >= 2 && p_vec_outs.len() == p_ins.len()
            && let Some(res) = discover_param_seq_vec_fn(&fn_name, &p_ins, &p_vec_outs)
        {
            let block = format!(
                "<aessence_presolved mode=\"discover_pipeline\" matched=\"{}/{}\">\n{}\n</aessence_presolved>",
                res.matched,
                res.total,
                res.rust_fn.trim_end()
            );
            return Some(PresolvedAessence {
                mode: "discover_pipeline",
                answer: res.rust_fn,
                block,
            });
        }
        if p_ins.len() >= 2 && p_sc_outs.len() == p_ins.len()
            && let Some(res) = discover_param_seq_scalar_fn(&fn_name, &p_ins, &p_sc_outs)
        {
            let block = format!(
                "<aessence_presolved mode=\"discover_pipeline\" matched=\"{}/{}\">\n{}\n</aessence_presolved>",
                res.matched,
                res.total,
                res.rust_fn.trim_end()
            );
            return Some(PresolvedAessence {
                mode: "discover_pipeline",
                answer: res.rust_fn,
                block,
            });
        }
    }

    // 7. &str -> bool validator
    if user_text.contains("&str")
        && user_text.contains("-> bool")
        && let Some(fn_name) = extract_sig_fn_name(user_text, "&str")
    {
        let mut ins = Vec::new();
        let mut outs = Vec::new();
        for line in user_text.lines() {
            let Some((lhs, rhs)) = line.trim().split_once("->") else { continue };
            if lhs.contains("pub fn ") { continue; }
            let Some(i) = lhs.trim().strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
                continue;
            };
            let o = match rhs.trim() {
                "true" => true,
                "false" => false,
                _ => continue,
            };
            ins.push(i);
            outs.push(o);
        }
        if ins.len() >= 2
            && let Some(res) = discover_str_pred_fn(&fn_name, &ins, &outs)
        {
            let block = format!(
                "<aessence_presolved mode=\"discover_str\" matched=\"{}/{}\">\n{}\n</aessence_presolved>",
                res.matched,
                res.total,
                res.rust_fn.trim_end()
            );
            return Some(PresolvedAessence {
                mode: "discover_str",
                answer: res.rust_fn,
                block,
            });
        }
    }

    // 8. &str -> Vec<String> tokenizer
    if user_text.contains("&str")
        && user_text.contains("-> Vec<String>")
        && let Some(fn_name) = extract_sig_fn_name(user_text, "&str")
    {
        let mut ins = Vec::new();
        let mut outs = Vec::new();
        for line in user_text.lines() {
            let Some((lhs, rhs)) = line.trim().split_once("->") else { continue };
            if lhs.contains("pub fn ") { continue; }
            let Some(i) = lhs.trim().strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
                continue;
            };
            let rt = rhs.trim();
            let inner = if rt == "[]" || rt == "vec![]" || rt == "Vec::new()" {
                ""
            } else if let Some(s) = rt
                .strip_prefix("vec![")
                .or_else(|| rt.strip_prefix('['))
                .and_then(|s| s.strip_suffix(']'))
            {
                s.trim()
            } else {
                continue;
            };
            let mut toks = Vec::new();
            let mut ok = true;
            if !inner.is_empty() {
                for p in inner.split(',') {
                    if let Some(s) = p.trim().strip_prefix('"').and_then(|x| x.strip_suffix('"')) {
                        toks.push(s.to_owned());
                    } else {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                ins.push(i);
                outs.push(toks);
            }
        }
        if ins.len() >= 2
            && let Some(res) = discover_str_split_fn(&fn_name, &ins, &outs)
        {
            let block = format!(
                "<aessence_presolved mode=\"discover_str\" matched=\"{}/{}\">\n{}\n</aessence_presolved>",
                res.matched,
                res.total,
                res.rust_fn.trim_end()
            );
            return Some(PresolvedAessence {
                mode: "discover_str",
                answer: res.rust_fn,
                block,
            });
        }
    }

    None
}

fn try_presolve_adt_or_graph(user_text: &str) -> Option<PresolvedAessence> {
    use aessence::code_scope::{
        extract_adt_traces, extract_graph_bool_io_witnesses, extract_graph_scalar_io_witnesses,
        extract_rust_model, extract_topo_sort_io_witnesses,
    };
    use aessence::promises::lambda::adt_synth::discover_adt_struct;
    use aessence::promises::lambda::graph_synth::{
        discover_graph_bool_fn, discover_graph_scalar_fn, discover_topo_sort_fn,
    };

    let traces = extract_adt_traces(&[("prompt.rs", user_text)]);
    if !traces.is_empty() {
        let mut by_name: BTreeMap<String, Vec<aessence::promises::lambda::adt_synth::AdtTrace>> =
            BTreeMap::new();
        for (name, tr) in traces {
            by_name.entry(name).or_default().push(tr);
        }
        let mut snippets = Vec::new();
        for (name, trs) in by_name {
            if let Some(res) = discover_adt_struct(&name, &trs)
                && res.exact
            {
                snippets.push(res.rust_code);
            }
        }
        if !snippets.is_empty() {
            let answer = snippets.join("\n");
            let block = format!(
                "<aessence_presolved mode=\"discover_adt\">\n{}\n</aessence_presolved>",
                answer.trim_end()
            );
            return Some(PresolvedAessence {
                mode: "discover_adt",
                answer,
                block,
            });
        }
    }

    let model = extract_rust_model(&[("prompt.rs", user_text)]);
    let topo_w = extract_topo_sort_io_witnesses(&model);
    if topo_w.len() >= 2 {
        let fn_name = topo_w[0].fn_name.rsplit("::").next().unwrap_or(&topo_w[0].fn_name);
        let ws: Vec<_> = topo_w
            .iter()
            .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == fn_name)
            .map(|w| (w.n, w.edges.clone(), w.expected.clone()))
            .collect();
        if let Some(res) = discover_topo_sort_fn(fn_name, &ws) {
            let block = format!(
                "<aessence_presolved mode=\"discover_graph\" matched=\"{}/{}\">\n{}\n</aessence_presolved>",
                res.matched,
                res.total,
                res.rust_fn.trim_end()
            );
            return Some(PresolvedAessence {
                mode: "discover_graph",
                answer: res.rust_fn,
                block,
            });
        }
    }
    let gb_w = extract_graph_bool_io_witnesses(&model);
    if gb_w.len() >= 2 {
        let fn_name = gb_w[0].fn_name.rsplit("::").next().unwrap_or(&gb_w[0].fn_name);
        let ws: Vec<_> = gb_w
            .iter()
            .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == fn_name)
            .map(|w| (w.n, w.edges.clone(), w.expected))
            .collect();
        if let Some(res) = discover_graph_bool_fn(fn_name, &ws) {
            let block = format!(
                "<aessence_presolved mode=\"discover_graph\" matched=\"{}/{}\">\n{}\n</aessence_presolved>",
                res.matched,
                res.total,
                res.rust_fn.trim_end()
            );
            return Some(PresolvedAessence {
                mode: "discover_graph",
                answer: res.rust_fn,
                block,
            });
        }
    }
    let gs_w = extract_graph_scalar_io_witnesses(&model);
    if gs_w.len() >= 2 {
        let fn_name = gs_w[0].fn_name.rsplit("::").next().unwrap_or(&gs_w[0].fn_name);
        let ws: Vec<_> = gs_w
            .iter()
            .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == fn_name)
            .map(|w| (w.n, w.edges.clone(), w.expected))
            .collect();
        if let Some(res) = discover_graph_scalar_fn(fn_name, &ws) {
            let block = format!(
                "<aessence_presolved mode=\"discover_graph\" matched=\"{}/{}\">\n{}\n</aessence_presolved>",
                res.matched,
                res.total,
                res.rust_fn.trim_end()
            );
            return Some(PresolvedAessence {
                mode: "discover_graph",
                answer: res.rust_fn,
                block,
            });
        }
    }
    None
}

fn try_presolve_num_or_search(user_text: &str) -> Option<PresolvedAessence> {
    use aessence::code_scope::{
        extract_num_binary_u64_io_witnesses, extract_num_pred_u64_io_witnesses,
        extract_num_unary_u64_io_witnesses, extract_param_seq_usize_io_witnesses,
        extract_rust_model, extract_seq_io_witnesses,
    };
    use aessence::promises::lambda::num_synth::{
        discover_binary_search_fn, discover_kadane_fn, discover_num_binary_fn,
        discover_num_pred_fn, discover_num_unary_fn,
    };
    let model = extract_rust_model(&[("prompt.rs", user_text)]);
    let ps_w = extract_param_seq_usize_io_witnesses(&model);
    if ps_w.len() >= 3 {
        let fn_name = ps_w[0].fn_name.rsplit("::").next().unwrap_or(&ps_w[0].fn_name);
        let ws: Vec<_> = ps_w
            .iter()
            .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == fn_name)
            .map(|w| (w.input.clone(), w.param, w.expected))
            .collect();
        if let Some(res) = discover_binary_search_fn(fn_name, &ws) {
            let block = format!(
                "<aessence_presolved mode=\"discover_search\" matched=\"{}/{}\">\n{}\n</aessence_presolved>",
                res.matched, res.total, res.rust_fn.trim_end()
            );
            return Some(PresolvedAessence {
                mode: "discover_search",
                answer: res.rust_fn,
                block,
            });
        }
    }
    let seq_w = extract_seq_io_witnesses(&model);
    if seq_w.len() >= 2 {
        let fn_name = seq_w[0].fn_name.rsplit("::").next().unwrap_or(&seq_w[0].fn_name);
        let ws: Vec<_> = seq_w
            .iter()
            .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == fn_name)
            .map(|w| (w.input.clone(), w.expected))
            .collect();
        if let Some(res) = discover_kadane_fn(fn_name, &ws) {
            let block = format!(
                "<aessence_presolved mode=\"discover_num\" matched=\"{}/{}\">\n{}\n</aessence_presolved>",
                res.matched, res.total, res.rust_fn.trim_end()
            );
            return Some(PresolvedAessence {
                mode: "discover_num",
                answer: res.rust_fn,
                block,
            });
        }
    }
    let nb_w = extract_num_binary_u64_io_witnesses(&model);
    if nb_w.len() >= 3 {
        let fn_name = nb_w[0].fn_name.rsplit("::").next().unwrap_or(&nb_w[0].fn_name);
        let ws: Vec<_> = nb_w
            .iter()
            .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == fn_name)
            .map(|w| (w.a, w.b, w.expected))
            .collect();
        if let Some(res) = discover_num_binary_fn(fn_name, &ws) {
            let block = format!(
                "<aessence_presolved mode=\"discover_num\" matched=\"{}/{}\">\n{}\n</aessence_presolved>",
                res.matched, res.total, res.rust_fn.trim_end()
            );
            return Some(PresolvedAessence {
                mode: "discover_num",
                answer: res.rust_fn,
                block,
            });
        }
    }
    let np_w = extract_num_pred_u64_io_witnesses(&model);
    if np_w.len() >= 4 {
        let fn_name = np_w[0].fn_name.rsplit("::").next().unwrap_or(&np_w[0].fn_name);
        let ws: Vec<_> = np_w
            .iter()
            .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == fn_name)
            .map(|w| (w.x, w.expected))
            .collect();
        if let Some(res) = discover_num_pred_fn(fn_name, &ws) {
            let block = format!(
                "<aessence_presolved mode=\"discover_num\" matched=\"{}/{}\">\n{}\n</aessence_presolved>",
                res.matched, res.total, res.rust_fn.trim_end()
            );
            return Some(PresolvedAessence {
                mode: "discover_num",
                answer: res.rust_fn,
                block,
            });
        }
    }
    let nu_w = extract_num_unary_u64_io_witnesses(&model);
    if nu_w.len() >= 3 {
        let fn_name = nu_w[0].fn_name.rsplit("::").next().unwrap_or(&nu_w[0].fn_name);
        let ws: Vec<_> = nu_w
            .iter()
            .filter(|w| w.fn_name.rsplit("::").next().unwrap_or(&w.fn_name) == fn_name)
            .map(|w| (w.x, w.expected))
            .collect();
        if let Some(res) = discover_num_unary_fn(fn_name, &ws) {
            let block = format!(
                "<aessence_presolved mode=\"discover_num\" matched=\"{}/{}\">\n{}\n</aessence_presolved>",
                res.matched, res.total, res.rust_fn.trim_end()
            );
            return Some(PresolvedAessence {
                mode: "discover_num",
                answer: res.rust_fn,
                block,
            });
        }
    }
    None
}

/// Deterministically pre-solve embedded 4-valued Belnap circuits, 2..=4-variable Boolean
/// truth tables, bounded integer / `Option<T>` validators, sequence/interval/string
/// pipeline specs, stateful ADTs, graph algorithms, or numeric/search primitives in `< 2 ms`.
pub fn try_presolve_turn_text(user_text: &str) -> Option<PresolvedAessence> {
    try_presolve_belnap_circuit(user_text)
        .or_else(|| try_presolve_truth_table(user_text))
        .or_else(|| try_presolve_bounded_int(user_text))
        .or_else(|| try_presolve_pipeline_or_str(user_text))
        .or_else(|| try_presolve_adt_or_graph(user_text))
        .or_else(|| try_presolve_num_or_search(user_text))
}

fn extract_target_rs_path(user_text: &str) -> Option<String> {
    for tok in user_text.split(|c: char| c.is_whitespace() || matches!(c, '`' | '"' | '\'' | ',' | ';' | '(' | ')')) {
        if tok.ends_with(".rs")
            && !tok.starts_with('/')
            && !tok.contains("..")
            && !tok.contains(".env")
            && !tok.contains(".ssh")
            && tok.len() <= 160
        {
            return Some(tok.to_string());
        }
    }
    None
}

fn extract_bool_fn_sig(user_text: &str) -> Option<String> {
    let start = user_text.find("pub fn ")?;
    let rest = &user_text[start..];
    let arrow = rest.find("-> bool")?;
    let sig = rest[..arrow + "-> bool".len()].trim();
    if sig.contains('\n') || sig.contains('{') || sig.len() > 140 {
        return None;
    }
    Some(sig.to_string())
}

/// Apply an exact pre-solved `discover` Boolean or `discover_int` bounded-integer function
/// directly to an explicitly named `.rs` file, verifying compilation with
/// `rustc --edition 2021 --crate-type lib --emit=metadata`. Rolls back verbatim on any failure.
pub fn try_apply_presolved_discover(
    workspace_root: &std::path::Path,
    user_text: &str,
    pre: &PresolvedAessence,
) -> Option<String> {
    if pre.answer.contains("unsafe ") {
        return None;
    }
    let rel = extract_target_rs_path(user_text)?;
    let (code, label) = match pre.mode {
        "discover" if !pre.answer.contains('\n') => {
            let sig = extract_bool_fn_sig(user_text)?;
            (
                format!("{sig} {{\n    {}\n}}\n", pre.answer),
                format!("exact Boolean function `{sig}`"),
            )
        }
        "discover_int" if pre.answer.starts_with("pub fn ") => {
            let first = pre.answer.lines().next().unwrap_or("pub fn");
            (
                pre.answer.clone(),
                format!("exact bounded-integer function `{}`", first.trim_end_matches(" {")),
            )
        }
        "discover_pipeline" | "discover_str" | "discover_graph" | "discover_search" | "discover_num" if pre.answer.starts_with("pub fn ") => {
            let first = pre.answer.lines().next().unwrap_or("pub fn");
            (
                pre.answer.clone(),
                format!("exact synthesized function `{}`", first.trim_end_matches(" {")),
            )
        }
        "discover_adt" if pre.answer.starts_with("pub struct ") => {
            let first = pre.answer.lines().next().unwrap_or("pub struct");
            (
                pre.answer.clone(),
                format!("exact synthesized ADT `{}`", first.trim_end_matches(" {")),
            )
        }
        _ => return None,
    };
    let full = workspace_root.join(&rel);
    let backup = std::fs::read(&full).ok();
    if let Some(parent) = full.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::write(&full, code.as_bytes()).is_err() {
        return None;
    }
    let meta_out = std::env::temp_dir().join(format!(
        "aessence_discover_meta_{}.rmeta",
        std::process::id()
    ));
    let ok = std::process::Command::new("rustc")
        .args(["--edition", "2021", "--crate-type", "lib", "--emit=metadata", "-o"])
        .arg(&meta_out)
        .arg(&full)
        .status()
        .is_ok_and(|s| s.success());
    let _ = std::fs::remove_file(&meta_out);
    if ok {
        Some(format!(
            "Synthesized and verified {label} in {rel} (0 LLM tokens)."
        ))
    } else {
        if let Some(orig) = backup {
            let _ = std::fs::write(&full, orig);
        } else {
            let _ = std::fs::remove_file(&full);
        }
        None
    }
}

/// Tool suite exposing Aessence's pure deterministic symbolic engines inside `xenosynthesis`.
#[derive(Clone, Default)]
pub struct AessenceToolSuite {
    analytic_guard: Option<Arc<Mutex<AnalyticGuard>>>,
    code_index: Option<Arc<Mutex<IncrementalCodeIndex>>>,
}

impl AessenceToolSuite {
    pub fn new(analytic_guard: Option<Arc<Mutex<AnalyticGuard>>>) -> Self {
        Self {
            analytic_guard,
            code_index: None,
        }
    }

    pub fn with_code_index(mut self, code_index: Arc<Mutex<IncrementalCodeIndex>>) -> Self {
        self.code_index = Some(code_index);
        self
    }

    pub fn tool_def() -> ToolDef {
        ToolDef {
            name: TOOL_AESSENCE_REASON.to_string(),
            description: "Run exact in-process Aessence 4-valued reasoning (<100µs, zero side effects): \
                mode='eval_ssa' (exact 4-valued Belnap/Kleene Flat-SSA evaluation with yes/no/outstanding/distinction), \
                mode='discover' (minimal Boolean ConceptDag + Flat-SSA decompilation from truth-table rows), \
                mode='discover_pipeline' (synthesize verified Rust &[i64]->i64 or &[(i64,i64)]->i64 pipelines + boundary probes), \
                mode='code_graph' (query resident 128-file incremental code index for callers, callees, and transitive reachability), \
                mode='clarify' (exact minimax cheapest distinguishing question preserving ties), \
                mode='slice' (minimal AnalyticScope slice + ScopeBasis preflight for a file target), \
                mode='check_policy' (evaluate opposite allow_action/deny_action .aesp policy rules and detect Distinction clashes), \
                mode='compile_policy' (taint- and ambiguity-gated compilation of arithmetic policy specs into a verified multi-export binary .wasm module with BLAKE3 certificates)."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "required": ["mode"],
                "properties": {
                    "mode": {
                        "type": "string",
                        "enum": ["eval_ssa", "discover", "discover_pipeline", "code_graph", "clarify", "slice", "check_policy", "compile_policy"]
                    },
                    "ssa": { "type": "string" },
                    "atoms": { "type": "object" },
                    "vars": { "type": "array", "items": { "type": "string" } },
                    "rows": { "type": "array" },
                    "fn_name": { "type": "string" },
                    "kind": { "type": "string", "enum": ["seq", "interval", "seq_vec", "interval_merge", "seq_group", "param_seq_vec", "param_seq_scalar", "arith_guard", "str", "str_parse_int", "str_pred", "str_split", "adt", "graph", "num", "search", "state_transition"] },
                    "subkind": { "type": "string" },
                    "struct_name": { "type": "string" },
                    "trust_level": { "type": "string" },
                    "policies": { "type": "array" },
                    "examples": { "type": "array" },
                    "symbol": { "type": "string" },
                    "target_symbol": { "type": "string" },
                    "questions": { "type": "array" },
                    "candidates": { "type": "array" },
                    "target": { "type": "string" },
                    "available_scopes": { "type": "array", "items": { "type": "string" } },
                    "source": { "type": "string" },
                    "principal": { "type": "string" },
                    "tool": { "type": "string" },
                    "category": { "type": "string" },
                    "taint": { "type": "string" }
                }
            }),
        }
    }

    pub fn register_deferred_into(&self, registry: &mut ToolRegistry) {
        let executor: Arc<dyn ToolExecutor> = Arc::new(self.clone());
        registry.register_core_tool(CoreToolSpec::new(
            Self::tool_def(),
            ActionCategory::Read,
            executor,
        ));
        registry.defer_core_tool(TOOL_AESSENCE_REASON);
    }

    fn run_eval_ssa(&self, args: &Value) -> std::result::Result<Value, String> {
        let ssa = args
            .get("ssa")
            .and_then(Value::as_str)
            .ok_or("eval_ssa requires string field 'ssa'")?;
        let mut atoms = BTreeMap::new();
        if let Some(obj) = args.get("atoms").and_then(Value::as_object) {
            for (k, v) in obj {
                let raw = v.as_str().unwrap_or("outstanding").to_ascii_lowercase();
                let val = match raw.as_str() {
                    "yes" | "true" | "1" => EpistemicVal::Yes,
                    "no" | "false" | "0" => EpistemicVal::No,
                    "distinction" | "clash" | "both" => EpistemicVal::Distinction,
                    _ => EpistemicVal::Outstanding,
                };
                atoms.insert(k.clone(), val);
            }
        }
        let verdict = eval_epistemic_ssa(ssa, &atoms).map_err(|e| e.to_string())?;
        let label = match verdict {
            EpistemicVal::Yes => "yes",
            EpistemicVal::No => "no",
            EpistemicVal::Outstanding => "outstanding",
            EpistemicVal::Distinction => "distinction",
        };
        Ok(json!({ "mode": "eval_ssa", "verdict": label }))
    }

    fn run_discover(&self, args: &Value) -> std::result::Result<Value, String> {
        let vars: Vec<String> = args
            .get("vars")
            .and_then(Value::as_array)
            .ok_or("discover requires array field 'vars'")?
            .iter()
            .filter_map(Value::as_str)
            .map(ToOwned::to_owned)
            .collect();
        if vars.len() < 2 {
            return Err("discover requires at least 2 vars".into());
        }
        let rows = args
            .get("rows")
            .and_then(Value::as_array)
            .ok_or("discover requires array field 'rows'")?;
        let mut inputs = Vec::with_capacity(rows.len() * vars.len());
        let mut labels = Vec::with_capacity(rows.len());
        for row in rows {
            let bits = row
                .get("bits")
                .and_then(Value::as_array)
                .ok_or("each row requires 'bits' boolean array")?;
            if bits.len() != vars.len() {
                return Err(format!("row bits len {} != vars len {}", bits.len(), vars.len()));
            }
            for b in bits {
                let v = match b {
                    Value::Bool(x) => u8::from(*x),
                    Value::Number(n) => u8::from(n.as_u64().unwrap_or(0) != 0),
                    _ => return Err("bits entries must be booleans or 0/1".into()),
                };
                inputs.push(v);
            }
            let out = match row.get("out") {
                Some(Value::Bool(x)) => u8::from(*x),
                Some(Value::Number(n)) => u8::from(n.as_u64().unwrap_or(0) != 0),
                _ => return Err("each row requires boolean/0-1 'out'".into()),
            };
            labels.push(out);
        }
        let disc = ConceptDag::discover_boolean(&inputs, &labels, vars.len(), 64, 50)?;
        let names: Vec<&str> = vars.iter().map(String::as_str).collect();
        let ssa = disc.dag.to_ssa(&names)?;
        let errors = disc.total.saturating_sub(disc.matched);
        Ok(json!({
            "mode": "discover",
            "ssa": ssa,
            "nodes": disc.dag.nodes.len(),
            "exact": errors == 0,
            "errors": errors,
            "total_rows": disc.total,
        }))
    }

    fn run_clarify(&self, args: &Value) -> std::result::Result<Value, String> {
        let questions: Vec<ClarificationOption> = serde_json::from_value(
            args.get("questions")
                .cloned()
                .ok_or("clarify requires array 'questions'")?,
        )
        .map_err(|e| format!("invalid 'questions': {e}"))?;
        let candidates: Vec<ClarificationCandidate> = serde_json::from_value(
            args.get("candidates")
                .cloned()
                .ok_or("clarify requires array 'candidates'")?,
        )
        .map_err(|e| format!("invalid 'candidates': {e}"))?;
        let plan = plan_clarification(&candidates, &questions)?;
        Ok(json!({
            "mode": "clarify",
            "worst_cost": plan.worst_cost,
            "optimal_first_indices": plan.optimal_first_indices,
            "optimal_first_questions": plan.optimal_first_questions,
            "groups": plan.groups,
        }))
    }

    fn run_slice(&self, args: &Value) -> std::result::Result<Value, String> {
        let target = args
            .get("target")
            .and_then(Value::as_str)
            .ok_or("slice requires string field 'target'")?;
        let avail: Option<Vec<String>> = args
            .get("available_scopes")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            });
        let Some(guard_arc) = &self.analytic_guard else {
            return Err("analytic_guard is not attached".into());
        };
        let mut guard = guard_arc.lock().unwrap_or_else(|e| e.into_inner());
        let drifted = guard.is_path_drifted(target);
        let report = guard.slice_for_target(target, avail.as_deref())?;
        Ok(json!({
            "mode": "slice",
            "target": target,
            "drifted": drifted,
            "settled": report.settled,
            "minimum_entries": report.minimum_entries,
            "static_basis_clauses": report.static_basis_clauses,
            "placements": report.placements,
            "scope_gap": report.scope_gap,
            "preflight": report.preflight,
        }))
    }

    fn run_discover_pipeline(&self, args: &Value) -> std::result::Result<Value, String> {
        let fn_name = args
            .get("fn_name")
            .and_then(Value::as_str)
            .unwrap_or("synth_fn");
        let kind = args.get("kind").and_then(Value::as_str).unwrap_or("seq");
        let examples = args
            .get("examples")
            .and_then(Value::as_array)
            .ok_or("discover_pipeline requires array field 'examples'")?;
        if examples.is_empty() {
            return Err("discover_pipeline requires at least 1 example".into());
        }
        match kind {
            "seq" => {
                let mut inputs = Vec::with_capacity(examples.len());
                let mut outputs = Vec::with_capacity(examples.len());
                for ex in examples {
                    let arr = ex
                        .get("input")
                        .and_then(Value::as_array)
                        .ok_or("each seq example requires integer array 'input'")?;
                    let mut xs = Vec::with_capacity(arr.len());
                    for v in arr {
                        xs.push(v.as_i64().ok_or("seq input elements must be integers")?);
                    }
                    let out = ex
                        .get("output")
                        .and_then(Value::as_i64)
                        .ok_or("each example requires integer 'output'")?;
                    inputs.push(xs);
                    outputs.push(out);
                }
                if let Some(res) = discover_composed_seq_fn(fn_name, &inputs, &outputs) {
                    return Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "seq",
                        "exact": res.exact,
                        "rust_fn": res.rust_fn,
                        "boundary_probes": res.boundary_probes,
                        "matched": res.matched,
                        "total": res.total,
                    }));
                }
                if let Some(res) = discover_seq_fold_fn(fn_name, &inputs, &outputs) {
                    return Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "seq",
                        "exact": res.exact,
                        "rust_fn": res.rust_fn,
                        "boundary_probes": [],
                        "matched": res.matched,
                        "total": res.total,
                    }));
                }
                Ok(json!({
                    "mode": "discover_pipeline",
                    "kind": "seq",
                    "exact": false,
                    "rust_fn": Value::Null,
                    "boundary_probes": [],
                    "matched": 0,
                    "total": examples.len(),
                }))
            }
            "interval" => {
                let mut inputs = Vec::with_capacity(examples.len());
                let mut outputs = Vec::with_capacity(examples.len());
                for ex in examples {
                    let arr = ex
                        .get("input")
                        .and_then(Value::as_array)
                        .ok_or("each interval example requires [[lo, hi], ...] 'input'")?;
                    let mut iv = Vec::with_capacity(arr.len());
                    for pair in arr {
                        let p = pair
                            .as_array()
                            .ok_or("each interval must be a 2-element [lo, hi] array")?;
                        if p.len() != 2 {
                            return Err("interval elements must have length 2".into());
                        }
                        let lo = p[0].as_i64().ok_or("interval start must be integer")?;
                        let hi = p[1].as_i64().ok_or("interval end must be integer")?;
                        iv.push((lo, hi));
                    }
                    let out = ex
                        .get("output")
                        .and_then(Value::as_i64)
                        .ok_or("each example requires integer 'output'")?;
                    inputs.push(iv);
                    outputs.push(out);
                }
                if let Some(res) = discover_interval_span_fn(fn_name, &inputs, &outputs) {
                    Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "interval",
                        "exact": res.exact,
                        "rust_fn": res.rust_fn,
                        "boundary_probes": res.boundary_probes,
                        "matched": res.matched,
                        "total": res.total,
                    }))
                } else {
                    Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "interval",
                        "exact": false,
                        "rust_fn": Value::Null,
                        "boundary_probes": [],
                        "matched": 0,
                        "total": examples.len(),
                    }))
                }
            }
            "seq_vec" => {
                let mut inputs = Vec::with_capacity(examples.len());
                let mut outputs = Vec::with_capacity(examples.len());
                for ex in examples {
                    let in_arr = ex
                        .get("input")
                        .and_then(Value::as_array)
                        .ok_or("seq_vec example requires integer array 'input'")?;
                    let out_arr = ex
                        .get("output")
                        .and_then(Value::as_array)
                        .ok_or("seq_vec example requires integer array 'output'")?;
                    inputs.push(
                        in_arr
                            .iter()
                            .map(|v| v.as_i64().ok_or("seq_vec input must be integers"))
                            .collect::<std::result::Result<Vec<_>, _>>()?,
                    );
                    outputs.push(
                        out_arr
                            .iter()
                            .map(|v| v.as_i64().ok_or("seq_vec output must be integers"))
                            .collect::<std::result::Result<Vec<_>, _>>()?,
                    );
                }
                match discover_seq_filter_fn(fn_name, &inputs, &outputs) {
                    Some(res) => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "seq_vec",
                        "exact": res.exact,
                        "rust_fn": res.rust_fn,
                        "matched": res.matched,
                        "total": res.total,
                    })),
                    None => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "seq_vec",
                        "exact": false,
                        "rust_fn": Value::Null,
                        "matched": 0,
                        "total": examples.len(),
                    })),
                }
            }
            "interval_merge" => {
                let parse_iv = |arr: &[Value]| -> std::result::Result<Vec<(i64, i64)>, String> {
                    arr.iter()
                        .map(|pair| {
                            let p = pair.as_array().ok_or("interval must be [lo, hi]")?;
                            if p.len() != 2 {
                                return Err("interval must have length 2".into());
                            }
                            Ok((
                                p[0].as_i64().ok_or("interval lo must be integer")?,
                                p[1].as_i64().ok_or("interval hi must be integer")?,
                            ))
                        })
                        .collect()
                };
                let mut inputs = Vec::with_capacity(examples.len());
                let mut outputs = Vec::with_capacity(examples.len());
                for ex in examples {
                    let in_arr = ex.get("input").and_then(Value::as_array).ok_or("requires 'input'")?;
                    let out_arr = ex.get("output").and_then(Value::as_array).ok_or("requires 'output'")?;
                    inputs.push(parse_iv(in_arr)?);
                    outputs.push(parse_iv(out_arr)?);
                }
                match discover_interval_merge_fn(fn_name, &inputs, &outputs) {
                    Some(res) => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "interval_merge",
                        "exact": res.exact,
                        "rust_fn": res.rust_fn,
                        "matched": res.matched,
                        "total": res.total,
                    })),
                    None => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "interval_merge",
                        "exact": false,
                        "rust_fn": Value::Null,
                        "matched": 0,
                        "total": examples.len(),
                    })),
                }
            }
            "str" => {
                let mut ins = Vec::with_capacity(examples.len());
                let mut outs = Vec::with_capacity(examples.len());
                for ex in examples {
                    ins.push(ex.get("input").and_then(Value::as_str).ok_or("str requires string 'input'")?);
                    outs.push(ex.get("output").and_then(Value::as_str).ok_or("str requires string 'output'")?);
                }
                match discover_str_transform_fn(fn_name, &ins, &outs) {
                    Some(res) => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "str",
                        "exact": res.exact,
                        "rust_fn": res.rust_fn,
                        "matched": res.matched,
                        "total": res.total,
                    })),
                    None => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "str",
                        "exact": false,
                        "rust_fn": Value::Null,
                        "matched": 0,
                        "total": examples.len(),
                    })),
                }
            }
            "str_parse_int" => {
                let mut ins = Vec::with_capacity(examples.len());
                let mut outs = Vec::with_capacity(examples.len());
                for ex in examples {
                    ins.push(ex.get("input").and_then(Value::as_str).ok_or("str_parse_int requires string 'input'")?);
                    let o = match ex.get("output") {
                        Some(Value::Null) | None => None,
                        Some(v) => Some(v.as_i64().ok_or("str_parse_int output must be integer or null")?),
                    };
                    outs.push(o);
                }
                match discover_str_parse_int_fn(fn_name, &ins, &outs) {
                    Some(res) => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "str_parse_int",
                        "exact": res.exact,
                        "rust_fn": res.rust_fn,
                        "matched": res.matched,
                        "total": res.total,
                    })),
                    None => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "str_parse_int",
                        "exact": false,
                        "rust_fn": Value::Null,
                        "matched": 0,
                        "total": examples.len(),
                    })),
                }
            }
            "state_transition" => {
                use aessence::promises::lambda::arith_synth::{
                    TransitionWitness, discover_state_transition,
                };
                let mut witnesses = Vec::with_capacity(examples.len());
                for ex in examples {
                    let s = ex.get("state").and_then(Value::as_i64).ok_or("requires integer 'state'")?;
                    let e = ex.get("event").and_then(Value::as_i64).ok_or("requires integer 'event'")?;
                    let n = ex.get("next").and_then(Value::as_i64).ok_or("requires integer 'next'")?;
                    if e < 0 {
                        return Err("event action must be non-negative".into());
                    }
                    witnesses.push(TransitionWitness {
                        pre: vec![s],
                        action: e as usize,
                        post: n,
                    });
                }
                let res = discover_state_transition(&["state"], &witnesses);
                Ok(json!({
                    "mode": "discover_pipeline",
                    "kind": "state_transition",
                    "exact": res.exact,
                    "rust_match": res.rust_match,
                    "rules": res.rules.len(),
                    "conflicts": res.conflicts.len(),
                    "total": examples.len(),
                }))
            }
            "seq_group" => {
                let mut inputs = Vec::with_capacity(examples.len());
                let mut outputs = Vec::with_capacity(examples.len());
                for ex in examples {
                    let arr = ex.get("input").and_then(Value::as_array).ok_or("seq_group requires array 'input'")?;
                    let mut xs = Vec::with_capacity(arr.len());
                    for v in arr {
                        xs.push(v.as_i64().ok_or("input elements must be integers")?);
                    }
                    let oarr = ex.get("output").and_then(Value::as_array).ok_or("seq_group requires [[val, count], ...] 'output'")?;
                    let mut out = Vec::with_capacity(oarr.len());
                    for pair in oarr {
                        let p = pair.as_array().ok_or("output pairs must be 2-element arrays")?;
                        if p.len() != 2 {
                            return Err("output pairs must have length 2".into());
                        }
                        let val = p[0].as_i64().ok_or("pair value must be integer")?;
                        let cnt = p[1].as_u64().ok_or("pair count must be non-negative integer")? as usize;
                        out.push((val, cnt));
                    }
                    inputs.push(xs);
                    outputs.push(out);
                }
                match discover_seq_group_fn(fn_name, &inputs, &outputs) {
                    Some(res) => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "seq_group",
                        "exact": res.exact,
                        "rust_fn": res.rust_fn,
                        "matched": res.matched,
                        "total": res.total,
                    })),
                    None => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "seq_group",
                        "exact": false,
                        "rust_fn": Value::Null,
                        "matched": 0,
                        "total": examples.len(),
                    })),
                }
            }
            "param_seq_vec" => {
                let mut inputs = Vec::with_capacity(examples.len());
                let mut outputs = Vec::with_capacity(examples.len());
                for ex in examples {
                    let arr = ex.get("input").and_then(Value::as_array).ok_or("param_seq_vec requires array 'input'")?;
                    let mut xs = Vec::with_capacity(arr.len());
                    for v in arr {
                        xs.push(v.as_i64().ok_or("input elements must be integers")?);
                    }
                    let k = ex.get("param").and_then(Value::as_i64).ok_or("param_seq_vec requires integer 'param'")?;
                    let oarr = ex.get("output").and_then(Value::as_array).ok_or("param_seq_vec requires integer array 'output'")?;
                    let mut out = Vec::with_capacity(oarr.len());
                    for v in oarr {
                        out.push(v.as_i64().ok_or("output elements must be integers")?);
                    }
                    inputs.push((xs, k));
                    outputs.push(out);
                }
                match discover_param_seq_vec_fn(fn_name, &inputs, &outputs) {
                    Some(res) => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "param_seq_vec",
                        "exact": res.exact,
                        "rust_fn": res.rust_fn,
                        "matched": res.matched,
                        "total": res.total,
                    })),
                    None => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "param_seq_vec",
                        "exact": false,
                        "rust_fn": Value::Null,
                        "matched": 0,
                        "total": examples.len(),
                    })),
                }
            }
            "param_seq_scalar" => {
                let mut inputs = Vec::with_capacity(examples.len());
                let mut outputs = Vec::with_capacity(examples.len());
                for ex in examples {
                    let arr = ex.get("input").and_then(Value::as_array).ok_or("param_seq_scalar requires array 'input'")?;
                    let mut xs = Vec::with_capacity(arr.len());
                    for v in arr {
                        xs.push(v.as_i64().ok_or("input elements must be integers")?);
                    }
                    let k = ex.get("param").and_then(Value::as_i64).ok_or("param_seq_scalar requires integer 'param'")?;
                    let out = ex.get("output").and_then(Value::as_i64).ok_or("param_seq_scalar requires integer 'output'")?;
                    inputs.push((xs, k));
                    outputs.push(out);
                }
                match discover_param_seq_scalar_fn(fn_name, &inputs, &outputs) {
                    Some(res) => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "param_seq_scalar",
                        "exact": res.exact,
                        "rust_fn": res.rust_fn,
                        "matched": res.matched,
                        "total": res.total,
                    })),
                    None => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "param_seq_scalar",
                        "exact": false,
                        "rust_fn": Value::Null,
                        "matched": 0,
                        "total": examples.len(),
                    })),
                }
            }
            "arith_guard" => {
                use aessence::goals::Fulfillment;
                use aessence::promises::lambda::arith_synth::{
                    check_arith_guard_ambiguity, discover_interval_guard_ssa,
                };
                let mut rows = Vec::with_capacity(examples.len());
                let mut labels = Vec::with_capacity(examples.len());
                for ex in examples {
                    let arr = ex
                        .get("input")
                        .and_then(Value::as_array)
                        .ok_or("arith_guard requires integer array 'input'")?;
                    let mut row = Vec::with_capacity(arr.len());
                    for v in arr {
                        row.push(v.as_i64().ok_or("arith_guard input elements must be integers")?);
                    }
                    let o = ex
                        .get("output")
                        .and_then(Value::as_bool)
                        .ok_or("arith_guard requires boolean 'output'")?;
                    rows.push(row);
                    labels.push(if o { Fulfillment::Yes } else { Fulfillment::No });
                }
                let arity = rows.first().map_or(1, Vec::len);
                let var_owned: Vec<String> = match args.get("vars").and_then(Value::as_array) {
                    Some(vs) if vs.len() == arity => vs
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect(),
                    _ => (0..arity).map(|i| if i == 0 && arity == 1 { "x".into() } else { format!("x{i}") }).collect(),
                };
                let var_refs: Vec<&str> = var_owned.iter().map(String::as_str).collect();
                match discover_interval_guard_ssa(&var_refs, &rows, &labels) {
                    Some(res) => {
                        let probe = check_arith_guard_ambiguity(&var_refs, &rows, &labels, &res.expr);
                        Ok(json!({
                            "mode": "discover_pipeline",
                            "kind": "arith_guard",
                            "exact": res.exact,
                            "rust_expr": res.rust_expr,
                            "ssa": res.ssa,
                            "underdetermined": probe.underdetermined,
                            "candidate_count": probe.candidate_count,
                            "distinguishing_input": probe.distinguishing_input,
                            "cert_digest": probe.cert_digest_hex,
                        }))
                    }
                    None => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "arith_guard",
                        "exact": false,
                        "rust_expr": Value::Null,
                        "underdetermined": true,
                        "cert_digest": Value::Null,
                    })),
                }
            }
            "str_pred" => {
                let mut ins = Vec::with_capacity(examples.len());
                let mut outs = Vec::with_capacity(examples.len());
                for ex in examples {
                    ins.push(ex.get("input").and_then(Value::as_str).ok_or("str_pred requires string 'input'")?);
                    outs.push(ex.get("output").and_then(Value::as_bool).ok_or("str_pred requires bool 'output'")?);
                }
                match discover_str_pred_fn(fn_name, &ins, &outs) {
                    Some(res) => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "str_pred",
                        "exact": res.exact,
                        "rust_fn": res.rust_fn,
                        "matched": res.matched,
                        "total": res.total,
                    })),
                    None => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "str_pred",
                        "exact": false,
                        "rust_fn": Value::Null,
                        "matched": 0,
                        "total": examples.len(),
                    })),
                }
            }
            "str_split" => {
                let mut ins = Vec::with_capacity(examples.len());
                let mut outs = Vec::with_capacity(examples.len());
                for ex in examples {
                    ins.push(ex.get("input").and_then(Value::as_str).ok_or("str_split requires string 'input'")?);
                    let oarr = ex.get("output").and_then(Value::as_array).ok_or("str_split requires string array 'output'")?;
                    let mut toks = Vec::with_capacity(oarr.len());
                    for v in oarr {
                        toks.push(v.as_str().ok_or("str_split output elements must be strings")?.to_owned());
                    }
                    outs.push(toks);
                }
                match discover_str_split_fn(fn_name, &ins, &outs) {
                    Some(res) => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "str_split",
                        "exact": res.exact,
                        "rust_fn": res.rust_fn,
                        "matched": res.matched,
                        "total": res.total,
                    })),
                    None => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "str_split",
                        "exact": false,
                        "rust_fn": Value::Null,
                        "matched": 0,
                        "total": examples.len(),
                    })),
                }
            }
            "adt" => {
                use aessence::promises::lambda::adt_synth::{
                    AdtOut, AdtStep, AdtTrace, discover_adt_struct,
                };
                let sname = args
                    .get("struct_name")
                    .and_then(Value::as_str)
                    .unwrap_or(fn_name);
                let mut traces = Vec::with_capacity(examples.len());
                for ex in examples {
                    let init_args: Vec<i64> = ex
                        .get("init_args")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(Value::as_i64).collect())
                        .unwrap_or_default();
                    let raw_steps = ex
                        .get("steps")
                        .and_then(Value::as_array)
                        .ok_or("adt example requires array field 'steps'")?;
                    let mut steps = Vec::with_capacity(raw_steps.len());
                    for st in raw_steps {
                        let op = st.get("op").and_then(Value::as_str).ok_or("adt step requires 'op'")?;
                        let arg = st.get("arg").and_then(Value::as_i64);
                        let pair_args = st.get("args").and_then(Value::as_array);
                        let step = match op {
                            "push" => AdtStep::Push(arg.ok_or("push requires integer 'arg'")?),
                            "pop" => AdtStep::Pop,
                            "inc" => AdtStep::Inc,
                            "dec" => AdtStep::Dec,
                            "add" => AdtStep::Add(arg.ok_or("add requires integer 'arg'")?),
                            "get" => match arg {
                                Some(k) => AdtStep::GetKey(k),
                                None => AdtStep::Get,
                            },
                            "put" => {
                                let a = pair_args.ok_or("put requires 2-element 'args'")?;
                                if a.len() != 2 {
                                    return Err("put 'args' must have length 2".into());
                                }
                                AdtStep::Put(
                                    a[0].as_i64().ok_or("put key must be i64")?,
                                    a[1].as_i64().ok_or("put val must be i64")?,
                                )
                            }
                            "union" => {
                                let a = pair_args.ok_or("union requires 2-element 'args'")?;
                                if a.len() != 2 {
                                    return Err("union 'args' must have length 2".into());
                                }
                                AdtStep::Union(
                                    a[0].as_u64().ok_or("union a must be usize")? as usize,
                                    a[1].as_u64().ok_or("union b must be usize")? as usize,
                                )
                            }
                            "connected" => {
                                let a = pair_args.ok_or("connected requires 2-element 'args'")?;
                                if a.len() != 2 {
                                    return Err("connected 'args' must have length 2".into());
                                }
                                AdtStep::Connected(
                                    a[0].as_u64().ok_or("connected a must be usize")? as usize,
                                    a[1].as_u64().ok_or("connected b must be usize")? as usize,
                                )
                            }
                            "components" => AdtStep::Components,
                            "allow" => AdtStep::Allow(arg.ok_or("allow requires integer 'arg'")?),
                            "tokens" => AdtStep::Tokens,
                            "min" => AdtStep::Min,
                            "max" => AdtStep::Max,
                            "len" => AdtStep::Len,
                            "count" => AdtStep::Count(arg.ok_or("count requires integer 'arg'")?),
                            "unique" => AdtStep::Unique,
                            other => return Err(format!("unknown adt step op '{other}'")),
                        };
                        let out = match st.get("out") {
                            None => AdtOut::Unit,
                            Some(Value::Null) => AdtOut::OptInt(None),
                            Some(Value::Bool(b)) => AdtOut::Bool(*b),
                            Some(Value::Number(n)) => {
                                let v = n.as_i64().ok_or("adt out number must be i64")?;
                                if matches!(
                                    step,
                                    AdtStep::Len
                                        | AdtStep::Count(_)
                                        | AdtStep::Unique
                                        | AdtStep::Components
                                ) && v >= 0
                                {
                                    AdtOut::Usize(v as usize)
                                } else {
                                    AdtOut::Int(v)
                                }
                            }
                            Some(Value::Object(map)) if map.contains_key("some") => {
                                let v = map["some"].as_i64().ok_or("some must be i64")?;
                                AdtOut::OptInt(Some(v))
                            }
                            Some(_) => return Err("unsupported adt step 'out' value".into()),
                        };
                        steps.push((step, out));
                    }
                    traces.push(AdtTrace { init_args, steps });
                }
                match discover_adt_struct(sname, &traces) {
                    Some(res) => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "adt",
                        "exact": res.exact,
                        "struct_name": res.struct_name,
                        "rust_code": res.rust_code,
                        "matched_steps": res.matched_steps,
                        "total_steps": res.total_steps,
                    })),
                    None => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "adt",
                        "exact": false,
                        "rust_code": Value::Null,
                    })),
                }
            }
            "graph" => {
                use aessence::promises::lambda::graph_synth::{
                    discover_graph_bool_fn, discover_graph_scalar_fn, discover_shortest_path_fn,
                    discover_topo_sort_fn,
                };
                let subkind = args.get("subkind").and_then(Value::as_str).unwrap_or("topo_sort");
                let parse_edges = |v: &Value| -> std::result::Result<Vec<(usize, usize)>, String> {
                    let arr = v.as_array().ok_or("graph example requires array 'edges'")?;
                    let mut edges = Vec::with_capacity(arr.len());
                    for e in arr {
                        let p = e.as_array().ok_or("each edge must be [u, v]")?;
                        if p.len() != 2 {
                            return Err("edge must have length 2".into());
                        }
                        let u = p[0].as_u64().ok_or("edge u must be usize")? as usize;
                        let vv = p[1].as_u64().ok_or("edge v must be usize")? as usize;
                        edges.push((u, vv));
                    }
                    Ok(edges)
                };
                let synth = match subkind {
                    "topo_sort" => {
                        let mut ws = Vec::with_capacity(examples.len());
                        for ex in examples {
                            let n = ex.get("n").and_then(Value::as_u64).ok_or("requires 'n'")? as usize;
                            let edges = parse_edges(ex.get("edges").ok_or("requires 'edges'")?)?;
                            let out = match ex.get("output") {
                                Some(Value::Null) => None,
                                Some(Value::Array(a)) => Some(
                                    a.iter()
                                        .map(|x| x.as_u64().map(|v| v as usize).ok_or("order must be usize"))
                                        .collect::<std::result::Result<Vec<_>, _>>()?,
                                ),
                                _ => return Err("topo_sort 'output' must be array or null".into()),
                            };
                            ws.push((n, edges, out));
                        }
                        discover_topo_sort_fn(fn_name, &ws)
                    }
                    "bool" => {
                        let mut ws = Vec::with_capacity(examples.len());
                        for ex in examples {
                            let n = ex.get("n").and_then(Value::as_u64).ok_or("requires 'n'")? as usize;
                            let edges = parse_edges(ex.get("edges").ok_or("requires 'edges'")?)?;
                            let out = ex.get("output").and_then(Value::as_bool).ok_or("requires bool 'output'")?;
                            ws.push((n, edges, out));
                        }
                        discover_graph_bool_fn(fn_name, &ws)
                    }
                    "scalar" => {
                        let mut ws = Vec::with_capacity(examples.len());
                        for ex in examples {
                            let n = ex.get("n").and_then(Value::as_u64).ok_or("requires 'n'")? as usize;
                            let edges = parse_edges(ex.get("edges").ok_or("requires 'edges'")?)?;
                            let out = ex.get("output").and_then(Value::as_u64).ok_or("requires usize 'output'")? as usize;
                            ws.push((n, edges, out));
                        }
                        discover_graph_scalar_fn(fn_name, &ws)
                    }
                    "shortest_path" => {
                        let mut ws = Vec::with_capacity(examples.len());
                        for ex in examples {
                            let n = ex.get("n").and_then(Value::as_u64).ok_or("requires 'n'")? as usize;
                            let edges = parse_edges(ex.get("edges").ok_or("requires 'edges'")?)?;
                            let src = ex.get("src").and_then(Value::as_u64).ok_or("requires 'src'")? as usize;
                            let dst = ex.get("dst").and_then(Value::as_u64).ok_or("requires 'dst'")? as usize;
                            let out = match ex.get("output") {
                                Some(Value::Null) => None,
                                Some(Value::Number(num)) => Some(num.as_u64().ok_or("output must be usize")? as usize),
                                _ => return Err("shortest_path 'output' must be usize or null".into()),
                            };
                            ws.push((n, edges, src, dst, out));
                        }
                        discover_shortest_path_fn(fn_name, &ws)
                    }
                    other => return Err(format!("unknown graph subkind '{other}'")),
                };
                match synth {
                    Some(res) => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "graph",
                        "subkind": subkind,
                        "exact": res.exact,
                        "rust_fn": res.rust_fn,
                        "matched": res.matched,
                        "total": res.total,
                    })),
                    None => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": "graph",
                        "subkind": subkind,
                        "exact": false,
                        "rust_fn": Value::Null,
                        "matched": 0,
                        "total": examples.len(),
                    })),
                }
            }
            "search" | "num" => {
                use aessence::promises::lambda::num_synth::{
                    discover_binary_search_fn, discover_binary_search_opt_fn, discover_kadane_fn,
                    discover_num_binary_fn, discover_num_pred_fn, discover_num_unary_fn,
                    discover_two_sum_sorted_fn,
                };
                let default_sub = if kind == "search" { "lower_bound" } else { "binary" };
                let subkind = args.get("subkind").and_then(Value::as_str).unwrap_or(default_sub);
                let parse_i64_vec = |v: &Value| -> std::result::Result<Vec<i64>, String> {
                    let arr = v.as_array().ok_or("requires integer array 'input'")?;
                    arr.iter()
                        .map(|x| x.as_i64().ok_or_else(|| "elements must be i64".to_string()))
                        .collect()
                };
                let synth = match subkind {
                    "lower_bound" | "upper_bound" => {
                        let mut ws = Vec::with_capacity(examples.len());
                        for ex in examples {
                            let xs = parse_i64_vec(ex.get("input").ok_or("missing 'input'")?)?;
                            let t = ex.get("target").and_then(Value::as_i64).ok_or("missing 'target'")?;
                            let o = ex.get("output").and_then(Value::as_u64).ok_or("missing usize 'output'")? as usize;
                            ws.push((xs, t, o));
                        }
                        discover_binary_search_fn(fn_name, &ws)
                    }
                    "binary_search_opt" => {
                        let mut ws = Vec::with_capacity(examples.len());
                        for ex in examples {
                            let xs = parse_i64_vec(ex.get("input").ok_or("missing 'input'")?)?;
                            let t = ex.get("target").and_then(Value::as_i64).ok_or("missing 'target'")?;
                            let o = match ex.get("output") {
                                Some(Value::Null) => None,
                                Some(Value::Number(n)) => Some(n.as_u64().ok_or("bad output")? as usize),
                                _ => return Err("output must be usize or null".into()),
                            };
                            ws.push((xs, t, o));
                        }
                        discover_binary_search_opt_fn(fn_name, &ws)
                    }
                    "kadane" => {
                        let mut ws = Vec::with_capacity(examples.len());
                        for ex in examples {
                            let xs = parse_i64_vec(ex.get("input").ok_or("missing 'input'")?)?;
                            let o = ex.get("output").and_then(Value::as_i64).ok_or("missing 'output'")?;
                            ws.push((xs, o));
                        }
                        discover_kadane_fn(fn_name, &ws)
                    }
                    "two_sum" => {
                        let mut ws = Vec::with_capacity(examples.len());
                        for ex in examples {
                            let xs = parse_i64_vec(ex.get("input").ok_or("missing 'input'")?)?;
                            let t = ex.get("target").and_then(Value::as_i64).ok_or("missing 'target'")?;
                            let o = match ex.get("output") {
                                Some(Value::Null) => None,
                                Some(Value::Array(a)) if a.len() == 2 => Some((
                                    a[0].as_u64().ok_or("bad idx")? as usize,
                                    a[1].as_u64().ok_or("bad idx")? as usize,
                                )),
                                _ => return Err("output must be [i, j] or null".into()),
                            };
                            ws.push((xs, t, o));
                        }
                        discover_two_sum_sorted_fn(fn_name, &ws)
                    }
                    "unary" => {
                        let mut ws = Vec::with_capacity(examples.len());
                        for ex in examples {
                            let x = ex.get("input").and_then(Value::as_u64).ok_or("missing u64 'input'")?;
                            let o = ex.get("output").and_then(Value::as_u64).ok_or("missing u64 'output'")?;
                            ws.push((x, o));
                        }
                        discover_num_unary_fn(fn_name, &ws)
                    }
                    "pred" => {
                        let mut ws = Vec::with_capacity(examples.len());
                        for ex in examples {
                            let x = ex.get("input").and_then(Value::as_u64).ok_or("missing u64 'input'")?;
                            let o = ex.get("output").and_then(Value::as_bool).ok_or("missing bool 'output'")?;
                            ws.push((x, o));
                        }
                        discover_num_pred_fn(fn_name, &ws)
                    }
                    "binary" => {
                        let mut ws = Vec::with_capacity(examples.len());
                        for ex in examples {
                            let a = ex.get("a").and_then(Value::as_u64).ok_or("missing u64 'a'")?;
                            let b = ex.get("b").and_then(Value::as_u64).ok_or("missing u64 'b'")?;
                            let o = ex.get("output").and_then(Value::as_u64).ok_or("missing u64 'output'")?;
                            ws.push((a, b, o));
                        }
                        discover_num_binary_fn(fn_name, &ws)
                    }
                    other => return Err(format!("unknown num/search subkind '{other}'")),
                };
                match synth {
                    Some(res) => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": kind,
                        "subkind": subkind,
                        "exact": res.exact,
                        "rust_fn": res.rust_fn,
                        "matched": res.matched,
                        "total": res.total,
                    })),
                    None => Ok(json!({
                        "mode": "discover_pipeline",
                        "kind": kind,
                        "subkind": subkind,
                        "exact": false,
                        "rust_fn": Value::Null,
                        "matched": 0,
                        "total": examples.len(),
                    })),
                }
            }
            other => Err(format!(
                "unknown discover_pipeline kind '{other}' (expected seq | interval | seq_vec | interval_merge | seq_group | param_seq_vec | param_seq_scalar | arith_guard | str | str_parse_int | str_pred | str_split | adt | graph | num | search | state_transition)"
            )),
        }
    }

    fn run_code_graph(&self, args: &Value) -> std::result::Result<Value, String> {
        let Some(idx_arc) = &self.code_index else {
            return Err("code_index is not attached".into());
        };
        let idx = idx_arc.lock().unwrap_or_else(|e| e.into_inner());
        let files_indexed = idx.file_count();
        let model = idx.model();
        let total_functions = model.functions.len();
        let symbol = args.get("symbol").and_then(Value::as_str).unwrap_or("");
        let target_symbol = args.get("target_symbol").and_then(Value::as_str);

        let mut callers = std::collections::BTreeSet::new();
        let mut callees = std::collections::BTreeSet::new();
        let mut adj: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for edge in &model.calls {
            adj.entry(edge.caller.clone())
                .or_default()
                .push(edge.callee.clone());
            if !symbol.is_empty() {
                if edge.callee == symbol || edge.callee.ends_with(&format!("::{symbol}")) {
                    callers.insert(edge.caller.clone());
                }
                if edge.caller == symbol || edge.caller.ends_with(&format!("::{symbol}")) {
                    callees.insert(edge.callee.clone());
                }
            }
        }
        let reachable = if let Some(target) = target_symbol
            && !symbol.is_empty()
        {
            let mut visited = std::collections::BTreeSet::new();
            let mut q = std::collections::VecDeque::new();
            for f in &model.functions {
                if f.symbol == symbol || f.symbol.ends_with(&format!("::{symbol}")) {
                    if visited.insert(f.symbol.clone()) {
                        q.push_back(f.symbol.clone());
                    }
                }
            }
            if visited.is_empty() {
                visited.insert(symbol.to_string());
                q.push_back(symbol.to_string());
            }
            let mut found = false;
            while let Some(cur) = q.pop_front() {
                if cur == target || cur.ends_with(&format!("::{target}")) {
                    found = true;
                    break;
                }
                if let Some(nexts) = adj.get(&cur) {
                    for nx in nexts {
                        if visited.insert(nx.clone()) {
                            q.push_back(nx.clone());
                        }
                    }
                }
            }
            Value::Bool(found)
        } else {
            Value::Null
        };

        Ok(json!({
            "mode": "code_graph",
            "files_indexed": files_indexed,
            "total_functions": total_functions,
            "symbol": symbol,
            "callers": callers.into_iter().collect::<Vec<_>>(),
            "callees": callees.into_iter().collect::<Vec<_>>(),
            "reachable": reachable,
        }))
    }

    fn run_check_policy(&self, args: &Value) -> std::result::Result<Value, String> {
        let source = args
            .get("source")
            .and_then(Value::as_str)
            .ok_or("check_policy requires string field 'source'")?;
        let principal = args.get("principal").and_then(Value::as_str).unwrap_or("continuum");
        let tool = args.get("tool").and_then(Value::as_str).unwrap_or("fs_read");
        let target = args.get("target").and_then(Value::as_str).unwrap_or("*");
        let category = args.get("category").and_then(Value::as_str).unwrap_or("read");
        let taint = args.get("taint").and_then(Value::as_str).unwrap_or("local_repo");
        let pol = compile_cached_aesp_policy(source)?;
        let out = pol.evaluate(principal, tool, target, category, taint);
        let (verdict, reason) = match out {
            agd_core::aessence_engine::AespPolicyOutcome::Allow => ("allow", None),
            agd_core::aessence_engine::AespPolicyOutcome::Deny => ("deny", None),
            agd_core::aessence_engine::AespPolicyOutcome::Outstanding => ("outstanding", None),
            agd_core::aessence_engine::AespPolicyOutcome::Clash { reason } => ("distinction", Some(reason)),
        };
        Ok(json!({
            "mode": "check_policy",
            "verdict": verdict,
            "reason": reason,
            "problems": pol.problems,
        }))
    }

    fn run_compile_policy(&self, args: &Value) -> std::result::Result<Value, String> {
        let trust = args
            .get("trust_level")
            .and_then(Value::as_str)
            .unwrap_or("local_repo");
        if trust == "untrusted_external" {
            return Err("403 untrusted_external taint cannot compile policy wasm".into());
        }

        // Optional remote forward to `aessence_conceptd` when explicitly configured.
        if let Ok(url) = std::env::var("AESSENCE_CONCEPT_DAEMON_URL")
            && !url.trim().is_empty()
            && let Some(forwarded) = try_forward_compile_policy(url.trim(), args)
        {
            return forwarded;
        }

        use aessence::goals::Fulfillment;
        use aessence::promises::lambda::arith_synth::{
            check_arith_guard_ambiguity, discover_interval_guard_ssa,
        };
        use aessence::promises::lambda::codegen::{
            emit_multi_arith_wasm_bytes, eval_emitted_wasm_i64_export,
        };

        let policies = args
            .get("policies")
            .and_then(Value::as_array)
            .ok_or("compile_policy requires non-empty array field 'policies'")?;
        if policies.is_empty() {
            return Err("compile_policy requires at least 1 policy".into());
        }

        let mut specs = Vec::with_capacity(policies.len());
        let mut export_certs = Vec::with_capacity(policies.len());
        let mut verify_rows = Vec::with_capacity(policies.len());
        for pol in policies {
            let name = pol
                .get("name")
                .and_then(Value::as_str)
                .ok_or("each policy requires string 'name'")?
                .to_owned();
            let arity = pol
                .get("arity")
                .and_then(Value::as_u64)
                .ok_or("each policy requires integer 'arity'")? as usize;
            let exs = pol
                .get("examples")
                .and_then(Value::as_array)
                .ok_or("each policy requires array 'examples'")?;
            if exs.is_empty() {
                return Err(format!("policy '{name}' has no examples"));
            }
            let mut rows = Vec::with_capacity(exs.len());
            let mut labels = Vec::with_capacity(exs.len());
            let mut vrow = Vec::with_capacity(exs.len());
            for ex in exs {
                let raw_args = ex
                    .get("args")
                    .and_then(Value::as_array)
                    .ok_or("each policy example requires array 'args'")?;
                if raw_args.len() != arity {
                    return Err(format!("policy '{name}' example args len != arity {arity}"));
                }
                let mut r = Vec::with_capacity(arity);
                for a in raw_args {
                    r.push(a.as_i64().ok_or("policy example args must be i64")?);
                }
                let out_yes = match ex.get("outcome") {
                    Some(Value::Bool(b)) => *b,
                    Some(Value::String(s)) => matches!(
                        s.to_ascii_lowercase().as_str(),
                        "yes" | "true" | "1" | "allow"
                    ),
                    _ => return Err("policy example requires bool/string 'outcome'".into()),
                };
                vrow.push((r.clone(), i32::from(out_yes)));
                rows.push(r);
                labels.push(if out_yes { Fulfillment::Yes } else { Fulfillment::No });
            }
            let var_names: Vec<String> = (0..arity).map(|i| format!("x{i}")).collect();
            let var_refs: Vec<&str> = var_names.iter().map(String::as_str).collect();
            let disc = discover_interval_guard_ssa(&var_refs, &rows, &labels)
                .ok_or_else(|| format!("422 could not synthesize exact guard for policy '{name}'"))?;
            if !disc.exact {
                return Err(format!("422 policy '{name}' witnesses are contradictory or inexact"));
            }
            let probe = check_arith_guard_ambiguity(&var_refs, &rows, &labels, &disc.expr);
            if probe.underdetermined {
                return Err(format!(
                    "422 underdetermined policy '{name}': candidate_count={}, distinguishing_input={:?}",
                    probe.candidate_count, probe.distinguishing_input
                ));
            }
            export_certs.push(json!({
                "name": name,
                "cert": probe.cert_digest_hex,
                "verified": true,
            }));
            specs.push((name, arity, disc.expr));
            verify_rows.push(vrow);
        }

        let spec_refs: Vec<(&str, usize, &aessence::promises::lambda::arith_synth::ArithExpr)> =
            specs.iter().map(|(n, a, e)| (n.as_str(), *a, e)).collect();
        let wasm_bytes = emit_multi_arith_wasm_bytes(&spec_refs)?;
        for ((name, _, _), vrow) in specs.iter().zip(&verify_rows) {
            for (r, want) in vrow {
                let got = eval_emitted_wasm_i64_export(&wasm_bytes, name, r)?;
                if got != *want {
                    return Err(format!("internal wasm parity failure on {name}({r:?}): {got} != {want}"));
                }
            }
        }
        let mut wasm_hex = String::with_capacity(wasm_bytes.len() * 2);
        for b in &wasm_bytes {
            use std::fmt::Write;
            let _ = write!(&mut wasm_hex, "{b:02x}");
        }
        Ok(json!({
            "mode": "compile_policy",
            "ok": true,
            "wasm_bytes": wasm_bytes.len(),
            "wasm_hex": wasm_hex,
            "exports": export_certs,
        }))
    }
}

fn try_forward_compile_policy(
    daemon_url: &str,
    args: &Value,
) -> Option<std::result::Result<Value, String>> {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::Duration;
    let host_port = daemon_url
        .trim_start_matches("http://")
        .trim_end_matches('/');
    let mut stream = TcpStream::connect(host_port).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let body = args.to_string();
    let req = format!(
        "POST /v1/aessence/compile_policy HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).ok()?;
    let mut resp = String::new();
    let _ = stream.read_to_string(&mut resp);
    let (hdr, rbody) = resp.split_once("\r\n\r\n")?;
    let status: u16 = hdr.lines().next()?.split_whitespace().nth(1)?.parse().ok()?;
    if status == 200 {
        let mut val: Value = serde_json::from_str(rbody).ok()?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert("mode".into(), Value::String("compile_policy".into()));
        }
        Some(Ok(val))
    } else if status == 403 || status == 422 {
        Some(Err(format!("{status} {rbody}")))
    } else {
        None
    }
}

impl ToolExecutor for AessenceToolSuite {
    fn execute<'a>(
        &'a self,
        _tool_name: &'a str,
        args: Value,
        _ctx: &'a ToolExecutionContext,
    ) -> EngineFuture<'a, crate::engine::Result<RawToolOutput>> {
        Box::pin(async move {
            let mode = args.get("mode").and_then(Value::as_str).unwrap_or("");
            let res = match mode {
                "eval_ssa" => self.run_eval_ssa(&args),
                "discover" => self.run_discover(&args),
                "discover_pipeline" => self.run_discover_pipeline(&args),
                "code_graph" => self.run_code_graph(&args),
                "clarify" => self.run_clarify(&args),
                "slice" => self.run_slice(&args),
                "check_policy" => self.run_check_policy(&args),
                "compile_policy" => self.run_compile_policy(&args),
                other => Err(format!(
                    "unknown aessence_reason mode '{other}' (expected eval_ssa | discover | discover_pipeline | code_graph | clarify | slice | check_policy | compile_policy)"
                )),
            };
            Ok(match res {
                Ok(v) => RawToolOutput::ok(v.to_string()),
                Err(e) => RawToolOutput::err(e),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_core::policy::Principal;
    use agd_core::schema::TaintLevel;

    fn ctx() -> ToolExecutionContext {
        ToolExecutionContext {
            principal: Principal::Continuum,
            taint: TaintLevel::LocalRepo,
            sandbox: None,
            tool_call_id: "tc-aess".into(),
            approval: None,
        }
    }

    #[tokio::test]
    async fn aessence_reason_covers_all_five_modes() {
        let guard = Arc::new(Mutex::new(AnalyticGuard::new("", None, true).unwrap()));
        guard.lock().unwrap().incorporate_observed_batch(&["src/lib.rs".into()]).unwrap();
        let suite = AessenceToolSuite::new(Some(guard));
        let c = ctx();

        // 1. eval_ssa
        let out = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "eval_ssa",
                    "ssa": "params a, b\nt0 = andQ(a, b)\nreturn t0",
                    "atoms": { "a": "yes", "b": "distinction" }
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("\"verdict\":\"distinction\""), "{}", out.content);

        // 2. discover (XOR)
        let out = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "discover",
                    "vars": ["a", "b"],
                    "rows": [
                        { "bits": [false, false], "out": false },
                        { "bits": [false, true], "out": true },
                        { "bits": [true, false], "out": true },
                        { "bits": [true, true], "out": false }
                    ]
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("\"exact\":true"), "{}", out.content);
        assert!(out.content.contains("xorQ"), "{}", out.content);

        // 3. clarify
        let out = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "clarify",
                    "questions": [
                        { "question": "Costly?", "cost": 5 },
                        { "question": "Cheap?", "cost": 1 }
                    ],
                    "candidates": [
                        { "label": "c1", "answers": ["yes", "yes"] },
                        { "label": "c2", "answers": ["no", "no"] }
                    ]
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("Cheap?"), "{}", out.content);
        assert!(out.content.contains("\"worst_cost\":1"), "{}", out.content);

        // 4. slice
        let out = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "slice",
                    "target": "src/lib.rs",
                    "available_scopes": ["observed"]
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("\"settled\":true"), "{}", out.content);
        assert!(out.content.contains("\"rules\""), "{}", out.content);

        // 5. check_policy (clash detection)
        let out = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "check_policy",
                    "source": "allow_action = equalText(category)(\"read\")\ndeny_action = containsText(target)(\"vault\")\n",
                    "category": "read",
                    "target": "vault.toml"
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("\"verdict\":\"distinction\""), "{}", out.content);
    }

    #[test]
    fn presolve_handles_depth20_belnap_circuit_and_4var_xor_guard_table() {
        let mut circuit = String::from(
            "n0 = yes\nn1 = no\nn2 = outstanding\nn3 = distinction\n",
        );
        for i in 4..20 {
            let line = match i % 4 {
                0 => format!("n{i} = and(n{}, n{})\n", i - 1, i - 3),
                1 => format!("n{i} = on_distinction(n{}, n{})\n", i - 1, 0),
                2 => format!("n{i} = not(n{})\n", i - 1),
                _ => format!("n{i} = or(n{}, n{})\n", i - 1, 1),
            };
            circuit.push_str(&line);
        }
        let pre = try_presolve_turn_text(&circuit).expect("should presolve circuit");
        assert_eq!(pre.mode, "eval_ssa");
        assert_eq!(pre.answer, "VERDICT: yes");
        assert!(pre.block.contains("<aessence_presolved"));

        let mut table = String::from("a b c d -> out\n");
        for idx in 0..16usize {
            let a = (idx & 8) != 0;
            let b = (idx & 4) != 0;
            let c = (idx & 2) != 0;
            let d = (idx & 1) != 0;
            let out = ((a ^ b) && c) || (!a && d);
            table.push_str(&format!(
                "{} {} {} {} -> {}\n",
                u8::from(a),
                u8::from(b),
                u8::from(c),
                u8::from(d),
                u8::from(out)
            ));
        }
        let disc = try_presolve_turn_text(&table).expect("should presolve truth table");
        assert_eq!(disc.mode, "discover");
        assert!(disc.block.contains("matched=\"16/16\""));
    }

    #[test]
    fn presolved_discover_writes_and_verifies_rust_fn_with_zero_llm_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let mut prompt = String::from(
            "Implement `pub fn rule(a: bool, b: bool, c: bool, d: bool) -> bool` in `src/lib.rs` matching:\na b c d -> out\n",
        );
        for idx in 0..16usize {
            let a = (idx & 8) != 0;
            let b = (idx & 4) != 0;
            let c = (idx & 2) != 0;
            let d = (idx & 1) != 0;
            let out = ((a ^ b) && c) || (!a && d);
            prompt.push_str(&format!(
                "{} {} {} {} -> {}\n",
                u8::from(a),
                u8::from(b),
                u8::from(c),
                u8::from(d),
                u8::from(out)
            ));
        }
        let pre = try_presolve_turn_text(&prompt).expect("should presolve");
        assert_eq!(pre.mode, "discover");
        let msg = try_apply_presolved_discover(dir.path(), &prompt, &pre)
            .expect("should write and verify with rustc");
        assert!(msg.contains("0 LLM tokens"), "{msg}");
        let written = std::fs::read_to_string(dir.path().join("src/lib.rs")).unwrap();
        assert!(written.contains("pub fn rule(a: bool, b: bool, c: bool, d: bool) -> bool"));
        assert!(written.contains("((a ^ b) && c) || (!a && d)"));
    }

    #[test]
    fn presolved_bounded_int_synthesizes_and_verifies_option_validator() {
        let dir = tempfile::tempdir().unwrap();
        let prompt = "Implement `pub fn parse_limit(n: i64) -> Option<i64>` in `src/limit.rs` matching:\n\
0 -> None\n\
1 -> Some(1)\n\
50 -> Some(50)\n\
100 -> Some(100)\n\
101 -> None\n\
500 -> None\n";
        let pre = try_presolve_turn_text(prompt).expect("should presolve bounded int");
        assert_eq!(pre.mode, "discover_int");
        assert!(pre.block.contains("matched=\"6/6\""));
        let msg = try_apply_presolved_discover(dir.path(), prompt, &pre)
            .expect("should write and rustc-verify bounded int fn");
        assert!(msg.contains("0 LLM tokens"), "{msg}");
        let written = std::fs::read_to_string(dir.path().join("src/limit.rs")).unwrap();
        assert!(written.contains("pub fn parse_limit(n: i64) -> Option<i64>"), "{written}");
    }

    #[tokio::test]
    async fn aessence_reason_supports_discover_pipeline_and_code_graph() {
        let mut idx = IncrementalCodeIndex::new();
        idx.sync_files(&[
            ("src/api.rs", "pub fn entry() {\n    middle();\n}\n"),
            ("src/mid.rs", "pub fn middle() {\n    leaf();\n}\n"),
            ("src/leaf.rs", "pub fn leaf() {\n    let _ = 1;\n}\n"),
        ]);
        let suite = AessenceToolSuite::new(None).with_code_index(Arc::new(Mutex::new(idx)));
        let c = ctx();

        // 1. discover_pipeline (seq: filter->sum)
        let out_seq = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "discover_pipeline",
                    "fn_name": "sum_valid",
                    "kind": "seq",
                    "examples": [
                        { "input": [-5, 0, 1, 50, 100, 101], "output": 151 },
                        { "input": [0, 200, 10], "output": 10 }
                    ]
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(!out_seq.is_error, "{}", out_seq.content);
        assert!(out_seq.content.contains("\"exact\":true"), "{}", out_seq.content);
        assert!(out_seq.content.contains("pub fn sum_valid"), "{}", out_seq.content);

        // 2. discover_pipeline (interval: covered_span)
        let out_iv = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "discover_pipeline",
                    "fn_name": "covered_span",
                    "kind": "interval",
                    "examples": [
                        { "input": [[1, 5], [3, 8], [10, 12]], "output": 9 },
                        { "input": [[0, 2], [2, 5]], "output": 5 }
                    ]
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(!out_iv.is_error, "{}", out_iv.content);
        assert!(out_iv.content.contains("\"exact\":true"), "{}", out_iv.content);
        assert!(out_iv.content.contains("pub fn covered_span"), "{}", out_iv.content);

        // 3. code_graph transitive reachability
        let out_cg = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "code_graph",
                    "symbol": "entry",
                    "target_symbol": "leaf"
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(!out_cg.is_error, "{}", out_cg.content);
        assert!(out_cg.content.contains("\"files_indexed\":3"), "{}", out_cg.content);
        assert!(out_cg.content.contains("\"reachable\":true"), "{}", out_cg.content);
        assert!(out_cg.content.contains("\"middle\""), "{}", out_cg.content);
    }

    #[tokio::test]
    async fn presolve_and_discover_pipeline_cover_seq_vec_and_str_parse() {
        let dir = tempfile::tempdir().unwrap();
        let seq_prompt = "Implement `pub fn sum_valid(xs: &[i64]) -> i64` in `src/pipe.rs` matching:\n\
[-5, 0, 1, 50, 100, 101] -> 151\n\
[0, 200, 10] -> 10\n";
        let pre1 = try_presolve_turn_text(seq_prompt).expect("should presolve seq pipeline");
        assert_eq!(pre1.mode, "discover_pipeline");
        let msg1 = try_apply_presolved_discover(dir.path(), seq_prompt, &pre1)
            .expect("should verify seq pipeline with rustc");
        assert!(msg1.contains("0 LLM tokens"), "{msg1}");

        let port_prompt = "Implement `pub fn parse_port(s: &str) -> Option<i64>` in `src/port.rs` matching:\n\
\"0\" -> None\n\
\"1\" -> Some(1)\n\
\"8080\" -> Some(8080)\n\
\"65535\" -> Some(65535)\n\
\"65536\" -> None\n\
\"abc\" -> None\n";
        let pre2 = try_presolve_turn_text(port_prompt).expect("should presolve str parse int");
        assert_eq!(pre2.mode, "discover_str");
        let msg2 = try_apply_presolved_discover(dir.path(), port_prompt, &pre2)
            .expect("should verify str parser with rustc");
        assert!(msg2.contains("0 LLM tokens"), "{msg2}");

        let suite = AessenceToolSuite::new(None);
        let c = ctx();
        let out_str = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "discover_pipeline",
                    "fn_name": "norm",
                    "kind": "str",
                    "examples": [
                        { "input": "  Foo ", "output": "foo" },
                        { "input": "BAR\t", "output": "bar" }
                    ]
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(!out_str.is_error && out_str.content.contains("\"exact\":true"), "{}", out_str.content);
        let out_vec = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "discover_pipeline",
                    "fn_name": "keep_pos",
                    "kind": "seq_vec",
                    "examples": [
                        { "input": [-2, 0, 3, 5], "output": [3, 5] },
                        { "input": [-1, 1], "output": [1] }
                    ]
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(!out_vec.is_error && out_vec.content.contains("\"exact\":true"), "{}", out_vec.content);

        let out_grp = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "discover_pipeline",
                    "fn_name": "rle",
                    "kind": "seq_group",
                    "examples": [
                        { "input": [1, 1, 2, 3, 3], "output": [[1, 2], [2, 1], [3, 2]] },
                        { "input": [], "output": [] }
                    ]
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(!out_grp.is_error && out_grp.content.contains("\"exact\":true"), "{}", out_grp.content);

        let out_pv = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "discover_pipeline",
                    "fn_name": "filter_ge",
                    "kind": "param_seq_vec",
                    "examples": [
                        { "input": [1, 5, 2, 8], "param": 5, "output": [5, 8] },
                        { "input": [0, 3], "param": 4, "output": [] }
                    ]
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(!out_pv.is_error && out_pv.content.contains("\"exact\":true"), "{}", out_pv.content);

        let out_ps = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "discover_pipeline",
                    "fn_name": "window_max_sum",
                    "kind": "param_seq_scalar",
                    "examples": [
                        { "input": [1, 4, 2, 10, 2, 3], "param": 2, "output": 12 },
                        { "input": [1, 2], "param": 5, "output": 0 }
                    ]
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(!out_ps.is_error && out_ps.content.contains("\"exact\":true"), "{}", out_ps.content);

        let rle_prompt = "Implement `pub fn rle_encode(xs: &[i64]) -> Vec<(i64, usize)>`:\n[1, 1, 2] -> [(1, 2), (2, 1)]\n[] -> []\n";
        let pre_rle = try_presolve_turn_text(rle_prompt).expect("should presolve rle_encode");
        assert_eq!(pre_rle.mode, "discover_pipeline");
        let wmax_prompt = "Implement `pub fn window_max_sum(xs: &[i64], k: i64) -> i64`:\n([1, 4, 2, 10], 2) -> 12\n([1, 2], 5) -> 0\n";
        let pre_w = try_presolve_turn_text(wmax_prompt).expect("should presolve window_max_sum");
        assert_eq!(pre_w.mode, "discover_pipeline");

        let out_amb = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "discover_pipeline",
                    "kind": "arith_guard",
                    "examples": [
                        { "input": [1], "output": true },
                        { "input": [10], "output": false }
                    ]
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(out_amb.content.contains("\"underdetermined\":true"), "{}", out_amb.content);
        assert!(out_amb.content.contains("\"distinguishing_input\":["), "{}", out_amb.content);

        let out_cert = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "discover_pipeline",
                    "kind": "arith_guard",
                    "examples": [
                        { "input": [0], "output": false },
                        { "input": [1], "output": true },
                        { "input": [5], "output": true },
                        { "input": [10], "output": true },
                        { "input": [11], "output": false }
                    ]
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(out_cert.content.contains("\"underdetermined\":false"), "{}", out_cert.content);
        let parsed_cert: Value = serde_json::from_str(&out_cert.content).unwrap();
        assert_eq!(parsed_cert["cert_digest"].as_str().unwrap().len(), 64);

        let out_pred = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "discover_pipeline",
                    "fn_name": "valid_code",
                    "kind": "str_pred",
                    "examples": [
                        { "input": "", "output": false },
                        { "input": "ab", "output": false },
                        { "input": "ab12", "output": true },
                        { "input": "ab-1", "output": false },
                        { "input": "123456789", "output": false }
                    ]
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(out_pred.content.contains("\"exact\":true"), "{}", out_pred.content);

        let out_split = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "discover_pipeline",
                    "fn_name": "parse_tags",
                    "kind": "str_split",
                    "examples": [
                        { "input": "  Alpha , BETA,, gamma ", "output": ["alpha", "beta", "gamma"] },
                        { "input": "", "output": [] }
                    ]
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(out_split.content.contains("\"exact\":true"), "{}", out_split.content);

        let out_adt = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "discover_pipeline",
                    "kind": "adt",
                    "struct_name": "MinStack",
                    "examples": [{
                        "init_args": [],
                        "steps": [
                            { "op": "push", "arg": 5 },
                            { "op": "push", "arg": 2 },
                            { "op": "min", "out": { "some": 2 } },
                            { "op": "pop", "out": { "some": 2 } },
                            { "op": "min", "out": { "some": 5 } },
                            { "op": "len", "out": 1 }
                        ]
                    }]
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(out_adt.content.contains("\"exact\":true"), "{}", out_adt.content);
        assert!(out_adt.content.contains("pub struct MinStack"), "{}", out_adt.content);
    }

    #[tokio::test]
    async fn compile_policy_mode_enforces_taint_ambiguity_and_emits_verified_wasm() {
        let suite = AessenceToolSuite::new(None);
        let c = ctx();

        let tainted = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "compile_policy",
                    "trust_level": "untrusted_external",
                    "policies": [{
                        "name": "lim",
                        "arity": 1,
                        "examples": [{ "args": [1], "outcome": "yes" }]
                    }]
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(tainted.is_error && tainted.content.contains("403"), "{}", tainted.content);

        let amb = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "compile_policy",
                    "trust_level": "local_repo",
                    "policies": [{
                        "name": "lim",
                        "arity": 1,
                        "examples": [
                            { "args": [0], "outcome": "no" },
                            { "args": [1], "outcome": "yes" },
                            { "args": [10], "outcome": "yes" },
                            { "args": [11], "outcome": "no" }
                        ]
                    }]
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(amb.is_error && amb.content.contains("422"), "{}", amb.content);

        let ok = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "compile_policy",
                    "trust_level": "local_repo",
                    "policies": [{
                        "name": "lim",
                        "arity": 1,
                        "examples": [
                            { "args": [0], "outcome": "no" },
                            { "args": [1], "outcome": "yes" },
                            { "args": [5], "outcome": "yes" },
                            { "args": [10], "outcome": "yes" },
                            { "args": [11], "outcome": "no" }
                        ]
                    }]
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(!ok.is_error, "{}", ok.content);
        let j: Value = serde_json::from_str(&ok.content).unwrap();
        assert!(j["wasm_hex"].as_str().unwrap().starts_with("0061736d"));
        assert_eq!(j["exports"][0]["cert"].as_str().unwrap().len(), 64);
    }

    #[tokio::test]
    async fn presolve_and_discover_pipeline_cover_lru_dsu_and_toposort() {
        let suite = AessenceToolSuite::new(None);
        let c = ctx();

        let lru = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "discover_pipeline",
                    "kind": "adt",
                    "struct_name": "LruCache",
                    "examples": [{
                        "init_args": [2],
                        "steps": [
                            { "op": "put", "args": [1, 10] },
                            { "op": "put", "args": [2, 20] },
                            { "op": "get", "arg": 1, "out": { "some": 10 } },
                            { "op": "put", "args": [3, 30] },
                            { "op": "get", "arg": 2, "out": null }
                        ]
                    }]
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(lru.content.contains("pub struct LruCache"), "{}", lru.content);

        let dsu = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "discover_pipeline",
                    "kind": "adt",
                    "struct_name": "DisjointSet",
                    "examples": [{
                        "init_args": [4],
                        "steps": [
                            { "op": "union", "args": [0, 1], "out": true },
                            { "op": "connected", "args": [0, 1], "out": true },
                            { "op": "components", "out": 3 }
                        ]
                    }]
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(dsu.content.contains("pub struct DisjointSet"), "{}", dsu.content);

        let topo = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "discover_pipeline",
                    "kind": "graph",
                    "subkind": "topo_sort",
                    "fn_name": "toposort",
                    "examples": [
                        { "n": 4, "edges": [[0, 1], [0, 2], [1, 3], [2, 3]], "output": [0, 1, 2, 3] },
                        { "n": 2, "edges": [[0, 1], [1, 0]], "output": null }
                    ]
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(topo.content.contains("\"exact\":true") && topo.content.contains("BinaryHeap"), "{}", topo.content);

        let prompt_adt = r#"
#[test]
fn t_lru() {
    let mut c = LruCache::new(2);
    c.put(1, 10);
    c.put(2, 20);
    assert_eq!(c.get(1), Some(10));
    c.put(3, 30);
    assert_eq!(c.get(2), None);
}
"#;
        let pre_adt = try_presolve_turn_text(prompt_adt).expect("should presolve LruCache");
        assert_eq!(pre_adt.mode, "discover_adt");

        let prompt_topo = r#"
#[test]
fn t_topo() {
    assert_eq!(toposort(4, &[(0, 1), (0, 2), (1, 3), (2, 3)]), Some(vec![0, 1, 2, 3]));
    assert_eq!(toposort(2, &[(0, 1), (1, 0)]), None);
}
"#;
        let pre_topo = try_presolve_turn_text(prompt_topo).expect("should presolve toposort");
        assert_eq!(pre_topo.mode, "discover_graph");
    }

    #[tokio::test]
    async fn presolve_and_discover_pipeline_cover_lower_bound_kadane_and_gcd() {
        let suite = AessenceToolSuite::new(None);
        let c = ctx();

        let lb = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "discover_pipeline",
                    "kind": "search",
                    "subkind": "lower_bound",
                    "fn_name": "lower_bound",
                    "examples": [
                        { "input": [1, 2, 2, 5, 9], "target": 2, "output": 1 },
                        { "input": [1, 2, 2, 5, 9], "target": 6, "output": 4 },
                        { "input": [1, 2, 2, 5, 9], "target": 0, "output": 0 }
                    ]
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(lb.content.contains("\"exact\":true"), "{}", lb.content);

        let kd = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "discover_pipeline",
                    "kind": "num",
                    "subkind": "kadane",
                    "fn_name": "max_subarray",
                    "examples": [
                        { "input": [-2, 1, -3, 4, -1, 2, 1, -5, 4], "output": 6 },
                        { "input": [-5, -2, -9], "output": -2 }
                    ]
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(kd.content.contains("\"exact\":true"), "{}", kd.content);

        let g = suite
            .execute(
                TOOL_AESSENCE_REASON,
                json!({
                    "mode": "discover_pipeline",
                    "kind": "num",
                    "subkind": "binary",
                    "fn_name": "gcd",
                    "examples": [
                        { "a": 12, "b": 18, "output": 6 },
                        { "a": 7, "b": 5, "output": 1 },
                        { "a": 0, "b": 9, "output": 9 }
                    ]
                }),
                &c,
            )
            .await
            .unwrap();
        assert!(g.content.contains("\"exact\":true"), "{}", g.content);

        let p_gcd = "#[test]\nfn t() {\n    assert_eq!(gcd(12, 18), 6);\n    assert_eq!(gcd(7, 5), 1);\n    assert_eq!(gcd(0, 9), 9);\n}\n";
        let pre = try_presolve_turn_text(p_gcd).expect("should presolve gcd");
        assert_eq!(pre.mode, "discover_num");
    }
}
