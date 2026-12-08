//! Measuring agathodaemon (`/agatho`, `/context`): AGATHO-METRICS.md sections 2 to 5.
//!
//! * [`events`]: the hook the engine reports through. Numbers and names only.
//! * [`Telemetry`]: the recorder. It implements the engine's [`events::TurnObserver`] and the
//!   router's [`agd_providers::router::CallObserver`], keeps the shadow baseline and the
//!   per-model calibration in memory, queues raw records, and writes them (with hourly and
//!   daily roll-ups) to the daemon-owned History through [`store::TelemetryStore`] at the end
//!   of every turn.
//! * [`baseline`]: the shadow ordinary harness. [`report`]: windows and report assembly.
//!
//! # Never fails a turn
//!
//! Every entry point catches panics and swallows store errors. Each is counted by class and
//! shown in `report.notes`; the class names never carry a message, a path or any content.

pub mod agg;
pub mod baseline;
pub mod events;
pub mod report;
pub mod store;

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use agd_core::pricing::{CostLedger, ModelPricing, ProviderCacheSpec, UsageReport, UsageReportExt};
use agd_core::schema::{ModelId, TurnOutcome};
use agd_providers::router::{CallObservation, CallObserver, CallOutcome};
use serde::{Deserialize, Serialize};

use agg::{
    Agg, BaselineRecord, CallRecord, DecisionAskRecord, DecisionOutcomeRecord, MakeUpRecord,
    ROLE_MIND, ROLE_SUBAGENT, ToolRecord, TurnRecord,
};
use baseline::{BaselineInput, LinearBaseline, TOOL_OUTPUT_CAP_CHARS};
use events::{
    ArgsIssue, AssistantMessage, CallPlan, EditResult, MidturnSizes, Sized, ToolEvent, TurnObserver, TurnStart,
};
use store::{MS_PER_DAY, MS_PER_HOUR, SCHEMA_SENTINEL, TelemetryStore, day_key, hour_key};

use crate::bench::{MAX_CHARS_PER_TOKEN, MIN_CHARS_PER_TOKEN};

/// Raw records are kept this many days unless configured otherwise.
pub const DEFAULT_RAW_RETENTION_DAYS: u64 = 90;

/// Unwritten records kept in memory while the store keeps failing; older ones are dropped.
const MAX_PENDING_RECORDS: usize = 20_000;

/// Write when this many records are waiting, even in the middle of a long turn.
const FLUSH_EVERY_RECORDS: usize = 400;

/// The characters-per-token prior and how many tokens of evidence it is worth.
pub const PRIOR_CHARS_PER_TOKEN: f64 = 4.0;
pub const PRIOR_WEIGHT_TOKENS: f64 = 2_000.0;

/// Source of real time. Injected so tests control cache expiry.
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> u64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0)
    }
}

/// A clock a test moves by hand.
#[derive(Default)]
pub struct ManualClock(AtomicU64);

impl ManualClock {
    pub fn new(start_ms: u64) -> Arc<Self> {
        Arc::new(Self(AtomicU64::new(start_ms)))
    }
    pub fn set(&self, ms: u64) {
        self.0.store(ms, Ordering::SeqCst);
    }
    pub fn advance(&self, ms: u64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// Recorder settings.
#[derive(Debug, Clone)]
pub struct TelemetryConfig {
    pub raw_retention_days: u64,
    /// A tool output counts at most this many characters in the shadow baseline.
    pub tool_output_cap_chars: usize,
    /// The mind's context budget, also the shadow baseline's window.
    pub budget_tokens: usize,
    /// Use this characters-per-token ratio instead of the calibrated one (tests).
    pub fixed_chars_per_token: Option<f64>,
    /// Where the latest `agd eval` result is read from, when present. The file holds one JSON
    /// object of the shape of [`agd_proto::VerifiedResult`].
    pub verified_path: Option<std::path::PathBuf>,
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            raw_retention_days: DEFAULT_RAW_RETENTION_DAYS,
            tool_output_cap_chars: TOOL_OUTPUT_CAP_CHARS,
            budget_tokens: 128_000,
            fixed_chars_per_token: None,
            verified_path: None,
        }
    }
}

/// Per-model running ratio of prompt characters sent to prompt tokens the provider reported.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct CalibrationEntry {
    pub chars: f64,
    pub tokens: f64,
}

impl CalibrationEntry {
    /// Characters per token: the evidence blended with [`PRIOR_CHARS_PER_TOKEN`] (worth
    /// [`PRIOR_WEIGHT_TOKENS`] tokens), clamped to the benchmark's sane range.
    pub fn chars_per_token(&self) -> f64 {
        let est = (self.chars + PRIOR_CHARS_PER_TOKEN * PRIOR_WEIGHT_TOKENS)
            / (self.tokens + PRIOR_WEIGHT_TOKENS);
        est.clamp(MIN_CHARS_PER_TOKEN, MAX_CHARS_PER_TOKEN)
    }
}

/// What the last planned call of the mind looked like, for `/context`.
#[derive(Debug, Clone, Copy)]
struct LastPlan {
    make_up: MakeUpRecord,
    budget_tokens: u64,
}

#[derive(Debug, Clone)]
struct PlannedCall {
    model: ModelId,
    make_up: MakeUpRecord,
    rebase: Option<String>,
    midturn: Option<MidturnSizes>,
    chars_per_token: f64,
    retried: bool,
    prompt_chars: usize,
    tools: Arc<Vec<agd_core::schema::ToolDef>>,
    system: Sized,
}

#[derive(Default)]
struct TurnAcc {
    id: u64,
    start_ms: u64,
    llm_calls: u64,
    tool_calls: u64,
    stop_blocked: u64,
    steers: u64,
    approvals_asked: u64,
    approvals_denied: u64,
    overflow_recoveries: u64,
    transport_retries: u64,
    rebases: u64,
    last_call_overflowed: bool,
    elided_calls: HashSet<u64>,
}

