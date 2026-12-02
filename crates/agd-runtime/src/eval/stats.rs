//! Statistics of `agd eval`: seeded percentile bootstrap, paired differences, the retention
//! curve and the claim rule of AGATHO-METRICS.md section 6.
//!
//! # Method (as coded)
//!
//! * The resampling unit is the **task**, not the run: all repeats of a task move together.
//!   Repeats of one task are correlated, and treating them as independent would make every
//!   interval too narrow. With few tasks the intervals are wide; that is the honest answer.
//! * One bootstrap replicate draws as many tasks as there are, with replacement, and computes
//!   the statistic over the pooled runs of the drawn tasks.
//! * Intervals use the **percentile method**: the `alpha/2` and `1 - alpha/2` quantiles
//!   (default `alpha = 0.05`, so 95%) of [`DEFAULT_RESAMPLES`] replicates, taken as the sorted
//!   replicate at index `floor(q * n)` clamped into range. No bias correction.
//! * The generator is SplitMix64 from an explicit seed, so a result file can be reproduced from
//!   its own inputs: same runs, same seed, same intervals.
//! * Differences between arms are **paired** by `(task, repeat)`: a pair exists only when both
//!   arms have a finished run for it (a run cut short by the spending cap leaves its partner
//!   unpaired and out of every paired figure; it still counts in the per-arm marginals).
//! * Cost saving is `1 - sum(cost x) / sum(cost y)` over the pooled pairs of a replicate (a
//!   ratio of means, so a few expensive runs weigh what they cost). Solve-rate difference is
//!   `mean(solved x) - mean(solved y)` in percentage points.
//!
//! # The claim rule
//!
//! `X% cheaper with no quality drop` is [`Verdict::Supported`] only when **both** hold:
//! the cost-saving interval lies strictly above zero, and the lower end of the solve-rate
//! difference interval is not below `-margin` (arm A is, with 95% confidence, no more than
//! `margin` points below arm B; being better never hurts the claim). It is
//! [`Verdict::NotSupported`] when the data rule it out: the cost-saving interval reaches no
//! higher than zero, or the whole solve-rate interval lies below `-margin`. Everything else is
//! [`Verdict::Inconclusive`]: the intervals are too wide to say.

use serde::{Deserialize, Serialize};

pub const DEFAULT_RESAMPLES: usize = 10_000;
pub const DEFAULT_ALPHA: f64 = 0.05;
pub const DEFAULT_SEED: u64 = 20_261_202;

/// SplitMix64.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    /// Uniform in `0..n` (`n > 0`).
    pub fn below(&mut self, n: usize) -> usize {
        // Modulo bias is below 2^-40 for the sizes used here.
        (self.next_u64() % n as u64) as usize
    }
}

/// A confidence interval.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Interval {
    pub lo: f64,
    pub hi: f64,
}

impl Interval {
    pub fn as_array(self) -> [f64; 2] {
        [self.lo, self.hi]
    }
    pub fn excludes_zero(self) -> bool {
        self.lo > 0.0 || self.hi < 0.0
    }
}

/// An estimate with its interval.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Estimate {
    pub value: f64,
    pub ci: Interval,
}

/// One run reduced to what the statistics need.
#[derive(Debug, Clone, PartialEq)]
pub struct Obs {
    pub task: String,
    pub repeat: u32,
    pub solved: bool,
    pub cost: f64,
    pub tokens: f64,
    pub calls: f64,
    pub wall_s: f64,
}

/// Group `items` by `key` (first-seen order of keys).
fn group_by<'a, T>(items: &'a [T], key: impl Fn(&T) -> &str) -> Vec<Vec<&'a T>> {
    let mut keys: Vec<&str> = Vec::new();
    let mut groups: Vec<Vec<&T>> = Vec::new();
    for it in items {
        let k = key(it);
        match keys.iter().position(|x| *x == k) {
            Some(i) => groups[i].push(it),
            None => {
                keys.push(k);
                groups.push(vec![it]);
            }
        }
    }
    groups
}

/// Percentile interval of `reps` (sorted in place).
pub fn percentile_interval(reps: &mut Vec<f64>, alpha: f64) -> Option<Interval> {
    reps.retain(|v| v.is_finite());
    if reps.is_empty() {
        return None;
    }
    reps.sort_by(|a, b| a.partial_cmp(b).expect("finite"));
    let n = reps.len();
    let at = |q: f64| reps[((q * n as f64).floor() as usize).min(n - 1)];
    Some(Interval { lo: at(alpha / 2.0), hi: at(1.0 - alpha / 2.0) })
}

