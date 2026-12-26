//! Apperception (ARCHITECTURE 11): the small decider's interface, its responders and the
//! decision record. The pure parts (the [`Question`] trait, how an answer is resolved, the
//! record's shape) are in `agd_core::apperception`.
//!
//! * [`ask`]: rules first; a [`Responder`] only when the rules are not sure, under a deadline;
//!   the cautious fallback otherwise. Never waits longer than the deadline.
//! * [`RouterModelResponder`]: the one production responder, the router-model call that the
//!   three-tier decider has always made (same prompt, same options, same role label).
//! * [`Apperception`]: the decision record. It holds the user's words (secrets redacted), so it
//!   is **not** telemetry: it lives in its own daemon-owned History of the tenant's store,
//!   which cannot be mounted, listed, recalled or materialised, and is found by
//!   [`SCHEMA_SENTINEL`]. Telemetry only gets numbers (counts, latency, outcome tallies).

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agd_aex::AexBackend;
use agd_core::apperception::{
    Answer, AnswerBy, DecisionOutcome, DecisionRecord, FallbackReason, ModelResult, Prompt,
    Question, resolve,
};
use agd_core::redact::SecretRedactor;
use agd_core::resolve::{PromptPlan, RebaseTrigger, SystemBlock};
use agd_core::schema::{ContentBlock, MessageRole, ProviderId, TaintLevel, TurnOutcome};
use agd_core::wire::WireMessage;
use agd_providers::router::{CallOutcome, CallerRole, ModelRouter};
use agd_providers::types::{GenerateOptions, HttpTransport};
use serde_json::Value;

use crate::config::ApperceptionSettings;
use crate::engine::SharedBackend;
use crate::telemetry::agg::{DecisionAskRecord, DecisionOutcomeRecord};
use crate::telemetry::store::{MS_PER_DAY, MemoryStore};
use crate::telemetry::{Clock, Telemetry};

/// First fact of the apperception History; lets a test find the History's files on disk.
pub const SCHEMA_SENTINEL: &str = "agd-apperception-history-v1";

/// Records kept in memory for decisions whose turn has not ended.
const MAX_PENDING: usize = 64;

/// Most bytes of an export that one IPC answer carries.
pub const EXPORT_MAX_BYTES: usize = 8 * 1024 * 1024;

// ===== asking =========================================================================

/// A responder failed (transport or provider error). The class is a plain word, never a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResponderError(pub &'static str);

/// Boxed future of a responder's answer.
pub type ResponderFuture<'a> =
    Pin<Box<dyn Future<Output = Result<String, ResponderError>> + Send + 'a>>;

/// Something that can answer a [`Prompt`] with a line of text: a hosted cheap model, a local
/// model or a test stub. It answers raw text; the question reads it.
pub trait Responder: Send + Sync {
    /// Named in the record (`by: {"model": id}`).
    fn id(&self) -> String;
    fn respond<'a>(&'a self, prompt: &'a Prompt) -> ResponderFuture<'a>;
    /// The deadline passed and the answer was dropped after `elapsed_ms`.
    fn cancelled(&self, _elapsed_ms: u64) {}
}

fn elapsed_ms(since: std::time::Instant) -> u64 {
    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Ask `q`: the rules answer; when they are not sure the `responder` (if any) is asked, and
/// never waited for longer than `deadline`. Every failure resolves to the cautious choice.
pub async fn ask<Q: Question>(
    q: &Q,
    responder: Option<&dyn Responder>,
    deadline: Duration,
) -> Answer<Q::Choice> {
    let started = std::time::Instant::now();
    let rules = q.rules();
    if rules.confidence_bps >= q.sure_at_bps() {
        return resolve(q, rules, None, elapsed_ms(started));
    }
    let model = match (responder, q.prompt()) {
        (Some(r), Some(prompt)) => match tokio::time::timeout(deadline, r.respond(&prompt)).await {
            Ok(Ok(text)) => ModelResult::Raw { text, id: r.id() },
            Ok(Err(_)) => ModelResult::Error,
            Err(_) => {
                r.cancelled(elapsed_ms(started));
                ModelResult::DeadlineMissed
            }
        },
        _ => ModelResult::NoResponder,
    };
    resolve(q, rules, Some(model), elapsed_ms(started))
}

/// The router-model call of the three-tier decider, as a responder: a non-generating
/// classifier side call (`max_tokens = 64`, `temperature = 0`) under the `decider` role label.
pub struct RouterModelResponder<'a> {
    pub router: &'a ModelRouter,
    pub transport: Option<&'a dyn HttpTransport>,
    pub alias: &'a str,
    pub taint: TaintLevel,
}

