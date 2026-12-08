//! Running one task on one arm, for real (or against a scripted transport in tests and the
//! self-test): isolation, the arm itself, the check, and the numbers.
//!
//! * **Arm A** is a real [`DaemonHost`] in a temporary store and workspace, driven through its
//!   own IPC like a client would: submit the prompt, follow the turn's events to the end.
//! * **Arm B** is [`PlainLoop`] with the same router construction, the same permission engine
//!   files and the same [`BuiltInToolSuite`] (in plain-output mode).
//!
//! Both arms: the same model string, the same task prompt, the same system text, the same
//! per-turn step limit, the same wall-clock limit, the same per-call HTTP timeout and the same
//! overflow retry count, prices from the same built-in price table, and a check run by the
//! harness itself in the workspace afterwards.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agd_aex::AexBackend;
use agd_core::backend::ContinuumBackend;
use agd_core::pricing::{CostLedger, ModelPricing, ProviderCacheSpec, UsageReport, UsageReportExt};
use agd_core::schema::{ModelId, Prop, ShardId, TurnOutcome, keys};
use agd_providers::types::CurlTransport;
use agd_providers::{GenerateOptions, HttpTransport, ModelRouter};
use agd_proto::{SubmitQueueMode, TurnEventKind};
use serde::{Deserialize, Serialize};

use super::armb::{MAX_OVERFLOW_RETRIES, MinimalConfig, PlainConfig, PlainLoop, PlainOutcome, TOOL_OUTPUT_CAP_CHARS};
use super::damage::{DamageRecord, apply_damage, assess_after_run};
use super::iso::{APPROVAL_TIMEOUT, RunDir};
use super::prefix::{PrefixInfo, RecordingTransport};
use super::task::{CheckEnv, Task, materialize, run_check};
use crate::telemetry::agg::{CallRecord, MakeUpRecord};
use crate::telemetry::store::{MemoryStore, TelemetryStore};
use crate::bench::LINEAR_COMPACTION_RATIO_PCT;
use crate::config::{AgdConfig, VaultKeys};
use crate::daemon::{DaemonHost, DaemonHostConfig};
use crate::effector::GuardedEffector;
use crate::engine::{SharedBackend, ToolExecutor, TurnEngineConfig};
use crate::ipc::{ClientInfo, UnixIpcClient};
use crate::scheduler::ApprovalBroker;
use crate::tools::BuiltInToolSuite;

/// The system text both arms start from (arm A as its tier-0 instruction, arm B as its system
/// block). Identical bytes.
pub const SYSTEM_TEXT: &str = "You are a coding agent working in a git repository: the current workspace folder. Use the tools to inspect and change files and to run commands. Solve the task you are given. Run the project's tests to check your work. When the task is done, stop with a short final answer. Do not ask questions; nobody will answer.";

/// The system text of arm M: short and fixed.
pub fn minimal_system_text(workspace: &Path) -> String {
    format!(
        "You are a coding agent.\nWorking directory: {}\nYou have one tool, a shell: use it to read, change and test things.\nSolve the task you are given.\nWhen the task is done, stop with a short final answer.",
        workspace.display()
    )
}

/// What both arms share about the provider and the model.
pub struct Env {
    /// The model as the user gave it (`provider:model`), which is also its router alias.
    pub model: String,
    pub model_id: ModelId,
    /// Config with the provider key in it (from the environment, or a placeholder for a
    /// scripted transport). Never printed.
    pub agd_config: AgdConfig,
    /// `None`: the real provider through curl. `Some`: a scripted transport.
    pub transport: Option<Arc<dyn HttpTransport>>,
    pub window_tokens: usize,
    pub window_source: String,
    pub pricing: ModelPricing,
    pub price_source: String,
    pub seed: u64,
    pub damage_share: f64,
    /// Sampling temperature of both arms (`None`: the provider's default).
    pub temperature: Option<f32>,
    /// Arm A: tool-output shaping switched off.
    pub a_disable: crate::tools::ToolAblation,
    /// Arm A: how tool results are shortened (`--a-elision`).
    pub a_elision: agd_core::elision::ElisionMode,
    /// Arm M: append the cost meter line to every tool result.
    pub minimal_meter: bool,
}

impl Env {
    /// The elision mode arm A runs with: `--a-disable elision` is `off`.
    pub fn a_elision_mode(&self) -> agd_core::elision::ElisionMode {
        if self.a_disable.elision { agd_core::elision::ElisionMode::Off } else { self.a_elision }
    }

    /// The generation options of arm B's calls (arm A's go through [`daemon_config`]); both arms
    /// get the same temperature.
    pub fn generate_options(&self) -> GenerateOptions {
        GenerateOptions { temperature: self.temperature, ..GenerateOptions::default() }
    }
}

