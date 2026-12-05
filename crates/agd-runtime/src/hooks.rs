//! Generic lifecycle hook runner (`Wake`, `PreTurn`, pure `Stop`, `PostYield`, `Sleep`,
//! `SessionEnd`) and synchronized epoch-rotated JSONL exchange mirror (`ARCHITECTURE.md` §5).
//!
//! Completely agnostic of any specific external driver or persona: configuration comes
//! strictly from `hooks.toml`, hooks communicate via Claude-Code-compatible JSON over
//! `stdin`/`stdout`, run with `env_clear()` + allowlisted environment + `AGD_NO_HOOKS=1`
//! recursion guard, and read from a crash-safe, epoch-rotated JSONL mirror of
//! `continuum` `stream/*`.

use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use agd_core::schema::{
    AttentionLane, ContentBlock, HookConfig, HookEvent, HookVerdict, ModelId, ProviderId,
    StreamExchange, TaintLevel, TurnOutcome,
};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

/// Environment variable set on every hook child process (and checked before running hooks)
/// to guarantee `agd infer --no-hooks` and nested hook invocations never recurse.
pub const NO_HOOKS_ENV_VAR: &str = "AGD_NO_HOOKS";

/// Strict allowlist of parent environment variables propagated after `cmd.env_clear()`.
pub const ALLOWLISTED_ENV_VARS: &[&str] = &["PATH", "HOME", "LANG", "LC_ALL", "TMPDIR"];

const DEFAULT_TIMEOUT_MS: u64 = 10_000;
const DEFAULT_MAX_STDOUT_BYTES: usize = 64 * 1024;
const DEFAULT_MAX_STOP_RETRIES: usize = 3;
const DEFAULT_MAX_PRE_TURN_CONTEXT_BYTES: usize = 16 * 1024;
const MIRROR_STATE_FILE: &str = "mirror_state.json";

/// Errors returned by the generic hook runner and JSONL exchange mirror.
#[derive(Debug, Error)]
pub enum HookError {
    #[error("fail-closed hook '{hook_name}' failed: {reason}")]
    FailClosed { hook_name: String, reason: String },
    #[error("invalid hooks configuration: {0}")]
    InvalidConfig(String),
    #[error("TOML parse error: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("JSON serialization/deserialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl HookError {
    /// Target TUI attention lane for surfacing this failure.
    pub fn attention_lane(&self) -> AttentionLane {
        match self {
            Self::FailClosed { .. } => AttentionLane::Now,
            _ => AttentionLane::Ambient,
        }
    }
}

pub type Result<T> = std::result::Result<T, HookError>;

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

fn default_max_stdout_bytes() -> usize {
    DEFAULT_MAX_STDOUT_BYTES
}

fn default_max_taint() -> TaintLevel {
    TaintLevel::UntrustedExternal
}

fn default_max_stop_retries() -> usize {
    DEFAULT_MAX_STOP_RETRIES
}

fn default_max_pre_turn_context_bytes() -> usize {
    DEFAULT_MAX_PRE_TURN_CONTEXT_BYTES
}

/// Single lifecycle hook entry parsed from `hooks.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookEntry {
    pub name: String,
    pub event: HookEvent,
    pub command: Vec<String>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_max_stdout_bytes")]
    pub max_stdout_bytes: usize,
    #[serde(default = "default_max_taint")]
    pub max_taint: TaintLevel,
    #[serde(default)]
    pub fail_closed: bool,
}

impl HookEntry {
    /// Convert into the core schema [`HookConfig`] metadata representation.
    pub fn to_core_config(&self) -> HookConfig {
        HookConfig {
            name: self.name.clone(),
            event: self.event,
            command: self.command.clone(),
            timeout_ms: self.timeout_ms,
            max_taint: self.max_taint,
            fail_closed: self.fail_closed,
        }
    }
}

/// Top-level `hooks.toml` configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HooksConfig {
    #[serde(default)]
    pub hooks: Vec<HookEntry>,
    #[serde(default = "default_max_stop_retries")]
    pub max_stop_retries: usize,
    #[serde(default = "default_max_pre_turn_context_bytes")]
    pub max_pre_turn_context_bytes: usize,
}

impl Default for HooksConfig {
    fn default() -> Self {
        Self {
            hooks: Vec::new(),
            max_stop_retries: DEFAULT_MAX_STOP_RETRIES,
            max_pre_turn_context_bytes: DEFAULT_MAX_PRE_TURN_CONTEXT_BYTES,
        }
    }
}

impl HooksConfig {
    /// Parse a `hooks.toml` document from TOML text.
    pub fn from_toml_str(raw: &str) -> Result<Self> {
        let cfg: Self = toml::from_str(raw)?;
        for entry in &cfg.hooks {
            if entry.name.trim().is_empty() {
                return Err(HookError::InvalidConfig(
                    "hook entry name cannot be empty".into(),
                ));
            }
            if entry.command.is_empty() {
                return Err(HookError::InvalidConfig(format!(
                    "hook '{}' must specify a non-empty command vector",
                    entry.name
                )));
            }
        }
        Ok(cfg)
    }

    /// Load `hooks.toml` from disk, returning an empty default config if the file does not exist.
    pub fn load_or_default(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        match fs::read_to_string(path) {
            Ok(contents) => Self::from_toml_str(&contents),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(HookError::Io(err)),
        }
    }

    /// Iterate configured hooks matching `event` in declaration order.
    pub fn hooks_for(&self, event: HookEvent) -> impl Iterator<Item = &HookEntry> {
        self.hooks.iter().filter(move |h| h.event == event)
    }
}

/// Runtime invocation context supplied to every hook lifecycle method.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookContext {
    pub continuum_id: String,
    pub transcript_path: Option<PathBuf>,
    pub cwd: Option<PathBuf>,
    pub no_hooks: bool,
}

impl HookContext {
    /// Construct a context for `continuum_id` with hooks enabled unless `AGD_NO_HOOKS=1` is set.
    pub fn new(continuum_id: impl Into<String>) -> Self {
        Self {
            continuum_id: continuum_id.into(),
            transcript_path: None,
            cwd: None,
            no_hooks: false,
        }
    }

    pub fn with_transcript_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.transcript_path = Some(path.into());
        self
    }

    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn with_no_hooks(mut self, no_hooks: bool) -> Self {
        self.no_hooks = no_hooks;
        self
    }
}

/// Non-fatal hook execution warning emitted when `fail_closed == false`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookWarning {
    pub hook_name: String,
    pub event: HookEvent,
    pub reason: String,
}

/// Result of running `Wake` startup hooks (populates Tier 0 and requests Tier 0+1+2 rebase).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeOutput {
    pub core_text: String,
    pub core_sections: Vec<(String, String)>,
    pub effective_taint: TaintLevel,
    pub trigger_rebase: bool,
    pub hooks_executed: usize,
    pub skipped_no_hooks: bool,
    pub warnings: Vec<HookWarning>,
}

/// Result of running `PreTurn` (`UserPromptSubmit`) hooks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreTurnOutput {
    pub additional_context: Option<String>,
    pub effective_taint: TaintLevel,
    pub deduplicated: bool,
    pub hooks_executed: usize,
    pub skipped_no_hooks: bool,
    pub warnings: Vec<HookWarning>,
}

/// Result of running pure `Stop` veto hooks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopChainResult {
    pub verdict: HookVerdict,
    pub blocked_by: Option<String>,
    pub suppress_output: bool,
    pub effective_taint: TaintLevel,
    pub hooks_executed: usize,
    pub max_retries_reached: bool,
    pub skipped_ineligible: bool,
    pub skipped_no_hooks: bool,
    pub warnings: Vec<HookWarning>,
}

/// Result of running side-effecting `PostYield` hooks once after `Stop` passes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostYieldOutput {
    pub effective_taint: TaintLevel,
    pub hooks_executed: usize,
    pub skipped_no_hooks: bool,
    pub warnings: Vec<HookWarning>,
}