/// Bootstrap `stat` over groups (one group per task): `stat` receives the pooled items of the
/// drawn groups. Returns the estimate on the real data and the percentile interval.
pub fn bootstrap<T>(
    groups: &[Vec<&T>],
    stat: impl Fn(&[&T]) -> Option<f64>,
    seed: u64,
    resamples: usize,
    alpha: f64,
) -> Option<Estimate> {
    if groups.is_empty() {
        return None;
    }
    let all: Vec<&T> = groups.iter().flatten().copied().collect();
    let value = stat(&all)?;
    let mut rng = Rng::new(seed);
    let mut reps = Vec::with_capacity(resamples);
    let mut pool: Vec<&T> = Vec::new();
    for _ in 0..resamples {
        pool.clear();
        for _ in 0..groups.len() {
            pool.extend(groups[rng.below(groups.len())].iter().copied());
        }
        if let Some(v) = stat(&pool) {
            reps.push(v);
        }
    }
    let ci = percentile_interval(&mut reps, alpha)?;
    Some(Estimate { value, ci })
}

fn mean(items: &[&Obs], f: impl Fn(&Obs) -> f64) -> Option<f64> {
    (!items.is_empty()).then(|| items.iter().map(|o| f(o)).sum::<f64>() / items.len() as f64)
}

/// Marginal figures of one arm, each with its interval.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArmSummary {
    pub runs: usize,
    pub tasks: usize,
    pub solve_rate: Option<Estimate>,
    pub cost_usd: Option<Estimate>,
    pub tokens: Option<Estimate>,
    pub calls: Option<Estimate>,
    pub wall_s: Option<Estimate>,
}

/// Per-arm summary: means per run, resampling tasks. Each metric gets its own derived seed so
/// adding a metric never changes the others.
pub fn summarize(obs: &[Obs], seed: u64, resamples: usize, alpha: f64) -> ArmSummary {
    let groups = group_by(obs, |o| &o.task);
    let est = |salt: u64, f: fn(&Obs) -> f64| {
        bootstrap(&groups, |items| mean(items, f), seed ^ salt, resamples, alpha)
    };
    ArmSummary {
        runs: obs.len(),
        tasks: groups.len(),
        solve_rate: est(1, |o| f64::from(u8::from(o.solved))),
        cost_usd: est(2, |o| o.cost),
        tokens: est(3, |o| o.tokens),
        calls: est(4, |o| o.calls),
        wall_s: est(5, |o| o.wall_s),
    }
}

/// A pair of runs of two arms on the same `(task, repeat)`.
#[derive(Debug, Clone, PartialEq)]
pub struct Pair {
    pub task: String,
    pub repeat: u32,
    pub x: Obs,
    pub y: Obs,
}

/// Pair the runs of two arms by `(task, repeat)`.
pub fn pair(x: &[Obs], y: &[Obs]) -> Vec<Pair> {
    let mut out = Vec::new();
    for a in x {
        if let Some(b) = y.iter().find(|b| b.task == a.task && b.repeat == a.repeat) {
            out.push(Pair { task: a.task.clone(), repeat: a.repeat, x: a.clone(), y: b.clone() });
        }
    }
    out
}

/// Difference between two arms over their pairs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Comparison {
    pub pairs: usize,
    pub tasks: usize,
    /// `100 * (solve rate x - solve rate y)`, percentage points.
    pub solve_diff_pts: Option<Estimate>,
    /// `100 * (1 - cost x / cost y)`: how much cheaper x is than y.
    pub cost_saving_pct: Option<Estimate>,
    /// `100 * (1 - tokens x / tokens y)`.
    pub token_saving_pct: Option<Estimate>,
    /// Solve rate of x divided by that of y (`None` when y never solved).
    pub solve_ratio: Option<Estimate>,
    /// Cost of x divided by that of y.
    pub cost_ratio: Option<Estimate>,
}

