//! Live `agathodaemond` Continuum Daemon Host (`ARCHITECTURE.md` §5, §8, §9).
//!
//! Coordinates single-instance `daemon.lock`, durable [`AexBackend`] (`Store<StdDir>` + LRU `ShardPool`), lifecycle hooks,
//! epoch-rotated [`JsonlExchangeMirror`], [`IntentionScheduler`], zero-cost [`IdleRestTracker`],
//! [`ApprovalBroker`], built-in + deferred MCP/desktop tools, lock-free `agd infer --no-hooks`,
//! and unified Unix-socket IPC control.

use std::collections::VecDeque;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agd_aex::{AexBackend, StoreControl};
use agd_core::backend::ContinuumBackend;
use agd_core::decider::{
    DeciderInput, ModelTierChoice, RouteQuestion, RoutingDecision, extract_workspace_file_candidates,
    select_epoch_bank0_tools,
};
use crate::apperception::{Apperception, DecisionId, RecordStore, RouterModelResponder};
use agd_core::edit::{DriftKind, FileFingerprint, TurnDiffTracker};
use agd_core::elision::ElisionConfig;
use agd_core::redact::SecretRedactor;
use agd_core::policy::{
    ActionCategory, McpPinRegistry, PolicyConfig, PolicyRule, Principal, RuleVerdict,
    SandboxProfile,
};
use agd_core::resolve::{PromptPlan, RebaseTrigger, SystemBlock};
use agd_core::schema::{
    ActionReceipt, AttentionLane, ContentBlock, CoreError, InputSource, MessageRole, ModelId, Prop,
    ReceiptStatus, ShardId, StreamExchange, TaintLevel, TurnOutcome, keys,
};
use agd_core::wire::WireMessage;
use agd_providers::router::CallerRole;
use agd_providers::{GenerateOptions, HttpTransport, ModelRouter, ProviderError, StreamEvent};
use thiserror::Error;
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinHandle;

use crate::config::{AgdConfig, ConfigError, DeciderConfig, EffectorMode, VaultKeys};
use crate::providers::{ProviderFailure, ProviderManager, VaultUnavailable};
use crate::vault::{FileVault, VAULT_FILE, Vault, VaultCipherKey};
use crate::desktop::DesktopController;
use crate::engine::{
    ApprovalDecision, ApprovalHandler, EngineError, SharedBackend, ToolRegistry, TurnEngine,
    TurnEngineConfig, TurnRequest,
};
use crate::hooks::{
    HookContext, HookError, HookRunner, HooksConfig, JsonlExchangeMirror, can_fire_stop,
};
use crate::ipc::{
    CleanReport, ContinuumIpcState, ControlFuture, ControlHandler, DaemonLock,
    DaemonStatusSnapshot, InferFuture, InferHandler, InferRequest, InferResponse, IpcError,
    IpcRequest, IpcResponse, IpcServerConfig, IpcShardSummary, StreamSnapshotData,
    SubmitQueueMode, TurnEventKind, UnixIpcServer,
};
use agd_proto::{MAX_TRANSCRIPT_ITEMS, NoticeKind, ToolStatus, TranscriptItem, UsageReport};
use crate::m5::{ConsolidationConfig, M5ToolSuite, consolidate_on_sleep};
use crate::mcp::{McpClient, McpConfig, discover_and_verify_any};
use crate::orchestration_tools::OrchestrationToolSuite;
use crate::telemetry::store::TelemetryStore;
use crate::telemetry::{Clock, SystemClock, Telemetry, TelemetryConfig};
use crate::effector::{
    Effector, EffectorExt, GuardedEffector, RemoteEffector, mtime_to_u64,
};
use crate::sandbox::SandboxedRunner;
use crate::scheduler::{
    ApprovalBroker, ApprovalNotice, IdleAction, IdleRestTracker, IntentionScheduler,
};
use crate::store_home::{EXIT_FENCED, FENCED_NOTICE, StateSync, state_files};
use crate::tools::BuiltInToolSuite;

const DEFAULT_EVENT_RING_CAPACITY: usize = 512;
const DEFAULT_MAX_COMMITTED_LINES: usize = 1000;
const DEFAULT_APPROVAL_TIMEOUT_SECS: u64 = 300;
/// How often a local daemon looks at the secrets file for changed provider keys.
const SECRETS_FILE_POLL: Duration = Duration::from_secs(2);
const MCP_PINS_FILE: &str = "mcp_pins.json";

/// Errors returned while booting, running, or shutting down [`DaemonHost`].
#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("IPC error: {0}")]
    Ipc(#[from] IpcError),
    #[error("core error: {0}")]
    Core(#[from] CoreError),
    #[error("configuration error: {0}")]
    Config(#[from] ConfigError),
    #[error("hooks error: {0}")]
    Hooks(#[from] HookError),
    #[error("engine error: {0}")]
    Engine(#[from] EngineError),
    #[error("provider error: {0}")]
    Provider(#[from] ProviderError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("vault error: {0}")]
    Vault(#[from] crate::vault::VaultError),
    #[error("permissions: {0}")]
    Permissions(String),
}

pub type Result<T> = std::result::Result<T, DaemonError>;

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn sibling_lock_path(socket_path: &Path) -> PathBuf {
    match socket_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("daemon.lock"),
        _ => PathBuf::from("daemon.lock"),
    }
}

/// Startup configuration for [`DaemonHost`].
#[derive(Clone)]
pub struct DaemonHostConfig {
    pub socket_path: PathBuf,
    pub lock_path: PathBuf,
    pub store_dir: PathBuf,
    pub workspace_root: PathBuf,
    pub config_path: Option<PathBuf>,
    pub policy_path: Option<PathBuf>,
    pub hooks_path: Option<PathBuf>,
    pub mcp_path: Option<PathBuf>,
    pub continuum_id: String,
    pub agd_config: Option<AgdConfig>,
    pub policy_config: Option<PolicyConfig>,
    pub hooks_config: Option<HooksConfig>,
    pub router_override: Option<Arc<ModelRouter>>,
    /// The vault encryption key (`AGD_VAULT_KEY`, base64). The `agd daemon` command reads it from
    /// the environment; library callers pass it here. Never printed.
    pub vault_key: Option<agd_proto::Secret>,
    /// Where the vault lives (default `<store_dir>/vault.json`).
    pub vault_path: Option<PathBuf>,
    pub transport_override: Option<Arc<dyn HttpTransport>>,
    pub approval_timeout: Duration,
    /// Where the permission engine of a local daemon keeps its files (`permissions.toml`,
    /// `secrets.toml`, the audit log, the undo journal). `agd daemon` points it at golem's own
    /// directories (see [`Self::with_golem_permission_dirs`]) so one set of files serves both;
    /// the default lies under the store directory, so tests never touch the user's files.
    pub permission_dirs: agd_permissions::Dirs,
    pub event_ring_capacity: usize,
    /// Test hook: builds the local [`agd_effector::Host`] (default: probe). Never called in
    /// client-effector mode, so a factory that panics proves no host is constructed there.
    pub host_factory: Option<Arc<dyn Fn(&Path) -> agd_effector::Host + Send + Sync>>,
    /// Test hook: where telemetry is stored (default: the daemon-owned History in the store).
    pub telemetry_store: Option<Arc<dyn TelemetryStore>>,
    /// Test hook: the clock telemetry uses (default: the system clock).
    pub telemetry_clock: Option<Arc<dyn Clock>>,
    /// Test hook: where the decision record is stored (default: the daemon-owned
    /// apperception History in the store).
    pub record_store: Option<Arc<dyn RecordStore>>,
    /// Fetch provider list prices in the background (`None`: yes, unless a router or transport
    /// override is set, whose scripted answers a catalogue request would disturb).
    pub price_refresh: Option<bool>,
    /// LLM calls one turn of the mind may make (`None`: the engine's default). `agd eval` sets it
    /// so both arms run under the same step limit.
    pub max_steps_per_turn: Option<usize>,
    /// Test hook: an in-memory home standing in for the bucket (no network). Makes the store
    /// homed, with the cache and durability of `[store]`.
    pub store_home: Option<agd_aex::DynHome>,
    /// How long a store that could not be saved waits before the daemon tries again.
    pub store_retry: Duration,
}

impl fmt::Debug for DaemonHostConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DaemonHostConfig")
            .field("socket_path", &self.socket_path)
            .field("lock_path", &self.lock_path)
            .field("store_dir", &self.store_dir)
            .field("workspace_root", &self.workspace_root)
            .field("config_path", &self.config_path)
            .field("policy_path", &self.policy_path)
            .field("hooks_path", &self.hooks_path)
            .field("mcp_path", &self.mcp_path)
            .field("continuum_id", &self.continuum_id)
            .field("has_router_override", &self.router_override.is_some())
            .field("has_vault_key", &self.vault_key.is_some())
            .field("vault_path", &self.vault_path)
            .field("has_transport_override", &self.transport_override.is_some())
            .field("approval_timeout", &self.approval_timeout)
            .field("event_ring_capacity", &self.event_ring_capacity)
            .finish()
    }
}

impl DaemonHostConfig {
    /// Construct a minimal configuration suitable for tests or explicit wiring.
    ///
    /// Does not automatically read host XDG files unless `*_path` fields are set.
    pub fn new(socket_path: impl Into<PathBuf>, store_dir: impl Into<PathBuf>) -> Self {
        let socket_path = socket_path.into();
        let store_dir: PathBuf = store_dir.into();
        let permission_dirs = agd_permissions::Dirs::new(
            store_dir.join("permissions/config"),
            store_dir.join("permissions/state"),
            store_dir.join("permissions/data"),
        );
        let lock_path = sibling_lock_path(&socket_path);
        let workspace_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self {
            socket_path,
            lock_path,
            store_dir,
            permission_dirs,
            workspace_root,
            config_path: None,
            policy_path: None,
            hooks_path: None,
            mcp_path: None,
            continuum_id: "continuum".to_string(),
            agd_config: None,
            policy_config: None,
            hooks_config: None,
            router_override: None,
            vault_key: None,
            vault_path: None,
            transport_override: None,
            approval_timeout: Duration::from_secs(DEFAULT_APPROVAL_TIMEOUT_SECS),
            event_ring_capacity: DEFAULT_EVENT_RING_CAPACITY,
            host_factory: None,
            telemetry_store: None,
            telemetry_clock: None,
            record_store: None,
            price_refresh: None,
            max_steps_per_turn: None,
            store_home: None,
            store_retry: Duration::from_millis(STORE_RETRY_MS),
        }
    }

    /// How long a store that could not be saved waits before trying again (default 5 s).
    pub fn with_store_retry(mut self, retry: Duration) -> Self {
        self.store_retry = retry;
        self
    }

    /// Test hook: use `home` as the store's home (see [`Self::store_home`]).
    pub fn with_store_home(mut self, home: agd_aex::DynHome) -> Self {
        self.store_home = Some(home);
        self
    }

    /// Limit the LLM calls of one turn of the mind (see [`Self::max_steps_per_turn`]).
    pub fn with_max_steps_per_turn(mut self, steps: usize) -> Self {
        self.max_steps_per_turn = Some(steps);
        self
    }

    /// Keep the permission engine's files in `dirs`.
    pub fn with_permission_dirs(mut self, dirs: agd_permissions::Dirs) -> Self {
        self.permission_dirs = dirs;
        self
    }

    /// Use golem's own directories (`$XDG_CONFIG_HOME/golem/`, `$XDG_STATE_HOME/golem/`) for the
    /// permission engine, so `/permissions` in golem governs this daemon too. Without a home
    /// directory the default (under the store) stays.
    pub fn with_golem_permission_dirs(mut self) -> Self {
        if let Some(dirs) = agd_permissions::Dirs::from_env() {
            self.permission_dirs = dirs;
        }
        self
    }

    /// Test hook: force the background price refresh on or off (see [`Self::price_refresh`]).
    pub fn with_price_refresh(mut self, on: bool) -> Self {
        self.price_refresh = Some(on);
        self
    }

    /// Test hook: keep telemetry in `store` instead of the store's telemetry History.
    pub fn with_telemetry_store(mut self, store: Arc<dyn TelemetryStore>) -> Self {
        self.telemetry_store = Some(store);
        self
    }

    /// Test hook: drive telemetry (and so the shadow baseline's cache expiry) from `clock`.
    /// Test hook: keep the decision record in `store` instead of the apperception History.
    pub fn with_record_store(mut self, store: Arc<dyn RecordStore>) -> Self {
        self.record_store = Some(store);
        self
    }

    pub fn with_telemetry_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.telemetry_clock = Some(clock);
        self
    }

    /// Test hook: replace how the local host is built (see [`Self::host_factory`]).
    pub fn with_host_factory(
        mut self,
        factory: Arc<dyn Fn(&Path) -> agd_effector::Host + Send + Sync>,
    ) -> Self {
        self.host_factory = Some(factory);
        self
    }

    pub fn with_workspace_root(mut self, workspace_root: impl Into<PathBuf>) -> Self {
        self.workspace_root = workspace_root.into();
        self
    }

    pub fn with_lock_path(mut self, lock_path: impl Into<PathBuf>) -> Self {
        self.lock_path = lock_path.into();
        self
    }

    pub fn with_config_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.config_path = Some(path.into());
        self
    }

    pub fn with_policy_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.policy_path = Some(path.into());
        self
    }

    pub fn with_hooks_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.hooks_path = Some(path.into());
        self
    }

    pub fn with_mcp_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.mcp_path = Some(path.into());
        self
    }

    pub fn with_agd_config(mut self, cfg: AgdConfig) -> Self {
        self.agd_config = Some(cfg);
        self
    }

    pub fn with_policy_config(mut self, policy: PolicyConfig) -> Self {
        self.policy_config = Some(policy);
        self
    }

    pub fn with_hooks_config(mut self, hooks: HooksConfig) -> Self {
        self.hooks_config = Some(hooks);
        self
    }

    pub fn with_router_override(mut self, router: Arc<ModelRouter>) -> Self {
        self.router_override = Some(router);
        self
    }

    /// Encrypt the provider-key vault with this key (base64 of 32 random bytes).
    pub fn with_vault_key(mut self, key: agd_proto::Secret) -> Self {
        self.vault_key = Some(key);
        self
    }

    pub fn with_vault_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.vault_path = Some(path.into());
        self
    }

    pub fn with_transport_override(mut self, transport: Arc<dyn HttpTransport>) -> Self {
        self.transport_override = Some(transport);
        self
    }

    pub fn with_approval_timeout(mut self, timeout: Duration) -> Self {
        self.approval_timeout = timeout;
        self
    }
}

/// Sensible personal default policy used when `policy.toml` is absent on disk.
///
/// Denies credential paths and `core_protected` writes, asks (`Now`) on `desktop_input` /
/// `network_egress` / `intention_set` / `mcp_discovery`, allows `read`, sandboxes
/// `worktree_edit`/`worktree_test` when `bwrap` is available (otherwise `Allow`), and allows
/// `host_shell` (the effector's permission engine decides about commands; see
/// [`PolicyConfig::delegate_host_shell`]) while preserving `UntrustedExternal` attenuation in
/// [`PolicyConfig::evaluate`].
pub fn default_daemon_policy(bwrap_available: bool) -> PolicyConfig {
    let mut rules = Vec::new();

    rules.push(PolicyRule {
        principal: "*".to_string(),
        tool: "*".to_string(),
        target: "*".to_string(),
        min_taint: None,
        categories: Some(vec![ActionCategory::CredentialPath]),
        verdict: RuleVerdict::Deny {
            reason: "credential paths are denied by default".to_string(),
        },
    });

    for pattern in [
        "**/.ssh",
        "**/.ssh/**",
        "~/.ssh",
        "~/.ssh/**",
        "**/.gnupg",
        "**/.gnupg/**",
        "~/.gnupg",
        "~/.gnupg/**",
        "**/.aws",
        "**/.aws/**",
        "~/.aws",
        "~/.aws/**",
        "**/.kube",
        "**/.kube/**",
        "~/.kube",
        "~/.kube/**",
        "**/.docker/config.json",
        "~/.docker/config.json",
        "**/credentials",
        "**/.credentials",
        "**/credentials.json",
        "**/credentials.toml",
        "**/credentials.yaml",
        "**/credentials.yml",
        "**/application_default_credentials.json",
        "**/cookies.sqlite*",
        "**/logins.json",
        "**/key4.db",
        "**/cert9.db",
        "**/Cookies",
        "**/Login Data*",
    ] {
        rules.push(PolicyRule {
            principal: "*".to_string(),
            tool: "*".to_string(),
            target: pattern.to_string(),
            min_taint: None,
            categories: None,
            verdict: RuleVerdict::Deny {
                reason: format!("protected credential path '{pattern}' is denied by default"),
            },
        });
    }

    rules.push(PolicyRule {
        principal: "*".to_string(),
        tool: "*".to_string(),
        target: "*".to_string(),
        min_taint: None,
        categories: Some(vec![ActionCategory::CoreProtected]),
        verdict: RuleVerdict::Deny {
            reason: "protected core/* writes are denied by default".to_string(),
        },
    });

    for (category, reason) in [
        (
            ActionCategory::DesktopInput,
            "desktop input requires approval",
        ),
        (
            ActionCategory::NetworkEgress,
            "network egress requires approval",
        ),
        (
            ActionCategory::IntentionSet,
            "modifying intentions requires approval",
        ),
        (
            ActionCategory::McpDiscovery,
            "MCP tool discovery requires approval",
        ),
    ] {
        rules.push(PolicyRule {
            principal: "*".to_string(),
            tool: "*".to_string(),
            target: "*".to_string(),
            min_taint: None,
            categories: Some(vec![category]),
            verdict: RuleVerdict::Ask {
                lane: AttentionLane::Now,
                reason: reason.to_string(),
            },
        });
    }

    rules.push(PolicyRule {
        principal: "*".to_string(),
        tool: "*".to_string(),
        target: "*".to_string(),
        min_taint: None,
        categories: Some(vec![
            ActionCategory::WorktreeEdit,
            ActionCategory::WorktreeTest,
        ]),
        verdict: if bwrap_available {
            RuleVerdict::Sandbox(SandboxProfile::WorktreeRwNetDisabled)
        } else {
            RuleVerdict::Allow
        },
    });

    // Shell commands: the policy layer allows (the shell tool asks for a confined run unless the
    // model asked for more) and the effector's permission engine decides and asks. Under
    // `UntrustedExternal` taint the category still escalates to Ask.
    rules.push(PolicyRule {
        principal: "*".to_string(),
        tool: "*".to_string(),
        target: "*".to_string(),
        min_taint: None,
        categories: Some(vec![ActionCategory::HostShell]),
        verdict: RuleVerdict::Allow,
    });

    rules.push(PolicyRule {
        principal: "*".to_string(),
        tool: "*".to_string(),
        target: "*".to_string(),
        min_taint: None,
        categories: Some(vec![ActionCategory::Read]),
        verdict: RuleVerdict::Allow,
    });

    rules.push(PolicyRule {
        principal: "*".to_string(),
        tool: "*".to_string(),
        target: "*".to_string(),
        min_taint: None,
        categories: None,
        verdict: RuleVerdict::Ask {
            lane: AttentionLane::Now,
            reason: "unclassified action requires approval".to_string(),
        },
    });

    PolicyConfig {
        rules,
        desktop_allowlist: agd_core::policy::DesktopAllowlist::default(),
    }
}

#[derive(Debug, Clone)]
struct QueuedTurn {
    source: InputSource,
    queue_mode: SubmitQueueMode,
    user_text: String,
    model_alias: Option<String>,
}

#[derive(Debug, Default)]
struct TurnMailbox {
    turn_active: bool,
    prompts: VecDeque<QueuedTurn>,
}

#[derive(Debug, Default)]
struct LiveStreamInner {
    committed_lines: Vec<String>,
    /// Assistant text of the turn in progress (also `partial_text` of the snapshot).
    provisional_buffer: String,
    latest_event_id: Option<u64>,
    /// Structured transcript, bounded to `MAX_TRANSCRIPT_ITEMS`.
    items: Vec<TranscriptItem>,
    /// Reasoning of the turn in progress and the event times of its first and last delta.
    partial_reasoning: String,
    reasoning_first_ms: u64,
    reasoning_last_ms: u64,
    /// Per-turn accumulators for the `TurnEnd` item.
    turn_started_ms: Option<u64>,
    turn_usage: UsageReport,
    turn_model: String,
}

/// Synchronized live display stream + sequenced event recorder (`TurnEventRingBuffer`).
#[derive(Debug)]
struct LiveStreamTracker {
    max_committed_lines: usize,
    redactor: SecretRedactor,
    inner: Mutex<LiveStreamInner>,
}

impl LiveStreamTracker {
    fn new(
        max_committed_lines: usize,
        initial_lines: Vec<String>,
        initial_items: Vec<TranscriptItem>,
        redactor: SecretRedactor,
    ) -> Self {
        let mut items = initial_items;
        if items.len() > MAX_TRANSCRIPT_ITEMS {
            let excess = items.len() - MAX_TRANSCRIPT_ITEMS;
            items.drain(..excess);
        }
        let mut lines = initial_lines;
        if lines.len() > max_committed_lines {
            let excess = lines.len() - max_committed_lines;
            lines.drain(..excess);
        }
        Self {
            max_committed_lines,
            redactor,
            inner: Mutex::new(LiveStreamInner {
                committed_lines: lines,
                provisional_buffer: String::new(),
                latest_event_id: None,
                items,
                ..LiveStreamInner::default()
            }),
        }
    }

    fn push_committed_line_locked(&self, inner: &mut LiveStreamInner, line: String) {
        inner.committed_lines.push(line);
        if inner.committed_lines.len() > self.max_committed_lines {
            let excess = inner.committed_lines.len() - self.max_committed_lines;
            inner.committed_lines.drain(..excess);
        }
    }

    fn push_item_locked(&self, inner: &mut LiveStreamInner, item: TranscriptItem) {
        inner.items.push(item);
        if inner.items.len() > MAX_TRANSCRIPT_ITEMS {
            let excess = inner.items.len() - MAX_TRANSCRIPT_ITEMS;
            inner.items.drain(..excess);
        }
    }

    fn push_notice_locked(&self, inner: &mut LiveStreamInner, kind: NoticeKind, text: &str) {
        let text = self.redactor.redact(text).text;
        self.push_item_locked(inner, TranscriptItem::Notice { kind, text });
    }

    /// Commit the reasoning of the turn in progress as one `Reasoning` item.
    fn commit_reasoning_locked(&self, inner: &mut LiveStreamInner) {
        if inner.partial_reasoning.is_empty() {
            return;
        }
        let text = std::mem::take(&mut inner.partial_reasoning);
        let duration_ms = inner.reasoning_last_ms.saturating_sub(inner.reasoning_first_ms);
        let text = self.redactor.redact(&text).text;
        self.push_item_locked(inner, TranscriptItem::Reasoning { text, duration_ms });
    }

    fn flush_provisional_locked(&self, inner: &mut LiveStreamInner) {
        self.commit_reasoning_locked(inner);
        if inner.provisional_buffer.is_empty() {
            return;
        }
        let text = std::mem::take(&mut inner.provisional_buffer);
        let redacted = self.redactor.redact(&text).text;
        self.push_item_locked(inner, TranscriptItem::Assistant { text: redacted });
        for line in text.split('\n') {
            self.push_committed_line_locked(inner, line.to_string());
        }
    }

    /// Commit a prompt taken into a turn: lines (as before) and a `User` item.
    fn push_user_locked(
        &self,
        inner: &mut LiveStreamInner,
        text: &str,
        source: &str,
        queue_mode: SubmitQueueMode,
        ts_ms: u64,
    ) {
        self.flush_provisional_locked(inner);
        for (idx, line) in text.split('\n').enumerate() {
            let formatted = if idx == 0 {
                format!("User: {line}")
            } else {
                format!("  {line}")
            };
            self.push_committed_line_locked(inner, formatted);
        }
        let text = self.redactor.redact(text).text;
        self.push_item_locked(
            inner,
            TranscriptItem::User {
                text,
                source: source.to_string(),
                queue_mode,
                ts_ms,
            },
        );
    }