impl Responder for RouterModelResponder<'_> {
    fn id(&self) -> String {
        self.alias.to_string()
    }

    fn respond<'a>(&'a self, prompt: &'a Prompt) -> ResponderFuture<'a> {
        Box::pin(async move {
            let plan = PromptPlan {
                tools: Vec::new(),
                system_blocks: vec![SystemBlock {
                    text: prompt.system.clone(),
                    cache_breakpoint: None,
                }],
                messages: vec![WireMessage::new(
                    MessageRole::User,
                    vec![ContentBlock::Text { text: prompt.user.clone() }],
                )],
                estimated_tokens: 0,
                effective_taint: self.taint,
                rebase_trigger: RebaseTrigger::None,
                manifest: String::new(),
                bp1_active: false,
                bp2_active: false,
                bp3_message_index: None,
            };
            let is_local = self
                .router
                .resolve_alias(self.alias)
                .is_ok_and(|(_, model)| model.provider == ProviderId::Local);
            let opts = GenerateOptions {
                max_output_tokens: 64,
                temperature: Some(0.0),
                reasoning_effort: Some(if is_local { "none" } else { "low" }.to_string()),
                timeout_ms: 15_000,
                ..GenerateOptions::default()
            };
            let result = agd_providers::router::with_call_label("decider", async {
                match self.transport {
                    Some(t) => {
                        self.router
                            .generate_with_transport(
                                t,
                                self.alias,
                                CallerRole::SideCallOrSubagent,
                                &plan,
                                &opts,
                                &mut |_| {},
                            )
                            .await
                    }
                    None => {
                        self.router
                            .generate(
                                self.alias,
                                CallerRole::SideCallOrSubagent,
                                &plan,
                                &opts,
                                &mut |_| {},
                            )
                            .await
                    }
                }
            })
            .await;
            match result {
                Ok(resp) => Ok(resp
                    .blocks
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n")),
                Err(_) => Err(ResponderError("provider")),
            }
        })
    }

    fn cancelled(&self, elapsed_ms: u64) {
        // A call dropped at the deadline is still a call: it is reported like the engine's
        // calls that a wall-clock budget cancelled.
        if let Ok((_, model)) = self.router.resolve_alias(self.alias) {
            self.router.record_external_call(
                &model,
                CallerRole::SideCallOrSubagent,
                "decider",
                CallOutcome::Timeout,
                None,
                elapsed_ms,
                None,
                0,
            );
        }
    }
}

/// Zero-LLM-token Tier-2 routing responder backed by `aessence_conceptd` (`0 MB` VRAM, `<2 ms`).
pub struct ConceptBridgeResponder {
    pub config: crate::concept_bridge::ConceptBridgeConfig,
    pub timeout_ms: u64,
}

impl Responder for ConceptBridgeResponder {
    fn id(&self) -> String {
        "aessence_conceptd".to_string()
    }

    fn respond<'a>(&'a self, prompt: &'a Prompt) -> ResponderFuture<'a> {
        Box::pin(async move {
            let reply = crate::concept_bridge::eval_turn_with_context_async(
                &self.config,
                &prompt.user,
                &crate::concept_bridge::TurnEvalContext::default(),
                self.timeout_ms,
            )
            .await
            .ok_or(ResponderError("conceptd_unavailable"))?;
            let max_p = reply.probs.iter().copied().fold(0.0_f64, f64::max);
            let conf_bps = (max_p.clamp(0.0, 1.0) * 10_000.0).round() as u16;
            let (tier, strategy) = if reply.should_escalate || reply.clash_prob >= 0.35 {
                ("deep", "batch")
            } else if max_p >= 0.85 && reply.verdict.eq_ignore_ascii_case("yes") {
                ("fast", "inline")
            } else {
                ("standard", "batch")
            };
            Ok(format!(
                "{{\"tier\":\"{tier}\",\"strategy\":\"{strategy}\",\"mounts\":[],\"tools\":[],\"conf\":{conf_bps}}}"
            ))
        })
    }
}

