//! The plan of an `agd eval` invocation (tasks x arms x budgets x repeats) and its cost estimate.
//!
//! # The estimate, and what it assumes
//!
//! It is a deliberately simple model priced from the catalogue prices, printed before anything
//! is spent. For every planned run it assumes the task takes the `calls` its `task.toml` hints
//! (default 8, at most the step limit), that each call adds `tool_tokens_per_call` tokens of tool
//! output plus 150 tokens of the model's own call to the context, that the first call sends
//! `BASE_PROMPT_TOKENS` (tool list, system text and the task prompt) and writes the cache, that
//! every later call reads the previous prompt from the cache and writes only what is new, and
//! that each call produces `OUTPUT_TOKENS_PER_CALL` tokens. Arm A is priced **exactly like arm
//! B** (no saving is assumed for it) except that its context is capped at its budget; arm B's is
//! capped at 80% of the window (it compacts there). Sequence arms add the tokens of the earlier
//! steps to a carried memory. Real runs vary a lot around this; treat it as an order of
//! magnitude, and rely on `--max-usd` for the hard limit.

use agd_core::pricing::ModelPricing;
use serde::{Deserialize, Serialize};

use super::task::{Task, sequences};

/// Tool list, system text and a task prompt, in tokens (measured on the built-in suite).
pub const BASE_PROMPT_TOKENS: u64 = 1_800;
/// Arm M's first call: one tool definition, a six-line system text and the task prompt.
pub const MINIMAL_BASE_PROMPT_TOKENS: u64 = 700;
pub const OUTPUT_TOKENS_PER_CALL: u64 = 220;
pub const CALL_OVERHEAD_TOKENS: u64 = 150;

/// Which arms to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmSet {
    pub a: bool,
    pub b: bool,
    /// Arm M, the minimal arm.
    #[serde(default)]
    pub minimal: bool,
    pub memory: bool,
    pub damaged: bool,
}

impl ArmSet {
    pub fn parse(s: &str) -> Result<Self, String> {
        let mut set = ArmSet { a: false, b: false, minimal: false, memory: false, damaged: false };
        for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            match part {
                "a" => set.a = true,
                "b" => set.b = true,
                "m" => set.minimal = true,
                "memory" => set.memory = true,
                "damaged" => set.damaged = true,
                other => return Err(format!("unknown arm `{other}` (expected a, b, m, memory, damaged)")),
            }
        }
        if !(set.a || set.b || set.minimal || set.memory || set.damaged) {
            return Err("no arm selected".into());
        }
        Ok(set)
    }

    pub fn names(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        for (on, n) in [(self.a, "a"), (self.b, "b"), (self.minimal, "m"), (self.memory, "memory"), (self.damaged, "damaged")] {
            if on {
                v.push(n);
            }
        }
        v
    }
}

/// Parse `100,50,25,12` into percentages (1 to 100, descending order is not required).
pub fn parse_budgets(s: &str) -> Result<Vec<u32>, String> {
    let mut v = Vec::new();
    for p in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let n: u32 = p.parse().map_err(|_| format!("`{p}` is not a percentage"))?;
        if !(1..=100).contains(&n) {
            return Err(format!("budget {n} is outside 1..=100"));
        }
        if !v.contains(&n) {
            v.push(n);
        }
    }
    if v.is_empty() {
        return Err("no budget given".into());
    }
    Ok(v)
}

