//! The raw telemetry records and the mergeable summary (`Agg`) that roll-ups and reports are
//! built from. Numbers and names only.

use std::collections::BTreeMap;

use agd_core::pricing::UsageReport;
use serde::{Deserialize, Serialize};

/// Caller-role label of the mind's own calls.
pub const ROLE_MIND: &str = "mind";
/// Caller-role label of subagent loops.
pub const ROLE_SUBAGENT: &str = "subagent";

/// A log-scale histogram of millisecond values: quarter-octave buckets, so a percentile is an
/// upper bound within about 19 percent and never above the observed maximum.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Hist {
    counts: Vec<u64>,
    max: u64,
    n: u64,
}

fn bucket_of(v: u64) -> usize {
    let b = ((v as f64 + 1.0).log2() * 4.0).ceil();
    b.max(0.0) as usize
}

fn bucket_upper(b: usize) -> u64 {
    ((2f64.powf(b as f64 / 4.0)) - 1.0).floor().max(0.0) as u64
}

impl Hist {
    pub fn add(&mut self, v: u64) {
        let b = bucket_of(v);
        if self.counts.len() <= b {
            self.counts.resize(b + 1, 0);
        }
        self.counts[b] += 1;
        self.max = self.max.max(v);
        self.n += 1;
    }

    pub fn merge(&mut self, other: &Hist) {
        if self.counts.len() < other.counts.len() {
            self.counts.resize(other.counts.len(), 0);
        }
        for (i, c) in other.counts.iter().enumerate() {
            self.counts[i] += c;
        }
        self.max = self.max.max(other.max);
        self.n += other.n;
    }

    pub fn count(&self) -> u64 {
        self.n
    }

    /// The `q` quantile (0 to 1), `None` when empty.
    pub fn quantile(&self, q: f64) -> Option<u64> {
        if self.n == 0 {
            return None;
        }
        let rank = ((q * self.n as f64).ceil() as u64).clamp(1, self.n);
        let mut seen = 0u64;
        for (b, c) in self.counts.iter().enumerate() {
            seen += c;
            if seen >= rank {
                return Some(bucket_upper(b).min(self.max));
            }
        }
        Some(self.max)
    }
}

/// How the shadow baseline priced one call (see `baseline.rs`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct BaselineRecord {
    pub cached_usd: f64,
    pub uncached_usd: f64,
    pub cached_input: u64,
    pub cached_read: u64,
    pub cached_write: u64,
    pub output: u64,
    pub uncached_prompt: u64,
    pub compactions: u32,
    pub overflows: u32,
}

/// Prompt make-up of a call, in estimated tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MakeUpRecord {
    pub tools: u64,
    pub tier0: u64,
    pub tier1: u64,
    pub tier2_conversation: u64,
    pub tier2_tool_results: u64,
}

/// One LLM call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallRecord {
    pub ts_ms: u64,
    #[serde(default)]
    pub turn_id: Option<u64>,
    pub model: String,
    /// `mind`, `subagent`, `decider`, `infer`, `side_call`, `validation`.
    pub role: String,
    /// `ok`, `context_overflow`, `timeout` or `error:<class>`.
    pub outcome: String,
    pub input: u64,
    pub cached_read: u64,
    pub cache_write: u64,
    pub output: u64,
    pub reasoning: u64,
    pub billed_usd: f64,
    pub pricing_known: bool,
    /// Where the price behind `billed_usd` came from (`live catalogue <date>`, `built-in <date>`
    /// or `default rate`); empty in records written before this field existed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub price_source: String,
    pub ttft_ms: Option<u64>,
    pub total_ms: u64,
    pub est_prompt_tokens: u64,
    pub make_up: Option<MakeUpRecord>,
    /// Trigger kind when this call followed a rebase.
    pub after_rebase: Option<String>,
    /// Sizes around the mid-turn compaction that preceded this call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub midturn: Option<super::events::MidturnSizes>,
    /// The engine's calibrated characters-per-token when this call was planned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chars_per_token: Option<f64>,
    pub retried: bool,
    pub baseline: Option<BaselineRecord>,
    /// Joins a queued record to its queued baseline step. Never stored.
    #[serde(skip)]
    pub uid: u64,
}