impl Env {
    /// The transport of one run: the scripted one or curl, behind a prefix recorder.
    fn recording_transport(&self) -> Arc<RecordingTransport> {
        RecordingTransport::new(self.transport.clone().unwrap_or_else(|| Arc::new(CurlTransport::default())))
    }

    fn router(&self, transport: Arc<dyn HttpTransport>) -> ModelRouter {
        let keys = VaultKeys::new();
        let r = self.agd_config.build_model_router_with_vault(transport, &keys);
        r.ledger().lock().unwrap_or_else(|e| e.into_inner()).use_builtin_list_prices(true);
        r
    }
}

/// Memory handling of arm A across the steps of a sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryMode {
    /// A single task: a fresh store.
    Fresh,
    /// The store (conversation, facts, mounts) carries over from step to step.
    Carried,
    /// Every step starts from a fresh store, with the same brief.
    Reset,
    /// As `Carried`, with the damage of [`super::damage`] applied before every step after the first.
    Damaged,
}

/// Everything recorded about how a run was set up.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArmSettings {
    /// `a`, `b` or `m`.
    pub arm: String,
    pub label: String,
    pub model: String,
    pub window_tokens: u64,
    /// Arm A: the context budget in tokens and percent of the window; arm B: the full window.
    pub budget_tokens: u64,
    pub budget_pct: u32,
    pub max_steps: usize,
    pub timeout_s: u64,
    pub overflow_retries: usize,
    pub http_timeout_ms: u64,
    pub permissions: String,
    pub memory: Option<MemoryMode>,
    /// Arm B only.
    pub tool_cap_chars: Option<usize>,
    pub compaction_pct: Option<u32>,
    pub system_text_chars: usize,
    /// Sampling temperature (`None`: the provider's default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    /// Arm A: tool-output shaping switched off (`--a-disable`), by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub a_disabled: Vec<String>,
    /// Arm A: how tool results were shortened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elision: Option<agd_core::elision::ElisionMode>,
    /// Arm M: the cost meter was on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub meter: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Tokens {
    pub input: u64,
    pub cached_read: u64,
    pub cache_write: u64,
    pub output: u64,
    pub reasoning: u64,
}

impl Tokens {
    pub fn from_usage(u: &UsageReport) -> Self {
        Self {
            input: u.input_tokens,
            cached_read: u.cached_input_tokens,
            cache_write: u.cache_write_tokens,
            output: u.output_tokens,
            reasoning: u.reasoning_tokens,
        }
    }
    /// Tokens the call processed. Some providers (Synthetic's Anthropic endpoint) report
    /// `cache_creation_input_tokens` equal to `input_tokens` on a call, which would count the
    /// same prompt tokens twice; a cache write exactly mirroring the input is not added.
    pub fn total(&self) -> u64 {
        self.input + self.cached_read + self.cache_write - self.mirrored_cache_write() + self.output
    }
    /// The part of `cache_write` that merely repeats `input` (see [`Self::total`]).
    pub fn mirrored_cache_write(&self) -> u64 {
        if self.input > 0 && self.cache_write == self.input { self.cache_write } else { 0 }
    }
}

/// Estimated prompt tokens of the mind's calls of one run, by part (arm A's materializer).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierTotals {
    pub calls: u64,
    pub tools: u64,
    pub tier0: u64,
    pub tier1: u64,
    pub tier2_conversation: u64,
    pub tier2_tool_results: u64,
}

/// Calls and output tokens of one kind of call (arm A: the telemetry role; arm B: `step` or
/// `compaction`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KindStat {
    pub calls: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallUsage {
    pub tokens: Tokens,
    pub cost_usd: f64,
    /// `step` or `compaction` (arm B only distinguishes them).
    pub kind: String,
    /// Arm A: the estimated make-up of this call's prompt, when it could be matched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub make_up: Option<MakeUpRecord>,
    /// How this call's request relates to the previous call's of the run (see [`super::prefix`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<PrefixInfo>,
}

/// Give each call of `per_call` its prefix record, when the two lists match one to one.
fn attach_prefix(per_call: &mut [CallUsage], infos: Vec<PrefixInfo>) {
    if per_call.len() == infos.len() {
        for (c, i) in per_call.iter_mut().zip(infos) {
            c.prefix = Some(i);
        }
    }
}

fn default_class() -> String {
    super::task::DEFAULT_CLASS.to_string()
}

/// How a run ended. Anything but `Solved` counts as not solved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Solved,
    CheckFailed,
    StepLimit,
    Timeout,
    /// The arm failed (provider error, daemon error, blocked turn).
    Error,
    /// The spending cap stopped the run before it finished.
    CostCap,
    /// Never started: the cap was already reached.
    Skipped,
}

impl Outcome {
    pub fn counts_as_run(self) -> bool {
        !matches!(self, Outcome::Skipped | Outcome::CostCap)
    }
}

