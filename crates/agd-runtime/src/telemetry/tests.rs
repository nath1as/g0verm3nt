//! Recorder-level tests of AGATHO-METRICS.md section 7: scripted sessions, the consistency
//! test against `bench.rs`, idle gaps, restart and retention, failure injection, unknown
//! prices, overhead.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use agd_core::pricing::{CostLedger, ModelPricing, UsageReport, UsageReportExt};
use agd_core::schema::{ModelId, ProviderId, ToolDef, TurnOutcome};
use agd_proto::{AgathoReport, AgathoWindow, FigureKind};
use agd_providers::router::{CallObservation, CallObserver, CallOutcome, CallerRole};

use super::agg::{CallRecord, ToolRecord};
use super::events::{
    AssistantMessage, AssistantPart, CallPlan, EditResult, Sized, ToolEvent, TurnObserver,
    TurnStart,
};
use super::store::{MS_PER_DAY, MemoryStore, TelemetryStore};
use super::{Clock, ManualClock, Telemetry, TelemetryConfig};
use crate::bench::{
    BenchArchitecture, WorkloadScenario, build_linear_system_text, canonical_scenarios_for_model,
    long_horizon_idle_ttl, multi_file_refactor_20_turns, run_ab_benchmark,
};

const T0: u64 = 1_700_000_000_000;

fn sonnet() -> ModelId {
    ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-5")
}

struct Rig {
    t: Arc<Telemetry>,
    clock: Arc<ManualClock>,
    store: Arc<MemoryStore>,
    ledger: Arc<Mutex<CostLedger>>,
}

fn rig_with(cfg: TelemetryConfig, store: Arc<MemoryStore>, clock: Arc<ManualClock>) -> Rig {
    let ledger = Arc::new(Mutex::new(CostLedger::new()));
    let t = Telemetry::open(
        store.clone() as Arc<dyn TelemetryStore>,
        clock.clone(),
        ledger.clone(),
        cfg,
    );
    Rig { t, clock, store, ledger }
}

fn rig(cfg: TelemetryConfig) -> Rig {
    rig_with(cfg, MemoryStore::new(), ManualClock::new(T0))
}

fn fixed_cfg() -> TelemetryConfig {
    TelemetryConfig {
        fixed_chars_per_token: Some(4.0),
        ..TelemetryConfig::default()
    }
}

fn usage(input: u64, cached: u64, write: u64, output: u64) -> UsageReport {
    UsageReport {
        input_tokens: input,
        cached_input_tokens: cached,
        cache_write_tokens: write,
        output_tokens: output,
        reasoning_tokens: 0,
        latency_ms: 0,
    }
}

fn obs(model: &ModelId, label: &'static str, u: UsageReport, total_ms: u64, ttft: Option<u64>) -> CallObservation {
    CallObservation {
        model: model.clone(),
        role: CallerRole::Continuum,
        label,
        outcome: CallOutcome::Ok,
        usage: Some(u),
        total_ms,
        first_token_ms: ttft,
        est_prompt_tokens: 1000,
    }
}

fn tool_def() -> ToolDef {
    ToolDef {
        name: "fs_read".into(),
        description: "read a file".into(),
        input_schema: serde_json::json!({"type": "object"}),
    }
}

/// Plan one call of the mind.
fn plan(t: &Telemetry, model: &ModelId, tools: &[ToolDef], system: Sized, rebase: Option<&str>) {
    t.call_planned(&CallPlan {
        model,
        breakdown: agd_core::resolve::PlanBreakdown {
            tools: 100,
            tier0: 200,
            tier1: 300,
            conversation: 400,
            tool_results: 500,
        },
        prompt_chars: 6_000,
        budget_tokens: 128_000,
        chars_per_token: 4.0,
        rebase_trigger: rebase,
        retried: false,
        full_tools: tools,
        system,
    });
}

fn tool_event(id: &str, name: &str, raw_chars: usize, kept: usize, omitted: usize, hash: u64) -> ToolEvent {
    ToolEvent {
        tool_call_id: id.into(),
        name: name.into(),
        is_error: false,
        duration_ms: 7,
        raw: Sized::new(raw_chars, hash),
        raw_lines: raw_chars / 40,
        kept_chars: kept,
        omitted_lines: omitted,
        call_hash: hash,
        edit: None,
        verify_passed: None,
    }
}

fn tool_use(id: &str, name: &str, args_chars: usize) -> AssistantPart {
    AssistantPart::ToolUse {
        id: id.into(),
        name: name.into(),
        args: Sized::new(args_chars, 77),
    }
}