/// Result of running `Sleep` (`ContinuumIdle`) or `SessionEnd` hooks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdleHookOutput {
    pub effective_taint: TaintLevel,
    pub hooks_executed: usize,
    pub skipped_not_idle: bool,
    pub skipped_no_hooks: bool,
    pub warnings: Vec<HookWarning>,
}

/// Check whether `AGD_NO_HOOKS` is active in the current process environment.
pub fn env_no_hooks_active() -> bool {
    std::env::var_os(NO_HOOKS_ENV_VAR).is_some_and(|val| {
        let s = val.to_string_lossy();
        s == "1" || s.eq_ignore_ascii_case("true")
    })
}

/// Strictly gate `Stop` hooks to normal final yields (`!has_tool_use && Completed`).
///
/// Never vetoes `CancelledBySteer`, `InterruptedByCrash`, `BudgetExhausted`,
/// `BlockedByStop`, or intermediate `tool_use` steps.
#[inline]
pub fn can_fire_stop(has_tool_use: bool, outcome: &TurnOutcome) -> bool {
    !has_tool_use && matches!(outcome, TurnOutcome::Completed)
}

/// Strictly gate `Sleep` (`ContinuumIdle`) hooks to true idle quiescence.
///
/// `ClientDetach` never triggers `Sleep`; all three counters must be `0`.
#[inline]
pub fn can_fire_sleep(
    open_tool_calls: usize,
    pending_now_approvals: usize,
    active_workers: usize,
) -> bool {
    open_tool_calls == 0 && pending_now_approvals == 0 && active_workers == 0
}

#[derive(Debug, Serialize)]
struct HookStdinPayload<'a> {
    hook_event_name: &'static str,
    session_id: &'a str,
    continuum_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    transcript_path: Option<&'a Path>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<&'a Path>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_hook_active: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_assistant_message: Option<&'a str>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HookJsonOutput {
    #[serde(default, alias = "additional_context")]
    additional_context: Option<String>,
    #[serde(default, alias = "hook_specific_output")]
    hook_specific_output: Option<HookSpecificOutput>,
    #[serde(default)]
    core: Option<String>,
    #[serde(default)]
    decision: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default, alias = "suppress_output")]
    suppress_output: bool,
    #[serde(default, alias = "continue")]
    continue_flag: Option<bool>,
    #[serde(default, alias = "stop_reason")]
    stop_reason: Option<String>,
    #[serde(default)]
    taint: Option<TaintLevel>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HookSpecificOutput {
    #[serde(default, alias = "hook_event_name")]
    _hook_event_name: Option<String>,
    #[serde(default, alias = "additional_context")]
    additional_context: Option<String>,
    #[serde(default)]
    core: Option<String>,
}

impl HookJsonOutput {
    fn extracted_additional_context(&self) -> Option<String> {
        self.hook_specific_output
            .as_ref()
            .and_then(|h| h.additional_context.clone())
            .or_else(|| self.additional_context.clone())
    }

    fn extracted_core_text(&self) -> Option<String> {
        self.core
            .clone()
            .or_else(|| self.hook_specific_output.as_ref().and_then(|h| h.core.clone()))
            .or_else(|| self.extracted_additional_context())
    }
}

#[derive(Debug)]
struct SubprocessResult {
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
    stdout_truncated: bool,
}

/// Generic subprocess lifecycle hook runner obeying `hooks.toml`, `AGD_NO_HOOKS=1`,
/// `env_clear()`, bounded stdout/stderr, strict timeouts, and monotone `TaintLevel`.
#[derive(Debug, Clone)]
pub struct HookRunner {
    config: HooksConfig,
    force_no_hooks: bool,
}

impl HookRunner {
    /// Construct a hook runner configured by `config`.
    pub fn new(config: HooksConfig) -> Self {
        Self {
            config,
            force_no_hooks: false,
        }
    }

    /// Force-bypass all hooks on this runner (used by `agd infer --no-hooks`).
    pub fn with_no_hooks(mut self, no_hooks: bool) -> Self {
        self.force_no_hooks = no_hooks;
        self
    }

    pub fn config(&self) -> &HooksConfig {
        &self.config
    }

    fn hooks_disabled(&self, ctx: &HookContext) -> bool {
        self.force_no_hooks || ctx.no_hooks || env_no_hooks_active()
    }

    /// Run `Wake` hooks, collecting Tier 0 core sections and triggering Tier 0+1+2 Rebase.
    pub async fn run_wake(&self, ctx: &HookContext) -> Result<WakeOutput> {
        if self.hooks_disabled(ctx) {
            return Ok(WakeOutput {
                core_text: String::new(),
                core_sections: Vec::new(),
                effective_taint: TaintLevel::TrustedUser,
                trigger_rebase: false,
                hooks_executed: 0,
                skipped_no_hooks: true,
                warnings: Vec::new(),
            });
        }

        let payload = build_payload(HookEvent::Wake, ctx, None, None, None, None);
        let mut core_sections = Vec::new();
        let mut effective_taint = TaintLevel::TrustedUser;
        let mut hooks_executed = 0;
        let mut warnings = Vec::new();

        for entry in self.config.hooks_for(HookEvent::Wake) {
            hooks_executed += 1;
            match execute_json_hook(entry, ctx, &payload).await? {
                HookRunOutcome::Parsed { json, taint } => {
                    effective_taint = effective_taint.join(taint);
                    if let Some(text) = json.extracted_core_text()
                        && !text.is_empty()
                    {
                        core_sections.push((entry.name.clone(), text));
                    }
                }
                HookRunOutcome::Warned(warning) => warnings.push(warning),
            }
        }

        let core_text = core_sections
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");

        Ok(WakeOutput {
            core_text,
            core_sections,
            effective_taint,
            trigger_rebase: true,
            hooks_executed,
            skipped_no_hooks: false,
            warnings,
        })
    }

    /// Run `PreTurn` (`UserPromptSubmit`) hooks, capping `additionalContext` and omitting
    /// it when empty or identical to `previous_pre_turn`.
    pub async fn run_pre_turn(
        &self,
        ctx: &HookContext,
        prompt: &str,
        previous_pre_turn: Option<&str>,
    ) -> Result<PreTurnOutput> {
        if self.hooks_disabled(ctx) {
            return Ok(PreTurnOutput {
                additional_context: None,
                effective_taint: TaintLevel::TrustedUser,
                deduplicated: false,
                hooks_executed: 0,
                skipped_no_hooks: true,
                warnings: Vec::new(),
            });
        }

        let payload = build_payload(HookEvent::PreTurn, ctx, Some(prompt), None, None, None);
        let mut chunks = Vec::new();
        let mut effective_taint = TaintLevel::TrustedUser;
        let mut hooks_executed = 0;
        let mut warnings = Vec::new();

        for entry in self.config.hooks_for(HookEvent::PreTurn) {
            hooks_executed += 1;
            match execute_json_hook(entry, ctx, &payload).await? {
                HookRunOutcome::Parsed { json, taint } => {
                    if let Some(text) = json.extracted_additional_context()
                        && !text.trim().is_empty()
                    {
                        effective_taint = effective_taint.join(taint);
                        chunks.push(text);
                    }
                }
                HookRunOutcome::Warned(warning) => warnings.push(warning),
            }
        }

        if chunks.is_empty() {
            return Ok(PreTurnOutput {
                additional_context: None,
                effective_taint,
                deduplicated: false,
                hooks_executed,
                skipped_no_hooks: false,
                warnings,
            });
        }

        let combined = truncate_utf8(
            &chunks.join("\n\n"),
            self.config.max_pre_turn_context_bytes,
        );

        if combined.is_empty() {
            return Ok(PreTurnOutput {
                additional_context: None,
                effective_taint,
                deduplicated: false,
                hooks_executed,
                skipped_no_hooks: false,
                warnings,
            });
        }

        if previous_pre_turn == Some(combined.as_str()) {
            return Ok(PreTurnOutput {
                additional_context: None,
                effective_taint,
                deduplicated: true,
                hooks_executed,
                skipped_no_hooks: false,
                warnings,
            });
        }

        Ok(PreTurnOutput {
            additional_context: Some(combined),
            effective_taint,
            deduplicated: false,
            hooks_executed,
            skipped_no_hooks: false,
            warnings,
        })
    }

