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
    #[serde(default = "default_class")]
    pub class: String,
}

fn default_class() -> String {
    super::task::DEFAULT_CLASS.to_string()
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
    /// The headline comparison again per task class (empty without a headline).
    #[serde(default)]
    pub by_class: Vec<ClassComparison>,
    /// Arm A against arm M, computed like `headline` (absent without arm M).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headline_m: Option<Headline>,
    /// The A-vs-M comparison per task class.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by_class_m: Vec<ClassComparison>,
}

/// Fewest tasks a class needs for its interval to be shown.
pub const MIN_CLASS_TASKS_FOR_CI: usize = 3;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClassComparison {
    pub class: String,
    pub comparison: Comparison,
    /// False when the class has fewer than [`MIN_CLASS_TASKS_FOR_CI`] tasks: read the point
    /// estimates only.
    pub ci_shown: bool,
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
    /// Sampling temperature both arms used (`None`: the provider's default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    /// Arm A: tool-output shaping switched off (`--a-disable`); empty: none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub a_disabled: Vec<String>,
    /// Arm A: how tool results were shortened (absent in older files).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub a_elision: Option<agd_core::elision::ElisionMode>,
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
        arms: "a@N: agathodaemon with N% of the model's window as its context budget; b: plain append-only loop with the full window; m: that loop with one shell tool, a six-line system text and no compaction; memory_carried / memory_reset: arm A over the steps of a sequence with the store kept / emptied between steps; damaged: carried with damaged memory".into(),
    }
}

fn obs(r: &RunRecord) -> Obs {
    Obs {
        task: r.task.clone(),
        repeat: r.repeat,
        solved: r.solved,
        cost: r.billed_usd,
        tokens: r.token_total() as f64,
        calls: r.calls as f64,
        wall_s: r.wall_ms as f64 / 1000.0,
    }
}

/// Observations of the finished runs with `label`; `min_step` keeps only sequence steps from there on.
fn obs_of(runs: &[RunRecord], label: &str, min_step: usize) -> Vec<Obs> {
    obs_of_class(runs, label, min_step, None)
}