/// One mid-turn compaction (arm A): the real prompt tokens of the call before it, the estimates
/// around it and the budget they are measured against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionPoint {
    pub prev_real_prompt_tokens: u64,
    pub est_before: u64,
    pub est_after: u64,
    pub budget_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    pub task: String,
    pub arm: String,
    pub label: String,
    pub budget_pct: Option<u32>,
    pub repeat: u32,
    pub step_in_sequence: Option<usize>,
    pub outcome: Outcome,
    pub solved: bool,
    pub detail: String,
    pub calls: u64,
    pub tokens: Tokens,
    pub billed_usd: f64,
    pub wall_ms: u64,
    pub per_call: Vec<CallUsage>,
    pub tool_calls: u64,
    pub tool_errors: u64,
    /// Tool calls by tool name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tools_by_name: BTreeMap<String, u64>,
    /// Model calls that asked for no tool.
    #[serde(default)]
    pub calls_without_tool: u64,
    pub approvals_asked: u64,
    pub compactions: u64,
    /// Model calls retried after a transient transport error (both arms).
    #[serde(default)]
    pub transport_retries: u64,
    pub rebases: u64,
    /// `rebases` by trigger kind (arm A).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rebases_by_trigger: BTreeMap<String, u64>,
    /// Mid-turn compactions in order, with the sizes around each (arm A).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compaction_points: Vec<CompactionPoint>,
    /// The engine's calibrated characters-per-token at the run's last mind call (arm A).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibrated_chars_per_token: Option<f64>,
    /// Prompt make-up summed over the mind's calls (arm A).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tiers: Option<TierTotals>,
    /// `cached_read / (cached_read + input)` over the run, both arms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_hit_ratio: Option<f64>,
    /// Calls and output tokens by kind of call.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub calls_by_kind: BTreeMap<String, KindStat>,
    /// The task's class.
    #[serde(default = "default_class")]
    pub class: String,
    pub check_exit_code: Option<i32>,
    pub check_output_tail: String,
    pub settings: ArmSettings,
    pub damage: Option<DamageRecord>,
}

impl RunRecord {
    fn empty(task: &Task, settings: &ArmSettings, repeat: u32, step: Option<usize>) -> Self {
        Self {
            task: task.name.clone(),
            arm: settings.arm.clone(),
            label: settings.label.clone(),
            budget_pct: (settings.arm == "a").then_some(settings.budget_pct),
            repeat,
            step_in_sequence: step,
            outcome: Outcome::Error,
            solved: false,
            detail: String::new(),
            calls: 0,
            tokens: Tokens::default(),
            billed_usd: 0.0,
            wall_ms: 0,
            per_call: Vec::new(),
            tool_calls: 0,
            tool_errors: 0,
            tools_by_name: BTreeMap::new(),
            calls_without_tool: 0,
            approvals_asked: 0,
            compactions: 0,
            transport_retries: 0,
            rebases: 0,
            rebases_by_trigger: BTreeMap::new(),
            compaction_points: Vec::new(),
            calibrated_chars_per_token: None,
            tiers: None,
            cache_hit_ratio: None,
            calls_by_kind: BTreeMap::new(),
            class: task.class.clone(),
            check_exit_code: None,
            check_output_tail: String::new(),
            settings: settings.clone(),
            damage: None,
        }
    }

    /// Tokens of the run with duplicated cache writes (see [`Tokens::total`]) counted once:
    /// per call where the calls are recorded, else on the run's totals. This is the figure the
    /// token-saving statistic uses.
    pub fn token_total(&self) -> u64 {
        let t = &self.tokens;
        let per_call: u64 = self.per_call.iter().map(|c| c.tokens.mirrored_cache_write()).sum();
        let mirrored = if per_call > 0 { per_call } else { t.mirrored_cache_write() };
        (t.input + t.cached_read + t.cache_write + t.output).saturating_sub(mirrored.min(t.cache_write))
    }

    /// The figures derived from what the run recorded (cache hit ratio, calls by kind).
    fn fill_derived(&mut self) {
        let prompt_cached = self.tokens.cached_read + self.tokens.input;
        self.cache_hit_ratio = (prompt_cached > 0).then(|| self.tokens.cached_read as f64 / prompt_cached as f64);
        if self.calls_by_kind.is_empty() {
            for c in &self.per_call {
                let k = self.calls_by_kind.entry(c.kind.clone()).or_default();
                k.calls += 1;
                k.output_tokens += c.tokens.output;
            }
        }
    }

    pub fn skipped(task: &Task, settings: &ArmSettings, repeat: u32, step: Option<usize>, why: &str) -> Self {
        let mut r = Self::empty(task, settings, repeat, step);
        r.outcome = Outcome::Skipped;
        r.detail = why.to_string();
        r
    }
}

/// The spending cap shared by every run of an invocation.
#[derive(Debug)]
pub struct Spend {
    max_usd: f64,
    spent: Mutex<f64>,
}

