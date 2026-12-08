//! Recorder-level tests of AGATHO-METRICS.md section 7: scripted sessions, the consistency
//! test against `bench.rs`, idle gaps, restart and retention, failure injection, unknown
//! prices, overhead.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use agd_core::pricing::{CostLedger, ModelPricing, UsageReport, UsageReportExt, price_source_live};
use agd_core::schema::{ModelId, ProviderId, ToolDef, TurnOutcome};
use agd_proto::{AgathoReport, AgathoWindow, FigureKind};
use agd_providers::router::{CallObservation, CallObserver, CallOutcome, CallerRole};

use super::agg::{CallRecord, ToolRecord};
use super::events::{
    ArgsIssue,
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
        midturn: None,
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
        baseline_full: None,
        raw_lines: raw_chars / 40,
        delta_answer: false,
        kept_chars: kept,
        omitted_lines: omitted,
        call_hash: hash,
        edit: None,
        verify_passed: None,
        args: ArgsIssue::None,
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
    let call_at = |ago_ms: u64| {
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
    let parent_only = r.t.report(AgathoWindow::Hour).savings;
    // Include cached and uncached worker input in the actual and comparison totals.
    r.t.call_finished(&CallObservation { role: CallerRole::SideCallOrSubagent, ..obs(&m, "subagent", usage(8_000, 1_500, 500, 500), 100, None) });
    let rep = r.t.report(AgathoWindow::Hour);
    let s = &rep.savings;
    assert_eq!((s.calls, s.turns, s.excluded_calls), (4, 3, 0));
    assert!(s.excluded_usd.abs() < 1e-12);
    let worker_cost = rep.cost.by_role.iter().find(|r| r.role == "subagent").unwrap().billed_usd;
    for before in &parent_only.figures {
        let after = s.figures.iter().find(|f| f.name == before.name).unwrap();
        let delta = if before.unit == "tokens" { 10_000.0 } else { worker_cost };
        assert!((after.actual - before.actual - delta).abs() < 1e-10);
        assert!((after.baseline - before.baseline - delta).abs() < 1e-10);
    }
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
fn legacy_rollups_recover_worker_tokens_only_when_all_role_records_survive() {
    let r = rig(fixed_cfg());
    let m = sonnet();
    r.t.begin_turn();
    r.t.turn_started(&TurnStart { user: Sized::new(1_000, 1), pre_turn: None });
    plan(&r.t, &m, &[tool_def()], Sized::new(1_000, 2), None);
    r.t.call_finished(&obs(&m, "mind", usage(50, 0, 0, 1), 1, None));
    r.t.call_finished(&obs(&m, "subagent", usage(20, 10, 5, 1), 1, None));
    r.t.call_finished(&obs(&m, "decider", usage(7, 0, 0, 1), 1, None));
    r.t.call_finished(&obs(&m, "infer", usage(99, 0, 0, 1), 1, None));
    r.t.end_turn(&TurnOutcome::Completed);
    let current = r.t.report(AgathoWindow::Week);
    let input = current.savings.figures.iter().find(|f| f.name == "input_tokens").unwrap();
    assert_eq!(input.actual, 92.0);
    assert_eq!(input.baseline, current.savings.baseline.as_ref().unwrap().linear_cached_prompt_tokens as f64 + 35.0);
    assert_eq!((current.savings.calls, current.savings.excluded_calls), (3, 1));

    for (key, bytes) in r.store.scan("roll/", usize::MAX, false).unwrap() {
        let mut old: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        for role in old["by_role"].as_object_mut().unwrap().values_mut() {
            let fields = role.as_object_mut().unwrap();
            fields.remove("prompt_tokens");
            fields.remove("calls_with_token_breakdown");
        }
        r.store.put(&[(key, serde_json::to_vec(&old).unwrap())]).unwrap();
    }
    for window in [AgathoWindow::Day, AgathoWindow::Week, AgathoWindow::All] {
        assert_eq!(r.t.report(window).savings, current.savings);
    }
    r.store.eject_range("raw/call/", "raw/call0").unwrap();
    let partial = r.t.report(AgathoWindow::All);
    assert!(!partial.savings.figures.iter().any(|f| f.name == "input_tokens"));
    assert!(partial.savings.figures.iter().any(|f| f.name == "cost"));
    assert!(partial.notes.iter().any(|n| n.contains("historical per-role usage is incomplete")));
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
            midturn: None,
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
        midturn: None,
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

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

/// Recording must cost little on the hot path. Wall-clock bounds fail on a busy machine, so
/// every figure is compared with a reference measured in the same loop under the same
/// conditions: the time to hash one 20,000-character tool output (what the recorder itself does
/// per tool call at most) is the unit. Medians over many calls ignore the odd descheduled one.
/// A hot path that wrote to the store or ran the baseline simulation costs far more than the
/// unit (injected in `tool_finished` or `call_finished`, a `flush()` makes the median thousands
/// of times the unit), so a real regression fails whatever the load.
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
    let reference_text = "r".repeat(20_000);
    let reference = || {
        let started = Instant::now();
        std::hint::black_box(Sized::of(std::hint::black_box(&reference_text)));
        started.elapsed().as_secs_f64() * 1e3
    };
    r.t.begin_turn();
    r.t.turn_started(&TurnStart { user: Sized::new(2_000, 1), pre_turn: None });
    let (mut tool_ms, mut call_ms, mut unit_ms) = (Vec::new(), Vec::new(), Vec::new());
    let (calls, tools_per_call) = (60u64, 3u64);
    for i in 0..calls {
        plan(&r.t, &m, &tools, sys, None);
        unit_ms.push(reference());
        let started = Instant::now();
        r.t.call_finished(&obs(&m, "mind", usage(500, 20_000, 0, 200), 100, Some(40)));
        call_ms.push(started.elapsed().as_secs_f64() * 1e3);
        r.t.assistant_message(&AssistantMessage {
            parts: (0..tools_per_call).map(|k| tool_use(&format!("t{i}_{k}"), "tool_1", 80)).collect(),
        });
        for k in 0..tools_per_call {
            let ev = tool_event(&format!("t{i}_{k}"), "tool_1", 20_000, 3_000, 10, 1000 + i * 10 + k);
            unit_ms.push(reference());
            let started = Instant::now();
            r.t.tool_finished(&ev);
            tool_ms.push(started.elapsed().as_secs_f64() * 1e3);
        }
    }
    let flush_started = Instant::now();
    r.t.end_turn(&TurnOutcome::Completed);
    r.t.flush();
    let flush_ms = flush_started.elapsed().as_secs_f64() * 1e3;

    let unit = median(unit_ms);
    let per_tool = median(tool_ms);
    let per_call = median(call_ms);
    let per_call_with_baseline = per_call + flush_ms / calls as f64;
    eprintln!(
        "overhead (unit = hashing one 20k-char output = {unit:.4} ms): {per_call:.4} ms ({:.2} units) per LLM \
         call on the hot path, {per_call_with_baseline:.2} ms ({:.1} units) with the baseline simulation (run at \
         the end of the turn, on a 3.6M-character transcript), {per_tool:.4} ms ({:.2} units) per tool call",
        per_call / unit,
        per_call_with_baseline / unit,
        per_tool / unit
    );
    // The spec asks for well under a millisecond per tool call and a few milliseconds per LLM
    // call. Here: a tool call costs less than the unit, an LLM call less than ten, and the
    // baseline simulation (at the end of the turn) less than 2,000 per call (about 800 are typical: it is a different kind of work, simulating
    // 3.6 million characters, so it has its own, wider, bound). Absolute ceilings far
    // above any healthy figure catch a hang on a quiet machine.
    assert!(per_tool < unit, "{per_tool} ms per tool call is {:.1} units", per_tool / unit);
    assert!(per_call < 10.0 * unit, "{per_call} ms per LLM call is {:.1} units", per_call / unit);
    assert!(
        per_call_with_baseline < 2_000.0 * unit,
        "{per_call_with_baseline} ms per LLM call is {:.0} units",
        per_call_with_baseline / unit
    );
    assert!(per_tool < 50.0 && per_call < 100.0 && per_call_with_baseline < 5_000.0);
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
    let _ = ToolRecord { ts_ms: 0, turn_id: None, tool: String::new(), ok: true, duration_ms: 0, raw_chars: 0, raw_lines: 0, kept_chars: 0, omitted_lines: 0, edit: None, verify_passed: None, reread_after_elision: false, role: String::new(), args_issue: String::new(), delta_answer: false };
}

// ----- list prices, price source, subagents, timeouts, repeated reads --------------------

const SMALL: &str = "syn:small:text";

fn synthetic(id: &str) -> ModelId {
    ModelId::new(ProviderId::Synthetic, id)
}

/// `syn:small:text` at its list prices: 0.10 in, 0.50 out, 0.02 cache read, free cache writes.
fn listed_small() -> ModelPricing {
    ModelPricing {
        input_per_mtok_usd: 0.10,
        cached_input_per_mtok_usd: 0.02,
        cache_write_per_mtok_usd: 0.0,
        output_per_mtok_usd: 0.50,
    }
}

#[test]
fn actual_cost_pricing_known_and_the_baseline_use_the_listed_prices_with_free_cache_writes() {
    let r = rig(fixed_cfg());
    let live_date = price_source_live(T0);
    // A model whose cache writes the baseline's provider profile bills (explicit breakpoints),
    // listed with free writes: the baseline must not charge for them.
    let m = sonnet();
    let listed = ModelPricing {
        input_per_mtok_usd: 2.0,
        cached_input_per_mtok_usd: 0.2,
        cache_write_per_mtok_usd: 0.0,
        output_per_mtok_usd: 8.0,
    };
    r.ledger.lock().unwrap().set_listed_pricing(m.clone(), listed, live_date.clone());
    r.ledger.lock().unwrap().set_listed_pricing(synthetic(SMALL), listed_small(), live_date);

    // Actual cost: a Synthetic call that reports cache writes. They cost nothing.
    let small = synthetic(SMALL);
    r.t.call_finished(&obs(&small, "infer", usage(1_000_000, 1_000_000, 4_000_000, 1_000_000), 10, None));
    let rep = r.t.report(AgathoWindow::Hour);
    assert!((rep.cost.billed_usd - (0.10 + 0.02 + 0.50)).abs() < 1e-12, "{}", rep.cost.billed_usd);
    assert!(rep.cost.pricing_known, "listed prices count as known");

    // The baseline of the mind's calls is priced with the same listed prices.
    let tools = [tool_def()];
    for i in 0..2u64 {
        r.t.begin_turn();
        r.t.turn_started(&TurnStart { user: Sized::new(12_000, 100 + i), pre_turn: None });
        plan(&r.t, &m, &tools, Sized::new(12_000, 9), None);
        r.t.call_finished(&obs(&m, "mind", usage(10, 0, 0, 20), 0, None));
        r.t.assistant_message(&AssistantMessage { parts: vec![AssistantPart::Text(Sized::new(40, 5))] });
        r.t.end_turn(&TurnOutcome::Completed);
    }
    r.t.flush();
    let mind: Vec<CallRecord> = raw_calls(&r.store).into_iter().filter(|c| c.role == "mind").collect();
    assert_eq!(mind.len(), 2);
    let mut wrote = 0;
    for c in &mind {
        let b = c.baseline.unwrap();
        wrote += b.cached_write;
        let expected = (b.cached_input as f64 * 2.0 + b.cached_read as f64 * 0.2 + b.output as f64 * 8.0) / 1e6;
        assert!((b.cached_usd - expected).abs() < 1e-12, "{} vs {expected}", b.cached_usd);
    }
    assert!(wrote > 0, "the baseline's cache wrote tokens, which cost nothing");
    // The baseline is dearer with the generic write rate: the listed one really was used.
    let generic = rig(fixed_cfg());
    for i in 0..2u64 {
        generic.t.begin_turn();
        generic.t.turn_started(&TurnStart { user: Sized::new(12_000, 100 + i), pre_turn: None });
        plan(&generic.t, &m, &tools, Sized::new(12_000, 9), None);
        generic.t.call_finished(&obs(&m, "mind", usage(10, 0, 0, 20), 0, None));
        generic.t.assistant_message(&AssistantMessage { parts: vec![AssistantPart::Text(Sized::new(40, 5))] });
        generic.t.end_turn(&TurnOutcome::Completed);
    }
    generic.t.flush();
    let generic_baseline: Vec<f64> =
        raw_calls(&generic.store).iter().filter_map(|c| c.baseline).map(|b| b.cached_usd).collect();
    assert_eq!(generic_baseline.len(), 2);
    assert!(generic_baseline[0] > mind[0].baseline.unwrap().cached_usd);
}

#[test]
fn the_report_names_the_price_source_and_the_list_price_note_and_old_records_keep_their_cost() {
    let r = rig(fixed_cfg());
    r.ledger.lock().unwrap().use_builtin_list_prices(true);
    let small = synthetic(SMALL);
    let glm = synthetic("hf:zai-org/GLM-5.3");
    let unknown = synthetic("hf:x/Mystery");
    let u = usage(1_000_000, 0, 0, 0);
    // Built-in table.
    r.t.call_finished(&obs(&small, "infer", u, 5, None));
    let before = r.t.report(AgathoWindow::Hour);
    let section = |rep: &AgathoReport, model: &str| rep.per_model.iter().find(|m| m.model == model).cloned().unwrap();
    assert_eq!(section(&before, "synthetic:syn:small:text").price_source.as_deref(), Some("built-in 2026-12-01"));
    assert!((before.cost.billed_usd - 0.10).abs() < 1e-12);

    // A live catalogue answer arrives: new price for the same model. The call already
    // recorded keeps the cost it had; the next one uses the live price and says so.
    r.ledger.lock().unwrap().set_listed_pricing(
        small.clone(),
        ModelPricing { input_per_mtok_usd: 0.20, ..listed_small() },
        price_source_live(T0),
    );
    r.t.call_finished(&obs(&small, "infer", u, 5, None));
    r.t.call_finished(&obs(&glm, "infer", u, 5, None));
    r.t.call_finished(&obs(&unknown, "infer", u, 5, None));
    let rep = r.t.report(AgathoWindow::Hour);
    assert!((section(&rep, "synthetic:syn:small:text").billed_usd - (0.10 + 0.20)).abs() < 1e-12);
    assert_eq!(section(&rep, "synthetic:syn:small:text").price_source.as_deref(), Some("live catalogue 2023-11-14"));
    assert_eq!(section(&rep, "synthetic:hf:zai-org/GLM-5.3").price_source.as_deref(), Some("built-in 2026-12-01"));
    assert_eq!(section(&rep, "synthetic:hf:x/Mystery").price_source.as_deref(), Some("default rate"));
    assert!(!section(&rep, "synthetic:hf:x/Mystery").pricing_known);
    assert_eq!(
        rep.cost.price_source.as_deref(),
        Some("built-in 2026-12-01; default rate; live catalogue 2023-11-14")
    );
    assert!(rep.notes.iter().any(|n| n == "prices are the provider's list prices; a subscription may bill differently"));
    assert!(rep.notes.iter().any(|n| n.starts_with("price unknown for synthetic:hf:x/Mystery")));
    // Records written before the field existed read back without a source.
    let old: CallRecord = serde_json::from_str(
        r#"{"ts_ms":1,"model":"m","role":"mind","outcome":"ok","input":1,"cached_read":0,"cache_write":0,"output":1,
            "reasoning":0,"billed_usd":0.5,"pricing_known":true,"ttft_ms":null,"total_ms":1,"est_prompt_tokens":1,
            "make_up":null,"after_rebase":null,"retried":false,"baseline":null}"#,
    )
    .unwrap();
    assert_eq!(old.price_source, "");
    // No call, no note about prices.
    assert!(rig(fixed_cfg()).t.report(AgathoWindow::Hour).notes.iter().all(|n| !n.contains("list prices")));
}

#[tokio::test]
async fn subagent_records_keep_their_own_make_up_and_count_toward_savings() {
    let r = rig(fixed_cfg());
    let m = sonnet();
    let tools = [tool_def()];
    // The mind has a turn with one call, so the savings pair exists.
    r.t.begin_turn();
    r.t.turn_started(&TurnStart { user: Sized::new(1_000, 1), pre_turn: None });
    plan(&r.t, &m, &tools, Sized::new(500, 2), None);
    r.t.call_finished(&obs(&m, "mind", usage(100, 0, 0, 10), 5, None));

    let sub = r.t.for_subagent("worker", "explore", "inspect files", Some("launch")).expect("telemetry observes subagents");
    let sibling = r.t.for_subagent("worker", "coder", "edit files", Some("launch")).unwrap();
    let make_up = |tools_tokens: usize| agd_core::resolve::PlanBreakdown {
        tools: tools_tokens,
        tier0: 20,
        tier1: 30,
        conversation: 40,
        tool_results: 50,
    };
    let planned = |tokens: usize, sub: &Arc<dyn TurnObserver>| {
        sub.call_planned(&CallPlan {
            model: &m,
            breakdown: make_up(tokens),
            prompt_chars: 1_000,
            budget_tokens: 128_000,
            chars_per_token: 4.0,
            rebase_trigger: None,
            midturn: None,
            retried: false,
            full_tools: &tools,
            system: Sized::new(10, 3),
        });
    };
    // Two subagents interleave their plan and call on different tasks: each call must get the
    // make-up its own loop announced.
    let one = {
        let (t, sub) = (Arc::clone(&r.t), Arc::clone(&sub));
        let (m, tools) = (m.clone(), tools.clone());
        async move {
            super::with_subagent_scope(async {
                planned(111, &sub);
                tokio::task::yield_now().await;
                t.call_finished(&obs(&m, "subagent", usage(50, 0, 0, 5), 7, Some(3)));
                sub.tool_finished(&tool_event("s1", "fs_read", 1_000, 400, 3, 77));
                let _ = tools;
            })
            .await
        }
    };
    let two = {
        let (t, sub) = (Arc::clone(&r.t), Arc::clone(&sibling));
        let m = m.clone();
        async move {
            super::with_subagent_scope(async {
                planned(222, &sub);
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;
                t.call_finished(&obs(&m, "subagent", usage(60, 0, 0, 6), 7, Some(3)));
            })
            .await
        }
    };
    tokio::join!(one, two);
    sub.worker_command(Some("python audit.py"));
    assert!(r.t.workers.borrow().active.values().any(|w| w.running_command.as_deref() == Some("python audit.py")));
    sub.worker_command(None);
    assert!(r.t.workers.borrow().active.values().all(|w| w.running_command.is_none()));
    sub.worker_result("Read · a.rs", &[]);
    sibling.worker_result("Wrote · b.rs", &["b.rs".into()]);
    sibling.worker_result("Edited · b.rs", &["b.rs".into()]);
    sibling.worker_finished("failed", "follow-up call failed");
    {
        let runs = r.t.workers.borrow();
        assert_eq!(runs.active.len(), 1);
        let live = runs.active.values().next().unwrap();
        let finished = runs.recent.front().unwrap();
        assert_ne!(live.run_id, finished.run_id);
        assert_eq!(live.id, finished.id);
        assert_eq!(live.origin_tool_call_id.as_deref(), Some("launch"));
        assert_eq!(finished.origin_tool_call_id, live.origin_tool_call_id);
        assert_eq!(live.usage, Some(usage(50, 0, 0, 5)));
        assert_eq!(finished.usage, Some(usage(60, 0, 0, 6)));
        assert_eq!(live.latest_result.as_deref(), Some("Read · a.rs"));
        assert!(live.changed_files.is_empty());
        assert_eq!(finished.changed_files, ["b.rs"]);
        assert_eq!(finished.progress.last().unwrap().detail, "Edited · b.rs");
        assert_eq!(finished.outcome.as_deref(), Some("failed"));
    }
    sub.worker_finished("completed", "review done");
    assert_eq!(r.t.workers.borrow().recent.len(), 2);
    r.t.end_turn(&TurnOutcome::Completed);
    r.t.flush();

    let calls = raw_calls(&r.store);
    let subs: Vec<&CallRecord> = calls.iter().filter(|c| c.role == "subagent").collect();
    assert_eq!(subs.len(), 2);
    let mut tool_tokens: Vec<u64> = subs.iter().map(|c| c.make_up.unwrap().tools).collect();
    tool_tokens.sort_unstable();
    assert_eq!(tool_tokens, vec![111, 222]);
    for c in &subs {
        assert_eq!(c.input, if c.make_up.unwrap().tools == 111 { 50 } else { 60 }, "make-up paired with its own call");
        assert!(c.baseline.is_none());
    }
    // The mind's own record is untouched by the subagents' plans.
    let mind = calls.iter().find(|c| c.role == "mind").unwrap();
    assert_eq!(mind.make_up.unwrap().tools, 100);
    assert!(mind.baseline.is_some());

    let tool_rows: Vec<ToolRecord> = r
        .store
        .scan("raw/tool/", usize::MAX, false)
        .unwrap()
        .into_iter()
        .map(|(_, v)| serde_json::from_slice(&v).unwrap())
        .collect();
    assert_eq!(tool_rows.len(), 1);
    assert_eq!(tool_rows[0].role, "subagent");

    let rep = r.t.report(AgathoWindow::Hour);
    let by_role = |role: &str| rep.cost.by_role.iter().find(|x| x.role == role).map(|x| x.calls);
    assert_eq!((by_role("mind"), by_role("subagent")), (Some(1), Some(2)));
    assert_eq!(rep.quality.tools.iter().find(|t| t.tool == "fs_read").map(|t| t.calls), Some(1));
    // Both workers count once, independently of the parent turn counters.
    assert_eq!((rep.savings.calls, rep.savings.excluded_calls), (3, 0));
    let turn: super::agg::TurnRecord =
        serde_json::from_slice(&r.store.scan("raw/turn/", 1, true).unwrap().last().unwrap().1).unwrap();
    assert_eq!((turn.llm_calls, turn.tool_calls), (1, 0));
    // The baseline saw only the mind's conversation: one user message.
    assert_eq!(r.t.baseline.lock().unwrap().transcript_len(), 1);
}

#[tokio::test]
async fn live_workers_are_distinct_and_removed_on_cancellation() {
    let r = rig(fixed_cfg());
    let first = r.t.for_subagent("alpha", "coder", "edit", None).unwrap();
    let second = r.t.for_subagent("beta", "explore", "inspect", None).unwrap();
    first.assistant_message(&AssistantMessage { parts: vec![tool_use("t", "fs_read", 30)] });
    {
        let workers = r.t.workers.borrow();
        assert_eq!(workers.active.len(), 2);
        let w = workers.active.values().find(|w| w.id == "alpha").unwrap();
        assert_eq!(w.tools, ["fs_read"]);
        assert_eq!(w.task, "edit");
    }
    let task = tokio::spawn(async move {
        let _observer = first;
        std::future::pending::<()>().await;
    });
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(r.t.workers.borrow().active.len(), 1);
    drop(second);
    assert!(r.t.workers.borrow().active.is_empty());
    assert!(r.t.workers.borrow().recent.iter().all(|w| w.outcome.as_deref() == Some("cancelled")));
    for i in 0..(super::RECENT_WORKER_LIMIT + 2) {
        let worker = r.t.for_subagent(&i.to_string(), "explore", "", None).unwrap();
        worker.worker_finished("completed", "done");
    }
    let runs = r.t.workers.borrow();
    assert_eq!(runs.recent.len(), super::RECENT_WORKER_LIMIT);
    assert_eq!(runs.recent.front().unwrap().id, "2");
}

#[test]
fn completed_worker_history_survives_restart_without_entering_metrics() {
    use std::os::unix::fs::PermissionsExt;
    use agd_core::redact::SecretRedactor;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(crate::store_home::WORKER_HISTORY_FILE);
    let r = rig(fixed_cfg());
    r.t.restore_worker_history(path.clone(), &SecretRedactor::new(&[]));
    let first = r.t.for_subagent("worker", "coder", "old assignment", Some("launch")).unwrap();
    first.worker_result("Edited · a.rs", &["a.rs".into()]);
    first.worker_finished("failed", "follow-up failed");
    let last = r.t.for_subagent("worker", "explore", "inspect files", Some("second")).unwrap();
    last.worker_finished("completed", "review done");
    let expected = r.t.workers.borrow().recent.clone();
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(r.store.snapshot().values().all(|v| !String::from_utf8_lossy(v).contains("old assignment")));

    let reopened = rig(fixed_cfg());
    reopened.t.restore_worker_history(path.clone(), &SecretRedactor::new(&[]));
    assert_eq!(reopened.t.workers.borrow().recent, expected);
    let next = reopened.t.for_subagent("worker", "coder", "next", None).unwrap();
    next.worker_finished("completed", "updated");
    let rows = reopened.t.workers.borrow();
    assert!(expected.iter().all(|w| w.run_id != rows.recent.back().unwrap().run_id));
    drop(rows);

    // Reopening applies credentials registered since an earlier session.
    let redacted = rig(fixed_cfg());
    redacted.t.restore_worker_history(path, &SecretRedactor::new(&["old assignment".to_owned()]));
    assert!(!redacted.t.workers.borrow().recent[0].task.contains("old assignment"));
}

#[test]
fn a_call_that_timed_out_is_recorded_with_outcome_timeout_and_no_cost() {
    let r = rig(fixed_cfg());
    let m = sonnet();
    r.t.begin_turn();
    let mut o = obs(&m, "mind", usage(0, 0, 0, 0), 30_000, None);
    o.outcome = CallOutcome::Timeout;
    o.usage = None;
    r.t.call_finished(&o);
    r.t.end_turn(&TurnOutcome::BudgetExhausted);
    r.t.flush();
    let calls = raw_calls(&r.store);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].outcome, "timeout");
    assert_eq!((calls[0].billed_usd, calls[0].input, calls[0].output), (0.0, 0, 0));
    assert_eq!(calls[0].total_ms, 30_000);
    let rep = r.t.report(AgathoWindow::Hour);
    assert_eq!(rep.calls, 1);
    assert_eq!(rep.cost.billed_usd, 0.0);
    // The turn's call count includes it, and it never counts as a savings call.
    assert_eq!(rep.savings.calls, 0);
}