fn raw_calls(store: &MemoryStore) -> Vec<CallRecord> {
    store
        .scan("raw/call/", usize::MAX, false)
        .unwrap()
        .into_iter()
        .map(|(_, v)| serde_json::from_slice(&v).unwrap())
        .collect()
}

#[test]
fn scripted_session_produces_the_exact_expected_measured_report() {
    let r = rig(fixed_cfg());
    let m = sonnet();
    let tools = [tool_def()];
    let sys = Sized::new(8_000, 11);
    let (u1, u2, u3) = (usage(700, 0, 1300, 50), usage(100, 1900, 100, 80), usage(50, 2100, 0, 30));

    r.t.begin_turn();
    r.t.turn_started(&TurnStart { user: Sized::new(400, 1), pre_turn: None });
    plan(&r.t, &m, &tools, sys, Some("free_ttl_expired"));
    r.clock.advance(800);
    r.t.call_finished(&obs(&m, "mind", u1, 800, Some(300)));
    r.t.assistant_message(&AssistantMessage {
        parts: vec![tool_use("a", "fs_read", 30), tool_use("b", "fs_edit_hashline", 60), tool_use("c", "fs_read", 30)],
    });
    r.t.tool_finished(&tool_event("a", "fs_read", 5_000, 1_200, 90, 5));
    let mut edit = tool_event("b", "fs_edit_hashline", 100, 100, 0, 6);
    edit.edit = Some(EditResult::Applied);
    edit.verify_passed = Some(true);
    r.t.tool_finished(&edit);
    // The same read again after it was elided: a re-read.
    r.t.tool_finished(&tool_event("c", "fs_read", 5_000, 1_200, 90, 5));
    plan(&r.t, &m, &tools, sys, None);
    r.clock.advance(1_000);
    r.t.call_finished(&obs(&m, "mind", u2, 900, Some(200)));
    r.t.assistant_message(&AssistantMessage { parts: vec![tool_use("d", "fs_edit_hashline", 60)] });
    let mut bad = tool_event("d", "fs_edit_hashline", 80, 80, 0, 8);
    bad.is_error = true;
    bad.edit = Some(EditResult::HashlineMismatch);
    bad.verify_passed = Some(false);
    r.t.tool_finished(&bad);
    plan(&r.t, &m, &tools, sys, None);
    r.clock.advance(500);
    r.t.call_finished(&obs(&m, "mind", u3, 400, None));
    r.t.assistant_message(&AssistantMessage { parts: vec![AssistantPart::Text(Sized::new(100, 3))] });
    r.t.note_steer();
    r.t.note_approval_asked();
    r.t.note_approval_asked();
    r.t.note_approval_denied();
    r.t.note_stop_blocked();
    r.t.overflow_recovered();
    r.clock.advance(100);
    r.t.end_turn(&TurnOutcome::Completed);

    r.clock.advance(1_000);
    let rep = r.t.report(AgathoWindow::Hour);
    let p = ModelPricing::for_model(&m);
    let expected = u1.cost_usd(&p) + u2.cost_usd(&p) + u3.cost_usd(&p);

    assert_eq!((rep.calls, rep.turns), (3, 1));
    assert!((rep.cost.billed_usd - expected).abs() < 1e-12);
    assert_eq!(
        (rep.cost.input_tokens, rep.cost.cached_read_tokens, rep.cost.cache_write_tokens, rep.cost.output_tokens),
        (850, 4_000, 1_400, 160)
    );
    assert!(rep.cost.pricing_known);
    assert_eq!(rep.cost.by_role.len(), 1);
    assert_eq!((rep.cost.by_role[0].role.as_str(), rep.cost.by_role[0].calls), ("mind", 3));
    // Cache: 4000 of 6250 prompt tokens; the one call after a rebase read nothing.
    assert!((rep.cache.hit_rate_pct.unwrap() - 4000.0 * 100.0 / 6250.0).abs() < 1e-9);
    assert_eq!(rep.cache.after_rebase_hit_pct, Some(0.0));
    assert_eq!(rep.cache.rebases, 1);
    assert_eq!(rep.cache.rebases_by_trigger[0].trigger, "free_ttl_expired");
    // Context handling.
    assert_eq!(rep.context.tool_output_raw_chars, 5_000 + 100 + 5_000 + 80);
    assert_eq!(rep.context.tool_output_kept_chars, 1_200 + 100 + 1_200 + 80);
    assert_eq!(rep.context.elided_outputs, 2);
    assert_eq!(rep.context.rereads_after_elision, 1);
    assert_eq!(rep.context.overflow_recoveries, 1);
    // Quality.
    let q = &rep.quality;
    assert_eq!((q.turns, q.turns_completed), (1, 1));
    assert_eq!((q.tool_calls, q.tool_errors), (4, 1));
    assert_eq!((q.edits_attempted, q.edits_applied, q.edit_hashline_mismatch, q.edit_drift), (2, 1, 1, 0));
    assert_eq!((q.verify_runs, q.verify_passed), (2, 1));
    assert_eq!((q.steers, q.approvals_asked, q.approvals_denied, q.stop_blocked_retries), (1, 2, 1, 1));
    assert_eq!(q.interventions, 2);
    let reads = q.tools.iter().find(|t| t.tool == "fs_read").unwrap();
    assert_eq!((reads.calls, reads.errors), (2, 0));
    // Latency: percentiles are bucket upper bounds, never above the maximum.
    let (med, p95) = (rep.latency.first_token_median_ms.unwrap(), rep.latency.first_token_p95_ms.unwrap());
    assert!((200..=240).contains(&med), "{med}");
    assert_eq!(p95, 300);
    assert_eq!(rep.latency.turn_median_ms, Some(2_400));
    // Make-up and the mind's calls.
    assert_eq!(rep.context.avg_prompt_tokens, 1000);
    assert_eq!(rep.savings.calls, 3);
    assert!(rep.savings.small_sample);
    assert!(rep.notes.iter().any(|n| n.contains("fewer than 50")));
    // The same scripted session reproduced gives the same report (deterministic).
    let again = r.t.report(AgathoWindow::Hour);
    assert_eq!(AgathoReport { generated_ms: 0, ..again }, AgathoReport { generated_ms: 0, ..rep });
}