    fn record_event(
        &self,
        events: &crate::ipc::TurnEventRingBuffer,
        kind: TurnEventKind,
    ) -> crate::ipc::SequencedTurnEvent {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let ev = events.push(kind);
        inner.latest_event_id = Some(ev.event_id);

        match &ev.kind {
            // Pure telemetry: nothing is rendered into the committed lines.
            TurnEventKind::StatusChanged { .. }
            | TurnEventKind::ApprovalRequested { .. }
            | TurnEventKind::ApprovalResolved { .. }
            | TurnEventKind::Gap { .. } => {}
            TurnEventKind::TurnStarted { .. } => {
                inner.turn_started_ms.get_or_insert(ev.timestamp_ms);
            }
            TurnEventKind::UserMessage {
                text,
                source,
                queue_mode,
            } => {
                inner.turn_started_ms = Some(ev.timestamp_ms);
                inner.turn_usage = UsageReport::default();
                inner.turn_model.clear();
                self.push_user_locked(&mut inner, text, source, *queue_mode, ev.timestamp_ms);
            }
            TurnEventKind::ReasoningDelta { text } => {
                if inner.partial_reasoning.is_empty() {
                    inner.reasoning_first_ms = ev.timestamp_ms;
                }
                inner.reasoning_last_ms = ev.timestamp_ms;
                inner.partial_reasoning.push_str(text);
            }
            TurnEventKind::Usage { model, usage } => {
                inner.turn_usage.accumulate(usage);
                inner.turn_model = model.clone();
            }
            TurnEventKind::ModelChanged { model } => {
                self.push_notice_locked(
                    &mut inner,
                    NoticeKind::ModelChanged,
                    &format!("model changed to {model}"),
                );
            }
            TurnEventKind::RebasePerformed { trigger } => {
                self.push_notice_locked(
                    &mut inner,
                    NoticeKind::Rebase,
                    &format!("context rebased ({trigger})"),
                );
            }
            TurnEventKind::TextDelta { text } => {
                // Reasoning precedes the answer text: it is complete once text starts.
                self.commit_reasoning_locked(&mut inner);
                inner.provisional_buffer.push_str(text);
            }
            TurnEventKind::ToolCallStarted {
                tool_call_id,
                tool_name,
                args_preview,
            } => {
                self.flush_provisional_locked(&mut inner);
                self.push_item_locked(
                    &mut inner,
                    TranscriptItem::Tool {
                        tool_call_id: tool_call_id.clone(),
                        name: tool_name.clone(),
                        args_preview: args_preview.clone(),
                        status: ToolStatus::Running,
                        summary: None,
                    },
                );
                self.push_committed_line_locked(
                    &mut inner,
                    format!("[tool] {tool_name} ({tool_call_id})"),
                );
            }
            TurnEventKind::ToolCallFinished {
                tool_call_id,
                is_error,
                summary,
            } => {
                let found = inner.items.iter_mut().rev().find_map(|item| match item {
                    TranscriptItem::Tool {
                        tool_call_id: id,
                        status,
                        summary,
                        ..
                    } if id == tool_call_id => Some((status, summary)),
                    _ => None,
                });
                if let Some((status, item_summary)) = found {
                    *status = if *is_error {
                        ToolStatus::Error
                    } else {
                        ToolStatus::Ok
                    };
                    *item_summary = summary.clone();
                }
                if *is_error {
                    self.push_committed_line_locked(
                        &mut inner,
                        format!("[tool_err] {tool_call_id}"),
                    );
                }
            }
            TurnEventKind::StopBlocked {
                reason,
                retry_count,
            } => {
                inner.provisional_buffer.clear();
                self.commit_reasoning_locked(&mut inner);
                self.push_notice_locked(
                    &mut inner,
                    NoticeKind::StopBlocked,
                    &format!("stop blocked: {reason}"),
                );
                self.push_committed_line_locked(
                    &mut inner,
                    format!("[stop_blocked #{retry_count}] {reason}"),
                );
            }
            TurnEventKind::SteerInjected { message } => {
                self.flush_provisional_locked(&mut inner);
                self.push_notice_locked(&mut inner, NoticeKind::Steer, message);
                self.push_committed_line_locked(&mut inner, format!("[steer] {message}"));
            }
            TurnEventKind::AttentionUpdate { lane, summary } => {
                self.push_notice_locked(&mut inner, NoticeKind::Attention, summary);
                self.push_committed_line_locked(&mut inner, format!("[{lane:?}] {summary}"));
            }
            TurnEventKind::TurnFinished { outcome } => {
                self.flush_provisional_locked(&mut inner);
                // Calls that never reported a finish (skipped) must not stay running.
                for item in inner.items.iter_mut().rev() {
                    if let TranscriptItem::Tool {
                        status, summary, ..
                    } = item
                        && *status == ToolStatus::Running
                    {
                        *status = ToolStatus::Error;
                        *summary = Some("not run".to_string());
                    }
                }
                let started = inner.turn_started_ms.take().unwrap_or(ev.timestamp_ms);
                let end = TranscriptItem::TurnEnd {
                    outcome: outcome.clone(),
                    usage: std::mem::take(&mut inner.turn_usage),
                    model: std::mem::take(&mut inner.turn_model),
                    duration_ms: ev.timestamp_ms.saturating_sub(started),
                };
                self.push_item_locked(&mut inner, end);
                if !matches!(outcome, TurnOutcome::Completed) {
                    self.push_committed_line_locked(&mut inner, format!("[turn] {outcome:?}"));
                }
            }
        }

        ev
    }

    fn ensure_final_text_recorded(&self, final_text: &str) {
        if final_text.trim().is_empty() {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.provisional_buffer.is_empty()
            && !inner
                .committed_lines
                .iter()
                .rev()
                .take(4)
                .any(|l| l.contains(final_text.lines().next().unwrap_or("")))
        {
            for line in final_text.split('\n') {
                self.push_committed_line_locked(&mut inner, line.to_string());
            }
            let text = self.redactor.redact(final_text).text;
            self.push_item_locked(&mut inner, TranscriptItem::Assistant { text });
        }
    }

    fn clear_provisional(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.provisional_buffer.clear();
    }

    /// Fill the stream part of a snapshot; `status` is supplied by the caller.
    fn snapshot_with_status(&self, status: DaemonStatusSnapshot) -> StreamSnapshotData {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let partial = |s: &str| {
            (!s.is_empty()).then(|| self.redactor.redact(s).text)
        };
        StreamSnapshotData {
            committed_lines: inner.committed_lines.clone(),
            provisional_buffer: inner.provisional_buffer.clone(),
            status,
            latest_event_id: inner.latest_event_id,
            transcript: inner.items.clone(),
            partial_text: partial(&inner.provisional_buffer),
            partial_reasoning: partial(&inner.partial_reasoning),
        }
    }
}

/// Lock-free headless inference handler (`agd infer --no-hooks`) bypassing `turn_mutex`,
/// hooks, and `ShardId::Continuum`.
struct RouterInferHandler {
    router: Arc<ModelRouter>,
    fallback_alias: String,
}

impl RouterInferHandler {
    fn resolve_effective_alias(&self, requested: &str) -> String {
        if self.router.resolve_alias(requested).is_ok() {
            return requested.to_string();
        }
        if requested == "default" {
            return self.fallback_alias.clone();
        }
        if let Some(short) = requested.split_once(':').and_then(|(p, m)| match p {
            "anthropic" if m.contains("sonnet") => Some("sonnet"),
            "anthropic" if m.contains("opus") => Some("opus"),
            "anthropic" if m.contains("haiku") => Some("haiku"),
            "local" if m == "default" => Some("local"),
            _ => None,
        }) && self.router.resolve_alias(short).is_ok()
        {
            return short.to_string();
        }
        requested.to_string()
    }
}

impl InferHandler for RouterInferHandler {
    fn infer<'a>(&'a self, req: InferRequest) -> InferFuture<'a> {
        Box::pin(async move {
            let alias = self.resolve_effective_alias(&req.model_alias);
            let model_id = match self.router.resolve_alias(&alias) {
                Ok((_, id)) => id,
                Err(err) => return Err(IpcError::InferFailed(err.to_string())),
            };

            let mut system_blocks = Vec::new();
            if let Some(sys) = req
                .system_prompt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                system_blocks.push(SystemBlock {
                    text: sys.to_string(),
                    cache_breakpoint: None,
                });
            }

            let plan = PromptPlan {
                tools: Vec::new(),
                system_blocks,
                messages: vec![WireMessage::new(
                    MessageRole::User,
                    vec![ContentBlock::Text { text: req.prompt }],
                )],
                estimated_tokens: 0,
                effective_taint: TaintLevel::TrustedUser,
                rebase_trigger: RebaseTrigger::None,
                manifest: String::new(),
                bp1_active: false,
                bp2_active: false,
                bp3_message_index: None,
            };

            let mut opts = GenerateOptions::default();
            if let Some(max_tokens) = req.max_output_tokens {
                opts.max_output_tokens = max_tokens;
            }
            if let Some(temp) = req.temperature {
                opts.temperature = Some(temp);
            }

            let response = agd_providers::router::with_call_label(
                "infer",
                self.router.generate(
                    &alias,
                    CallerRole::SideCallOrSubagent,
                    &plan,
                    &opts,
                    &mut |_| {},
                ),
            )
            .await
            .map_err(|err| IpcError::InferFailed(err.to_string()))?;

            let mut output_text = String::new();
            for block in &response.blocks {
                if let ContentBlock::Text { text } = block {
                    output_text.push_str(text);
                }
            }

            let json_output = if req.json_mode {
                parse_json_lenient(&output_text)
            } else {
                None
            };

            Ok(InferResponse {
                model: format_model_id(&model_id),
                output_text,
                json_output,
                usage: response.usage,
                no_hooks_enforced: true,
            })
        })
    }
}

fn parse_json_lenient(raw: &str) -> Option<serde_json::Value> {
    let trimmed = raw.trim();
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
        return Some(val);
    }
    let stripped = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .and_then(|s| s.strip_suffix("```"))
        .map(str::trim)?;
    serde_json::from_str::<serde_json::Value>(stripped).ok()
}

fn format_model_id(model: &ModelId) -> String {
    crate::telemetry::model_spec(model)
}

#[derive(Clone)]
struct DaemonControlHandler {
    ipc_state: Arc<ContinuumIpcState>,
    backend: SharedBackend<AexBackend>,
    router: Arc<ModelRouter>,
    scheduler: Arc<Mutex<IntentionScheduler>>,
    approval_broker: Arc<ApprovalBroker>,
    mailbox: Arc<Mutex<TurnMailbox>>,
    live_stream: Arc<LiveStreamTracker>,
    status: Arc<StatusPublisher>,
    pending_clean_rebase: Arc<AtomicBool>,
    wakeup_notify: Arc<Notify>,
    shutdown_tx: watch::Sender<bool>,
    providers: Arc<ProviderManager>,
    active_model: Arc<RwLock<String>>,
    /// The model "auto" resolves to and the one the daemon fell back to at start.
    fallback_alias: Arc<RwLock<String>>,
    /// A `SetModel` received while a turn was in flight; applied at the next turn boundary.
    pending_model: Arc<Mutex<Option<String>>>,
    /// Where the chosen model is saved (`model.json` beside the vault).
    model_state_path: PathBuf,
    /// `default_model` from the configuration.
    default_model: String,
    /// Client-effector mode: shard management belongs to the mind, not to a client.
    hosted: bool,
    /// Client-effector mode: the secret index golem sent (see `Request::SecretIndex`).
    secret_index: Option<crate::secret_index::SentIndex>,
    /// Client-effector mode: where the list of opened folders golem sent goes.
    remote_effector: Option<Arc<RemoteEffector>>,
    /// Records the absolute and `~` paths in text the user typed, so the mind may open those
    /// folders without a question (see `BuiltInToolSuite::note_user_text`).
    note_user_text: Arc<dyn Fn(&str) + Send + Sync>,
    telemetry: Arc<Telemetry>,
    apperception: Arc<Apperception>,
    store: Arc<StoreWatch>,
}

/// Builds [`DaemonStatusSnapshot`]s and publishes `StatusChanged` events (PROTOCOL-V1 section 6).
struct StatusPublisher {
    ipc_state: Arc<ContinuumIpcState>,
    backend: SharedBackend<AexBackend>,
    router: Arc<ModelRouter>,
    scheduler: Arc<Mutex<IntentionScheduler>>,
    approval_broker: Arc<ApprovalBroker>,
    live_stream: Arc<LiveStreamTracker>,
    active_model: Arc<RwLock<String>>,
    active_workers: Arc<AtomicUsize>,
    /// Applied to approval text in events (the `Status` request still shows it verbatim so a
    /// human can judge what they approve).
    redactor: SecretRedactor,
    /// Last published snapshot; held across build + push so publications are serialized.
    last: Mutex<Option<DaemonStatusSnapshot>>,
}

impl StatusPublisher {
    fn build_status(&self) -> Result<DaemonStatusSnapshot> {
        let continuum_idle = self.ipc_state.is_continuum_idle();
        let active_model = self
            .active_model
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        let (total_billed_usd, kv_cache_hit_pct, total_usage, llm_calls) = {
            let ledger = self
                .router
                .ledger()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let total_usage = ledger.total_usage();
            let hit_pct = (total_usage.cache_hit_ratio() * 100.0).clamp(0.0, 100.0);
            (
                ledger.total_cost_usd(),
                hit_pct,
                total_usage,
                ledger.call_count(),
            )
        };

        let pending_approvals = self.approval_broker.pending();
        let queued_steers = self.ipc_state.steering.steer_len();
        let queued_follow_ups = self.ipc_state.steering.follow_up_len();
        let active_workers = self.active_workers.load(Ordering::Acquire);
        let intentions_count = self
            .scheduler
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .list()
            .len();

        let shards = list_ipc_shards(&self.backend)?;
        let effective_taint = compute_effective_taint(&self.backend)?;

        Ok(DaemonStatusSnapshot {
            continuum_idle,
            active_model,
            effective_taint,
            kv_cache_hit_pct,
            total_billed_usd,
            total_usage,
            llm_calls,
            active_workers,
            pending_approvals,
            queued_steers,
            queued_follow_ups,
            shards,
            intentions_count,
            sleep_triggers: self.ipc_state.sleep_triggers(),
        })
    }

    /// Build the current snapshot and push `StatusChanged` if it differs from the last one
    /// published. Never call this per text delta.
    fn publish(&self) {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(status) = self.build_status() else {
            return;
        };
        if last.as_ref() == Some(&status) {
            return;
        }
        *last = Some(status.clone());
        let mut event_status = status;
        for approval in &mut event_status.pending_approvals {
            self.redact_approval(approval);
        }
        self.live_stream.record_event(
            &self.ipc_state.events,
            TurnEventKind::StatusChanged {
                status: event_status,
            },
        );
    }

    fn redact_approval(&self, approval: &mut agd_proto::PendingApproval) {
        approval.target = self.redactor.redact(&approval.target).text;
        approval.reason = self.redactor.redact(&approval.reason).text;
        if let Some(why) = &mut approval.why {
            *why = self.redactor.redact(why).text;
        }
        if let Some(op) = &mut approval.operation {
            *op = self.redactor.redact(op).text;
        }
        for offered in &mut approval.offered {
            if let Some(rule) = &mut offered.rule {
                *rule = self.redactor.redact(rule).text;
            }
        }
    }
}

impl DaemonControlHandler {
    fn build_status(&self) -> Result<DaemonStatusSnapshot> {
        self.status.build_status()
    }

    fn handle_sync(&self, req: IpcRequest) -> std::result::Result<IpcResponse, (String, String)> {
        if self.hosted
            && matches!(
                req,
                IpcRequest::ShardMount { .. }
                    | IpcRequest::ShardUnmount { .. }
                    | IpcRequest::ShardRefresh { .. }
                    | IpcRequest::ShardList
            )
        {
            return Err((
                "unavailable".into(),
                "not available for a hosted mind".into(),
            ));
        }
        match req {
            IpcRequest::ContextReport => {
                let snap = self.telemetry.context_snapshot();
                let untrusted_sources = self
                    .backend
                    .mounts(&ShardId::Continuum)
                    .map_err(|e| ("backend_error".into(), e.to_string()))?
                    .iter()
                    .filter(|m| matches!(m.target, ShardId::External(_)))
                    .count();
                // Notes written from files that changed since, among the memory that is mounted.
                let mut stale_notes = 0usize;
                for m in self
                    .backend
                    .mounts(&ShardId::Continuum)
                    .map_err(|e| ("backend_error".into(), e.to_string()))?
                {
                    if !matches!(m.target, ShardId::External(_)) {
                        stale_notes += self
                            .backend
                            .stale_notes(&m.target)
                            .map(|n| n.len())
                            .unwrap_or(0);
                    }
                }
                Ok(IpcResponse::ContextReport {
                    budget_tokens: snap.budget_tokens,
                    used_tokens: snap.used_tokens,
                    parts: agd_proto::CONTEXT_LABELS
                        .iter()
                        .zip(snap.parts)
                        .map(|(label, tokens)| agd_proto::ContextPart {
                            label: (*label).to_string(),
                            tokens,
                        })
                        .collect(),
                    last_rebase: snap.last_rebase.map(|(age_ms, reason)| agd_proto::ContextRebase {
                        age_ms,
                        reason,
                    }),
                    last_cache_hit_pct: snap.last_cache_hit_pct,
                    untrusted_sources: u32::try_from(untrusted_sources).unwrap_or(u32::MAX),
                    estimated: snap.estimated,
                    split_estimated: snap.split_estimated,
                    stale_notes: u32::try_from(stale_notes).unwrap_or(u32::MAX),
                })
            }
            IpcRequest::AgathoReport { window } => Ok(IpcResponse::AgathoReport {
                report: Box::new(self.telemetry.report(window)),
            }),
            IpcRequest::ApperceptionExport { question, since_days } => {
                let (lines, truncated) =
                    self.apperception.export_lines(question.as_deref(), since_days);
                Ok(IpcResponse::ApperceptionExport { lines, truncated })
            }
            IpcRequest::ApperceptionStats => Ok(IpcResponse::ApperceptionStats {
                kinds: self.apperception.stats(),
                recording: self.apperception.settings().record,
            }),
            IpcRequest::Steer { message } => {
                if message.trim().is_empty() {
                    return Err(("invalid_request".into(), "steer message cannot be empty".into()));
                }
                self.ipc_state.steering.push_steer(message);
                Ok(IpcResponse::Ack {
                    accepted: true,
                    detail: Some("steered".into()),
                })
            }
            IpcRequest::FollowUp { message } => {
                if message.trim().is_empty() {
                    return Err((
                        "invalid_request".into(),
                        "follow_up message cannot be empty".into(),
                    ));
                }
                self.ipc_state.steering.push_follow_up(message);
                self.wakeup_notify.notify_one();
                Ok(IpcResponse::Ack {
                    accepted: true,
                    detail: Some("follow_up_queued".into()),
                })
            }
            IpcRequest::SubmitPrompt {
                source,
                mode,
                message,
                model_alias,
            } => {
                if message.trim().is_empty() {
                    return Err((
                        "invalid_request".into(),
                        "prompt message cannot be empty".into(),
                    ));
                }
                if let Some(alias) = &model_alias
                    && alias != "auto"
                    && let Err(err) = self.router.resolve_alias(alias)
                {
                    return Err(("invalid_model".into(), err.to_string()));
                }

                // Only the user's own typed text names folders: a prompt from the interactive
                // client, or an untagged follow-up (tagged ones come from other sources).
                if typed_by_user(mode, &source) {
                    (self.note_user_text)(&message);
                }
                let detail = match mode {
                    SubmitQueueMode::StartOrSteer | SubmitQueueMode::Steer => {
                        let mut mb = self.mailbox.lock().unwrap_or_else(|e| e.into_inner());
                        if mb.turn_active {
                            self.ipc_state.steering.push_steer(message);
                            "steered"
                        } else {
                            mb.prompts.push_back(QueuedTurn {
                                source: parse_input_source(&source),
                                queue_mode: mode,
                                user_text: message,
                                model_alias,
                            });
                            drop(mb);
                            self.wakeup_notify.notify_one();
                            "queued"
                        }
                    }
                    SubmitQueueMode::FollowUp => {
                        let tagged = if source == "tui" || source == "cli" {
                            message
                        } else {
                            format!("[{source}] {message}")
                        };
                        self.ipc_state.steering.push_follow_up(tagged);
                        self.wakeup_notify.notify_one();
                        "follow_up_queued"
                    }
                };

                Ok(IpcResponse::Ack {
                    accepted: true,
                    detail: Some(detail.to_string()),
                })
            }
            IpcRequest::Clean => {
                let mut b = self.backend.clone();
                let mounts = b
                    .mounts(&ShardId::Continuum)
                    .map_err(|e| ("backend_error".into(), e.to_string()))?;
                let mut unmounted_external = Vec::new();
                for mount in mounts {
                    if matches!(mount.target, ShardId::External(_)) {
                        b.unmount(&ShardId::Continuum, &mount.mount_name)
                            .map_err(|e| ("backend_error".into(), e.to_string()))?;
                        unmounted_external.push(mount.mount_name);
                    }
                }

                let stream_facts = b
                    .list_prefix(&ShardId::Continuum, "stream/", usize::MAX)
                    .map_err(|e| ("backend_error".into(), e.to_string()))?;
                for fact in stream_facts {
                    if fact.prop != Prop::Json || keys::parse_stream(&fact.key).is_none() {
                        continue;
                    }
                    if let Ok(ex) = serde_json::from_slice::<StreamExchange>(&fact.value)
                        && exchange_has_untrusted_taint(&ex)
                    {
                        b.eject(&ShardId::Continuum, &fact.key, &Prop::Json)
                            .map_err(|e| ("backend_error".into(), e.to_string()))?;
                    }
                }

                self.pending_clean_rebase.store(true, Ordering::Release);
                let effective_taint = compute_effective_taint(&self.backend)
                    .map_err(|e| ("backend_error".into(), e.to_string()))?;

                Ok(IpcResponse::Clean(CleanReport {
                    unmounted_external,
                    effective_taint,
                    rebased: true,
                }))
            }
            IpcRequest::ShardMount {
                shard,
                mount_name,
                pinned,
            } => {
                if shard == ShardId::Continuum {
                    return Err((
                        "invalid_request".into(),
                        "cannot self-mount continuum shard".into(),
                    ));
                }
                let name = mount_name
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| shard.slug().replace(':', "_"));
                let mut b = self.backend.clone();
                let head = b
                    .head_time(&shard)
                    .map_err(|e| ("backend_error".into(), e.to_string()))?;
                b.mount(&ShardId::Continuum, &name, &shard, head, pinned)
                    .map_err(|e| ("backend_error".into(), e.to_string()))?;
                Ok(IpcResponse::Ack {
                    accepted: true,
                    detail: Some(format!(
                        "mounted '{name}' -> {} at t={head} (pinned={pinned})",
                        shard.slug()
                    )),
                })
            }
            IpcRequest::ShardUnmount { target } => {
                let mut b = self.backend.clone();
                let mounts = b
                    .mounts(&ShardId::Continuum)
                    .map_err(|e| ("backend_error".into(), e.to_string()))?;
                let matched = mounts
                    .into_iter()
                    .find(|m| m.mount_name == target || m.target.slug() == target);
                let Some(mount) = matched else {
                    return Err(("not_found".into(), format!("mount '{target}' not found")));
                };
                b.unmount(&ShardId::Continuum, &mount.mount_name)
                    .map_err(|e| ("backend_error".into(), e.to_string()))?;
                Ok(IpcResponse::Ack {
                    accepted: true,
                    detail: Some(format!(
                        "unmounted '{}' ({})",
                        mount.mount_name,
                        mount.target.slug()
                    )),
                })
            }
            IpcRequest::ShardRefresh { target } => {
                let mut b = self.backend.clone();
                let mounts = b
                    .mounts(&ShardId::Continuum)
                    .map_err(|e| ("backend_error".into(), e.to_string()))?;
                if let Some(tgt) = target {
                    let matched = mounts
                        .into_iter()
                        .find(|m| m.mount_name == tgt || m.target.slug() == tgt);
                    let Some(mount) = matched else {
                        return Err(("not_found".into(), format!("mount '{tgt}' not found")));
                    };
                    let _ = b
                        .inner()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .compute_shard_catalog(&mount.target);
                    b.refresh_mount(&ShardId::Continuum, &mount.mount_name)
                        .map_err(|e| ("backend_error".into(), e.to_string()))?;
                    Ok(IpcResponse::Ack {
                        accepted: true,
                        detail: Some(format!("refreshed mount '{}'", mount.mount_name)),
                    })
                } else {
                    let count = mounts.len();
                    for mount in mounts {
                        let _ = b
                            .inner()
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .compute_shard_catalog(&mount.target);
                        b.refresh_mount(&ShardId::Continuum, &mount.mount_name)
                            .map_err(|e| ("backend_error".into(), e.to_string()))?;
                    }
                    Ok(IpcResponse::Ack {
                        accepted: true,
                        detail: Some(format!("refreshed {count} mount(s)")),
                    })
                }
            }
            IpcRequest::ShardList => {
                let shards = list_ipc_shards(&self.backend)
                    .map_err(|e| ("backend_error".into(), e.to_string()))?;
                Ok(IpcResponse::ShardList { shards })
            }
            IpcRequest::Status => {
                let status = self
                    .build_status()
                    .map_err(|e| ("status_error".into(), e.to_string()))?;
                Ok(IpcResponse::Status(status))
            }
            IpcRequest::ResolveApproval {
                id,
                approve,
                note,
                answer,
            } => {
                let decision = if approve {
                    match note.filter(|n| !n.trim().is_empty()) {
                        Some(n) => ApprovalDecision::ApproveWithNote(n),
                        None => ApprovalDecision::Approve,
                    }
                } else {
                    ApprovalDecision::Reject { note }
                };
                if self
                    .approval_broker
                    .resolve_with_answer(&id, decision, answer)
                {
                    Ok(IpcResponse::Ack {
                        accepted: true,
                        detail: Some(format!(
                            "{} approval '{id}'",
                            if approve { "approved" } else { "denied" }
                        )),
                    })
                } else {
                    Err((
                        "not_found".into(),
                        format!("pending approval '{id}' not found"),
                    ))
                }
            }
            IpcRequest::SecretIndex { secrets } => match &self.secret_index {
                Some(index) => {
                    index.set(secrets);
                    Ok(IpcResponse::Ack {
                        accepted: true,
                        detail: Some("secret index updated".into()),
                    })
                }
                None => Ok(IpcResponse::Ack {
                    accepted: false,
                    detail: Some("this daemon reads the secrets file itself".into()),
                }),
            },
            IpcRequest::OpenedFolders { folders } => match &self.remote_effector {
                Some(remote) => {
                    remote.set_opened_folders(folders);
                    Ok(IpcResponse::Ack {
                        accepted: true,
                        detail: Some("opened folders updated".into()),
                    })
                }
                None => Ok(IpcResponse::Ack {
                    accepted: false,
                    detail: Some("this daemon keeps the opened folders itself".into()),
                }),
            },
            IpcRequest::IntentionAdd { intention } => {
                if intention.id.trim().is_empty() {
                    return Err(("invalid_request".into(), "intention id cannot be empty".into()));
                }
                let id = intention.id.clone();
                {
                    let mut sched = self.scheduler.lock().unwrap_or_else(|e| e.into_inner());
                    let mut b = self.backend.clone();
                    sched
                        .upsert(&mut b, intention)
                        .map_err(|e| ("backend_error".into(), e.to_string()))?;
                }
                self.wakeup_notify.notify_one();
                Ok(IpcResponse::Ack {
                    accepted: true,
                    detail: Some(format!("scheduled intention '{id}'")),
                })
            }
            IpcRequest::IntentionList => {
                let intentions = self
                    .scheduler
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .list();
                Ok(IpcResponse::IntentionList { intentions })
            }
            IpcRequest::IntentionCancel { id } => {
                let removed = {
                    let mut sched = self.scheduler.lock().unwrap_or_else(|e| e.into_inner());
                    let mut b = self.backend.clone();
                    sched
                        .cancel(&mut b, &id)
                        .map_err(|e| ("backend_error".into(), e.to_string()))?
                };
                if removed {
                    self.wakeup_notify.notify_one();
                    Ok(IpcResponse::Ack {
                        accepted: true,
                        detail: Some(format!("cancelled intention '{id}'")),
                    })
                } else {
                    Err(("not_found".into(), format!("intention '{id}' not found")))
                }
            }
            IpcRequest::StreamSnapshot => {
                let status = self
                    .build_status()
                    .map_err(|e| ("status_error".into(), e.to_string()))?;
                Ok(IpcResponse::StreamSnapshot(
                    self.live_stream.snapshot_with_status(status),
                ))
            }
            IpcRequest::Shutdown => {
                let _ = self.shutdown_tx.send(true);
                self.wakeup_notify.notify_waiters();
                Ok(IpcResponse::Ack {
                    accepted: true,
                    detail: Some("shutting down".into()),
                })
            }
            other => Err((
                "unsupported".into(),
                format!("unexpected control request: {other:?}"),
            )),
        }
    }
}