#[test]
fn a_validation_call_is_recorded_under_its_own_role_and_counted_in_the_cost() {
    let r = rig(fixed_cfg());
    let m = sonnet();
    r.t.call_finished(&obs(&m, "validation", usage(40, 0, 0, 1), 120, None));
    let rep = r.t.report(AgathoWindow::Hour);
    let v = rep.cost.by_role.iter().find(|x| x.role == "validation").expect("role validation");
    assert_eq!(v.calls, 1);
    assert!(v.billed_usd > 0.0 && (rep.cost.billed_usd - v.billed_usd).abs() < 1e-15);
    assert_eq!(rep.savings.excluded_calls, 1);
}

/// The second read of an unchanged file is answered with a one-line stub; an ordinary harness
/// would have received the file again. The baseline's transcript grows by the whole file (capped),
/// the real side only by the stub, and the "tool output trimmed" figures describe the stub.
#[test]
fn a_repeated_read_adds_the_full_file_to_the_baseline_and_only_the_stub_to_the_real_side() {
    let file_chars = 20_000usize;
    let stub_chars = 150usize;
    let run = |second: Option<(Sized, Option<Sized>)>| {
        let r = rig(fixed_cfg());
        let m = sonnet();
        let tools = [tool_def()];
        r.t.begin_turn();
        r.t.turn_started(&TurnStart { user: Sized::new(100, 1), pre_turn: None });
        let read = |id: &str, raw: Sized, baseline_full: Option<Sized>| {
            r.t.assistant_message(&AssistantMessage { parts: vec![tool_use(id, "fs_read", 30)] });
            let mut ev = tool_event(id, "fs_read", raw.chars, raw.chars, 0, 7);
            ev.raw = raw;
            ev.baseline_full = baseline_full;
            r.t.tool_finished(&ev);
        };
        plan(&r.t, &m, &tools, Sized::new(100, 2), None);
        r.t.call_finished(&obs(&m, "mind", usage(100, 0, 0, 10), 0, None));
        read("a", Sized::new(file_chars, 11), None);
        plan(&r.t, &m, &tools, Sized::new(100, 2), None);
        r.t.call_finished(&obs(&m, "mind", usage(100, 0, 0, 10), 0, None));
        if let Some((raw, full)) = second {
            read("b", raw, full);
        }
        plan(&r.t, &m, &tools, Sized::new(100, 2), None);
        r.t.call_finished(&obs(&m, "mind", usage(100, 0, 0, 10), 0, None));
        r.t.end_turn(&TurnOutcome::Completed);
        let rep = r.t.report(AgathoWindow::Hour);
        let b = rep.savings.baseline.unwrap();
        (b.linear_uncached_prompt_tokens, rep.context.tool_output_raw_chars, rep.context.tool_output_kept_chars)
    };
    let without = run(None);
    // The stub on the real side; the whole file for the baseline (same text as the first read).
    let stubbed = run(Some((Sized::new(stub_chars, 99), Some(Sized::new(file_chars, 11)))));
    // The stub alone, as the baseline would have counted it before this change.
    let stub_only = run(Some((Sized::new(stub_chars, 99), None)));

    // The baseline's third prompt holds the file twice: 20,000 chars at 4 per token more.
    assert!(stubbed.0 >= without.0 + 5_000, "{} vs {}", stubbed.0, without.0);
    assert!(stubbed.0 > stub_only.0 + 4_000, "{} vs {}", stubbed.0, stub_only.0);
    // The real-side figures describe what really happened: the stub, not the file.
    assert_eq!(stubbed.1, (file_chars + stub_chars) as u64);
    assert_eq!(stubbed.2, (file_chars + stub_chars) as u64);
    assert_eq!((stubbed.1, stubbed.2), (stub_only.1, stub_only.2));
}

