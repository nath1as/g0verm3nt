use std::sync::atomic::{AtomicUsize, Ordering};

use agd_core::apperception::{
    AnswerBy, DecisionOutcome, FallbackReason, IsCommandQuestion, KIND_IS_COMMAND, KIND_ROUTE,
};
use agd_core::decider::{
    DeciderInput, EpistemologicalGate, RouteQuestion, RoutingDecision, StaticDecider,
    Tier2ClassifierPrompt,
};

use super::*;
use crate::telemetry::{ManualClock, TelemetryConfig};

// ----- a scripted responder ------------------------------------------------------------

struct Stub {
    reply: Result<String, &'static str>,
    delay: Duration,
    calls: AtomicUsize,
    cancelled: AtomicUsize,
}

impl Stub {
    fn new(reply: Result<&str, &'static str>) -> Self {
        Self {
            reply: reply.map(str::to_string),
            delay: Duration::ZERO,
            calls: AtomicUsize::new(0),
            cancelled: AtomicUsize::new(0),
        }
    }

    fn slow(delay: Duration) -> Self {
        Self { delay, ..Self::new(Ok("{}")) }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Responder for Stub {
    fn id(&self) -> String {
        "stub".to_string()
    }

    fn respond<'a>(&'a self, _prompt: &'a Prompt) -> ResponderFuture<'a> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            self.reply.clone().map_err(ResponderError)
        })
    }

    fn cancelled(&self, _elapsed_ms: u64) {
        self.cancelled.fetch_add(1, Ordering::SeqCst);
    }
}

fn input(text: &str) -> DeciderInput {
    DeciderInput {
        user_text: text.to_string(),
        effective_taint: TaintLevel::TrustedUser,
        mounted_shards: vec!["project:a".into()],
        recall_candidates: vec![("topic:rust".into(), 8_000), ("project:a".into(), 9_000)],
        estimated_context_tokens: 0,
    }
}

// ----- no behaviour change -------------------------------------------------------------

/// The three-tier decider exactly as `run_three_tier_decider` had it before the decision
/// moved onto the apperception interface: tier 1, then the classifier answer only when the
/// rules flagged the prompt and a router model exists (`reply` is `None` without one), then
/// the gate. Returns the decision and whether the classifier was called.
fn reference_decide(
    input: &DeciderInput,
    reply: Option<&Result<String, &'static str>>,
) -> (RoutingDecision, bool) {
    let mut candidate = StaticDecider::evaluate(input);
    let mut called = false;
    if candidate.needs_tier2_probe
        && let Some(reply) = reply
    {
        called = true;
        if let Ok(raw) = reply
            && let Some(parsed) = Tier2ClassifierPrompt::parse_tier2_choice(raw, &candidate)
        {
            candidate = parsed;
        }
    }
    (EpistemologicalGate::apply(input, candidate), called)
}

fn long_prompt() -> String {
    "Please look at how the session handling and the cache layer interact, and tell me whether \
     the retry logic in the client is still needed now that the server deduplicates requests."
        .to_string()
}