pub fn compare(pairs: &[Pair], seed: u64, resamples: usize, alpha: f64) -> Comparison {
    let groups = group_by(pairs, |p| &p.task);
    let sum = |items: &[&Pair], f: &dyn Fn(&Obs) -> f64, side_x: bool| -> f64 {
        items.iter().map(|p| f(if side_x { &p.x } else { &p.y })).sum()
    };
    let solved = |o: &Obs| f64::from(u8::from(o.solved));
    let cost = |o: &Obs| o.cost;
    let tokens = |o: &Obs| o.tokens;
    let ratio = |items: &[&Pair], f: &dyn Fn(&Obs) -> f64| -> Option<f64> {
        let (a, b) = (sum(items, f, true), sum(items, f, false));
        (b > 0.0).then(|| a / b)
    };
    let est = |salt: u64, stat: &dyn Fn(&[&Pair]) -> Option<f64>| {
        bootstrap(&groups, stat, seed ^ salt, resamples, alpha)
    };
    Comparison {
        pairs: pairs.len(),
        tasks: groups.len(),
        solve_diff_pts: est(11, &|items| {
            (!items.is_empty())
                .then(|| 100.0 * (sum(items, &solved, true) - sum(items, &solved, false)) / items.len() as f64)
        }),
        cost_saving_pct: est(12, &|items| ratio(items, &cost).map(|r| 100.0 * (1.0 - r))),
        token_saving_pct: est(13, &|items| ratio(items, &tokens).map(|r| 100.0 * (1.0 - r))),
        solve_ratio: est(14, &|items| ratio(items, &solved)),
        cost_ratio: est(15, &|items| ratio(items, &cost)),
    }
}

/// What the data say about "X% cheaper with no quality drop".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Supported,
    NotSupported,
    Inconclusive,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Supported => "supported",
            Verdict::NotSupported => "not_supported",
            Verdict::Inconclusive => "inconclusive",
        }
    }
}

/// The claim rule (see the module docs). `cost_saving` and `solve_diff` are arm A against arm B.
pub fn claim_verdict(cost_saving: Option<Interval>, solve_diff: Option<Interval>, margin_pts: f64) -> Verdict {
    let (Some(cost), Some(solve)) = (cost_saving, solve_diff) else {
        return Verdict::Inconclusive;
    };
    let cost_ok = cost.lo > 0.0;
    let quality_ok = solve.lo >= -margin_pts;
    if cost_ok && quality_ok {
        Verdict::Supported
    } else if cost.hi <= 0.0 || solve.hi < -margin_pts {
        Verdict::NotSupported
    } else {
        Verdict::Inconclusive
    }
}

/// One point of the retention curve: arm A at a context budget, against arm B at full context.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetentionPoint {
    pub budget_pct: u32,
    pub budget_tokens: u64,
    pub runs: usize,
    pub pairs: usize,
    pub solve_rate: Option<Estimate>,
    /// Solve rate of A divided by that of B (1.0 = all of B's quality kept).
    pub solve_rel_b: Option<Estimate>,
    /// Cost of A divided by that of B.
    pub cost_rel_b: Option<Estimate>,
    pub solve_diff_pts: Option<Estimate>,
    pub cost_saving_pct: Option<Estimate>,
}