    /// Run pure `Stop` veto hooks strictly when [`can_fire_stop`] is true and
    /// `retry_count < max_stop_retries`. Short-circuits on the first blocking veto.
    pub async fn run_stop(
        &self,
        ctx: &HookContext,
        has_tool_use: bool,
        outcome: &TurnOutcome,
        retry_count: usize,
        last_assistant_message: Option<&str>,
    ) -> Result<StopChainResult> {
        if self.hooks_disabled(ctx) {
            return Ok(StopChainResult {
                verdict: HookVerdict::Allow,
                blocked_by: None,
                suppress_output: false,
                effective_taint: TaintLevel::TrustedUser,
                hooks_executed: 0,
                max_retries_reached: false,
                skipped_ineligible: false,
                skipped_no_hooks: true,
                warnings: Vec::new(),
            });
        }

        if !can_fire_stop(has_tool_use, outcome) {
            return Ok(StopChainResult {
                verdict: HookVerdict::Allow,
                blocked_by: None,
                suppress_output: false,
                effective_taint: TaintLevel::TrustedUser,
                hooks_executed: 0,
                max_retries_reached: false,
                skipped_ineligible: true,
                skipped_no_hooks: false,
                warnings: Vec::new(),
            });
        }

        if retry_count >= self.config.max_stop_retries {
            return Ok(StopChainResult {
                verdict: HookVerdict::Allow,
                blocked_by: None,
                suppress_output: false,
                effective_taint: TaintLevel::TrustedUser,
                hooks_executed: 0,
                max_retries_reached: true,
                skipped_ineligible: false,
                skipped_no_hooks: false,
                warnings: Vec::new(),
            });
        }

        let payload = build_payload(
            HookEvent::Stop,
            ctx,
            None,
            Some(retry_count > 0),
            Some(retry_count),
            last_assistant_message,
        );
        let mut effective_taint = TaintLevel::TrustedUser;
        let mut hooks_executed = 0;
        let mut warnings = Vec::new();

        for entry in self.config.hooks_for(HookEvent::Stop) {
            hooks_executed += 1;
            match execute_json_hook(entry, ctx, &payload).await? {
                HookRunOutcome::Parsed { json, taint } => {
                    effective_taint = effective_taint.join(taint);
                    match parse_stop_decision(entry, &json) {
                        Ok(HookVerdict::Allow) => {}
                        Ok(HookVerdict::Block {
                            reason,
                            suppress_output,
                        }) => {
                            return Ok(StopChainResult {
                                verdict: HookVerdict::Block {
                                    reason,
                                    suppress_output,
                                },
                                blocked_by: Some(entry.name.clone()),
                                suppress_output,
                                effective_taint,
                                hooks_executed,
                                max_retries_reached: false,
                                skipped_ineligible: false,
                                skipped_no_hooks: false,
                                warnings,
                            });
                        }
                        Err(reason) => {
                            handle_non_fatal_or_fail_closed(entry, reason, &mut warnings)?;
                        }
                    }
                }
                HookRunOutcome::Warned(warning) => warnings.push(warning),
            }
        }

        Ok(StopChainResult {
            verdict: HookVerdict::Allow,
            blocked_by: None,
            suppress_output: false,
            effective_taint,
            hooks_executed,
            max_retries_reached: false,
            skipped_ineligible: false,
            skipped_no_hooks: false,
            warnings,
        })
    }

    /// Run side-effecting `PostYield` hooks **once** after all `Stop` vetoes pass.
    pub async fn run_post_yield(
        &self,
        ctx: &HookContext,
        last_assistant_message: Option<&str>,
    ) -> Result<PostYieldOutput> {
        if self.hooks_disabled(ctx) {
            return Ok(PostYieldOutput {
                effective_taint: TaintLevel::TrustedUser,
                hooks_executed: 0,
                skipped_no_hooks: true,
                warnings: Vec::new(),
            });
        }

        let payload = build_payload(
            HookEvent::PostYield,
            ctx,
            None,
            None,
            None,
            last_assistant_message,
        );
        let mut effective_taint = TaintLevel::TrustedUser;
        let mut hooks_executed = 0;
        let mut warnings = Vec::new();

        for entry in self.config.hooks_for(HookEvent::PostYield) {
            hooks_executed += 1;
            match execute_json_hook(entry, ctx, &payload).await? {
                HookRunOutcome::Parsed { taint, .. } => {
                    effective_taint = effective_taint.join(taint);
                }
                HookRunOutcome::Warned(warning) => warnings.push(warning),
            }
        }

        Ok(PostYieldOutput {
            effective_taint,
            hooks_executed,
            skipped_no_hooks: false,
            warnings,
        })
    }

    /// Run `Sleep` (`ContinuumIdle`) hooks strictly when [`can_fire_sleep`] is true.
    pub async fn run_sleep(
        &self,
        ctx: &HookContext,
        open_tool_calls: usize,
        pending_now_approvals: usize,
        active_workers: usize,
    ) -> Result<IdleHookOutput> {
        if self.hooks_disabled(ctx) {
            return Ok(IdleHookOutput {
                effective_taint: TaintLevel::TrustedUser,
                hooks_executed: 0,
                skipped_not_idle: false,
                skipped_no_hooks: true,
                warnings: Vec::new(),
            });
        }

        if !can_fire_sleep(open_tool_calls, pending_now_approvals, active_workers) {
            return Ok(IdleHookOutput {
                effective_taint: TaintLevel::TrustedUser,
                hooks_executed: 0,
                skipped_not_idle: true,
                skipped_no_hooks: false,
                warnings: Vec::new(),
            });
        }

        self.run_simple_event(HookEvent::Sleep, ctx).await
    }

    /// Run `SessionEnd` hooks on daemon shutdown.
    pub async fn run_session_end(&self, ctx: &HookContext) -> Result<IdleHookOutput> {
        if self.hooks_disabled(ctx) {
            return Ok(IdleHookOutput {
                effective_taint: TaintLevel::TrustedUser,
                hooks_executed: 0,
                skipped_not_idle: false,
                skipped_no_hooks: true,
                warnings: Vec::new(),
            });
        }

        self.run_simple_event(HookEvent::SessionEnd, ctx).await
    }

    async fn run_simple_event(
        &self,
        event: HookEvent,
        ctx: &HookContext,
    ) -> Result<IdleHookOutput> {
        let payload = build_payload(event, ctx, None, None, None, None);
        let mut effective_taint = TaintLevel::TrustedUser;
        let mut hooks_executed = 0;
        let mut warnings = Vec::new();

        for entry in self.config.hooks_for(event) {
            hooks_executed += 1;
            match execute_json_hook(entry, ctx, &payload).await? {
                HookRunOutcome::Parsed { taint, .. } => {
                    effective_taint = effective_taint.join(taint);
                }
                HookRunOutcome::Warned(warning) => warnings.push(warning),
            }
        }

        Ok(IdleHookOutput {
            effective_taint,
            hooks_executed,
            skipped_not_idle: false,
            skipped_no_hooks: false,
            warnings,
        })
    }
}

enum HookRunOutcome {
    Parsed {
        json: HookJsonOutput,
        taint: TaintLevel,
    },
    Warned(HookWarning),
}

fn event_wire_name(event: HookEvent) -> &'static str {
    match event {
        HookEvent::Wake => "Wake",
        HookEvent::PreTurn => "PreTurn",
        HookEvent::Stop => "Stop",
        HookEvent::PostYield => "PostYield",
        HookEvent::Sleep => "Sleep",
        HookEvent::SessionEnd => "SessionEnd",
    }
}

fn build_payload<'a>(
    event: HookEvent,
    ctx: &'a HookContext,
    prompt: Option<&'a str>,
    stop_hook_active: Option<bool>,
    retry_count: Option<usize>,
    last_assistant_message: Option<&'a str>,
) -> HookStdinPayload<'a> {
    HookStdinPayload {
        hook_event_name: event_wire_name(event),
        session_id: ctx.continuum_id.as_str(),
        continuum_id: ctx.continuum_id.as_str(),
        transcript_path: ctx.transcript_path.as_deref(),
        cwd: ctx.cwd.as_deref(),
        prompt,
        stop_hook_active,
        retry_count,
        last_assistant_message,
    }
}