/// Work for the shadow baseline, queued on the hot path (a few bytes each) and run when the
/// records are written, so an LLM call never waits for the baseline's simulation.
enum BaselineOp {
    User(Sized, Option<Sized>),
    Assistant(AssistantMessage),
    Tool { id: String, raw: Sized, baseline_full: Option<Sized>, is_error: bool },
    Call(Box<BaselineCall>),
}

struct BaselineCall {
    uid: u64,
    model: ModelId,
    pricing: ModelPricing,
    spec: ProviderCacheSpec,
    tools: Arc<Vec<agd_core::schema::ToolDef>>,
    system: Sized,
    chars_per_token: f64,
    start_ms: u64,
    output_tokens: u64,
}

enum Record {
    Call(CallRecord),
    Tool(ToolRecord),
    Turn(TurnRecord),
    DecisionAsk(DecisionAskRecord),
    DecisionOutcome(DecisionOutcomeRecord),
}

impl Record {
    fn ts(&self) -> u64 {
        match self {
            Record::Call(c) => c.ts_ms,
            Record::Tool(t) => t.ts_ms,
            Record::Turn(t) => t.end_ms,
            Record::DecisionAsk(d) => d.ts_ms,
            Record::DecisionOutcome(d) => d.ts_ms,
        }
    }
}

struct Inner {
    pending: Vec<Record>,
    turn: Option<TurnAcc>,
    next_turn_id: u64,
    planned: Option<PlannedCall>,
    baseline_ops: Vec<BaselineOp>,
    tools_cache: Option<Arc<Vec<agd_core::schema::ToolDef>>>,
    next_call_uid: u64,
    calibration: BTreeMap<String, CalibrationEntry>,
    calibration_dirty: HashSet<String>,
    last_plan: Option<LastPlan>,
    last_rebase: Option<(u64, String)>,
    /// Cache hit of the last successful call of the mind, in percent.
    last_cache_hit_pct: Option<f64>,
    /// Prompt tokens the provider reported for the last successful call of the mind.
    last_reported_prompt_tokens: Option<u64>,
    last_prune_ms: Option<u64>,
}

/// State only a flush touches (flushes run one at a time).
struct FlushState {
    roll_cache: BTreeMap<String, Agg>,
    schema_written: bool,
    boot: u32,
    seq: u64,
}

/// Inspectable worker state. One watch update moves a finished worker from active to recent.
#[derive(Default)]
pub(crate) struct WorkerRuns {
    pub active: BTreeMap<u64, agd_proto::WorkerActivity>,
    pub recent: VecDeque<agd_proto::WorkerActivity>,
}

const RECENT_WORKER_LIMIT: usize = 32;

/// The telemetry recorder. Cheap to share: wrap in an [`Arc`].
pub struct Telemetry {
    inner: Mutex<Inner>,
    flush_state: Mutex<FlushState>,
    baseline: Mutex<LinearBaseline>,
    store: Arc<dyn TelemetryStore>,
    clock: Arc<dyn Clock>,
    cfg: TelemetryConfig,
    ledger: Arc<Mutex<CostLedger>>,
    errors: Mutex<BTreeMap<&'static str, u64>>,
    dropped: AtomicU64,
    next_worker: AtomicU64,
    /// Separate private UI state; telemetry records never contain assignments, results or paths.
    worker_history_path: Mutex<Option<std::path::PathBuf>>,
    pub(crate) workers: tokio::sync::watch::Sender<WorkerRuns>,
    /// This recorder as an `Arc`, for the observer handed to subagent loops.
    me: std::sync::Weak<Telemetry>,
}

tokio::task_local! {
    /// Stable worker identity for usage observations on this task, including provider retries.
    static WORKER_KEY: std::cell::Cell<Option<u64>>;
    /// Prompt make-up paired with the next provider observation.
    static SUBAGENT_PLAN: std::cell::Cell<Option<MakeUpRecord>>;
}

/// Run `fut` (one subagent loop) so that its prompt make-up reaches the record of each of its
/// calls. Concurrent subagents each have their own scope.
pub async fn with_subagent_scope<F: std::future::Future>(fut: F) -> F::Output {
    let planned = SUBAGENT_PLAN.scope(std::cell::Cell::new(None), fut);
    WORKER_KEY.scope(std::cell::Cell::new(None), planned).await
}

/// Totals read back from the roll-ups at start.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Totals {
    pub usage: UsageReport,
    pub billed_usd: f64,
    pub calls: u64,
}