fn feed_scenario(r: &Rig, s: &WorkloadScenario) {
    let system = build_linear_system_text(&s.tier0_core, &s.initial_mounts);
    let sys = Sized::of(&system);
    let m = &s.model;
    for step in &s.steps {
        r.clock.advance(step.delay_ms);
        r.t.begin_turn();
        r.t.turn_started(&TurnStart {
            user: Sized::of(&step.user_prompt),
            pre_turn: step.pre_turn_context.as_deref().map(Sized::of),
        });
        if !step.tool_calls.is_empty() {
            plan(&r.t, m, &s.tools, sys, None);
            r.t.call_finished(&obs(m, "mind", usage(1, 0, 0, 120), 0, None));
            r.t.assistant_message(&AssistantMessage {
                parts: step
                    .tool_calls
                    .iter()
                    .map(|tc| AssistantPart::ToolUse {
                        id: tc.call_id.clone(),
                        name: tc.tool_name.clone(),
                        args: Sized::of(&tc.arguments.to_string()),
                    })
                    .collect(),
            });
            for tc in &step.tool_calls {
                let mut ev = tool_event(&tc.call_id, &tc.tool_name, 0, 0, 0, 0);
                ev.raw = Sized::of(&tc.raw_output);
                ev.is_error = tc.is_error;
                r.t.tool_finished(&ev);
            }
            r.clock.advance(250);
        }
        plan(&r.t, m, &s.tools, sys, None);
        r.t.call_finished(&obs(m, "mind", usage(1, 0, 0, step.output_tokens), 0, None));
        r.t.assistant_message(&AssistantMessage {
            parts: vec![AssistantPart::Text(Sized::of(&step.assistant_reply))],
        });
        r.t.end_turn(&TurnOutcome::Completed);
    }
}