impl CallRecord {
    pub fn prompt_tokens(&self) -> u64 {
        self.input + self.cached_read + self.cache_write
    }

    pub fn usage(&self) -> UsageReport {
        UsageReport {
            input_tokens: self.input,
            cached_input_tokens: self.cached_read,
            cache_write_tokens: self.cache_write,
            output_tokens: self.output,
            reasoning_tokens: self.reasoning,
            latency_ms: self.total_ms,
        }
    }
}

/// One tool call of the mind.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolRecord {
    pub ts_ms: u64,
    #[serde(default)]
    pub turn_id: Option<u64>,
    pub tool: String,
    pub ok: bool,
    pub duration_ms: u64,
    pub raw_chars: u64,
    pub raw_lines: u64,
    pub kept_chars: u64,
    pub omitted_lines: u64,
    /// `applied`, `drift`, `hashline_mismatch`, `failed` for an edit tool.
    pub edit: Option<String>,
    pub verify_passed: Option<bool>,
    /// The same call was made earlier in this turn and its output had been elided.
    pub reread_after_elision: bool,
    /// `subagent` for a tool call made by a subagent; empty for the mind's own.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub role: String,
    /// `malformed` (arguments were not a JSON object; the call was answered, not run) or
    /// `repaired` (arguments reconstructed by a safe repair); empty otherwise. Never the text.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub args_issue: String,
    /// A repeated command answered as a delta against its previous run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delta_answer: bool,
}

/// One turn of the mind (a queued prompt, including its stop-hook retries and steers).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnRecord {
    pub start_ms: u64,
    pub end_ms: u64,
    pub turn_id: u64,
    /// `completed`, `blocked`, `failed`, `overflowed`, `cancelled`, `budget_exhausted`.
    pub outcome: String,
    pub llm_calls: u64,
    pub tool_calls: u64,
    pub stop_blocked: u64,
    pub steers: u64,
    pub approvals_asked: u64,
    pub approvals_denied: u64,
    pub overflow_recoveries: u64,
    #[serde(default)]
    pub transport_retries: u64,
    pub rebases: u64,
}

/// One asked apperception question: numbers and names only. The question's inputs and answer
/// are in the apperception record, which holds the user's words and so is kept apart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionAskRecord {
    pub ts_ms: u64,
    #[serde(default)]
    pub turn_id: Option<u64>,
    /// The question kind (`route`, `is_command`).
    pub kind: String,
    /// `rules`, `model` or `fallback`.
    pub by: String,
    pub deadline_missed: bool,
    pub latency_ms: u64,
}

/// What came of the turn a decision led to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionOutcomeRecord {
    pub ts_ms: u64,
    #[serde(default)]
    pub turn_id: Option<u64>,
    pub kind: String,
    pub turn_outcome: String,
    pub tool_errors: u64,
    pub stop_blocked: u64,
    pub interventions: u64,
    pub rerun: bool,
    pub escalated: bool,
}

/// Counts of one decision kind.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DecisionAgg {
    pub asked: u64,
    pub by_rules: u64,
    pub by_model: u64,
    pub by_fallback: u64,
    pub deadline_misses: u64,
    pub latency: Hist,
    /// Decisions whose outcome is known.
    pub outcomes: u64,
    pub completed: u64,
    pub with_tool_errors: u64,
    pub with_stop_blocked: u64,
    pub with_interventions: u64,
    pub reruns: u64,
    pub escalations: u64,
}