pub fn retention_point(
    budget_pct: u32,
    budget_tokens: u64,
    a: &[Obs],
    b: &[Obs],
    seed: u64,
    resamples: usize,
    alpha: f64,
) -> RetentionPoint {
    let pairs = pair(a, b);
    let cmp = compare(&pairs, seed ^ u64::from(budget_pct), resamples, alpha);
    let marginal = summarize(a, seed ^ u64::from(budget_pct), resamples, alpha);
    RetentionPoint {
        budget_pct,
        budget_tokens,
        runs: a.len(),
        pairs: pairs.len(),
        solve_rate: marginal.solve_rate,
        solve_rel_b: cmp.solve_ratio,
        cost_rel_b: cmp.cost_ratio,
        solve_diff_pts: cmp.solve_diff_pts,
        cost_saving_pct: cmp.cost_saving_pct,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn o(task: &str, repeat: u32, solved: bool, cost: f64) -> Obs {
        Obs { task: task.into(), repeat, solved, cost, tokens: cost * 1000.0, calls: 5.0, wall_s: 10.0 }
    }

    #[test]
    fn splitmix_is_the_reference_sequence() {
        // First outputs of SplitMix64 seeded with 0 (reference implementation).
        let mut r = Rng::new(0);
        assert_eq!(r.next_u64(), 0xe220_a839_7b1d_cdaf);
        assert_eq!(r.next_u64(), 0x6e78_9e6a_a1b9_65f4);
    }

    #[test]
    fn percentile_interval_of_known_values() {
        let mut v: Vec<f64> = (1..=100).map(f64::from).collect();
        let ci = percentile_interval(&mut v, 0.05).unwrap();
        // floor(0.025 * 100) = 2 -> 3.0 ; floor(0.975 * 100) = 97 -> 98.0
        assert_eq!((ci.lo, ci.hi), (3.0, 98.0));
    }

    #[test]
    fn bootstrap_is_reproducible_with_the_seed_and_differs_with_another() {
        let obs: Vec<Obs> = (0..8).map(|i| o(&format!("t{i}"), 0, i % 2 == 0, 0.1 + f64::from(i) * 0.01)).collect();
        let a = summarize(&obs, 7, 2000, 0.05);
        let b = summarize(&obs, 7, 2000, 0.05);
        assert_eq!(a, b);
        let c = summarize(&obs, 8, 2000, 0.05);
        assert_ne!(a.cost_usd.unwrap().ci, c.cost_usd.unwrap().ci);
        // The point estimate is the plain mean whatever the seed.
        assert!((a.solve_rate.unwrap().value - 0.5).abs() < 1e-12);
        assert!((a.cost_usd.unwrap().value - 0.135).abs() < 1e-12);
    }

    #[test]
    fn a_constant_sample_has_a_degenerate_interval() {
        let obs: Vec<Obs> = (0..5).map(|i| o(&format!("t{i}"), 0, true, 0.2)).collect();
        let s = summarize(&obs, 1, 500, 0.05);
        let r = s.solve_rate.unwrap();
        assert_eq!((r.value, r.ci.lo, r.ci.hi), (1.0, 1.0, 1.0));
    }

    #[test]
    fn pairing_follows_task_and_repeat_and_drops_unmatched_runs() {
        let a = vec![o("x", 0, true, 1.0), o("x", 1, true, 1.0), o("y", 0, true, 1.0)];
        let b = vec![o("x", 0, true, 2.0), o("y", 0, false, 2.0), o("z", 0, true, 2.0)];
        let p = pair(&a, &b);
        assert_eq!(p.len(), 2);
        assert_eq!((p[0].task.as_str(), p[0].repeat), ("x", 0));
        assert_eq!(p[1].task, "y");
    }

    #[test]
    fn comparison_on_known_inputs() {
        // A costs half of B on every pair and solves the same.
        let a: Vec<Obs> = (0..6).map(|i| o(&format!("t{i}"), 0, true, 0.5)).collect();
        let b: Vec<Obs> = (0..6).map(|i| o(&format!("t{i}"), 0, true, 1.0)).collect();
        let c = compare(&pair(&a, &b), 3, 1000, 0.05);
        let cost = c.cost_saving_pct.unwrap();
        assert!((cost.value - 50.0).abs() < 1e-9 && cost.ci.lo > 49.9);
        let solve = c.solve_diff_pts.unwrap();
        assert_eq!((solve.value, solve.ci.lo, solve.ci.hi), (0.0, 0.0, 0.0));
        assert!((c.cost_ratio.unwrap().value - 0.5).abs() < 1e-9);
        assert_eq!(claim_verdict(Some(cost.ci), Some(solve.ci), 3.0), Verdict::Supported);
    }

    #[test]
    fn the_claim_rule_distinguishes_supported_refuted_and_inconclusive() {
        let iv = |lo, hi| Some(Interval { lo, hi });
        // Cheaper for sure, quality within the margin: supported.
        assert_eq!(claim_verdict(iv(40.0, 60.0), iv(-2.0, 4.0), 3.0), Verdict::Supported);
        // Quality interval reaches below the margin: not supported yet, but not ruled out.
        assert_eq!(claim_verdict(iv(40.0, 60.0), iv(-8.0, 1.0), 3.0), Verdict::Inconclusive);
        // Quality clearly worse than the margin: not supported.
        assert_eq!(claim_verdict(iv(40.0, 60.0), iv(-20.0, -5.0), 3.0), Verdict::NotSupported);
        // Cost interval includes zero: inconclusive; entirely at or below zero: not supported.
        assert_eq!(claim_verdict(iv(-5.0, 30.0), iv(-1.0, 1.0), 3.0), Verdict::Inconclusive);
        assert_eq!(claim_verdict(iv(-30.0, 0.0), iv(-1.0, 1.0), 3.0), Verdict::NotSupported);
        // Being better on quality never hurts; the margin edge counts as within.
        assert_eq!(claim_verdict(iv(1.0, 2.0), iv(-3.0, 30.0), 3.0), Verdict::Supported);
        assert_eq!(claim_verdict(None, iv(0.0, 1.0), 3.0), Verdict::Inconclusive);
    }

    #[test]
    fn retention_point_is_relative_to_arm_b() {
        let a: Vec<Obs> = (0..4).map(|i| o(&format!("t{i}"), 0, i < 3, 0.25)).collect();
        let b: Vec<Obs> = (0..4).map(|i| o(&format!("t{i}"), 0, true, 1.0)).collect();
        let p = retention_point(25, 32_000, &a, &b, 9, 500, 0.05);
        assert!((p.solve_rel_b.unwrap().value - 0.75).abs() < 1e-9);
        assert!((p.cost_rel_b.unwrap().value - 0.25).abs() < 1e-9);
        assert_eq!((p.runs, p.pairs), (4, 4));
    }
}