// ===== the record's store ================================================================

/// Key-value access to the apperception History (same shape as the telemetry store; a
/// different History).
pub trait RecordStore: Send + Sync {
    fn put(&self, facts: &[(String, Vec<u8>)]) -> Result<(), String>;
    fn scan(&self, prefix: &str, limit: usize, newest: bool) -> Result<Vec<(String, Vec<u8>)>, String>;
    fn eject_range(&self, lo: &str, hi: &str) -> Result<(), String>;
}

/// The tenant's store, apperception History.
pub struct AexRecordStore(pub SharedBackend<AexBackend>);

impl RecordStore for AexRecordStore {
    fn put(&self, facts: &[(String, Vec<u8>)]) -> Result<(), String> {
        let g = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
        g.apperception_put(facts).map_err(|e| e.to_string())
    }

    fn scan(&self, prefix: &str, limit: usize, newest: bool) -> Result<Vec<(String, Vec<u8>)>, String> {
        let g = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
        g.apperception_scan(prefix, limit, newest).map_err(|e| e.to_string())
    }

    fn eject_range(&self, lo: &str, hi: &str) -> Result<(), String> {
        let g = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
        g.apperception_eject_range(lo, hi).map_err(|e| e.to_string())
    }
}

/// In-memory store for tests (the telemetry [`MemoryStore`], with its failure switch).
impl RecordStore for Arc<MemoryStore> {
    fn put(&self, facts: &[(String, Vec<u8>)]) -> Result<(), String> {
        crate::telemetry::store::TelemetryStore::put(&**self, facts)
    }
    fn scan(&self, prefix: &str, limit: usize, newest: bool) -> Result<Vec<(String, Vec<u8>)>, String> {
        crate::telemetry::store::TelemetryStore::scan(&**self, prefix, limit, newest)
    }
    fn eject_range(&self, lo: &str, hi: &str) -> Result<(), String> {
        crate::telemetry::store::TelemetryStore::eject_range(&**self, lo, hi)
    }
}

// ===== the recorder ======================================================================

/// Identifies one recorded decision until its turn ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionId(String);

struct Pending {
    record: DecisionRecord,
    /// Telemetry's numbers for the ask, held back until the turn id is known.
    ask: Option<DecisionAskRecord>,
}

#[derive(Default)]
struct State {
    seq: u64,
    pending: BTreeMap<String, Pending>,
    schema_written: bool,
    last_prune_ms: Option<u64>,
}

/// The decision recorder. Cheap to share: wrap in an [`Arc`]. Never fails a turn: store errors
/// are counted (see [`Self::error_count`]) and nothing else.
pub struct Apperception {
    store: Arc<dyn RecordStore>,
    clock: Arc<dyn Clock>,
    cfg: ApperceptionSettings,
    redactor: SecretRedactor,
    telemetry: Option<Arc<Telemetry>>,
    boot: u32,
    state: Mutex<State>,
    errors: AtomicU64,
}

impl Apperception {
    pub fn new(
        store: Arc<dyn RecordStore>,
        clock: Arc<dyn Clock>,
        cfg: ApperceptionSettings,
        redactor: SecretRedactor,
        telemetry: Option<Arc<Telemetry>>,
    ) -> Arc<Self> {
        let now = clock.now_ms();
        let me = Arc::new(Self {
            store,
            clock,
            cfg,
            redactor,
            telemetry,
            boot: (now as u32) ^ std::process::id().rotate_left(16),
            state: Mutex::new(State::default()),
            errors: AtomicU64::new(0),
        });
        me.prune_if_due();
        me
    }

    pub fn settings(&self) -> &ApperceptionSettings {
        &self.cfg
    }