impl Spend {
    pub fn new(max_usd: f64) -> Arc<Self> {
        Arc::new(Self { max_usd, spent: Mutex::new(0.0) })
    }
    pub fn spent(&self) -> f64 {
        *self.spent.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn remaining(&self) -> f64 {
        (self.max_usd - self.spent()).max(0.0)
    }
    pub fn reached(&self) -> bool {
        self.spent() >= self.max_usd
    }
    pub fn add(&self, usd: f64) {
        *self.spent.lock().unwrap_or_else(|e| e.into_inner()) += usd;
    }
    pub fn max_usd(&self) -> f64 {
        self.max_usd
    }
}

fn settings_for(env: &Env, task: &Task, arm: &str, label: &str, budget_pct: u32, memory: Option<MemoryMode>) -> ArmSettings {
    let window = env.window_tokens as u64;
    ArmSettings {
        arm: arm.to_string(),
        label: label.to_string(),
        model: env.model.clone(),
        window_tokens: window,
        budget_tokens: window * u64::from(budget_pct) / 100,
        budget_pct,
        max_steps: task.limits.max_steps,
        timeout_s: task.limits.timeout_s,
        overflow_retries: MAX_OVERFLOW_RETRIES,
        http_timeout_ms: GenerateOptions::default().timeout_ms,
        permissions: "unattended: folder-scoped auto mode, every command allowed confined, nothing else, approvals denied after 1s".into(),
        memory,
        tool_cap_chars: (arm == "b" || arm == "m").then_some(TOOL_OUTPUT_CAP_CHARS),
        compaction_pct: (arm == "b").then_some(LINEAR_COMPACTION_RATIO_PCT as u32),
        system_text_chars: SYSTEM_TEXT.chars().count(),
        temperature: env.temperature,
        a_disabled: if arm == "a" { env.a_disable.names() } else { Vec::new() },
        elision: (arm == "a").then(|| env.a_elision_mode()),
        meter: arm == "m" && env.minimal_meter,
    }
}

pub fn settings_a(env: &Env, task: &Task, label: &str, budget_pct: u32, memory: Option<MemoryMode>) -> ArmSettings {
    settings_for(env, task, "a", label, budget_pct, memory)
}

pub fn settings_b(env: &Env, task: &Task) -> ArmSettings {
    settings_for(env, task, "b", "b", 100, None)
}

pub fn settings_m(env: &Env, task: &Task) -> ArmSettings {
    let mut s = settings_for(env, task, "m", "m", 100, None);
    s.overflow_retries = 0;
    s.system_text_chars = minimal_system_text(Path::new("/tmp/agd-eval-run/workspace")).chars().count();
    s
}

fn check_env(rd: &RunDir) -> CheckEnv {
    CheckEnv { home: rd.home.join("check") }
}

fn finish_check(rec: &mut RunRecord, task: &Task, rd: &RunDir, outcome: Outcome) {
    rec.fill_derived();
    let ck = run_check(task, &rd.workspace, &check_env(rd));
    rec.check_exit_code = ck.exit_code;
    rec.check_output_tail = ck.output_tail;
    rec.outcome = match outcome {
        Outcome::Solved if !ck.passed => Outcome::CheckFailed,
        o => o,
    };
    rec.solved = rec.outcome == Outcome::Solved;
}

// ----------------------------------------------------------------------------------------
// Arm B
// ----------------------------------------------------------------------------------------

pub async fn run_arm_b(env: &Env, task: &Task, repeat: u32, spend: &Spend) -> RunRecord {
    run_plain(env, task, repeat, spend, false).await
}

/// Arm M: arm B's loop with one tool, a short system text and no compaction.
pub async fn run_arm_m(env: &Env, task: &Task, repeat: u32, spend: &Spend) -> RunRecord {
    run_plain(env, task, repeat, spend, true).await
}

async fn run_plain(env: &Env, task: &Task, repeat: u32, spend: &Spend, minimal: bool) -> RunRecord {
    let settings = if minimal { settings_m(env, task) } else { settings_b(env, task) };
    let mut rec = RunRecord::empty(task, &settings, repeat, None);
    if spend.reached() {
        return RunRecord::skipped(task, &settings, repeat, None, "spending cap reached");
    }
    let rd = match RunDir::new() {
        Ok(r) => r,
        Err(e) => {
            rec.detail = format!("run directory: {e}");
            return rec;
        }
    };
    if let Err(e) = materialize(task, &rd.workspace).and_then(|()| rd.write_permissions().map_err(|e| super::task::TaskError::Io(e.to_string()))) {
        rec.detail = e.to_string();
        return rec;
    }
    let host = Arc::new(agd_effector::Host::probe(&rd.workspace));
    let broker = Arc::new(ApprovalBroker::new(APPROVAL_TIMEOUT));
    let guarded = match GuardedEffector::open(host, rd.perm.clone(), broker) {
        Ok(g) => Arc::new(g),
        Err(e) => {
            rec.detail = format!("permission engine: {e}");
            return rec;
        }
    };
    let suite = Arc::new(
        BuiltInToolSuite::with_effector_at(&rd.workspace, SharedBackend::new(agd_core::backend::InMemoryBackend::new()), guarded)
            .with_plain_outputs(),
    );
    suite.note_user_text(&task.prompt);
    let tools: Vec<_> = suite
        .core_tool_specs()
        .into_iter()
        .map(|s| s.def)
        .filter(|d| !minimal || d.name == crate::tools::TOOL_BASH)
        .collect();
    let recorder = env.recording_transport();
    let router = Arc::new(env.router(recorder.clone()));
    let cfg = PlainConfig {
        alias: env.model.clone(),
        model: env.model_id.clone(),
        window_tokens: env.window_tokens,
        tool_cap_chars: TOOL_OUTPUT_CAP_CHARS,
        max_steps: task.limits.max_steps,
        system_text: if minimal { minimal_system_text(&rd.workspace) } else { SYSTEM_TEXT.to_string() },
        generate: env.generate_options(),
        max_overflow_retries: if minimal { 0 } else { MAX_OVERFLOW_RETRIES },
        transport_retries: TurnEngineConfig::default().transport_retries,
        transport_retry_backoff_ms: TurnEngineConfig::default().transport_retry_backoff_ms,
        cache_spec: router.ledger().lock().unwrap_or_else(|e| e.into_inner()).cache_spec_for(&env.model_id),
        pricing: env.pricing,
        max_run_usd: spend.remaining(),
        minimal: minimal.then_some(MinimalConfig { meter: env.minimal_meter }),
    };
    let mut lp = PlainLoop::new(cfg, Arc::clone(&router), tools, suite as Arc<dyn ToolExecutor>);
    let start = Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(task.limits.timeout_s), lp.run(&task.prompt)).await;
    rec.wall_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    // The ledger is the router's own record of what the provider reported.
    let (usage, billed, calls) = {
        let l = router.ledger().lock().unwrap_or_else(|e| e.into_inner());
        (l.total_usage(), l.total_cost_usd(), l.call_count())
    };
    rec.tokens = Tokens::from_usage(&usage);
    rec.billed_usd = billed;
    rec.calls = calls;
    spend.add(billed);
    let outcome = match result {
        Err(_) => {
            rec.detail = "wall-clock limit".into();
            // `lp` still holds what it logged before the future was dropped.
            Outcome::Timeout
        }
        Ok(run) => {
            rec.tool_calls = run.tool_calls as u64;
            rec.tool_errors = run.tool_errors as u64;
            rec.tools_by_name = run.tools_by_name.clone();
            rec.calls_without_tool = run.calls_without_tool as u64;
            rec.compactions = run.compactions as u64;
            rec.transport_retries = run.transport_retries as u64;
            rec.per_call = run.calls.iter().map(|c| CallUsage { tokens: Tokens::from_usage(&c.usage), cost_usd: c.usage.cost_usd(&env.pricing), kind: c.kind.to_string(), make_up: None, prefix: None }).collect();
            attach_prefix(&mut rec.per_call, recorder.infos());
            match run.outcome {
                PlainOutcome::Completed => Outcome::Solved,
                PlainOutcome::StepLimit => {
                    rec.detail = "step limit".into();
                    Outcome::StepLimit
                }
                PlainOutcome::CostCap => {
                    rec.detail = "spending cap".into();
                    Outcome::CostCap
                }
                PlainOutcome::ContextFull => {
                    rec.detail = "context window full (arm m does not compact)".into();
                    Outcome::Error
                }
                PlainOutcome::ProviderError(m) => {
                    rec.detail = m;
                    Outcome::Error
                }
            }
        }
    };
    finish_check(&mut rec, task, &rd, outcome);
    rec
}