/// `tolerance` is 0.0 where prefix identity is whole-prompt (Anthropic's explicit breakpoints):
/// the numbers must be exactly the benchmark's. With automatic prefix matching the simulator
/// credits partial overlap inside a block by comparing bytes, which a content-free filler can
/// only approximate, so a relative tolerance applies.
fn consistency(mut s: WorkloadScenario, tolerance: f64) {
    // The live recorder models no subagent side runs (they are not calls of the mind).
    for step in &mut s.steps {
        step.spawn_subagents.clear();
    }
    let bench = run_ab_benchmark(std::slice::from_ref(&s));
    let linear = bench.scenarios[0].get(BenchArchitecture::LinearTranscript).unwrap().clone();

    let r = rig(TelemetryConfig {
        fixed_chars_per_token: Some(s.chars_per_token),
        budget_tokens: s.budget_tokens,
        // The benchmark's linear arm has no cap on tool output.
        tool_output_cap_chars: usize::MAX,
        ..TelemetryConfig::default()
    });
    feed_scenario(&r, &s);
    let rep = r.t.report(AgathoWindow::All);
    let b = rep.savings.baseline.expect("baseline");
    assert!(
        (b.linear_cached_usd - linear.total_billed_usd).abs() <= 1e-9 + tolerance * linear.total_billed_usd,
        "{} vs bench {} for {}",
        b.linear_cached_usd,
        linear.total_billed_usd,
        s.name
    );
    assert!(
        b.linear_cached_prompt_tokens.abs_diff(linear.total_prompt_tokens())
            <= (tolerance * linear.total_prompt_tokens() as f64) as u64,
        "{}",
        s.name
    );
    assert_eq!(b.compactions as usize, linear.rebase_or_compaction_count, "{}", s.name);
    assert_eq!(b.overflows as usize, linear.context_overflow_count, "{}", s.name);
    // The uncached bound is at least the cached cost.
    assert!(b.linear_uncached_usd >= b.linear_cached_usd - 1e-12);
}

#[test]
fn live_recorder_reproduces_the_benchmarks_linear_transcript_numbers() {
    consistency(multi_file_refactor_20_turns(), 0.0);
    consistency(long_horizon_idle_ttl(), 0.0);
    for s in canonical_scenarios_for_model(ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-5")) {
        consistency(s, 0.0);
    }
}

#[test]
fn consistency_holds_for_an_automatic_prefix_provider_too() {
    for s in canonical_scenarios_for_model(ModelId::new(ProviderId::OpenAi, "gpt-4.1")) {
        consistency(s, 1e-3);
    }
}

/// Two turns of a big prompt; `gap_ms` of idle time between them. Returns the baseline's cached
/// read tokens of the second turn's call.
fn second_call_baseline_cache_read(gap_ms: u64) -> u64 {
    let r = rig(fixed_cfg());
    let m = sonnet();
    let tools = [tool_def()];
    let sys = Sized::new(12_000, 9);
    for i in 0..2u64 {
        if i == 1 {
            r.clock.advance(gap_ms);
        }
        r.t.begin_turn();
        r.t.turn_started(&TurnStart { user: Sized::new(12_000, 100 + i), pre_turn: None });
        plan(&r.t, &m, &tools, sys, None);
        r.t.call_finished(&obs(&m, "mind", usage(10, 0, 0, 20), 0, None));
        r.t.assistant_message(&AssistantMessage { parts: vec![AssistantPart::Text(Sized::new(40, 5))] });
        r.t.end_turn(&TurnOutcome::Completed);
    }
    r.t.flush();
    let calls = raw_calls(&r.store);
    assert_eq!(calls.len(), 2);
    calls[1].baseline.unwrap().cached_read
}

#[test]
fn an_idle_gap_longer_than_the_ttl_expires_the_baselines_cache_too() {
    // Anthropic's TTL is 300 s.
    let warm = second_call_baseline_cache_read(60_000);
    let cold = second_call_baseline_cache_read(600_000);
    assert!(warm > 0, "a call 60 s later reads the cached system text and tools");
    assert_eq!(cold, 0, "a call 10 minutes later finds the cache expired");
}

#[test]
fn tool_output_is_capped_in_the_baseline_but_not_in_measured_context_figures() {
    let big = |cap: usize| {
        let r = rig(TelemetryConfig { tool_output_cap_chars: cap, ..fixed_cfg() });
        let m = sonnet();
        let tools = [tool_def()];
        r.t.begin_turn();
        r.t.turn_started(&TurnStart { user: Sized::new(100, 1), pre_turn: None });
        plan(&r.t, &m, &tools, Sized::new(100, 2), None);
        r.t.call_finished(&obs(&m, "mind", usage(100, 0, 0, 10), 0, None));
        r.t.assistant_message(&AssistantMessage { parts: vec![tool_use("a", "fs_read", 20)] });
        r.t.tool_finished(&tool_event("a", "fs_read", 100_000, 2_000, 500, 3));
        plan(&r.t, &m, &tools, Sized::new(100, 2), None);
        r.t.call_finished(&obs(&m, "mind", usage(100, 0, 0, 10), 0, None));
        r.t.end_turn(&TurnOutcome::Completed);
        let rep = r.t.report(AgathoWindow::Hour);
        assert_eq!(rep.context.tool_output_raw_chars, 100_000);
        rep.savings.baseline.unwrap().linear_uncached_prompt_tokens
    };
    let capped = big(30_000);
    let uncapped = big(usize::MAX);
    // 70,000 more characters at 4 characters per token.
    assert!(uncapped > capped + 17_000, "{capped} vs {uncapped}");
}