    /// Store errors so far.
    pub fn error_count(&self) -> u64 {
        self.errors.load(Ordering::SeqCst)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn redact_value(&self, v: &Value) -> Value {
        match v {
            Value::String(s) => Value::String(self.redactor.redact(s).text),
            Value::Array(a) => Value::Array(a.iter().map(|x| self.redact_value(x)).collect()),
            Value::Object(o) => {
                Value::Object(o.iter().map(|(k, x)| (k.clone(), self.redact_value(x))).collect())
            }
            other => other.clone(),
        }
    }

    fn write(&self, record: &DecisionRecord) {
        if !self.cfg.record {
            return;
        }
        let Ok(bytes) = serde_json::to_vec(record) else {
            self.errors.fetch_add(1, Ordering::SeqCst);
            return;
        };
        let mut facts = Vec::with_capacity(2);
        {
            let st = self.lock();
            if !st.schema_written {
                facts.push(("meta/schema".to_string(), SCHEMA_SENTINEL.as_bytes().to_vec()));
            }
        }
        facts.push((format!("rec/{}", record.id), bytes));
        match self.store.put(&facts) {
            Ok(()) => self.lock().schema_written = true,
            Err(_) => {
                self.errors.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    /// Record an answered question. `belongs_to_turn`: the decision starts a turn, and its
    /// turn id and outcome are filled in by [`Self::attach_turn`] and [`Self::finish_turn`].
    /// Returns the id to do that with. With recording switched off nothing is stored, but
    /// telemetry still gets its numbers.
    pub fn note<Q: Question>(
        &self,
        q: &Q,
        answer: &Answer<Q::Choice>,
        belongs_to_turn: bool,
    ) -> DecisionId {
        let now = self.clock.now_ms();
        let id = {
            let mut st = self.lock();
            st.seq += 1;
            format!("{now:016}-{:08x}{:06}", self.boot, st.seq)
        };
        let record = DecisionRecord {
            id: id.clone(),
            ts_ms: now,
            kind: q.kind().to_string(),
            inputs: self.redact_value(&q.record_inputs()),
            options: q.record_options(),
            answer: self.redact_value(&q.record_choice(&answer.choice)),
            by: answer.by.clone(),
            confidence_bps: answer.confidence_bps,
            latency_ms: answer.latency_ms,
            turn_id: None,
            outcome: None,
        };
        let ask = DecisionAskRecord {
            ts_ms: now,
            turn_id: None,
            kind: record.kind.clone(),
            by: answer.by.class().to_string(),
            deadline_missed: answer.by == AnswerBy::Fallback(FallbackReason::DeadlineMissed),
            latency_ms: answer.latency_ms,
        };
        self.write(&record);
        let mut pending_ask = Some(ask);
        if !belongs_to_turn {
            if let (Some(t), Some(ask)) = (&self.telemetry, pending_ask.take()) {
                t.note_decision(ask);
            }
            return DecisionId(id);
        }
        let mut st = self.lock();
        st.pending.insert(id.clone(), Pending { record, ask: pending_ask });
        while st.pending.len() > MAX_PENDING {
            let Some(oldest) = st.pending.keys().next().cloned() else { break };
            if let Some(p) = st.pending.remove(&oldest)
                && let (Some(t), Some(ask)) = (&self.telemetry, p.ask)
            {
                t.note_decision(ask);
            }
        }
        DecisionId(id)
    }

    /// The decision started turn `turn_id` (telemetry's turn id).
    pub fn attach_turn(&self, id: &DecisionId, turn_id: u64) {
        let (record, ask) = {
            let mut st = self.lock();
            let Some(p) = st.pending.get_mut(&id.0) else { return };
            p.record.turn_id = Some(turn_id);
            (p.record.clone(), p.ask.take())
        };
        self.write(&record);
        if let (Some(t), Some(mut ask)) = (&self.telemetry, ask) {
            ask.turn_id = Some(turn_id);
            t.note_decision(ask);
        }
    }

    /// The turn the decision started ended: fill in the outcome.
    pub fn finish_turn(&self, id: &DecisionId, outcome: DecisionOutcome) {
        let Some(mut p) = self.lock().pending.remove(&id.0) else { return };
        if let (Some(t), Some(ask)) = (&self.telemetry, p.ask.take()) {
            t.note_decision(ask);
        }
        if let Some(t) = &self.telemetry {
            t.note_decision_outcome(DecisionOutcomeRecord {
                ts_ms: outcome.ts_ms,
                turn_id: p.record.turn_id,
                kind: p.record.kind.clone(),
                turn_outcome: outcome.turn_outcome.clone(),
                tool_errors: outcome.tool_errors,
                stop_blocked: outcome.stop_blocked,
                interventions: outcome.interventions,
                rerun: outcome.rerun,
                escalated: outcome.escalated,
            });
        }
        p.record.outcome = Some(outcome);
        self.write(&p.record);
    }

    /// The outcome of a turn, as the record stores it.
    pub fn outcome_of(
        &self,
        outcome: &TurnOutcome,
        tool_errors: u64,
        stop_blocked: u64,
        interventions: u64,
    ) -> DecisionOutcome {
        DecisionOutcome {
            ts_ms: self.clock.now_ms(),
            turn_outcome: turn_outcome_label(outcome).to_string(),
            tool_errors,
            stop_blocked,
            interventions,
            rerun: stop_blocked > 0,
            escalated: false,
        }
    }

    // ----- retention ---------------------------------------------------------------------

    /// Drop records past the retention from the readable present, at most once a day.
    pub fn prune_if_due(&self) {
        let now = self.clock.now_ms();
        {
            let mut st = self.lock();
            if st.last_prune_ms.is_some_and(|l| now.saturating_sub(l) < MS_PER_DAY) {
                return;
            }
            st.last_prune_ms = Some(now);
        }
        self.prune(now);
    }

    /// Drop records older than the retention at `now_ms`.
    pub fn prune(&self, now_ms: u64) {
        let cutoff = now_ms.saturating_sub(self.cfg.record_retention_days.saturating_mul(MS_PER_DAY));
        if self.store.eject_range("rec/", &format!("rec/{cutoff:016}")).is_err() {
            self.errors.fetch_add(1, Ordering::SeqCst);
        }
    }

    // ----- reading -----------------------------------------------------------------------

    /// The records, oldest first, optionally of one `kind` and from the last `since_days` days.
    pub fn records(&self, kind: Option<&str>, since_days: Option<u64>) -> Vec<DecisionRecord> {
        let cutoff = since_days
            .map(|d| self.clock.now_ms().saturating_sub(d.saturating_mul(MS_PER_DAY)));
        let rows = match self.store.scan("rec/", usize::MAX, false) {
            Ok(r) => r,
            Err(_) => {
                self.errors.fetch_add(1, Ordering::SeqCst);
                return Vec::new();
            }
        };
        rows.into_iter()
            .filter_map(|(_, v)| serde_json::from_slice::<DecisionRecord>(&v).ok())
            .filter(|r| kind.is_none_or(|k| r.kind == k))
            .filter(|r| cutoff.is_none_or(|c| r.ts_ms >= c))
            .collect()
    }

    /// The records as JSON lines (one object per record), cut at [`EXPORT_MAX_BYTES`]; the
    /// flag is true when records were left out.
    pub fn export_lines(&self, kind: Option<&str>, since_days: Option<u64>) -> (Vec<String>, bool) {
        let mut out = Vec::new();
        let mut bytes = 0usize;
        for r in self.records(kind, since_days) {
            let Ok(line) = serde_json::to_string(&r) else { continue };
            bytes += line.len() + 1;
            if bytes > EXPORT_MAX_BYTES {
                return (out, true);
            }
            out.push(line);
        }
        (out, false)
    }

    /// `(kind, records, records with an outcome)`, by kind.
    pub fn stats(&self) -> Vec<(String, u64, u64)> {
        let mut by: BTreeMap<String, (u64, u64)> = BTreeMap::new();
        for r in self.records(None, None) {
            let e = by.entry(r.kind).or_default();
            e.0 += 1;
            e.1 += u64::from(r.outcome.is_some());
        }
        by.into_iter().map(|(k, (n, o))| (k, n, o)).collect()
    }
}

/// How a turn ended, in the words the record and telemetry use.
pub fn turn_outcome_label(outcome: &TurnOutcome) -> &'static str {
    match outcome {
        TurnOutcome::Completed => "completed",
        TurnOutcome::BlockedByStop { .. } => "blocked",
        TurnOutcome::CancelledBySteer => "cancelled",
        TurnOutcome::BudgetExhausted => "budget_exhausted",
        TurnOutcome::InterruptedByCrash => "failed",
    }
}

#[cfg(test)]
mod tests;