impl DaemonControlHandler {
    fn provider_error(failure: ProviderFailure) -> (String, String) {
        (failure.code.to_string(), failure.message)
    }

    /// Make `alias` the active model and the "auto" fallback, announcing the change.
    fn switch_active_model(&self, alias: &str) {
        let changed = {
            let mut active = self.active_model.write().unwrap_or_else(|e| e.into_inner());
            let changed = *active != alias;
            *active = alias.to_string();
            changed
        };
        *self.fallback_alias.write().unwrap_or_else(|e| e.into_inner()) = alias.to_string();
        if changed {
            self.live_stream.record_event(
                &self.ipc_state.events,
                TurnEventKind::ModelChanged {
                    model: alias.to_string(),
                },
            );
        }
    }

    /// `SetModel`: resolve, save the choice, and switch now when idle or at the next turn
    /// boundary when a turn is in flight (the turn keeps its model).
    fn handle_set_model(&self, requested: &str) -> std::result::Result<IpcResponse, (String, String)> {
        let spec = self.providers.resolve_model(requested).map_err(Self::provider_error)?;
        if let Err(err) = crate::model_state::save_model(&self.model_state_path, &spec) {
            tracing::warn!(error = %err, "could not save the chosen model");
        }
        let (now, changed) = {
            let mb = self.mailbox.lock().unwrap_or_else(|e| e.into_inner());
            let mut pending = self.pending_model.lock().unwrap_or_else(|e| e.into_inner());
            if mb.turn_active {
                *pending = Some(spec.clone());
                (false, false)
            } else {
                *pending = None;
                (true, commit_model(&self.active_model, &self.fallback_alias, &spec))
            }
        };
        if changed {
            self.live_stream.record_event(
                &self.ipc_state.events,
                TurnEventKind::ModelChanged { model: spec.clone() },
            );
        }
        Ok(IpcResponse::Ack {
            accepted: true,
            detail: Some(if now {
                format!("model set to {spec}")
            } else {
                format!("model set to {spec} after the current turn")
            }),
        })
    }

    /// After a key was set: if the active model was only a fallback because the configured
    /// default could not be resolved, move to the configured default now that it can.
    fn after_provider_set(&self, default_was_unresolvable: bool) {
        if !default_was_unresolvable || self.router.resolve_alias(&self.default_model).is_err() {
            return;
        }
        let on_fallback = *self.active_model.read().unwrap_or_else(|e| e.into_inner())
            == *self.fallback_alias.read().unwrap_or_else(|e| e.into_inner());
        if on_fallback {
            self.switch_active_model(&self.default_model);
        }
    }

    /// After a key was cleared: if the active model no longer resolves, fall back like start-up.
    fn after_provider_clear(&self) {
        let active = self.active_model.read().unwrap_or_else(|e| e.into_inner()).clone();
        if self.router.resolve_alias(&active).is_err() {
            let fallback = resolve_initial_model_alias(&self.router, &self.default_model);
            self.switch_active_model(&fallback);
        }
    }

    async fn handle_provider(&self, req: IpcRequest) -> std::result::Result<IpcResponse, (String, String)> {
        match req {
            IpcRequest::ProviderList => Ok(IpcResponse::ProviderList {
                providers: self.providers.list(),
            }),
            IpcRequest::ListModels => {
                let models = self.providers.list_models().await;
                let active = self.active_model.read().unwrap_or_else(|e| e.into_inner()).clone();
                Ok(IpcResponse::ModelList {
                    active: self.providers.canonical_active(&active),
                    models,
                })
            }
            IpcRequest::SetModel { model } => self.handle_set_model(&model),
            IpcRequest::ProviderSetCredential { provider, secret } => {
                let default_unresolvable = self.router.resolve_alias(&self.default_model).is_err();
                self.providers
                    .set(&provider, &secret)
                    .await
                    .map_err(Self::provider_error)?;
                drop(secret);
                self.after_provider_set(default_unresolvable);
                let active = self.active_model.read().unwrap_or_else(|e| e.into_inner()).clone();
                Ok(IpcResponse::Ack {
                    accepted: true,
                    detail: Some(format!("key accepted, using {active}")),
                })
            }
            IpcRequest::ProviderClear { provider } => {
                self.providers.clear(&provider).await.map_err(Self::provider_error)?;
                self.after_provider_clear();
                let still = self
                    .providers
                    .list()
                    .into_iter()
                    .find(|p| p.id == provider)
                    .and_then(|p| p.source);
                Ok(IpcResponse::Ack {
                    accepted: true,
                    detail: Some(match still {
                        Some(source) => format!("vault entry removed; still configured from {source}"),
                        None => "vault entry removed; no key remains".to_string(),
                    }),
                })
            }
            other => Err((
                "unsupported".into(),
                format!("unexpected provider request: {other:?}"),
            )),
        }
    }
}

impl ControlHandler for DaemonControlHandler {
    fn handle<'a>(&'a self, req: IpcRequest) -> ControlFuture<'a> {
        Box::pin(async move {
            let read_only = matches!(
                req,
                IpcRequest::Status
                    | IpcRequest::StreamSnapshot
                    | IpcRequest::ShardList
                    | IpcRequest::IntentionList
                    | IpcRequest::ProviderList
                    | IpcRequest::ListModels
                    | IpcRequest::ContextReport
                    | IpcRequest::AgathoReport { .. }
            );
            let is_shutdown = matches!(req, IpcRequest::Shutdown);
            // A fenced daemon accepts no more work (it may still be asked to stop).
            if !read_only && !is_shutdown && self.store.check_fenced() {
                return Ok(IpcResponse::Error {
                    code: "fenced".into(),
                    message: FENCED_NOTICE.into(),
                });
            }
            // What the answer tells the user is saved must be in the home first.
            let saves = matches!(
                req,
                IpcRequest::SetModel { .. }
                    | IpcRequest::ProviderSetCredential { .. }
                    | IpcRequest::ProviderClear { .. }
            );
            let result = match req {
                req @ (IpcRequest::ProviderList
                | IpcRequest::ListModels
                | IpcRequest::SetModel { .. }
                | IpcRequest::ProviderSetCredential { .. }
                | IpcRequest::ProviderClear { .. }) => self.handle_provider(req).await,
                req => self.handle_sync(req),
            };
            let mut resp = match result {
                Ok(resp) => resp,
                Err((code, message)) => IpcResponse::Error { code, message },
            };
            if (saves || is_shutdown) && self.store.homed() {
                let store = Arc::clone(&self.store);
                let settled = tokio::task::spawn_blocking(move || store.settle())
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
                if let (Err(why), IpcResponse::Ack { detail, .. }) = (settled, &mut resp) {
                    let note = if self.store.is_fenced() {
                        FENCED_NOTICE.to_string()
                    } else {
                        format!("not saved to the store yet: {why}; it will be retried")
                    };
                    *detail = Some(match detail.take() {
                        Some(d) => format!("{d} ({note})"),
                        None => note,
                    });
                }
            }
            if !read_only {
                // Queues, mounts, intentions, approvals or taint may have changed.
                self.status.publish();
            }
            Ok(resp)
        })
    }
}

/// Whether a submitted prompt is text the user typed (so the paths in it may name folders): a
/// prompt or steer from the interactive client, or an untagged follow-up. Follow-ups from other
/// sources are tagged (`[source] ...`) and never count, and neither does an external event or an
/// intention.
fn typed_by_user(mode: SubmitQueueMode, source: &str) -> bool {
    match mode {
        SubmitQueueMode::FollowUp => source == "tui" || source == "cli",
        _ => matches!(parse_input_source(source), InputSource::InteractiveUser),
    }
}

/// Source tag shown with a user message: `user` for the interactive user.
fn input_source_tag(source: &InputSource) -> String {
    match source {
        InputSource::InteractiveUser => "user".to_string(),
        InputSource::ExternalEvent { tag } => tag.clone(),
        InputSource::Intention { id } => format!("intention:{id}"),
        InputSource::HookRetry => "hook_retry".to_string(),
    }
}

fn parse_input_source(source: &str) -> InputSource {
    let trimmed = source.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("tui")
        || trimmed.eq_ignore_ascii_case("cli")
        || trimmed.eq_ignore_ascii_case("interactive")
    {
        InputSource::InteractiveUser
    } else if let Some(id) = trimmed.strip_prefix("intention:") {
        InputSource::Intention { id: id.to_string() }
    } else {
        InputSource::ExternalEvent {
            tag: trimmed.to_string(),
        }
    }
}

fn list_ipc_shards(backend: &SharedBackend<AexBackend>) -> Result<Vec<IpcShardSummary>> {
    let mut mounts = backend.mounts(&ShardId::Continuum)?;
    mounts.sort_by(|a, b| a.mount_name.cmp(&b.mount_name));
    let mut out = Vec::with_capacity(mounts.len());
    for m in mounts {
        let stale = backend.is_mount_stale(&m)?;
        let taint = m.target.default_taint();
        out.push(IpcShardSummary {
            mount_name: m.mount_name,
            shard: m.target,
            pinned_time: m.pinned_time,
            pinned: m.pinned,
            stale,
            taint,
        });
    }
    Ok(out)
}

fn exchange_has_untrusted_taint(ex: &StreamExchange) -> bool {
    ex.taint == TaintLevel::UntrustedExternal
        || ex.steps.iter().any(|s| {
            s.tool_results
                .iter()
                .any(|tr| tr.taint == TaintLevel::UntrustedExternal)
        })
}

fn compute_effective_taint(backend: &SharedBackend<AexBackend>) -> Result<TaintLevel> {
    let mut taint = TaintLevel::TrustedUser;
    for m in backend.mounts(&ShardId::Continuum)? {
        taint = taint.join(m.target.default_taint());
    }
    for fact in backend.list_prefix(&ShardId::Continuum, "stream/", usize::MAX)? {
        if fact.prop != Prop::Json || keys::parse_stream(&fact.key).is_none() {
            continue;
        }
        if let Ok(ex) = serde_json::from_slice::<StreamExchange>(&fact.value) {
            taint = taint.join(ex.taint);
            for step in &ex.steps {
                for tr in &step.tool_results {
                    taint = taint.join(tr.taint);
                }
            }
        }
    }
    Ok(taint)
}

fn load_sorted_stream_exchanges(backend: &SharedBackend<AexBackend>) -> Result<Vec<StreamExchange>> {
    let facts = backend.list_prefix(&ShardId::Continuum, "stream/", usize::MAX)?;
    let mut exchanges = Vec::new();
    for fact in facts {
        if fact.prop != Prop::Json || keys::parse_stream(&fact.key).is_none() {
            continue;
        }
        let ex: StreamExchange = serde_json::from_slice(&fact.value)
            .map_err(|e| CoreError::Backend(format!("corrupt stream exchange '{}': {e}", fact.key)))?;
        exchanges.push(ex);
    }
    exchanges.sort_by_key(|ex| ex.seq);
    Ok(exchanges)
}

fn exchanges_to_display_lines(exchanges: &[StreamExchange]) -> Vec<String> {
    let mut lines = Vec::new();
    for ex in exchanges {
        for (idx, line) in ex.user_text.split('\n').enumerate() {
            if idx == 0 {
                lines.push(format!("User: {line}"));
            } else {
                lines.push(format!("  {line}"));
            }
        }
        for step in &ex.steps {
            for block in &step.blocks {
                match block {
                    ContentBlock::Text { text } => {
                        for line in text.split('\n') {
                            lines.push(line.to_string());
                        }
                    }
                    ContentBlock::ToolUse(call) => {
                        lines.push(format!("[tool] {} ({})", call.name, call.id));
                    }
                    _ => {}
                }
            }
        }
        if !matches!(ex.outcome, TurnOutcome::Completed) {
            lines.push(format!("[turn] {:?}", ex.outcome));
        }
    }
    lines
}

/// Rebuild structured items from persisted exchanges after a restart. Recoverable: user
/// message (source tag, timestamp; queue mode is not stored and reads `start_or_steer`),
/// assistant text, tool calls with their result status and summary, and a notice for a turn that
/// did not complete. Not recoverable: reasoning (stored only as provider blobs), per-turn usage,
/// model and duration (so no `TurnEnd` items), and notices for rebase/model change/attention.
fn exchanges_to_transcript_items(
    exchanges: &[StreamExchange],
    redactor: &SecretRedactor,
) -> Vec<TranscriptItem> {
    let mut items = Vec::new();
    for ex in exchanges {
        items.push(TranscriptItem::User {
            text: redactor.redact(&ex.user_text).text,
            source: input_source_tag(&ex.source),
            queue_mode: SubmitQueueMode::StartOrSteer,
            ts_ms: ex.timestamp_ms,
        });
        for step in &ex.steps {
            for block in &step.blocks {
                match block {
                    ContentBlock::Text { text } => items.push(TranscriptItem::Assistant {
                        text: redactor.redact(text).text,
                    }),
                    ContentBlock::ToolUse(call) => {
                        let result = step
                            .tool_results
                            .iter()
                            .find(|r| r.tool_call_id == call.id);
                        items.push(TranscriptItem::Tool {
                            tool_call_id: call.id.clone(),
                            name: call.name.clone(),
                            args_preview: redacted_preview(redactor, &call.arguments.to_string()),
                            status: match result {
                                Some(r) if r.is_error => ToolStatus::Error,
                                Some(_) => ToolStatus::Ok,
                                None => ToolStatus::Error,
                            },
                            summary: match result {
                                Some(r) => redacted_preview(redactor, &r.content),
                                None => Some("not run".to_string()),
                            },
                        });
                    }
                    _ => {}
                }
            }
        }
        if !matches!(ex.outcome, TurnOutcome::Completed) {
            items.push(TranscriptItem::Notice {
                kind: NoticeKind::Info,
                text: format!("turn {:?}", ex.outcome),
            });
        }
    }
    items
}

/// Startup warnings (no key values): config problems plus the model the daemon fell back to.
fn startup_warnings(
    config: &AgdConfig,
    vault_keys: &VaultKeys,
    router: &ModelRouter,
    initial_alias: &str,
    raw_config_toml: Option<&str>,
) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(raw) = raw_config_toml {
        out.extend(crate::config::unknown_provider_section_warnings(raw));
    }
    let default_warnings = config.default_model_warnings_with_vault(vault_keys);
    let fell_back = router.resolve_alias(&config.default_model).is_err();
    if fell_back || !default_warnings.is_empty() {
        out.extend(default_warnings);
        if fell_back {
            out.push(format!("falling back to model \"{initial_alias}\""));
        }
    }
    out
}

/// Warnings for features that are switched off in client-effector mode: one per enabled stdio
/// MCP server (HTTP servers stay), and one if `hooks.toml` defines any hook.
fn hosted_profile_warnings(mcp: &McpConfig, hooks: &HooksConfig) -> Vec<String> {
    let mut out: Vec<String> = mcp
        .enabled_servers()
        .filter(|(_, c)| !c.is_http())
        .map(|(name, _)| {
            format!("MCP stdio server \"{name}\" is not available in client-effector mode")
        })
        .collect();
    if !hooks.hooks.is_empty() {
        out.push("hooks are not available in client-effector mode; hooks.toml is ignored".to_string());
    }
    out
}

/// Feature strings for `Welcome.capabilities`: what this daemon can do, so a client can tell.
/// Client-effector mode cannot do any of the host-bound features.
fn feature_capabilities(client_mode: bool) -> Vec<String> {
    if client_mode {
        return Vec::new();
    }
    ["subagents", "preview_edit", "desktop", "mcp_stdio", "hooks"]
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

/// Open the vault per the spec: encrypted with `AGD_VAULT_KEY` when given; unencrypted (with one
/// warning once it holds a key) only in local effector mode; unavailable in client mode without
/// the key. A wrong key, a tampered file or an encrypted file without the key is an error here.
#[allow(clippy::type_complexity)]
fn open_vault(
    store_dir: &Path,
    vault_path: Option<&Path>,
    vault_key: Option<&agd_proto::Secret>,
    client_mode: bool,
) -> Result<(Option<Arc<dyn Vault>>, Option<VaultUnavailable>, VaultKeys)> {
    let path = vault_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| store_dir.join(VAULT_FILE));
    let key = match vault_key {
        Some(k) if !k.expose().trim().is_empty() => Some(VaultCipherKey::from_base64(k.expose())?),
        _ => None,
    };
    if key.is_none() && client_mode {
        if path.exists() {
            eprintln!(
                "agd: warning: {} exists but AGD_VAULT_KEY is not set; in client-effector mode the vault is not used",
                path.display()
            );
        }
        return Ok((None, Some(VaultUnavailable::ClientModeWithoutKey), VaultKeys::new()));
    }
    let vault = FileVault::open(&path, key)?;
    let keys = vault.load_all()?;
    if vault.holds_plaintext_entries() {
        eprintln!(
            "agd: warning: provider keys in {} are stored unencrypted (mode 0600); set AGD_VAULT_KEY to encrypt them",
            path.display()
        );
    }
    Ok((Some(Arc::new(vault) as Arc<dyn Vault>), None, keys))
}

/// Make `spec` the active model and the "auto" fallback. True when the active model changed.
fn commit_model(active: &RwLock<String>, fallback: &RwLock<String>, spec: &str) -> bool {
    let changed = {
        let mut active = active.write().unwrap_or_else(|e| e.into_inner());
        let changed = *active != spec;
        *active = spec.to_string();
        changed
    };
    *fallback.write().unwrap_or_else(|e| e.into_inner()) = spec.to_string();
    changed
}

fn resolve_initial_model_alias(router: &ModelRouter, configured: &str) -> String {
    if router.resolve_alias(configured).is_ok() {
        return configured.to_string();
    }
    for candidate in [
        "default",
        "local",
        "local:default",
        "sonnet",
        "opus",
        "haiku",
        "gpt-4o",
        "gpt-4.1",
        "gemini",
    ] {
        if router.resolve_alias(candidate).is_ok() {
            return candidate.to_string();
        }
    }
    configured.to_string()
}

fn load_policy_or_default(
    explicit: Option<PolicyConfig>,
    path: Option<&Path>,
    bwrap_available: bool,
) -> Result<PolicyConfig> {
    if let Some(p) = explicit {
        return Ok(p);
    }
    let Some(p) = path else {
        return Ok(default_daemon_policy(bwrap_available));
    };
    match std::fs::read_to_string(p) {
        Ok(raw) => Ok(PolicyConfig::from_toml(&raw)?),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            Ok(default_daemon_policy(bwrap_available))
        }
        Err(err) => Err(DaemonError::Io(err)),
    }
}