#[test]
fn totals_and_roll_ups_survive_a_restart_and_the_90_day_cut_keeps_roll_ups() {
    let store = MemoryStore::new();
    let clock = ManualClock::new(T0);
    let m = sonnet();
    let u = usage(500, 1500, 100, 40);
    {
        let r = rig_with(fixed_cfg(), store.clone(), clock.clone());
        for _ in 0..3 {
            r.t.begin_turn();
            r.t.turn_started(&TurnStart { user: Sized::new(200, 1), pre_turn: None });
            plan(&r.t, &m, &[tool_def()], Sized::new(100, 2), None);
            r.t.call_finished(&obs(&m, "mind", u, 100, Some(50)));
            r.t.end_turn(&TurnOutcome::Completed);
            clock.advance(1_000);
        }
        r.t.flush();
    }
    // A new process: a fresh ledger seeded from the roll-ups.
    let r2 = rig_with(fixed_cfg(), store.clone(), clock.clone());
    r2.t.seed_ledger();
    let p = ModelPricing::for_model(&m);
    {
        let l = r2.ledger.lock().unwrap();
        assert_eq!(l.call_count(), 3);
        assert!((l.total_cost_usd() - 3.0 * u.cost_usd(&p)).abs() < 1e-12);
        assert_eq!(l.total_usage().cached_input_tokens, 4_500);
        // The budget checks describe this run only.
        assert!(!l.exceeds_usd_budget(0.0));
    }
    assert_eq!(r2.t.report(AgathoWindow::All).calls, 3);
    // Turn counting continues where it stopped.
    r2.t.begin_turn();
    r2.t.end_turn(&TurnOutcome::Completed);
    r2.t.flush();
    let last: super::agg::TurnRecord = serde_json::from_slice(
        &store.scan("raw/turn/", 1, true).unwrap().last().unwrap().1,
    )
    .unwrap();
    assert_eq!(last.turn_id, 4);

    // 91 days later the raw records are cut; the roll-ups and the totals remain.
    clock.advance(91 * MS_PER_DAY);
    r2.t.prune_raw(clock.now_ms());
    assert!(store.scan("raw/call/", 10, false).unwrap().is_empty());
    assert!(store.scan("raw/turn/", 10, false).unwrap().is_empty());
    assert!(!store.scan("roll/h/", 10, false).unwrap().is_empty());
    assert!(!store.scan("roll/d/", 10, false).unwrap().is_empty());
    let all = r2.t.report(AgathoWindow::All);
    assert_eq!(all.calls, 3);
    assert_eq!(all.cost.cached_read_tokens, 4_500);
    // The recent windows are empty now.
    assert_eq!(r2.t.report(AgathoWindow::Week).calls, 0);
    assert_eq!(r2.t.totals().calls, 3);
}

#[test]
fn windows_are_spans_of_time_not_sessions() {
    let r = rig(fixed_cfg());
    let m = sonnet();
    let mut call_at = |ago_ms: u64| {
        let now = r.clock.now_ms();
        r.clock.set(now - ago_ms);
        r.t.call_finished(&obs(&m, "infer", usage(10, 0, 0, 5), 10, None));
        r.clock.set(now);
    };
    r.clock.set(T0 + 30 * MS_PER_DAY);
    call_at(10 * 60_000); // 10 minutes ago
    call_at(3 * 3_600_000); // 3 hours ago
    call_at(3 * MS_PER_DAY); // 3 days ago
    call_at(20 * MS_PER_DAY); // 20 days ago
    let n = |w| r.t.report(w).calls;
    assert_eq!(n(AgathoWindow::Hour), 1);
    // Day and week are whole-hour buckets: the 3-hour-old call is inside a day, the 3-day one only
    // inside a week.
    assert_eq!(n(AgathoWindow::Day), 2);
    assert_eq!(n(AgathoWindow::Week), 3);
    assert_eq!(n(AgathoWindow::All), 4);
}

