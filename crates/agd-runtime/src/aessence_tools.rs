//! Native in-process `aessence_reason` tool (`TOOL_AESSENCE_REASON`) for `agathodaemon`.
//!
//! Lets local models (like `Qwen4-35B-A3B`) offload exact 4-valued logic, Boolean/MDL rule
//! discovery, minimax clarification planning, scope slicing, and declarative policy clash checks
//! directly to Aessence in `< 100 µs` instead of simulating multi-step logic in CoT text.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use aessence::dag::ConceptDag;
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

/// Tool suite exposing Aessence's pure deterministic symbolic engines inside `g0verm3nt`.
#[derive(Clone, Default)]
pub struct AessenceToolSuite {
    analytic_guard: Option<Arc<Mutex<AnalyticGuard>>>,
}

impl AessenceToolSuite {
    pub fn new(analytic_guard: Option<Arc<Mutex<AnalyticGuard>>>) -> Self {
        Self { analytic_guard }
    }

    pub fn tool_def() -> ToolDef {
        ToolDef {
            name: TOOL_AESSENCE_REASON.to_string(),
            description: "Run exact in-process Aessence 4-valued reasoning (<100µs, zero side effects): \
                mode='eval_ssa' (exact 4-valued Belnap/Kleene Flat-SSA evaluation with yes/no/outstanding/distinction), \
                mode='discover' (minimal Boolean ConceptDag + Flat-SSA decompilation from truth-table rows), \
                mode='clarify' (exact minimax cheapest distinguishing question preserving ties), \
                mode='slice' (minimal AnalyticScope slice + ScopeBasis preflight for a file target), \
                mode='check_policy' (evaluate opposite allow_action/deny_action .aesp policy rules and detect Distinction clashes)."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "required": ["mode"],
                "properties": {
                    "mode": {
                        "type": "string",
                        "enum": ["eval_ssa", "discover", "clarify", "slice", "check_policy"]
                    },
                    "ssa": { "type": "string" },
                    "atoms": { "type": "object" },
                    "vars": { "type": "array", "items": { "type": "string" } },
                    "rows": { "type": "array" },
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
                "clarify" => self.run_clarify(&args),
                "slice" => self.run_slice(&args),
                "check_policy" => self.run_check_policy(&args),
                other => Err(format!(
                    "unknown aessence_reason mode '{other}' (expected eval_ssa | discover | clarify | slice | check_policy)"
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
}