/// Counts of one tool.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolAgg {
    pub calls: u64,
    pub errors: u64,
    #[serde(default)]
    pub malformed: u64,
    #[serde(default)]
    pub repaired: u64,
    #[serde(default)]
    pub deltas: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RoleAgg {
    pub calls: u64,
    /// Older roll-ups have no per-role token breakdown.
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub calls_with_token_breakdown: u64,
    pub billed_usd: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelAgg {
    pub calls: u64,
    pub billed_usd: f64,
    pub input: u64,
    pub cached_read: u64,
    pub cache_write: u64,
    pub output: u64,
    /// At least one call of this model was priced with a default rate.
    pub price_unknown: bool,
    /// Price source of the latest call of this model that had one.
    #[serde(default)]
    pub price_source: String,
}

/// Everything a report is made of, as additive counters: raw records fold into it, roll-ups store
/// it, windows merge it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Agg {
    pub first_ms: Option<u64>,
    pub last_ms: Option<u64>,

    // Calls, every role.
    pub calls: u64,
    pub billed_usd: f64,
    pub input: u64,
    pub cached_read: u64,
    pub cache_write: u64,
    pub output: u64,
    pub reasoning: u64,
    pub overflow_calls: u64,
    pub error_calls: u64,
    pub by_role: BTreeMap<String, RoleAgg>,
    pub by_model: BTreeMap<String, ModelAgg>,

    // The mind's calls, which the baseline prices.
    pub mind_calls: u64,
    pub mind_billed_usd: f64,
    pub mind_prompt_tokens: u64,
    pub mind_est_prompt_tokens: u64,
    pub baseline_calls: u64,
    pub baseline_cached_usd: f64,
    pub baseline_uncached_usd: f64,
    pub baseline_prompt_tokens: u64,
    pub baseline_uncached_prompt_tokens: u64,
    pub baseline_compactions: u64,
    pub baseline_overflows: u64,
    /// The mind's calls that have a baseline: what they actually cost and used.
    pub paired_billed_usd: f64,
    pub paired_prompt_tokens: u64,

    // Cache after a rebase.
    pub rebases: BTreeMap<String, u64>,
    pub after_rebase_prompt: u64,
    pub after_rebase_cached: u64,

    // Tools.
    pub tools: BTreeMap<String, ToolAgg>,
    pub tool_calls: u64,
    pub tool_errors: u64,
    pub tool_raw_chars: u64,
    pub tool_kept_chars: u64,
    pub elided_outputs: u64,
    pub rereads: u64,
    pub edits: u64,
    pub edits_applied: u64,
    pub edit_drift: u64,
    pub edit_hashline_mismatch: u64,
    pub verify_runs: u64,
    pub verify_passed: u64,

    // Turns.
    pub turns: u64,
    pub turns_completed: u64,
    pub turns_blocked: u64,
    pub turns_failed: u64,
    pub turns_overflowed: u64,
    pub stop_blocked: u64,
    pub steers: u64,
    pub approvals_asked: u64,
    pub approvals_denied: u64,
    pub overflow_recoveries: u64,

    pub ttft: Hist,
    pub turn_ms: Hist,

    /// Apperception questions by kind. Absent from a roll-up that has none.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub decisions: BTreeMap<String, DecisionAgg>,
}

impl Agg {
    fn touch(&mut self, ts: u64) {
        self.first_ms = Some(self.first_ms.map_or(ts, |f| f.min(ts)));
        self.last_ms = Some(self.last_ms.map_or(ts, |l| l.max(ts)));
    }

    pub fn fold_call(&mut self, c: &CallRecord) {
        self.touch(c.ts_ms);
        self.calls += 1;
        self.billed_usd += c.billed_usd;
        self.input += c.input;
        self.cached_read += c.cached_read;
        self.cache_write += c.cache_write;
        self.output += c.output;
        self.reasoning += c.reasoning;
        match c.outcome.as_str() {
            "ok" => {}
            "context_overflow" => self.overflow_calls += 1,
            _ => self.error_calls += 1,
        }
        let role = self.by_role.entry(c.role.clone()).or_default();
        role.calls += 1;
        role.prompt_tokens += c.prompt_tokens();
        role.calls_with_token_breakdown += 1;
        role.billed_usd += c.billed_usd;
        let m = self.by_model.entry(c.model.clone()).or_default();
        m.calls += 1;
        m.billed_usd += c.billed_usd;
        m.input += c.input;
        m.cached_read += c.cached_read;
        m.cache_write += c.cache_write;
        m.output += c.output;
        m.price_unknown |= !c.pricing_known;
        if !c.price_source.is_empty() {
            m.price_source = c.price_source.clone();
        }
        if let Some(t) = c.ttft_ms {
            self.ttft.add(t);
        }
        if c.role == ROLE_MIND && c.outcome == "ok" {
            self.mind_calls += 1;
            self.mind_billed_usd += c.billed_usd;
            self.mind_prompt_tokens += c.prompt_tokens();
            self.mind_est_prompt_tokens += c.est_prompt_tokens;
            if let Some(b) = &c.baseline {
                self.baseline_calls += 1;
                self.baseline_cached_usd += b.cached_usd;
                self.baseline_uncached_usd += b.uncached_usd;
                self.baseline_prompt_tokens += b.cached_input + b.cached_read + b.cached_write;
                self.baseline_uncached_prompt_tokens += b.uncached_prompt;
                self.baseline_compactions += u64::from(b.compactions);
                self.baseline_overflows += u64::from(b.overflows);
                self.paired_billed_usd += c.billed_usd;
                self.paired_prompt_tokens += c.prompt_tokens();
            }
            if let Some(trigger) = &c.after_rebase {
                *self.rebases.entry(trigger.clone()).or_default() += 1;
                self.after_rebase_prompt += c.prompt_tokens();
                self.after_rebase_cached += c.cached_read;
            }
        }
    }