#[test]
fn a_store_that_fails_never_fails_the_turn_and_notes_report_the_error_count() {
    let r = rig(fixed_cfg());
    let m = sonnet();
    r.store.set_failing(true);
    for _ in 0..2 {
        r.t.begin_turn();
        r.t.turn_started(&TurnStart { user: Sized::new(100, 1), pre_turn: None });
        plan(&r.t, &m, &[tool_def()], Sized::new(100, 2), None);
        r.t.call_finished(&obs(&m, "mind", usage(10, 0, 0, 5), 0, None));
        r.t.tool_finished(&tool_event("x", "fs_read", 10, 10, 0, 1));
        r.t.end_turn(&TurnOutcome::Completed);
    }
    let rep = r.t.report(AgathoWindow::Hour);
    let note = rep.notes.iter().find(|n| n.starts_with("telemetry errors")).expect("a note");
    assert!(note.contains("store_write"), "{note}");
    assert!(r.t.error_counts().values().sum::<u64>() >= 2);
    // The store comes back: the queued records are written, nothing was lost.
    r.store.set_failing(false);
    r.t.flush();
    assert_eq!(raw_calls(&r.store).len(), 2);
    assert_eq!(r.t.report(AgathoWindow::All).calls, 2);
}

#[test]
fn an_observer_that_panics_internally_is_contained() {
    let r = rig(fixed_cfg());
    let m = sonnet();
    // A model whose pricing lock is poisoned is not a panic of ours; force one directly.
    r.t.guarded(|| panic!("boom"));
    assert_eq!(r.t.error_counts().get("internal"), Some(&1));
    r.t.call_finished(&obs(&m, "mind", usage(1, 0, 0, 1), 0, None));
}

#[test]
fn an_unknown_price_sets_pricing_known_false_and_adds_a_note() {
    let r = rig(fixed_cfg());
    let weird = ModelId::new(ProviderId::Synthetic, "syn:small:text");
    r.t.call_finished(&obs(&weird, "infer", usage(1_000, 0, 0, 100), 10, None));
    let rep = r.t.report(AgathoWindow::Hour);
    assert!(!rep.cost.pricing_known);
    assert!(rep.per_model.iter().any(|m| m.model == "synthetic:syn:small:text" && !m.pricing_known));
    assert!(rep
        .notes
        .iter()
        .any(|n| n == "price unknown for synthetic:syn:small:text, cost uses the default rate"));
    // A model the catalogue knows has no such note.
    let r = rig(fixed_cfg());
    r.t.call_finished(&obs(&sonnet(), "infer", usage(1_000, 0, 0, 100), 10, None));
    assert!(r.t.report(AgathoWindow::Hour).cost.pricing_known);
}

#[test]
fn savings_figures_are_tagged_estimated_and_carry_assumptions_and_sample_size() {
    let r = rig(fixed_cfg());
    let m = sonnet();
    let tools = [tool_def()];
    for i in 0..3u64 {
        r.t.begin_turn();
        r.t.turn_started(&TurnStart { user: Sized::new(8_000, i), pre_turn: None });
        plan(&r.t, &m, &tools, Sized::new(8_000, 5), None);
        r.t.call_finished(&obs(&m, "mind", usage(300, 500, 0, 40), 0, None));
        r.t.assistant_message(&AssistantMessage { parts: vec![AssistantPart::Text(Sized::new(60, i))] });
        r.t.end_turn(&TurnOutcome::Completed);
        r.clock.advance(5_000);
    }
    // Side calls count in the bill but are left out of both sides of the comparison.
    r.t.call_finished(&CallObservation { role: CallerRole::SideCallOrSubagent, ..obs(&m, "subagent", usage(10_000, 0, 0, 500), 100, None) });
    let rep = r.t.report(AgathoWindow::Hour);
    let s = &rep.savings;
    assert_eq!((s.calls, s.turns, s.excluded_calls), (3, 3, 1));
    assert!(s.excluded_usd > 0.0);
    assert!(s.small_sample);
    assert!(!s.figures.is_empty());
    assert!(s.figures.iter().all(|f| f.kind == FigureKind::Estimated));
    for name in ["cost", "input_tokens", "cost_vs_uncached"] {
        assert!(s.figures.iter().any(|f| f.name == name), "{name}");
    }
    let cost = s.figures.iter().find(|f| f.name == "cost").unwrap();
    assert!((cost.percent - (1.0 - cost.actual / cost.baseline) * 100.0).abs() < 1e-9);
    assert!(s.assumptions.iter().any(|a| a.contains("30k")));
    assert!(s.assumptions.iter().any(|a| a.contains("80%")));
    assert!(rep.verified.is_none());
}

