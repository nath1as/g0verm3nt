//! Wire types for `ContextReport` (GOLEM-UX.md 4.3) and `AgathoReport` (AGATHO-METRICS.md).
//!
//! Everything here is numbers and names only: no prompt text, reply text, file content, path or
//! command ever appears in these types.

use serde::{Deserialize, Serialize};

/// Capability string in `Welcome` for [`crate::Request::ContextReport`].
pub const CAPABILITY_CONTEXT: &str = "context";

/// Capability string in `Welcome` for [`crate::Request::AgathoReport`].
pub const CAPABILITY_AGATHO_V1: &str = "agatho.v1";

/// The five fixed labels of a context report, in display order.
pub const CONTEXT_LABELS: [&str; 5] = [
    "instructions",
    "tools",
    "memory",
    "conversation",
    "files and tool results",
];

/// One labelled slice of the mind's context in [`crate::Response::ContextReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextPart {
    /// One of [`CONTEXT_LABELS`].
    pub label: String,
    pub tokens: u64,
}

/// When and why the mind's context was last rebuilt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextRebase {
    pub age_ms: u64,
    /// The rebase trigger's snake_case kind, for example `free_ttl_expired`.
    pub reason: String,
}

/// Time window of an [`AgathoReport`]. Every window but `turn` is a span of wall-clock time
/// that does not depend on when the daemon started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgathoWindow {
    /// The most recent turn.
    Turn,
    /// The last 60 minutes.
    Hour,
    /// The last 24 hours.
    #[default]
    Day,
    /// The last 7 days.
    Week,
    /// Everything ever recorded.
    All,
}

impl AgathoWindow {
    pub const ALL: [Self; 5] = [Self::Turn, Self::Hour, Self::Day, Self::Week, Self::All];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Turn => "turn",
            Self::Hour => "hour",
            Self::Day => "day",
            Self::Week => "week",
            Self::All => "all",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|w| w.as_str() == s)
    }
}

/// The three kinds of number of AGATHO-METRICS.md section 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FigureKind {
    Measured,
    Estimated,
    Verified,
}

/// Billed cost and token counts (measured).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CostSection {
    pub billed_usd: f64,
    /// Uncached input tokens.
    pub input_tokens: u64,
    pub cached_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    /// False when any model in the window was priced with a default rate.
    pub pricing_known: bool,
    /// Where the prices behind `billed_usd` came from: `live catalogue <date>`,
    /// `built-in <date>` or `default rate`; several sources are joined with `; `. Absent for
    /// records written before this field existed. Prices are the provider's list prices; a
    /// subscription may bill differently.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_source: Option<String>,
    pub by_role: Vec<RoleCost>,
}

/// Cost of the calls of one caller role (`mind`, `subagent`, `decider`, `infer`, `side_call`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoleCost {
    pub role: String,
    pub calls: u64,
    pub billed_usd: f64,
}

/// Prompt-cache health (measured).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CacheSection {
    /// Cached read tokens over all prompt tokens, in percent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hit_rate_pct: Option<f64>,
    /// Same ratio over the first call after each rebase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_rebase_hit_pct: Option<f64>,
    pub rebases: u64,
    pub rebases_by_trigger: Vec<TriggerCount>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerCount {
    pub trigger: String,
    pub count: u64,
}

/// Context handling (measured).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ContextSection {
    /// Characters of tool output before elision.
    pub tool_output_raw_chars: u64,
    /// Characters of tool output kept after elision.
    pub tool_output_kept_chars: u64,
    /// Tool outputs that lost lines to elision.
    pub elided_outputs: u64,
    /// Requests for the same file or command output again within a turn after it was elided.
    pub rereads_after_elision: u64,
    pub overflow_recoveries: u64,
    /// Estimated prompt tokens per call, averaged over the mind's calls.
    pub avg_prompt_tokens: u64,
    /// Repeated command outputs answered as a delta against the previous run (a count only).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub delta_answers: u64,
}