// ----------------------------------------------------------------------------------------
// Arm A
// ----------------------------------------------------------------------------------------

/// Put the system text where arm A's tier 0 reads it.
fn seed_instructions(store: &Path) -> Result<(), String> {
    let mut b = AexBackend::open(store).map_err(|e| e.to_string())?;
    b.put_in_place(&ShardId::Continuum, &keys::core("instructions"), Prop::Text, SYSTEM_TEXT.as_bytes())
        .map_err(|e| e.to_string())?;
    b.flush().map_err(|e| e.to_string())
}

pub(crate) fn daemon_config(env: &Env, rd: &RunDir, task: &Task, budget_pct: u32) -> DaemonHostConfig {
    let mut cfg = env.agd_config.clone();
    cfg.default_model = env.model.clone();
    cfg.budget_tokens = (env.window_tokens * budget_pct as usize / 100).max(1);
    cfg.elision = env.a_elision_mode();
    cfg.idle_sleep_grace_ms = 3_600_000;
    cfg.effector = crate::config::EffectorMode::Local;
    let mut d = DaemonHostConfig::new(&rd.socket, &rd.store)
        .with_workspace_root(&rd.workspace)
        .with_agd_config(cfg)
        .with_permission_dirs(rd.perm.clone())
        .with_price_refresh(false)
        .with_max_steps_per_turn(task.limits.max_steps)
        .with_approval_timeout(APPROVAL_TIMEOUT)
        .with_temperature(env.temperature)
        .with_tool_ablation(env.a_disable);
    if let Some(t) = &env.transport {
        d = d.with_transport_override(Arc::clone(t));
    }
    d
}