fn load_mcp_config_or_default(path: Option<&Path>) -> McpConfig {
    let Some(p) = path else {
        return McpConfig::default();
    };
    if !p.exists() {
        return McpConfig::default();
    }
    match McpConfig::load(p) {
        Ok(cfg) => cfg,
        Err(err) => {
            tracing::warn!(path = %p.display(), error = %err, "failed to load mcp.toml; continuing without MCP servers");
            McpConfig::default()
        }
    }
}

fn load_pin_registry(store_dir: &Path) -> McpPinRegistry {
    let path = store_dir.join(MCP_PINS_FILE);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => McpPinRegistry::new(),
    }
}

fn save_pin_registry(store_dir: &Path, pins: &McpPinRegistry) {
    let path = store_dir.join(MCP_PINS_FILE);
    if let Ok(bytes) = serde_json::to_vec_pretty(pins) {
        let _ = std::fs::write(&path, bytes);
    }
}

/// How long a store that could not be saved waits before the loop tries again.
const STORE_RETRY_MS: u64 = 5_000;
/// How often a homed store is asked whether a commit is due (the library has no timer thread).
const STORE_COMMIT_TICK: Duration = Duration::from_millis(250);

/// The daemon's view of its store's home: saving (acknowledgement), the fence, and the small
/// state files. In a local store it does nothing (every method is a no-op), so today's behaviour
/// is untouched.
///
/// "Saved" is only ever said after [`StoreWatch::settle`] returned Ok: a head naming every
/// change so far is in the home. The daemon says it at: turn end (before `TurnFinished`), before
/// it reports idle, before sleep and shutdown, and before answering `Shutdown`, a key or a model
/// choice.
struct StoreWatch {
    backend: SharedBackend<AexBackend>,
    control: StoreControl,
    homed: bool,
    state: Option<StateSync>,
    live: Arc<LiveStreamTracker>,
    ipc_state: Arc<ContinuumIpcState>,
    shutdown_tx: watch::Sender<bool>,
    wakeup: Arc<Notify>,
    fenced: AtomicBool,
    retry_ms: u64,
    /// The last flush error, while the store is not saved.
    unsettled: Mutex<Option<String>>,
}

impl StoreWatch {
    fn homed(&self) -> bool {
        self.homed
    }

    fn is_fenced(&self) -> bool {
        self.fenced.load(Ordering::Acquire)
    }

    /// Whether the home was taken by another instance (asks the store; no request is made).
    fn check_fenced(&self) -> bool {
        if self.homed && self.control.fenced().is_some() {
            self.note_fenced();
        }
        self.is_fenced()
    }

    /// Tells attached clients once, and stops the daemon. Nothing is retried or written.
    fn note_fenced(&self) {
        if self.fenced.swap(true, Ordering::AcqRel) {
            return;
        }
        self.live.record_event(
            &self.ipc_state.events,
            TurnEventKind::AttentionUpdate {
                lane: AttentionLane::Now,
                summary: FENCED_NOTICE.to_string(),
            },
        );
        let _ = self.shutdown_tx.send(true);
        self.wakeup.notify_waiters();
    }

    /// Whether the last attempt to save failed (the daemon does not report idle meanwhile).
    fn unsettled(&self) -> bool {
        self.unsettled.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    fn note_error(&self, err: &CoreError) -> String {
        if matches!(err, CoreError::Fenced { .. }) {
            self.note_fenced();
            return FENCED_NOTICE.to_string();
        }
        let msg = err.to_string();
        let first = {
            let mut u = self.unsettled.lock().unwrap_or_else(|e| e.into_inner());
            let first = u.as_deref() != Some(msg.as_str());
            *u = Some(msg.clone());
            first
        };
        if first {
            self.live.record_event(
                &self.ipc_state.events,
                TurnEventKind::AttentionUpdate {
                    lane: AttentionLane::Now,
                    summary: format!(
                        "Not saved: the store could not reach its home ({msg}). Changes since the last save are not safe yet; trying again."
                    ),
                },
            );
        }
        msg
    }

    /// Writes the state files that changed, then commits a head naming every change so far.
    /// Ok only once that head is in the home. A failure is shown (event, and the daemon does
    /// not report idle) and is retried at the next opportunity.
    fn settle(&self) -> std::result::Result<(), String> {
        if !self.homed {
            return Ok(());
        }
        if self.check_fenced() {
            return Err(FENCED_NOTICE.to_string());
        }
        let mut result = Ok(());
        if let Some(state) = &self.state {
            // An unreadable file is no reason not to save the rest.
            if let Err(e) = state.push_changed() {
                result = Err(e);
            }
        }
        let flushed = self
            .backend
            .inner()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .flush();
        if let Err(e) = flushed {
            result = Err(e);
        }
        match result {
            Ok(()) => {
                let was = self.unsettled.lock().unwrap_or_else(|e| e.into_inner()).take();
                if was.is_some() {
                    self.live.record_event(
                        &self.ipc_state.events,
                        TurnEventKind::AttentionUpdate {
                            lane: AttentionLane::Ambient,
                            summary: "The store is saved to its home again.".to_string(),
                        },
                    );
                }
                Ok(())
            }
            Err(e) => Err(self.note_error(&e)),
        }
    }

    /// Group commit for a burst of writes to a local store (no-op for a homed one).
    fn burst(self: &Arc<Self>) -> Burst {
        if !self.homed {
            self.backend.inner().lock().unwrap_or_else(|e| e.into_inner()).begin_batch();
        }
        Burst { watch: Arc::clone(self), open: true }
    }
}

/// Ends the group commit [`StoreWatch::burst`] began (also on an early return).
struct Burst {
    watch: Arc<StoreWatch>,
    open: bool,
}

impl Burst {
    fn end(&mut self) {
        if std::mem::take(&mut self.open) && !self.watch.homed {
            let r = self
                .watch
                .backend
                .inner()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .end_batch();
            if let Err(err) = r {
                tracing::warn!(error = %err, "group commit at turn end failed");
            }
        }
    }
}

impl Drop for Burst {
    fn drop(&mut self) {
        self.end();
    }
}

struct TurnLoopResources {
    /// Client-effector mode: host-bound tools are unavailable and must not be mentioned.
    hosted: bool,
    engine: TurnEngine,
    backend: SharedBackend<AexBackend>,
    builtin_suite: BuiltInToolSuite<AexBackend>,
    policy_config: PolicyConfig,
    diff_tracker: Arc<Mutex<TurnDiffTracker>>,
    ipc_state: Arc<ContinuumIpcState>,
    scheduler: Arc<Mutex<IntentionScheduler>>,
    approval_broker: Arc<ApprovalBroker>,
    mailbox: Arc<Mutex<TurnMailbox>>,
    live_stream: Arc<LiveStreamTracker>,
    active_model: Arc<RwLock<String>>,
    active_workers: Arc<AtomicUsize>,
    status: Arc<StatusPublisher>,
    redactor: SecretRedactor,
    pending_clean_rebase: Arc<AtomicBool>,
    decider: DeciderConfig,
    fallback_model_alias: Arc<RwLock<String>>,
    pending_model: Arc<Mutex<Option<String>>>,
    daily_budget_usd: Option<f64>,
    idle_grace_ms: u64,
    hook_runner: HookRunner,
    mirror: JsonlExchangeMirror,
    continuum_id: String,
    workspace_root: PathBuf,
    wakeup_notify: Arc<Notify>,
    shutdown_rx: watch::Receiver<bool>,
    telemetry: Arc<Telemetry>,
    apperception: Arc<Apperception>,
    store: Arc<StoreWatch>,
}

impl TurnLoopResources {
    fn fallback_alias_now(&self) -> String {
        self.fallback_model_alias
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

async fn run_continuum_loop(mut res: TurnLoopResources) {
    let mut idle_tracker = IdleRestTracker::new(res.idle_grace_ms);
    let mut prev_pre_turn: Option<String> = None;

    loop {
        if *res.shutdown_rx.borrow() {
            break;
        }

        // 1. Collect any scheduled intentions due now.
        {
            let now_ms = now_epoch_ms();
            let mut sched = res.scheduler.lock().unwrap_or_else(|e| e.into_inner());
            let mut b = res.backend.clone();
            if let Err(err) = sched.collect_due(&mut b, now_ms, &res.ipc_state.steering) {
                tracing::warn!(error = %err, "failed collecting due intentions");
            }
        }

        // 1b. A homed store: stop when the home was taken; and before the daemon can report
        //     idle, save everything so far (state files and a head naming every change).
        if res.store.homed() {
            if res.store.check_fenced() {
                break;
            }
            let nothing_queued = {
                let mb = res.mailbox.lock().unwrap_or_else(|e| e.into_inner());
                mb.prompts.is_empty()
                    && !res.ipc_state.steering.has_steer()
                    && res.ipc_state.steering.follow_up_len() == 0
            };
            if nothing_queued {
                let store = Arc::clone(&res.store);
                let _ = tokio::task::spawn_blocking(move || store.settle()).await;
                if res.store.is_fenced() {
                    break;
                }
            }
        }

        // 2. Pop next prompt or follow-up under mailbox lock. A model chosen with `SetModel`
        //    during the last turn takes effect here, before the next turn reads the model.
        let mut boundary_switch = None;
        let next_turn = {
            let mut mb = res.mailbox.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(spec) = res.pending_model.lock().unwrap_or_else(|e| e.into_inner()).take()
                && commit_model(&res.active_model, &res.fallback_model_alias, &spec)
            {
                boundary_switch = Some(spec);
            }
            if let Some(prompt) = mb.prompts.pop_front() {
                mb.turn_active = true;
                res.ipc_state.set_continuum_idle(false);
                Some(prompt)
            } else if let Some(follow_up) = res.ipc_state.steering.pop_follow_up() {
                mb.turn_active = true;
                res.ipc_state.set_continuum_idle(false);
                Some(QueuedTurn {
                    source: InputSource::InteractiveUser,
                    queue_mode: SubmitQueueMode::FollowUp,
                    user_text: follow_up,
                    model_alias: None,
                })
            } else if let Some(steer) = res.ipc_state.steering.take_steer() {
                mb.turn_active = true;
                res.ipc_state.set_continuum_idle(false);
                Some(QueuedTurn {
                    source: InputSource::InteractiveUser,
                    queue_mode: SubmitQueueMode::Steer,
                    user_text: steer,
                    model_alias: None,
                })
            } else {
                mb.turn_active = false;
                // Idle is said only for a store that is saved.
                res.ipc_state.set_continuum_idle(!res.store.unsettled());
                None
            }
        };

        if let Some(model) = boundary_switch {
            res.live_stream
                .record_event(&res.ipc_state.events, TurnEventKind::ModelChanged { model });
        }

        // Idle flag, queue counts and due intentions may have changed.
        res.status.publish();

        if let Some(turn) = next_turn {
            idle_tracker.mark_active();
            execute_queued_turn(&mut res, turn, &mut prev_pre_turn).await;
            continue;
        }

        // 3. Idle & zero-cost rest evaluation.
        let now_ms = now_epoch_ms();
        let next_intention_ms = {
            let sched = res.scheduler.lock().unwrap_or_else(|e| e.into_inner());
            sched.next_deadline_ms()
        };
        let pending_approvals = res.approval_broker.pending_count();
        let pending_follow_ups = res.ipc_state.steering.follow_up_len();
        let active_workers = res.active_workers.load(Ordering::Acquire);
        let idle_action = idle_tracker.poll_idle_with_approvals(
            now_ms,
            false,
            pending_approvals,
            active_workers,
            pending_follow_ups,
        );

        if idle_action == IdleAction::FireSleepNow {
            let mut backend_for_sleep = res.backend.clone();
            if let Err(err) =
                consolidate_on_sleep(&mut backend_for_sleep, &ConsolidationConfig::default())
            {
                tracing::warn!(error = %err, "idle Sleep memory consolidation failed");
            }
            let sleep_ctx = HookContext::new(&res.continuum_id)
                .with_cwd(&res.workspace_root)
                .with_transcript_path(res.mirror.active_epoch_path());
            match res
                .hook_runner
                .run_sleep(&sleep_ctx, 0, pending_approvals, active_workers)
                .await
            {
                Ok(out) if !out.skipped_not_idle => {
                    res.ipc_state.record_sleep_trigger();
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(error = %err, "Sleep hook failed");
                }
            }
        }

        if idle_action == IdleAction::FireSleepNow && res.store.homed() {
            // Before the mind sleeps (and its container may): everything is in the home.
            let store = Arc::clone(&res.store);
            let _ = tokio::task::spawn_blocking(move || store.settle()).await;
        }

        let next_idle_ms = match idle_action {
            IdleAction::WaitUntilMs(t) => Some(t),
            _ => None,
        };
        let wake_at_ms = match (next_intention_ms, next_idle_ms) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        // A store that could not be saved is tried again, with no one asking.
        let wake_at_ms = if res.store.unsettled() {
            let retry = now_epoch_ms().saturating_add(res.store.retry_ms);
            Some(wake_at_ms.map_or(retry, |t| t.min(retry)))
        } else {
            wake_at_ms
        };

        match wake_at_ms {
            Some(target_ms) => {
                let wait_ms = target_ms.saturating_sub(now_epoch_ms());
                tokio::select! {
                    _ = res.wakeup_notify.notified() => {}
                    _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => {}
                    changed = res.shutdown_rx.changed() => {
                        if changed.is_err() || *res.shutdown_rx.borrow() {
                            break;
                        }
                    }
                }
            }
            None => {
                // True zero-cost rest: zero timers, zero polling, zero CPU, zero LLM calls.
                tokio::select! {
                    _ = res.wakeup_notify.notified() => {}
                    changed = res.shutdown_rx.changed() => {
                        if changed.is_err() || *res.shutdown_rx.borrow() {
                            break;
                        }
                    }
                }
            }
        }
    }
}

async fn run_three_tier_decider(
    res: &TurnLoopResources,
    requested_alias: &str,
    user_text: &str,
) -> (String, Option<String>, Option<Vec<String>>, Option<DecisionId>) {
    let effective_taint = compute_effective_taint(&res.backend).unwrap_or(TaintLevel::TrustedUser);
    let mounted_shards: Vec<String> = res
        .backend
        .mounts(&ShardId::Continuum)
        .unwrap_or_default()
        .into_iter()
        .map(|m| m.target.slug())
        .collect();
    let recall_candidates: Vec<(String, u16)> = res
        .backend
        .recall_similar(user_text, None, 4)
        .unwrap_or_default()
        .into_iter()
        .map(|hit| (hit.shard.slug(), hit.score.min(10_000) as u16))
        .collect();

    let input = DeciderInput {
        user_text: user_text.to_string(),
        effective_taint,
        mounted_shards,
        recall_candidates,
        estimated_context_tokens: 0,
    };

    // The turn decision is the `route` question of the apperception interface: tier 1 is the
    // rules (zero tokens), tier 2 the router-model classifier side call (`max_tokens = 64`,
    // `temperature = 0.0`) asked ONLY when the rules are unsure and `router_model` is
    // configured, tier 3 the epistemological gate applied to whichever answer is taken.
    let question = RouteQuestion { input: input.clone() };
    let responder_alias = res
        .decider
        .router_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter(|alias| res.engine.router.resolve_alias(alias).is_ok());
    let responder = responder_alias.map(|alias| RouterModelResponder {
        router: res.engine.router.as_ref(),
        transport: res.engine.transport.as_deref(),
        alias,
        taint: effective_taint,
    });
    let answer = crate::apperception::ask(
        &question,
        responder.as_ref().map(|r| r as &dyn crate::apperception::Responder),
        Duration::from_millis(res.apperception.settings().route_deadline_ms),
    )
    .await;
    let decision_id = res.apperception.note(&question, &answer, true);
    let final_decision: RoutingDecision = answer.choice;

    // Resolve model alias only when `requested_alias == "auto"` so explicit user model choices
    // keep warm intra-epoch session affinity intact.
    let resolved_alias = if requested_alias == "auto" {
        let tier_candidate = match final_decision.model_tier {
            ModelTierChoice::Fast => res.decider.fast_model.as_deref(),
            ModelTierChoice::Standard => None,
            ModelTierChoice::Deep => res.decider.deep_model.as_deref(),
        };
        tier_candidate
            .map(str::trim)
            .filter(|s| !s.is_empty() && res.engine.router.resolve_alias(s).is_ok())
            .map(str::to_string)
            .unwrap_or_else(|| res.fallback_alias_now())
    } else {
        requested_alias.to_string()
    };

    let bank1_tools: Vec<&String> = final_decision
        .activate_bank1_tools
        .iter()
        .filter(|t| !(res.hosted && crate::engine::HOSTED_UNAVAILABLE_TOOLS.contains(&t.as_str())))
        .collect();
    let bank1_hint = if bank1_tools.is_empty() {
        None
    } else {
        Some(format!(
            "[decider_bank1_active: {} directly callable without tool_search]",
            bank1_tools
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))
    };

    let epoch_bank0 = select_epoch_bank0_tools(&input, &final_decision).map(|mut names| {
        let always_on: &[&str] = if res.hosted {
            &["call_deferred"]
        } else {
            &["subagent_spawn", "call_deferred"]
        };
        for always in always_on.iter().copied() {
            if !names.contains(&always) {
                names.push(always);
            }
        }
        names.into_iter().map(str::to_string).collect()
    });

    (resolved_alias, bank1_hint, epoch_bank0, Some(decision_id))
}

async fn execute_queued_turn(
    res: &mut TurnLoopResources,
    turn: QueuedTurn,
    prev_pre_turn: &mut Option<String>,
) {
    let model_alias = match turn.model_alias {
        Some(alias) => {
            let changed = {
                let mut active = res.active_model.write().unwrap_or_else(|e| e.into_inner());
                let changed = *active != alias;
                *active = alias.clone();
                changed
            };
            if changed {
                res.live_stream.record_event(
                    &res.ipc_state.events,
                    TurnEventKind::ModelChanged {
                        model: alias.clone(),
                    },
                );
                res.status.publish();
            }
            alias
        }
        None => res
            .active_model
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone(),
    };

    if let Some(limit) = res.daily_budget_usd {
        let exceeded = res
            .engine
            .router
            .ledger()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .exceeds_usd_budget(limit);
        if exceeded {
            res.live_stream.record_event(
                &res.ipc_state.events,
                TurnEventKind::AttentionUpdate {
                    lane: AttentionLane::Now,
                    summary: format!("daily USD budget (${limit:.2}) exceeded; turn skipped"),
                },
            );
            finish_turn_mailbox_state(res);
            return;
        }
    }

    if res.pending_clean_rebase.swap(false, Ordering::AcqRel) {
        res.diff_tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset_epoch();
        let mut b = res.backend.clone();
        if let Err(err) = res.engine.request_clean(&mut b) {
            tracing::warn!(error = %err, "failed flagging clean rebase on TurnEngine");
        }
    }

    res.live_stream.record_event(
        &res.ipc_state.events,
        TurnEventKind::UserMessage {
            text: turn.user_text.clone(),
            source: input_source_tag(&turn.source),
            queue_mode: turn.queue_mode,
        },
    );

    let mirror_path = res.mirror.active_epoch_path();
    let hook_ctx = HookContext::new(&res.continuum_id)
        .with_cwd(&res.workspace_root)
        .with_transcript_path(&mirror_path);

    let pre_turn_context = match res
        .hook_runner
        .run_pre_turn(&hook_ctx, &turn.user_text, prev_pre_turn.as_deref())
        .await
    {
        Ok(out) => {
            if let Some(ctx_str) = &out.additional_context {
                *prev_pre_turn = Some(ctx_str.clone());
            }
            out.additional_context
        }
        Err(err) => {
            res.live_stream.record_event(
                &res.ipc_state.events,
                TurnEventKind::AttentionUpdate {
                    lane: err.attention_lane(),
                    summary: format!("PreTurn hook error: {err}"),
                },
            );
            if matches!(err, HookError::FailClosed { .. }) {
                finish_turn_mailbox_state(res);
                return;
            }
            None
        }
    };

    let (model_alias, decider_hint, epoch_bank0_tools, decision_id) = if res.decider.enabled {
        run_three_tier_decider(res, &model_alias, &turn.user_text).await
    } else {
        let resolved = if model_alias == "auto" {
            res.fallback_alias_now()
        } else {
            model_alias
        };
        (resolved, None, None, None)
    };

    let effective_taint = compute_effective_taint(&res.backend).unwrap_or(TaintLevel::TrustedUser);
    let candidate_files = extract_workspace_file_candidates(&turn.user_text, 3);
    let prehydrated_files = if candidate_files.is_empty() {
        None
    } else {
        res.builtin_suite
            .prehydrate_paths(
                &candidate_files,
                &res.policy_config,
                &Principal::Continuum,
                effective_taint,
                12_288,
            )
            .await
    };

    let drift_notices =
        scan_external_drift_notices(res.builtin_suite.effector().as_ref(), &res.diff_tracker).await;
    // The disk is outside the store: bring the content facts of the files that notes were
    // written from up to date, so that the store's own staleness sees an external change.
    res.builtin_suite.refresh_note_sources().await;
    let mut pre_turn_parts = Vec::new();
    if let Some(drift) = drift_notices {
        pre_turn_parts.push(drift);
    }
    if let Some(hint) = decider_hint {
        pre_turn_parts.push(hint);
    }
    if let Some(hydrated) = prehydrated_files {
        pre_turn_parts.push(hydrated);
    }
    if let Some(hook_ctx_str) = pre_turn_context {
        pre_turn_parts.push(hook_ctx_str);
    }
    let combined_pre_turn = if pre_turn_parts.is_empty() {
        None
    } else {
        Some(pre_turn_parts.join("\n\n"))
    };

    // "Is this one of golem's commands in plain words?": observed and recorded, never acted on.
    if res.apperception.settings().is_command {
        let question = agd_core::apperception::IsCommandQuestion { text: turn.user_text.clone() };
        let answer = crate::apperception::ask(&question, None, Duration::ZERO).await;
        res.apperception.note(&question, &answer, false);
    }

    let turn_id = res.telemetry.next_turn_id();
    res.telemetry.begin_turn();
    if let Some(id) = &decision_id {
        res.apperception.attach_turn(id, turn_id);
    }
    let tool_errors = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let user_steers = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut current_req = TurnRequest::new(model_alias.clone(), turn.user_text)
        .with_source(turn.source)
        .with_now_ms(now_epoch_ms());
    if let Some(ctx_str) = combined_pre_turn {
        current_req = current_req.with_pre_turn_context(ctx_str);
    }
    if let Some(bank0_subset) = epoch_bank0_tools {
        current_req = current_req.with_allowed_bank0_tools(bank0_subset);
    }

    let mut stop_retry_count: usize = 0;
    let mut any_rebased = false;
    let mut final_outcome = TurnOutcome::Completed;
    let mut final_reply_for_post_yield: Option<String> = None;

    loop {
        let expected_seq = res
            .backend
            .list_prefix_rev(&ShardId::Continuum, "stream/", 1)
            .ok()
            .and_then(|v| v.first().and_then(|f| keys::parse_stream(&f.key)))
            .unwrap_or(0)
            .saturating_add(1);

        res.live_stream.record_event(
            &res.ipc_state.events,
            TurnEventKind::TurnStarted {
                exchange_seq: expected_seq,
            },
        );

        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<StreamEvent>();
        let req_with_tx = current_req.clone().with_event_tx(ev_tx);

        let live_for_stream = Arc::clone(&res.live_stream);
        let events_for_stream = Arc::clone(&res.ipc_state.events);
        let redactor_for_stream = res.redactor.clone();
        let status_for_stream = Arc::clone(&res.status);
        let tool_errors_for_stream = Arc::clone(&tool_errors);
        let stream_task = tokio::spawn(async move {
            while let Some(ev) = ev_rx.recv().await {
                match ev {
                    StreamEvent::TextDelta { text } => {
                        live_for_stream.record_event(
                            &events_for_stream,
                            TurnEventKind::TextDelta { text },
                        );
                    }
                    StreamEvent::ReasoningDelta { text } => {
                        live_for_stream.record_event(
                            &events_for_stream,
                            TurnEventKind::ReasoningDelta { text },
                        );
                    }
                    StreamEvent::ToolUseCompleted { call } => {
                        live_for_stream.record_event(
                            &events_for_stream,
                            TurnEventKind::ToolCallStarted {
                                tool_call_id: call.id,
                                tool_name: call.name,
                                args_preview: redacted_preview(
                                    &redactor_for_stream,
                                    &call.arguments.to_string(),
                                ),
                            },
                        );
                    }
                    StreamEvent::ToolFinished {
                        tool_call_id,
                        is_error,
                        content,
                    } => {
                        if is_error {
                            tool_errors_for_stream.fetch_add(1, Ordering::Relaxed);
                        }
                        live_for_stream.record_event(
                            &events_for_stream,
                            TurnEventKind::ToolCallFinished {
                                tool_call_id,
                                is_error,
                                summary: redacted_preview(&redactor_for_stream, &content),
                            },
                        );
                        // Tool results can change the effective taint.
                        status_for_stream.publish();
                    }
                    StreamEvent::CallCompleted { model, usage } => {
                        live_for_stream.record_event(
                            &events_for_stream,
                            TurnEventKind::Usage {
                                model: format_model_id(&model),
                                usage,
                            },
                        );
                    }
                    StreamEvent::Rebased { trigger } => {
                        live_for_stream.record_event(
                            &events_for_stream,
                            TurnEventKind::RebasePerformed { trigger },
                        );
                        status_for_stream.publish();
                    }
                    // `Usage` is a provider's partial/cumulative report; per-call usage
                    // arrives as `CallCompleted`.
                    StreamEvent::ReasoningCompleted { .. }
                    | StreamEvent::Usage { .. }
                    | StreamEvent::Finished { .. } => {}
                }
            }
        });

        let ipc_for_steer = Arc::clone(&res.ipc_state);
        let live_for_steer = Arc::clone(&res.live_stream);
        let status_for_steer = Arc::clone(&res.status);
        let telemetry_for_steer = Arc::clone(&res.telemetry);
        let steers_for_turn = Arc::clone(&user_steers);
        let mut backend_for_turn = res.backend.clone();
        let turn_res = res
            .engine
            .run_turn_with_steer(&mut backend_for_turn, req_with_tx, move || {
                let msg = ipc_for_steer.steering.take_steer()?;
                telemetry_for_steer.note_steer();
                steers_for_turn.fetch_add(1, Ordering::Relaxed);
                live_for_steer.record_event(
                    &ipc_for_steer.events,
                    TurnEventKind::SteerInjected {
                        message: msg.clone(),
                    },
                );
                status_for_steer.publish();
                Some(msg)
            })
            .await;

        let _ = stream_task.await;

        let reports = match turn_res {
            Ok(r) => r,
            Err(err) => {
                res.live_stream.record_event(
                    &res.ipc_state.events,
                    TurnEventKind::AttentionUpdate {
                        lane: AttentionLane::Now,
                        summary: format!("turn error: {err}"),
                    },
                );
                final_outcome = TurnOutcome::InterruptedByCrash;
                break;
            }
        };

        if reports.iter().any(|r| r.rebased.is_some()) {
            any_rebased = true;
        }

        let Some(last_report) = reports.last() else {
            break;
        };
        final_outcome = last_report.outcome.clone();
        res.live_stream
            .ensure_final_text_recorded(&last_report.final_text);

        let has_tool_use = last_report.exchange.steps.last().is_some_and(|step| {
            step.blocks
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolUse(_)))
        });

        if can_fire_stop(has_tool_use, &last_report.outcome) {
            match res
                .hook_runner
                .run_stop(
                    &hook_ctx,
                    has_tool_use,
                    &last_report.outcome,
                    stop_retry_count,
                    Some(&last_report.final_text),
                )
                .await
            {
                Ok(stop_res) => {
                    if let agd_core::schema::HookVerdict::Block {
                        reason,
                        suppress_output,
                    } = stop_res.verdict
                    {
                        stop_retry_count += 1;
                        res.telemetry.note_stop_blocked();
                        if suppress_output {
                            res.live_stream.clear_provisional();
                        }
                        res.live_stream.record_event(
                            &res.ipc_state.events,
                            TurnEventKind::StopBlocked {
                                reason: reason.clone(),
                                retry_count: stop_retry_count,
                            },
                        );

                        // Mark blocked exchange outcome in backend before retrying.
                        let mut blocked_ex = last_report.exchange.clone();
                        blocked_ex.outcome = TurnOutcome::BlockedByStop {
                            reason: reason.clone(),
                        };
                        if let Ok(bytes) = serde_json::to_vec(&blocked_ex) {
                            let mut b = res.backend.clone();
                            let _ = b.put_in_place(
                                &ShardId::Continuum,
                                &keys::stream(blocked_ex.seq),
                                Prop::Json,
                                &bytes,
                            );
                        }

                        current_req = TurnRequest::new(
                            model_alias.clone(),
                            format!("Address stop hook feedback: {reason}"),
                        )
                        .with_source(InputSource::HookRetry)
                        .with_now_ms(now_epoch_ms());
                        continue;
                    }
                }
                Err(err) => {
                    res.live_stream.record_event(
                        &res.ipc_state.events,
                        TurnEventKind::AttentionUpdate {
                            lane: err.attention_lane(),
                            summary: format!("Stop hook error: {err}"),
                        },
                    );
                }
            }
        }

        final_reply_for_post_yield = Some(last_report.final_text.clone());
        break;
    }