#[test]
fn the_baseline_caps_a_repeated_read_at_the_tool_output_cap() {
    let baseline_prompt = |full_chars: usize| {
        let r = rig(fixed_cfg());
        let (m, tools) = (sonnet(), [tool_def()]);
        r.t.begin_turn();
        r.t.turn_started(&TurnStart { user: Sized::new(100, 1), pre_turn: None });
        plan(&r.t, &m, &tools, Sized::new(100, 2), None);
        r.t.call_finished(&obs(&m, "mind", usage(100, 0, 0, 10), 0, None));
        r.t.assistant_message(&AssistantMessage { parts: vec![tool_use("a", "fs_read", 30)] });
        let mut ev = tool_event("a", "fs_read", 150, 150, 0, 7);
        ev.baseline_full = Some(Sized::new(full_chars, 5));
        r.t.tool_finished(&ev);
        plan(&r.t, &m, &tools, Sized::new(100, 2), None);
        r.t.call_finished(&obs(&m, "mind", usage(100, 0, 0, 10), 0, None));
        r.t.end_turn(&TurnOutcome::Completed);
        r.t.report(AgathoWindow::Hour).savings.baseline.unwrap().linear_uncached_prompt_tokens
    };
    // A 100,000-character file counts as the cap, 30,000, no more; a smaller one in full.
    assert_eq!(baseline_prompt(100_000), baseline_prompt(30_000));
    assert!(baseline_prompt(30_000) > baseline_prompt(10_000) + 4_000);
    assert!(super::baseline::assumptions().iter().any(|a| a == "repeated reads counted in full for the baseline"));
}