/// One step of arm A: a daemon on the run directory's store, one prompt, the check.
pub(crate) async fn a_step(env: &Env, rd: &RunDir, task: &Task, settings: &ArmSettings, repeat: u32, step: Option<usize>, spend: &Spend) -> RunRecord {
    let mut rec = RunRecord::empty(task, settings, repeat, step);
    if let Err(e) = materialize(task, &rd.workspace).and_then(|()| rd.write_permissions().map_err(|e| super::task::TaskError::Io(e.to_string()))) {
        rec.detail = e.to_string();
        return rec;
    }
    if let Err(e) = seed_instructions(&rd.store) {
        rec.detail = format!("store: {e}");
        return rec;
    }
    let telemetry = MemoryStore::new();
    let recorder = env.recording_transport();
    let daemon = match DaemonHost::start(daemon_config(env, rd, task, settings.budget_pct).with_transport_override(recorder.clone()).with_telemetry_store(Arc::clone(&telemetry) as Arc<dyn TelemetryStore>)).await {
        Ok(d) => d,
        Err(e) => {
            rec.detail = format!("daemon: {e}");
            return rec;
        }
    };
    let outcome = a_drive(env, rd, task, &mut rec, spend).await;
    harvest_telemetry(&mut rec, &telemetry);
    attach_prefix(&mut rec.per_call, recorder.infos());
    // Stop the daemon before anything reads the store or the workspace again.
    let _ = tokio::time::timeout(Duration::from_secs(15), daemon.shutdown()).await;
    finish_check(&mut rec, task, rd, outcome);
    rec
}