fn obs_of_class(runs: &[RunRecord], label: &str, min_step: usize, class: Option<&str>) -> Vec<Obs> {
    runs.iter()
        .filter(|r| r.label == label && r.outcome.counts_as_run() && r.step_in_sequence.is_none_or(|s| s >= min_step) && class.is_none_or(|c| r.class == c))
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
    let m = obs_of(runs, "m", 0);
    let headline_m = budgets.first().filter(|_| !m.is_empty()).map(|&p| {
        let label = format!("a@{p}");
        let cmp = compare(&pair(&obs_of(runs, &label, 0), &m), st.seed, st.resamples, st.alpha);
        let verdict = claim_verdict(cmp.cost_saving_pct.map(|e| e.ci), cmp.solve_diff_pts.map(|e| e.ci), st.margin_pts);
        Headline { arm_a: label, budget_pct: p, comparison: cmp, verdict, margin_pts: st.margin_pts }
    });
    let by_class_against = |h: &Option<Headline>, other: &str| {
        let mut by_class = Vec::new();
        if let Some(h) = h {
            let mut classes: Vec<&str> = runs.iter().map(|r| r.class.as_str()).collect();
            classes.sort_unstable();
            classes.dedup();
            for c in classes {
                let pairs = pair(&obs_of_class(runs, &h.arm_a, 0, Some(c)), &obs_of_class(runs, other, 0, Some(c)));
                if pairs.is_empty() {
                    continue;
                }
                let comparison = compare(&pairs, st.seed, st.resamples, st.alpha);
                by_class.push(ClassComparison { class: c.to_string(), ci_shown: comparison.tasks >= MIN_CLASS_TASKS_FOR_CI, comparison });
            }
        }
        by_class
    };
    let by_class = by_class_against(&headline, "b");
    let by_class_m = by_class_against(&headline_m, "m");
    Summary { per_arm, outcomes, headline, retention, comparisons, by_class, headline_m, by_class_m }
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

/// Per arm label: where the tokens and the cache went (compact; the per-run and per-call
/// figures are in the result file).
pub(super) fn render_diagnostics(runs: &[RunRecord]) -> String {
    let mut labels: Vec<&str> = Vec::new();
    for r in runs.iter().filter(|r| r.outcome.counts_as_run()) {
        if !labels.contains(&r.label.as_str()) {
            labels.push(&r.label);
        }
    }
    let mut o = String::new();
    for l in labels {
        let rs: Vec<&RunRecord> = runs.iter().filter(|r| r.label == l && r.outcome.counts_as_run()).collect();
        let (cached, input): (u64, u64) = rs.iter().fold((0, 0), |a, r| (a.0 + r.tokens.cached_read, a.1 + r.tokens.input));
        let hit = if cached + input > 0 { format!("{:.0}%", 100.0 * cached as f64 / (cached + input) as f64) } else { "n/a".into() };
        let calls: u64 = rs.iter().map(|r| r.calls).sum();
        let mut line = format!("  {l:<15} {} runs · {calls} calls · cache hit {hit} (cached read / (cached read + input))", rs.len());
        let mut triggers: BTreeMap<&str, u64> = BTreeMap::new();
        for r in &rs {
            for (t, n) in &r.rebases_by_trigger {
                *triggers.entry(t).or_default() += n;
            }
        }
        let rebases: u64 = rs.iter().map(|r| r.rebases).sum();
        if rebases > 0 || !triggers.is_empty() {
            line.push_str(&format!(" · rebases {rebases}"));
            if !triggers.is_empty() {
                line.push_str(&format!(" ({})", triggers.iter().map(|(t, n)| format!("{t} {n}")).collect::<Vec<_>>().join(", ")));
            }
        }
        let points: Vec<String> = rs
            .iter()
            .flat_map(|r| &r.compaction_points)
            .map(|c| {
                if c.prev_real_prompt_tokens == 0 {
                    "n/a".to_string()
                } else {
                    format!("{:.0}%", 100.0 * c.prev_real_prompt_tokens as f64 / c.budget_tokens.max(1) as f64)
                }
            })
            .collect();
        if !points.is_empty() {
            line.push_str(&format!(" · mid-turn compactions at real prompt tokens / budget: {}", points.join(", ")));
        }
        let cpts: Vec<f64> = rs.iter().filter_map(|r| r.calibrated_chars_per_token).collect();
        if !cpts.is_empty() {
            line.push_str(&format!(" · calibrated chars/token {:.2}", cpts.iter().sum::<f64>() / cpts.len() as f64));
        }
        let tiers = rs.iter().filter_map(|r| r.tiers).fold(super::runner::TierTotals::default(), |a, t| super::runner::TierTotals {
            calls: a.calls + t.calls,
            tools: a.tools + t.tools,
            tier0: a.tier0 + t.tier0,
            tier1: a.tier1 + t.tier1,
            tier2_conversation: a.tier2_conversation + t.tier2_conversation,
            tier2_tool_results: a.tier2_tool_results + t.tier2_tool_results,
        });
        let total = tiers.tools + tiers.tier0 + tiers.tier1 + tiers.tier2_conversation + tiers.tier2_tool_results;
        if total > 0 {
            let p = |v: u64| format!("{:.0}%", 100.0 * v as f64 / total as f64);
            line.push_str(&format!(
                " · prompt tokens (estimated, {} calls) tools+tier0 {} · tier1 {} · tier2 text {} · tier2 tool results {}",
                tiers.calls, p(tiers.tools + tiers.tier0), p(tiers.tier1), p(tiers.tier2_conversation), p(tiers.tier2_tool_results)
            ));
        }
        let mut tools: BTreeMap<&str, u64> = BTreeMap::new();
        for r in &rs {
            for (t, n) in &r.tools_by_name {
                *tools.entry(t).or_default() += n;
            }
        }
        if !tools.is_empty() {
            let mut sorted: Vec<_> = tools.into_iter().collect();
            sorted.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
            line.push_str(&format!(" · tools {}", sorted.iter().map(|(t, n)| format!("{t} {n}")).collect::<Vec<_>>().join(" · ")));
        }
        let retried: u64 = rs.iter().map(|r| r.transport_retries).sum();
        line.push_str(&format!(" · transport retries {retried}"));
        let no_tool: u64 = rs.iter().map(|r| r.calls_without_tool).sum();
        if no_tool > 0 {
            line.push_str(&format!(" · calls without a tool {no_tool}"));
        }
        let mut kinds: BTreeMap<&str, (u64, u64)> = BTreeMap::new();
        for r in &rs {
            for (k, v) in &r.calls_by_kind {
                let e = kinds.entry(k).or_default();
                e.0 += v.calls;
                e.1 += v.output_tokens;
            }
        }
        if !kinds.is_empty() {
            line.push_str(&format!(" · calls by kind {}", kinds.iter().map(|(k, (c, out))| format!("{k} {c} ({out} out)")).collect::<Vec<_>>().join(", ")));
        }
        let mut by_label: BTreeMap<String, u64> = BTreeMap::new();
        let (mut recorded, mut max_gap) = (0u64, 0u64);
        for p in rs.iter().flat_map(|r| &r.per_call).filter_map(|c| c.prefix.as_ref()) {
            recorded += 1;
            max_gap = max_gap.max(p.gap_ms.unwrap_or(0));
            if !p.appended_only {
                // `msg[12].text` and `msg[40].text` are the same kind of change.
                let label = p.first_changed.as_deref().unwrap_or("?");
                let label = match (label.strip_prefix("msg["), label.find(']')) {
                    (Some(_), Some(end)) => format!("msg[*]{}", &label[end + 1..]),
                    _ => label.to_string(),
                };
                *by_label.entry(label).or_default() += 1;
            }
        }
        if recorded > 0 {
            let n: u64 = by_label.values().sum();
            line.push_str(&format!(" · request prefix: {n} of {recorded} calls not append-only"));
            if n > 0 {
                line.push_str(&format!(" ({})", by_label.iter().map(|(l, c)| format!("{l} {c}")).collect::<Vec<_>>().join(", ")));
            }
            line.push_str(&format!(", max gap between calls {max_gap} ms"));
        }
        o.push_str(&line);
        o.push('\n');
    }
    if o.is_empty() { o } else { format!("\nDIAGNOSTICS (per arm, summed over runs)\n{o}") }
}

/// `, tool shaping disabled: ...` for arm A's header when `--a-disable` was used.
fn a_note(f: &ResultFile) -> String {
    let elision = f.a_elision.map(|m| format!(", elision {}", m.as_str())).unwrap_or_default();
    if f.a_disabled.is_empty() { elision } else { format!("{elision}, tool shaping disabled: {}", f.a_disabled.join(",")) }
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
            o.push_str(&format!("\nARM A (budget {}%{}) AGAINST ARM B ({} pairs over {} tasks)\n", h.budget_pct, a_note(f), c.pairs, c.tasks));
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
    if let Some(h) = &f.summary.headline_m {
        let c = &h.comparison;
        o.push_str(&format!("\nARM A (budget {}%{}) AGAINST ARM M, the minimal arm ({} pairs over {} tasks)\n", h.budget_pct, a_note(f), c.pairs, c.tasks));
        o.push_str(&format!("  cost saving      {}\n", signed(c.cost_saving_pct, "%")));
        o.push_str(&format!("  token saving     {}\n", signed(c.token_saving_pct, "%")));
        o.push_str(&format!("  solve difference {} points (margin: A may be at most {} below M)\n", signed(c.solve_diff_pts, ""), h.margin_pts));
    }
    if let (Some(b), Some(m)) = (f.summary.per_arm.get("b"), f.summary.per_arm.get("m")) {
        let cost = |s: &ArmSummary| s.cost_usd.map_or("n/a".to_string(), |e| format!("${:.4}", e.value));
        let solve = |s: &ArmSummary| s.solve_rate.map_or("n/a".to_string(), |e| format!("{:.1}%", 100.0 * e.value));
        o.push_str(&format!("\nB against M: cost per run {} vs {} · solve rate {} vs {}\n", cost(b), cost(m), solve(b), solve(m)));
    }
    for (title, rows) in [("", &f.summary.by_class), (", A AGAINST M", &f.summary.by_class_m)] {
        if rows.len() <= 1 {
            continue;
        }
        o.push_str(&format!("\nBY TASK CLASS{title} (the same comparison on each class's pairs; no interval under 3 tasks)\n"));
        for c in rows {
            let m = &c.comparison;
            let fig = |e: Option<super::stats::Estimate>, unit: &str| match e {
                Some(e) if c.ci_shown => signed(Some(e), unit),
                Some(e) => format!("{:+.1}{unit} (too few tasks for an interval)", e.value),
                None => "n/a".into(),
            };
            o.push_str(&format!(
                "  {:<10} {} pairs over {} tasks · cost saving {} · solve difference {} points\n",
                c.class, m.pairs, m.tasks, fig(m.cost_saving_pct, "%"), fig(m.solve_diff_pts, "")
            ));
        }
    }
    o.push_str(&render_diagnostics(&f.runs));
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