    pub fn fold_tool(&mut self, t: &ToolRecord) {
        self.touch(t.ts_ms);
        self.tool_calls += 1;
        let e = self.tools.entry(t.tool.clone()).or_default();
        e.calls += 1;
        if !t.ok {
            e.errors += 1;
            self.tool_errors += 1;
        }
        match t.args_issue.as_str() {
            "malformed" => e.malformed += 1,
            "repaired" => e.repaired += 1,
            _ => {}
        }
        if t.delta_answer {
            e.deltas += 1;
        }
        self.tool_raw_chars += t.raw_chars;
        self.tool_kept_chars += t.kept_chars;
        if t.omitted_lines > 0 {
            self.elided_outputs += 1;
        }
        if t.reread_after_elision {
            self.rereads += 1;
        }
        if let Some(edit) = &t.edit {
            self.edits += 1;
            match edit.as_str() {
                "applied" => self.edits_applied += 1,
                "drift" => self.edit_drift += 1,
                "hashline_mismatch" => self.edit_hashline_mismatch += 1,
                _ => {}
            }
        }
        if let Some(passed) = t.verify_passed {
            self.verify_runs += 1;
            if passed {
                self.verify_passed += 1;
            }
        }
    }

    pub fn fold_turn(&mut self, t: &TurnRecord) {
        self.touch(t.end_ms);
        self.touch(t.start_ms);
        self.turns += 1;
        match t.outcome.as_str() {
            "completed" => self.turns_completed += 1,
            "blocked" => self.turns_blocked += 1,
            "overflowed" => self.turns_overflowed += 1,
            "failed" => self.turns_failed += 1,
            _ => {}
        }
        self.stop_blocked += t.stop_blocked;
        self.steers += t.steers;
        self.approvals_asked += t.approvals_asked;
        self.approvals_denied += t.approvals_denied;
        self.overflow_recoveries += t.overflow_recoveries;
        self.turn_ms.add(t.end_ms.saturating_sub(t.start_ms));
    }

    pub fn fold_decision(&mut self, d: &DecisionAskRecord) {
        self.touch(d.ts_ms);
        let e = self.decisions.entry(d.kind.clone()).or_default();
        e.asked += 1;
        match d.by.as_str() {
            "rules" => e.by_rules += 1,
            "model" => e.by_model += 1,
            _ => e.by_fallback += 1,
        }
        if d.deadline_missed {
            e.deadline_misses += 1;
        }
        e.latency.add(d.latency_ms);
    }

    pub fn fold_decision_outcome(&mut self, d: &DecisionOutcomeRecord) {
        self.touch(d.ts_ms);
        let e = self.decisions.entry(d.kind.clone()).or_default();
        e.outcomes += 1;
        if d.turn_outcome == "completed" {
            e.completed += 1;
        }
        if d.tool_errors > 0 {
            e.with_tool_errors += 1;
        }
        if d.stop_blocked > 0 {
            e.with_stop_blocked += 1;
        }
        if d.interventions > 0 {
            e.with_interventions += 1;
        }
        e.reruns += u64::from(d.rerun);
        e.escalations += u64::from(d.escalated);
    }