async fn a_drive(env: &Env, rd: &RunDir, task: &Task, rec: &mut RunRecord, spend: &Spend) -> Outcome {
    let (mut client, _welcome) = match UnixIpcClient::connect_unix(&rd.socket, ClientInfo::new("agd-eval", "0")).await {
        Ok(c) => c,
        Err(e) => {
            rec.detail = format!("connect: {e}");
            return Outcome::Error;
        }
    };
    if let Err(e) = client.subscribe(None).await {
        rec.detail = format!("subscribe: {e}");
        return Outcome::Error;
    }
    let before = match client.status().await {
        Ok(s) => s,
        Err(e) => {
            rec.detail = format!("status: {e}");
            return Outcome::Error;
        }
    };
    let start = Instant::now();
    let model_alias = (env.agd_config.decider.enabled
        && (env.agd_config.decider.fast_model.is_some()
            || env.agd_config.decider.deep_model.is_some()))
    .then(|| "auto".to_string());
    if let Err(e) = client.submit_prompt("eval", SubmitQueueMode::StartOrSteer, task.prompt.clone(), model_alias).await {
        rec.detail = format!("submit: {e}");
        return Outcome::Error;
    }
    let limit = Duration::from_secs(task.limits.timeout_s);
    let run_cap = spend.remaining();
    let mut run_cost = 0.0;
    let mut outcome = Outcome::Timeout;
    let mut tool_names: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut step_has_tool = false;
    let mut turn_error = String::new();
    rec.detail = "wall-clock limit".into();
    let _ = tokio::time::timeout(limit, async {
        loop {
            match client.next_event().await {
                Ok(Some(agd_client::ServerMessage::Event(ev))) => match ev.kind {
                    TurnEventKind::Usage { model, usage } => {
                        // Started events of a call come before its Usage.
                        rec.calls_without_tool += u64::from(!std::mem::take(&mut step_has_tool));
                        let pricing = crate::config::parse_model_spec(&model)
                            .map(|m| price_of(&m).0)
                            .unwrap_or(env.pricing);
                        let cost = usage.cost_usd(&pricing);
                        run_cost += cost;
                        rec.per_call.push(CallUsage { tokens: Tokens::from_usage(&usage), cost_usd: cost, kind: "step".into(), make_up: None, prefix: None });
                        if run_cost >= run_cap {
                            outcome = Outcome::CostCap;
                            rec.detail = "spending cap".into();
                            return;
                        }
                    }
                    TurnEventKind::ToolCallStarted { tool_call_id, tool_name, .. } => {
                        step_has_tool = true;
                        tool_names.insert(tool_call_id, tool_name);
                    }
                    TurnEventKind::ToolCallFinished { tool_call_id, is_error, .. } => {
                        rec.tool_calls += 1;
                        let name = tool_names.remove(&tool_call_id).unwrap_or_else(|| "unknown".into());
                        *rec.tools_by_name.entry(name).or_default() += 1;
                        rec.tool_errors += u64::from(is_error);
                    }
                    TurnEventKind::ApprovalRequested { .. } => rec.approvals_asked += 1,
                    // The daemon reports why a turn failed only here; keep it for the record.
                    TurnEventKind::AttentionUpdate { summary, .. } if summary.starts_with("turn error") => {
                        turn_error = summary.chars().take(600).collect();
                    }
                    TurnEventKind::RebasePerformed { trigger } => {
                        rec.rebases += 1;
                        *rec.rebases_by_trigger.entry(trigger).or_default() += 1;
                    }
                    TurnEventKind::TurnFinished { outcome: o } => {
                        rec.detail.clear();
                        outcome = match o {
                            TurnOutcome::Completed => Outcome::Solved,
                            TurnOutcome::BudgetExhausted => {
                                rec.detail = "step limit".into();
                                Outcome::StepLimit
                            }
                            other => {
                                rec.detail = if turn_error.is_empty() {
                                    format!("turn ended: {other:?}")
                                } else {
                                    format!("turn ended: {other:?} ({turn_error})")
                                };
                                Outcome::Error
                            }
                        };
                        return;
                    }
                    _ => {}
                },
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => {
                    rec.detail = "the daemon connection closed".into();
                    outcome = Outcome::Error;
                    return;
                }
            }
        }
    })
    .await;
    rec.wall_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    if let Ok(after) = client.status().await {
        let d = |a: u64, b: u64| a.saturating_sub(b);
        let (u, v) = (after.total_usage, before.total_usage);
        rec.tokens = Tokens {
            input: d(u.input_tokens, v.input_tokens),
            cached_read: d(u.cached_input_tokens, v.cached_input_tokens),
            cache_write: d(u.cache_write_tokens, v.cache_write_tokens),
            output: d(u.output_tokens, v.output_tokens),
            reasoning: d(u.reasoning_tokens, v.reasoning_tokens),
        };
        rec.billed_usd = (after.total_billed_usd - before.total_billed_usd).max(0.0);
        rec.calls = d(after.llm_calls, before.llm_calls);
    } else {
        // Fall back to the per-call events.
        rec.calls = rec.per_call.len() as u64;
        rec.billed_usd = rec.per_call.iter().map(|c| c.cost_usd).sum();
    }
    spend.add(rec.billed_usd);
    // Asking for the report makes the daemon's telemetry write its queued call records.
    let _ = client.agatho_report(agd_proto::AgathoWindow::Turn).await;
    outcome
}

/// The mind's calls as the daemon's telemetry recorded them (prompt make-up, call kinds).
fn harvest_telemetry(rec: &mut RunRecord, store: &MemoryStore) {
    let rows = store.scan("raw/call/", usize::MAX, false).unwrap_or_default();
    let calls: Vec<CallRecord> = rows.iter().filter_map(|(_, v)| serde_json::from_slice(v).ok()).collect();
    let mut kinds: BTreeMap<String, KindStat> = BTreeMap::new();
    for c in &calls {
        let k = kinds.entry(c.role.clone()).or_default();
        k.calls += 1;
        k.output_tokens += c.output;
    }
    rec.calls_by_kind = kinds;
    let turns = store.scan("raw/turn/", usize::MAX, false).unwrap_or_default();
    rec.transport_retries = turns
        .iter()
        .filter_map(|(_, v)| serde_json::from_slice::<crate::telemetry::agg::TurnRecord>(v).ok())
        .map(|t| t.transport_retries)
        .sum();
    let mind: Vec<&CallRecord> = calls.iter().filter(|c| c.role == "mind").collect();
    let mut tiers = TierTotals::default();
    for m in mind.iter().filter_map(|c| c.make_up) {
        tiers.calls += 1;
        tiers.tools += m.tools;
        tiers.tier0 += m.tier0;
        tiers.tier1 += m.tier1;
        tiers.tier2_conversation += m.tier2_conversation;
        tiers.tier2_tool_results += m.tier2_tool_results;
    }
    rec.tiers = (tiers.calls > 0).then_some(tiers);
    rec.compaction_points = mind
        .iter()
        .filter_map(|c| c.midturn)
        .map(|m| CompactionPoint {
            prev_real_prompt_tokens: m.prev_real_prompt,
            est_before: m.est_before,
            est_after: m.est_after,
            budget_tokens: m.budget_tokens,
        })
        .collect();
    rec.calibrated_chars_per_token = mind.iter().rev().find_map(|c| c.chars_per_token);
    // The usage events and the telemetry records of the mind's calls are in the same order.
    if mind.len() == rec.per_call.len() {
        for (pc, c) in rec.per_call.iter_mut().zip(&mind) {
            pc.make_up = c.make_up;
        }
    }
}