/// What is run for one unit of the plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Unit {
    /// One task on arm B.
    B { task: String },
    /// One task on arm M (minimal).
    M { task: String },
    /// One task on arm A at a budget.
    A { task: String, budget_pct: u32 },
    /// A whole sequence on arm A in a memory mode (`carried`, `reset` or `damaged`).
    Sequence { group: String, mode: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannedRun {
    pub unit: Unit,
    pub repeat: u32,
    /// Estimated LLM calls, tokens and cost of the unit.
    pub est: Estimate,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Estimate {
    pub calls: u64,
    pub input_tokens: u64,
    pub cached_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
}

impl Estimate {
    pub fn add(&mut self, o: &Estimate) {
        self.calls += o.calls;
        self.input_tokens += o.input_tokens;
        self.cached_read_tokens += o.cached_read_tokens;
        self.cache_write_tokens += o.cache_write_tokens;
        self.output_tokens += o.output_tokens;
        self.cost_usd += o.cost_usd;
    }
    pub fn tokens(&self) -> u64 {
        self.input_tokens + self.cached_read_tokens + self.cache_write_tokens + self.output_tokens
    }
}

/// Estimate one run: `calls` calls, `tool_tokens` per call, context capped at `cap_tokens`,
/// starting with `carried` tokens of memory.
pub fn estimate_run(calls: u32, tool_tokens: u32, cap_tokens: u64, carried: u64, p: &ModelPricing) -> Estimate {
    estimate_run_with_base(calls, tool_tokens, cap_tokens, carried, BASE_PROMPT_TOKENS, p)
}

/// [`estimate_run`] with the first call's size given.
pub fn estimate_run_with_base(calls: u32, tool_tokens: u32, cap_tokens: u64, carried: u64, base: u64, p: &ModelPricing) -> Estimate {
    let mut e = Estimate::default();
    let mut prev: u64 = 0;
    for i in 0..u64::from(calls.max(1)) {
        let ctx = (base + carried + i * (u64::from(tool_tokens) + CALL_OVERHEAD_TOKENS)).min(cap_tokens.max(base));
        let read = prev.min(ctx);
        let fresh = ctx - read;
        if i == 0 {
            e.cache_write_tokens += fresh;
        } else {
            e.cache_write_tokens += fresh;
            e.cached_read_tokens += read;
        }
        e.output_tokens += OUTPUT_TOKENS_PER_CALL;
        e.calls += 1;
        prev = ctx;
    }
    e.cost_usd = (e.input_tokens as f64 * p.input_per_mtok_usd
        + e.cached_read_tokens as f64 * p.cached_input_per_mtok_usd
        + e.cache_write_tokens as f64 * p.cache_write_per_mtok_usd
        + e.output_tokens as f64 * p.output_per_mtok_usd)
        / 1_000_000.0;
    e
}

fn run_estimate(t: &Task, cap: u64, carried: u64, p: &ModelPricing) -> Estimate {
    let calls = t.hints.calls.min(u32::try_from(t.limits.max_steps).unwrap_or(u32::MAX));
    estimate_run(calls, t.hints.tool_tokens_per_call, cap, carried, p)
}

/// Everything about the invocation that decides what runs.
#[derive(Debug, Clone)]
pub struct PlanInput<'a> {
    pub tasks: &'a [Task],
    pub arms: ArmSet,
    pub budgets: &'a [u32],
    pub repeats: u32,
    pub window_tokens: u64,
    pub pricing: ModelPricing,
}

/// The ordered plan: repeat-major, so a run cut short by the cap leaves whole repeats behind.
pub fn build_plan(i: &PlanInput<'_>) -> Vec<PlannedRun> {
    let mut out = Vec::new();
    let headline = i.budgets.iter().copied().max().unwrap_or(100);
    let full_cap = i.window_tokens * 80 / 100;
    let seqs = sequences(i.tasks);
    for repeat in 0..i.repeats {
        for t in i.tasks {
            if i.arms.b {
                out.push(PlannedRun { unit: Unit::B { task: t.name.clone() }, repeat, est: run_estimate(t, full_cap, 0, &i.pricing) });
            }
            if i.arms.minimal {
                let calls = t.hints.calls.min(u32::try_from(t.limits.max_steps).unwrap_or(u32::MAX));
                let est = estimate_run_with_base(calls, t.hints.tool_tokens_per_call, i.window_tokens, 0, MINIMAL_BASE_PROMPT_TOKENS, &i.pricing);
                out.push(PlannedRun { unit: Unit::M { task: t.name.clone() }, repeat, est });
            }
            if i.arms.a {
                for &b in i.budgets {
                    let cap = i.window_tokens * u64::from(b) / 100;
                    out.push(PlannedRun { unit: Unit::A { task: t.name.clone(), budget_pct: b }, repeat, est: run_estimate(t, cap, 0, &i.pricing) });
                }
            }
        }
        for (group, steps) in &seqs {
            if steps.len() < 2 {
                continue;
            }
            let cap = i.window_tokens * u64::from(headline) / 100;
            for (on, mode) in [(i.arms.memory, "carried"), (i.arms.memory, "reset"), (i.arms.damaged, "damaged")] {
                if !on {
                    continue;
                }
                let mut est = Estimate::default();
                let mut carried = 0u64;
                for t in steps {
                    let c = if mode == "reset" { 0 } else { carried };
                    est.add(&run_estimate(t, cap, c, &i.pricing));
                    carried += u64::from(t.hints.calls) * (u64::from(t.hints.tool_tokens_per_call) + CALL_OVERHEAD_TOKENS);
                }
                out.push(PlannedRun { unit: Unit::Sequence { group: group.clone(), mode: mode.into() }, repeat, est });
            }
        }
    }
    out
}

pub fn total(plan: &[PlannedRun]) -> Estimate {
    let mut t = Estimate::default();
    for p in plan {
        t.add(&p.est);
    }
    t
}

impl Unit {
    pub fn label(&self) -> String {
        match self {
            Unit::B { .. } => "b".into(),
            Unit::M { .. } => "m".into(),
            Unit::A { budget_pct, .. } => format!("a@{budget_pct}"),
            Unit::Sequence { mode, .. } => match mode.as_str() {
                "carried" => "memory_carried".into(),
                "reset" => "memory_reset".into(),
                other => other.into(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arms_and_budgets_parse_and_reject_nonsense() {
        let a = ArmSet::parse("a,b,memory").unwrap();
        assert!(a.a && a.b && a.memory && !a.damaged);
        let m = ArmSet::parse("a,b,m").unwrap();
        assert!(m.a && m.b && m.minimal && !m.memory && !ArmSet::parse("a,b").unwrap().minimal);
        assert_eq!(m.names(), ["a", "b", "m"]);
        assert!(ArmSet::parse("a,x").is_err() && ArmSet::parse("").is_err());
        assert_eq!(parse_budgets("100, 50,25,50").unwrap(), vec![100, 50, 25]);
        assert!(parse_budgets("0").is_err() && parse_budgets("101").is_err() && parse_budgets("x").is_err());
    }

    #[test]
    fn the_estimate_grows_with_calls_and_is_capped_by_the_budget() {
        let p = ModelPricing { input_per_mtok_usd: 1.0, cached_input_per_mtok_usd: 0.1, cache_write_per_mtok_usd: 1.0, output_per_mtok_usd: 5.0 };
        let small = estimate_run(4, 500, 1_000_000, 0, &p);
        let big = estimate_run(12, 500, 1_000_000, 0, &p);
        assert!(big.cost_usd > small.cost_usd && big.calls == 12);
        let capped = estimate_run(12, 500, 3_000, 0, &p);
        assert!(capped.cost_usd < big.cost_usd);
        assert_eq!(small.output_tokens, 4 * OUTPUT_TOKENS_PER_CALL);
    }
}
