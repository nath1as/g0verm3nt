//! Windows and report assembly: from stored records and roll-ups to an
//! [`agd_proto::AgathoReport`].
//!
//! | window | source |
//! |---|---|
//! | `turn` | the last turn record and the call and tool records of that turn (raw) |
//! | `hour` | raw records of the last 60 minutes |
//! | `day`, `week` | the hourly roll-ups from the hour containing `now - 24 h` / `now - 7 d` on (whole hours, so the window is up to an hour longer) |
//! | `all` | the daily roll-ups |

use std::path::Path;

use agd_proto::{
    AgathoReport, AgathoWindow, BaselineSection, CacheSection, ContextSection, CostSection,
    DecisionKindSection,
    FigureKind, LatencySection, MIN_CONFIDENT_CALLS, ModelSection, QualitySection, RoleCost,
    SavingFigure, SavingsSection, ToolCount, TriggerCount, VerifiedResult,
};

use super::agg::{
    Agg, CallRecord, DecisionAskRecord, DecisionOutcomeRecord, ROLE_SUBAGENT, RoleAgg, ToolRecord, TurnRecord,
};
use super::baseline;
use super::store::{MS_PER_DAY, MS_PER_HOUR, hour_day_prefix, hour_start_of_key};
use super::Telemetry;

/// Always shown with a cost: what the prices are.
pub const PRICES_NOTE: &str =
    "prices are the provider's list prices; a subscription may bill differently";

/// Raw records read for the `turn` and `hour` windows, per kind.
const RAW_TAIL_LIMIT: usize = 200_000;

impl Telemetry {
    /// Build the report for `window`, flushing queued records first.
    pub fn report(&self, window: AgathoWindow) -> AgathoReport {
        self.flush();
        let now = self.now_ms();
        let agg = self.gather(window, now);
        self.assemble(window, now, &agg)
    }

    fn scan_json<T: serde::de::DeserializeOwned>(
        &self,
        prefix: &str,
        limit: usize,
        newest: bool,
    ) -> Vec<(String, T)> {
        match self.store.scan(prefix, limit, newest) {
            Ok(rows) => rows
                .into_iter()
                .filter_map(|(k, v)| match serde_json::from_slice::<T>(&v) {
                    Ok(t) => Some((k, t)),
                    Err(_) => {
                        self.count_error("decode");
                        None
                    }
                })
                .collect(),
            Err(_) => {
                self.count_error("store_read");
                Vec::new()
            }
        }
    }

    fn fold_raw(
        &self,
        agg: &mut Agg,
        keep: impl Fn(u64, Option<u64>) -> bool,
        keep_decision: impl Fn(u64, Option<u64>) -> bool,
        turns: Vec<TurnRecord>,
    ) {
        for (_, c) in self.scan_json::<CallRecord>("raw/call/", RAW_TAIL_LIMIT, true) {
            if keep(c.ts_ms, c.turn_id) {
                agg.fold_call(&c);
            }
        }
        for (_, t) in self.scan_json::<ToolRecord>("raw/tool/", RAW_TAIL_LIMIT, true) {
            if keep(t.ts_ms, t.turn_id) {
                agg.fold_tool(&t);
            }
        }
        for (_, d) in self.scan_json::<DecisionAskRecord>("raw/decision/", RAW_TAIL_LIMIT, true) {
            if keep_decision(d.ts_ms, d.turn_id) {
                agg.fold_decision(&d);
            }
        }
        for (_, d) in
            self.scan_json::<DecisionOutcomeRecord>("raw/decision_outcome/", RAW_TAIL_LIMIT, true)
        {
            if keep_decision(d.ts_ms, d.turn_id) {
                agg.fold_decision_outcome(&d);
            }
        }
        for t in &turns {
            agg.fold_turn(t);
        }
    }

