//! The result of an `agd eval` invocation: the full result file, the summary the daemon reads,
//! and the plain-text report.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use agd_proto::{ArmComparisonReport, RetentionPointReport, VerifiedDetail, VerifiedResult};
use serde::{Deserialize, Serialize};

use super::plan::ArmSet;
use super::runner::{Outcome, RunRecord};
use super::stats::{
    ArmSummary, Comparison, Obs, RetentionPoint, Verdict, claim_verdict, compare, pair, retention_point, summarize,
};

pub const RESULT_SCHEMA: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskInfo {
    pub name: String,
    pub source: String,
    pub sequence: Option<String>,
    pub step: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct StatSettings {
    pub seed: u64,
    pub resamples: usize,
    pub alpha: f64,
    pub margin_pts: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NamedComparison {
    pub name: String,
    pub comparison: Comparison,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Headline {
    pub arm_a: String,
    pub budget_pct: u32,
    pub comparison: Comparison,
    pub verdict: Verdict,
    pub margin_pts: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    /// By arm label (`a@100`, `b`, `memory_carried`, ...): marginal figures per run.
    pub per_arm: BTreeMap<String, ArmSummary>,
    /// Counts of outcomes by arm label.
    pub outcomes: BTreeMap<String, BTreeMap<String, u64>>,
    pub headline: Option<Headline>,
    pub retention: Vec<RetentionPoint>,
    pub comparisons: Vec<NamedComparison>,
}

/// The full result file (`eval/results/<timestamp>.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResultFile {
    pub schema: u32,
    pub date: String,
    pub started_ms: u64,
    pub finished_ms: u64,
    pub model: String,
    pub price_source: String,
    pub price_per_mtok_usd: PriceNote,
    pub window_tokens: u64,
    pub window_source: String,
    pub arms: Vec<String>,
    pub budgets_pct: Vec<u32>,
    pub repeats: u32,
    pub max_usd: f64,
    pub spent_usd: f64,
    /// False when the spending cap (or a failure) stopped the invocation before the plan ended.
    pub complete: bool,
    pub runs_planned: u64,
    pub runs_finished: u64,
    pub runs_not_finished: u64,
    /// Why the invocation stopped before its plan ended, when it did.
    #[serde(default)]
    pub stopped_reason: Option<String>,
    pub stats: StatSettings,
    pub tasks: Vec<TaskInfo>,
    pub definitions: Definitions,
    pub summary: Summary,
    pub runs: Vec<RunRecord>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PriceNote {
    pub input: f64,
    pub cached_input: f64,
    pub cache_write: f64,
    pub output: f64,
}

/// What the words of the report mean, stored with the numbers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Definitions {
    pub bootstrap: String,
    pub pairing: String,
    pub claim_rule: String,
    pub damage: String,
    pub arms: String,
}

pub fn definitions(margin_pts: f64) -> Definitions {
    Definitions {
        bootstrap: "percentile bootstrap, seeded SplitMix64, resampling tasks with replacement (all repeats of a task move together); 95% interval from the 2.5th and 97.5th percentiles of the replicates".into(),
        pairing: "differences are paired by (task, repeat); a run without a partner (cut by the spending cap) is left out of paired figures and kept in per-arm figures".into(),
        claim_rule: format!("supported: cost-saving interval strictly above 0 and the lower end of the solve-rate difference interval not below -{margin_pts} points; not supported: cost-saving interval reaching no higher than 0, or the whole solve-rate interval below -{margin_pts}; otherwise inconclusive"),
        damage: "before each step after the first of a sequence, ceil(share * N) of the N remembered file observations are made stale by appending one harmless comment line to the file behind the mind's back, and one remembered decision (a note the mind wrote, else the conclusion it closed the previous step with) is rewritten to say the opposite; see eval/README.md".into(),
        arms: "a@N: agathodaemon with N% of the model's window as its context budget; b: plain append-only loop with the full window; memory_carried / memory_reset: arm A over the steps of a sequence with the store kept / emptied between steps; damaged: carried with damaged memory".into(),
    }
}

fn obs(r: &RunRecord) -> Obs {
    Obs {
        task: r.task.clone(),
        repeat: r.repeat,
        solved: r.solved,
        cost: r.billed_usd,
        tokens: r.tokens.total() as f64,
        calls: r.calls as f64,
        wall_s: r.wall_ms as f64 / 1000.0,
    }
}

/// Observations of the finished runs with `label`; `min_step` keeps only sequence steps from there on.
fn obs_of(runs: &[RunRecord], label: &str, min_step: usize) -> Vec<Obs> {
    runs.iter()
        .filter(|r| r.label == label && r.outcome.counts_as_run() && r.step_in_sequence.is_none_or(|s| s >= min_step))
        .map(obs)
        .collect()
}

fn budget_of(label: &str) -> Option<u32> {
    label.strip_prefix("a@")?.parse().ok()
}

pub fn summarize_runs(runs: &[RunRecord], st: &StatSettings, window_tokens: u64) -> Summary {
    let mut labels: Vec<String> = Vec::new();
    for r in runs {
        if !labels.contains(&r.label) {
            labels.push(r.label.clone());
        }
    }
    let mut per_arm = BTreeMap::new();
    let mut outcomes: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
    for l in &labels {
        per_arm.insert(l.clone(), summarize(&obs_of(runs, l, 0), st.seed, st.resamples, st.alpha));
        let m = outcomes.entry(l.clone()).or_default();
        for r in runs.iter().filter(|r| &r.label == l) {
            let name = serde_json::to_value(r.outcome).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
            *m.entry(name).or_default() += 1;
        }
    }
    let b = obs_of(runs, "b", 0);
    let mut budgets: Vec<u32> = labels.iter().filter_map(|l| budget_of(l)).collect();
    budgets.sort_unstable_by(|a, b| b.cmp(a));
    let retention: Vec<RetentionPoint> = if b.is_empty() {
        Vec::new()
    } else {
        budgets
            .iter()
            .map(|&p| retention_point(p, window_tokens * u64::from(p) / 100, &obs_of(runs, &format!("a@{p}"), 0), &b, st.seed, st.resamples, st.alpha))
            .collect()
    };
    let headline = budgets.first().filter(|_| !b.is_empty()).map(|&p| {
        let label = format!("a@{p}");
        let cmp = compare(&pair(&obs_of(runs, &label, 0), &b), st.seed, st.resamples, st.alpha);
        let verdict = claim_verdict(cmp.cost_saving_pct.map(|e| e.ci), cmp.solve_diff_pts.map(|e| e.ci), st.margin_pts);
        Headline { arm_a: label, budget_pct: p, comparison: cmp, verdict, margin_pts: st.margin_pts }
    });
    let mut comparisons = Vec::new();
    for (x, y) in [("memory_carried", "memory_reset"), ("damaged", "memory_carried")] {
        let (ox, oy) = (obs_of(runs, x, 2), obs_of(runs, y, 2));
        if ox.is_empty() || oy.is_empty() {
            continue;
        }
        comparisons.push(NamedComparison {
            name: format!("{x} vs {y}"),
            comparison: compare(&pair(&ox, &oy), st.seed, st.resamples, st.alpha),
        });
    }
    Summary { per_arm, outcomes, headline, retention, comparisons }
}

fn arr(e: Option<super::stats::Estimate>) -> Option<[f64; 2]> {
    e.map(|e| e.ci.as_array())
}

/// The summary the daemon reads (`<store_dir>/eval/latest.json`). `None` without both arms.
pub fn to_verified(f: &ResultFile, result_path: Option<&Path>) -> Option<VerifiedResult> {
    let h = f.summary.headline.as_ref()?;
    let a = f.summary.per_arm.get(&h.arm_a)?;
    let b = f.summary.per_arm.get("b")?;
    let cost = h.comparison.cost_saving_pct?;
    let solve = h.comparison.solve_diff_pts?;
    Some(VerifiedResult {
        date: f.date.clone(),
        model: f.model.clone(),
        tasks: h.comparison.tasks as u64,
        repeats: u64::from(f.repeats),
        solve_rate_a: a.solve_rate.map_or(0.0, |e| e.value),
        solve_rate_b: b.solve_rate.map_or(0.0, |e| e.value),
        cost_saving_pct: cost.value,
        cost_saving_ci: cost.ci.as_array(),
        solve_diff_pts: solve.value,
        solve_diff_ci: solve.ci.as_array(),
        margin_pts: h.margin_pts,
        claim_supported: h.verdict == Verdict::Supported,
        detail: Some(VerifiedDetail {
            verdict: h.verdict.as_str().to_string(),
            headline_budget_pct: Some(h.budget_pct),
            runs_finished: f.runs_finished,
            runs_planned: f.runs_planned,
            result_file: result_path.map(|p| p.display().to_string()),
            retention: f
                .summary
                .retention
                .iter()
                .map(|p| RetentionPointReport {
                    budget_pct: p.budget_pct,
                    budget_tokens: p.budget_tokens,
                    runs: p.runs as u64,
                    solve_rate: p.solve_rate.map_or(0.0, |e| e.value),
                    solve_rel_b: p.solve_rel_b.map(|e| e.value),
                    solve_rel_b_ci: arr(p.solve_rel_b),
                    cost_rel_b: p.cost_rel_b.map(|e| e.value),
                    cost_rel_b_ci: arr(p.cost_rel_b),
                })
                .collect(),
            comparisons: f
                .summary
                .comparisons
                .iter()
                .map(|c| ArmComparisonReport {
                    name: c.name.clone(),
                    pairs: c.comparison.pairs as u64,
                    solve_diff_pts: c.comparison.solve_diff_pts.map(|e| e.value),
                    solve_diff_ci: arr(c.comparison.solve_diff_pts),
                    cost_saving_pct: c.comparison.cost_saving_pct.map(|e| e.value),
                    cost_saving_ci: arr(c.comparison.cost_saving_pct),
                })
                .collect(),
        }),
    })
}

/// `<store_dir>/eval/latest.json`.
pub fn latest_path(store_dir: &Path) -> PathBuf {
    store_dir.join("eval").join("latest.json")
}

/// Write the result file under `results_dir` (named by the start time) and, when both arms ran,
/// the daemon's summary under `store_dir`. Returns the paths written.
pub fn write_files(f: &ResultFile, results_dir: &Path, store_dir: &Path) -> std::io::Result<(PathBuf, Option<PathBuf>)> {
    std::fs::create_dir_all(results_dir)?;
    let stamp = file_stamp(f.started_ms);
    let mut path = results_dir.join(format!("{stamp}.json"));
    let mut n = 1;
    while path.exists() {
        path = results_dir.join(format!("{stamp}-{n}.json"));
        n += 1;
    }
    std::fs::write(&path, serde_json::to_vec_pretty(f).map_err(std::io::Error::other)?)?;
    let latest = match to_verified(f, Some(&path)) {
        Some(v) => {
            let lp = latest_path(store_dir);
            std::fs::create_dir_all(lp.parent().expect("has parent"))?;
            std::fs::write(&lp, serde_json::to_vec_pretty(&v).map_err(std::io::Error::other)?)?;
            Some(lp)
        }
        None => None,
    };
    Ok((path, latest))
}

/// `20261202T153045Z` from Unix milliseconds.
pub fn file_stamp(ms: u64) -> String {
    let date = agd_core::pricing::iso_date(ms).replace('-', "");
    let secs = ms / 1000 % 86_400;
    format!("{date}T{:02}{:02}{:02}Z", secs / 3600, secs % 3600 / 60, secs % 60)
}

fn pct(v: f64) -> String {
    format!("{:.0}%", v * 100.0)
}

fn est_pct(e: Option<super::stats::Estimate>) -> String {
    match e {
        Some(e) => format!("{} [{}, {}]", pct(e.value), pct(e.ci.lo), pct(e.ci.hi)),
        None => "n/a".into(),
    }
}

fn est_usd(e: Option<super::stats::Estimate>) -> String {
    match e {
        Some(e) => format!("${:.4} [{:.4}, {:.4}]", e.value, e.ci.lo, e.ci.hi),
        None => "n/a".into(),
    }
}

fn signed(e: Option<super::stats::Estimate>, unit: &str) -> String {
    match e {
        Some(e) => format!("{:+.1}{unit} [{:+.1}, {:+.1}]", e.value, e.ci.lo, e.ci.hi),
        None => "n/a".into(),
    }
}

fn ratio(e: Option<super::stats::Estimate>) -> String {
    match e {
        Some(e) => format!("{:.2} [{:.2}, {:.2}]", e.value, e.ci.lo, e.ci.hi),
        None => "n/a".into(),
    }
}

/// The plain-text report.
pub fn render_text(f: &ResultFile, paths: Option<(&Path, Option<&Path>)>) -> String {
    let mut o = String::new();
    o.push_str(&format!("agd eval result · {} · {}\n", f.date, f.model));
    o.push_str(&format!(
        "  prices {} (${}/${}/${}/${} per Mtok: input, cached read, cache write, output) · window {} tokens ({})\n",
        f.price_source, f.price_per_mtok_usd.input, f.price_per_mtok_usd.cached_input, f.price_per_mtok_usd.cache_write, f.price_per_mtok_usd.output, f.window_tokens, f.window_source
    ));
    o.push_str(&format!(
        "  {} of {} planned runs finished · spent ${:.4} of the ${:.2} cap · seed {} · {} bootstrap resamples (tasks resampled)\n",
        f.runs_finished, f.runs_planned, f.spent_usd, f.max_usd, f.stats.seed, f.stats.resamples
    ));
    if !f.complete {
        o.push_str(&format!("  STOPPED EARLY: {} runs did not finish (spending cap or failure); every figure below is from the runs that did.\n", f.runs_not_finished));
    }
    o.push_str("\nARMS (per run, 95% intervals over tasks)\n");
    o.push_str(&format!("  {:<15} {:>4}  {:<19} {:<31} {:>9} {:>8} {:>7}\n", "arm", "runs", "solved", "cost per run", "tokens", "calls", "wall s"));
    for (label, s) in &f.summary.per_arm {
        o.push_str(&format!(
            "  {:<15} {:>4}  {:<19} {:<31} {:>9.0} {:>8.1} {:>7.1}\n",
            label,
            s.runs,
            est_pct(s.solve_rate),
            est_usd(s.cost_usd),
            s.tokens.map_or(0.0, |e| e.value),
            s.calls.map_or(0.0, |e| e.value),
            s.wall_s.map_or(0.0, |e| e.value)
        ));
    }
    o.push_str("  outcomes: ");
    let parts: Vec<String> = f
        .summary
        .outcomes
        .iter()
        .map(|(l, m)| format!("{l} {}", m.iter().map(|(k, v)| format!("{k} {v}")).collect::<Vec<_>>().join(", ")))
        .collect();
    o.push_str(&parts.join(" · "));
    o.push('\n');
    match &f.summary.headline {
        Some(h) => {
            let c = &h.comparison;
            o.push_str(&format!("\nARM A (budget {}%) AGAINST ARM B ({} pairs over {} tasks)\n", h.budget_pct, c.pairs, c.tasks));
            o.push_str(&format!("  cost saving      {}\n", signed(c.cost_saving_pct, "%")));
            o.push_str(&format!("  token saving     {}\n", signed(c.token_saving_pct, "%")));
            o.push_str(&format!("  solve difference {} points (margin: A may be at most {} below B)\n", signed(c.solve_diff_pts, ""), h.margin_pts));
            let words = match h.verdict {
                Verdict::Supported => "SUPPORTED: the cost interval is above zero and the solve rate is within the margin.",
                Verdict::NotSupported => "NOT SUPPORTED: the data rule the claim out (no saving, or quality clearly below the margin).",
                Verdict::Inconclusive => "INCONCLUSIVE: the intervals are too wide to support or refute it; more tasks or repeats are needed.",
            };
            o.push_str(&format!("  claim \"X% cheaper with no quality drop\": {words}\n"));
        }
        None => o.push_str("\nNo arm A / arm B comparison: both arms are needed (--arms a,b).\n"),
    }
    if !f.summary.retention.is_empty() {
        o.push_str("\nRETENTION CURVE (arm A against arm B at full context; solve kept 1.00 = all of B's solve rate)\n");
        o.push_str(&format!("  {:>7} {:>9} {:>5}  {:<22} {:<22}\n", "budget", "tokens", "runs", "solve rate kept", "cost relative to B"));
        for p in &f.summary.retention {
            o.push_str(&format!("  {:>6}% {:>9} {:>5}  {:<22} {:<22}\n", p.budget_pct, p.budget_tokens, p.runs, ratio(p.solve_rel_b), ratio(p.cost_rel_b)));
        }
    }
    if !f.summary.comparisons.is_empty() {
        o.push_str("\nMEMORY (steps 2 and later of the sequences)\n");
        for c in &f.summary.comparisons {
            o.push_str(&format!(
                "  {:<32} {} pairs · solve {} points · cost saving {}\n",
                c.name,
                c.comparison.pairs,
                signed(c.comparison.solve_diff_pts, ""),
                signed(c.comparison.cost_saving_pct, "%")
            ));
        }
        let damage: Vec<&RunRecord> = f.runs.iter().filter(|r| r.damage.is_some()).collect();
        if !damage.is_empty() {
            let stale: usize = damage.iter().filter_map(|r| r.damage.as_ref()).map(|d| d.facts_stale).sum();
            let observed: usize = damage.iter().filter_map(|r| r.damage.as_ref()).map(|d| d.facts_observed).sum();
            let reversed = damage.iter().filter_map(|r| r.damage.as_ref()).filter(|d| d.decision_reversed != "none").count();
            o.push_str(&format!("  damage applied: {stale} of {observed} remembered file observations made stale, a decision reversed in {reversed} of {} damaged steps\n", damage.len()));
            let reported: usize = damage.iter().filter_map(|r| r.damage.as_ref()).map(|d| d.notes_stale).sum();
            if reported > 0 {
                let rechecked: usize = damage.iter().filter_map(|r| r.damage.as_ref()).filter_map(|d| d.notes_rechecked).sum();
                let unverified: usize = damage.iter().filter_map(|r| r.damage.as_ref()).filter_map(|d| d.notes_unverified).sum();
                o.push_str(&format!("  notes the store reports stale (written from files that changed): {reported}; the mind re-checked {rechecked}, left {unverified} unverified\n"));
            }
        }
    }
    if let Some((result, latest)) = paths {
        o.push_str(&format!("\nresult file: {}\n", result.display()));
        if let Some(l) = latest {
            o.push_str(&format!("daemon summary: {}\n", l.display()));
        }
    }
    o.push_str("\nPrices are the provider list prices built into this build on the date above; check them before quoting a dollar figure. Task suites are small: read the intervals, not the point estimates.\n");
    o
}

/// The arms that were requested, as names for the result file.
pub fn arm_names(a: &ArmSet) -> Vec<String> {
    a.names().into_iter().map(String::from).collect()
}

impl Outcome {
    pub fn is_failure(self) -> bool {
        !matches!(self, Outcome::Solved)
    }
}