    if matches!(final_outcome, TurnOutcome::Completed)
        && let Err(err) = res
            .hook_runner
            .run_post_yield(&hook_ctx, final_reply_for_post_yield.as_deref())
            .await
    {
        res.live_stream.record_event(
            &res.ipc_state.events,
            TurnEventKind::AttentionUpdate {
                lane: err.attention_lane(),
                summary: format!("PostYield hook error: {err}"),
            },
        );
    }

    if any_rebased && let Err(err) = res.mirror.rotate_epoch() {
        tracing::warn!(error = %err, "failed rotating JSONL mirror epoch after rebase");
    }

    match load_sorted_stream_exchanges(&res.backend) {
        Ok(exchanges) => {
            if let Err(err) = res.mirror.recover_and_sync(&exchanges, &res.continuum_id) {
                tracing::warn!(error = %err, "failed syncing JSONL exchange mirror");
            }
        }
        Err(err) => {
            tracing::warn!(error = %err, "failed loading stream exchanges for mirror sync");
        }
    }

    let mut burst = res.store.burst();
    res.telemetry.end_turn(&final_outcome);
    if let Some(id) = &decision_id {
        res.apperception.finish_turn(
            id,
            res.apperception.outcome_of(
                &final_outcome,
                tool_errors.load(Ordering::Relaxed),
                u64::try_from(stop_retry_count).unwrap_or(u64::MAX),
                user_steers.load(Ordering::Relaxed),
            ),
        );
    }
    if res.store.homed() {
        // Turn end in a homed store: the telemetry of the turn is written, then everything is
        // saved to the home, and only then is the turn said to be finished.
        res.telemetry.flush();
        let store = Arc::clone(&res.store);
        let _ = tokio::task::spawn_blocking(move || store.settle()).await;
    }
    burst.end();
    res.live_stream.record_event(
        &res.ipc_state.events,
        TurnEventKind::TurnFinished {
            outcome: final_outcome,
        },
    );
    if !res.store.homed() {
        res.telemetry.flush_in_background();
    }

    finish_turn_mailbox_state(res);
}

fn finish_turn_mailbox_state(res: &TurnLoopResources) {
    let has_more_queued = {
        let mut mb = res.mailbox.lock().unwrap_or_else(|e| e.into_inner());
        mb.turn_active = false;
        !mb.prompts.is_empty()
            || res.ipc_state.steering.has_steer()
            || res.ipc_state.steering.follow_up_len() > 0
    };
    if !has_more_queued {
        res.ipc_state.set_continuum_idle(!res.store.unsettled());
    }
    // End of turn: usage totals, cost, idle flag and queue counts.
    res.status.publish();
}

/// Redact `text` with the daemon's secret redactor, then cap it at 200 characters.
/// Redaction runs on the whole text first so a secret cannot survive by being cut in half.
fn redacted_preview(redactor: &SecretRedactor, text: &str) -> Option<String> {
    const MAX_CHARS: usize = 200;
    let redacted = redactor.redact(text).text;
    if redacted.is_empty() {
        return None;
    }
    if redacted.chars().count() <= MAX_CHARS {
        return Some(redacted);
    }
    let mut out: String = redacted.chars().take(MAX_CHARS - 1).collect();
    out.push('\u{2026}');
    Some(out)
}

/// Live `agathodaemond` Continuum daemon host factory.
#[derive(Debug, Default)]
pub struct DaemonHost;

impl DaemonHost {
    /// Start `agathodaemond` end-to-end: lock acquisition, durable backend, hooks/mirror,
    /// tools/MCP/desktop registration, Continuum event loop, and `0600` Unix IPC server.
    pub async fn start(cfg: DaemonHostConfig) -> Result<RunningDaemon> {
        let _ = crate::sandbox::enable_child_subreaper();

        // 1. Single-daemon exclusive flock.
        let lock = DaemonLock::acquire(&cfg.lock_path, &cfg.socket_path)?;

        // 2. Config first: it says where the store lives (`[store]`).
        let raw_config_toml = match (&cfg.agd_config, cfg.config_path.as_deref()) {
            (None, Some(p)) => std::fs::read_to_string(p).ok(),
            _ => None,
        };
        let agd_config = match cfg.agd_config {
            Some(c) => c,
            None => AgdConfig::load_from_path_or_default(cfg.config_path.as_deref())?,
        };

        // The durable backend: a local directory store (default) or a homed store over a bucket,
        // behind the same `AexBackend`; then crash receipt reconciliation.
        let opened = crate::store_home::open_backend(
            &cfg.store_dir,
            &agd_config,
            cfg.store_home.clone(),
            cfg.vault_key
                .as_ref()
                .is_some_and(|k| !k.expose().trim().is_empty()),
        )
        .map_err(|e| match e {
            crate::store_home::StoreOpenError::Config(c) => DaemonError::Config(c),
            crate::store_home::StoreOpenError::Store(c) => DaemonError::Core(c),
            other => DaemonError::Config(ConfigError::Invalid(other.to_string())),
        })?;
        let store_homed = opened.homed;
        let store_secrets = opened.secrets;
        let store_control = opened.backend.control();
        let mut backend = SharedBackend::new(opened.backend);
        let reconciled_receipts_on_boot = reconcile_planned_receipts_on_boot(&mut backend)?;

        // 3. Policy, hooks, redactor, router.
        // In a homed store the small state files (vault, chosen model, prices, MCP pins, eval
        // summary) are carried by the store, not by this machine's disk: laid down now, before
        // anything reads them, and written back when they change.
        let state_sync = if store_homed {
            let vault_path = cfg
                .vault_path
                .clone()
                .unwrap_or_else(|| cfg.store_dir.join(VAULT_FILE));
            let sync = StateSync::new(backend.clone(), state_files(&cfg.store_dir, &vault_path));
            sync.pull()?;
            Some(sync)
        } else {
            None
        };
        // One shared Host (probed once) behind the runner used by m5/orchestration and the
        // effector used by the built-in tools.
        //
        // In client-effector mode no local host is ever built: tools run on the attached client
        // through the remote effector, and features that are not routed yet get a runner that
        // refuses everything.
        let client_mode = agd_config.effector == EffectorMode::Client;
        // The approval broker exists before the effector: a local effector asks through it.
        let approval_broker = Arc::new(ApprovalBroker::new(cfg.approval_timeout));
        let (effector, sandbox_runner, remote_effector, guarded): (
            Arc<dyn Effector>,
            Arc<SandboxedRunner>,
            Option<Arc<RemoteEffector>>,
            Option<Arc<GuardedEffector>>,
        ) = if client_mode {
            let remote = Arc::new(RemoteEffector::new());
            (
                Arc::clone(&remote) as Arc<dyn Effector>,
                Arc::new(SandboxedRunner::unrouted()),
                Some(remote),
                None,
            )
        } else {
            let host = Arc::new(match &cfg.host_factory {
                Some(factory) => factory(&cfg.workspace_root),
                None => agd_effector::Host::probe(&cfg.workspace_root),
            });
            // The same engine and files as golem: a broken permissions.toml or secrets.toml
            // stops the start (there is no looser fallback).
            let guarded = Arc::new(
                GuardedEffector::open(
                    Arc::clone(&host),
                    cfg.permission_dirs.clone(),
                    Arc::clone(&approval_broker),
                )
                .map_err(|e| DaemonError::Permissions(e.to_string()))?,
            );
            (
                Arc::clone(&guarded) as Arc<dyn Effector>,
                // Worktree subagents and `preview_edit` run on this runner, which is not
                // routed through the engine yet (see docs/specs/EFFECTOR.md, section 8).
                Arc::new(SandboxedRunner::from_host(host)),
                None,
                Some(guarded),
            )
        };
        let bwrap_available = sandbox_runner.capabilities.bwrap_available;
        let explicit_policy = cfg.policy_config.is_some();
        let mut policy_config =
            load_policy_or_default(cfg.policy_config, cfg.policy_path.as_deref(), bwrap_available)?;
        if !explicit_policy {
            // Shell commands are the permission engine's to decide (golem's `permissions.toml`,
            // wherever the hands are): a policy file with only a catch-all "ask" would otherwise
            // ask about every command a second time. A rule that names `host_shell` wins.
            policy_config.delegate_host_shell();
        }
        let mut hooks_config = match cfg.hooks_config {
            Some(h) => h,
            None => match &cfg.hooks_path {
                Some(p) => HooksConfig::load_or_default(p)?,
                None => HooksConfig::default(),
            },
        };
        let mcp_config = load_mcp_config_or_default(cfg.mcp_path.as_deref());
        if client_mode {
            // Hooks run commands on the daemon's machine and are not routed through the effector.
            for line in hosted_profile_warnings(&mcp_config, &hooks_config) {
                eprintln!("agd: warning: {line}");
            }
            hooks_config = HooksConfig::default();
        }
        // The provider-key vault: `vault.json` beside the store (`aex/`, `mirror/`,
        // `mcp_pins.json`), opened (and so checked) before anything is served.
        let (vault, vault_unavailable, vault_keys) = open_vault(&cfg.store_dir, cfg.vault_path.as_deref(), cfg.vault_key.as_ref(), client_mode)?;
        // Provider keys marked in golem's secrets file (local daemon only: that file is on this
        // machine). Below the vault, above config.toml and the environment.
        let file_keys: VaultKeys = guarded
            .as_ref()
            .map(|g| {
                g.provider_keys(&agd_proto::PROVIDER_IDS)
                    .into_iter()
                    .map(|(id, key)| (id, agd_proto::Secret::new(key)))
                    .collect()
            })
            .unwrap_or_default();
        let mut router_keys = vault_keys.clone();
        for (id, key) in &file_keys {
            router_keys.entry(id.clone()).or_insert_with(|| key.clone());
        }
        let redactor = agd_config.build_secret_redactor();
        for secret in &store_secrets {
            // The object-store credentials never reach a log, an event or a record.
            redactor.add_secret(secret);
        }
        if let Some(g) = &guarded {
            // Every stored secret value, so that no path that was not scrubbed by the engine
            // can carry one into the history, events or logs either.
            for value in g.secret_values() {
                redactor.add_secret(&value);
            }
        }
        for secret in router_keys.values() {
            redactor.add_secret(secret.expose());
        }
        if let Some(key) = &cfg.vault_key {
            // The vault key is a secret too (it sits in this process's environment).
            redactor.add_secret(key.expose().trim());
        }
        let router = if let Some(r) = cfg.router_override.clone() {
            for (provider, secret) in &router_keys {
                if let Some((profile, aliases)) =
                    agd_config.provider_endpoint(provider, secret.expose().to_string())
                {
                    r.replace_provider(profile, aliases);
                }
            }
            r
        } else if let Some(transport) = cfg.transport_override.clone() {
            Arc::new(agd_config.build_model_router_with_vault(transport, &router_keys))
        } else {
            Arc::new(agd_config.build_live_model_router_with_vault(&router_keys))
        };
        // Costs use the provider's list prices: the built-in Synthetic table until the last
        // known or live ones (`pricing.json`, the catalogue) replace it.
        router
            .ledger()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .use_builtin_list_prices(true);
        // Telemetry: numbers only, in the daemon-owned History of the tenant's own store.
        let telemetry_store: Arc<dyn TelemetryStore> = match &cfg.telemetry_store {
            Some(s) => Arc::clone(s),
            None => Arc::new(backend.clone()),
        };
        let telemetry = Telemetry::open(
            telemetry_store,
            cfg.telemetry_clock.clone().unwrap_or_else(|| Arc::new(SystemClock)),
            Arc::clone(router.ledger()),
            TelemetryConfig {
                raw_retention_days: agd_config.telemetry.raw_retention_days,
                budget_tokens: agd_config.budget_tokens,
                verified_path: Some(cfg.store_dir.join("eval").join("latest.json")),
                ..TelemetryConfig::default()
            },
        );
        // The decision record: the user's words, so its own History, never telemetry.
        let apperception = Apperception::new(
            match &cfg.record_store {
                Some(s) => Arc::clone(s),
                None => Arc::new(crate::apperception::AexRecordStore(backend.clone())),
            },
            cfg.telemetry_clock.clone().unwrap_or_else(|| Arc::new(SystemClock)),
            agd_config.apperception.clone(),
            redactor.clone(),
            Some(Arc::clone(&telemetry)),
        );
        // Lifetime totals: the ledger starts from what earlier runs recorded.
        telemetry.seed_ledger();
        router.set_observer(Arc::new(crate::telemetry::WeakCallObserver(Arc::downgrade(
            &telemetry,
        ))));
        let providers = Arc::new(
            ProviderManager::new(
                agd_config.clone(),
                Arc::clone(&router),
                redactor.clone(),
                vault,
                vault_unavailable,
                vault_keys.clone(),
            )
            .with_secrets_file_keys(file_keys.clone())
            .with_prices_path(crate::prices::prices_path(
                &cfg.vault_path.clone().unwrap_or_else(|| cfg.store_dir.join(VAULT_FILE)),
            )),
        );
        // List prices of every provider with a key, in the background: never blocks start or a
        // turn, refreshed with the catalogue cache and when a key is set.
        if cfg
            .price_refresh
            .unwrap_or(cfg.router_override.is_none() && cfg.transport_override.is_none())
        {
            providers.spawn_price_refresh();
        }

        let mut initial_model_alias = resolve_initial_model_alias(&router, &agd_config.default_model);
        for line in startup_warnings(
            &agd_config,
            &router_keys,
            &router,
            &initial_model_alias,
            raw_config_toml.as_deref(),
        ) {
            eprintln!("agd: warning: {line}");
        }
        // The model the user last chose, when it still resolves (a key may have gone away).
        let model_state_path = crate::model_state::model_state_path(
            &cfg.vault_path.clone().unwrap_or_else(|| cfg.store_dir.join(VAULT_FILE)),
        );
        if let Some(saved) = crate::model_state::load_model(&model_state_path) {
            match providers.resolve_model(&saved) {
                Ok(spec) => initial_model_alias = spec,
                Err(_) => eprintln!(
                    "agd: warning: the saved model \"{}\" is no longer available; using \"{initial_model_alias}\"",
                    saved.chars().filter(|c| !c.is_control()).take(100).collect::<String>()
                ),
            }
        }

        // 4. JsonlExchangeMirror, IntentionScheduler, IPC state & wakeup channels.
        let mut mirror = JsonlExchangeMirror::open(cfg.store_dir.join("mirror"))?;
        let existing_exchanges = load_sorted_stream_exchanges(&backend)?;
        let mirror_path = mirror.recover_and_sync(&existing_exchanges, &cfg.continuum_id)?;
        let initial_lines = exchanges_to_display_lines(&existing_exchanges);
        let initial_items = exchanges_to_transcript_items(&existing_exchanges, &redactor);

        let mut scheduler_inner = IntentionScheduler::new();
        scheduler_inner.load_from_backend(&backend)?;
        let scheduler = Arc::new(Mutex::new(scheduler_inner));

        let ipc_state = Arc::new(ContinuumIpcState::new(cfg.event_ring_capacity.max(16)));
        if let Some(remote) = &remote_effector {
            ipc_state.enable_remote_effector(Arc::clone(remote));
        }
        let mut capabilities = feature_capabilities(client_mode);
        capabilities.push(agd_proto::CAPABILITY_PROVIDERS.to_string());
        capabilities.push(agd_proto::CAPABILITY_MODELS.to_string());
        capabilities.push(agd_proto::CAPABILITY_TRANSCRIPT_V1.to_string());
        capabilities.push(agd_proto::CAPABILITY_CONTEXT.to_string());
        capabilities.push(agd_proto::CAPABILITY_AGATHO_V1.to_string());
        if client_mode {
            capabilities.push(agd_proto::CAPABILITY_SECRET_INDEX.to_string());
        }
        ipc_state.set_feature_capabilities(capabilities);
        // No dedicated Continuum id exists yet: use the hex of the Continuum History id.
        ipc_state.set_continuum_id(
            agd_aex::shard_history_id(&ShardId::Continuum)
                .0
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
        );
        let live_stream = Arc::new(LiveStreamTracker::new(
            DEFAULT_MAX_COMMITTED_LINES,
            initial_lines,
            initial_items,
            redactor.clone(),
        ));
        let wakeup_notify = Arc::new(Notify::new());
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let store = Arc::new(StoreWatch {
            backend: backend.clone(),
            control: store_control,
            homed: store_homed,
            state: state_sync,
            live: Arc::clone(&live_stream),
            ipc_state: Arc::clone(&ipc_state),
            shutdown_tx: shutdown_tx.clone(),
            wakeup: Arc::clone(&wakeup_notify),
            fenced: AtomicBool::new(false),
            retry_ms: u64::try_from(cfg.store_retry.as_millis()).unwrap_or(u64::MAX).max(1),
            unsettled: Mutex::new(None),
        });
        let shared_diff_tracker = Arc::new(Mutex::new(TurnDiffTracker::new()));

        // 5. Approval broker, built-in tools, orchestration tools, desktop & MCP servers.
        let mut pin_registry = load_pin_registry(&cfg.store_dir);
        let mut registry = ToolRegistry::new();

        let mut builtin_suite =
            BuiltInToolSuite::with_effector_at(&cfg.workspace_root, backend.clone(), effector)
                .with_diff_tracker(Arc::clone(&shared_diff_tracker));
        if client_mode {
            builtin_suite = builtin_suite.with_policy_root_from_host();
        }
        // A folder opened because a tool call referred to a path the user typed: one line in
        // the transcript for the user (a notice item, never a message the mind sees).
        {
            let live = Arc::clone(&live_stream);
            let events = Arc::clone(&ipc_state.events);
            builtin_suite = builtin_suite.with_notice_sink(Arc::new(move |text: &str| {
                live.record_event(
                    &events,
                    TurnEventKind::AttentionUpdate {
                        lane: AttentionLane::Ambient,
                        summary: text.to_string(),
                    },
                );
            }));
        }
        let notes_suite = builtin_suite.clone();
        let note_user_text: Arc<dyn Fn(&str) + Send + Sync> =
            Arc::new(move |text| notes_suite.note_user_text(text));
        let folder_index = crate::folder_index::FolderIndexSource::new(Arc::clone(
            builtin_suite.effector(),
        ));
        builtin_suite.register_into(&mut registry);

        // Client mode: `preview_edit` (daemon-side worktree) is not registered; `shard_recall`
        // is backend-only and stays.
        let m5_suite = M5ToolSuite::new_with_runner(
            &cfg.workspace_root,
            backend.clone(),
            Arc::clone(&sandbox_runner),
        );
        m5_suite.register_banked_into(&mut registry);

        let live_for_escalation = Arc::clone(&live_stream);
        let events_for_escalation = Arc::clone(&ipc_state.events);
        let escalation_sink = Arc::new(move |wt_path: String, conflict_files: Vec<String>| {
            live_for_escalation.record_event(
                &events_for_escalation,
                TurnEventKind::AttentionUpdate {
                    lane: AttentionLane::Now,
                    summary: format!(
                        "3-way worktree merge conflict in {wt_path}: {}",
                        conflict_files.join(", ")
                    ),
                },
            );
        });

        let mut orch_suite = OrchestrationToolSuite::new_with_runner(
            &cfg.workspace_root,
            backend.clone(),
            Arc::clone(&scheduler),
            Arc::clone(&router),
            initial_model_alias.clone(),
            Arc::clone(&sandbox_runner),
        )
        .with_wakeup_notify(Arc::clone(&wakeup_notify))
        .with_builtin_tools(Arc::new(builtin_suite.clone()))
        .with_policy(policy_config.clone())
        .with_redactor(redactor.clone())
        .with_approval_handler(Arc::clone(&approval_broker) as Arc<dyn ApprovalHandler>)
        .with_escalation_sink(escalation_sink)
        .with_engine_config(TurnEngineConfig {
            // Subagent loops report their calls and tool calls to telemetry (role `subagent`).
            subagent_observer: crate::engine::ObserverSlot(Some(
                Arc::clone(&telemetry) as Arc<dyn crate::telemetry::events::TurnObserver>
            )),
            ..TurnEngineConfig::default()
        });
        if let Some(transport) = &cfg.transport_override {
            orch_suite = orch_suite.with_transport(Arc::clone(transport));
        }
        orch_suite.register_banked_into(&mut registry);

        if !client_mode {
            let desktop = Arc::new(DesktopController::with_defaults(
                policy_config.desktop_allowlist.clone(),
                None,
            ));
            registry.register_deferred_tool(desktop.deferred_tool_spec());
        }

        let mut mcp_clients = Vec::new();
        for (server_id, server_cfg) in mcp_config.enabled_servers() {
            if client_mode && !server_cfg.is_http() {
                continue;
            }
            match McpClient::connect(server_id, server_cfg).await {
                Ok(client) => {
                    match discover_and_verify_any(server_id, &client, &mut pin_registry, true).await
                    {
                        Ok(specs) => {
                            for spec in specs {
                                registry.register_deferred_tool(spec);
                            }
                            mcp_clients.push(client);
                        }
                        Err(err) => {
                            tracing::warn!(server = server_id, error = %err, "optional MCP server discovery failed; continuing");
                            let _ = client.shutdown().await;
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(server = server_id, error = %err, "optional MCP server failed to connect; continuing");
                }
            }
        }
        save_pin_registry(&cfg.store_dir, &pin_registry);
        if let Err(why) = store.settle() {
            eprintln!("agd: warning: the store could not be saved to its home at start: {why}");
        }
        registry = registry.with_pin_registry(pin_registry);
        registry.pin_server_deferred_tools("builtin");
        if client_mode {
            registry = registry.with_hosted_profile();
        }

        let stream_redactor = redactor.clone();
        // The mind learns which secrets exist (names and descriptions) from the permission
        // engine's file (local) or from what golem sent (client effector).
        let sent_index = crate::secret_index::SentIndex::default();
        let index_source = match &guarded {
            Some(g) => crate::secret_index::SecretIndexSource::Local(Arc::clone(g)),
            None => crate::secret_index::SecretIndexSource::Sent(sent_index.clone()),
        };
        let mut engine = TurnEngine::new(
            Arc::clone(&router),
            registry,
            policy_config.clone(),
            redactor,
            ElisionConfig::default(),
        )
        .with_approval_handler(Arc::clone(&approval_broker) as Arc<dyn ApprovalHandler>)
        .with_observer(Arc::clone(&telemetry) as Arc<dyn crate::telemetry::events::TurnObserver>)
        .with_secret_index(index_source)
        .with_folder_index(folder_index)
        .with_config(TurnEngineConfig {
            budget_tokens: agd_config.budget_tokens,
            max_steps_per_turn: cfg
                .max_steps_per_turn
                .unwrap_or(TurnEngineConfig::default().max_steps_per_turn),
            ..TurnEngineConfig::default()
        });
        // A rebase or an overflow shrink (the engine's tracker) tells the tools (the shared
        // tracker) that earlier results may be out of the model's context.
        engine
            .diff_tracker
            .share_epoch_signal_with(&shared_diff_tracker.lock().unwrap_or_else(|e| e.into_inner()));

        // 6. Run HookRunner::run_wake.
        let hook_runner = HookRunner::new(hooks_config);
        let wake_ctx = HookContext::new(&cfg.continuum_id)
            .with_cwd(&cfg.workspace_root)
            .with_transcript_path(&mirror_path);
        let wake_out = hook_runner.run_wake(&wake_ctx).await?;
        for (name, text) in &wake_out.core_sections {
            backend.put_in_place(
                &ShardId::Continuum,
                &keys::core(name),
                Prop::Text,
                text.as_bytes(),
            )?;
        }
        if wake_out.trigger_rebase || !wake_out.core_sections.is_empty() {
            engine.request_wake(&mut backend)?;
        }

        // 7. Spawn Continuum Event & Zero-Cost Rest Loop.
        let mailbox = Arc::new(Mutex::new(TurnMailbox::default()));
        let active_model = Arc::new(RwLock::new(initial_model_alias.clone()));
        let fallback_model_alias = Arc::new(RwLock::new(initial_model_alias.clone()));
        let pending_model: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let active_workers = Arc::new(AtomicUsize::new(0));
        let pending_clean_rebase = Arc::new(AtomicBool::new(false));

        let status = Arc::new(StatusPublisher {
            ipc_state: Arc::clone(&ipc_state),
            backend: backend.clone(),
            router: Arc::clone(&router),
            scheduler: Arc::clone(&scheduler),
            approval_broker: Arc::clone(&approval_broker),
            live_stream: Arc::clone(&live_stream),
            active_model: Arc::clone(&active_model),
            active_workers: Arc::clone(&active_workers),
            redactor: stream_redactor.clone(),
            last: Mutex::new(None),
        });
        {
            let live = Arc::clone(&live_stream);
            let events = Arc::clone(&ipc_state.events);
            // Weak: the broker owns the observer and the publisher owns the broker, and the
            // publisher holds the store open; a strong cycle would leak the store lock.
            let status = Arc::downgrade(&status);
            let telemetry_for_approvals = Arc::downgrade(&telemetry);
            approval_broker.set_observer(Arc::new(move |notice| {
                let Some(status) = status.upgrade() else {
                    return;
                };
                if let Some(t) = telemetry_for_approvals.upgrade() {
                    match &notice {
                        ApprovalNotice::Requested(_) => t.note_approval_asked(),
                        ApprovalNotice::Resolved { approved: false, .. } => {
                            t.note_approval_denied()
                        }
                        ApprovalNotice::Resolved { .. } => {}
                    }
                }
                match notice {
                    ApprovalNotice::Requested(mut approval) => {
                        status.redact_approval(&mut approval);
                        live.record_event(
                            &events,
                            TurnEventKind::ApprovalRequested { approval },
                        )
                    }
                    ApprovalNotice::Resolved { id, approved } => live.record_event(
                        &events,
                        TurnEventKind::ApprovalResolved { id, approved },
                    ),
                };
                status.publish();
            }));
        }

        let loop_res = TurnLoopResources {
            hosted: client_mode,
            engine,
            backend: backend.clone(),
            builtin_suite,
            policy_config,
            diff_tracker: shared_diff_tracker,
            ipc_state: Arc::clone(&ipc_state),
            scheduler: Arc::clone(&scheduler),
            approval_broker: Arc::clone(&approval_broker),
            mailbox: Arc::clone(&mailbox),
            live_stream: Arc::clone(&live_stream),
            active_model: Arc::clone(&active_model),
            active_workers: Arc::clone(&active_workers),
            status: Arc::clone(&status),
            redactor: stream_redactor,
            pending_clean_rebase: Arc::clone(&pending_clean_rebase),
            decider: agd_config.decider.clone(),
            fallback_model_alias: Arc::clone(&fallback_model_alias),
            pending_model: Arc::clone(&pending_model),
            daily_budget_usd: agd_config.daily_budget_usd,
            idle_grace_ms: agd_config.idle_sleep_grace_ms,
            hook_runner: hook_runner.clone(),
            mirror,
            continuum_id: cfg.continuum_id.clone(),
            workspace_root: cfg.workspace_root.clone(),
            wakeup_notify: Arc::clone(&wakeup_notify),
            shutdown_rx: shutdown_rx.clone(),
            telemetry: Arc::clone(&telemetry),
            apperception: Arc::clone(&apperception),
            store: Arc::clone(&store),
        };
        let loop_handle = tokio::spawn(run_continuum_loop(loop_res));
        if store_homed {
            // The library has no timer thread: a `Batch { millis }` commit by age is driven here.
            let store = Arc::clone(&store);
            let mut stop = shutdown_rx.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        () = tokio::time::sleep(STORE_COMMIT_TICK) => {}
                        _ = stop.changed() => break,
                    }
                    if store.is_fenced() {
                        break;
                    }
                    if store.control.next_commit_due().is_none_or(|t| t > std::time::Instant::now()) {
                        continue;
                    }
                    let control = store.control.clone();
                    let done = tokio::task::spawn_blocking(move || control.commit_due()).await;
                    match done {
                        Ok(Ok(_)) => {}
                        Ok(Err(e)) => {
                            let _ = store.note_error(&e);
                        }
                        Err(_) => {}
                    }
                }
            });
        }