impl Telemetry {
    /// Open the recorder over `store`: read the calibration and the turn counter, prune raw
    /// records past the retention. Store errors are counted, not returned.
    pub fn open(
        store: Arc<dyn TelemetryStore>,
        clock: Arc<dyn Clock>,
        ledger: Arc<Mutex<CostLedger>>,
        cfg: TelemetryConfig,
    ) -> Arc<Self> {
        let now = clock.now_ms();
        let t = Arc::new_cyclic(|me| Self {
            me: me.clone(),
            inner: Mutex::new(Inner {
                pending: Vec::new(),
                turn: None,
                next_turn_id: 1,
                planned: None,
                baseline_ops: Vec::new(),
                tools_cache: None,
                next_call_uid: 1,
                calibration: BTreeMap::new(),
                calibration_dirty: HashSet::new(),
                last_plan: None,
                last_rebase: None,
                last_cache_hit_pct: None,
                last_reported_prompt_tokens: None,
                last_prune_ms: None,
            }),
            flush_state: Mutex::new(FlushState {
                roll_cache: BTreeMap::new(),
                schema_written: false,
                boot: (now as u32) ^ std::process::id().rotate_left(16),
                seq: 0,
            }),
            baseline: Mutex::new(LinearBaseline::new(cfg.tool_output_cap_chars, cfg.budget_tokens)),
            store,
            clock,
            cfg,
            ledger,
            errors: Mutex::new(BTreeMap::new()),
            dropped: AtomicU64::new(0),
            next_worker: AtomicU64::new(0),
            worker_history_path: Mutex::new(None),
            workers: tokio::sync::watch::Sender::new(WorkerRuns::default()),
        });
        t.load_state();
        t.prune_if_due();
        t
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn count_error(&self, class: &'static str) {
        *self
            .errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(class)
            .or_default() += 1;
    }

    /// Telemetry errors so far, by class.
    pub fn error_counts(&self) -> BTreeMap<&'static str, u64> {
        self.errors.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn dropped_records(&self) -> u64 {
        self.dropped.load(Ordering::SeqCst)
    }

    pub(crate) fn restore_worker_history(
        &self,
        path: std::path::PathBuf,
        redactor: &agd_core::redact::SecretRedactor,
    ) {
        let mut archive = self.worker_history_path.lock().unwrap_or_else(|e| e.into_inner());
        match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<VecDeque<agd_proto::WorkerActivity>>(&bytes) {
                Ok(mut recent) => {
                    recent.retain(|w| !w.run_id.is_empty() && w.outcome.is_some());
                    recent.drain(..recent.len().saturating_sub(RECENT_WORKER_LIMIT));
                    for run in &mut recent {
                        if let Some((_, ordinal)) = run.run_id.rsplit_once('-')
                            && let Ok(n) = ordinal.parse::<u64>()
                        {
                            self.next_worker.fetch_max(n.saturating_add(1), Ordering::Relaxed);
                        }
                        let scrub = |text: &mut String| *text = redactor.redact(text).text;
                        scrub(&mut run.task);
                        scrub(&mut run.id);
                        scrub(&mut run.role);
                        run.outcome.iter_mut().for_each(scrub);
                        run.tools.iter_mut().for_each(scrub);
                        run.latest_result.iter_mut().for_each(scrub);
                        run.origin_tool_call_id.iter_mut().for_each(scrub);
                        run.changed_files.iter_mut().for_each(scrub);
                        run.progress.iter_mut().for_each(|p| scrub(&mut p.detail));
                    }
                    self.workers.send_modify(|runs| runs.recent = recent);
                }
                Err(_) => self.count_error("worker_history_decode"),
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => self.count_error("worker_history_read"),
        }
        *archive = Some(path);
    }

    fn save_worker_history(&self) {
        // Snapshot only after acquiring the write lock so simultaneous completions cannot
        // overwrite a more recent snapshot. Release the watch lock before filesystem I/O.
        let archive = self.worker_history_path.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(path) = archive.as_ref() {
            let encoded = serde_json::to_vec(&self.workers.borrow().recent);
            if encoded.map_or(true, |data| crate::store_home::write_private(path, &data).is_err()) {
                self.count_error("worker_history_write");
            }
        }
    }

    pub fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    pub fn config(&self) -> &TelemetryConfig {
        &self.cfg
    }

    /// Run `f`, turning a panic into a counted error.
    fn guarded(&self, f: impl FnOnce()) {
        if catch_unwind(AssertUnwindSafe(f)).is_err() {
            self.count_error("internal");
        }
    }

    fn load_state(&self) {
        match self.store.scan("cal/", 10_000, false) {
            Ok(rows) => {
                let mut g = self.lock();
                for (key, val) in rows {
                    if let (Some(model), Ok(entry)) = (
                        key.strip_prefix("cal/"),
                        serde_json::from_slice::<CalibrationEntry>(&val),
                    ) {
                        g.calibration.insert(model.to_string(), entry);
                    }
                }
            }
            Err(_) => self.count_error("store_read"),
        }
        match self.store.scan("raw/turn/", 1, true) {
            Ok(rows) => {
                if let Some((_, val)) = rows.last()
                    && let Ok(t) = serde_json::from_slice::<TurnRecord>(val)
                {
                    self.lock().next_turn_id = t.turn_id + 1;
                }
            }
            Err(_) => self.count_error("store_read"),
        }
    }

    /// Totals of every call ever recorded, summed from the daily roll-ups.
    pub fn totals(&self) -> Totals {
        let mut total = Agg::default();
        match self.store.scan("roll/d/", usize::MAX, false) {
            Ok(rows) => {
                for (_, val) in rows {
                    match serde_json::from_slice::<Agg>(&val) {
                        Ok(a) => total.merge(&a),
                        Err(_) => self.count_error("decode"),
                    }
                }
            }
            Err(_) => self.count_error("store_read"),
        }
        Totals {
            usage: total.usage(),
            billed_usd: total.billed_usd,
            calls: total.calls,
        }
    }

    /// Seed the ledger's carried totals from the roll-ups, so status totals survive a restart.
    pub fn seed_ledger(&self) {
        let t = self.totals();
        self.ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .seed_carried(t.usage, t.billed_usd, t.calls);
    }

    // ----- calibration -------------------------------------------------------------------

    /// Characters per token for `model`: the calibrated ratio, or the configured fixed one.
    pub fn chars_per_token(&self, model: &str) -> f64 {
        if let Some(f) = self.cfg.fixed_chars_per_token {
            return f;
        }
        self.lock()
            .calibration
            .get(model)
            .copied()
            .unwrap_or_default()
            .chars_per_token()
    }

    pub fn calibration(&self) -> BTreeMap<String, CalibrationEntry> {
        self.lock().calibration.clone()
    }

    // ----- turn lifecycle (called by the daemon) ----------------------------------------

    /// A turn of the mind starts (a queued prompt taken from the mailbox).
    pub fn begin_turn(&self) {
        self.guarded(|| {
            let now = self.clock.now_ms();
            let mut g = self.lock();
            let id = g.next_turn_id;
            g.next_turn_id += 1;
            g.turn = Some(TurnAcc {
                id,
                start_ms: now,
                ..TurnAcc::default()
            });
        });
    }

    /// The turn ended. Queues the turn record; call [`Self::flush`] (or
    /// [`Self::flush_in_background`]) to write it.
    pub fn end_turn(&self, outcome: &TurnOutcome) {
        self.guarded(|| {
            let now = self.clock.now_ms();
            let mut g = self.lock();
            let Some(t) = g.turn.take() else {
                return;
            };
            let label = match outcome {
                TurnOutcome::Completed => "completed",
                TurnOutcome::BlockedByStop { .. } => "blocked",
                TurnOutcome::CancelledBySteer => "cancelled",
                TurnOutcome::BudgetExhausted => "budget_exhausted",
                TurnOutcome::InterruptedByCrash if t.last_call_overflowed => "overflowed",
                TurnOutcome::InterruptedByCrash => "failed",
            };
            self.push_locked(
                &mut g,
                Record::Turn(TurnRecord {
                    start_ms: t.start_ms,
                    end_ms: now,
                    turn_id: t.id,
                    outcome: label.to_string(),
                    llm_calls: t.llm_calls,
                    tool_calls: t.tool_calls,
                    stop_blocked: t.stop_blocked,
                    steers: t.steers,
                    approvals_asked: t.approvals_asked,
                    approvals_denied: t.approvals_denied,
                    overflow_recoveries: t.overflow_recoveries,
                    transport_retries: t.transport_retries,
                    rebases: t.rebases,
                }),
            );
        });
    }

    /// Write queued records on a blocking thread, so the daemon's turn loop does not wait for
    /// the baseline simulation or the store. Falls back to writing inline outside a runtime.
    pub fn flush_in_background(self: &Arc<Self>) {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let this = Arc::clone(self);
                handle.spawn_blocking(move || this.flush());
            }
            Err(_) => self.flush(),
        }
    }

    fn with_turn(&self, f: impl FnOnce(&mut TurnAcc)) {
        self.guarded(|| {
            if let Some(t) = self.lock().turn.as_mut() {
                f(t);
            }
        });
    }

    /// A stop hook blocked the turn's end and the turn was retried.
    pub fn note_stop_blocked(&self) {
        self.with_turn(|t| t.stop_blocked += 1);
    }

    /// A steer message was injected into the running turn.
    pub fn note_steer(&self) {
        self.with_turn(|t| t.steers += 1);
    }

    pub fn note_approval_asked(&self) {
        self.with_turn(|t| t.approvals_asked += 1);
    }

    pub fn note_approval_denied(&self) {
        self.with_turn(|t| t.approvals_denied += 1);
    }

    // ----- apperception ------------------------------------------------------------------

    /// An apperception question was answered (numbers and names only).
    pub fn note_decision(&self, rec: DecisionAskRecord) {
        self.guarded(|| {
            let mut g = self.lock();
            self.push_locked(&mut g, Record::DecisionAsk(rec));
        });
    }

    /// The turn a decision led to ended.
    pub fn note_decision_outcome(&self, rec: DecisionOutcomeRecord) {
        self.guarded(|| {
            let mut g = self.lock();
            self.push_locked(&mut g, Record::DecisionOutcome(rec));
        });
    }

    /// The id the next turn will get. A decision made before the turn starts is joined to it.
    pub fn next_turn_id(&self) -> u64 {
        self.lock().next_turn_id
    }

    // ----- recording ---------------------------------------------------------------------

    fn push_locked(&self, g: &mut Inner, record: Record) {
        g.pending.push(record);
        if g.pending.len() > MAX_PENDING_RECORDS {
            let drop_n = g.pending.len() - MAX_PENDING_RECORDS;
            g.pending.drain(..drop_n);
            self.dropped.fetch_add(drop_n as u64, Ordering::SeqCst);
        }
    }

    /// Price, whether it is known, where it comes from, and the cache rules priced with it.
    fn pricing_of(&self, model: &ModelId) -> (ModelPricing, bool, String, ProviderCacheSpec) {
        let ledger = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        (
            ledger.pricing_for(model),
            ledger.pricing_known(model),
            ledger.price_source(model),
            ledger.cache_spec_for(model),
        )
    }

    fn record_call(&self, obs: &CallObservation) {
        let now = self.clock.now_ms();
        let model_name = model_spec(&obs.model);
        let (pricing, known, price_source, cache_spec) = self.pricing_of(&obs.model);
        let usage = obs.usage.unwrap_or_default();
        let billed = if obs.usage.is_some() { usage.cost_usd(&pricing) } else { 0.0 };
        let outcome = match obs.outcome {
            CallOutcome::Ok => "ok".to_string(),
            CallOutcome::ContextOverflow => "context_overflow".to_string(),
            CallOutcome::Timeout => "timeout".to_string(),
            CallOutcome::Error(class) => format!("error:{class}"),
        };
        let is_mind = obs.label == ROLE_MIND;
        let cpt_now = self.chars_per_token(&model_name);

        let mut g = self.lock();
        let planned = if is_mind { g.planned.take() } else { None };
        let turn_id = g.turn.as_ref().map(|t| t.id);
        let mut record = CallRecord {
            ts_ms: now,
            turn_id,
            model: model_name.clone(),
            role: obs.label.to_string(),
            outcome,
            input: usage.input_tokens,
            cached_read: usage.cached_input_tokens,
            cache_write: usage.cache_write_tokens,
            output: usage.output_tokens,
            reasoning: usage.reasoning_tokens,
            billed_usd: billed,
            pricing_known: known,
            price_source,
            ttft_ms: obs.first_token_ms,
            total_ms: obs.total_ms,
            est_prompt_tokens: obs.est_prompt_tokens as u64,
            make_up: None,
            after_rebase: None,
            midturn: None,
            chars_per_token: None,
            retried: false,
            baseline: None,
            uid: 0,
        };
        if is_mind {
            if let Some(t) = g.turn.as_mut() {
                t.llm_calls += 1;
                t.last_call_overflowed = matches!(obs.outcome, CallOutcome::ContextOverflow);
            }
            if let Some(p) = &planned {
                record.make_up = Some(p.make_up);
                record.after_rebase = p.rebase.clone();
                record.midturn = p.midturn;
                record.chars_per_token = Some(p.chars_per_token);
                record.retried = p.retried;
            }
            if matches!(obs.outcome, CallOutcome::Ok) {
                g.last_cache_hit_pct = Some(usage.cache_hit_ratio() * 100.0);
                g.last_reported_prompt_tokens = Some(usage.total_prompt_tokens());
                if let Some(p) = &planned {
                    // Calibrate, then queue the baseline step with the updated ratio.
                    let tokens = usage.total_prompt_tokens() as f64;
                    let mut cpt = cpt_now;
                    if tokens > 0.0 && p.prompt_chars > 0 {
                        let e = g.calibration.entry(model_name.clone()).or_default();
                        e.chars += p.prompt_chars as f64;
                        e.tokens += tokens;
                        let updated = *e;
                        g.calibration_dirty.insert(model_name.clone());
                        if self.cfg.fixed_chars_per_token.is_none() {
                            cpt = updated.chars_per_token();
                        }
                    }
                    let uid = g.next_call_uid;
                    g.next_call_uid += 1;
                    record.uid = uid;
                    g.baseline_ops.push(BaselineOp::Call(Box::new(BaselineCall {
                        uid,
                        model: p.model.clone(),
                        pricing,
                        spec: cache_spec,
                        tools: Arc::clone(&p.tools),
                        system: p.system,
                        chars_per_token: cpt,
                        start_ms: now.saturating_sub(obs.total_ms),
                        output_tokens: usage.output_tokens,
                    })));
                }
            }
        }
        if obs.label == ROLE_SUBAGENT {
            // The make-up the subagent loop announced for this call (same task, so the scope
            // is the right one even with several subagents running).
            record.make_up = SUBAGENT_PLAN.try_with(std::cell::Cell::take).ok().flatten();
        }
        self.push_locked(&mut g, Record::Call(record));
        let flush_now = g.pending.len() >= FLUSH_EVERY_RECORDS;
        drop(g);
        if flush_now {
            self.flush();
        }
    }

    // ----- persistence -------------------------------------------------------------------

    /// Write queued records, roll-ups and calibration. On a store error the records stay
    /// queued (bounded) and the error is counted.
    pub fn flush(&self) {
        self.guarded(|| self.flush_inner());
    }

    /// Run the queued baseline work in order (holding only the baseline's own lock, never the
    /// recorder's) and return each call's baseline numbers by call uid.
    fn run_baseline_ops(&self, ops: Vec<BaselineOp>) -> std::collections::HashMap<u64, BaselineRecord> {
        let mut charges = std::collections::HashMap::new();
        if ops.is_empty() {
            return charges;
        }
        let mut baseline = self.baseline.lock().unwrap_or_else(|e| e.into_inner());
        for op in ops {
            match op {
                BaselineOp::User(user, pre) => baseline.user_message(user, pre),
                BaselineOp::Assistant(m) => baseline.assistant_message(&m),
                BaselineOp::Tool { id, raw, baseline_full, is_error } => {
                    baseline.tool_result(&id, raw, baseline_full, is_error);
                }
                BaselineOp::Call(c) => {
                    let input = BaselineInput {
                        model: &c.model,
                        pricing: c.pricing,
                        spec: c.spec.clone(),
                        tools: &c.tools,
                        system: c.system,
                        chars_per_token: c.chars_per_token,
                    };
                    if let Some(ch) = baseline.call(&input, c.start_ms, c.output_tokens) {
                        charges.insert(
                            c.uid,
                            BaselineRecord {
                                cached_usd: ch.cached_usd,
                                uncached_usd: ch.uncached_usd,
                                cached_input: ch.cached_usage.input_tokens,
                                cached_read: ch.cached_usage.cached_input_tokens,
                                cached_write: ch.cached_usage.cache_write_tokens,
                                output: ch.cached_usage.output_tokens,
                                uncached_prompt: ch.uncached_prompt_tokens,
                                compactions: ch.compactions,
                                overflows: ch.overflows,
                            },
                        );
                    }
                }
            }
        }
        charges
    }

    fn flush_inner(&self) {
        // One flush at a time; the recorder's own lock is held only for short steps, so the
        // mind's turns never wait for the baseline simulation or the store.
        let mut fs = self.flush_state.lock().unwrap_or_else(|e| e.into_inner());
        let (ops, mut records, calibration) = {
            let mut g = self.lock();
            if g.baseline_ops.is_empty() && g.pending.is_empty() && g.calibration_dirty.is_empty() {
                return;
            }
            let dirty: Vec<String> = std::mem::take(&mut g.calibration_dirty).into_iter().collect();
            let calibration: Vec<(String, CalibrationEntry)> = dirty
                .iter()
                .filter_map(|m| g.calibration.get(m).map(|e| (m.clone(), *e)))
                .collect();
            (
                std::mem::take(&mut g.baseline_ops),
                std::mem::take(&mut g.pending),
                calibration,
            )
        };

        let charges = self.run_baseline_ops(ops);
        for rec in &mut records {
            if let Record::Call(c) = rec
                && c.uid != 0
                && let Some(b) = charges.get(&c.uid)
            {
                c.baseline = Some(*b);
            }
        }

        let mut facts: Vec<(String, Vec<u8>)> = Vec::with_capacity(records.len() + 8);
        if !fs.schema_written {
            facts.push(("meta/schema".into(), SCHEMA_SENTINEL.as_bytes().to_vec()));
        }
        let mut deltas: BTreeMap<u64, Agg> = BTreeMap::new();
        for rec in &records {
            fs.seq += 1;
            let (kind, bytes) = match rec {
                Record::Call(c) => ("call", serde_json::to_vec(c)),
                Record::Tool(t) => ("tool", serde_json::to_vec(t)),
                Record::Turn(t) => ("turn", serde_json::to_vec(t)),
                Record::DecisionAsk(d) => ("decision", serde_json::to_vec(d)),
                Record::DecisionOutcome(d) => ("decision_outcome", serde_json::to_vec(d)),
            };
            let Ok(bytes) = bytes else {
                self.count_error("encode");
                continue;
            };
            facts.push((
                format!("raw/{kind}/{:016}/{:08x}{:06}", rec.ts(), fs.boot, fs.seq),
                bytes,
            ));
            let hour = rec.ts() - rec.ts() % MS_PER_HOUR;
            let agg = deltas.entry(hour).or_default();
            match rec {
                Record::Call(c) => agg.fold_call(c),
                Record::Tool(t) => agg.fold_tool(t),
                Record::Turn(t) => agg.fold_turn(t),
                Record::DecisionAsk(d) => agg.fold_decision(d),
                Record::DecisionOutcome(d) => agg.fold_decision_outcome(d),
            }
        }

        // Merge the deltas into the hourly and daily roll-ups (read-modify-write, cached).
        let mut merged: BTreeMap<String, Agg> = BTreeMap::new();
        for hour in deltas.keys() {
            for key in [hour_key(*hour), day_key(*hour)] {
                if merged.contains_key(&key) {
                    continue;
                }
                let base = match fs.roll_cache.get(&key) {
                    Some(a) => a.clone(),
                    None => match self.store.scan(&key, 1, false) {
                        Ok(rows) => rows
                            .into_iter()
                            .find(|(k, _)| *k == key)
                            .and_then(|(_, v)| serde_json::from_slice::<Agg>(&v).ok())
                            .unwrap_or_default(),
                        Err(_) => {
                            self.count_error("store_read");
                            Agg::default()
                        }
                    },
                };
                merged.insert(key, base);
            }
        }
        for (hour, delta) in &deltas {
            if let Some(a) = merged.get_mut(&hour_key(*hour)) {
                a.merge(delta);
            }
            if let Some(a) = merged.get_mut(&day_key(*hour)) {
                a.merge(delta);
            }
        }
        for (key, agg) in &merged {
            match serde_json::to_vec(agg) {
                Ok(b) => facts.push((key.clone(), b)),
                Err(_) => self.count_error("encode"),
            }
        }
        for (model, entry) in &calibration {
            if let Ok(b) = serde_json::to_vec(entry) {
                facts.push((format!("cal/{model}"), b));
            }
        }

        match self.store.put(&facts) {
            Ok(()) => {
                fs.schema_written = true;
                fs.roll_cache = merged;
            }
            Err(_) => {
                self.count_error("store_write");
                // A failed write must not count the same records twice in the next attempt.
                fs.roll_cache.clear();
                // Keep the records for the next attempt, oldest first, within the bound.
                let mut g = self.lock();
                for (model, _) in calibration {
                    g.calibration_dirty.insert(model);
                }
                let newer = std::mem::take(&mut g.pending);
                records.extend(newer);
                if records.len() > MAX_PENDING_RECORDS {
                    let n = records.len() - MAX_PENDING_RECORDS;
                    records.drain(..n);
                    self.dropped.fetch_add(n as u64, Ordering::SeqCst);
                }
                g.pending = records;
            }
        }
        drop(fs);
        self.prune_if_due();
    }

    /// Eject raw records past the retention when it was not done in the last day. Roll-ups stay.
    pub fn prune_if_due(&self) {
        let now = self.clock.now_ms();
        {
            let mut g = self.lock();
            if g.last_prune_ms.is_some_and(|l| now.saturating_sub(l) < MS_PER_DAY) {
                return;
            }
            g.last_prune_ms = Some(now);
        }
        self.prune_raw(now);
    }

    /// Eject raw records older than the retention at `now_ms`.
    pub fn prune_raw(&self, now_ms: u64) {
        let cutoff = now_ms.saturating_sub(self.cfg.raw_retention_days.saturating_mul(MS_PER_DAY));
        for kind in ["call", "tool", "turn", "decision", "decision_outcome"] {
            let lo = format!("raw/{kind}/");
            let hi = format!("raw/{kind}/{cutoff:016}");
            if self.store.eject_range(&lo, &hi).is_err() {
                self.count_error("store_write");
            }
        }
    }

    // ----- /context ----------------------------------------------------------------------

    /// The mind's context for `/context`: five fixed labels, never a shard name or tier name.
    pub fn context_snapshot(&self) -> ContextSnapshot {
        let g = self.lock();
        let now = self.clock.now_ms();
        let last_rebase = g.last_rebase.as_ref().map(|(ms, reason)| (now.saturating_sub(*ms), reason.clone()));
        let Some(plan) = g.last_plan else {
            return ContextSnapshot {
                budget_tokens: self.cfg.budget_tokens as u64,
                used_tokens: 0,
                parts: [0; 5],
                last_rebase,
                last_cache_hit_pct: g.last_cache_hit_pct,
                estimated: true,
                split_estimated: true,
            };
        };
        let m = plan.make_up;
        let mut parts = [
            m.tier0,
            m.tools,
            m.tier1,
            m.tier2_conversation,
            m.tier2_tool_results,
        ];
        let sum: u64 = parts.iter().sum();
        let mut used = sum;
        let mut estimated = true;
        if let Some(reported) = g.last_reported_prompt_tokens
            && reported > 0
            && sum > 0
        {
            // The provider-reported total is exact; the split is the estimate scaled to it.
            parts = scale_to(parts, reported);
            used = reported;
            estimated = false;
        }
        ContextSnapshot {
            budget_tokens: plan.budget_tokens,
            used_tokens: used,
            parts,
            last_rebase,
            last_cache_hit_pct: g.last_cache_hit_pct,
            estimated,
            split_estimated: true,
        }
    }
}