async fn execute_json_hook(
    entry: &HookEntry,
    ctx: &HookContext,
    payload: &HookStdinPayload<'_>,
) -> Result<HookRunOutcome> {
    let stdin_bytes = serde_json::to_vec(payload)?;
    let run_res = spawn_hook_subprocess(entry, ctx, &stdin_bytes).await;
    let sub = match run_res {
        Ok(sub) => sub,
        Err(reason) => {
            return match handle_non_fatal_or_fail_closed_outcome(entry, reason) {
                Ok(warning) => Ok(HookRunOutcome::Warned(warning)),
                Err(err) => Err(err),
            };
        }
    };

    match sub.exit_code {
        Some(0) => {
            let trimmed = sub.stdout.trim();
            if trimmed.is_empty() {
                if sub.stdout_truncated {
                    let reason = format!(
                        "hook '{}' output exceeded max_stdout_bytes ({})",
                        entry.name, entry.max_stdout_bytes
                    );
                    return match handle_non_fatal_or_fail_closed_outcome(entry, reason) {
                        Ok(warning) => Ok(HookRunOutcome::Warned(warning)),
                        Err(err) => Err(err),
                    };
                }
                let json = HookJsonOutput::default();
                let effective_taint = entry.max_taint.join(json.taint.unwrap_or(entry.max_taint));
                return Ok(HookRunOutcome::Parsed {
                    json,
                    taint: effective_taint,
                });
            }

            match serde_json::from_str::<HookJsonOutput>(trimmed) {
                Ok(json) => {
                    let effective_taint =
                        entry.max_taint.join(json.taint.unwrap_or(entry.max_taint));
                    Ok(HookRunOutcome::Parsed {
                        json,
                        taint: effective_taint,
                    })
                }
                Err(err) => {
                    let reason = if sub.stdout_truncated {
                        format!(
                            "hook '{}' stdout exceeded {} bytes and produced malformed JSON: {err}",
                            entry.name, entry.max_stdout_bytes
                        )
                    } else {
                        format!("hook '{}' produced malformed JSON: {err}", entry.name)
                    };
                    match handle_non_fatal_or_fail_closed_outcome(entry, reason) {
                        Ok(warning) => Ok(HookRunOutcome::Warned(warning)),
                        Err(err) => Err(err),
                    }
                }
            }
        }
        Some(2) if entry.event == HookEvent::Stop => {
            let stderr_trimmed = sub.stderr.trim();
            let stdout_trimmed = sub.stdout.trim();
            let reason = if !stderr_trimmed.is_empty() {
                stderr_trimmed.to_string()
            } else if !stdout_trimmed.is_empty() {
                stdout_trimmed.to_string()
            } else {
                format!("stop hook '{}' exited with code 2", entry.name)
            };
            Ok(HookRunOutcome::Parsed {
                json: HookJsonOutput {
                    decision: Some("block".to_string()),
                    reason: Some(reason),
                    suppress_output: true,
                    ..HookJsonOutput::default()
                },
                taint: entry.max_taint,
            })
        }
        Some(code) => {
            let detail = first_non_empty(&[sub.stderr.trim(), sub.stdout.trim()]);
            let reason = match detail {
                Some(msg) => format!("exited with status {code}: {msg}"),
                None => format!("exited with status {code}"),
            };
            match handle_non_fatal_or_fail_closed_outcome(entry, reason) {
                Ok(warning) => Ok(HookRunOutcome::Warned(warning)),
                Err(err) => Err(err),
            }
        }
        None => {
            let reason = "terminated by signal".to_string();
            match handle_non_fatal_or_fail_closed_outcome(entry, reason) {
                Ok(warning) => Ok(HookRunOutcome::Warned(warning)),
                Err(err) => Err(err),
            }
        }
    }
}

fn parse_stop_decision(
    entry: &HookEntry,
    json: &HookJsonOutput,
) -> std::result::Result<HookVerdict, String> {
    if let Some(decision) = json.decision.as_deref() {
        if decision.eq_ignore_ascii_case("block") {
            let reason = json
                .reason
                .as_deref()
                .or(json.stop_reason.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("blocked by stop hook '{}'", entry.name));
            return Ok(HookVerdict::Block {
                reason,
                suppress_output: json.suppress_output,
            });
        }
        if decision.eq_ignore_ascii_case("allow") {
            if json.continue_flag == Some(false) {
                let reason = json
                    .stop_reason
                    .as_deref()
                    .or(json.reason.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| format!("blocked by stop hook '{}'", entry.name));
                return Ok(HookVerdict::Block {
                    reason,
                    suppress_output: json.suppress_output,
                });
            }
            return Ok(HookVerdict::Allow);
        }
        return Err(format!(
            "hook '{}' returned invalid Stop decision '{decision}'",
            entry.name
        ));
    }

    if json.continue_flag == Some(false) {
        let reason = json
            .stop_reason
            .as_deref()
            .or(json.reason.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("blocked by stop hook '{}'", entry.name));
        return Ok(HookVerdict::Block {
            reason,
            suppress_output: json.suppress_output,
        });
    }

    Ok(HookVerdict::Allow)
}

fn handle_non_fatal_or_fail_closed_outcome(
    entry: &HookEntry,
    reason: String,
) -> Result<HookWarning> {
    if entry.fail_closed {
        Err(HookError::FailClosed {
            hook_name: entry.name.clone(),
            reason,
        })
    } else {
        tracing::warn!(
            hook = %entry.name,
            event = ?entry.event,
            reason = %reason,
            "hook failed; continuing because fail_closed is false"
        );
        Ok(HookWarning {
            hook_name: entry.name.clone(),
            event: entry.event,
            reason,
        })
    }
}

fn handle_non_fatal_or_fail_closed(
    entry: &HookEntry,
    reason: String,
    warnings: &mut Vec<HookWarning>,
) -> Result<()> {
    let warning = handle_non_fatal_or_fail_closed_outcome(entry, reason)?;
    warnings.push(warning);
    Ok(())
}

async fn spawn_hook_subprocess(
    entry: &HookEntry,
    ctx: &HookContext,
    stdin_bytes: &[u8],
) -> std::result::Result<SubprocessResult, String> {
    let Some(program) = entry.command.first() else {
        return Err("empty command vector".into());
    };

    let mut cmd = Command::new(program);
    cmd.args(&entry.command[1..]);
    cmd.env_clear();
    for var in ALLOWLISTED_ENV_VARS {
        if let Some(val) = std::env::var_os(var) {
            cmd.env(var, val);
        }
    }
    cmd.env(NO_HOOKS_ENV_VAR, "1");
    if let Some(cwd) = &ctx.cwd {
        cmd.current_dir(cwd);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .map_err(|err| format!("failed to spawn '{program}': {err}"))?;

    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let timeout_dur = Duration::from_millis(entry.timeout_ms.max(1));
    let max_bytes = entry.max_stdout_bytes;

    let io_future = async {
        let write_stdin = async {
            if let Some(mut stdin) = stdin {
                if let Err(err) = stdin.write_all(stdin_bytes).await
                    && err.kind() != std::io::ErrorKind::BrokenPipe
                {
                    return Err(format!("failed writing hook stdin: {err}"));
                }
                let _ = stdin.shutdown().await;
                drop(stdin);
            }
            Ok::<(), String>(())
        };

        let (stdin_res, stdout_res, stderr_res, status_res) = tokio::join!(
            write_stdin,
            read_bounded(stdout, max_bytes),
            read_bounded(stderr, max_bytes),
            child.wait()
        );

        stdin_res?;
        let (stdout_buf, stdout_truncated) =
            stdout_res.map_err(|err| format!("failed reading hook stdout: {err}"))?;
        let (stderr_buf, _stderr_truncated) =
            stderr_res.map_err(|err| format!("failed reading hook stderr: {err}"))?;
        let status = status_res.map_err(|err| format!("failed waiting for hook: {err}"))?;

        Ok(SubprocessResult {
            exit_code: status.code(),
            stdout: String::from_utf8_lossy(&stdout_buf).into_owned(),
            stderr: String::from_utf8_lossy(&stderr_buf).into_owned(),
            stdout_truncated,
        })
    };

    match tokio::time::timeout(timeout_dur, io_future).await {
        Ok(res) => res,
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            Err(format!("timed out after {} ms", entry.timeout_ms.max(1)))
        }
    }
}