    fn gather(&self, window: AgathoWindow, now: u64) -> Agg {
        let mut agg = Agg::default();
        match window {
            AgathoWindow::Turn => {
                let last = self
                    .scan_json::<TurnRecord>("raw/turn/", 1, true)
                    .into_iter()
                    .next_back()
                    .map(|(_, t)| t);
                if let Some(t) = last {
                    let (id, start, end) = (t.turn_id, t.start_ms, t.end_ms);
                    self.fold_raw(
                        &mut agg,
                        |ts, turn| turn == Some(id) && ts >= start && ts <= end,
                        // A decision is made just before its turn starts.
                        |_, turn| turn == Some(id),
                        vec![t],
                    );
                }
            }
            AgathoWindow::Hour => {
                let cutoff = now.saturating_sub(MS_PER_HOUR);
                let turns = self
                    .scan_json::<TurnRecord>("raw/turn/", RAW_TAIL_LIMIT, true)
                    .into_iter()
                    .map(|(_, t)| t)
                    .filter(|t| t.end_ms >= cutoff)
                    .collect();
                self.fold_raw(&mut agg, |ts, _| ts >= cutoff, |ts, _| ts >= cutoff, turns);
            }
            AgathoWindow::Day | AgathoWindow::Week => {
                let span = if window == AgathoWindow::Day { MS_PER_DAY } else { 7 * MS_PER_DAY };
                let from = now.saturating_sub(span);
                let from_hour = from - from % MS_PER_HOUR;
                for day in (from / MS_PER_DAY)..=(now / MS_PER_DAY) {
                    for (key, a) in self.scan_json::<Agg>(&hour_day_prefix(day), 24, false) {
                        if hour_start_of_key(&key).is_some_and(|h| h >= from_hour) {
                            agg.merge(&a);
                        }
                    }
                }
            }
            AgathoWindow::All => {
                for (_, a) in self.scan_json::<Agg>("roll/d/", usize::MAX, false) {
                    agg.merge(&a);
                }
            }
        }
        // Reconstruct pre-upgrade role totals only when every call of that role is retained.
        let missing: Vec<_> = [ROLE_SUBAGENT, "decider", "side_call"].into_iter()
            .filter(|role| agg.by_role.get(*role).is_some_and(|r| r.calls_with_token_breakdown < r.calls))
            .collect();
        if !missing.is_empty() {
            let mut raw = std::collections::BTreeMap::<String, RoleAgg>::new();
            for (_, c) in self.scan_json::<CallRecord>("raw/call/", RAW_TAIL_LIMIT, true) {
                if agg.first_ms.is_some_and(|start| start <= c.ts_ms)
                    && agg.last_ms.is_some_and(|end| c.ts_ms <= end)
                    && missing.contains(&c.role.as_str())
                {
                    let r = raw.entry(c.role.clone()).or_default();
                    r.calls += 1;
                    r.prompt_tokens += c.prompt_tokens();
                }
            }
            for (role, recovered) in raw {
                if let Some(r) = agg.by_role.get_mut(&role) && r.calls == recovered.calls {
                    r.prompt_tokens = recovered.prompt_tokens;
                    r.calls_with_token_breakdown = recovered.calls;
                }
            }
        }
        agg
    }

    fn read_verified(&self) -> Option<VerifiedResult> {
        let path: &Path = self.cfg.verified_path.as_deref()?;
        let bytes = std::fs::read(path).ok()?;
        match serde_json::from_slice::<VerifiedResult>(&bytes) {
            Ok(v) => Some(v),
            Err(_) => {
                self.count_error("decode");
                None
            }
        }
    }