/// `/context` figures in the fixed label order: instructions, tools, memory, conversation,
/// files and tool results.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextSnapshot {
    pub budget_tokens: u64,
    pub used_tokens: u64,
    pub parts: [u64; 5],
    pub last_rebase: Option<(u64, String)>,
    pub last_cache_hit_pct: Option<f64>,
    /// The total is the daemon's estimate (no provider-reported figure yet).
    pub estimated: bool,
    /// The split into the five parts is an estimate. Always true: with a provider-reported
    /// total the parts are the estimate scaled to it.
    pub split_estimated: bool,
}

/// Scale `parts` so they sum to `total` (largest remainder, deterministic).
fn scale_to(parts: [u64; 5], total: u64) -> [u64; 5] {
    let sum: u64 = parts.iter().sum();
    if sum == 0 {
        return parts;
    }
    let mut out = [0u64; 5];
    let mut rem: Vec<(u128, usize)> = Vec::new();
    let mut assigned = 0u64;
    for (i, p) in parts.iter().enumerate() {
        let num = u128::from(*p) * u128::from(total);
        out[i] = (num / u128::from(sum)) as u64;
        assigned += out[i];
        rem.push((num % u128::from(sum), i));
    }
    rem.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    for (_, i) in rem.into_iter().take((total - assigned) as usize) {
        out[i] += 1;
    }
    out
}