#[test]
fn malformed_and_repaired_tool_calls_are_counted_per_tool_without_any_text() {
    let r = rig(fixed_cfg());
    let m = sonnet();
    r.t.begin_turn();
    r.t.turn_started(&TurnStart { user: Sized::new(10, 1), pre_turn: None });
    plan(&r.t, &m, &[tool_def()], Sized::new(100, 11), None);
    r.clock.advance(100);
    r.t.call_finished(&obs(&m, "mind", usage(10, 0, 0, 5), 100, None));
    let mut bad = tool_event("a", "folder_open", 120, 120, 0, 1);
    bad.is_error = true;
    bad.args = ArgsIssue::Malformed;
    r.t.tool_finished(&bad);
    let mut bad2 = tool_event("b", "folder_open", 120, 120, 0, 2);
    bad2.is_error = true;
    bad2.args = ArgsIssue::Malformed;
    r.t.tool_finished(&bad2);
    let mut fixed = tool_event("c", "folder_open", 10, 10, 0, 3);
    fixed.args = ArgsIssue::Repaired;
    r.t.tool_finished(&fixed);
    r.t.tool_finished(&tool_event("d", "fs_read", 10, 10, 0, 4));
    r.t.end_turn(&TurnOutcome::Completed);
    r.clock.advance(1_000);

    let rep = r.t.report(AgathoWindow::Hour);
    assert_eq!((rep.quality.malformed_tool_calls, rep.quality.repaired_tool_calls), (2, 1));
    let fo = rep.quality.tools.iter().find(|t| t.tool == "folder_open").unwrap();
    assert_eq!((fo.calls, fo.errors, fo.malformed, fo.repaired), (3, 2, 2, 1));
    let rd = rep.quality.tools.iter().find(|t| t.tool == "fs_read").unwrap();
    assert_eq!((rd.malformed, rd.repaired), (0, 0));
    // Zero counts stay out of the serialised report; the stored rows carry names and numbers only.
    let json = serde_json::to_string(&rd).unwrap();
    assert!(!json.contains("malformed") && !json.contains("repaired"));
    let rows = r.store.scan("raw/tool/", usize::MAX, false).unwrap();
    assert!(rows.iter().any(|(_, v)| String::from_utf8_lossy(v).contains("\"args_issue\":\"malformed\"")));
}