    fn assemble(&self, window: AgathoWindow, now: u64, a: &Agg) -> AgathoReport {
        let prompt_total = a.input + a.cached_read + a.cache_write;
        let pct = |num: u64, den: u64| (den > 0).then(|| num as f64 * 100.0 / den as f64);

        let mut notes = Vec::new();
        let mut per_model = Vec::new();
        let calibration = self.calibration();
        for (model, m) in &a.by_model {
            if m.price_unknown {
                notes.push(format!(
                    "price unknown for {model}, cost uses the default rate"
                ));
            }
            per_model.push(ModelSection {
                model: model.clone(),
                calls: m.calls,
                billed_usd: m.billed_usd,
                pricing_known: !m.price_unknown,
                price_source: (!m.price_source.is_empty()).then(|| m.price_source.clone()),
                input_tokens: m.input,
                cached_read_tokens: m.cached_read,
                cache_write_tokens: m.cache_write,
                output_tokens: m.output,
                chars_per_token: calibration
                    .get(model)
                    .filter(|e| e.tokens > 0.0)
                    .map(|e| e.chars_per_token()),
            });
        }

        let cost = CostSection {
            billed_usd: a.billed_usd,
            input_tokens: a.input,
            cached_read_tokens: a.cached_read,
            cache_write_tokens: a.cache_write,
            output_tokens: a.output,
            reasoning_tokens: a.reasoning,
            pricing_known: !a.by_model.values().any(|m| m.price_unknown),
            price_source: {
                // One source when every model shares it, else the distinct ones.
                let mut sources: Vec<&str> = a
                    .by_model
                    .values()
                    .map(|m| m.price_source.as_str())
                    .filter(|s| !s.is_empty())
                    .collect();
                sources.sort_unstable();
                sources.dedup();
                (!sources.is_empty()).then(|| sources.join("; "))
            },
            by_role: a
                .by_role
                .iter()
                .map(|(role, r)| RoleCost {
                    role: role.clone(),
                    calls: r.calls,
                    billed_usd: r.billed_usd,
                })
                .collect(),
        };

        let cache = CacheSection {
            hit_rate_pct: pct(a.cached_read, prompt_total),
            after_rebase_hit_pct: pct(a.after_rebase_cached, a.after_rebase_prompt),
            rebases: a.rebases.values().sum(),
            rebases_by_trigger: a
                .rebases
                .iter()
                .map(|(t, c)| TriggerCount {
                    trigger: t.clone(),
                    count: *c,
                })
                .collect(),
        };

        let context = ContextSection {
            tool_output_raw_chars: a.tool_raw_chars,
            tool_output_kept_chars: a.tool_kept_chars,
            elided_outputs: a.elided_outputs,
            rereads_after_elision: a.rereads,
            overflow_recoveries: a.overflow_recoveries,
            delta_answers: a.tools.values().map(|t| t.deltas).sum(),
            avg_prompt_tokens: if a.mind_calls > 0 {
                a.mind_est_prompt_tokens / a.mind_calls
            } else {
                0
            },
        };

        let empty = RoleAgg::default();
        let workers = a.by_role.get(ROLE_SUBAGENT).unwrap_or(&empty);
        let routing = a.by_role.get("decider").unwrap_or(&empty);
        let side = a.by_role.get("side_call").unwrap_or(&empty);
        if workers.calls > 0 && workers.calls == workers.calls_with_token_breakdown {
            notes.push(format!(
                "{} subagent call(s) used {} reported prompt tokens across this window",
                workers.calls, workers.prompt_tokens
            ));
        }
        let included_calls = a.baseline_calls + workers.calls + routing.calls + side.calls;
        let actual_cost_usd =
            a.paired_billed_usd + workers.billed_usd + routing.billed_usd + side.billed_usd;
        let mut savings = SavingsSection {
            assumptions: baseline::assumptions(),
            calls: included_calls,
            turns: a.turns,
            small_sample: a.baseline_calls < MIN_CONFIDENT_CALLS,
            actual_mind_usd: a.mind_billed_usd,
            excluded_calls: a.calls - included_calls,
            excluded_usd: (a.billed_usd - actual_cost_usd).max(0.0),
            ..SavingsSection::default()
        };
        if a.baseline_calls > 0 {
            savings.baseline = Some(BaselineSection {
                linear_cached_usd: a.baseline_cached_usd,
                linear_uncached_usd: a.baseline_uncached_usd,
                linear_cached_prompt_tokens: a.baseline_prompt_tokens,
                linear_uncached_prompt_tokens: a.baseline_uncached_prompt_tokens,
                compactions: a.baseline_compactions,
                overflows: a.baseline_overflows,
            });
            let fig = |name: &str, actual: f64, base: f64, unit: &str| {
                (base > 0.0).then(|| SavingFigure {
                    name: name.to_string(),
                    kind: FigureKind::Estimated,
                    percent: (1.0 - actual / base) * 100.0,
                    actual,
                    baseline: base,
                    unit: unit.to_string(),
                })
            };
            // The replay models the parent's context. Hold delegated work at its actual
            // usage on both sides, and charge Golem for its own routing and side calls.
            savings.figures.extend(fig(
                "cost",
                actual_cost_usd,
                a.baseline_cached_usd + workers.billed_usd,
                "usd",
            ));
            if [workers, routing, side].iter().all(|r| r.calls == r.calls_with_token_breakdown) {
                savings.figures.extend(fig(
                    "input_tokens",
                    (a.paired_prompt_tokens + workers.prompt_tokens + routing.prompt_tokens + side.prompt_tokens) as f64,
                    (a.baseline_prompt_tokens + workers.prompt_tokens) as f64,
                    "tokens",
                ));
            } else {
                notes.push("input-token estimate unavailable because historical per-role usage is incomplete".into());
            }
            savings.figures.extend(fig(
                "cost_vs_uncached",
                actual_cost_usd,
                a.baseline_uncached_usd + workers.billed_usd,
                "usd",
            ));
            if savings.small_sample {
                notes.push(format!(
                    "estimate based on {} replayed parent call(s); fewer than {MIN_CONFIDENT_CALLS}, treat as indicative",
                    a.baseline_calls
                ));
            }
        } else {
            notes.push("no parent calls with a replay in this window; no baseline estimate".to_string());
        }

        let quality = QualitySection {
            turns: a.turns,
            turns_completed: a.turns_completed,
            turns_blocked: a.turns_blocked,
            turns_failed: a.turns_failed,
            turns_overflowed: a.turns_overflowed,
            tool_calls: a.tool_calls,
            tool_errors: a.tool_errors,
            tools: a
                .tools
                .iter()
                .map(|(tool, t)| ToolCount {
                    tool: tool.clone(),
                    calls: t.calls,
                    errors: t.errors,
                    malformed: t.malformed,
                    repaired: t.repaired,
                    deltas: t.deltas,
                })
                .collect(),
            malformed_tool_calls: a.tools.values().map(|t| t.malformed).sum(),
            repaired_tool_calls: a.tools.values().map(|t| t.repaired).sum(),
            edits_attempted: a.edits,
            edits_applied: a.edits_applied,
            edit_drift: a.edit_drift,
            edit_hashline_mismatch: a.edit_hashline_mismatch,
            verify_runs: a.verify_runs,
            verify_passed: a.verify_passed,
            stop_blocked_retries: a.stop_blocked,
            steers: a.steers,
            approvals_asked: a.approvals_asked,
            approvals_denied: a.approvals_denied,
            interventions: a.steers + a.approvals_denied,
            overflow_recoveries: a.overflow_recoveries,
        };

        let latency = LatencySection {
            first_token_median_ms: a.ttft.quantile(0.5),
            first_token_p95_ms: a.ttft.quantile(0.95),
            turn_median_ms: a.turn_ms.quantile(0.5),
            turn_p95_ms: a.turn_ms.quantile(0.95),
        };

        if a.calls > 0 {
            notes.push(PRICES_NOTE.to_string());
        }

        let errors = self.error_counts();
        if !errors.is_empty() {
            let total: u64 = errors.values().sum();
            let detail = errors
                .iter()
                .map(|(class, n)| format!("{class} x{n}"))
                .collect::<Vec<_>>()
                .join(", ");
            notes.push(format!("telemetry errors: {total} ({detail}); the turns were not affected"));
        }
        let dropped = self.dropped_records();
        if dropped > 0 {
            notes.push(format!("telemetry dropped {dropped} record(s) while the store was failing"));
        }

        AgathoReport {
            window,
            generated_ms: now,
            first_ms: a.first_ms,
            last_ms: a.last_ms,
            calls: a.calls,
            turns: a.turns,
            cost,
            cache,
            context,
            savings,
            quality,
            latency,
            per_model,
            apperception: a
                .decisions
                .iter()
                .map(|(kind, d)| DecisionKindSection {
                    kind: kind.clone(),
                    asked: d.asked,
                    by_rules: d.by_rules,
                    by_model: d.by_model,
                    by_fallback: d.by_fallback,
                    deadline_misses: d.deadline_misses,
                    latency_median_ms: d.latency.quantile(0.5),
                    latency_p95_ms: d.latency.quantile(0.95),
                    outcomes: d.outcomes,
                    completed: d.completed,
                    with_tool_errors: d.with_tool_errors,
                    with_stop_blocked: d.with_stop_blocked,
                    with_interventions: d.with_interventions,
                    reruns: d.reruns,
                    escalations: d.escalations,
                })
                .collect(),
            verified: self.read_verified(),
            notes,
        }
    }
}