/// `provider:model`, the form used everywhere a model is named (`synthetic:hf:zai-org/GLM-5.3`).
pub fn model_spec(model: &ModelId) -> String {
    use agd_core::schema::ProviderId;
    let prefix = match model.provider {
        ProviderId::Anthropic => "anthropic",
        ProviderId::OpenAi => "openai",
        ProviderId::Gemini => "gemini",
        ProviderId::Synthetic => "synthetic",
        ProviderId::Local => "local",
        ProviderId::Codex => "codex",
        ProviderId::Agy => "agy",
    };
    format!("{prefix}:{}", model.model)
}

impl CallObserver for Telemetry {
    fn call_finished(&self, obs: &CallObservation) {
        if obs.label == ROLE_SUBAGENT
            && let Some(usage) = obs.usage
            && let Some(key) = WORKER_KEY.try_with(std::cell::Cell::get).ok().flatten()
        {
            self.workers.send_modify(|runs| {
                if let Some(worker) = runs.active.get_mut(&key) {
                    worker.usage.get_or_insert_with(Default::default).accumulate(&usage);
                }
            });
        }
        self.guarded(|| self.record_call(obs));
    }
}

/// A [`CallObserver`] that does not keep the recorder (and so the store) alive: a router that
/// outlives the daemon must not hold the store open.
pub struct WeakCallObserver(pub std::sync::Weak<Telemetry>);