async fn read_bounded<R: AsyncRead + Unpin>(
    reader: Option<R>,
    max_bytes: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    let Some(reader) = reader else {
        return Ok((Vec::new(), false));
    };
    let mut buf = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    reader.take(limit).read_to_end(&mut buf).await?;
    let truncated = buf.len() > max_bytes;
    if truncated {
        buf.truncate(max_bytes);
    }
    Ok((buf, truncated))
}

fn first_non_empty<'a>(candidates: &[&'a str]) -> Option<&'a str> {
    candidates.iter().copied().find(|s| !s.is_empty())
}

fn truncate_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    input[..end].to_string()
}

/// Atomically persisted epoch + sequence cursor for [`JsonlExchangeMirror`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorState {
    pub epoch_id: u64,
    pub jsonl_synced_seq: u64,
}

impl Default for MirrorState {
    fn default() -> Self {
        Self {
            epoch_id: 1,
            jsonl_synced_seq: 0,
        }
    }
}

/// Synchronized, crash-recoverable, epoch-rotated Claude-compatible JSONL mirror
/// backed by `continuum` `stream/*` as the sole source of truth (`ARCHITECTURE.md` §5.2).
#[derive(Debug, Clone)]
pub struct JsonlExchangeMirror {
    base_dir: PathBuf,
    state: MirrorState,
}

impl JsonlExchangeMirror {
    /// Open or initialize a JSONL exchange mirror inside `base_dir`.
    pub fn open(base_dir: impl AsRef<Path>) -> Result<Self> {
        let base_dir = base_dir.as_ref().to_path_buf();
        fs::create_dir_all(&base_dir)?;
        let state_path = base_dir.join(MIRROR_STATE_FILE);
        let state = if state_path.exists() {
            let raw = fs::read_to_string(&state_path)?;
            serde_json::from_str::<MirrorState>(&raw)?
        } else {
            let initial = MirrorState::default();
            persist_state_atomic(&base_dir, &state_path, &initial)?;
            initial
        };
        Ok(Self { base_dir, state })
    }

    pub fn epoch_id(&self) -> u64 {
        self.state.epoch_id
    }

    pub fn jsonl_synced_seq(&self) -> u64 {
        self.state.jsonl_synced_seq
    }

    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    pub fn state_path(&self) -> PathBuf {
        self.base_dir.join(MIRROR_STATE_FILE)
    }

    pub fn active_epoch_path(&self) -> PathBuf {
        self.epoch_path(self.state.epoch_id)
    }

    fn epoch_path(&self, epoch_id: u64) -> PathBuf {
        self.base_dir.join(format!("epoch-{epoch_id:06}.jsonl"))
    }

    /// Truncate any partial/corrupt trailing line (or uncommitted half-exchange) from the
    /// active epoch `.jsonl` file, append all exchanges with `seq > jsonl_synced_seq` in
    /// Claude-compatible JSONL format (preserving `tool_use` blocks), and atomically
    /// advance `jsonl_synced_seq`.
    pub fn recover_and_sync(
        &mut self,
        exchanges: &[StreamExchange],
        continuum_id: &str,
    ) -> Result<PathBuf> {
        let active_path = self.active_epoch_path();
        truncate_partial_trailing_lines(&active_path, self.state.jsonl_synced_seq)?;

        let mut pending: Vec<&StreamExchange> = exchanges
            .iter()
            .filter(|ex| ex.seq > self.state.jsonl_synced_seq)
            .collect();
        pending.sort_by_key(|ex| ex.seq);

        if pending.is_empty() {
            if !active_path.exists() {
                OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(false)
                    .open(&active_path)?;
            }
            return Ok(active_path);
        }

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&active_path)?;

        let mut max_seq = self.state.jsonl_synced_seq;
        for exchange in pending {
            let lines = encode_exchange_jsonl_lines(exchange, continuum_id, false)?;
            for line in lines {
                file.write_all(line.as_bytes())?;
                file.write_all(b"\n")?;
            }
            max_seq = max_seq.max(exchange.seq);
        }
        file.flush()?;
        file.sync_all()?;

        self.state.jsonl_synced_seq = max_seq;
        persist_state_atomic(&self.base_dir, &self.state_path(), &self.state)?;
        Ok(active_path)
    }

    /// Rotate to a fresh epoch `.jsonl` file on Wake-to-Sleep transition while preserving
    /// `jsonl_synced_seq` so prior epochs are never re-emitted or re-scanned.
    pub fn rotate_epoch(&mut self) -> Result<PathBuf> {
        self.state.epoch_id = self.state.epoch_id.saturating_add(1);
        persist_state_atomic(&self.base_dir, &self.state_path(), &self.state)?;

        let next_path = self.active_epoch_path();
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&next_path)?;
        file.sync_all()?;
        Ok(next_path)
    }
}

fn persist_state_atomic(base_dir: &Path, state_path: &Path, state: &MirrorState) -> Result<()> {
    let encoded = serde_json::to_vec_pretty(state)?;
    let mut tmp = NamedTempFile::new_in(base_dir)?;
    tmp.write_all(&encoded)?;
    tmp.write_all(b"\n")?;
    tmp.as_file().sync_all()?;
    tmp.persist(state_path).map_err(|e| HookError::Io(e.error))?;
    Ok(())
}

fn truncate_partial_trailing_lines(path: &Path, committed_seq: u64) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }

    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if bytes.is_empty() {
        return Ok(());
    }

    let mut cursor = 0usize;
    let mut valid_end = 0usize;

    while cursor < bytes.len() {
        let Some(rel_nl) = bytes[cursor..].iter().position(|&b| b == b'\n') else {
            // Trailing line lacks a newline terminator (crash-split partial write).
            break;
        };
        let line_end = cursor + rel_nl + 1;
        let mut line = &bytes[cursor..cursor + rel_nl];
        if line.ends_with(b"\r") {
            line = &line[..line.len() - 1];
        }

        let trimmed = trim_ascii_whitespace(line);
        if trimmed.is_empty() {
            cursor = line_end;
            continue;
        }

        let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(trimmed) else {
            // Corrupt trailing JSON line.
            break;
        };

        if let Some(line_seq) = parsed.get("seq").and_then(|v| v.as_u64())
            && line_seq > committed_seq
        {
            // Crash occurred after appending uncommitted exchange lines and before committing state.
            break;
        }

        valid_end = line_end;
        cursor = line_end;
    }

    if valid_end < bytes.len() {
        file.set_len(valid_end as u64)?;
        file.seek(SeekFrom::End(0))?;
        file.sync_all()?;
    }

    Ok(())
}