    pub fn merge(&mut self, o: &Agg) {
        if let Some(f) = o.first_ms {
            self.first_ms = Some(self.first_ms.map_or(f, |x| x.min(f)));
        }
        if let Some(l) = o.last_ms {
            self.last_ms = Some(self.last_ms.map_or(l, |x| x.max(l)));
        }
        macro_rules! add {
            ($($f:ident),* $(,)?) => { $( self.$f += o.$f; )* };
        }
        add!(
            calls, billed_usd, input, cached_read, cache_write, output, reasoning, overflow_calls,
            error_calls, mind_calls, mind_billed_usd, mind_prompt_tokens, mind_est_prompt_tokens,
            baseline_calls, baseline_cached_usd, baseline_uncached_usd, baseline_prompt_tokens,
            baseline_uncached_prompt_tokens, baseline_compactions, baseline_overflows,
            paired_billed_usd, paired_prompt_tokens, after_rebase_prompt, after_rebase_cached,
            tool_calls, tool_errors, tool_raw_chars, tool_kept_chars, elided_outputs, rereads,
            edits, edits_applied, edit_drift, edit_hashline_mismatch, verify_runs, verify_passed,
            turns, turns_completed, turns_blocked, turns_failed, turns_overflowed, stop_blocked,
            steers, approvals_asked, approvals_denied, overflow_recoveries,
        );
        for (k, v) in &o.by_role {
            let e = self.by_role.entry(k.clone()).or_default();
            e.calls += v.calls;
            e.prompt_tokens += v.prompt_tokens;
            e.calls_with_token_breakdown += v.calls_with_token_breakdown;
            e.billed_usd += v.billed_usd;
        }
        for (k, v) in &o.by_model {
            let e = self.by_model.entry(k.clone()).or_default();
            e.calls += v.calls;
            e.billed_usd += v.billed_usd;
            e.input += v.input;
            e.cached_read += v.cached_read;
            e.cache_write += v.cache_write;
            e.output += v.output;
            e.price_unknown |= v.price_unknown;
            if !v.price_source.is_empty() {
                e.price_source = v.price_source.clone();
            }
        }
        for (k, v) in &o.rebases {
            *self.rebases.entry(k.clone()).or_default() += v;
        }
        for (k, v) in &o.tools {
            let e = self.tools.entry(k.clone()).or_default();
            e.calls += v.calls;
            e.errors += v.errors;
            e.malformed += v.malformed;
            e.repaired += v.repaired;
            e.deltas += v.deltas;
        }
        self.ttft.merge(&o.ttft);
        self.turn_ms.merge(&o.turn_ms);
        for (k, v) in &o.decisions {
            let e = self.decisions.entry(k.clone()).or_default();
            e.asked += v.asked;
            e.by_rules += v.by_rules;
            e.by_model += v.by_model;
            e.by_fallback += v.by_fallback;
            e.deadline_misses += v.deadline_misses;
            e.latency.merge(&v.latency);
            e.outcomes += v.outcomes;
            e.completed += v.completed;
            e.with_tool_errors += v.with_tool_errors;
            e.with_stop_blocked += v.with_stop_blocked;
            e.with_interventions += v.with_interventions;
            e.reruns += v.reruns;
            e.escalations += v.escalations;
        }
    }

    /// Usage of all calls.
    pub fn usage(&self) -> UsageReport {
        UsageReport {
            input_tokens: self.input,
            cached_input_tokens: self.cached_read,
            cache_write_tokens: self.cache_write,
            output_tokens: self.output,
            reasoning_tokens: self.reasoning,
            latency_ms: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histogram_percentiles_are_upper_bounds_clamped_to_the_maximum() {
        let mut h = Hist::default();
        assert_eq!(h.quantile(0.5), None);
        h.add(900);
        assert_eq!(h.quantile(0.5), Some(900));
        assert_eq!(h.quantile(0.95), Some(900));
        for v in [100, 200, 300, 400, 500, 600, 700, 800, 1000] {
            h.add(v);
        }
        let p50 = h.quantile(0.5).unwrap();
        assert!((500..=640).contains(&p50), "{p50}");
        assert_eq!(h.quantile(0.95), Some(1000));
        let mut other = Hist::default();
        other.add(5000);
        h.merge(&other);
        assert_eq!(h.count(), 11);
        assert_eq!(h.quantile(1.0), Some(5000));
    }
}