/// A repeated command answered as a delta: the real side keeps the delta (the kept size), the
/// baseline counts the full output, the answers are counted per tool and in the context
/// section, and the count is absent from the wire when zero.
#[test]
fn a_delta_answer_counts_the_full_output_for_the_baseline_and_is_counted_per_tool() {
    let full_chars = 20_000usize;
    let delta_chars = 300usize;
    let run = |delta: bool| {
        let r = rig(fixed_cfg());
        let (m, tools) = (sonnet(), [tool_def()]);
        r.t.begin_turn();
        r.t.turn_started(&TurnStart { user: Sized::new(100, 1), pre_turn: None });
        for (i, id) in ["a", "b"].into_iter().enumerate() {
            plan(&r.t, &m, &tools, Sized::new(100, 2), None);
            r.t.call_finished(&obs(&m, "mind", usage(100, 0, 0, 10), 0, None));
            r.t.assistant_message(&AssistantMessage { parts: vec![tool_use(id, "bash", 30)] });
            let kept = if delta && i == 1 { delta_chars } else { full_chars };
            let mut ev = tool_event(id, "bash", full_chars, kept, 0, 9);
            if delta && i == 1 {
                ev.delta_answer = true;
                ev.baseline_full = Some(Sized::new(full_chars, 9));
            }
            r.t.tool_finished(&ev);
        }
        plan(&r.t, &m, &tools, Sized::new(100, 2), None);
        r.t.call_finished(&obs(&m, "mind", usage(100, 0, 0, 10), 0, None));
        r.t.end_turn(&TurnOutcome::Completed);
        r.t.report(AgathoWindow::Hour)
    };
    let plain = run(false);
    let delta = run(true);
    assert_eq!(delta.context.delta_answers, 1);
    assert_eq!(delta.quality.tools.iter().find(|t| t.tool == "bash").map(|t| t.deltas), Some(1));
    assert_eq!(delta.context.tool_output_raw_chars, 2 * full_chars as u64);
    assert_eq!(delta.context.tool_output_kept_chars, (full_chars + delta_chars) as u64);
    // The baseline sees the same conversation as without the delta.
    assert_eq!(
        delta.savings.baseline.as_ref().unwrap().linear_uncached_prompt_tokens,
        plain.savings.baseline.as_ref().unwrap().linear_uncached_prompt_tokens
    );
    // Numbers only, and absent when zero.
    let json = serde_json::to_string(&plain).unwrap();
    assert!(!json.contains("delta_answers") && !json.contains("deltas"), "{json}");
    assert!(serde_json::to_string(&delta).unwrap().contains("\"delta_answers\":1"));
}