impl CallObserver for WeakCallObserver {
    fn call_finished(&self, observation: &CallObservation) {
        if let Some(t) = self.0.upgrade() {
            t.call_finished(observation);
        }
    }
}

impl TurnObserver for Telemetry {
    fn turn_started(&self, e: &TurnStart) {
        self.guarded(|| {
            self.lock().baseline_ops.push(BaselineOp::User(e.user, e.pre_turn));
        });
    }

    fn call_planned(&self, e: &CallPlan<'_>) {
        self.guarded(|| {
            let now = self.clock.now_ms();
            let mut g = self.lock();
            let make_up = MakeUpRecord {
                tools: e.breakdown.tools as u64,
                tier0: e.breakdown.tier0 as u64,
                tier1: e.breakdown.tier1 as u64,
                tier2_conversation: e.breakdown.conversation as u64,
                tier2_tool_results: e.breakdown.tool_results as u64,
            };
            g.last_plan = Some(LastPlan {
                make_up,
                budget_tokens: e.budget_tokens as u64,
            });
            if let Some(trigger) = e.rebase_trigger {
                g.last_rebase = Some((now, trigger.to_string()));
                if let Some(t) = g.turn.as_mut() {
                    t.rebases += 1;
                }
            }
            let tools = match &g.tools_cache {
                Some(c) if c.len() == e.full_tools.len()
                    && c.iter().zip(e.full_tools).all(|(a, b)| a.name == b.name) =>
                {
                    Arc::clone(c)
                }
                _ => {
                    let fresh = Arc::new(e.full_tools.to_vec());
                    g.tools_cache = Some(Arc::clone(&fresh));
                    fresh
                }
            };
            g.planned = Some(PlannedCall {
                model: e.model.clone(),
                make_up,
                rebase: e.rebase_trigger.map(str::to_string),
                midturn: e.midturn,
                chars_per_token: e.chars_per_token,
                retried: e.retried,
                prompt_chars: e.prompt_chars,
                tools,
                system: e.system,
            });
        });
    }