/// One figure of the savings section, always tagged with its kind.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavingFigure {
    /// `cost`, `input_tokens`, `cost_vs_uncached`, ...
    pub name: String,
    pub kind: FigureKind,
    /// Saved share in percent, `(1 - actual / baseline) * 100`: **positive means a saving**
    /// (cheaper than the baseline), negative means more than the baseline. Renderers turn the
    /// sign into words ("28% more", "64% less"); the wire keeps the sign.
    pub percent: f64,
    pub actual: f64,
    pub baseline: f64,
    /// `usd` or `tokens`.
    pub unit: String,
}

/// Parent-only replay before adding measured worker usage to the comparison.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BaselineSection {
    pub linear_cached_usd: f64,
    pub linear_uncached_usd: f64,
    pub linear_cached_prompt_tokens: u64,
    pub linear_uncached_prompt_tokens: u64,
    pub compactions: u64,
    pub overflows: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SavingsSection {
    pub figures: Vec<SavingFigure>,
    /// Absent when the window holds no call of the mind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<BaselineSection>,
    /// Billed cost of the mind's calls (the ones the baseline prices).
    pub actual_mind_usd: f64,
    /// Calls and cost outside the comparison (e.g. headless calls and unpaired parent calls).
    pub excluded_calls: u64,
    pub excluded_usd: f64,
    /// Calls included on the actual side, and turns in the window.
    pub calls: u64,
    pub turns: u64,
    /// True below [`MIN_CONFIDENT_CALLS`] replayed parent calls.
    pub small_sample: bool,
    pub assumptions: Vec<String>,
}

/// Fewer calls than this make the estimate indicative only.
pub const MIN_CONFIDENT_CALLS: u64 = 50;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolCount {
    pub tool: String,
    pub calls: u64,
    pub errors: u64,
    /// Calls whose arguments were not a JSON object (answered with an error, not run).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub malformed: u64,
    /// Calls whose arguments were reconstructed by a safe repair.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub repaired: u64,
    /// Repeated command outputs answered as a delta against the previous run.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub deltas: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Quality proxies (measured).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QualitySection {
    pub turns: u64,
    pub turns_completed: u64,
    pub turns_blocked: u64,
    pub turns_failed: u64,
    pub turns_overflowed: u64,
    pub tool_calls: u64,
    pub tool_errors: u64,
    pub tools: Vec<ToolCount>,
    /// Tool calls with arguments that were not valid JSON objects (numbers only).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub malformed_tool_calls: u64,
    /// Tool calls whose arguments a safe repair fixed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub repaired_tool_calls: u64,
    pub edits_attempted: u64,
    pub edits_applied: u64,
    pub edit_drift: u64,
    pub edit_hashline_mismatch: u64,
    pub verify_runs: u64,
    pub verify_passed: u64,
    pub stop_blocked_retries: u64,
    pub steers: u64,
    pub approvals_asked: u64,
    pub approvals_denied: u64,
    /// Steers plus denials.
    pub interventions: u64,
    pub overflow_recoveries: u64,
}

/// Latency (measured). Percentiles come from log-scale buckets and are upper bounds within
/// about 19 percent, never above the observed maximum.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LatencySection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_token_median_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_token_p95_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_median_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_p95_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelSection {
    pub model: String,
    pub calls: u64,
    pub billed_usd: f64,
    pub pricing_known: bool,
    /// `live catalogue <date>`, `built-in <date>` or `default rate`; absent for records
    /// written before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_source: Option<String>,
    pub input_tokens: u64,
    pub cached_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    /// Calibrated characters per token, when enough calls were seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chars_per_token: Option<f64>,
}

/// Apperception (the small decider) for one kind of question: how often rules, a model or the
/// fallback answered, how long it took, and how the turns it decided went (measured, numbers
/// only). Absent from the report when no question was asked in the window.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DecisionKindSection {
    /// `route`, `is_command`, ...
    pub kind: String,
    pub asked: u64,
    pub by_rules: u64,
    pub by_model: u64,
    pub by_fallback: u64,
    /// Questions whose responder did not answer within the deadline (they got the fallback).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub deadline_misses: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_median_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_p95_ms: Option<u64>,
    /// Decisions whose outcome is known, and how those turns went.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub outcomes: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub completed: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub with_tool_errors: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub with_stop_blocked: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub with_interventions: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub reruns: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub escalations: u64,
}