        // Provider keys marked in the secrets file follow the file: picked up when golem changes
        // it (local daemon only). Errors from a file that became invalid go to the log once.
        if let Some(g) = guarded.clone() {
            let weak_providers = Arc::downgrade(&providers);
            let mut stop = shutdown_rx.clone();
            tokio::spawn(async move {
                let mut last: Vec<(String, String)> = Vec::new();
                loop {
                    tokio::select! {
                        () = tokio::time::sleep(SECRETS_FILE_POLL) => {}
                        _ = stop.changed() => break,
                    }
                    let Some(providers) = weak_providers.upgrade() else { break };
                    let g = Arc::clone(&g);
                    let polled = tokio::task::spawn_blocking(move || {
                        let keys = g.provider_keys(&agd_proto::PROVIDER_IDS);
                        (keys, g.take_notices())
                    })
                    .await;
                    let Ok((keys, notices)) = polled else { continue };
                    for note in notices {
                        eprintln!("agd: warning: {note}");
                    }
                    if keys != last {
                        providers.sync_secrets_file(
                            keys.iter()
                                .map(|(id, key)| (id.clone(), agd_proto::Secret::new(key.clone())))
                                .collect(),
                        );
                        last = keys;
                    }
                }
            });
        }

        // 9. Bind UnixIpcServer with lock-free InferHandler + DaemonControlHandler.
        let infer_handler = Arc::new(RouterInferHandler {
            router: Arc::clone(&router),
            fallback_alias: initial_model_alias,
        });
        let control_handler = Arc::new(DaemonControlHandler {
            ipc_state: Arc::clone(&ipc_state),
            backend: backend.clone(),
            router: Arc::clone(&router),
            scheduler: Arc::clone(&scheduler),
            approval_broker: Arc::clone(&approval_broker),
            mailbox: Arc::clone(&mailbox),
            live_stream: Arc::clone(&live_stream),
            status,
            pending_clean_rebase,
            wakeup_notify: Arc::clone(&wakeup_notify),
            shutdown_tx: shutdown_tx.clone(),
            providers,
            active_model: Arc::clone(&active_model),
            fallback_alias: fallback_model_alias,
            pending_model,
            model_state_path,
            default_model: agd_config.default_model.clone(),
            hosted: client_mode,
            secret_index: client_mode.then(|| sent_index.clone()),
            remote_effector,
            note_user_text,
            telemetry: Arc::clone(&telemetry),
            apperception: Arc::clone(&apperception),
            store: Arc::clone(&store),
        });

        let ipc_server = UnixIpcServer::bind_with_control(
            IpcServerConfig::new(&cfg.socket_path),
            ipc_state,
            infer_handler,
            control_handler,
        )
        .await?;

        Ok(RunningDaemon {
            socket_path: cfg.socket_path,
            lock: Some(lock),
            ipc_server: Some(ipc_server),
            loop_handle: Some(loop_handle),
            shutdown_tx,
            shutdown_rx,
            wakeup_notify,
            approval_broker,
            backend,
            hook_runner,
            continuum_id: cfg.continuum_id,
            workspace_root: cfg.workspace_root,
            mirror_path,
            mcp_clients,
            reconciled_receipts_on_boot,
            telemetry,
            store,
        })
    }
}

fn reconcile_planned_receipts_on_boot<B: ContinuumBackend>(backend: &mut B) -> Result<usize> {
    let facts = backend.list_prefix(&ShardId::Continuum, "receipts/", usize::MAX)?;
    let mut reconciled = 0usize;
    for fact in facts {
        if fact.prop != Prop::Json {
            continue;
        }
        let Ok(mut receipt) = serde_json::from_slice::<ActionReceipt>(&fact.value) else {
            continue;
        };
        if let ReceiptStatus::Planned { pgid, .. } = receipt.status {
            receipt.status = ReceiptStatus::Indeterminate {
                reason: format!("daemon restarted while action was in flight (pgid={pgid:?})"),
            };
            let encoded = serde_json::to_vec(&receipt).map_err(CoreError::from)?;
            backend.put_in_place(&ShardId::Continuum, &fact.key, Prop::Json, &encoded)?;
            reconciled += 1;
        }
    }
    Ok(reconciled)
}

async fn compute_live_file_fingerprint(
    effector: &dyn Effector,
    path: &Path,
) -> Option<FileFingerprint> {
    let path = path.to_string_lossy();
    let stat = effector.fs_stat(&path).await.ok()?;
    if !stat.is_file() {
        return None;
    }
    let file = effector.fs_read(&path).await.ok()?;
    Some(FileFingerprint::from_bytes(
        &file.bytes,
        mtime_to_u64(file.mtime_ns),
    ))
}

async fn scan_external_drift_notices(
    effector: &dyn Effector,
    diff_tracker: &Arc<Mutex<TurnDiffTracker>>,
) -> Option<String> {
    let workspace_root = PathBuf::from(effector.host()?.workspace_root);
    let paths = {
        let guard = diff_tracker.lock().unwrap_or_else(|e| e.into_inner());
        guard.tracked_paths()
    };
    if paths.is_empty() {
        return None;
    }
    let mut notices = Vec::new();
    for rel in paths {
        let candidate = Path::new(&rel);
        let resolved = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            workspace_root.join(candidate)
        };
        let live_fp = compute_live_file_fingerprint(effector, &resolved).await;
        let drift = {
            let mut guard = diff_tracker.lock().unwrap_or_else(|e| e.into_inner());
            guard.check_external_drift(&rel, live_fp)
        };
        match drift {
            DriftKind::Unchanged => {}
            DriftKind::ModifiedExternally { .. } => {
                notices.push(format!(
                    "[external_drift] '{rel}' was modified externally outside the harness; re-read with fs_read before editing."
                ));
            }
            DriftKind::DeletedExternally => {
                notices.push(format!(
                    "[external_drift] '{rel}' was deleted externally outside the harness."
                ));
            }
            DriftKind::CreatedExternally => {
                notices.push(format!(
                    "[external_drift] '{rel}' was created externally outside the harness."
                ));
            }
        }
    }
    if notices.is_empty() {
        None
    } else {
        Some(notices.join("\n"))
    }
}

/// Handle to a running `agathodaemond` Continuum daemon instance.
pub struct RunningDaemon {
    socket_path: PathBuf,
    lock: Option<DaemonLock>,
    ipc_server: Option<UnixIpcServer>,
    loop_handle: Option<JoinHandle<()>>,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
    wakeup_notify: Arc<Notify>,
    approval_broker: Arc<ApprovalBroker>,
    backend: SharedBackend<AexBackend>,
    hook_runner: HookRunner,
    continuum_id: String,
    workspace_root: PathBuf,
    mirror_path: PathBuf,
    mcp_clients: Vec<McpClient>,
    reconciled_receipts_on_boot: usize,
    telemetry: Arc<Telemetry>,
    store: Arc<StoreWatch>,
}

impl RunningDaemon {
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Whether another instance took this one's home: the daemon is stopping, wrote nothing
    /// more, and the process should exit with [`EXIT_FENCED`].
    pub fn fenced(&self) -> bool {
        self.store.check_fenced()
    }

    /// The exit status for a fenced daemon.
    pub const EXIT_FENCED: u8 = EXIT_FENCED;

    /// Number of orphaned `Planned` receipts reconciled into `Indeterminate` on daemon boot.
    pub fn reconciled_receipts_on_boot(&self) -> usize {
        self.reconciled_receipts_on_boot
    }