    fn assistant_message(&self, e: &AssistantMessage) {
        self.guarded(|| self.lock().baseline_ops.push(BaselineOp::Assistant(e.clone())));
    }

    fn tool_finished(&self, e: &ToolEvent) {
        self.record_tool(e, false);
    }

    fn overflow_recovered(&self) {
        self.with_turn(|t| t.overflow_recoveries += 1);
    }

    fn transport_retry(&self, _attempt: usize, _max: usize) {
        self.with_turn(|t| t.transport_retries += 1);
    }

    fn for_subagent(&self, id: &str, role: &str, task: &str, origin: Option<&str>) -> Option<Arc<dyn TurnObserver>> {
        let telemetry = self.me.upgrade()?;
        let key = self.next_worker.fetch_add(1, Ordering::Relaxed);
        self.workers.send_modify(|workers| {
            workers.active.insert(key, agd_proto::WorkerActivity {
                run_id: format!("{:x}-{:x}-{key}", std::process::id(), self.now_ms()),
                origin_tool_call_id: origin.map(str::to_owned),
                id: id.into(), role: role.into(), task: task.into(), ..Default::default()
            });
        });
        Some(Arc::new(SubagentObserver { telemetry, key }))
    }
}

/// What a subagent loop reports: the prompt make-up of each call and each tool call, recorded
/// with role `subagent`. A subagent's messages never enter the shadow baseline and its tool
/// calls do not count into the mind's turn counters.
struct SubagentObserver {
    telemetry: Arc<Telemetry>,
    key: u64,
}