/// Run `steps` (one task, or the tasks of a sequence in order) on arm A. Every step gets a
/// fresh copy of its starting files at the same workspace path (so the project is the same
/// project to the mind) and its own daemon; what differs between modes is only the store:
/// `Fresh`/`Reset` start every step from an empty one, `Carried`/`Damaged` keep it.
pub async fn run_arm_a(
    env: &Env,
    steps: &[&Task],
    repeat: u32,
    label: &str,
    budget_pct: u32,
    mode: MemoryMode,
    spend: &Spend,
) -> Vec<RunRecord> {
    let mut out = Vec::new();
    let rd = match RunDir::new() {
        Ok(r) => r,
        Err(e) => {
            return steps
                .iter()
                .map(|t| {
                    let mut r = RunRecord::empty(t, &settings_a(env, t, label, budget_pct, Some(mode)), repeat, None);
                    r.detail = format!("run directory: {e}");
                    r
                })
                .collect();
        }
    };
    for (i, task) in steps.iter().enumerate() {
        let memory = (mode != MemoryMode::Fresh).then_some(mode);
        let settings = settings_a(env, task, label, budget_pct, memory);
        let step = (mode != MemoryMode::Fresh).then_some(i + 1);
        if spend.reached() {
            out.push(RunRecord::skipped(task, &settings, repeat, step, "spending cap reached"));
            continue;
        }
        if i > 0 && mode == MemoryMode::Reset {
            let _ = std::fs::remove_dir_all(&rd.store);
            let _ = std::fs::create_dir_all(&rd.store);
        }
        let mut damage = None;
        if i > 0 && mode == MemoryMode::Damaged {
            // The workspace of this step is the starting files; the damage edits it and the store.
            if let Err(e) = materialize(task, &rd.workspace) {
                let mut r = RunRecord::empty(task, &settings, repeat, step);
                r.detail = e.to_string();
                out.push(r);
                continue;
            }
            damage = Some(apply_damage(&rd.store, &rd.workspace, env.damage_share, env.seed ^ ((repeat as u64) << 8) ^ i as u64).unwrap_or_else(|e| DamageRecord::none(env.damage_share, &format!("damage failed: {e}"))));
        }
        let mut rec = a_step_after_damage(env, &rd, task, &settings, repeat, step, spend, damage.is_some()).await;
        if let Some(d) = damage.as_mut()
            && d.notes_stale > 0
            && let Err(e) = assess_after_run(&rd.store, d)
        {
            d.note = format!("{} stale notes could not be assessed after the run: {e}", d.notes_stale);
        }
        rec.damage = damage;
        out.push(rec);
    }
    out
}

/// `a_step`, except that a workspace already damaged by the caller is not materialised again.
#[allow(clippy::too_many_arguments)]
async fn a_step_after_damage(env: &Env, rd: &RunDir, task: &Task, settings: &ArmSettings, repeat: u32, step: Option<usize>, spend: &Spend, keep_workspace: bool) -> RunRecord {
    if !keep_workspace {
        return a_step(env, rd, task, settings, repeat, step, spend).await;
    }
    let mut rec = RunRecord::empty(task, settings, repeat, step);
    if let Err(e) = rd.write_permissions().map_err(|e| e.to_string()).and_then(|()| seed_instructions(&rd.store)) {
        rec.detail = e;
        return rec;
    }
    let telemetry = MemoryStore::new();
    let recorder = env.recording_transport();
    let daemon = match DaemonHost::start(daemon_config(env, rd, task, settings.budget_pct).with_transport_override(recorder.clone()).with_telemetry_store(Arc::clone(&telemetry) as Arc<dyn TelemetryStore>)).await {
        Ok(d) => d,
        Err(e) => {
            rec.detail = format!("daemon: {e}");
            return rec;
        }
    };
    let outcome = a_drive(env, rd, task, &mut rec, spend).await;
    harvest_telemetry(&mut rec, &telemetry);
    attach_prefix(&mut rec.per_call, recorder.infos());
    let _ = tokio::time::timeout(Duration::from_secs(15), daemon.shutdown()).await;
    finish_check(&mut rec, task, rd, outcome);
    rec
}

/// Prices of `model` from the built-in table (the same one both arms' ledgers use).
pub fn price_of(model: &ModelId) -> (ModelPricing, String, ProviderCacheSpec) {
    let mut l = CostLedger::new();
    l.use_builtin_list_prices(true);
    (l.pricing_for(model), l.price_source(model), l.cache_spec_for(model))
}