    /// Wait until IPC `Shutdown` (or an internal shutdown trigger) is signalled.
    pub async fn wait_for_ipc_shutdown(&self) {
        let mut rx = self.shutdown_rx.clone();
        loop {
            if *rx.borrow() {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }

    /// Await IPC `Shutdown` and then perform graceful teardown.
    pub async fn wait_for_shutdown(self) -> Result<()> {
        self.wait_for_ipc_shutdown().await;
        self.shutdown().await
    }

    /// Gracefully cancel pending approvals, stop the background Continuum loop, run
    /// `SessionEnd` hooks, shut down MCP clients & IPC server, flush storage, and release `DaemonLock`.
    pub async fn shutdown(mut self) -> Result<()> {
        let _ = self.shutdown_tx.send(true);
        self.wakeup_notify.notify_waiters();
        self.approval_broker.cancel_all();

        if let Some(handle) = self.loop_handle.take() {
            let _ = handle.await;
        }

        let end_ctx = HookContext::new(&self.continuum_id)
            .with_cwd(&self.workspace_root)
            .with_transcript_path(&self.mirror_path);
        if let Err(err) = self.hook_runner.run_session_end(&end_ctx).await {
            tracing::warn!(error = %err, "SessionEnd hook failed during shutdown");
        }

        for client in self.mcp_clients.drain(..) {
            let _ = client.shutdown().await;
        }

        if let Some(server) = self.ipc_server.take() {
            server.shutdown().await;
        }

        if self.store.homed() {
            if !self.store.check_fenced() {
                self.telemetry.flush();
                if let Err(why) = self.store.settle() {
                    if !self.store.is_fenced() {
                        // Visible to the caller (exit status, stderr): not everything was saved.
                        return Err(CoreError::Backend(format!(
                            "the store could not be saved to its home at shutdown: {why}"
                        ))
                        .into());
                    }
                }
            }
        } else {
            self.telemetry.flush();
            let guard = self
                .backend
                .inner()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.flush()?;
        }

        drop(self.lock.take());
        Ok(())
    }
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        self.wakeup_notify.notify_waiters();
        self.approval_broker.cancel_all();
        if let Some(handle) = self.loop_handle.take() {
            handle.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_the_users_own_typed_text_can_name_folders() {
        use agd_proto::SubmitQueueMode as M;
        for source in ["tui", "cli", "interactive", ""] {
            assert!(typed_by_user(M::StartOrSteer, source), "{source:?}");
            assert!(typed_by_user(M::Steer, source), "{source:?}");
        }
        assert!(typed_by_user(M::FollowUp, "tui") && typed_by_user(M::FollowUp, "cli"));
        // A follow-up from another source is tagged and does not count; neither do events,
        // intentions or any steer that another source injected.
        for source in ["mail", "intention:nightly", "scheduled:cron", "web", "hook_retry"] {
            assert!(!typed_by_user(M::StartOrSteer, source), "{source:?}");
            assert!(!typed_by_user(M::Steer, source), "{source:?}");
            assert!(!typed_by_user(M::FollowUp, source), "{source:?}");
        }
        assert!(!typed_by_user(M::FollowUp, "interactive"));
    }

    use super::*;
    use agd_core::schema::ProviderId;
    use crate::scheduler::Intention;
    use agd_core::policy::{PolicyRequest, PolicyVerdict};
    use agd_providers::MockTransport;
    use serde_json::json;

    fn anthropic_test_config() -> AgdConfig {
        let mut cfg = AgdConfig {
            default_model: "anthropic:claude-sonnet-4-5".to_string(),
            idle_sleep_grace_ms: 60_000,
            ..AgdConfig::default()
        };
        cfg.providers.anthropic.api_key = Some("sk-ant-test-daemon-secret-123456".to_string());
        cfg
    }

    /// The drift scan reads the tracked files through the effector (async, no direct host
    /// access) and reports modified / deleted files.
    #[tokio::test]
    async fn drift_scan_goes_through_effector() {
        use crate::effector::testing::RecordingEffector;
        use agd_proto::effect::EffectRequest;

        let rec = RecordingEffector::new(&[("/ws/a.txt", "one\n"), ("/ws/b.txt", "two\n")]);
        let tracker = Arc::new(Mutex::new(TurnDiffTracker::new()));
        {
            let mut t = tracker.lock().unwrap();
            for (rel, text) in [("a.txt", "one\n"), ("b.txt", "two\n")] {
                t.record_baseline(
                    rel.to_string(),
                    FileFingerprint::from_bytes(text.as_bytes(), 1),
                    Some(text.to_string()),
                );
            }
        }

        // Unchanged content: no notice (mtime alone is not drift).
        assert_eq!(scan_external_drift_notices(&rec, &tracker).await, None);
        let reqs = rec.requests();
        assert_eq!(reqs.len(), 4);
        assert!(matches!(&reqs[0], EffectRequest::FsStat { path } if path == "/ws/a.txt"));
        assert!(matches!(&reqs[1], EffectRequest::FsRead { path, .. } if path == "/ws/a.txt"));
        assert!(matches!(&reqs[2], EffectRequest::FsStat { path } if path == "/ws/b.txt"));
        assert!(matches!(&reqs[3], EffectRequest::FsRead { path, .. } if path == "/ws/b.txt"));

        rec.put("/ws/a.txt", "changed behind our back\n");
        rec.remove("/ws/b.txt");
        rec.clear_requests();
        let notice = scan_external_drift_notices(&rec, &tracker)
            .await
            .expect("drift reported");
        assert!(notice.contains("[external_drift] 'a.txt' was modified externally"));
        assert!(notice.contains("[external_drift] 'b.txt' was deleted externally"));
        // b.txt is only stat'ed (it no longer exists).
        assert_eq!(rec.requests().len(), 3);

        // No host attached: nothing to scan and no effect attempted.
        let detached = RecordingEffector::new(&[("/ws/a.txt", "x")]).without_host();
        assert_eq!(scan_external_drift_notices(&detached, &tracker).await, None);
        assert!(detached.requests().is_empty());
    }

    #[test]
    fn hosted_profile_warnings_name_stdio_servers_and_hooks_only() {
        use crate::hooks::HookEntry;
        let mcp = McpConfig::from_toml(
            "[servers.files]\ncommand = \"mcp-files\"\n\
             [servers.remote]\nurl = \"http://127.0.0.1:9/mcp\"\n\
             [servers.off]\ncommand = \"x\"\nenabled = false\n",
        )
        .unwrap();
        let none = HooksConfig::default();
        assert_eq!(
            hosted_profile_warnings(&mcp, &none),
            vec!["MCP stdio server \"files\" is not available in client-effector mode".to_string()]
        );
        let hooks = HooksConfig {
            hooks: vec![HookEntry {
                name: "h".into(),
                event: agd_core::schema::HookEvent::Wake,
                command: vec!["true".into()],
                timeout_ms: 1,
                max_stdout_bytes: 1,
                max_taint: agd_core::schema::TaintLevel::UntrustedExternal,
                fail_closed: false,
            }],
            ..HooksConfig::default()
        };
        let w = hosted_profile_warnings(&McpConfig::default(), &hooks);
        assert_eq!(w.len(), 1);
        assert!(w[0].contains("hooks"), "{w:?}");
        assert!(hosted_profile_warnings(&McpConfig::default(), &none).is_empty());
    }

    #[test]
    fn feature_capabilities_are_empty_in_client_mode() {
        assert!(feature_capabilities(true).is_empty());
        let local = feature_capabilities(false);
        for f in ["subagents", "preview_edit", "desktop", "mcp_stdio", "hooks"] {
            assert!(local.iter().any(|c| c == f));
        }
    }

    #[test]
    fn startup_warnings_cover_bad_default_unknown_section_and_fallback() {
        let mut cfg = AgdConfig {
            default_model: "agy:gemini-3".to_string(),
            ..AgdConfig::default()
        };
        cfg.providers.synthetic.api_key_env = "AGD_TEST_UNSET_SYNTHETIC_KEY".into();
        let router = cfg.build_model_router(Arc::new(MockTransport::new()));
        let alias = resolve_initial_model_alias(&router, &cfg.default_model);
        assert_eq!(alias, "local");
        let w = startup_warnings(&cfg, &VaultKeys::new(), &router, &alias, Some("[providers.agy]\n"));
        assert_eq!(
            w,
            vec![
                "unknown provider section \"agy\" in config.toml is ignored".to_string(),
                "default_model \"agy:gemini-3\" is not a known model spec".to_string(),
                "falling back to model \"local\"".to_string(),
            ]
        );

        cfg.default_model = "synthetic:syn:small:text".to_string();
        let router = cfg.build_model_router(Arc::new(MockTransport::new()));
        let w = startup_warnings(&cfg, &VaultKeys::new(), &router, "local", None);
        assert_eq!(w.len(), 2);
        assert!(w[0].contains("needs provider synthetic, but no API key is configured"));
        assert!(w[0].contains("AGD_TEST_UNSET_SYNTHETIC_KEY"));
        assert_eq!(w[1], "falling back to model \"local\"");

        cfg.providers.synthetic.api_key = Some("k-not-printed-123".into());
        let router = cfg.build_model_router(Arc::new(MockTransport::new()));
        assert!(startup_warnings(&cfg, &VaultKeys::new(), &router, "synthetic:syn:small:text", None).is_empty());
    }

    fn sse_text_chunks(text: &str) -> Vec<String> {
        let escaped = serde_json::to_string(text).unwrap();
        vec![
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"model\":\"claude-sonnet-4-5\",\"role\":\"assistant\",\"usage\":{\"input_tokens\":60,\"cache_read_input_tokens\":20,\"cache_creation_input_tokens\":0,\"output_tokens\":0}}}\n\n".to_string(),
            format!(
                "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":{escaped}}}}}\n\n"
            ),
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n".to_string(),
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":12}}\n\n".to_string(),
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_string(),
        ]
    }

    fn sse_tool_call_chunks(id: &str, name: &str, args: serde_json::Value) -> Vec<String> {
        let block = json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": {
                "type": "tool_use",
                "id": id,
                "name": name,
                "input": args
            }
        });
        vec![
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m_tool\",\"model\":\"claude-sonnet-4-5\",\"role\":\"assistant\",\"usage\":{\"input_tokens\":50,\"cache_read_input_tokens\":10,\"cache_creation_input_tokens\":0,\"output_tokens\":0}}}\n\n".to_string(),
            format!("event: content_block_start\ndata: {block}\n\n"),
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n".to_string(),
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":20}}\n\n".to_string(),
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_string(),
        ]
    }

    #[test]
    fn default_daemon_policy_enforces_personal_safety_and_taint_attenuation() {
        let policy = default_daemon_policy(false);

        let cred_req = PolicyRequest {
            principal: agd_core::policy::Principal::Continuum,
            taint: TaintLevel::TrustedUser,
            tool: "fs_read".into(),
            category: ActionCategory::Read,
            target: "~/.ssh/id_rsa".into(),
        };
        assert!(matches!(policy.evaluate(&cred_req), PolicyVerdict::Deny { .. }));

        let core_req = PolicyRequest {
            principal: agd_core::policy::Principal::Continuum,
            taint: TaintLevel::TrustedUser,
            tool: "fs_write".into(),
            category: ActionCategory::CoreProtected,
            target: "core/identity".into(),
        };
        assert!(matches!(policy.evaluate(&core_req), PolicyVerdict::Deny { .. }));

        let desktop_req = PolicyRequest {
            principal: agd_core::policy::Principal::Continuum,
            taint: TaintLevel::TrustedUser,
            tool: "desktop:computer_use".into(),
            category: ActionCategory::DesktopInput,
            target: "button".into(),
        };
        assert!(matches!(
            policy.evaluate(&desktop_req),
            PolicyVerdict::Ask {
                lane: AttentionLane::Now,
                ..
            }
        ));

        let trusted_bash = PolicyRequest {
            principal: agd_core::policy::Principal::Continuum,
            taint: TaintLevel::TrustedUser,
            tool: "bash".into(),
            category: ActionCategory::HostShell,
            target: "cargo test".into(),
        };
        // The policy layer allows commands: the effector's permission engine decides.
        assert_eq!(policy.evaluate(&trusted_bash), PolicyVerdict::Allow);

        let untrusted_bash = PolicyRequest {
            taint: TaintLevel::UntrustedExternal,
            ..trusted_bash
        };
        assert!(matches!(
            policy.evaluate(&untrusted_bash),
            PolicyVerdict::Ask {
                lane: AttentionLane::Now,
                ..
            }
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daemon_end_to_end_turn_shard_clean_and_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("run/agathodaemond.sock");
        let store_dir = dir.path().join("store");
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();

        let transport = Arc::new(MockTransport::new());
        transport.push_sse_chunks(sse_text_chunks("Continuum live reply OK."));

        let cfg = DaemonHostConfig::new(&sock_path, &store_dir)
            .with_workspace_root(&workspace)
            .with_agd_config(anthropic_test_config())
            .with_transport_override(transport.clone());

        let daemon = DaemonHost::start(cfg).await.unwrap();
        let mut client = crate::ipc::UnixIpcClient::connect_unix(&sock_path, crate::ipc::ClientInfo::new("test", "0")).await.unwrap().0;

        let st0 = client.status().await.unwrap();
        assert!(st0.continuum_idle);
        assert_eq!(st0.effective_taint, TaintLevel::TrustedUser);

        client
            .shard_mount(
                ShardId::External("untrusted-feed".into()),
                Some("feed".into()),
                false,
            )
            .await
            .unwrap();
        let st1 = client.status().await.unwrap();
        assert_eq!(st1.effective_taint, TaintLevel::UntrustedExternal);
        assert_eq!(st1.shards.len(), 1);

        let clean = client.clean().await.unwrap();
        assert_eq!(clean.unmounted_external, vec!["feed".to_string()]);
        assert_eq!(clean.effective_taint, TaintLevel::TrustedUser);
        assert!(clean.rebased);
        assert!(client.shard_list().await.unwrap().is_empty());

        client
            .submit_prompt("cli", SubmitQueueMode::StartOrSteer, "hello continuum", None)
            .await
            .unwrap();

        let snap = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let s = client.stream_snapshot().await.unwrap();
                if s.status.continuum_idle
                    && s.committed_lines
                        .iter()
                        .any(|l| l.contains("Continuum live reply OK."))
                {
                    break s;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("turn should complete and hydrate StreamSnapshot");

        assert!(snap.status.total_billed_usd > 0.0);
        assert!(
            snap.committed_lines
                .iter()
                .any(|l| l.contains("hello continuum"))
        );

        let mirror = JsonlExchangeMirror::open(store_dir.join("mirror")).unwrap();
        let jsonl = std::fs::read_to_string(mirror.active_epoch_path()).unwrap();
        assert!(jsonl.contains("hello continuum"));
        assert!(jsonl.contains("Continuum live reply OK."));

        client.shutdown_daemon().await.unwrap();
        drop(client);
        daemon.wait_for_shutdown().await.unwrap();

        // Restart second DaemonHost on the same store_dir and verify history survived.
        let cfg2 = DaemonHostConfig::new(&sock_path, &store_dir)
            .with_workspace_root(&workspace)
            .with_agd_config(anthropic_test_config())
            .with_transport_override(Arc::new(MockTransport::new()));
        let daemon2 = DaemonHost::start(cfg2).await.unwrap();
        let mut client2 = crate::ipc::UnixIpcClient::connect_unix(&sock_path, crate::ipc::ClientInfo::new("test", "0")).await.unwrap().0;

        let snap2 = client2.stream_snapshot().await.unwrap();
        assert!(
            snap2
                .committed_lines
                .iter()
                .any(|l| l.contains("hello continuum")),
            "persisted user prompt should survive daemon restart"
        );
        assert!(
            snap2
                .committed_lines
                .iter()
                .any(|l| l.contains("Continuum live reply OK.")),
            "persisted assistant reply should survive daemon restart"
        );

        drop(client2);
        daemon2.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_infer_and_approval_while_turn_blocked_on_now_lane() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("run/agathodaemond.sock");
        let store_dir = dir.path().join("store");
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();

        let mut policy = default_daemon_policy(false);
        policy.rules.insert(
            0,
            PolicyRule {
                principal: "*".to_string(),
                tool: "bash".to_string(),
                target: "*".to_string(),
                min_taint: None,
                categories: Some(vec![ActionCategory::HostShell]),
                verdict: RuleVerdict::Ask {
                    lane: AttentionLane::Now,
                    reason: "confirm bash execution".to_string(),
                },
            },
        );

        let transport = Arc::new(MockTransport::new());
        transport.push_sse_chunks(sse_tool_call_chunks(
            "tc_bash_1",
            "bash",
            json!({ "command": "echo approved-ok" }),
        ));

        let cfg = DaemonHostConfig::new(&sock_path, &store_dir)
            .with_workspace_root(&workspace)
            .with_agd_config(anthropic_test_config())
            .with_policy_config(policy)
            .with_transport_override(transport.clone())
            .with_approval_timeout(Duration::from_secs(15));

        let daemon = DaemonHost::start(cfg).await.unwrap();
        let mut client = crate::ipc::UnixIpcClient::connect_unix(&sock_path, crate::ipc::ClientInfo::new("test", "0")).await.unwrap().0;

        client
            .submit_prompt("tui", SubmitQueueMode::StartOrSteer, "run approved command", None)
            .await
            .unwrap();

        // Wait until the active turn is blocked inside ApprovalBroker waiting for Now-lane approval.
        let pending_id = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let st = client.status().await.unwrap();
                if let Some(first) = st.pending_approvals.first() {
                    assert!(!st.continuum_idle);
                    assert_eq!(first.category, ActionCategory::HostShell);
                    assert!(first.target.contains("approved-ok"));
                    break first.id.clone();
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("turn should pause on Now-lane bash approval");

        // While the turn is actively blocked on ApprovalBroker:
        // (a) lock-free `agd infer --no-hooks` completes immediately without blocking on turn_mutex!
        transport.push_sse_chunks(sse_text_chunks("headless infer ok"));
        let infer_resp = tokio::time::timeout(
            Duration::from_secs(2),
            client.infer(InferRequest {
                model_alias: "sonnet".into(),
                system_prompt: Some("classify".into()),
                prompt: "ping".into(),
                json_mode: false,
                no_hooks: false,
                max_output_tokens: Some(64),
                temperature: Some(0.0),
            }),
        )
        .await
        .expect("lock-free infer must complete immediately while turn is blocked")
        .unwrap();
        assert!(infer_resp.no_hooks_enforced);
        assert_eq!(infer_resp.output_text, "headless infer ok");

        // (b) status() still reports 1 pending Now approval without deadlocking!
        let mid_status = client.status().await.unwrap();
        assert_eq!(mid_status.pending_approvals.len(), 1);
        assert!(!mid_status.continuum_idle);

        // (c) Queue Step 2 model completion and approve the blocked bash tool call!
        transport.push_sse_chunks(sse_text_chunks("command output confirmed: approved-ok"));
        client
            .resolve_approval(&pending_id, true, None, None)
            .await
            .unwrap();

        let final_snap = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let s = client.stream_snapshot().await.unwrap();
                if s.status.continuum_idle
                    && s.committed_lines
                        .iter()
                        .any(|l| l.contains("command output confirmed: approved-ok"))
                {
                    break s;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("turn should finish cleanly after approval");

        assert!(final_snap.status.pending_approvals.is_empty());

        // Verify the bash tool actually executed `echo approved-ok` and fed stdout to Step 2.
        let recorded = transport.take_recorded();
        assert_eq!(recorded.len(), 3);
        let step2_body = String::from_utf8_lossy(&recorded[2].body);
        assert!(
            step2_body.contains("approved-ok"),
            "Step 2 LLM prompt must contain bash stdout 'approved-ok', got: {step2_body}"
        );

        drop(client);
        daemon.shutdown().await.unwrap();
    }

    /// Subscribe on a fresh connection and collect every pushed event until `TurnFinished`.
    async fn collect_events_until_turn_finished(
        sock_path: &Path,
    ) -> (
        tokio::task::JoinHandle<Vec<crate::ipc::SequencedTurnEvent>>,
        tokio::sync::oneshot::Receiver<()>,
    ) {
        let mut sub = crate::ipc::UnixIpcClient::connect_unix(
            sock_path,
            crate::ipc::ClientInfo::new("sub", "0"),
        )
        .await
        .unwrap()
        .0;
        sub.subscribe(None).await.unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(async move {
            let _ = ready_tx.send(());
            let mut events = Vec::new();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            loop {
                let next = tokio::time::timeout_at(deadline, sub.next_event())
                    .await
                    .expect("timed out collecting events")
                    .unwrap();
                let Some(agd_client::ServerMessage::Event(ev)) = next else {
                    break;
                };
                let done = matches!(ev.kind, TurnEventKind::TurnFinished { .. });
                events.push(ev);
                if done {
                    // One more event may follow (end-of-turn StatusChanged); give it a moment.
                    while let Ok(Ok(Some(agd_client::ServerMessage::Event(ev)))) =
                        tokio::time::timeout(Duration::from_millis(300), sub.next_event()).await
                    {
                        events.push(ev);
                    }
                    break;
                }
            }
            events
        });
        (handle, ready_rx)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pushed_events_cover_tool_usage_approval_and_status_with_secrets_redacted() {
        const SECRET: &str = "sk-ant-test-daemon-secret-123456";
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("run/agathodaemond.sock");
        let store_dir = dir.path().join("store");
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();

        let mut policy = default_daemon_policy(false);
        policy.rules.insert(
            0,
            PolicyRule {
                principal: "*".to_string(),
                tool: "bash".to_string(),
                target: "*".to_string(),
                min_taint: None,
                categories: Some(vec![ActionCategory::HostShell]),
                verdict: RuleVerdict::Ask {
                    lane: AttentionLane::Now,
                    reason: "confirm bash execution".to_string(),
                },
            },
        );
        let transport = Arc::new(MockTransport::new());
        transport.push_sse_chunks(sse_tool_call_chunks(
            "tc_bash_1",
            "bash",
            json!({ "command": format!("echo {SECRET}") }),
        ));
        transport.push_sse_chunks(sse_text_chunks("done"));

        let cfg = DaemonHostConfig::new(&sock_path, &store_dir)
            .with_workspace_root(&workspace)
            .with_agd_config(anthropic_test_config())
            .with_policy_config(policy)
            .with_transport_override(transport.clone())
            .with_approval_timeout(Duration::from_secs(15));
        let daemon = DaemonHost::start(cfg).await.unwrap();
        let mut client = crate::ipc::UnixIpcClient::connect_unix(
            &sock_path,
            crate::ipc::ClientInfo::new("test", "0"),
        )
        .await
        .unwrap()
        .0;

        let (collector, ready) = collect_events_until_turn_finished(&sock_path).await;
        ready.await.unwrap();
        client
            .submit_prompt("tui", SubmitQueueMode::StartOrSteer, "run it", None)
            .await
            .unwrap();
        let pending_id = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let st = client.status().await.unwrap();
                if let Some(first) = st.pending_approvals.first() {
                    // The Status request still shows the real command.
                    assert!(first.target.contains(SECRET));
                    break first.id.clone();
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap();
        client.resolve_approval(&pending_id, true, None, None).await.unwrap();

        let events = collector.await.unwrap();
        let json = serde_json::to_string(&events).unwrap();
        assert!(!json.contains(SECRET), "secret leaked into events: {json}");
        assert!(!json.contains("daemon-secret"), "secret fragment leaked: {json}");

        let pos = |pred: &dyn Fn(&TurnEventKind) -> bool| {
            events.iter().position(|e| pred(&e.kind)).expect("event missing")
        };
        let started = pos(&|k| matches!(k, TurnEventKind::TurnStarted { .. }));
        let tool_started = pos(&|k| matches!(k, TurnEventKind::ToolCallStarted { .. }));
        let approval_req = pos(&|k| matches!(k, TurnEventKind::ApprovalRequested { .. }));
        let approval_res = pos(&|k| matches!(k, TurnEventKind::ApprovalResolved { approved: true, .. }));
        let tool_finished = pos(&|k| matches!(k, TurnEventKind::ToolCallFinished { .. }));
        let usage = pos(&|k| matches!(k, TurnEventKind::Usage { .. }));
        let finished = pos(&|k| matches!(k, TurnEventKind::TurnFinished { .. }));
        assert!(started < tool_started);
        // ToolCallStarted travels through the stream-forwarding task while ApprovalRequested
        // is recorded on the engine thread, so their relative order is not guaranteed.
        assert!(started < approval_req && usage < tool_finished);
        assert!(approval_req < approval_res && approval_res < tool_finished);
        assert!(tool_started < tool_finished);
        assert!(tool_finished < finished);
        // Event ids are strictly increasing.
        assert!(events.windows(2).all(|w| w[0].event_id < w[1].event_id));

        match &events[tool_started].kind {
            TurnEventKind::ToolCallStarted { args_preview, .. } => {
                let p = args_preview.as_deref().expect("args_preview");
                assert!(p.chars().count() <= 200);
                assert!(p.contains("echo"), "preview should show the command: {p}");
            }
            _ => unreachable!(),
        }
        match &events[tool_finished].kind {
            TurnEventKind::ToolCallFinished { summary, is_error, .. } => {
                assert!(!is_error);
                assert!(summary.as_deref().is_some_and(|s| s.chars().count() <= 200));
            }
            _ => unreachable!(),
        }
        // StatusChanged is published when the approval is requested, and again at turn end.
        let status_after = |from: usize| {
            events[from..]
                .iter()
                .any(|e| matches!(e.kind, TurnEventKind::StatusChanged { .. }))
        };
        assert!(
            events[approval_req..approval_res]
                .iter()
                .any(|e| matches!(&e.kind, TurnEventKind::StatusChanged { status } if status.pending_approvals.len() == 1)),
            "no StatusChanged with the pending approval"
        );
        assert!(status_after(finished), "no StatusChanged at turn end");
        let last_status = events
            .iter()
            .rev()
            .find_map(|e| match &e.kind {
                TurnEventKind::StatusChanged { status } => Some(status.clone()),
                _ => None,
            })
            .unwrap();
        assert!(last_status.continuum_idle && last_status.pending_approvals.is_empty());
        assert!(last_status.llm_calls >= 2);

        drop(client);
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn status_changed_is_not_published_on_text_deltas() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("run/agathodaemond.sock");
        let store_dir = dir.path().join("store");
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();

        let mut chunks = vec![
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"model\":\"claude-sonnet-4-5\",\"role\":\"assistant\",\"usage\":{\"input_tokens\":60,\"cache_read_input_tokens\":20,\"cache_creation_input_tokens\":0,\"output_tokens\":0}}}\n\n".to_string(),
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n".to_string(),
        ];
        for i in 0..40 {
            chunks.push(format!(
                "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"w{i} \"}}}}\n\n"
            ));
        }
        chunks.push("event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n".to_string());
        chunks.push("event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":12}}\n\n".to_string());
        chunks.push("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_string());
        let transport = Arc::new(MockTransport::new());
        transport.push_sse_chunks(chunks);

        let cfg = DaemonHostConfig::new(&sock_path, &store_dir)
            .with_workspace_root(&workspace)
            .with_agd_config(anthropic_test_config())
            .with_transport_override(transport.clone());
        let daemon = DaemonHost::start(cfg).await.unwrap();
        let mut client = crate::ipc::UnixIpcClient::connect_unix(
            &sock_path,
            crate::ipc::ClientInfo::new("test", "0"),
        )
        .await
        .unwrap()
        .0;
        let (collector, ready) = collect_events_until_turn_finished(&sock_path).await;
        ready.await.unwrap();
        client
            .submit_prompt("tui", SubmitQueueMode::StartOrSteer, "stream a lot", None)
            .await
            .unwrap();
        let events = collector.await.unwrap();

        let deltas: Vec<usize> = events
            .iter()
            .enumerate()
            .filter(|(_, e)| matches!(e.kind, TurnEventKind::TextDelta { .. }))
            .map(|(i, _)| i)
            .collect();
        assert!(deltas.len() >= 40, "expected many text deltas, got {}", deltas.len());
        let between = &events[deltas[0]..=*deltas.last().unwrap()];
        assert!(
            between
                .iter()
                .all(|e| !matches!(e.kind, TurnEventKind::StatusChanged { .. })),
            "StatusChanged published while text was streaming"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e.kind, TurnEventKind::Usage { .. })),
            "per-call usage event missing"
        );
        let finished = events
            .iter()
            .position(|e| matches!(e.kind, TurnEventKind::TurnFinished { .. }))
            .unwrap();
        assert!(
            events[finished..]
                .iter()
                .any(|e| matches!(e.kind, TurnEventKind::StatusChanged { .. })),
            "no StatusChanged at turn end"
        );
        assert!(
            events.iter().filter(|e| matches!(e.kind, TurnEventKind::StatusChanged { .. })).count() <= 4,
            "status chatter: {events:?}"
        );

        drop(client);
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hooks_intentions_stop_retry_and_idle_sleep_lifecycle() {
        use crate::hooks::HookEntry;
        use agd_core::schema::HookEvent;

        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("run/agathodaemond.sock");
        let store_dir = dir.path().join("store");
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();

        let hook_log = dir.path().join("hook_events.log");
        let stop_marker = dir.path().join("stop_once.marker");
        let log_q = hook_log.to_string_lossy().replace('\'', "'\\''");
        let marker_q = stop_marker.to_string_lossy().replace('\'', "'\\''");

        let stop_script = format!(
            "if [ ! -f '{marker_q}' ]; then : > '{marker_q}'; printf '{{\"decision\":\"block\",\"reason\":\"verify output\",\"suppressOutput\":true}}\\n'; else printf '{{\"decision\":\"allow\"}}\\n'; fi"
        );
        let hooks = HooksConfig {
            hooks: vec![
                HookEntry {
                    name: "wake_core".into(),
                    event: HookEvent::Wake,
                    command: vec![
                        "/bin/sh".into(),
                        "-c".into(),
                        "printf '{\"core\":\"Always be thorough.\"}\\n'".into(),
                    ],
                    timeout_ms: 5_000,
                    max_stdout_bytes: 64 * 1024,
                    max_taint: TaintLevel::TrustedUser,
                    fail_closed: false,
                },
                HookEntry {
                    name: "stop_gate".into(),
                    event: HookEvent::Stop,
                    command: vec!["/bin/sh".into(), "-c".into(), stop_script],
                    timeout_ms: 5_000,
                    max_stdout_bytes: 64 * 1024,
                    max_taint: TaintLevel::TrustedUser,
                    fail_closed: false,
                },
                HookEntry {
                    name: "post_yield_log".into(),
                    event: HookEvent::PostYield,
                    command: vec![
                        "/bin/sh".into(),
                        "-c".into(),
                        format!("printf 'post_yield\\n' >> '{log_q}' && printf '{{}}\\n'"),
                    ],
                    timeout_ms: 5_000,
                    max_stdout_bytes: 64 * 1024,
                    max_taint: TaintLevel::TrustedUser,
                    fail_closed: false,
                },
                HookEntry {
                    name: "sleep_log".into(),
                    event: HookEvent::Sleep,
                    command: vec![
                        "/bin/sh".into(),
                        "-c".into(),
                        format!("printf 'sleep\\n' >> '{log_q}' && printf '{{}}\\n'"),
                    ],
                    timeout_ms: 5_000,
                    max_stdout_bytes: 64 * 1024,
                    max_taint: TaintLevel::TrustedUser,
                    fail_closed: false,
                },
            ],
            max_stop_retries: 2,
            max_pre_turn_context_bytes: 16 * 1024,
        };

        let mut agd_cfg = anthropic_test_config();
        agd_cfg.idle_sleep_grace_ms = 50;

        let transport = Arc::new(MockTransport::new());
        transport.push_sse_chunks(sse_text_chunks("first attempt blocked"));
        transport.push_sse_chunks(sse_text_chunks("verified final reply"));

        let cfg = DaemonHostConfig::new(&sock_path, &store_dir)
            .with_workspace_root(&workspace)
            .with_agd_config(agd_cfg)
            .with_hooks_config(hooks)
            .with_transport_override(transport.clone());

        let daemon = DaemonHost::start(cfg).await.unwrap();
        let mut client = crate::ipc::UnixIpcClient::connect_unix(&sock_path, crate::ipc::ClientInfo::new("test", "0")).await.unwrap().0;

        // Schedule an immediate one-shot intention so it wakes the Continuum loop right away.
        let now_ms = now_epoch_ms();
        client
            .intention_add(Intention::once("cron-1", "run scheduled check", now_ms, now_ms))
            .await
            .unwrap();

        let snap = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let s = client.stream_snapshot().await.unwrap();
                if s.status.continuum_idle
                    && s.status.sleep_triggers >= 1
                    && s.committed_lines
                        .iter()
                        .any(|l| l.contains("verified final reply"))
                {
                    break s;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("intention + stop retry + post_yield + idle sleep should complete");

        assert!(
            snap.committed_lines
                .iter()
                .any(|l| l.contains("[stop_blocked #1] verify output"))
        );
        assert_eq!(snap.status.intentions_count, 0);
        assert_eq!(snap.status.sleep_triggers, 1);

        let hook_events = std::fs::read_to_string(&hook_log).unwrap();
        assert_eq!(hook_events.matches("post_yield").count(), 1);
        assert_eq!(hook_events.matches("sleep").count(), 1);

        let recorded = transport.take_recorded();
        assert_eq!(recorded.len(), 2);
        let first_body = String::from_utf8_lossy(&recorded[0].body);
        assert!(first_body.contains("Always be thorough."));
        assert!(first_body.contains("run scheduled check"));

        drop(client);
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn crash_receipt_reconciliation_and_pre_turn_external_drift_injection() {
        let tmp = tempfile::tempdir().unwrap();
        let store_dir = tmp.path().join("store");
        let workspace = tmp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let tracked_file = workspace.join("note.txt");
        std::fs::write(&tracked_file, "initial line\n").unwrap();

        // Plant an orphaned Planned receipt simulating a prior SIGKILL crash.
        {
            let mut raw_store = AexBackend::open(&store_dir).unwrap();
            let orphan = ActionReceipt {
                seq: 42,
                tool_call_id: "tc_orphan".into(),
                principal: "continuum".into(),
                tool: "bash".into(),
                target: "sleep 999".into(),
                taint: TaintLevel::TrustedUser,
                status: ReceiptStatus::Planned { pgid: Some(99999), op_id: None },
                timestamp_ms: 1_000,
            };
            raw_store
                .put_in_place(
                    &ShardId::Continuum,
                    &keys::receipt(42),
                    Prop::Json,
                    &serde_json::to_vec(&orphan).unwrap(),
                )
                .unwrap();
            raw_store.flush().unwrap();
        }

        let transport = Arc::new(MockTransport::new());
        // Turn 1: call fs_read on note.txt -> reply "read done"
        transport.push_sse_chunks(sse_tool_call_chunks(
            "tc_read_1",
            "fs_read",
            json!({"path": "note.txt"}),
        ));
        transport.push_sse_chunks(sse_text_chunks("read done"));
        // Turn 2 (after external edit on disk): reply "saw external drift"
        transport.push_sse_chunks(sse_text_chunks("saw external drift"));

        let sock_path = tmp.path().join("drift.sock");
        let cfg = DaemonHostConfig::new(&sock_path, &store_dir)
            .with_workspace_root(&workspace)
            .with_agd_config(anthropic_test_config())
            .with_transport_override(transport.clone());

        let daemon = DaemonHost::start(cfg).await.unwrap();
        assert_eq!(daemon.reconciled_receipts_on_boot(), 1);

        // Verify the orphaned receipt is now Indeterminate in Continuum Present!
        let reconciled_fact = daemon
            .backend
            .get(&ShardId::Continuum, &keys::receipt(42), &Prop::Json)
            .unwrap()
            .unwrap();
        let reconciled_receipt: ActionReceipt =
            serde_json::from_slice(&reconciled_fact.value).unwrap();
        assert!(matches!(
            reconciled_receipt.status,
            ReceiptStatus::Indeterminate { reason } if reason.contains("99999")
        ));

        let mut client = crate::ipc::UnixIpcClient::connect_unix(&sock_path, crate::ipc::ClientInfo::new("test", "0")).await.unwrap().0;
        client
            .submit_prompt("test", SubmitQueueMode::StartOrSteer, "read note.txt", None)
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let s = client.stream_snapshot().await.unwrap();
                if s.status.continuum_idle
                    && s.committed_lines.iter().any(|l| l.contains("read done"))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();

        // Externally modify note.txt outside the harness!
        std::fs::write(&tracked_file, "externally edited by user IDE\n").unwrap();

        client
            .submit_prompt("test", SubmitQueueMode::StartOrSteer, "continue work", None)
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let s = client.stream_snapshot().await.unwrap();
                if s.status.continuum_idle
                    && s.committed_lines
                        .iter()
                        .any(|l| l.contains("saw external drift"))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();

        let recorded = transport.take_recorded();
        assert_eq!(recorded.len(), 3);
        let third_body = String::from_utf8_lossy(&recorded[2].body);
        assert!(
            third_body.contains("[external_drift]") && third_body.contains("note.txt"),
            "expected [external_drift] notice in pre-turn prompt, got: {third_body}"
        );

        drop(client);
        daemon.shutdown().await.unwrap();
    }

    #[test]
    fn example_config_templates_parse_cleanly() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");
        let cfg_dir = repo_root.join("examples").join("config");

        let raw_cfg = std::fs::read_to_string(cfg_dir.join("config.toml")).unwrap();
        let parsed_cfg = AgdConfig::from_toml_str(&raw_cfg).unwrap();
        assert_eq!(parsed_cfg.providers.local.n_parallel, 2);

        let raw_pol = std::fs::read_to_string(cfg_dir.join("policy.toml")).unwrap();
        let parsed_pol = PolicyConfig::from_toml(&raw_pol).unwrap();
        assert!(!parsed_pol.rules.is_empty());

        let raw_hooks = std::fs::read_to_string(cfg_dir.join("hooks.toml")).unwrap();
        let parsed_hooks = HooksConfig::from_toml_str(&raw_hooks).unwrap();
        assert!(!parsed_hooks.hooks.is_empty());

        let raw_mcp = std::fs::read_to_string(cfg_dir.join("mcp.toml")).unwrap();
        let parsed_mcp = McpConfig::from_toml(&raw_mcp).unwrap();
        assert!(parsed_mcp.servers.contains_key("remote_docs"));
        assert!(parsed_mcp.servers["remote_docs"].is_http());
    }

    // ---- structured transcript ----

    const TSECRET: &str = "sk-ant-test-daemon-secret-123456";

    fn live() -> (LiveStreamTracker, crate::ipc::TurnEventRingBuffer) {
        (
            LiveStreamTracker::new(
                100,
                Vec::new(),
                Vec::new(),
                SecretRedactor::new(&[TSECRET.to_string()]),
            ),
            crate::ipc::TurnEventRingBuffer::new(4096),
        )
    }

    fn tstatus() -> DaemonStatusSnapshot {
        DaemonStatusSnapshot {
            continuum_idle: true,
            active_model: "m".into(),
            effective_taint: TaintLevel::TrustedUser,
            kv_cache_hit_pct: 0.0,
            total_billed_usd: 0.0,
            total_usage: UsageReport::default(),
            llm_calls: 0,
            active_workers: 0,
            pending_approvals: Vec::new(),
            queued_steers: 0,
            queued_follow_ups: 0,
            shards: Vec::new(),
            intentions_count: 0,
            sleep_triggers: 0,
        }
    }

    fn items(live: &LiveStreamTracker) -> Vec<TranscriptItem> {
        live.inner.lock().unwrap().items.clone()
    }

    fn user_msg(text: &str) -> TurnEventKind {
        TurnEventKind::UserMessage {
            text: text.into(),
            source: "user".into(),
            queue_mode: SubmitQueueMode::StartOrSteer,
        }
    }

    fn tool_started(id: &str) -> TurnEventKind {
        TurnEventKind::ToolCallStarted {
            tool_call_id: id.into(),
            tool_name: "fs_read".into(),
            args_preview: Some("{\"path\":\"a\"}".into()),
        }
    }

    #[test]
    fn transcript_item_kinds_and_tool_update_in_place() {
        let (l, ev) = live();
        l.record_event(&ev, TurnEventKind::TurnStarted { exchange_seq: 1 });
        l.record_event(&ev, user_msg("hello\nworld"));
        l.record_event(&ev, TurnEventKind::ReasoningDelta { text: "think ".into() });
        l.record_event(&ev, TurnEventKind::ReasoningDelta { text: "more".into() });
        l.record_event(&ev, TurnEventKind::TextDelta { text: "let me ".into() });
        l.record_event(&ev, tool_started("t1"));
        l.record_event(&ev, tool_started("t2"));
        l.record_event(
            &ev,
            TurnEventKind::ToolCallFinished {
                tool_call_id: "t1".into(),
                is_error: false,
                summary: Some("ok!".into()),
            },
        );
        l.record_event(
            &ev,
            TurnEventKind::ToolCallFinished {
                tool_call_id: "t2".into(),
                is_error: true,
                summary: Some("boom".into()),
            },
        );
        l.record_event(&ev, TurnEventKind::RebasePerformed { trigger: "ttl".into() });
        l.record_event(&ev, TurnEventKind::ModelChanged { model: "m2".into() });
        l.record_event(
            &ev,
            TurnEventKind::AttentionUpdate {
                lane: AttentionLane::Now,
                summary: "look".into(),
            },
        );
        l.record_event(&ev, TurnEventKind::SteerInjected { message: "go left".into() });
        l.record_event(
            &ev,
            TurnEventKind::StopBlocked {
                reason: "verify".into(),
                retry_count: 1,
            },
        );
        for n in [10u64, 5] {
            l.record_event(
                &ev,
                TurnEventKind::Usage {
                    model: "mod".into(),
                    usage: UsageReport {
                        input_tokens: n,
                        output_tokens: 1,
                        ..UsageReport::default()
                    },
                },
            );
        }
        l.record_event(&ev, TurnEventKind::TextDelta { text: "done".into() });
        l.record_event(&ev, TurnEventKind::TurnFinished { outcome: TurnOutcome::Completed });

        let it = items(&l);
        assert!(matches!(&it[0], TranscriptItem::User { text, source, queue_mode, .. }
            if text == "hello\nworld" && source == "user" && *queue_mode == SubmitQueueMode::StartOrSteer));
        assert!(matches!(&it[1], TranscriptItem::Reasoning { text, .. } if text == "think more"));
        assert!(matches!(&it[2], TranscriptItem::Assistant { text } if text == "let me "));
        assert!(matches!(&it[3], TranscriptItem::Tool { tool_call_id, status: ToolStatus::Ok, summary, .. }
            if tool_call_id == "t1" && summary.as_deref() == Some("ok!")));
        assert!(matches!(&it[4], TranscriptItem::Tool { tool_call_id, status: ToolStatus::Error, summary, .. }
            if tool_call_id == "t2" && summary.as_deref() == Some("boom")));
        let kinds: Vec<NoticeKind> = it
            .iter()
            .filter_map(|i| match i {
                TranscriptItem::Notice { kind, .. } => Some(*kind),
                _ => None,
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                NoticeKind::Rebase,
                NoticeKind::ModelChanged,
                NoticeKind::Attention,
                NoticeKind::Steer,
                NoticeKind::StopBlocked
            ]
        );
        match it.last().unwrap() {
            TranscriptItem::TurnEnd { outcome, usage, model, .. } => {
                assert_eq!(*outcome, TurnOutcome::Completed);
                assert_eq!(usage.input_tokens, 15);
                assert_eq!(usage.output_tokens, 2);
                assert_eq!(model, "mod");
            }
            other => panic!("expected TurnEnd, got {other:?}"),
        }
        // "done" was committed before the TurnEnd.
        assert!(matches!(&it[it.len() - 2], TranscriptItem::Assistant { text } if text == "done"));
        // Lines unchanged by the items.
        let lines = l.inner.lock().unwrap().committed_lines.clone();
        assert_eq!(lines[0], "User: hello");
        assert_eq!(lines[1], "  world");
    }

    #[test]
    fn reasoning_duration_spans_first_to_last_delta() {
        let (l, ev) = live();
        l.record_event(&ev, TurnEventKind::ReasoningDelta { text: "a".into() });
        std::thread::sleep(Duration::from_millis(30));
        l.record_event(&ev, TurnEventKind::ReasoningDelta { text: "b".into() });
        l.record_event(&ev, TurnEventKind::TextDelta { text: "x".into() });
        match &items(&l)[0] {
            TranscriptItem::Reasoning { duration_ms, .. } => assert!(*duration_ms >= 25),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn partial_text_and_reasoning_visible_then_committed() {
        let (l, ev) = live();
        let status = || tstatus();
        l.record_event(&ev, user_msg("q"));
        l.record_event(&ev, TurnEventKind::ReasoningDelta { text: "hmm".into() });
        let s = l.snapshot_with_status(status());
        assert_eq!(s.partial_reasoning.as_deref(), Some("hmm"));
        assert_eq!(s.partial_text, None);
        l.record_event(&ev, TurnEventKind::TextDelta { text: "par".into() });
        l.record_event(&ev, TurnEventKind::TextDelta { text: "tial".into() });
        let s = l.snapshot_with_status(status());
        assert_eq!(s.partial_text.as_deref(), Some("partial"));
        assert_eq!(s.partial_reasoning, None, "reasoning commits once text starts");
        assert_eq!(s.transcript.len(), 2); // User, Reasoning
        l.record_event(&ev, TurnEventKind::TurnFinished { outcome: TurnOutcome::Completed });
        let s = l.snapshot_with_status(status());
        assert_eq!(s.partial_text, None);
        assert!(matches!(&s.transcript[2], TranscriptItem::Assistant { text } if text == "partial"));
    }

    #[test]
    fn stop_blocked_discards_partial_text_like_the_lines() {
        let (l, ev) = live();
        l.record_event(&ev, TurnEventKind::TextDelta { text: "draft".into() });
        l.record_event(
            &ev,
            TurnEventKind::StopBlocked {
                reason: "r".into(),
                retry_count: 1,
            },
        );
        assert!(
            !items(&l)
                .iter()
                .any(|i| matches!(i, TranscriptItem::Assistant { .. }))
        );
    }

    #[test]
    fn tools_left_running_are_closed_at_turn_end() {
        let (l, ev) = live();
        l.record_event(&ev, tool_started("t1"));
        assert!(matches!(&items(&l)[0], TranscriptItem::Tool { status: ToolStatus::Running, .. }));
        l.record_event(&ev, TurnEventKind::TurnFinished { outcome: TurnOutcome::Completed });
        assert!(matches!(&items(&l)[0], TranscriptItem::Tool { status: ToolStatus::Error, summary, .. }
            if summary.as_deref() == Some("not run")));
    }

    #[test]
    fn transcript_is_bounded_to_the_most_recent_items() {
        let (l, ev) = live();
        for i in 0..(MAX_TRANSCRIPT_ITEMS + 50) {
            l.record_event(&ev, user_msg(&format!("m{i}")));
        }
        let it = items(&l);
        assert_eq!(it.len(), MAX_TRANSCRIPT_ITEMS);
        assert!(matches!(&it[0], TranscriptItem::User { text, .. } if text == "m50"));
    }

    #[test]
    fn items_redact_secrets_in_user_assistant_reasoning_and_snapshot_partials() {
        let (l, ev) = live();
        l.record_event(&ev, user_msg(&format!("use {TSECRET} now")));
        l.record_event(&ev, TurnEventKind::ReasoningDelta { text: format!("key {TSECRET}") });
        // Secret split across deltas is still caught: redaction happens on the whole text.
        l.record_event(&ev, TurnEventKind::TextDelta { text: "sk-ant-test-dae".into() });
        l.record_event(&ev, TurnEventKind::TextDelta { text: "mon-secret-123456".into() });
        let s = l.snapshot_with_status(tstatus());
        assert!(!serde_json::to_string(&s.partial_text).unwrap().contains("daemon-secret"));
        l.record_event(&ev, TurnEventKind::TurnFinished { outcome: TurnOutcome::Completed });
        let json = serde_json::to_string(&items(&l)).unwrap();
        assert!(!json.contains("daemon-secret"), "leak: {json}");
    }

    #[test]
    fn restart_rebuilds_items_from_exchanges() {
        use agd_core::schema::{AssistantStep, ToolCall, ToolResult};
        let model = ModelId {
            provider: ProviderId::Anthropic,
            model: "m".into(),
        };
        let ex = StreamExchange {
            seq: 1,
            source: InputSource::ExternalEvent { tag: "cron".into() },
            user_text: format!("hi {TSECRET}"),
            pre_turn_context: None,
            images: vec![],
            taint: TaintLevel::TrustedUser,
            steps: vec![AssistantStep {
                model,
                blocks: vec![
                    ContentBlock::ToolUse(ToolCall {
                        id: "c1".into(),
                        name: "fs_read".into(),
                        arguments: json!({"path": "a"}),
                        malformed: None,
                        repaired: false,
                    }),
                    ContentBlock::ToolUse(ToolCall {
                        id: "c2".into(),
                        name: "fs_read".into(),
                        arguments: json!({"path": "b"}),
                        malformed: None,
                        repaired: false,
                    }),
                    ContentBlock::Text { text: "answer".into() },
                ],
                tool_results: vec![ToolResult {
                    tool_call_id: "c1".into(),
                    content: "contents".into(),
                    is_error: false,
                    taint: TaintLevel::TrustedUser,
                }],
                post_tool_notices: vec![],
            }],
            outcome: TurnOutcome::BudgetExhausted,
            timestamp_ms: 77,
        };
        let r = SecretRedactor::new(&[TSECRET.to_string()]);
        let it = exchanges_to_transcript_items(&[ex], &r);
        assert!(matches!(&it[0], TranscriptItem::User { source, ts_ms: 77, text, .. }
            if source == "cron" && !text.contains("daemon-secret")));
        assert!(matches!(&it[1], TranscriptItem::Tool { status: ToolStatus::Ok, summary, .. }
            if summary.as_deref() == Some("contents")));
        assert!(matches!(&it[2], TranscriptItem::Tool { status: ToolStatus::Error, .. }));
        assert!(matches!(&it[3], TranscriptItem::Assistant { text } if text == "answer"));
        assert!(matches!(&it[4], TranscriptItem::Notice { kind: NoticeKind::Info, .. }));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn snapshot_transcript_after_turn_and_user_message_event_for_other_connection() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("run/agathodaemond.sock");
        let store_dir = dir.path().join("store");
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("note.txt"), "initial line\n").unwrap();

        let transport = Arc::new(MockTransport::new());
        transport.push_sse_chunks(sse_tool_call_chunks(
            "tc_read_1",
            "fs_read",
            json!({"path": "note.txt"}),
        ));
        transport.push_sse_chunks(sse_text_chunks("read done"));
        let cfg = DaemonHostConfig::new(&sock_path, &store_dir)
            .with_workspace_root(&workspace)
            .with_agd_config(anthropic_test_config())
            .with_transport_override(transport.clone());
        let daemon = DaemonHost::start(cfg).await.unwrap();
        let mut client = crate::ipc::UnixIpcClient::connect_unix(
            &sock_path,
            crate::ipc::ClientInfo::new("test", "0"),
        )
        .await
        .unwrap()
        .0;

        let (collector, ready) = collect_events_until_turn_finished(&sock_path).await;
        ready.await.unwrap();
        client
            .submit_prompt("cron", SubmitQueueMode::StartOrSteer, "read note.txt", None)
            .await
            .unwrap();
        let events = collector.await.unwrap();
        let um = events
            .iter()
            .position(|e| matches!(&e.kind, TurnEventKind::UserMessage { text, source, queue_mode }
                if text == "read note.txt" && source == "cron" && *queue_mode == SubmitQueueMode::StartOrSteer))
            .expect("subscriber must see UserMessage");
        let started = events
            .iter()
            .position(|e| matches!(e.kind, TurnEventKind::ToolCallStarted { .. }))
            .unwrap();
        assert!(um < started);

        let snap = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let s = client.stream_snapshot().await.unwrap();
                if s.status.continuum_idle
                    && s.transcript
                        .iter()
                        .any(|i| matches!(i, TranscriptItem::TurnEnd { .. }))
                {
                    break s;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let tags: Vec<&str> = snap
            .transcript
            .iter()
            .map(|i| match i {
                TranscriptItem::User { .. } => "user",
                TranscriptItem::Assistant { .. } => "assistant",
                TranscriptItem::Reasoning { .. } => "reasoning",
                TranscriptItem::Tool { status: ToolStatus::Ok, .. } => "tool_ok",
                TranscriptItem::Tool { .. } => "tool_other",
                TranscriptItem::Notice { .. } => "notice",
                TranscriptItem::TurnEnd { .. } => "turn_end",
            })
            .filter(|t| *t != "reasoning" && *t != "notice")
            .collect();
        assert_eq!(tags, ["user", "tool_ok", "assistant", "turn_end"], "{:?}", snap.transcript);
        assert!(matches!(&snap.transcript[0], TranscriptItem::User { source, .. } if source == "cron"));
        assert!(snap.transcript.iter().any(
            |i| matches!(i, TranscriptItem::Assistant { text } if text == "read done")
        ));
        match snap.transcript.last().unwrap() {
            TranscriptItem::TurnEnd { usage, outcome, .. } => {
                assert_eq!(*outcome, TurnOutcome::Completed);
                assert!(usage.input_tokens > 0, "usage accumulated");
            }
            other => panic!("{other:?}"),
        }
        assert!(snap.partial_text.is_none());
        assert!(
            snap.committed_lines.iter().any(|l| l.contains("read done")),
            "legacy lines still present"
        );
        // Subscribed carries the transcript too.
        let (mut sub, welcome) = crate::ipc::UnixIpcClient::connect_unix(
            &sock_path,
            crate::ipc::ClientInfo::new("sub2", "0"),
        )
        .await
        .unwrap();
        let _ = welcome;
        let subscribed = sub.subscribe(None).await.unwrap();
        assert!(!subscribed.snapshot.expect("snapshot").transcript.is_empty());

        drop(client);
        daemon.shutdown().await.unwrap();
    }
}