impl SubagentObserver {
    fn finish(&self, outcome: &str, result: Option<&str>) {
        let completed = self.telemetry.workers.send_if_modified(|runs| {
            let Some(mut worker) = runs.active.remove(&self.key) else { return false };
            worker.outcome = Some(outcome.to_owned());
            if let Some(result) = result.filter(|s| !s.trim().is_empty()) {
                worker.latest_result = Some(result.chars().take(2048).collect());
            }
            worker.tools.clear();
            worker.running_command = None;
            if runs.recent.len() >= RECENT_WORKER_LIMIT {
                runs.recent.pop_front();
            }
            runs.recent.push_back(worker);
            true
        });
        if completed {
            self.telemetry.save_worker_history();
        }
    }
}

impl Drop for SubagentObserver {
    fn drop(&mut self) {
        self.finish("cancelled", None);
    }
}

impl TurnObserver for SubagentObserver {
    fn worker_run_id(&self) -> Option<String> {
        self.telemetry.workers.borrow().active.get(&self.key).map(|w| w.run_id.clone())
    }

    fn assistant_message(&self, e: &AssistantMessage) {
        let tools: Vec<_> = e.parts.iter().filter_map(|part| match part {
            events::AssistantPart::ToolUse { name, .. } => Some(name.clone()),
            _ => None,
        }).collect();
        if !tools.is_empty() {
            self.telemetry.workers.send_modify(|workers| {
                if let Some(worker) = workers.active.get_mut(&self.key) {
                    worker.tools = tools;
                }
            });
        }
    }

    fn call_planned(&self, e: &CallPlan<'_>) {
        self.telemetry.workers.send_modify(|workers| {
            if let Some(worker) = workers.active.get_mut(&self.key) {
                worker.step += 1;
                worker.tools.clear();
            }
        });
        let make_up = MakeUpRecord {
            tools: e.breakdown.tools as u64,
            tier0: e.breakdown.tier0 as u64,
            tier1: e.breakdown.tier1 as u64,
            tier2_conversation: e.breakdown.conversation as u64,
            tier2_tool_results: e.breakdown.tool_results as u64,
        };
        self.telemetry.guarded(|| {
            let _ = SUBAGENT_PLAN.try_with(|cell| cell.set(Some(make_up)));
            let _ = WORKER_KEY.try_with(|cell| cell.set(Some(self.key)));
        });
    }

    fn worker_command(&self, command: Option<&str>) {
        self.telemetry.workers.send_modify(|runs| {
            if let Some(worker) = runs.active.get_mut(&self.key) {
                worker.running_command = command.map(str::to_owned);
            }
        });
    }

    fn worker_result(&self, finding: &str, changed_files: &[String]) {
        self.telemetry.workers.send_modify(|runs| {
            if let Some(worker) = runs.active.get_mut(&self.key) {
                let detail: String = finding.chars().take(240).collect();
                worker.latest_result = Some(detail.clone());
                if worker.progress.len() >= 16 {
                    worker.progress.remove(0);
                }
                worker.progress.push(agd_proto::WorkerProgress { step: worker.step, detail });
                for path in changed_files {
                    if !worker.changed_files.contains(path) {
                        worker.changed_files.push(path.clone());
                    }
                }
            }
        });
    }

    fn worker_finished(&self, outcome: &str, result: &str) {
        self.finish(outcome, Some(result));
    }

    fn tool_finished(&self, e: &ToolEvent) {
        self.telemetry.record_tool(e, true);
    }
}

impl Telemetry {
    /// Record one finished tool call. A subagent's call (`subagent`) is a tool record with role
    /// `subagent` only: it is not part of the mind's turn counters, re-read detection or
    /// shadow baseline.
    fn record_tool(&self, e: &ToolEvent, subagent: bool) {
        self.guarded(|| {
            let now = self.clock.now_ms();
            let mut g = self.lock();
            let mut reread = false;
            let turn_id = g.turn.as_ref().map(|t| t.id);
            if !subagent {
                if let Some(t) = g.turn.as_mut() {
                    t.tool_calls += 1;
                    reread = t.elided_calls.contains(&e.call_hash);
                    if e.omitted_lines > 0 {
                        t.elided_calls.insert(e.call_hash);
                    }
                }
                g.baseline_ops.push(BaselineOp::Tool {
                    id: e.tool_call_id.clone(),
                    raw: e.raw,
                    baseline_full: e.baseline_full,
                    is_error: e.is_error,
                });
            }
            let edit = e.edit.map(|r| {
                match r {
                    EditResult::Applied => "applied",
                    EditResult::Drift => "drift",
                    EditResult::HashlineMismatch => "hashline_mismatch",
                    EditResult::Failed => "failed",
                }
                .to_string()
            });
            self.push_locked(
                &mut g,
                Record::Tool(ToolRecord {
                    ts_ms: now,
                    turn_id,
                    tool: e.name.clone(),
                    ok: !e.is_error,
                    duration_ms: e.duration_ms,
                    raw_chars: e.raw.chars as u64,
                    raw_lines: e.raw_lines as u64,
                    kept_chars: e.kept_chars as u64,
                    omitted_lines: e.omitted_lines as u64,
                    edit,
                    verify_passed: e.verify_passed,
                    args_issue: match e.args {
                        ArgsIssue::None => String::new(),
                        ArgsIssue::Repaired => "repaired".to_string(),
                        ArgsIssue::Malformed => "malformed".to_string(),
                    },
                    reread_after_elision: reread,
                    delta_answer: e.delta_answer,
                    role: if subagent { ROLE_SUBAGENT.to_string() } else { String::new() },
                }),
            );
            let flush_now = g.pending.len() >= FLUSH_EVERY_RECORDS;
            drop(g);
            if flush_now {
                self.flush();
            }
        });
    }
}

#[cfg(test)]
mod tests;