fn prompts() -> Vec<String> {
    let mut v: Vec<String> = [
        "hi",
        "what time is it",
        "status?",
        "run the swarm on this",
        "use parallel workers to check every module",
        "explore the architecture of this repo",
        "audit entire codebase for unsafe",
        "deep security audit of src/auth.rs",
        "redesign the cache and prove it correct",
        "fix the failing test in src/lib.rs",
        "fix bug in a.rs b.rs c.rs",
        "bugs in src/a.rs src/b.rs src/c.rs src/d.rs",
        "schedule a reminder every morning",
        "use preview_edit on src/main.rs speculative change",
        "explain src/x.rs",
        "compare src/a.rs and src/b.rs and src/c.rs and src/d.rs and src/e.rs",
        "swarm please check src/a.rs",
        "explore architecture of src/a.rs",
        "",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();
    v.push(long_prompt());
    v.push(format!("{} {}", long_prompt(), long_prompt()));
    v.push(format!("{} in src/one.rs", long_prompt()));
    v.push("x".repeat(500));
    v
}

fn replies() -> Vec<Option<Result<String, &'static str>>> {
    vec![
        None,
        Some(Ok(r#"{"tier":"deep","strategy":"explore","mounts":["topic:rust"],"tools":["swarm_run"],"conf":9000}"#.into())),
        Some(Ok(r#"{"tier":"fast","strategy":"inline","conf":9500}"#.into())),
        Some(Ok("```json\n{\"tier\":\"standard\",\"strategy\":\"swarm\",\"tools\":[\"swarm_run\",\"intention_set\"],\"conf\":7000}\n```".into())),
        Some(Ok(r#"{"tier":"fast","strategy":"inline","conf":3000}"#.into())),
        Some(Ok(r#"{"tier":"fast","strategy":"batch"}"#.into())),
        Some(Ok(r#"{"tier":"huge","strategy":"inline","conf":9000}"#.into())),
        Some(Ok("I think this is a hard one".into())),
        Some(Ok(String::new())),
        Some(Err("provider")),
    ]
}

#[tokio::test]
async fn the_route_question_decides_exactly_as_the_three_tier_decider_did() {
    let mut compared = 0;
    let mut classifier_calls = 0;
    for taint in [TaintLevel::TrustedUser, TaintLevel::UntrustedExternal] {
        for text in prompts() {
            for reply in replies() {
                let mut inp = input(&text);
                inp.effective_taint = taint;
                let (expected, expected_called) = reference_decide(&inp, reply.as_ref());

                let stub = reply.as_ref().map(|r| Stub::new(r.as_deref().map_err(|e| *e)));
                let q = RouteQuestion { input: inp };
                let answer = ask(
                    &q,
                    stub.as_ref().map(|s| s as &dyn Responder),
                    Duration::from_secs(5),
                )
                .await;

                assert_eq!(answer.choice, expected, "{text:?} {reply:?} {taint:?}");
                assert_eq!(
                    stub.as_ref().map_or(0, Stub::calls),
                    usize::from(expected_called),
                    "the classifier is asked exactly when it was before: {text:?}"
                );
                classifier_calls += usize::from(expected_called);
                compared += 1;
            }
        }
    }
    assert!(compared >= 2 * 20 * 10);
    assert!(classifier_calls > 40, "the table exercises the classifier path");
}

#[tokio::test]
async fn the_rules_confident_path_never_calls_the_responder() {
    let stub = Stub::new(Ok(r#"{"tier":"deep","strategy":"swarm","conf":9999}"#));
    for text in ["hi", "run the swarm", "fix the failing test", "explore the architecture"] {
        let q = RouteQuestion { input: input(text) };
        let a = ask(&q, Some(&stub), Duration::from_secs(5)).await;
        assert_eq!(a.by, AnswerBy::Rules, "{text}");
    }
    assert_eq!(stub.calls(), 0);
}

#[tokio::test]
async fn an_ambiguous_prompt_asks_the_responder_and_the_answer_is_attributed_to_it() {
    let stub = Stub::new(Ok(r#"{"tier":"deep","strategy":"explore","conf":9000}"#));
    let q = RouteQuestion { input: input(&long_prompt()) };
    let a = ask(&q, Some(&stub), Duration::from_secs(5)).await;
    assert_eq!(a.by, AnswerBy::Model("stub".into()));
    assert_eq!(a.confidence_bps, 9_000);
    assert_eq!(stub.calls(), 1);
}

#[tokio::test]
async fn a_responder_that_misses_the_deadline_gives_the_cautious_choice_without_delaying_the_turn() {
    let stub = Stub::slow(Duration::from_secs(60));
    let q = RouteQuestion { input: input(&long_prompt()) };
    let started = std::time::Instant::now();
    let a = ask(&q, Some(&stub), Duration::from_millis(100)).await;
    let waited = started.elapsed();
    assert!(waited < Duration::from_secs(5), "waited {waited:?}: the deadline, not the responder");
    assert!(a.latency_ms < 5_000);
    assert_eq!(a.by, AnswerBy::Fallback(FallbackReason::DeadlineMissed));
    // The cautious choice: standard tier, edit and verify.
    let (expected, _) = reference_decide(&q.input, None);
    assert_eq!(a.choice, expected);
    assert_eq!(a.choice.strategy, agd_core::decider::ExecutionStrategy::BatchEditVerify);
    assert_eq!(a.choice.model_tier, agd_core::decider::ModelTierChoice::Standard);
    assert_eq!(stub.cancelled.load(Ordering::SeqCst), 1, "the dropped call is reported");
}

#[tokio::test]
async fn a_malformed_or_failed_responder_gives_the_cautious_choice() {
    let q = RouteQuestion { input: input(&long_prompt()) };
    let (expected, _) = reference_decide(&q.input, None);
    for (reply, why) in [
        (Ok("not json at all"), FallbackReason::Malformed),
        (Ok(r#"{"tier":"enormous","strategy":"inline"}"#), FallbackReason::Malformed),
        (Err("provider"), FallbackReason::ResponderError),
    ] {
        let stub = Stub::new(reply);
        let a = ask(&q, Some(&stub), Duration::from_secs(5)).await;
        assert_eq!(a.by, AnswerBy::Fallback(why));
        assert_eq!(a.choice, expected);
    }
    // No responder at all.
    let a = ask(&q, None, Duration::from_secs(5)).await;
    assert_eq!(a.by, AnswerBy::Fallback(FallbackReason::NoResponder));
    assert_eq!(a.choice, expected);
}

#[tokio::test]
async fn is_command_is_answered_by_rules_and_never_asks_a_responder() {
    let stub = Stub::new(Ok("{}"));
    let q = IsCommandQuestion { text: "please show the agatho report".into() };
    let a = ask(&q, Some(&stub), Duration::from_secs(1)).await;
    assert_eq!(a.by, AnswerBy::Rules);
    assert_eq!(a.choice.map(|c| c.name), Some("/agatho".to_string()));
    let q = IsCommandQuestion { text: "use model".into() };
    let a = ask(&q, Some(&stub), Duration::from_secs(1)).await;
    assert_eq!(a.choice, None, "unsure resolves to none");
    assert_eq!(stub.calls(), 0, "a question without a prompt has no responder to ask");
}

// ----- the record ----------------------------------------------------------------------

fn recorder(
    cfg: ApperceptionSettings,
    secrets: &[String],
) -> (Arc<Apperception>, Arc<MemoryStore>, Arc<ManualClock>, Arc<Telemetry>, Arc<MemoryStore>) {
    let clock = ManualClock::new(1_800_000_000_000);
    let record_store = MemoryStore::new();
    let tele_store = MemoryStore::new();
    let telemetry = Telemetry::open(
        tele_store.clone(),
        clock.clone(),
        Arc::new(Mutex::new(agd_core::pricing::CostLedger::new())),
        TelemetryConfig::default(),
    );
    let rec = Apperception::new(
        Arc::new(record_store.clone()),
        clock.clone(),
        cfg,
        SecretRedactor::new(secrets),
        Some(Arc::clone(&telemetry)),
    );
    (rec, record_store, clock, telemetry, tele_store)
}

async fn route(rec: &Apperception, text: &str) -> DecisionId {
    let q = RouteQuestion { input: input(text) };
    let a = ask(&q, None, Duration::ZERO).await;
    rec.note(&q, &a, true)
}

fn outcome(rec: &Apperception, turn: &TurnOutcome) -> DecisionOutcome {
    rec.outcome_of(turn, 2, 1, 1)
}

#[tokio::test]
async fn the_record_holds_the_question_the_answer_and_who_gave_it_with_secrets_redacted() {
    let secret = "hunter2-hunter2-hunter2".to_string();
    let (rec, store, ..) = recorder(ApperceptionSettings::default(), &[secret.clone()]);
    route(&rec, &format!("{} deploy with password {secret} and key sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789", long_prompt())).await;

    let all = store.snapshot();
    assert_eq!(all.get("meta/schema").map(Vec::as_slice), Some(SCHEMA_SENTINEL.as_bytes()));
    let text = all.values().map(|v| String::from_utf8_lossy(v).into_owned()).collect::<String>();
    assert!(!text.contains(&secret), "{text}");
    assert!(!text.contains("abcdefghijklmnopqrstuvwxyz0123456789"), "{text}");

    let records = rec.records(None, None);
    assert_eq!(records.len(), 1);
    let r = &records[0];
    assert_eq!(r.kind, KIND_ROUTE);
    assert!(r.inputs["request"].as_str().unwrap().contains("deploy with password"));
    assert!(!r.inputs["request"].as_str().unwrap().contains(&secret));
    assert_eq!(r.options["tier"], serde_json::json!(["fast", "standard", "deep"]));
    assert_eq!(r.by, AnswerBy::Fallback(FallbackReason::NoResponder));
    assert!(r.outcome.is_none() && r.turn_id.is_none());
    assert!(r.answer["strategy"].is_string());
}

#[tokio::test]
async fn the_outcome_is_filled_in_when_the_turn_ends() {
    let (rec, _, clock, ..) = recorder(ApperceptionSettings::default(), &[]);
    let id = route(&rec, "fix the failing test in src/lib.rs").await;
    rec.attach_turn(&id, 41);
    assert_eq!(rec.records(None, None)[0].turn_id, Some(41));
    assert!(rec.records(None, None)[0].outcome.is_none());
    clock.advance(5_000);
    rec.finish_turn(&id, outcome(&rec, &TurnOutcome::Completed));

    let records = rec.records(None, None);
    assert_eq!(records.len(), 1, "the record is rewritten, not duplicated");
    let o = records[0].outcome.clone().expect("outcome");
    assert_eq!(
        (o.turn_outcome.as_str(), o.tool_errors, o.stop_blocked, o.interventions, o.rerun, o.escalated),
        ("completed", 2, 1, 1, true, false)
    );
    assert_eq!(rec.stats(), vec![(KIND_ROUTE.to_string(), 1, 1)]);
}

#[tokio::test]
async fn retention_drops_old_records_and_keeps_recent_ones() {
    let (rec, _, clock, ..) = recorder(
        ApperceptionSettings { record_retention_days: 30, ..ApperceptionSettings::default() },
        &[],
    );
    route(&rec, "old request").await;
    clock.advance(31 * MS_PER_DAY);
    route(&rec, "recent request").await;
    rec.prune(clock.now_ms());
    let kept = rec.records(None, None);
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].inputs["request"], "recent request");
    // The default is 180 days.
    assert_eq!(ApperceptionSettings::default().record_retention_days, 180);
}

#[tokio::test]
async fn the_switch_turns_recording_off_but_telemetry_still_counts() {
    let (rec, store, _, telemetry, _) = recorder(
        ApperceptionSettings { record: false, ..ApperceptionSettings::default() },
        &[],
    );
    let id = route(&rec, "anything").await;
    rec.attach_turn(&id, 1);
    rec.finish_turn(&id, outcome(&rec, &TurnOutcome::Completed));
    assert!(store.snapshot().is_empty(), "nothing is written with record = false");
    assert!(rec.records(None, None).is_empty());
    let report = telemetry.report(agd_proto::AgathoWindow::All);
    assert_eq!(report.apperception.len(), 1);
    assert_eq!(report.apperception[0].asked, 1);
    assert!(ApperceptionSettings::default().record, "on by default");
}

#[tokio::test]
async fn a_failing_store_never_fails_the_decision() {
    let (rec, store, ..) = recorder(ApperceptionSettings::default(), &[]);
    store.set_failing(true);
    let id = route(&rec, "anything").await;
    rec.attach_turn(&id, 1);
    rec.finish_turn(&id, outcome(&rec, &TurnOutcome::Completed));
    assert!(rec.error_count() >= 1);
}

#[tokio::test]
async fn the_export_is_one_json_object_per_line_filtered_by_kind_and_age() {
    let (rec, _, clock, ..) = recorder(ApperceptionSettings::default(), &[]);
    let id = route(&rec, &long_prompt()).await;
    rec.attach_turn(&id, 3);
    rec.finish_turn(&id, outcome(&rec, &TurnOutcome::Completed));
    clock.advance(10 * MS_PER_DAY);
    let q = IsCommandQuestion { text: "show the agatho report".into() };
    let a = ask(&q, None, Duration::ZERO).await;
    rec.note(&q, &a, false);

    let (lines, truncated) = rec.export_lines(None, None);
    assert!(!truncated);
    assert_eq!(lines.len(), 2);
    let first: Value = serde_json::from_str(&lines[0]).unwrap();
    for key in ["id", "ts_ms", "kind", "inputs", "options", "answer", "by", "confidence_bps", "latency_ms", "turn_id", "outcome"] {
        assert!(first.get(key).is_some(), "{key} in {first}");
    }
    assert_eq!(first["by"], serde_json::json!({ "fallback": "no_responder" }));
    assert_eq!(first["turn_id"], 3);
    assert_eq!(first["outcome"]["turn_outcome"], "completed");
}

#[tokio::test]
async fn export_filters_by_kind_and_by_age() {
    let (rec, _, clock, ..) = recorder(ApperceptionSettings::default(), &[]);
    route(&rec, "old route").await;
    clock.advance(10 * MS_PER_DAY);
    let q = IsCommandQuestion { text: "show the agatho report".into() };
    let a = ask(&q, None, Duration::ZERO).await;
    rec.note(&q, &a, false);
    assert_eq!(rec.export_lines(Some(KIND_IS_COMMAND), None).0.len(), 1);
    assert_eq!(rec.export_lines(Some(KIND_ROUTE), None).0.len(), 1);
    assert_eq!(rec.export_lines(None, Some(5)).0.len(), 1, "the route is 10 days old");
    assert_eq!(rec.export_lines(Some("nope"), None).0.len(), 0);
    let line: Value = serde_json::from_str(&rec.export_lines(Some(KIND_IS_COMMAND), None).0[0]).unwrap();
    assert_eq!(line["answer"]["name"], "/agatho");
    assert_eq!(line["by"], "rules");
}

// ----- telemetry gets numbers only -----------------------------------------------------

#[tokio::test]
async fn telemetry_counts_by_kind_and_never_holds_the_words() {
    let (rec, record_store, _, telemetry, tele_store) = recorder(ApperceptionSettings::default(), &[]);
    let marker = "ZEBRA-MARKER-8841";
    for (i, text) in ["hi", "run the swarm", &format!("{marker} {}", long_prompt())].iter().enumerate() {
        let id = route(&rec, text).await;
        rec.attach_turn(&id, i as u64 + 1);
        let turn = if i == 1 { TurnOutcome::BudgetExhausted } else { TurnOutcome::Completed };
        rec.finish_turn(&id, outcome(&rec, &turn));
    }
    let stub = Stub::slow(Duration::from_secs(60));
    let q = RouteQuestion { input: input(&long_prompt()) };
    let a = ask(&q, Some(&stub), Duration::from_millis(100)).await;
    rec.note(&q, &a, false);

    let report = telemetry.report(agd_proto::AgathoWindow::All);
    let d = report.apperception.iter().find(|d| d.kind == KIND_ROUTE).expect("route section");
    assert_eq!((d.asked, d.by_rules, d.by_model, d.by_fallback, d.deadline_misses), (4, 2, 0, 2, 1));
    assert_eq!((d.outcomes, d.completed, d.with_tool_errors, d.with_stop_blocked, d.with_interventions, d.reruns), (3, 2, 3, 3, 3, 3));
    assert!(d.latency_median_ms.is_some() && d.latency_p95_ms.is_some());

    let telemetry_text = tele_store
        .snapshot()
        .values()
        .map(|v| String::from_utf8_lossy(v).into_owned())
        .collect::<String>();
    assert!(!telemetry_text.contains(marker));
    assert!(!telemetry_text.contains("request"), "no field of the record's inputs: {telemetry_text}");
    let record_text = record_store
        .snapshot()
        .values()
        .map(|v| String::from_utf8_lossy(v).into_owned())
        .collect::<String>();
    assert!(record_text.contains(marker), "the record keeps the user's words");
    // The report as a whole carries no words either.
    assert!(!serde_json::to_string(&report).unwrap().contains(marker));
}