/// Result of a controlled experiment (`agd eval`), read from a result file when present.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerifiedResult {
    /// ISO date of the run, for example `2026-12-01`.
    pub date: String,
    pub model: String,
    pub tasks: u64,
    #[serde(default)]
    pub repeats: u64,
    /// Solve rate of arm A (agathodaemon) and arm B (plain append-only loop), 0 to 1.
    pub solve_rate_a: f64,
    pub solve_rate_b: f64,
    /// Cost saving of A against B in percent, with its confidence interval.
    pub cost_saving_pct: f64,
    pub cost_saving_ci: [f64; 2],
    /// Solve-rate difference A minus B in percentage points, with its confidence interval.
    pub solve_diff_pts: f64,
    pub solve_diff_ci: [f64; 2],
    /// Margin (points) within which arm A may be below arm B.
    #[serde(default = "default_margin")]
    pub margin_pts: f64,
    /// Whether "X% cheaper with no quality drop" is supported by this run.
    pub claim_supported: bool,
    /// The retention curve, the extra arms and the verdict (written by `agd eval` since
    /// 2026-12-02; absent in older result files).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<VerifiedDetail>,
}

/// What `agd eval` adds to a [`VerifiedResult`]: the curve of section 6.1 and the other arms.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VerifiedDetail {
    /// `supported`, `not_supported` or `inconclusive` (see the claim rule in `agd eval`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub verdict: String,
    /// The context budget (percent of the window) arm A had in the headline comparison.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headline_budget_pct: Option<u32>,
    /// Runs that finished and runs that were planned (fewer finished when a spending cap stopped it).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub runs_finished: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub runs_planned: u64,
    /// Where the full result file is (every run, the settings, the prices).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_file: Option<String>,
    /// Arm A at each context budget, against arm B at full context.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retention: Vec<RetentionPointReport>,
    /// Memory carried against reset, damaged against carried.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub comparisons: Vec<ArmComparisonReport>,
}

/// One point of the retention curve (ratios against arm B at full context; 1.0 = all of it).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetentionPointReport {
    pub budget_pct: u32,
    pub budget_tokens: u64,
    pub runs: u64,
    pub solve_rate: f64,
    pub solve_rel_b: Option<f64>,
    pub solve_rel_b_ci: Option<[f64; 2]>,
    pub cost_rel_b: Option<f64>,
    pub cost_rel_b_ci: Option<[f64; 2]>,
}

/// A difference between two arms of the memory experiment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArmComparisonReport {
    /// `memory_carried vs memory_reset`, `damaged vs memory_carried`.
    pub name: String,
    pub pairs: u64,
    pub solve_diff_pts: Option<f64>,
    pub solve_diff_ci: Option<[f64; 2]>,
    pub cost_saving_pct: Option<f64>,
    pub cost_saving_ci: Option<[f64; 2]>,
}

fn default_margin() -> f64 {
    3.0
}

/// Answer to [`crate::Request::AgathoReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgathoReport {
    pub window: AgathoWindow,
    pub generated_ms: u64,
    /// First and last record of the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_ms: Option<u64>,
    /// All recorded LLM calls in the window (every role).
    pub calls: u64,
    pub turns: u64,
    pub cost: CostSection,
    pub cache: CacheSection,
    pub context: ContextSection,
    pub savings: SavingsSection,
    pub quality: QualitySection,
    pub latency: LatencySection,
    pub per_model: Vec<ModelSection>,
    /// The small decider, per question kind. Absent when none was asked in the window.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub apperception: Vec<DecisionKindSection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified: Option<VerifiedResult>,
    /// Data problems: unknown prices, small samples, telemetry errors.
    pub notes: Vec<String>,
}