#[test]
fn a_verified_result_file_is_read_when_present() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("latest.json");
    let r = rig(TelemetryConfig { verified_path: Some(path.clone()), ..fixed_cfg() });
    assert!(r.t.report(AgathoWindow::Hour).verified.is_none());
    std::fs::write(
        &path,
        r#"{"date":"2026-12-01","model":"synthetic:test","tasks":24,"repeats":3,
            "solve_rate_a":0.83,"solve_rate_b":0.85,"cost_saving_pct":61.5,
            "cost_saving_ci":[52.0,70.1],"solve_diff_pts":-2.0,"solve_diff_ci":[-6.5,2.1],
            "claim_supported":false}"#,
    )
    .unwrap();
    let v = r.t.report(AgathoWindow::Hour).verified.expect("verified");
    assert_eq!((v.tasks, v.date.as_str()), (24, "2026-12-01"));
    assert_eq!(v.margin_pts, 3.0);
    assert!(!v.claim_supported);
}

#[test]
fn calibration_follows_reported_usage_with_a_prior_and_clamping() {
    let r = rig(TelemetryConfig::default());
    let m = sonnet();
    let spec = super::model_spec(&m);
    assert!((r.t.chars_per_token(&spec) - 4.0).abs() < 1e-9, "prior without evidence");
    // 100k chars that the provider counted as 10k tokens: 10 chars per token, clamped to 6.
    for _ in 0..40 {
        r.t.begin_turn();
        r.t.turn_started(&TurnStart { user: Sized::new(10, 1), pre_turn: None });
        r.t.call_planned(&CallPlan {
            model: &m,
            breakdown: Default::default(),
            prompt_chars: 100_000,
            budget_tokens: 128_000,
            chars_per_token: 4.0,
            rebase_trigger: None,
            retried: false,
            full_tools: &[],
            system: Sized::new(10, 2),
        });
        r.t.call_finished(&obs(&m, "mind", usage(10_000, 0, 0, 5), 0, None));
        r.t.end_turn(&TurnOutcome::Completed);
    }
    r.t.flush();
    assert!((r.t.chars_per_token(&spec) - 6.0).abs() < 1e-9);
    // Persisted and read back by a new process.
    let r2 = rig_with(TelemetryConfig::default(), r.store.clone(), r.clock.clone());
    assert!((r2.t.chars_per_token(&spec) - 6.0).abs() < 1e-9);
    // Modest evidence moves the ratio only part of the way from the prior.
    let r3 = rig(TelemetryConfig::default());
    r3.t.begin_turn();
    r3.t.turn_started(&TurnStart { user: Sized::new(10, 1), pre_turn: None });
    r3.t.call_planned(&CallPlan {
        model: &m,
        breakdown: Default::default(),
        prompt_chars: 2_000,
        budget_tokens: 1,
        chars_per_token: 4.0,
        rebase_trigger: None,
        retried: false,
        full_tools: &[],
        system: Sized::new(10, 2),
    });
    r3.t.call_finished(&obs(&m, "mind", usage(1_000, 0, 0, 5), 0, None));
    let cpt = r3.t.chars_per_token(&spec);
    assert!(cpt < 4.0 && cpt > 3.0, "{cpt}");
}

#[test]
fn context_snapshot_uses_five_fixed_parts_and_scales_to_the_reported_total() {
    let r = rig(fixed_cfg());
    let m = sonnet();
    let empty = r.t.context_snapshot();
    assert!(empty.estimated);
    assert_eq!(empty.used_tokens, 0);
    plan(&r.t, &m, &[tool_def()], Sized::new(100, 1), Some("free_ttl_expired"));
    let estimate = r.t.context_snapshot();
    assert!(estimate.estimated);
    // instructions, tools, memory, conversation, files and tool results.
    assert_eq!(estimate.parts, [200, 100, 300, 400, 500]);
    assert_eq!(estimate.used_tokens, 1_500);
    assert_eq!(estimate.budget_tokens, 128_000);
    r.clock.advance(60_000);
    r.t.call_finished(&obs(&m, "mind", usage(300, 2_700, 0, 10), 100, None));
    let reported = r.t.context_snapshot();
    assert!(!reported.estimated);
    assert_eq!(reported.used_tokens, 3_000);
    assert_eq!(reported.parts.iter().sum::<u64>(), 3_000);
    assert_eq!(reported.parts, [400, 200, 600, 800, 1000]);
    assert_eq!(reported.last_rebase, Some((60_000, "free_ttl_expired".to_string())));
    assert!((reported.last_cache_hit_pct.unwrap() - 90.0).abs() < 1e-9);
}