fn trim_ascii_whitespace(mut slice: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = slice.split_first() {
        if first.is_ascii_whitespace() {
            slice = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = slice.split_last() {
        if last.is_ascii_whitespace() {
            slice = rest;
        } else {
            break;
        }
    }
    slice
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonlRecord<'a> {
    #[serde(rename = "type")]
    record_type: &'static str,
    session_id: &'a str,
    seq: u64,
    is_sidechain: bool,
    timestamp_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    message: JsonlMessage,
}

fn format_model_id(id: &ModelId) -> String {
    let provider = match id.provider {
        ProviderId::Anthropic => "anthropic",
        ProviderId::OpenAi => "openai",
        ProviderId::Gemini => "gemini",
        ProviderId::Synthetic => "synthetic",
        ProviderId::Local => "local",
        ProviderId::Codex => "codex",
        ProviderId::Agy => "agy",
    };
    format!("{provider}:{}", id.model)
}

#[derive(Debug, Serialize)]
struct JsonlMessage {
    role: &'static str,
    content: Vec<serde_json::Value>,
}

fn encode_exchange_jsonl_lines(
    exchange: &StreamExchange,
    continuum_id: &str,
    is_sidechain: bool,
) -> Result<Vec<String>> {
    let mut lines = Vec::new();

    // 1. User boundary line.
    let mut user_content = Vec::new();
    if let Some(pre_turn) = &exchange.pre_turn_context
        && !pre_turn.is_empty()
    {
        user_content.push(serde_json::json!({
            "type": "text",
            "text": pre_turn,
        }));
    }
    if !exchange.user_text.is_empty() || (user_content.is_empty() && exchange.images.is_empty()) {
        user_content.push(serde_json::json!({
            "type": "text",
            "text": exchange.user_text,
        }));
    }
    for img in &exchange.images {
        user_content.push(serde_json::json!({
            "type": "image",
            "id": img.id,
            "media_type": img.media_type,
            "caption": img.caption,
        }));
    }

    lines.push(serde_json::to_string(&JsonlRecord {
        record_type: "user",
        session_id: continuum_id,
        seq: exchange.seq,
        is_sidechain,
        timestamp_ms: exchange.timestamp_ms,
        model: None,
        message: JsonlMessage {
            role: "user",
            content: user_content,
        },
    })?);

    // 2. Assistant steps and paired tool_result user lines.
    for step in &exchange.steps {
        let mut assistant_content = Vec::new();
        for block in &step.blocks {
            match block {
                ContentBlock::Text { text } => {
                    assistant_content.push(serde_json::json!({
                        "type": "text",
                        "text": text,
                    }));
                }
                ContentBlock::Reasoning(blob) => {
                    assistant_content.push(serde_json::json!({
                        "type": "thinking",
                        "thinking": blob.payload,
                        "signature": blob.signature,
                    }));
                }
                ContentBlock::ToolUse(call) => {
                    assistant_content.push(serde_json::json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.name,
                        "input": call.arguments,
                    }));
                }
                ContentBlock::ToolResult(tr) => {
                    assistant_content.push(serde_json::json!({
                        "type": "tool_result",
                        "tool_use_id": tr.tool_call_id,
                        "content": tr.content,
                        "is_error": tr.is_error,
                    }));
                }
                ContentBlock::Image(img) => {
                    assistant_content.push(serde_json::json!({
                        "type": "image",
                        "id": img.id,
                        "media_type": img.media_type,
                        "caption": img.caption,
                    }));
                }
            }
        }

        if !assistant_content.is_empty() {
            lines.push(serde_json::to_string(&JsonlRecord {
                record_type: "assistant",
                session_id: continuum_id,
                seq: exchange.seq,
                is_sidechain,
                timestamp_ms: exchange.timestamp_ms,
                model: Some(format_model_id(&step.model)),
                message: JsonlMessage {
                    role: "assistant",
                    content: assistant_content,
                },
            })?);
        }

        if !step.tool_results.is_empty() || !step.post_tool_notices.is_empty() {
            let mut result_content = Vec::new();
            for tr in &step.tool_results {
                result_content.push(serde_json::json!({
                    "type": "tool_result",
                    "tool_use_id": tr.tool_call_id,
                    "content": tr.content,
                    "is_error": tr.is_error,
                }));
            }
            for notice in &step.post_tool_notices {
                if !notice.is_empty() {
                    result_content.push(serde_json::json!({
                        "type": "text",
                        "text": notice,
                    }));
                }
            }
            if !result_content.is_empty() {
                lines.push(serde_json::to_string(&JsonlRecord {
                    record_type: "user",
                    session_id: continuum_id,
                    seq: exchange.seq,
                    is_sidechain,
                    timestamp_ms: exchange.timestamp_ms,
                    model: None,
                    message: JsonlMessage {
                        role: "user",
                        content: result_content,
                    },
                })?);
            }
        }
    }

    if let TurnOutcome::BlockedByStop { reason } = &exchange.outcome {
        lines.push(serde_json::to_string(&JsonlRecord {
            record_type: "user",
            session_id: continuum_id,
            seq: exchange.seq,
            is_sidechain,
            timestamp_ms: exchange.timestamp_ms,
            model: None,
            message: JsonlMessage {
                role: "user",
                content: vec![serde_json::json!({
                    "type": "text",
                    "text": format!("[stop_hook_redirect] {reason}"),
                })],
            },
        })?);
    }

    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_core::schema::{AssistantStep, InputSource, ModelId, ProviderId, ToolCall, ToolResult};

    fn sh_hook(
        name: &str,
        event: HookEvent,
        script: &str,
        max_taint: TaintLevel,
        fail_closed: bool,
    ) -> HookEntry {
        HookEntry {
            name: name.into(),
            event,
            command: vec!["/bin/sh".into(), "-c".into(), script.into()],
            timeout_ms: 2_000,
            max_stdout_bytes: 16 * 1024,
            max_taint,
            fail_closed,
        }
    }

    #[test]
    fn hooks_toml_parses_defaults_and_entries() {
        let raw = r#"
            max_stop_retries = 3

            [[hooks]]
            name = "wake_context"
            event = "wake"
            command = ["/bin/sh", "-c", "echo '{}'"]
            timeout_ms = 500
            max_stdout_bytes = 4096
            max_taint = "local_repo"
            fail_closed = true
        "#;
        let cfg = HooksConfig::from_toml_str(raw).unwrap();
        assert_eq!(cfg.max_stop_retries, 3);
        assert_eq!(cfg.hooks.len(), 1);
        assert_eq!(cfg.hooks[0].event, HookEvent::Wake);
        assert_eq!(cfg.hooks[0].max_taint, TaintLevel::LocalRepo);
        assert!(cfg.hooks[0].fail_closed);
    }

    #[tokio::test]
    async fn env_hygiene_and_no_hooks_guard_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran.txt");
        let env_dump = dir.path().join("env.txt");

        let runner = HookRunner::new(HooksConfig {
            hooks: vec![sh_hook(
                "env_check",
                HookEvent::PreTurn,
                &format!(
                    "env > '{}' && touch '{}' && printf '{{\"additionalContext\":\"ok\",\"taint\":\"trusted_user\"}}'",
                    env_dump.display(),
                    marker.display()
                ),
                TaintLevel::LocalRepo,
                true,
            )],
            ..HooksConfig::default()
        });

        // 1. AGD_NO_HOOKS flag in HookContext immediately no-ops all hooks.
        let disabled_ctx = HookContext::new("cont-1").with_no_hooks(true);
        let skipped = runner.run_pre_turn(&disabled_ctx, "hi", None).await.unwrap();
        assert!(skipped.skipped_no_hooks);
        assert!(skipped.additional_context.is_none());
        assert!(!marker.exists());

        // 2. Active hook clears env and sets AGD_NO_HOOKS=1 for recursion protection.
        let ctx = HookContext::new("cont-1");
        let out = runner.run_pre_turn(&ctx, "hi", None).await.unwrap();
        assert!(!out.skipped_no_hooks);
        assert_eq!(out.additional_context.as_deref(), Some("ok"));
        // Effective taint is max(entry.max_taint=LocalRepo, json.taint=TrustedUser) = LocalRepo.
        assert_eq!(out.effective_taint, TaintLevel::LocalRepo);
        assert!(marker.exists());

        let env_contents = fs::read_to_string(&env_dump).unwrap();
        assert!(env_contents.lines().any(|l| l == "AGD_NO_HOOKS=1"));
        for line in env_contents.lines() {
            let key = line.split('=').next().unwrap_or("");
            assert!(
                key == NO_HOOKS_ENV_VAR
                    || ALLOWLISTED_ENV_VARS.contains(&key)
                    || matches!(key, "PWD" | "SHLVL" | "_"),
                "unexpected leaked env var in hook child: {line}"
            );
        }
    }

    #[tokio::test]
    async fn pre_turn_extracts_hook_specific_output_caps_and_deduplicates() {
        let runner = HookRunner::new(HooksConfig {
            hooks: vec![sh_hook(
                "ctx_injector",
                HookEvent::PreTurn,
                r#"printf '{"hookSpecificOutput":{"hookEventName":"UserPromptSubmit","additionalContext":"alpha-beta-gamma"},"taint":"untrusted_external"}'"#,
                TaintLevel::TrustedUser,
                true,
            )],
            max_stop_retries: 3,
            max_pre_turn_context_bytes: 10,
        });

        let ctx = HookContext::new("cont-2");
        let first = runner.run_pre_turn(&ctx, "turn 1", None).await.unwrap();
        assert_eq!(first.additional_context.as_deref(), Some("alpha-beta"));
        assert_eq!(first.effective_taint, TaintLevel::UntrustedExternal);
        assert!(!first.deduplicated);

        // Identical capped output against previous_pre_turn is omitted cleanly.
        let second = runner
            .run_pre_turn(&ctx, "turn 2", first.additional_context.as_deref())
            .await
            .unwrap();
        assert_eq!(second.additional_context, None);
        assert!(second.deduplicated);
    }

    #[tokio::test]
    async fn stop_short_circuits_exit_code_2_retries_and_non_vetoable_outcomes() {
        let dir = tempfile::tempdir().unwrap();
        let second_marker = dir.path().join("second_stop_ran");
        let stdin_log = dir.path().join("stdin.json");

        let runner = HookRunner::new(HooksConfig {
            hooks: vec![
                sh_hook(
                    "first_veto",
                    HookEvent::Stop,
                    &format!(
                        "cat > '{}' && printf '{{\"decision\":\"block\",\"reason\":\"missing tests\"}}'",
                        stdin_log.display()
                    ),
                    TaintLevel::TrustedUser,
                    true,
                ),
                sh_hook(
                    "second_check",
                    HookEvent::Stop,
                    &format!("touch '{}' && printf '{{\"decision\":\"allow\"}}'", second_marker.display()),
                    TaintLevel::TrustedUser,
                    true,
                ),
            ],
            max_stop_retries: 2,
            ..HooksConfig::default()
        });

        let ctx = HookContext::new("cont-stop");

        // 1. Non-vetoable outcomes (`CancelledBySteer`, intermediate `has_tool_use`, crash, budget)
        // never run Stop hooks.
        assert!(!can_fire_stop(false, &TurnOutcome::CancelledBySteer));
        assert!(!can_fire_stop(false, &TurnOutcome::InterruptedByCrash));
        assert!(!can_fire_stop(false, &TurnOutcome::BudgetExhausted));
        assert!(!can_fire_stop(true, &TurnOutcome::Completed));
        assert!(can_fire_stop(false, &TurnOutcome::Completed));

        let steer_res = runner
            .run_stop(&ctx, false, &TurnOutcome::CancelledBySteer, 0, None)
            .await
            .unwrap();
        assert!(steer_res.skipped_ineligible);
        assert_eq!(steer_res.verdict, HookVerdict::Allow);
        assert_eq!(steer_res.hooks_executed, 0);

        let tool_res = runner
            .run_stop(&ctx, true, &TurnOutcome::Completed, 0, None)
            .await
            .unwrap();
        assert!(tool_res.skipped_ineligible);
        assert_eq!(tool_res.hooks_executed, 0);

        // 2. First Stop hook blocks and short-circuits before second runs; stop_hook_active=false on retry 0.
        let r0 = runner
            .run_stop(&ctx, false, &TurnOutcome::Completed, 0, Some("draft"))
            .await
            .unwrap();
        assert_eq!(
            r0.verdict,
            HookVerdict::Block {
                reason: "missing tests".into(),
                suppress_output: false
            }
        );
        assert_eq!(r0.blocked_by.as_deref(), Some("first_veto"));
        assert_eq!(r0.hooks_executed, 1);
        assert!(!second_marker.exists());
        let logged0: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&stdin_log).unwrap()).unwrap();
        assert_eq!(logged0["stop_hook_active"], serde_json::json!(false));

        // 3. Retry 1 sets stop_hook_active=true.
        let r1 = runner
            .run_stop(&ctx, false, &TurnOutcome::Completed, 1, Some("draft 2"))
            .await
            .unwrap();
        assert!(matches!(r1.verdict, HookVerdict::Block { .. }));
        let logged1: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&stdin_log).unwrap()).unwrap();
        assert_eq!(logged1["stop_hook_active"], serde_json::json!(true));

        // 4. Retry 2 hits max_stop_retries=2 -> stops vetoing so turn yields cleanly.
        let r2 = runner
            .run_stop(&ctx, false, &TurnOutcome::Completed, 2, Some("draft 3"))
            .await
            .unwrap();
        assert!(r2.max_retries_reached);
        assert_eq!(r2.verdict, HookVerdict::Allow);
        assert_eq!(r2.hooks_executed, 0);

        // 5. Exit code 2 on Stop supplies blocking veto with suppress_output=true from stderr.
        let exit2_runner = HookRunner::new(HooksConfig {
            hooks: vec![sh_hook(
                "exit2_veto",
                HookEvent::Stop,
                "echo '  lint failed on stderr  ' >&2; exit 2",
                TaintLevel::LocalRepo,
                true,
            )],
            ..HooksConfig::default()
        });
        let r_exit2 = exit2_runner
            .run_stop(&ctx, false, &TurnOutcome::Completed, 0, None)
            .await
            .unwrap();
        assert_eq!(
            r_exit2.verdict,
            HookVerdict::Block {
                reason: "lint failed on stderr".into(),
                suppress_output: true
            }
        );
        assert!(r_exit2.suppress_output);
    }

    #[tokio::test]
    async fn post_yield_runs_once_and_wake_triggers_rebase() {
        let dir = tempfile::tempdir().unwrap();
        let count_file = dir.path().join("post_yield_count.txt");

        let runner = HookRunner::new(HooksConfig {
            hooks: vec![
                sh_hook(
                    "wake_core",
                    HookEvent::Wake,
                    r#"printf '{"core":"invariant guard"}'"#,
                    TaintLevel::TrustedUser,
                    true,
                ),
                sh_hook(
                    "allow_stop",
                    HookEvent::Stop,
                    r#"printf '{"decision":"allow"}'"#,
                    TaintLevel::TrustedUser,
                    true,
                ),
                sh_hook(
                    "audit_log",
                    HookEvent::PostYield,
                    &format!("echo x >> '{}'", count_file.display()),
                    TaintLevel::LocalRepo,
                    false,
                ),
            ],
            ..HooksConfig::default()
        });

        let ctx = HookContext::new("cont-py");
        let wake = runner.run_wake(&ctx).await.unwrap();
        assert!(wake.trigger_rebase);
        assert_eq!(wake.core_text, "invariant guard");
        assert_eq!(wake.effective_taint, TaintLevel::TrustedUser);

        let stop = runner
            .run_stop(&ctx, false, &TurnOutcome::Completed, 0, Some("final"))
            .await
            .unwrap();
        assert_eq!(stop.verdict, HookVerdict::Allow);
        assert!(!count_file.exists());

        let post = runner.run_post_yield(&ctx, Some("final")).await.unwrap();
        assert_eq!(post.hooks_executed, 1);
        assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);
    }

    #[tokio::test]
    async fn fail_closed_vs_warn_and_continue_on_crash_timeout_and_bad_json() {
        let ctx = HookContext::new("cont-err");

        // Warn and continue when fail_closed=false across bad JSON, non-zero exit, and timeout.
        let mut timeout_hook = sh_hook(
            "slow",
            HookEvent::PreTurn,
            "sleep 5",
            TaintLevel::LocalRepo,
            false,
        );
        timeout_hook.timeout_ms = 40;

        let warn_runner = HookRunner::new(HooksConfig {
            hooks: vec![
                sh_hook("bad_json", HookEvent::PreTurn, "printf 'not-json'", TaintLevel::LocalRepo, false),
                sh_hook("non_zero", HookEvent::PreTurn, "echo boom >&2; exit 7", TaintLevel::LocalRepo, false),
                timeout_hook,
            ],
            ..HooksConfig::default()
        });
        let warn_out = warn_runner.run_pre_turn(&ctx, "hello", None).await.unwrap();
        assert_eq!(warn_out.hooks_executed, 3);
        assert_eq!(warn_out.additional_context, None);
        assert_eq!(warn_out.warnings.len(), 3);

        // Fail closed escalates to AttentionLane::Now.
        let fail_runner = HookRunner::new(HooksConfig {
            hooks: vec![sh_hook(
                "strict_guard",
                HookEvent::Stop,
                "echo integrity check crashed >&2; exit 1",
                TaintLevel::TrustedUser,
                true,
            )],
            ..HooksConfig::default()
        });
        let err = fail_runner
            .run_stop(&ctx, false, &TurnOutcome::Completed, 0, None)
            .await
            .unwrap_err();
        assert_eq!(err.attention_lane(), AttentionLane::Now);
        assert!(matches!(
            err,
            HookError::FailClosed { ref hook_name, .. } if hook_name == "strict_guard"
        ));

        // Bounded stdout truncates oversized output and refuses malformed/truncated JSON.
        let mut bounded_hook = sh_hook(
            "noisy",
            HookEvent::PreTurn,
            "printf '{\"additionalContext\":\"%0200d\"}' 0",
            TaintLevel::LocalRepo,
            true,
        );
        bounded_hook.max_stdout_bytes = 32;
        let bounded_runner = HookRunner::new(HooksConfig {
            hooks: vec![bounded_hook],
            ..HooksConfig::default()
        });
        let bounded_err = bounded_runner
            .run_pre_turn(&ctx, "hello", None)
            .await
            .unwrap_err();
        assert!(matches!(bounded_err, HookError::FailClosed { .. }));
    }

    #[tokio::test]
    async fn can_fire_sleep_gates_strictly_on_zero_open_work() {
        assert!(can_fire_sleep(0, 0, 0));
        assert!(!can_fire_sleep(1, 0, 0));
        assert!(!can_fire_sleep(0, 1, 0));
        assert!(!can_fire_sleep(0, 0, 1));

        let dir = tempfile::tempdir().unwrap();
        let sleep_marker = dir.path().join("slept");
        let runner = HookRunner::new(HooksConfig {
            hooks: vec![sh_hook(
                "on_sleep",
                HookEvent::Sleep,
                &format!("touch '{}'", sleep_marker.display()),
                TaintLevel::TrustedUser,
                true,
            )],
            ..HooksConfig::default()
        });
        let ctx = HookContext::new("cont-sleep");

        let blocked = runner.run_sleep(&ctx, 1, 0, 0).await.unwrap();
        assert!(blocked.skipped_not_idle);
        assert!(!sleep_marker.exists());

        let allowed = runner.run_sleep(&ctx, 0, 0, 0).await.unwrap();
        assert!(!allowed.skipped_not_idle);
        assert_eq!(allowed.hooks_executed, 1);
        assert!(sleep_marker.exists());
    }

    #[tokio::test]
    async fn jsonl_exchange_mirror_recovers_partial_lines_syncs_tools_and_rotates() {
        let dir = tempfile::tempdir().unwrap();
        let mut mirror = JsonlExchangeMirror::open(dir.path()).unwrap();
        assert_eq!(mirror.epoch_id(), 1);
        assert_eq!(mirror.jsonl_synced_seq(), 0);

        let ex1 = StreamExchange {
            node: None,
            seq: 1,
            source: InputSource::InteractiveUser,
            user_text: "inspect cargo".into(),
            pre_turn_context: Some("focus: runtime".into()),
            images: Vec::new(),
            taint: TaintLevel::TrustedUser,
            steps: vec![AssistantStep {
                model: ModelId::new(ProviderId::Anthropic, "claude-sonnet"),
                blocks: vec![
                    ContentBlock::Text {
                        text: "Checking status.".into(),
                    },
                    ContentBlock::ToolUse(ToolCall {
                        id: "tc_1".into(),
                        name: "bash".into(),
                        arguments: serde_json::json!({"cmd": "git status"}),
                        malformed: None,
                        repaired: false,
                    }),
                ],
                tool_results: vec![ToolResult {
                    tool_call_id: "tc_1".into(),
                    content: "clean".into(),
                    is_error: false,
                    taint: TaintLevel::LocalRepo,
                }],
                post_tool_notices: Vec::new(),
            }],
            outcome: TurnOutcome::Completed,
            timestamp_ms: 1_000,
        };

        let epoch1_path = mirror
            .recover_and_sync(std::slice::from_ref(&ex1), "cont-abc")
            .unwrap();
        assert_eq!(mirror.jsonl_synced_seq(), 1);

        // Verify tool_use + sessionId + isSidechain:false were persisted.
        let initial_lines: Vec<serde_json::Value> = fs::read_to_string(&epoch1_path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(initial_lines.len(), 3);
        assert_eq!(initial_lines[0]["type"], "user");
        assert_eq!(initial_lines[0]["sessionId"], "cont-abc");
        assert_eq!(initial_lines[0]["isSidechain"], false);
        assert_eq!(initial_lines[1]["type"], "assistant");
        assert_eq!(initial_lines[1]["model"], "anthropic:claude-sonnet");
        assert_eq!(initial_lines[1]["message"]["content"][1]["type"], "tool_use");
        assert_eq!(initial_lines[1]["message"]["content"][1]["id"], "tc_1");
        assert_eq!(initial_lines[2]["type"], "user");
        assert_eq!(initial_lines[2]["message"]["content"][0]["type"], "tool_result");

        // Simulate crash leaving a partial trailing JSON line + uncommitted seq=2 line.
        let mut crashed_file = OpenOptions::new().append(true).open(&epoch1_path).unwrap();
        writeln!(
            crashed_file,
            "{{\"type\":\"user\",\"sessionId\":\"cont-abc\",\"seq\":2,\"isSidechain\":false,\"message\":{{}}}}"
        )
        .unwrap();
        write!(crashed_file, "{{\"type\":\"assistant\",\"partial\":").unwrap();
        drop(crashed_file);

        // Reopen mirror from disk sidecar and recover + sync ex2.
        let mut reopened = JsonlExchangeMirror::open(dir.path()).unwrap();
        assert_eq!(reopened.jsonl_synced_seq(), 1);

        let ex2 = StreamExchange {
            node: None,
            seq: 2,
            source: InputSource::InteractiveUser,
            user_text: "next step".into(),
            pre_turn_context: None,
            images: Vec::new(),
            taint: TaintLevel::TrustedUser,
            steps: vec![AssistantStep {
                model: ModelId::new(ProviderId::Anthropic, "claude-sonnet"),
                blocks: vec![ContentBlock::Text {
                    text: "Done.".into(),
                }],
                tool_results: Vec::new(),
                post_tool_notices: Vec::new(),
            }],
            outcome: TurnOutcome::Completed,
            timestamp_ms: 2_000,
        };

        let synced_path = reopened
            .recover_and_sync(&[ex1.clone(), ex2.clone()], "cont-abc")
            .unwrap();
        assert_eq!(synced_path, epoch1_path);
        assert_eq!(reopened.jsonl_synced_seq(), 2);

        let recovered_lines: Vec<serde_json::Value> = fs::read_to_string(&synced_path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        // 3 lines from ex1 + 2 lines from ex2 (no duplicates, no partial line!).
        assert_eq!(recovered_lines.len(), 5);
        assert_eq!(recovered_lines[3]["seq"], 2);
        assert_eq!(recovered_lines[4]["seq"], 2);

        // Rotate epoch on Wake -> Sleep transition.
        let epoch2_path = reopened.rotate_epoch().unwrap();
        assert_eq!(reopened.epoch_id(), 2);
        assert_ne!(epoch2_path, epoch1_path);
        assert!(epoch2_path.exists());
        assert_eq!(fs::read_to_string(&epoch2_path).unwrap(), "");

        // Re-syncing existing exchanges does not duplicate seq <= 2 into epoch 2.
        let after_rotate = reopened
            .recover_and_sync(&[ex1, ex2], "cont-abc")
            .unwrap();
        assert_eq!(after_rotate, epoch2_path);
        assert_eq!(fs::read_to_string(&epoch2_path).unwrap(), "");
    }
}