#[test]
fn recording_overhead_stays_far_below_the_bound() {
    let r = rig(fixed_cfg());
    let m = sonnet();
    let tools: Vec<ToolDef> = (0..30)
        .map(|i| ToolDef {
            name: format!("tool_{i}"),
            description: "d".repeat(200),
            input_schema: serde_json::json!({"type": "object"}),
        })
        .collect();
    let sys = Sized::new(20_000, 3);
    r.t.begin_turn();
    r.t.turn_started(&TurnStart { user: Sized::new(2_000, 1), pre_turn: None });
    let mut tool_time = std::time::Duration::ZERO;
    let mut call_time = std::time::Duration::ZERO;
    let (calls, tools_per_call) = (60u64, 3u64);
    for i in 0..calls {
        plan(&r.t, &m, &tools, sys, None);
        let started = Instant::now();
        r.t.call_finished(&obs(&m, "mind", usage(500, 20_000, 0, 200), 100, Some(40)));
        call_time += started.elapsed();
        r.t.assistant_message(&AssistantMessage {
            parts: (0..tools_per_call).map(|k| tool_use(&format!("t{i}_{k}"), "tool_1", 80)).collect(),
        });
        for k in 0..tools_per_call {
            let ev = tool_event(&format!("t{i}_{k}"), "tool_1", 20_000, 3_000, 10, 1000 + i * 10 + k);
            let started = Instant::now();
            r.t.tool_finished(&ev);
            tool_time += started.elapsed();
        }
    }
    let flush_started = Instant::now();
    r.t.end_turn(&TurnOutcome::Completed);
    r.t.flush();
    let flush_time = flush_started.elapsed();
    let per_call = call_time.as_secs_f64() * 1e3 / calls as f64;
    let per_call_with_baseline = (call_time + flush_time).as_secs_f64() * 1e3 / calls as f64;
    let per_tool = tool_time.as_secs_f64() * 1e3 / (calls * tools_per_call) as f64;
    eprintln!(
        "overhead: {per_call:.4} ms per LLM call on the hot path, {per_call_with_baseline:.2} ms with the \
         baseline simulation (run at the end of the turn, on a 3.6M-character transcript), \
         {per_tool:.4} ms per tool call"
    );
    // The spec asks for well under a millisecond per tool call and a few milliseconds per LLM call;
    // the bounds are generous because tests run unoptimised.
    assert!(per_tool < 1.0, "{per_tool} ms per tool call");
    assert!(per_call < 5.0, "{per_call} ms per LLM call on the hot path");
    assert!(per_call_with_baseline < 100.0, "{per_call_with_baseline} ms per LLM call");
}

#[test]
fn records_hold_numbers_and_names_only() {
    let r = rig(fixed_cfg());
    let m = sonnet();
    r.t.begin_turn();
    r.t.turn_started(&TurnStart { user: Sized::of("MARKER-7731 user"), pre_turn: Some(Sized::of("MARKER-7731 ctx")) });
    plan(&r.t, &m, &[tool_def()], Sized::of("MARKER-7731 system"), None);
    r.t.call_finished(&obs(&m, "mind", usage(10, 0, 0, 5), 0, None));
    r.t.assistant_message(&AssistantMessage {
        parts: vec![
            AssistantPart::Text(Sized::of("MARKER-7731 reply")),
            AssistantPart::ToolUse { id: "t1".into(), name: "fs_read".into(), args: Sized::of("{\"path\":\"MARKER-7731\"}") },
        ],
    });
    r.t.tool_finished(&tool_event("t1", "fs_read", 17, 17, 0, super::events::fnv1a64(b"MARKER-7731")));
    r.t.end_turn(&TurnOutcome::Completed);
    r.t.flush();
    for (k, v) in r.store.snapshot() {
        let text = String::from_utf8_lossy(&v).into_owned();
        assert!(!text.contains("MARKER") && !k.contains("MARKER"), "{k}: {text}");
    }
    for w in AgathoWindow::ALL {
        assert!(!serde_json::to_string(&r.t.report(w)).unwrap().contains("MARKER"));
    }
    let _ = ToolRecord { ts_ms: 0, turn_id: None, tool: String::new(), ok: true, duration_ms: 0, raw_chars: 0, raw_lines: 0, kept_chars: 0, omitted_lines: 0, edit: None, verify_passed: None, reread_after_elision: false };
}
