//! Live `agathodaemond` Continuum Daemon Host (`ARCHITECTURE.md` §5, §8, §9).
//!
//! Coordinates single-instance `daemon.lock`, durable [`AexBackend`] (`Store<StdDir>` + LRU `ShardPool`), lifecycle hooks,
//! epoch-rotated [`JsonlExchangeMirror`], [`IntentionScheduler`], zero-cost [`IdleRestTracker`],
//! [`ApprovalBroker`], built-in + deferred MCP/desktop tools, lock-free `agd infer --no-hooks`,
//! and unified Unix-socket IPC control.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agd_aex::{AexBackend, StoreControl};
use agd_core::backend::ContinuumBackend;
use agd_core::decider::{
    DeciderInput, ExecutionStrategy, ModelTierChoice, RouteQuestion, RoutingDecision,
    extract_workspace_file_candidates, select_epoch_bank0_tools,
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
    ProviderId, ReceiptStatus, ShardId, StreamExchange, TaintLevel, TurnOutcome, keys,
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
    AgentRole, ApprovalDecision, ApprovalHandler, EngineError, ObserverSlot, SharedBackend,
    SubagentBudget, SubagentSpec, ToolRegistry, TurnEngine, TurnEngineConfig, TurnRequest,
    spawn_subagent,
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
use crate::node_reply::NodeInput;
use agd_proto::{ConversationNodeRef, MAX_TRANSCRIPT_ITEMS, NoticeKind, ToolStatus, TranscriptItem, UsageReport};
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
const ESCALATION_STEERING_NOTE: &str =
    "[escalated from fast tier after tool/edit errors; resolve cleanly]";
const DEFAULT_CORE_INSTRUCTIONS: &str = "\
Operational rules:
- When issuing tool calls, emit tool calls only with zero prose or narration.
- Batch independent read and search tool calls into a single step.
- Use `fs_edit_hashline` for all existing files (or `fs_write` only for new files).
- Keep final replies terse and direct unless the user asks for detail.";
const LOCAL_COMPACT_TIER0: &str = "\
Rules: use fs_edit_hashline for existing files (fs_write only for new files); batch tool calls with zero prose; pass verify_cmd on final edit; terse reply.";
const HARNESS_PROTOCOL_INSTRUCTIONS: &str = "\
Harness protocol:
- Batch independent reads/searches in one step; emit no narration on tool-call steps (only optional `<agd_commit_if_ok>` below).
- Pass `verify_cmd` on your final `fs_edit_hashline`/`fs_write` to apply and verify in one step.
- On your final verification call (`verify_cmd` or `bash` test), append `<agd_commit_if_ok>short summary</agd_commit_if_ok>` as the assistant text so the turn finishes immediately on exit 0 (ignored if it fails).";
const INTERACTIVE_CLARIFICATION: &str = "\
Use task_update for named tasks that span several steps or turns. Create a parent task before its subtasks and set parent_id on each new subtask. Reuse each task ID and mark it completed with the observed result once its work and subtasks are done. Answer simple questions directly.
When a required capability is missing or a decision changes the deliverable, briefly check available evidence and the user's prior instructions. Resolve worker questions_for_parent from known facts when possible. Post each unresolved decision using ask_user with enough context to answer it later. The pending box delivers it. Continue every independent part of the task immediately. Defer only work that depends on the answer. If only blocked work remains, finish the turn without polling or repeating the question in chat. Apply later answers to the affected task and pass them to workers as needed.";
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

pub(crate) use crate::ipc::ThreadEndpoint;
use crate::threads::ThreadDirectory;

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
    pub(crate) managed_thread: bool,
    pub(crate) managed_remote_effector: Option<Arc<RemoteEffector>>,
    pub(crate) managed_secret_index: Option<crate::secret_index::SentIndex>,
    pub(crate) managed_status: Option<crate::threads::StatusUpdate>,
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
    /// Sampling temperature of the mind's calls (`None`: the provider's default). `agd eval`
    /// sets it so both arms sample identically.
    pub temperature: Option<f32>,
    /// Parts of the harness to switch off (`agd eval --a-disable`; default: none).
    pub tool_ablation: crate::tools::ToolAblation,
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
            managed_thread: false,
            managed_remote_effector: None,
            managed_secret_index: None,
            managed_status: None,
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
            temperature: None,
            tool_ablation: Default::default(),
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

    /// Sampling temperature of the mind's calls (see [`Self::temperature`]).
    pub fn with_temperature(mut self, temperature: Option<f32>) -> Self {
        self.temperature = temperature;
        self
    }

    /// Switch off parts of the tool-output shaping (see [`Self::tool_ablation`]).
    pub fn with_tool_ablation(mut self, a: crate::tools::ToolAblation) -> Self {
        self.tool_ablation = a;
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
        aesp_policy: None,
    }
}

/// The local daemon shares a conversation. Each launch directory has its own file tools,
/// permissions and read cache. A queued prompt holds the root until its turn finishes.
#[derive(Clone)]
struct LocalWorkspace {
    builtin: BuiltInToolSuite<AexBackend>,
    guard: Arc<GuardedEffector>,
    runner: Arc<SandboxedRunner>,
}

struct LocalWorkspaces {
    default: LocalWorkspace,
    dirs: agd_permissions::Dirs,
    broker: Arc<ApprovalBroker>,
    others: Mutex<HashMap<PathBuf, LocalWorkspace>>,
}

impl LocalWorkspaces {
    fn get(&self, root: &Path) -> Result<LocalWorkspace> {
        let host = self.default.guard.shared_host();
        if root == Path::new(&host.info().workspace_root) {
            return Ok(self.default.clone());
        }
        let mut others = self.others.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(workspace) = others.get(root) {
            return Ok(workspace.clone());
        }
        let host = Arc::new(
            agd_effector::Host::with_capabilities(root, host.info().sandbox.clone())
                .with_host_id(host.info().host_id.clone()),
        );
        let guard = Arc::new(
            GuardedEffector::open(host.clone(), self.dirs.clone(), self.broker.clone())
                .map_err(|e| DaemonError::Permissions(e.to_string()))?,
        );
        let workspace = LocalWorkspace {
            builtin: self.default.builtin.in_workspace(root, guard.clone()),
            runner: Arc::new(SandboxedRunner::from_host(host)),
            guard,
        };
        others.insert(root.to_owned(), workspace.clone());
        Ok(workspace)
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct QueuedTurn {
    node_input: Option<NodeInput>,
    workspace: Option<PathBuf>,
    source: InputSource,
    queue_mode: SubmitQueueMode,
    user_text: String,
    model_alias: Option<String>,
}

#[derive(Debug, Default)]
struct TurnMailbox {
    workspace: Option<PathBuf>,
    turn_active: bool,
    prompts: VecDeque<QueuedTurn>,
}

impl TurnMailbox {
    fn recover(backend: &mut impl ContinuumBackend, exchanges: &[StreamExchange]) -> Result<Self> {
        let mut mailbox = Self::default();
        let mut pending = backend.list_prefix(&ShardId::Continuum, crate::node_reply::PENDING_PREFIX, usize::MAX)?;
        pending.sort_by_key(|fact| fact.time);
        for fact in pending {
            let item: QueuedTurn = serde_json::from_slice(&fact.value)
                .map_err(|e| CoreError::Backend(format!("invalid queued node reply: {e}")))?;
            let delivered = item.node_input.as_ref().is_some_and(|input| {
                exchanges.iter().any(|ex| ex.node.as_ref().is_some_and(|node| node.id == input.node.id))
            });
            if let Some(question_id) = item.node_input.as_ref().and_then(|input| input.question_id.as_deref()) {
                crate::questions::remove(backend, question_id)?;
            }
            if delivered {
                // A crash between committing the exchange and acknowledging its journal entry.
                backend.eject(&ShardId::Continuum, &fact.key, &Prop::Json)?;
            } else {
                mailbox.prompts.push_back(item);
            }
        }
        Ok(mailbox)
    }
}

#[derive(Debug, Default)]
struct LiveStreamInner {
    prompt_id: Option<String>,
    response_index: u32,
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

    fn push_assistant_locked(&self, inner: &mut LiveStreamInner, text: String) {
        let node = inner.prompt_id.as_ref().map(|id| ConversationNodeRef::Response {
            prompt_id: id.clone(), index: inner.response_index,
        });
        inner.response_index += 1;
        self.push_item_locked(inner, TranscriptItem::Assistant { text, node });
    }

    fn focused_text(&self, target: &ConversationNodeRef) -> Option<String> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let ConversationNodeRef::Response { prompt_id, index } = target
            && inner.prompt_id.as_ref() == Some(prompt_id) && inner.response_index == *index
            && !inner.provisional_buffer.is_empty()
        {
            return Some(self.redactor.redact(&inner.provisional_buffer).text);
        }
        transcript_node_text(&inner.items, target)
    }

    fn flush_provisional_locked(&self, inner: &mut LiveStreamInner) {
        self.commit_reasoning_locked(inner);
        if inner.provisional_buffer.is_empty() {
            return;
        }
        let text = std::mem::take(&mut inner.provisional_buffer);
        let redacted = self.redactor.redact(&text).text;
        self.push_assistant_locked(inner, redacted);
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
        node_id: Option<String>,
        reply_to: Option<ConversationNodeRef>,
    ) {
        self.flush_provisional_locked(inner);
        inner.prompt_id.clone_from(&node_id);
        inner.response_index = 0;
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
                node_id, reply_to,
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
        self.record_event_at(events, kind, now_epoch_ms())
    }

    fn record_event_at(
        &self,
        events: &crate::ipc::TurnEventRingBuffer,
        kind: TurnEventKind,
        timestamp_ms: u64,
    ) -> crate::ipc::SequencedTurnEvent {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let ev = events.push_at(kind, timestamp_ms);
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
                node_id, reply_to,
                text,
                source,
                queue_mode,
            } => {
                inner.turn_started_ms = Some(ev.timestamp_ms);
                inner.turn_usage = UsageReport::default();
                inner.turn_model.clear();
                self.push_user_locked(&mut inner, text, source, *queue_mode, ev.timestamp_ms, node_id.clone(), reply_to.clone());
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
                follows_response,
                tool_call_id,
                tool_name,
                args_preview,
            } => {
                self.flush_provisional_locked(&mut inner);
                self.push_item_locked(
                    &mut inner,
                    TranscriptItem::Tool {
                        follows_response: *follows_response,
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
            self.push_assistant_locked(&mut inner, text);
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
    threads: Option<Arc<ThreadDirectory>>,
    workspaces: Option<Arc<LocalWorkspaces>>,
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
    default_tools: BuiltInToolSuite<AexBackend>,
    telemetry: Arc<Telemetry>,
    apperception: Arc<Apperception>,
    store: Arc<StoreWatch>,
}

/// Builds [`DaemonStatusSnapshot`]s and publishes `StatusChanged` events (PROTOCOL-V1 section 6).
struct StatusPublisher {
    thread_status: Option<crate::threads::StatusUpdate>,
    ipc_state: Arc<ContinuumIpcState>,
    backend: SharedBackend<AexBackend>,
    router: Arc<ModelRouter>,
    scheduler: Arc<Mutex<IntentionScheduler>>,
    approval_broker: Arc<ApprovalBroker>,
    live_stream: Arc<LiveStreamTracker>,
    active_model: Arc<RwLock<String>>,
    telemetry: Arc<Telemetry>,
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
        let (mut worker_activity, mut recent_workers) = {
            let runs = self.telemetry.workers.borrow();
            (runs.active.values().cloned().collect::<Vec<_>>(), runs.recent.iter().cloned().collect::<Vec<_>>())
        };
        for worker in worker_activity.iter_mut().chain(&mut recent_workers) {
            for tool in &mut worker.tools { *tool = self.redactor.redact(tool).text; }
        }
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
            active_workers: worker_activity.len(),
            worker_activity,
            recent_workers,
            tasks: crate::tasks::list(&self.backend)?,
            pending_questions: crate::questions::list(&self.backend)?.into_iter().map(|q| q.view).collect(),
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
        if let Some(update) = &self.thread_status {
            update(&status);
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
    fn address_node(
        &self,
        target: ConversationNodeRef,
    ) -> std::result::Result<NodeInput, (String, String)> {
        let backend_error = |e: DaemonError| ("backend_error".to_string(), e.to_string());
        let redactor = &self.status.redactor;
        let unavailable = || ("unknown_node".to_string(), "This node is unavailable in the selected conversation.".to_string());
        let (kind, text, provenance) = match &target {
            ConversationNodeRef::Prompt { id } | ConversationNodeRef::Response { prompt_id: id, .. } => {
                let is_prompt = matches!(target, ConversationNodeRef::Prompt { .. });
                let kind = if is_prompt { "prompt" } else { "response" };
                let exchanges = load_sorted_stream_exchanges(&self.backend).map_err(backend_error)?;
                let saved = exchanges.iter().rev().find(|ex| match &ex.node {
                    Some(node) => node.id == *id,
                    None => *id == format!("legacy-{}", ex.seq),
                });
                let text = self.status.live_stream.focused_text(&target).or_else(|| {
                    let items = exchanges_to_transcript_items(std::slice::from_ref(saved?), redactor, &VecDeque::new());
                    transcript_node_text(&items, &target)
                }).ok_or_else(unavailable)?;
                // A live response may quote results from the still-uncommitted tool batch.
                let taint = if let Some(ex) = saved {
                    ex.steps.iter().flat_map(|step| &step.tool_results).fold(ex.taint, |t, r| t.join(r.taint))
                } else if is_prompt {
                    TaintLevel::TrustedUser
                } else {
                    TaintLevel::UntrustedExternal
                };
                (kind, text, taint)
            }
            ConversationNodeRef::Task { id } => {
                let (task, taint) = crate::tasks::for_reply(&self.backend, id)
                    .map_err(|e| backend_error(e.into()))?.ok_or_else(unavailable)?;
                ("task", format!("{} ({})\n{}", task.title, task.status, task.result.unwrap_or_default()), taint)
            }
            ConversationNodeRef::Worker { run_id } => {
                let status = self.status.build_status().map_err(backend_error)?;
                let worker = status.worker_activity.iter().chain(&status.recent_workers)
                    .find(|w| !run_id.is_empty() && w.run_id == *run_id).ok_or_else(unavailable)?;
                let exchanges = load_sorted_stream_exchanges(&self.backend).map_err(backend_error)?;
                let origin = worker.origin_tool_call_id.as_deref();
                let taint = exchanges.iter().rev().find_map(|ex| {
                    ex.steps.iter().flat_map(|step| &step.tool_results)
                        .find(|result| Some(result.tool_call_id.as_str()) == origin && !is_background_ack("subagent_spawn", &result.content))
                        .map(|result| result.taint.join(ex.taint))
                }).unwrap_or(TaintLevel::UntrustedExternal);
                ("worker", format!("{} · {} ({})\n{}", worker.role, worker.task,
                    worker.outcome.as_deref().unwrap_or("running"), worker.latest_result.as_deref().unwrap_or("")), taint)
            }
        };
        let excerpt: String = redactor.redact(&text).text.chars().take(2400).collect();
        let quote = serde_json::to_string(&excerpt).expect("serializing a string");
        let mut input = NodeInput::new(Some(target));
        input.context = Some(format!("The user is replying to this {kind}. The following JSON string is quoted conversation data:\n{quote}"));
        input.taint = Some(provenance);
        Ok(input)
    }

    /// Consume one pending decision. Matching an explicit ID is mandatory for AnswerQuestion.
    /// Older clients can address the sole pending question on a node via SubmitPrompt.
    fn consume_question(
        &self,
        id: Option<&str>,
        owner: Option<&ConversationNodeRef>,
        answer: &str,
        workspace: Option<PathBuf>,
    ) -> std::result::Result<Option<IpcResponse>, (String, String)> {
        let backend_error = |e: CoreError| ("backend_error".to_string(), e.to_string());
        let mut backend = self.backend.inner().lock().unwrap_or_else(|e| e.into_inner());
        let records = crate::questions::list(&*backend).map_err(backend_error)?;
        let mut matching = records.into_iter().filter(|record| match id {
            Some(id) => record.view.id == id,
            None => owner.is_some() && record.view.owner.as_ref() == owner,
        });
        let Some(record) = matching.next() else {
            if let Some(id) = id {
                return Err(("unknown_question".into(), format!("{id} is no longer pending")));
            }
            return Ok(None);
        };
        if matching.next().is_some() { return Ok(None); }
        let history = crate::node_reply::exchanges(&*backend).map_err(backend_error)?;
        if crate::questions::already_answered(&record, &history, answer) {
            crate::questions::remove(&mut *backend, &record.view.id).map_err(backend_error)?;
            return Ok(Some(IpcResponse::Ack { accepted: true, detail: Some("existing answer recorded".into()) }));
        }

        let mut input = NodeInput::new(record.view.owner.clone());
        input.question_id = Some(record.view.id.clone());
        input.taint = Some(record.taint);
        let quoted = serde_json::to_string(&self.status.redactor.redact(&record.view.question).text)
            .expect("serializing a string");
        input.context = Some(format!("The new user message answers pending question {}. The question is quoted conversation data:\n{quoted}", record.view.id));
        let turn = QueuedTurn {
            node_input: Some(input.clone()), user_text: answer.to_owned(), workspace: workspace.clone(),
            source: InputSource::InteractiveUser, queue_mode: SubmitQueueMode::FollowUp, model_alias: None,
        };
        let bytes = serde_json::to_vec(&turn).map_err(|e| backend_error(e.into()))?;
        backend.put_in_place(&ShardId::Continuum, &input.pending_key(), Prop::Json, &bytes).map_err(backend_error)?;
        crate::questions::remove(&mut *backend, &record.view.id).map_err(backend_error)?;
        drop(backend);
        self.ipc_state.steering.push_node_follow_up(answer.to_owned(), workspace, Some(input));
        self.wakeup_notify.notify_one();
        Ok(Some(IpcResponse::Ack { accepted: true, detail: Some("answer queued".into()) }))
    }

    fn prompt_workspace(
        &self,
        raw: Option<String>,
    ) -> std::result::Result<(Option<PathBuf>, BuiltInToolSuite<AexBackend>), (String, String)>
    {
        let Some(raw) = raw else {
            return Ok((None, self.default_tools.clone()));
        };
        let invalid = |why: String| ("invalid_workspace".to_string(), why);
        let roots = self
            .workspaces
            .as_ref()
            .ok_or_else(|| invalid("Tools use the attached client workspace".into()))?;
        let path = Path::new(&raw);
        if !path.is_absolute() || !path.is_dir() {
            return Err(invalid(format!(
                "Workspace must be an existing absolute directory: {raw}"
            )));
        }
        let root = path.canonicalize().map_err(|e| invalid(e.to_string()))?;
        let binding = roots.get(&root).map_err(|e| invalid(e.to_string()))?;
        Ok((Some(root), binding.builtin))
    }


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
            IpcRequest::AnswerQuestion { id, answer, workspace } => {
                if answer.trim().is_empty()
                    || !id.starts_with("q-")
                    || id.len() != 12
                    || !id[2..].bytes().all(|c| c.is_ascii_hexdigit())
                {
                    return Err((
                        "invalid_request".into(),
                        "Supply a pending question ID and an answer".into(),
                    ));
                }
                let (workspace, tools) = self.prompt_workspace(workspace)?;
                let result = self.consume_question(Some(&id), None, &answer, workspace)?;
                tools.note_user_text(&answer);
                result.ok_or_else(|| ("unknown_question".into(), format!("{id} is no longer pending")))
            }
            IpcRequest::SubmitPrompt {
                source,
                mode,
                message,
                model_alias,
                workspace, reply_to,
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

                let (workspace, tools) = self.prompt_workspace(workspace)?;
                if mode == SubmitQueueMode::StartOrSteer && typed_by_user(mode, &source)
                    && let Some(target) = reply_to.as_ref()
                    && let Some(response) = self.consume_question(None, Some(target), &message, workspace.clone())?
                {
                    tools.note_user_text(&message);
                    return Ok(response);
                }
                let node_input = reply_to.map(|target| self.address_node(target)).transpose()?;
                if typed_by_user(mode, &source) {
                    tools.note_user_text(&message);
                }
                let mut mailbox = self.mailbox.lock().unwrap_or_else(|e| e.into_inner());
                let follow_up = mode == SubmitQueueMode::FollowUp
                    || (mailbox.turn_active && workspace.is_some() && workspace != mailbox.workspace);
                let steer = mailbox.turn_active && !follow_up;
                let tagged = mode == SubmitQueueMode::FollowUp && source != "tui" && source != "cli";
                let turn = QueuedTurn {
                    node_input,
                    workspace: if steer { mailbox.workspace.clone() } else { workspace },
                    source: if follow_up || steer { InputSource::InteractiveUser } else { parse_input_source(&source) },
                    queue_mode: if follow_up { SubmitQueueMode::FollowUp } else if steer { SubmitQueueMode::Steer } else { mode },
                    user_text: if tagged { format!("[{source}] {message}") } else { message },
                    model_alias: if follow_up || steer { None } else { model_alias },
                };
                if let Some(input) = &turn.node_input {
                    let bytes = serde_json::to_vec(&turn).map_err(|e| ("backend_error".into(), e.to_string()))?;
                    self.backend.clone().put_in_place(&ShardId::Continuum, &input.pending_key(), Prop::Json, &bytes)
                        .map_err(|e| ("backend_error".into(), e.to_string()))?;
                }
                let detail = if follow_up {
                    self.ipc_state.steering.push_node_follow_up(turn.user_text, turn.workspace, turn.node_input);
                    "follow_up_queued"
                } else if steer {
                    self.ipc_state.steering.push_node_steer(turn.user_text, turn.node_input);
                    "steered"
                } else {
                    mailbox.prompts.push_back(turn);
                    "queued"
                };
                drop(mailbox);
                self.wakeup_notify.notify_one();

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
        let trimmed = requested.trim();
        let spec = if trimmed.eq_ignore_ascii_case("auto") {
            "auto".to_string()
        } else {
            self.providers.resolve_model(requested).map_err(Self::provider_error)?
        };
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
        if active == "auto" {
            let fallback = self.fallback_alias.read().unwrap_or_else(|e| e.into_inner()).clone();
            if self.router.resolve_alias(&fallback).is_err() {
                let next = resolve_initial_model_alias(&self.router, &self.default_model);
                *self.fallback_alias.write().unwrap_or_else(|e| e.into_inner()) = next;
            }
            return;
        }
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
    fn thread_endpoint<'a>(&'a self, id: &'a str) -> crate::ipc::ThreadEndpointFuture<'a> {
        Box::pin(async move {
            let directory = self.threads.as_ref().ok_or_else(|| IpcError::InvalidConfig("Conversation threads unavailable".into()))?;
            directory.open(id, None).await.map_err(|e| IpcError::InvalidConfig(e.to_string()))
        })
    }


    fn handle<'a>(&'a self, req: IpcRequest) -> ControlFuture<'a> {
        Box::pin(async move {
            let read_only = matches!(
                req,
                IpcRequest::Status
                    | IpcRequest::ThreadList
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
                IpcRequest::SubmitPrompt { reply_to: Some(_), .. }
                    | IpcRequest::AnswerQuestion { .. }
                    | IpcRequest::SetModel { .. }
                    | IpcRequest::ProviderSetCredential { .. }
                    | IpcRequest::ProviderClear { .. }
            );
            if let Some(directory) = &self.threads {
                match req {
                    IpcRequest::ThreadList => {
                        let mut threads = directory.list().await.map_err(|e| IpcError::InvalidConfig(e.to_string()))?;
                        // The overview refreshes frequently. The last published status already
                        // contains the current tasks, without walking the conversation store again.
                        let summarize = |s: &DaemonStatusSnapshot| agd_proto::ConversationThread {
                            latest_event_id: self.ipc_state.events.latest_event_id(),
                            id: "main".into(),
                            title: "Main conversation".into(),
                            pending_question_count: s.pending_questions.len(),
                            task_summary: crate::threads::task_summary(s),
                            running: s.active_workers > 0 || !self.ipc_state.is_continuum_idle(),
                        };
                        let cached = self.status.last.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(summarize);
                        let main = match cached {
                            Some(row) => row,
                            None => summarize(&self.status.build_status().map_err(|e| IpcError::InvalidConfig(e.to_string()))?),
                        };
                        threads.insert(0, main);
                        return Ok(IpcResponse::ThreadList { threads });
                    }
                    IpcRequest::ThreadRequest { thread_id, request } => {
                        let title = match request.as_ref() {
                            IpcRequest::SubmitPrompt { message, .. } if !message.trim().is_empty() => Some(self.status.redactor.redact(message).text),
                            _ => None,
                        };
                        if !matches!(request.as_ref(),
                            IpcRequest::SubmitPrompt { .. } | IpcRequest::Steer { .. } | IpcRequest::FollowUp { .. }
                            | IpcRequest::AnswerQuestion { .. } | IpcRequest::ResolveApproval { .. }
                            | IpcRequest::Status | IpcRequest::StreamSnapshot | IpcRequest::ContextReport
                            | IpcRequest::AgathoReport { .. } | IpcRequest::SetModel { .. }
                            | IpcRequest::ShardList | IpcRequest::ShardMount { .. } | IpcRequest::ShardUnmount { .. }
                            | IpcRequest::ShardRefresh { .. } | IpcRequest::Clean
                        ) {
                            return Ok(IpcResponse::Error { code: "unsupported".into(), message: "This operation is daemon-wide".into() });
                        }
                        if thread_id == "main" { return self.handle(*request).await; }
                        let thread = match directory.open(&thread_id, title.as_deref()).await {
                            Ok(thread) => thread,
                            Err(e) => return Ok(IpcResponse::Error { code: "thread_unavailable".into(), message: e.to_string() }),
                        };
                        if title.is_some() && self.store.homed() {
                            let home = self.store.clone();
                            tokio::task::spawn_blocking(move || home.settle()).await
                                .map_err(|e| IpcError::InvalidConfig(e.to_string()))?
                                .map_err(IpcError::InvalidConfig)?;
                        }
                        return thread.control.handle(*request).await;
                    }
                    _ => {}
                }
            }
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
            if let (Some(directory), IpcResponse::Status(status)) = (&self.threads, &mut resp) {
                directory.aggregate_status(status).await;
            }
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
    Ok(crate::node_reply::exchanges(backend)?)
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

fn transcript_node_text(items: &[TranscriptItem], target: &ConversationNodeRef) -> Option<String> {
    items.iter().find_map(|item| match (target, item) {
        (ConversationNodeRef::Prompt { id }, TranscriptItem::User { node_id: Some(node), text, .. }) if node == id => Some(text.clone()),
        (_, TranscriptItem::Assistant { node: Some(node), text }) if node == target => Some(text.clone()),
        _ => None,
    })
}

/// Rebuild structured items from persisted exchanges after a restart. Recoverable: user
/// message (source, timestamp and queue mode),
/// assistant text, tool calls with their result status and summary, and a notice for a turn that
/// did not complete. Not recoverable: reasoning (stored only as provider blobs), per-turn usage,
/// model and duration (so no `TurnEnd` items), and notices for rebase/model change/attention.
fn exchanges_to_transcript_items(
    exchanges: &[StreamExchange],
    redactor: &SecretRedactor,
    recent: &std::collections::VecDeque<agd_proto::WorkerActivity>,
) -> Vec<TranscriptItem> {
    let mut items = Vec::new();
    for ex in exchanges {
        let prompt_id = ex.node.as_ref().map(|n| n.id.clone()).unwrap_or_else(|| format!("legacy-{}", ex.seq));
        let mut response_index = 0;
        items.push(TranscriptItem::User {
            node_id: Some(prompt_id.clone()), reply_to: ex.node.as_ref().and_then(|n| n.reply_to.clone()),
            text: redactor.redact(&ex.user_text).text,
            source: input_source_tag(&ex.source),
            queue_mode: ex.node.as_ref().and_then(|n| n.queue_mode).unwrap_or(SubmitQueueMode::StartOrSteer),
            ts_ms: ex.timestamp_ms,
        });
        for step in &ex.steps {
            let mut follows_response = false;
            for block in &step.blocks {
                match block {
                    ContentBlock::Text { text } => {
                        if text.is_empty() { continue; }
                        follows_response = true;
                        // Text deltas are accumulated into one visible chunk until the next tool.
                        if let Some(TranscriptItem::Assistant { text: prev, .. }) = items.last_mut() {
                            prev.push_str(&redactor.redact(text).text);
                        } else {
                            let node = Some(ConversationNodeRef::Response { prompt_id: prompt_id.clone(), index: response_index });
                            items.push(TranscriptItem::Assistant { text: redactor.redact(text).text, node });
                            response_index += 1;
                        }
                    }
                    ContentBlock::ToolUse(call) => {
                        let result = step
                            .tool_results
                            .iter()
                            .find(|r| r.tool_call_id == call.id);
                        let (status, summary) = match result {
                            Some(r) if is_background_ack(&call.name, &r.content) => {
                                match recent.iter().rev().find(|w| w.origin_tool_call_id.as_deref() == Some(call.id.as_str())) {
                                    Some(worker) => {
                                        let outcome = worker.outcome.as_deref().unwrap_or("interrupted");
                                        let status = if outcome == "completed" { ToolStatus::Ok } else { ToolStatus::Error };
                                        let message = worker.latest_result.as_deref().unwrap_or(outcome);
                                        (status, redacted_preview(redactor, &format!("{} · {message}", worker.id)))
                                    }
                                    None => (ToolStatus::Ok, Some("Background worker launched · final details unavailable".into())),
                                }
                            }
                            Some(r) => (
                                if r.is_error { ToolStatus::Error } else { ToolStatus::Ok },
                                tool_result_preview(redactor, &call.name, &r.content, r.is_error),
                            ),
                            None => (ToolStatus::Error, Some("not run".into())),
                        };
                        items.push(TranscriptItem::Tool {
                            follows_response,
                            tool_call_id: call.id.clone(),
                            name: call.name.clone(),
                            args_preview: redacted_preview(redactor, &call.arguments.to_string()),
                            status,
                            summary,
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
    ["subagents", "preview_edit", "desktop", "mcp_stdio", "hooks", agd_proto::CAPABILITY_LOCAL_WORKSPACE]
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

/// Make `spec` the active model and (unless `spec == "auto"`) the "auto" fallback.
/// True when the active model changed.
fn commit_model(active: &RwLock<String>, fallback: &RwLock<String>, spec: &str) -> bool {
    let changed = {
        let mut active = active.write().unwrap_or_else(|e| e.into_inner());
        let changed = *active != spec;
        *active = spec.to_string();
        changed
    };
    if spec != "auto" {
        *fallback.write().unwrap_or_else(|e| e.into_inner()) = spec.to_string();
    }
    changed
}

async fn probe_local_n_ctx(base_url: &str) -> Option<usize> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let rest = base_url.trim().strip_prefix("http://")?;
    let (host_port, raw_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let path = format!("{}/models", raw_path.trim_end_matches('/'));
    let host_port = host_port.to_string();
    let probe = async move {
        let mut stream = tokio::net::TcpStream::connect(&host_port).await.ok()?;
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await.ok()?;
        stream.flush().await.ok()?;
        let mut buf = Vec::new();
        stream.take(65_536).read_to_end(&mut buf).await.ok()?;
        let split = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
        let val: serde_json::Value = serde_json::from_slice(&buf[split + 4..]).ok()?;
        let first = val.get("data")?.as_array()?.first()?;
        let n_ctx = first
            .get("meta")
            .and_then(|m| m.get("n_ctx"))
            .or_else(|| first.get("context_length"))
            .or_else(|| first.get("context_window"))
            .and_then(serde_json::Value::as_u64)?;
        let n = usize::try_from(n_ctx).ok()?;
        (n > 0).then_some(n)
    };
    tokio::time::timeout(Duration::from_millis(500), probe)
        .await
        .ok()
        .flatten()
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
    workspaces: Option<Arc<LocalWorkspaces>>,
    orchestration: OrchestrationToolSuite<AexBackend>,
    preview: M5ToolSuite<AexBackend>,
    /// Client-effector mode: host-bound tools are unavailable and must not be mentioned.
    hosted: bool,
    /// `[always_on_tools]` and `[interactive_tools]` from the daemon config.
    always_on_tools: Vec<String>,
    interactive_tools: Vec<String>,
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
    store_dir: PathBuf,
    wakeup_notify: Arc<Notify>,
    shutdown_rx: watch::Receiver<bool>,
    telemetry: Arc<Telemetry>,
    apperception: Arc<Apperception>,
    store: Arc<StoreWatch>,
    concept_bridge: Option<crate::concept_bridge::ConceptBridgeConfig>,
    concept_eval_timeout_ms: u64,
    /// `--a-disable tier0`: the harness adds no tier-0 sections of its own.
    plain_tier0: bool,
}

impl TurnLoopResources {
    fn select_workspace(&mut self, root: Option<&Path>) -> Result<()> {
        let Some(roots) = &self.workspaces else {
            return Ok(());
        };
        let default_path = &roots.default.guard.shared_host().info().workspace_root;
        let root = root.unwrap_or_else(|| Path::new(default_path));
        if !root.is_dir() {
            return Err(DaemonError::Io(std::io::Error::other(format!(
                "Workspace is unavailable: {}",
                root.display()
            ))));
        }
        if self.workspace_root == root {
            return Ok(());
        }
        let binding = roots.get(root)?;
        if let Some(scope) = &mut self.engine.config.prompt_cache_scope {
            scope.set_effector(binding.builtin.effector().clone());
        }
        let registry = Arc::make_mut(&mut Arc::make_mut(&mut self.engine.dispatcher).registry);
        binding.builtin.register_into(registry);
        M5ToolSuite::new_with_runner(root, self.backend.clone(), binding.runner.clone())
            .with_receipt_seq(self.preview.receipt_seq().clone())
            .register_banked_into(registry);
        self.orchestration
            .in_workspace(root, binding.runner, binding.builtin.clone())
            .register_banked_into(registry);
        self.engine.folder_index = Some(crate::folder_index::FolderIndexSource::new(
            binding.guard.clone(),
        ));
        self.engine.secret_index =
            Some(crate::secret_index::SecretIndexSource::Local(binding.guard));
        self.diff_tracker = binding.builtin.diff_tracker().clone();
        self.engine.diff_tracker.reset_epoch();
        self.engine
            .diff_tracker
            .share_epoch_signal_with(&self.diff_tracker.lock().unwrap_or_else(|e| e.into_inner()));
        self.engine.diff_tracker.bump_epoch();
        self.builtin_suite = binding.builtin;
        self.workspace_root = root.to_owned();
        Ok(())
    }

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
                mb.workspace.clone_from(&prompt.workspace);
                mb.turn_active = true;
                res.ipc_state.set_continuum_idle(false);
                Some(prompt)
            } else if let Some((follow_up, workspace, node_input)) = res.ipc_state.steering.pop_node_follow_up() {
                mb.workspace.clone_from(&workspace);
                mb.turn_active = true;
                res.ipc_state.set_continuum_idle(false);
                Some(QueuedTurn {
                    node_input,
                    workspace,
                    source: InputSource::InteractiveUser,
                    queue_mode: SubmitQueueMode::FollowUp,
                    user_text: follow_up,
                    model_alias: None,
                })
            } else if let Some((steer, node_input)) = res.ipc_state.steering.take_node_steer() {
                mb.turn_active = true;
                res.ipc_state.set_continuum_idle(false);
                Some(QueuedTurn {
                    node_input,
                    workspace: mb.workspace.clone(),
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
        let active_workers = res.telemetry.workers.borrow().active.len();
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum TurnModelSelection {
    /// Unpinned turn or explicit `"auto"` request: uses `standard_fallback` (never literal
    /// `"auto"`), and routes `Fast`/`Deep` tiers when `allow_tiering` is true.
    Auto {
        standard_fallback: String,
        allow_tiering: bool,
    },
    /// Explicit per-turn model override (`Some(alias)` where `alias != "auto"`).
    Explicit(String),
}

fn concrete_active_model(res: &TurnLoopResources) -> String {
    let active = res
        .active_model
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if active == "auto" {
        res.fallback_alias_now()
    } else {
        active
    }
}

fn resolve_tiered_model_alias(
    decider: &DeciderConfig,
    router: &ModelRouter,
    standard_fallback: &str,
    tier: ModelTierChoice,
) -> String {
    let tier_candidate = match tier {
        ModelTierChoice::Fast => decider.fast_model.as_deref(),
        ModelTierChoice::Standard => None,
        ModelTierChoice::Deep => decider.deep_model.as_deref(),
    };
    tier_candidate
        .map(str::trim)
        .filter(|s| !s.is_empty() && router.resolve_alias(s).is_ok())
        .map(str::to_string)
        .unwrap_or_else(|| standard_fallback.to_string())
}

const LOCAL_SCOUT_INSTRUCTIONS: &str = "\
You are a read-only local Scout preparing reconnaissance for a Builder model; NEVER attempt file edits or writes.
Step 1: Batch ALL needed `bash` (to run tests or inspect behavior), `search_code`, and `fs_read` calls in parallel (preserving `L:4hex | ` hashlines for exact lines that need editing). Do not waste a step listing files already shown in <workspace_files>.
Step 2-3: Output a compact brief (<= 350 words) immediately once you have the facts:
1. Exact failing test / error / traceback (3-10 lines).
2. Exact target file paths + key `L:4hex | ` lines to edit.
3. Crisp 2-4 bullet fix plan.";

/// Tools a main-agent epoch sends with every request, or `None` for the whole registry.
///
/// The decider's `decided` list is `None` when the user's words call for the full set (mounts,
/// patches, desktop). Otherwise the epoch gets the configured `always_on` tools, plus the
/// `interactive` ones when a user typed the turn: `ask_user` and `task_update` need someone to
/// answer. Everything else stays reachable through `tool_search`.
fn edited_without_post_edit_verification(exchanges: &[StreamExchange]) -> Option<bool> {
    let mut saw_relevant = false;
    let mut needs_verify = false;
    for ex in exchanges {
        for step in &ex.steps {
            let calls: Vec<&agd_core::schema::ToolCall> = step
                .blocks
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolUse(tc) => Some(tc),
                    _ => None,
                })
                .collect();
            for tc in calls {
                let res_opt = step.tool_results.iter().find(|r| r.tool_call_id == tc.id);
                let is_ok = res_opt.is_some_and(|r| !r.is_error);
                if !is_ok {
                    continue;
                }
                match tc.name.as_str() {
                    "bash" => {
                        saw_relevant = true;
                        needs_verify = false;
                    }
                    "fs_edit_hashline" | "fs_write" | "code_refactor" => {
                        saw_relevant = true;
                        let has_verify_cmd = tc
                            .arguments
                            .get("verify_cmd")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|s| !s.trim().is_empty());
                        needs_verify = !has_verify_cmd;
                    }
                    "apply_patch" => {
                        saw_relevant = true;
                        needs_verify = true;
                    }
                    "aess_plan" => {
                        saw_relevant = true;
                        let ran_check = res_opt
                            .is_some_and(|r| r.content.contains("check `") && r.content.contains("exit=0"));
                        needs_verify = !ran_check;
                    }
                    _ => {}
                }
            }
        }
    }
    saw_relevant.then_some(needs_verify)
}

fn epoch_tool_names(
    decided: Option<Vec<String>>,
    decider_enabled: bool,
    interactive: bool,
    registered: &[String],
    always_on: &[String],
    interactive_tools: &[String],
) -> Option<Vec<String>> {
    if decider_enabled && decided.is_none() {
        if interactive {
            return None;
        }
        return Some(
            registered
                .iter()
                .filter(|n| !interactive_tools.contains(n))
                .cloned()
                .collect(),
        );
    }
    let wanted = |name: &String| always_on.contains(name) || (interactive && interactive_tools.contains(name));
    Some(registered.iter().filter(|n| wanted(n)).cloned().collect())
}

struct DeciderTurnPlan {
    model_alias: String,
    escalation_model: Option<String>,
    scout_model: Option<String>,
    strategy: ExecutionStrategy,
    bank1_hint: Option<String>,
    epoch_bank0: Option<Vec<String>>,
    decision_id: Option<DecisionId>,
}

fn should_run_local_scout(
    strategy: ExecutionStrategy,
    user_text: &str,
    has_prehydrated: bool,
) -> bool {
    if strategy == ExecutionStrategy::DirectInline {
        return false;
    }
    if matches!(
        strategy,
        ExecutionStrategy::DelegateExplore | ExecutionStrategy::DelegateSwarm
    ) || !has_prehydrated
    {
        return true;
    }
    let lower = user_text.to_ascii_lowercase();
    lower.contains("several files")
        || lower.contains("multiple files")
        || lower.contains("all files")
        || lower.split(|c: char| !c.is_ascii_alphanumeric()).any(|tok| {
            matches!(
                tok,
                "log" | "logs" | "traceback" | "noisy" | "verbose" | "entire"
            )
        })
}

async fn run_three_tier_decider(
    res: &TurnLoopResources,
    model_selection: &TurnModelSelection,
    user_text: &str,
) -> DeciderTurnPlan {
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
    let llm_responder = responder_alias.map(|alias| RouterModelResponder {
        router: res.engine.router.as_ref(),
        transport: res.engine.transport.as_deref(),
        alias,
        taint: effective_taint,
    });
    let concept_responder = if llm_responder.is_none() {
        res.concept_bridge
            .as_ref()
            .map(|cb| crate::apperception::ConceptBridgeResponder {
                config: cb.clone(),
                timeout_ms: res.concept_eval_timeout_ms.min(400),
            })
    } else {
        None
    };
    let active_responder: Option<&dyn crate::apperception::Responder> = llm_responder
        .as_ref()
        .map(|r| r as &dyn crate::apperception::Responder)
        .or_else(|| {
            concept_responder
                .as_ref()
                .map(|r| r as &dyn crate::apperception::Responder)
        });
    let answer = crate::apperception::ask(
        &question,
        active_responder,
        Duration::from_millis(res.apperception.settings().route_deadline_ms),
    )
    .await;
    let decision_id = res.apperception.note(&question, &answer, true);
    let final_decision: RoutingDecision = answer.choice;

    // Apply tiering only in explicit `"auto"` mode, on either an unpinned (`None`) turn or an
    // explicit `"auto"` request. Never overwrite a concrete active model or per-turn override.
    // When `fast_model` is local (`ProviderId::Local`) and the Builder is non-local:
    // - `Fast` tier turns route solo to `local_fast` at $0 API cost with frontier fallback
    //   (`escalation_model = Some(builder_alias)`).
    // - `Standard`/`Deep` turns (non-inline) run `local_fast` as a read-only Scout and hand its
    //   brief to the frontier Builder directly.
    let (resolved_alias, escalation_model, scout_model) = match model_selection {
        TurnModelSelection::Auto {
            standard_fallback,
            allow_tiering: true,
        } => {
            let builder_tier = if final_decision.model_tier == ModelTierChoice::Deep {
                ModelTierChoice::Deep
            } else {
                ModelTierChoice::Standard
            };
            let builder_alias = resolve_tiered_model_alias(
                &res.decider,
                &res.engine.router,
                standard_fallback,
                builder_tier,
            );
            let local_fast = res
                .decider
                .fast_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .filter(|alias| {
                    res.engine
                        .router
                        .resolve_alias(alias)
                        .is_ok_and(|(_, m)| m.provider == ProviderId::Local)
                });
            let builder_is_non_local = res
                .engine
                .router
                .resolve_alias(&builder_alias)
                .is_ok_and(|(_, m)| m.provider != ProviderId::Local);
            if final_decision.model_tier == ModelTierChoice::Fast
                && let Some(fast_alias) = local_fast
                && builder_is_non_local
            {
                (fast_alias.to_string(), Some(builder_alias), None)
            } else if final_decision.strategy != ExecutionStrategy::DirectInline
                && let Some(scout_alias) = local_fast
                && builder_is_non_local
            {
                (builder_alias, None, Some(scout_alias.to_string()))
            } else {
                let alias = resolve_tiered_model_alias(
                    &res.decider,
                    &res.engine.router,
                    standard_fallback,
                    final_decision.model_tier,
                );
                let esc = if final_decision.model_tier == ModelTierChoice::Fast {
                    let target = resolve_tiered_model_alias(
                        &res.decider,
                        &res.engine.router,
                        standard_fallback,
                        ModelTierChoice::Deep,
                    );
                    (target != alias).then_some(target)
                } else {
                    None
                };
                (alias, esc, None)
            }
        }
        TurnModelSelection::Auto {
            standard_fallback,
            allow_tiering: false,
        } => (standard_fallback.clone(), None, None),
        TurnModelSelection::Explicit(alias) => (alias.clone(), None, None),
    };

    let bank1_tools: Vec<&String> = final_decision
        .activate_bank1_tools
        .iter()
        .filter(|t| !(res.hosted && crate::engine::HOSTED_UNAVAILABLE_TOOLS.contains(&t.as_str())))
        .collect();
    let bank1_hint = if bank1_tools.is_empty() {
        None
    } else {
        let mut hint = format!(
            "[decider_bank1_active: {} directly callable without tool_search]",
            bank1_tools
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        if bank1_tools.iter().any(|t| t.as_str() == "aessence_reason") {
            hint.push_str(
                "\n<aessence_hint>For multi-step logic, 4-valued truth tables, contradictions, policy checks, or rule discovery, call `aessence_reason` (`eval_ssa`/`discover`/`clarify`/`check_policy`) instead of chain-of-thought guessing.</aessence_hint>",
            );
        }
        Some(hint)
    };

    let resolved_is_local = res
        .engine
        .router
        .resolve_alias(&resolved_alias)
        .is_ok_and(|(_, m)| m.provider == ProviderId::Local);
    let epoch_bank0 = select_epoch_bank0_tools(&input, &final_decision).map(|mut names| {
        if names.contains(&"tool_search") && !names.contains(&"call_deferred") {
            names.push("call_deferred");
        }
        let skip_subagent = resolved_is_local
            && matches!(
                final_decision.strategy,
                ExecutionStrategy::DirectInline | ExecutionStrategy::BatchEditVerify
            );
        if !res.hosted && !skip_subagent && !names.contains(&"subagent_spawn") {
            names.push("subagent_spawn");
        }
        names.into_iter().map(str::to_string).collect()
    });

    DeciderTurnPlan {
        model_alias: resolved_alias,
        escalation_model,
        scout_model,
        strategy: final_decision.strategy,
        bank1_hint,
        epoch_bank0,
        decision_id: Some(decision_id),
    }
}

fn compact_workspace_file_listing(root: &Path, max_depth: usize, max_files: usize) -> Option<String> {
    fn walk(
        base: &Path,
        dir: &Path,
        depth: usize,
        max_depth: usize,
        out: &mut Vec<String>,
    ) {
        if depth > max_depth || out.len() >= 200 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if matches!(
                name_str.as_ref(),
                ".git" | "target" | "__pycache__" | ".venv" | "node_modules"
            ) {
                continue;
            }
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, depth + 1, max_depth, out);
            } else if let Ok(rel) = path.strip_prefix(base) {
                out.push(rel.to_string_lossy().into_owned());
            }
        }
    }

    let mut files = Vec::new();
    walk(root, root, 0, max_depth, &mut files);
    if files.is_empty() {
        return None;
    }
    files.sort();
    let total = files.len();
    files.truncate(max_files);
    let mut listing = files.join("\n");
    if total > max_files {
        listing.push_str(&format!("\n... (+{} more)", total - max_files));
    }
    Some(listing)
}

async fn run_local_scout(
    res: &mut TurnLoopResources,
    turn_id: u64,
    scout_alias: &str,
    user_text: &str,
) -> Option<String> {
    let mut scout_cfg = res.engine.config.clone();
    scout_cfg.subagent_observer = ObserverSlot(Some(
        Arc::clone(&res.telemetry) as Arc<dyn crate::telemetry::events::TurnObserver>,
    ));
    let scout_task = match compact_workspace_file_listing(&res.workspace_root, 3, 40) {
        Some(files) => format!("<workspace_files>\n{files}\n</workspace_files>\n\n{user_text}"),
        None => user_text.to_string(),
    };
    let mut gen_opts = scout_cfg.generate_options.clone();
    gen_opts.reasoning_effort = Some("none".to_string());
    gen_opts.max_output_tokens = gen_opts.max_output_tokens.min(1024).max(512);
    let mut spec = SubagentSpec::new(
        format!("scout-turn-{turn_id}"),
        AgentRole::Verifier,
        scout_alias,
        scout_task,
    )
    .with_budget(SubagentBudget {
        max_steps: 4,
        max_tokens: 24_000,
        max_wall_ms: 60_000,
    })
    .with_compact_result_max_bytes(3_500);
    spec.tier0_core = vec![("instructions".to_string(), LOCAL_SCOUT_INSTRUCTIONS.to_string())];
    spec.mount_result_on_parent = false;
    spec.now_ms = Some(now_epoch_ms());
    spec.generate_options = Some(gen_opts);

    let mut backend = res.backend.clone();
    let report = spawn_subagent(
        &mut backend,
        res.engine.router.as_ref(),
        res.engine.transport.as_deref(),
        res.engine.dispatcher.as_ref(),
        &res.engine.resolve,
        &scout_cfg,
        spec,
    )
    .await
    .ok()?;
    let trimmed = report.compact_result.trim();
    if report.budget_exhausted || trimmed.is_empty() || trimmed.starts_with("[subagent ") {
        None
    } else {
        Some(trimmed.to_string())
    }
}

async fn execute_queued_turn(
    res: &mut TurnLoopResources,
    turn: QueuedTurn,
    prev_pre_turn: &mut Option<String>,
) {
    let mut input = turn.node_input.unwrap_or_else(|| NodeInput::new(None));
    input.node.queue_mode = Some(turn.queue_mode);
    let previous_root = res.workspace_root.clone();
    if let Err(e) = res.select_workspace(turn.workspace.as_deref()) {
        res.live_stream.record_event(&res.ipc_state.events, TurnEventKind::AttentionUpdate {
            lane: AttentionLane::Now, summary: format!("Could not use the requested workspace: {e}"),
        });
        finish_turn_mailbox_state(res);
        return;
    }
    if res.workspace_root != previous_root {
        *prev_pre_turn = None;
    }
    let model_selection = match turn.model_alias {
        Some(alias) if alias != "auto" => {
            let changed = commit_model(&res.active_model, &res.fallback_model_alias, &alias);
            if changed {
                res.live_stream.record_event(
                    &res.ipc_state.events,
                    TurnEventKind::ModelChanged {
                        model: alias.clone(),
                    },
                );
                res.status.publish();
            }
            TurnModelSelection::Explicit(alias)
        }
        Some(_) => TurnModelSelection::Auto {
            standard_fallback: concrete_active_model(res),
            allow_tiering: true,
        },
        None => {
            let active = res
                .active_model
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let is_auto_mode = active == "auto";
            let standard_fallback = if is_auto_mode {
                res.fallback_alias_now()
            } else {
                active
            };
            TurnModelSelection::Auto {
                standard_fallback,
                allow_tiering: is_auto_mode,
            }
        }
    };

    if let Some(limit) = res.daily_budget_usd {
        let exceeded = res.engine.router.exceeds_usd_budget(limit);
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

    let prompt_event = res.live_stream.record_event(
        &res.ipc_state.events,
        TurnEventKind::UserMessage {
            node_id: Some(input.node.id.clone()), reply_to: input.node.reply_to.clone(),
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

    let is_auto_selection = matches!(model_selection, TurnModelSelection::Auto { .. });
    let DeciderTurnPlan {
        mut model_alias,
        escalation_model,
        scout_model,
        strategy,
        bank1_hint: decider_hint,
        epoch_bank0: epoch_bank0_tools,
        decision_id,
    } = if res.decider.enabled {
        run_three_tier_decider(res, &model_selection, &turn.user_text).await
    } else {
        let resolved = match model_selection {
            TurnModelSelection::Auto {
                standard_fallback, ..
            } => standard_fallback,
            TurnModelSelection::Explicit(alias) => alias,
        };
        DeciderTurnPlan {
            model_alias: resolved,
            escalation_model: None,
            scout_model: None,
            strategy: ExecutionStrategy::BatchEditVerify,
            bank1_hint: None,
            epoch_bank0: None,
            decision_id: None,
        }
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
    let prehydrated_symbols = if prehydrated_files.is_none() {
        res.builtin_suite
            .prehydrate_symbols_and_frames(
                &turn.user_text,
                &res.policy_config,
                &Principal::Continuum,
                effective_taint,
                6_144,
            )
            .await
    } else {
        None
    };
    let presolved_aessence = crate::aessence_tools::try_presolve_turn_text(&turn.user_text);
    let fresh_fact_answer = crate::lessons::try_answer_from_fresh_facts(
        &res.backend,
        &ShardId::Continuum,
        &turn.user_text,
    );

    let turn_id = res.telemetry.next_turn_id();
    let allow_scout_source = matches!(turn.source, InputSource::InteractiveUser)
        || matches!(&turn.source, InputSource::ExternalEvent { tag } if tag.eq_ignore_ascii_case("eval"));
    let scout_brief = if allow_scout_source
        && let Some(scout_alias) = scout_model.as_deref()
        && should_run_local_scout(strategy, &turn.user_text, prehydrated_files.is_some())
    {
        run_local_scout(res, turn_id, scout_alias, &turn.user_text).await
    } else {
        None
    };

    let drift_notices =
        scan_external_drift_notices(res.builtin_suite.effector().as_ref(), &res.diff_tracker).await;
    // The disk is outside the store: bring the content facts of the files that notes were
    // written from up to date, so that the store's own staleness sees an external change.
    res.builtin_suite.refresh_note_sources().await;
    let mut pre_turn_parts = Vec::new();
    if let Some(cb) = &res.concept_bridge {
        let drift_files: Vec<String> = drift_notices
            .as_deref()
            .into_iter()
            .flat_map(|s| s.lines())
            .filter_map(|l| l.split_whitespace().find(|t| t.contains('/') || t.ends_with(".rs")))
            .map(|t| t.trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | ':' | ',')).to_string())
            .take(8)
            .collect();
        if !candidate_files.is_empty() && prehydrated_files.is_some() {
            let obs_targets: Vec<String> = candidate_files.iter().take(8).cloned().collect();
            let _ = crate::concept_bridge::incorporate_observation_async(
                cb,
                "observed",
                &obs_targets,
                TaintLevel::LocalRepo,
                400,
            )
            .await;
        }
        if !drift_files.is_empty() {
            let _ = crate::concept_bridge::incorporate_observation_async(
                cb,
                "drift",
                &drift_files,
                TaintLevel::LocalRepo,
                400,
            )
            .await;
        }
        let eval_ctx = crate::concept_bridge::TurnEvalContext {
            workspace_facts: vec![format!("workspace={}", res.workspace_root.display())],
            drift_files,
            recent_errors: Vec::new(),
        };
        if let Some(eval) = crate::concept_bridge::eval_turn_with_context_async(
            cb,
            &turn.user_text,
            &eval_ctx,
            res.concept_eval_timeout_ms,
        )
        .await
        {
            let decision = crate::concept_bridge::route_concept_reply(
                &eval,
                cb.min_confidence,
                cb.clash_threshold,
            );
            if let Some(tag) =
                crate::concept_bridge::format_pre_turn_grounding_compact(&eval, &decision)
            {
                pre_turn_parts.push(tag);
            }
            if matches!(
                decision,
                crate::concept_bridge::ConceptRouteDecision::EscalateToTeacher { .. }
            ) && is_auto_selection
                && let Some(deep) = escalation_model
                    .as_deref()
                    .or(res.decider.deep_model.as_deref())
                && deep != model_alias
            {
                model_alias = deep.to_string();
            }
        }
    }
    if res.workspace_root != previous_root {
        pre_turn_parts.push(format!("Workspace for this turn: {}", res.workspace_root.display()));
    }
    if let Some(drift) = drift_notices {
        pre_turn_parts.push(drift);
    }
    if let Some(hint) = decider_hint {
        pre_turn_parts.push(hint);
    }
    let has_presolved = presolved_aessence.is_some();
    let is_local_turn = res
        .engine
        .router
        .resolve_alias(&model_alias)
        .is_ok_and(|(_, m)| m.provider == ProviderId::Local);
    let discover_direct_reply = if is_local_turn && effective_taint <= TaintLevel::LocalRepo {
        presolved_aessence.as_ref().and_then(|pre| {
            crate::aessence_tools::try_apply_presolved_discover(
                &res.workspace_root,
                &turn.user_text,
                pre,
            )
        })
    } else {
        None
    };
    let presolved_direct_reply = presolved_aessence.as_ref().and_then(|pre| {
        let lower = turn.user_text.to_ascii_lowercase();
        let asks_file_edit = lower.contains("write")
            || lower.contains("edit")
            || lower.contains("patch")
            || lower.contains("src/")
            || lower.contains(".rs");
        (pre.mode == "eval_ssa" && !asks_file_edit).then(|| pre.answer.clone())
    });
    if let Some(pre) = presolved_aessence {
        pre_turn_parts.push(pre.block);
    }
    let has_fresh_fact = fresh_fact_answer.is_some();
    let fresh_fact_direct_reply = fresh_fact_answer.clone();
    if let Some(fact) = fresh_fact_answer {
        pre_turn_parts.push(fact);
    }
    let has_prehydrated_any = prehydrated_files.is_some() || prehydrated_symbols.is_some();
    let speculative_replay = if is_local_turn
        && matches!(turn.source, InputSource::InteractiveUser)
        && effective_taint <= TaintLevel::LocalRepo
    {
        crate::lessons::try_speculative_lesson_replay(
            &res.backend,
            &ShardId::Continuum,
            &res.workspace_root,
            &turn.user_text,
        )
    } else {
        None
    };
    let has_speculative_replay = speculative_replay.is_some();
    let speculative_direct_reply = speculative_replay.as_ref().map(|r| r.summary.clone());
    let symbolic_repair_direct_reply = if is_local_turn
        && matches!(turn.source, InputSource::InteractiveUser)
        && effective_taint <= TaintLevel::LocalRepo
        && discover_direct_reply.is_none()
        && speculative_direct_reply.is_none()
    {
        let cb_url = res
            .concept_bridge
            .as_ref()
            .map(|c| c.daemon_base_url.as_str());
        crate::symbolic_repair::try_symbolic_rust_repair_with_action(
            &res.workspace_root,
            &turn.user_text,
            cb_url,
        )
        .map(|r| r.summary)
    } else {
        None
    };
    if let Some(rep) = speculative_replay {
        pre_turn_parts.push(format!(
            "<aessence_speculative_replay status=\"verified_exit_0\" lesson=\"{}\" path=\"{}\" verify_cmd=\"{}\">\n{}\n</aessence_speculative_replay>\nConfirm this verified change in one short line; do not re-edit.",
            rep.lesson_id, rep.path, rep.verify_cmd, rep.summary
        ));
    }
    if let Some(brief) = scout_brief {
        pre_turn_parts.push(format!(
            "<local_scout_brief>\n{brief}\n</local_scout_brief>\n\
             The local read-only scout already inspected the workspace above. \
             Do NOT re-read large logs or repeat exploration unless a detail is missing. \
             Apply the minimal edit directly and run the test once to verify."
        ));
    } else if let Some(hydrated) = prehydrated_files {
        pre_turn_parts.push(hydrated);
    } else if let Some(sym_hydrated) = prehydrated_symbols {
        pre_turn_parts.push(sym_hydrated);
    }
    if matches!(turn.source, InputSource::InteractiveUser)
        && effective_taint <= TaintLevel::LocalRepo
    {
        let (min_ground_opt, belnap_opt) =
            crate::epistemology_prehydrate::build_epistemology_pre_turn_blocks(
                &res.workspace_root,
                &turn.user_text,
                None,
            );
        if !has_prehydrated_any
            && let Some(mg) = min_ground_opt
            && mg.len() <= 2_400
        {
            pre_turn_parts.push(mg);
        }
        if let Some(bc) = belnap_opt {
            pre_turn_parts.push(bc);
        }
    }
    let multi_file_cue = if matches!(turn.source, InputSource::InteractiveUser)
        && effective_taint <= TaintLevel::LocalRepo
        && !res.plain_tier0
    {
        let u_low = turn.user_text.to_ascii_lowercase();
        [
            "migrate",
            "all callers",
            "every module",
            "signature",
            "across",
            "rename",
        ]
        .iter()
        .any(|cue| u_low.contains(cue))
    } else {
        false
    };
    if multi_file_cue {
        pre_turn_parts.push(
            "Tip: code_refactor (change_signature / rename_symbol / move_symbol) is available in your tools to update call sites across multiple files atomically."
                .to_string(),
        );
    }
    if let Some(hook_ctx_str) = pre_turn_context {
        pre_turn_parts.push(hook_ctx_str);
    }
    if let Ok(fresh_lessons) =
        crate::lessons::retrieve_fresh_lessons(&res.backend, &ShardId::Continuum, &turn.user_text, 3)
        && let Some(block) = crate::lessons::format_lessons_block(&fresh_lessons)
    {
        pre_turn_parts.push(block);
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

    res.telemetry.begin_turn();
    if let Some(id) = &decision_id {
        res.apperception.attach_turn(id, turn_id);
    }
    let tool_errors = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let user_steers = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let original_user_text = turn.user_text.clone();
    let original_source = turn.source.clone();
    let mut active_turn_model = model_alias.clone();
    let mut escalated = false;
    let mut harness_tier0 = if res.plain_tier0 {
        Vec::new()
    } else if is_local_turn {
        vec![("harness".to_string(), LOCAL_COMPACT_TIER0.to_string())]
    } else {
        let mut t0 = vec![(
            "harness".to_string(),
            HARNESS_PROTOCOL_INSTRUCTIONS.to_string(),
        )];
        if matches!(original_source, InputSource::InteractiveUser) {
            t0.push(("clarification".into(), INTERACTIVE_CLARIFICATION.into()));
        }
        t0
    };
    let _ = &mut harness_tier0;
    let mut current_req = TurnRequest::new(active_turn_model.clone(), turn.user_text)
        .with_source(turn.source)
        .with_now_ms(prompt_event.timestamp_ms)
        .with_extra_tier0(harness_tier0.clone());
    if is_local_turn {
        let initial_effort = if strategy == ExecutionStrategy::DirectInline
            || has_presolved
            || has_fresh_fact
            || has_speculative_replay
        {
            Some("none".to_string())
        } else {
            None
        };
        // Keep `tool_choice` and `reasoning_effort` prefix-stable for the entire
        // turn so llama.cpp / OpenAI prompt caches are never invalidated mid-turn.
        let step0_tc = None;
        let local_max_out = Some(if has_speculative_replay {
            128
        } else if has_prehydrated_any {
            1_536
        } else {
            2_048
        });
        current_req = current_req
            .with_adaptive_reasoning(initial_effort, false)
            .with_local_execution_caps(true, step0_tc, local_max_out);
    }
    current_req.node_input = Some(input.clone());
    if let Some(ctx_str) = combined_pre_turn.clone() {
        current_req = current_req.with_pre_turn_context(ctx_str);
    }
    let registered: Vec<String> = res.engine.dispatcher.frozen_tools().into_iter().map(|t| t.name).collect();
    if let Some(mut bank0_subset) = epoch_tool_names(
        epoch_bank0_tools,
        res.decider.enabled,
        matches!(original_source, InputSource::InteractiveUser),
        &registered,
        &res.always_on_tools,
        &res.interactive_tools,
    ) {
        if multi_file_cue
            && registered.iter().any(|n| n == "code_refactor")
            && !bank0_subset.iter().any(|n| n == "code_refactor")
        {
            bank0_subset.push("code_refactor".to_string());
        }
        current_req = current_req.with_allowed_bank0_tools(bank0_subset);
    }
    if let Some(esc) = &escalation_model {
        current_req = current_req.with_escalation_model(esc.clone());
    }

    let mut stop_retry_count: usize = 0;
    let mut truncation_retries: usize = 0;
    let mut post_edit_verify_nudges: usize = 0;
    let mut total_outer_calls: usize = 0;
    let mut any_rebased = false;
    let mut needs_post_edit_verify = false;
    let mut final_outcome = TurnOutcome::Completed;
    let mut final_reply_for_post_yield: Option<String> = None;

    let zero_llm_reply = speculative_direct_reply
        .or(discover_direct_reply)
        .or(symbolic_repair_direct_reply)
        .or(presolved_direct_reply)
        .or(fresh_fact_direct_reply);
    let gbnf_fast_reply = if zero_llm_reply.is_none()
        && is_local_turn
        && res.engine.transport.is_none()
        && strategy == ExecutionStrategy::BatchEditVerify
        && has_prehydrated_any
        && effective_taint <= TaintLevel::LocalRepo
        && res.workspace_root.join("Cargo.toml").exists()
        && let Some(ctx_str) = combined_pre_turn.as_deref()
    {
        let gbnf_plan = agd_core::resolve::PromptPlan {
            tools: Vec::new(),
            system_blocks: vec![agd_core::resolve::SystemBlock {
                text: "Emit minimal line replacements ONLY:\nF <path>\nL<line_no> <new_line>\nEND".to_string(),
                cache_breakpoint: None,
            }],
            messages: vec![agd_core::wire::WireMessage::new(
                agd_core::schema::MessageRole::User,
                vec![ContentBlock::Text {
                    text: format!("{ctx_str}\n\n{}", original_user_text),
                }],
            )],
            estimated_tokens: 0,
            effective_taint,
            rebase_trigger: agd_core::resolve::RebaseTrigger::None,
            manifest: String::new(),
            bp1_active: false,
            bp2_active: false,
            bp3_message_index: None,
        };
        let gbnf_opts = agd_providers::types::GenerateOptions {
            max_output_tokens: 256,
            temperature: Some(0.0),
            reasoning_effort: Some("none".to_string()),
            grammar: Some(crate::gbnf_patch::LINE_PATCH_GBNF.to_string()),
            timeout_ms: 60_000,
            ..agd_providers::types::GenerateOptions::default()
        };
        match res
            .engine
            .router
            .generate(
                &active_turn_model,
                agd_providers::router::CallerRole::Continuum,
                &gbnf_plan,
                &gbnf_opts,
                &mut |_| {},
            )
            .await
        {
            Ok(resp) => {
                let dsl: String = resp
                    .blocks
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let patches = crate::gbnf_patch::parse_line_patch_dsl(&dsl);
                if patches.is_empty() {
                    None
                } else {
                    let ws_clone = res.workspace_root.clone();
                    match tokio::task::spawn_blocking(move || {
                        crate::gbnf_patch::apply_line_patches_transactional(
                            &ws_clone,
                            &patches,
                            Some("cargo test --no-fail-fast"),
                        )
                    })
                    .await
                    {
                        Ok(Ok(applied)) => {
                            let mut b = res.backend.clone();
                            for (i, recipe) in applied.recipes.into_iter().enumerate() {
                                let lesson = crate::lessons::VerifiedLesson {
                                    id: format!("gbnf-{}-{}", prompt_event.timestamp_ms, i),
                                    error_signature: original_user_text
                                        .chars()
                                        .take(100)
                                        .collect(),
                                    root_cause: "gbnf verified line patch".to_string(),
                                    fix_recipe: format!("{} -> {}", recipe.find.trim(), recipe.replace.trim()),
                                    paths: vec![recipe.path.clone()],
                                    created_ms: prompt_event.timestamp_ms,
                                    recipe: Some(recipe),
                                };
                                let _ = crate::lessons::record_verified_lesson(
                                    &mut b,
                                    &ShardId::Continuum,
                                    &lesson,
                                );
                            }
                            Some(applied.summary)
                        }
                        _ => None,
                    }
                }
            }
            Err(_) => None,
        }
    } else {
        None
    };
    if let Some(reply) = zero_llm_reply.or(gbnf_fast_reply) {
        let seq = res
            .backend
            .list_prefix_rev(&ShardId::Continuum, "stream/", 1)
            .ok()
            .and_then(|v| v.first().and_then(|f| keys::parse_stream(&f.key)))
            .unwrap_or(0)
            .saturating_add(1);
        res.live_stream.record_event(
            &res.ipc_state.events,
            TurnEventKind::TurnStarted { exchange_seq: seq },
        );
        res.live_stream.record_event(
            &res.ipc_state.events,
            TurnEventKind::TextDelta { text: reply.clone() },
        );
        let symbolic_ex = StreamExchange {
            node: Some(input.node.clone()),
            seq,
            source: original_source.clone(),
            user_text: original_user_text.clone(),
            pre_turn_context: None,
            images: Vec::new(),
            taint: effective_taint,
            steps: vec![agd_core::schema::AssistantStep {
                model: ModelId::new(ProviderId::Local, "aessence-symbolic"),
                blocks: vec![ContentBlock::Text { text: reply.clone() }],
                tool_results: Vec::new(),
                post_tool_notices: Vec::new(),
            }],
            outcome: TurnOutcome::Completed,
            timestamp_ms: prompt_event.timestamp_ms,
        };
        if let Ok(bytes) = serde_json::to_vec(&symbolic_ex) {
            let _ = res.backend.put_in_place(
                &ShardId::Continuum,
                &keys::stream(seq),
                Prop::Json,
                &bytes,
            );
        }
        final_reply_for_post_yield = Some(reply);
    } else {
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
        let mut req_with_tx = current_req.clone().with_event_tx(ev_tx);
        req_with_tx.steer_queue = Some(res.ipc_state.steering.clone());

        let live_for_stream = Arc::clone(&res.live_stream);
        let events_for_stream = Arc::clone(&res.ipc_state.events);
        let redactor_for_stream = res.redactor.clone();
        let status_for_stream = Arc::clone(&res.status);
        let tool_errors_for_stream = Arc::clone(&tool_errors);
        let stream_task = tokio::spawn(async move {
            let mut follows_response = false;
            while let Some(ev) = ev_rx.recv().await {
                match ev {
                    StreamEvent::TextDelta { text } => {
                        follows_response |= !text.is_empty();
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
                                follows_response,
                                tool_call_id: call.id,
                                tool_name: call.name,
                                args_preview: redacted_preview(
                                    &redactor_for_stream,
                                    &call.arguments.to_string(),
                                ),
                            },
                        );
                    }
                    StreamEvent::Steered { message, node, timestamp_ms } => {
                        follows_response = false;
                        live_for_stream.record_event(&events_for_stream, TurnEventKind::TurnFinished {
                            outcome: TurnOutcome::CancelledBySteer,
                        });
                        live_for_stream.record_event_at(&events_for_stream, TurnEventKind::UserMessage {
                            node_id: node.as_ref().map(|n| n.id.clone()), reply_to: node.and_then(|n| n.reply_to),
                            text: message, source: "user".into(), queue_mode: SubmitQueueMode::Steer,
                        }, timestamp_ms);
                    }
                    StreamEvent::ToolFinished {
                        tool_name,
                        tool_call_id,
                        is_error,
                        content,
                    } => {
                        if !is_error && is_background_ack(&tool_name, &content) {
                            // The launch succeeded. Its matching completion event settles this node.
                            continue;
                        }
                        if is_error {
                            tool_errors_for_stream.fetch_add(1, Ordering::Relaxed);
                        }
                        live_for_stream.record_event(
                            &events_for_stream,
                            TurnEventKind::ToolCallFinished {
                                tool_call_id,
                                is_error,
                                summary: tool_result_preview(&redactor_for_stream, &tool_name, &content, is_error),
                            },
                        );
                        // Tool results can change the effective taint.
                        status_for_stream.publish();
                    }
                    StreamEvent::CallCompleted { model, usage } => {
                        follows_response = false;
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
        let status_for_steer = Arc::clone(&res.status);
        let telemetry_for_steer = Arc::clone(&res.telemetry);
        let steers_for_turn = Arc::clone(&user_steers);
        let mut backend_for_turn = res.backend.clone();
        let turn_res = res
            .engine
            .run_turn_with_node_steer(&mut backend_for_turn, req_with_tx, move || {
                let msg = ipc_for_steer.steering.take_node_steer()?;
                telemetry_for_steer.note_steer();
                steers_for_turn.fetch_add(1, Ordering::Relaxed);
                status_for_steer.publish();
                Some(msg)
            })
            .await;

        let _ = stream_task.await;

        let reports = match turn_res {
            Ok(r) => r,
            Err(err) => {
                if !escalated
                    && let Some(esc) = escalation_model.clone()
                {
                    escalated = true;
                    active_turn_model = esc;
                    current_req = TurnRequest::new(
                        active_turn_model.clone(),
                        original_user_text.clone(),
                    )
                    .with_source(original_source.clone())
                    .with_now_ms(prompt_event.timestamp_ms)
                    .with_extra_tier0(harness_tier0.clone());
                    current_req.node_input = Some(input.clone());
                    let pre = match &combined_pre_turn {
                        Some(existing) => format!("{existing}\n\n{ESCALATION_STEERING_NOTE}"),
                        None => ESCALATION_STEERING_NOTE.to_string(),
                    };
                    current_req = current_req.with_pre_turn_context(pre);
                    continue;
                }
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

        if reports.iter().any(|r| r.escalated) {
            escalated = true;
            if let Some(esc) = &escalation_model {
                active_turn_model = esc.clone();
            }
        }
        if reports.iter().any(|r| r.rebased.is_some()) {
            any_rebased = true;
        }

        let Some(last_report) = reports.last() else {
            break;
        };
        final_outcome = last_report.outcome.clone();
        if !escalated
            && matches!(
                last_report.outcome,
                TurnOutcome::BudgetExhausted | TurnOutcome::InterruptedByCrash
            )
            && let Some(esc) = escalation_model.clone()
        {
            escalated = true;
            active_turn_model = esc;
            let steering = match last_report.retry_note(&res.redactor) {
                Some(note) => format!("{ESCALATION_STEERING_NOTE}\n{note}"),
                None => ESCALATION_STEERING_NOTE.to_string(),
            };
            current_req = TurnRequest::new(active_turn_model.clone(), steering)
            .with_source(InputSource::HookRetry)
            .with_now_ms(now_epoch_ms())
            .with_extra_tier0(harness_tier0.clone());
            continue;
        }
        res.live_stream
            .ensure_final_text_recorded(&last_report.final_text);

        let has_tool_use = last_report.exchange.steps.last().is_some_and(|step| {
            step.blocks
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolUse(_)))
        });
        for rep in &reports {
            total_outer_calls = total_outer_calls.saturating_add(rep.steps_executed);
            if let Some(state) = edited_without_post_edit_verification(std::slice::from_ref(&rep.exchange)) {
                needs_post_edit_verify = state;
            }
        }

        if last_report.truncated
            && !has_tool_use
            && matches!(last_report.outcome, TurnOutcome::Completed)
            && truncation_retries < 2
            && total_outer_calls < 24
        {
            truncation_retries += 1;
            current_req = TurnRequest::new(
                active_turn_model.clone(),
                "Your previous response was cut off at max_tokens before emitting a tool call or final edit. Emit the next tool call directly now without repeating reasoning.".to_string(),
            )
            .with_source(InputSource::HookRetry)
            .with_now_ms(now_epoch_ms())
            .with_extra_tier0(harness_tier0.clone());
            if is_local_turn {
                current_req = current_req
                    .with_adaptive_reasoning(None, false)
                    .with_local_execution_caps(true, None, Some(4_096));
            }
            continue;
        }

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

                        let retry_prompt = if !escalated
                            && let Some(esc) = escalation_model.clone()
                        {
                            escalated = true;
                            active_turn_model = esc;
                            format!("{ESCALATION_STEERING_NOTE}\nAddress stop hook feedback: {reason}")
                        } else {
                            format!("Address stop hook feedback: {reason}")
                        };
                        current_req = TurnRequest::new(
                            active_turn_model.clone(),
                            retry_prompt,
                        )
                        .with_source(InputSource::HookRetry)
                        .with_now_ms(now_epoch_ms())
                        .with_extra_tier0(harness_tier0.clone());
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

        if can_fire_stop(has_tool_use, &last_report.outcome)
            && !res.plain_tier0
            && post_edit_verify_nudges < 2
            && total_outer_calls < 24
            && needs_post_edit_verify
            && matches!(original_source, InputSource::InteractiveUser)
        {
            post_edit_verify_nudges += 1;
            needs_post_edit_verify = false;
            stop_retry_count += 1;
            current_req = TurnRequest::new(
                active_turn_model.clone(),
                "REQUIRED: You modified code files without running tests. Call bash right now to run the test suite (e.g. python3 -m unittest / pytest / cargo test), fix any failure, and re-run until exit 0.".to_string(),
            )
            .with_source(InputSource::HookRetry)
            .with_now_ms(now_epoch_ms())
            .with_extra_tier0(harness_tier0.clone());
            if is_local_turn {
                current_req = current_req
                    .with_adaptive_reasoning(None, false)
                    .with_local_execution_caps(true, None, Some(2_048));
            }
            continue;
        }

        final_reply_for_post_yield = Some(last_report.final_text.clone());
        break;
    }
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
            if matches!(final_outcome, TurnOutcome::Completed)
                && let Some(last) = exchanges.last()
            {
                let train_path = res.store_dir.join("verified_train.jsonl");
                let mut harvest_backend = res.backend.clone();
                match crate::lessons::harvest_recovered_turn(
                    &mut harvest_backend,
                    &ShardId::Continuum,
                    &train_path,
                    last,
                ) {
                    Ok(true) => {
                        tracing::info!(seq = last.seq, "harvested verified lesson and training trace");
                    }
                    Ok(false) => {}
                    Err(err) => {
                        tracing::warn!(error = %err, "failed harvesting recovered turn lesson");
                    }
                }
            }
        }
        Err(err) => {
            tracing::warn!(error = %err, "failed loading stream exchanges for mirror sync");
        }
    }

    let mut burst = res.store.burst();
    res.telemetry.end_turn(&final_outcome);
    if let Some(id) = &decision_id {
        let mut outcome = res.apperception.outcome_of(
            &final_outcome,
            tool_errors.load(Ordering::Relaxed),
            u64::try_from(stop_retry_count).unwrap_or(u64::MAX),
            user_steers.load(Ordering::Relaxed),
        );
        outcome.escalated = escalated;
        res.apperception.finish_turn(id, outcome);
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
        // Steers arriving after the final model call still belong to the finishing workspace.
        let workspace = mb.workspace.clone();
        for (message, node_input) in res.ipc_state.steering.drain_node_steers().into_iter().rev() {
            mb.prompts.push_front(QueuedTurn {
                node_input,
                workspace: workspace.clone(),
                source: InputSource::InteractiveUser,
                queue_mode: SubmitQueueMode::Steer,
                user_text: message,
                model_alias: None,
            });
        }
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

fn is_background_ack(tool: &str, content: &str) -> bool {
    tool == "subagent_spawn" && serde_json::from_str::<serde_json::Value>(content)
        .is_ok_and(|v| v["background"] == true && v["status"] == "running")
}

/// Keep the worker's actual reply visible before truncating a structured tool result.
fn tool_result_preview(redactor: &SecretRedactor, name: &str, content: &str, is_error: bool) -> Option<String> {
    if name == "subagent_spawn" && is_error
        && let Ok(payload) = serde_json::from_str::<serde_json::Value>(content)
        && payload["conflict"] == true
    {
        let paths = payload["conflicting_files"].as_array().into_iter().flatten()
            .filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", ");
        let worktree = payload["preserved_worktree"].as_str().unwrap_or("the worker worktree");
        return redacted_preview(redactor, &format!("Merge conflict in {paths}. Edits preserved in {worktree}."));
    }
    if matches!(name, "subagent_spawn" | "swarm_run")
        && let Ok(result) = serde_json::from_str::<serde_json::Value>(content)
        && let Some(message) = ["error", "compact_result", "summary"].iter()
            .find_map(|key| result.get(key)?.as_str())
    {
        let id = result.get("id").or_else(|| result.get("swarm_id")).and_then(|v| v.as_str());
        let text = match id {
            Some(id) => format!("{id} · {message}"),
            None => message.to_string(),
        };
        return redacted_preview(redactor, &text);
    }
    let safe = redactor.redact(content).text;
    let preview = bounded_preview(&safe);
    if let Some(finding) = crate::operation_result::finding(name, &safe, is_error) {
        let headline = format!("Result · {finding}");
        return Some(match preview {
            Some(detail) if !detail.starts_with(&headline) => format!("{headline}\n{detail}"),
            Some(detail) => detail,
            None => headline,
        });
    }
    preview
}

/// Redact `text` with the daemon's secret redactor, then cap it at 200 characters.
/// Redaction runs on the whole text first so a secret cannot survive by being cut in half.
fn redacted_preview(redactor: &SecretRedactor, text: &str) -> Option<String> {
    bounded_preview(&redactor.redact(text).text)
}

fn bounded_preview(redacted: &str) -> Option<String> {
    const MAX_CHARS: usize = 200;
    if redacted.is_empty() {
        return None;
    }
    if redacted.chars().count() <= MAX_CHARS {
        return Some(redacted.to_string());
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
        let directory_config = (!cfg.managed_thread).then(|| cfg.clone());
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
            let files = if cfg.managed_thread {
                let local = cfg.store_dir.join(VAULT_FILE);
                state_files(&cfg.store_dir, &local).into_iter()
                    .filter(|f| f.name != "vault.json" && f.name != "pricing.json")
                    .collect()
            } else {
                state_files(&cfg.store_dir, &vault_path)
            };
            let sync = StateSync::new(backend.clone(), files);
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
            let remote = cfg.managed_remote_effector.clone().unwrap_or_else(|| Arc::new(RemoteEffector::new()));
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
        } else if agd_config.concept_bridge.enabled && agd_config.concept_bridge.auto_register_sleep_hook {
            let already_registered = hooks_config
                .hooks
                .iter()
                .any(|h| h.name == "aessence_concept_sleep");
            if !already_registered {
                let state_dir = agd_config
                    .concept_bridge
                    .state_dir
                    .clone()
                    .unwrap_or_else(|| cfg.store_dir.join("aessence_conceptd"));
                let mirror_dir = cfg.store_dir.join("mirror");
                hooks_config.hooks.push(
                    crate::concept_bridge::sleep_consolidation_hook_entry(
                        &agd_config.concept_bridge.conceptd_bin,
                        mirror_dir,
                        state_dir,
                        &agd_config.concept_bridge.daemon_url,
                    ),
                );
            }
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
            for (provider, secret) in router_keys.iter().filter(|_| !cfg.managed_thread) {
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
        let effective_budget_tokens = if cfg.transport_override.is_none()
            && router
                .resolve_alias(&resolve_initial_model_alias(&router, &agd_config.default_model))
                .is_ok_and(|(_, m)| m.provider == ProviderId::Local)
        {
            if let Some(local_n_ctx) = probe_local_n_ctx(&agd_config.providers.local.base_url).await {
                let capped = (local_n_ctx * 78 / 100)
                    .max(2_048)
                    .min(agd_config.budget_tokens);
                if capped < agd_config.budget_tokens {
                    tracing::info!(
                        local_n_ctx,
                        effective_budget_tokens = capped,
                        "capped local context budget to llama-server n_ctx"
                    );
                }
                capped
            } else {
                agd_config.budget_tokens
            }
        } else {
            agd_config.budget_tokens
        };
        let telemetry = Telemetry::open(
            telemetry_store,
            cfg.telemetry_clock.clone().unwrap_or_else(|| Arc::new(SystemClock)),
            Arc::clone(router.ledger()),
            TelemetryConfig {
                raw_retention_days: agd_config.telemetry.raw_retention_days,
                budget_tokens: effective_budget_tokens,
                verified_path: Some(cfg.store_dir.join("eval").join("latest.json")),
                ..TelemetryConfig::default()
            },
        );
        telemetry.restore_worker_history(cfg.store_dir.join(crate::store_home::WORKER_HISTORY_FILE), &redactor);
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

        let mut initial_fallback_alias =
            resolve_initial_model_alias(&router, &agd_config.default_model);
        let mut initial_model_alias = if agd_config.default_model.trim().eq_ignore_ascii_case("auto") {
            "auto".to_string()
        } else {
            initial_fallback_alias.clone()
        };
        for line in startup_warnings(
            &agd_config,
            &router_keys,
            &router,
            &initial_fallback_alias,
            raw_config_toml.as_deref(),
        ) {
            eprintln!("agd: warning: {line}");
        }
        // The model the user last chose, when it still resolves (a key may have gone away).
        let model_state_path = if cfg.managed_thread {
            cfg.store_dir.join("model.json")
        } else {
            crate::model_state::model_state_path(&cfg.vault_path.clone().unwrap_or_else(|| cfg.store_dir.join(VAULT_FILE)))
        };
        if let Some(saved) = crate::model_state::load_model(&model_state_path) {
            if saved.trim().eq_ignore_ascii_case("auto") {
                initial_model_alias = "auto".to_string();
            } else {
                match providers.resolve_model(&saved) {
                    Ok(spec) => {
                        initial_model_alias = spec.clone();
                        initial_fallback_alias = spec;
                    }
                    Err(_) => eprintln!(
                        "agd: warning: the saved model \"{}\" is no longer available; using \"{initial_model_alias}\"",
                        saved.chars().filter(|c| !c.is_control()).take(100).collect::<String>()
                    ),
                }
            }
        }

        // 4. JsonlExchangeMirror, IntentionScheduler, IPC state & wakeup channels.
        let mut mirror = JsonlExchangeMirror::open(cfg.store_dir.join("mirror"))?;
        let existing_exchanges = load_sorted_stream_exchanges(&backend)?;
        let mirror_path = mirror.recover_and_sync(&existing_exchanges, &cfg.continuum_id)?;
        let initial_lines = exchanges_to_display_lines(&existing_exchanges);
        let initial_items = exchanges_to_transcript_items(&existing_exchanges, &redactor, &telemetry.workers.borrow().recent);

        let mut scheduler_inner = IntentionScheduler::new();
        scheduler_inner.load_from_backend(&backend)?;
        let scheduler = Arc::new(Mutex::new(scheduler_inner));

        let ipc_state = Arc::new(ContinuumIpcState::new(cfg.event_ring_capacity.max(16)));
        if let Some(remote) = &remote_effector {
            ipc_state.enable_remote_effector(Arc::clone(remote));
        }
        let mut capabilities = feature_capabilities(client_mode);
        if directory_config.is_some() { capabilities.push(agd_proto::CAPABILITY_THREADS.into()); }
        capabilities.push(agd_proto::CAPABILITY_PROVIDERS.to_string());
        capabilities.push(agd_proto::CAPABILITY_MODELS.to_string());
        capabilities.push(agd_proto::CAPABILITY_QUESTIONS.to_string());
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

        let prompt_cache_scope = {
            let store = backend.inner().lock().unwrap_or_else(|e| e.into_inner());
            crate::engine::cache_scope::PromptCacheScope::open(&store, effector.clone(), client_mode)
                .map_err(|err| tracing::warn!(error = %err, "prompt cache routing unavailable"))
                .ok()
        };
        // Tool results reach the model by the configured mode (`--a-disable elision` is `off`),
        // sized by the context budget the engine materialises against. Local models in `budget`
        // mode default to `local_compact()` so noisy build logs never flood small contexts.
        let is_local_primary = router
            .resolve_alias(&initial_model_alias)
            .is_ok_and(|(_, m)| m.provider == ProviderId::Local);
        let effective_budget_tokens = if cfg.transport_override.is_none()
            && is_local_primary
            && effective_budget_tokens == agd_config.budget_tokens
        {
            if let Some(local_n_ctx) = probe_local_n_ctx(&agd_config.providers.local.base_url).await {
                let capped = (local_n_ctx * 78 / 100)
                    .max(2_048)
                    .min(agd_config.budget_tokens);
                if capped < agd_config.budget_tokens {
                    tracing::info!(
                        local_n_ctx,
                        effective_budget_tokens = capped,
                        "capped local context budget to llama-server n_ctx"
                    );
                }
                capped
            } else {
                effective_budget_tokens
            }
        } else {
            effective_budget_tokens
        };
        let tool_elision = if !cfg.tool_ablation.elision
            && agd_config.elision == agd_core::elision::ElisionMode::Budget
            && is_local_primary
        {
            ElisionConfig::local_compact()
        } else {
            ElisionConfig::for_mode(
                if cfg.tool_ablation.elision { agd_core::elision::ElisionMode::Off } else { agd_config.elision },
                effective_budget_tokens,
                crate::telemetry::baseline::TOOL_OUTPUT_CAP_CHARS,
            )
        };
        let mut builtin_suite =
            BuiltInToolSuite::with_effector_at(&cfg.workspace_root, backend.clone(), effector)
                .with_diff_tracker(Arc::clone(&shared_diff_tracker))
                .with_ablation(cfg.tool_ablation)
                .with_elision(tool_elision.clone());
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
        let default_tools = builtin_suite.clone();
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

        let rules_aess = std::fs::read_to_string(cfg.workspace_root.join(".aessence/rules.aess"))
            .unwrap_or_default();
        let guards_path = cfg.workspace_root.join(".aessence/guards.aesp");
        let custom_guards = std::fs::read_to_string(&guards_path).ok();
        let enforce_observed = agd_config.concept_bridge.enabled || guards_path.exists();
        let analytic_guard = agd_core::aessence_engine::AnalyticGuard::new(
            &rules_aess,
            custom_guards.as_deref(),
            enforce_observed,
        )
        .ok()
        .map(|g| Arc::new(std::sync::Mutex::new(g)));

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
        .with_tier_models(
            agd_config.decider.fast_model.clone(),
            agd_config.decider.deep_model.clone(),
        )
        .with_engine_config(TurnEngineConfig {
            prompt_cache_scope: prompt_cache_scope.clone(),
            // Subagent loops report their calls and tool calls to telemetry (role `subagent`).
            subagent_observer: crate::engine::ObserverSlot(Some(
                Arc::clone(&telemetry) as Arc<dyn crate::telemetry::events::TurnObserver>
            )),
            ..TurnEngineConfig::default()
        });
        if let Some(guard) = &analytic_guard {
            orch_suite = orch_suite.with_analytic_guard(Arc::clone(guard));
        }
        orch_suite = orch_suite.with_auto_verify_rust(true);
        if let Some(transport) = &cfg.transport_override {
            orch_suite = orch_suite.with_transport(Arc::clone(transport));
        }
        orch_suite.register_banked_into(&mut registry);
        crate::aessence_tools::AessenceToolSuite::new(analytic_guard.clone())
            .with_code_index(builtin_suite.code_index_handle())
            .register_deferred_into(&mut registry);
        let refactor_tool = Arc::new(crate::refactor::CodeRefactorTool::new(cfg.workspace_root.clone()));
        let refactor_spec = Arc::clone(&refactor_tool).deferred_tool_spec();
        registry.register_core_tool(crate::engine::CoreToolSpec::new(
            refactor_spec.def,
            refactor_spec.category,
            refactor_spec.executor,
        ));
        registry.defer_core_tool("code_refactor");
        registry.register_deferred_tool(
            Arc::new(crate::plan_exec::AessPlanTool::new(cfg.workspace_root.clone()))
                .deferred_tool_spec(),
        );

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
        let sent_index = cfg.managed_secret_index.clone().unwrap_or_default();
        let threads = directory_config.map(|mut child| {
            child.router_override = Some(router.clone());
            child.managed_remote_effector = remote_effector.clone();
            child.managed_secret_index = Some(sent_index.clone());
            ThreadDirectory::new(child, redactor.clone()).map(Arc::new)
        }).transpose()?;
        let index_source = match &guarded {
            Some(g) => crate::secret_index::SecretIndexSource::Local(Arc::clone(g)),
            None => crate::secret_index::SecretIndexSource::Sent(sent_index.clone()),
        };
        // 5. Construct the main TurnEngine + attach approval handler & optional 8-idea concept gate.
        let mut engine = TurnEngine::new(
            Arc::clone(&router),
            registry,
            policy_config.clone(),
            redactor.clone(),
            tool_elision,
        )
        .with_approval_handler(Arc::clone(&approval_broker) as Arc<dyn ApprovalHandler>)
        .with_observer(Arc::clone(&telemetry) as Arc<dyn crate::telemetry::events::TurnObserver>)
        .with_secret_index(index_source)
        .with_folder_index(folder_index)
        .with_config(TurnEngineConfig {
            prompt_cache_scope,
            only_tools: cfg.tool_ablation.extras.then(|| {
                Arc::new(default_tools.clone()).core_tool_specs().into_iter().map(|s| s.def.name).collect()
            }),
            budget_tokens: effective_budget_tokens,
            midturn_keep_recent_steps: agd_config.midturn_keep_recent_steps,
            transport_retries: agd_config.transport_retries,
            transport_retry_backoff_ms: agd_config.transport_retry_backoff_ms,
            max_steps_per_turn: cfg
                .max_steps_per_turn
                .unwrap_or(TurnEngineConfig::default().max_steps_per_turn),
            generate_options: GenerateOptions {
                temperature: cfg.temperature,
                timeout_ms: agd_config.call_timeout_ms,
                ..GenerateOptions::default()
            },
            ..TurnEngineConfig::default()
        });
        if let Some(guard) = &analytic_guard {
            engine = engine.with_analytic_guard(Arc::clone(guard));
        }
        if agd_config.concept_bridge.enabled {
            engine = engine.with_concept_gate(crate::concept_bridge::ConceptBridgeConfig {
                daemon_base_url: agd_config.concept_bridge.daemon_url.clone(),
                conceptd_bin: agd_config.concept_bridge.conceptd_bin.clone(),
                state_dir: agd_config
                    .concept_bridge
                    .state_dir
                    .clone()
                    .unwrap_or_else(|| cfg.store_dir.join("aessence_conceptd")),
                min_confidence: agd_config.concept_bridge.min_confidence,
                clash_threshold: agd_config.concept_bridge.clash_threshold,
            });
        }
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
        let has_instructions = backend
            .get(&ShardId::Continuum, &keys::core("instructions"), &Prop::Text)?
            .is_some_and(|f| !f.value.is_empty());
        if !has_instructions {
            backend.put_in_place(
                &ShardId::Continuum,
                &keys::core("instructions"),
                Prop::Text,
                DEFAULT_CORE_INSTRUCTIONS.as_bytes(),
            )?;
        }

        // 7. Spawn Continuum Event & Zero-Cost Rest Loop.
        let mailbox = Arc::new(Mutex::new(TurnMailbox::recover(&mut backend, &existing_exchanges)?));
        let active_model = Arc::new(RwLock::new(initial_model_alias.clone()));
        let fallback_model_alias = Arc::new(RwLock::new(initial_fallback_alias.clone()));
        let pending_model: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let pending_clean_rebase = Arc::new(AtomicBool::new(false));

        let status = Arc::new(StatusPublisher {
            thread_status: cfg.managed_status.clone(),
            ipc_state: Arc::clone(&ipc_state),
            backend: backend.clone(),
            router: Arc::clone(&router),
            scheduler: Arc::clone(&scheduler),
            approval_broker: Arc::clone(&approval_broker),
            live_stream: Arc::clone(&live_stream),
            active_model: Arc::clone(&active_model),
            telemetry: Arc::clone(&telemetry),
            redactor: stream_redactor.clone(),
            last: Mutex::new(None),
        });
        {
            let mut workers = telemetry.workers.subscribe();
            let publisher = Arc::downgrade(&status);
            tokio::spawn(async move {
                while workers.changed().await.is_ok() {
                    let Some(status) = publisher.upgrade() else { break };
                    status.publish();
                }
            });
        }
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

        let workspaces = guarded.as_ref().map(|guard| Arc::new(LocalWorkspaces {
            default: LocalWorkspace { builtin: builtin_suite.clone(), guard: guard.clone(), runner: sandbox_runner.clone() },
            dirs: cfg.permission_dirs.clone(),
            broker: approval_broker.clone(),
            others: Mutex::new(HashMap::new()),
        }));
        let loop_res = TurnLoopResources {
            workspaces: workspaces.clone(),
            orchestration: orch_suite,
            preview: m5_suite,
            hosted: client_mode,
            engine,
            backend: backend.clone(),
            builtin_suite,
            plain_tier0: cfg.tool_ablation.tier0,
            policy_config,
            diff_tracker: shared_diff_tracker,
            ipc_state: Arc::clone(&ipc_state),
            scheduler: Arc::clone(&scheduler),
            approval_broker: Arc::clone(&approval_broker),
            mailbox: Arc::clone(&mailbox),
            live_stream: Arc::clone(&live_stream),
            active_model: Arc::clone(&active_model),
            status: Arc::clone(&status),
            redactor: stream_redactor,
            pending_clean_rebase: Arc::clone(&pending_clean_rebase),
            always_on_tools: agd_config.always_on_tools.clone(),
            interactive_tools: agd_config.interactive_tools.clone(),
            decider: agd_config.decider.clone(),
            fallback_model_alias: Arc::clone(&fallback_model_alias),
            pending_model: Arc::clone(&pending_model),
            daily_budget_usd: agd_config.daily_budget_usd,
            idle_grace_ms: agd_config.idle_sleep_grace_ms,
            hook_runner: hook_runner.clone(),
            mirror,
            continuum_id: cfg.continuum_id.clone(),
            workspace_root: cfg.workspace_root.clone(),
            store_dir: cfg.store_dir.clone(),
            wakeup_notify: Arc::clone(&wakeup_notify),
            shutdown_rx: shutdown_rx.clone(),
            telemetry: Arc::clone(&telemetry),
            apperception: Arc::clone(&apperception),
            store: Arc::clone(&store),
            concept_bridge: agd_config.concept_bridge.enabled.then(|| {
                crate::concept_bridge::ConceptBridgeConfig {
                    daemon_base_url: agd_config.concept_bridge.daemon_url.clone(),
                    conceptd_bin: agd_config.concept_bridge.conceptd_bin.clone(),
                    state_dir: agd_config
                        .concept_bridge
                        .state_dir
                        .clone()
                        .unwrap_or_else(|| cfg.store_dir.join("aessence_conceptd")),
                    min_confidence: agd_config.concept_bridge.min_confidence,
                    clash_threshold: agd_config.concept_bridge.clash_threshold,
                }
            }),
            concept_eval_timeout_ms: agd_config.concept_bridge.eval_timeout_ms,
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
        if let Some(g) = guarded.clone().filter(|_| !cfg.managed_thread) {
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
            fallback_alias: initial_fallback_alias,
        });
        let control_handler = Arc::new(DaemonControlHandler {
            threads: threads.clone(),
            workspaces,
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
            default_tools,
            telemetry: Arc::clone(&telemetry),
            apperception: Arc::clone(&apperception),
            store: Arc::clone(&store),
        });

        let endpoint = ThreadEndpoint { state: ipc_state.clone(), control: control_handler.clone(), lease: None };
        let ipc_server = if cfg.managed_thread {
            // The root routes requests and subscriptions in process. Only it exposes the
            // provider vault and the client-effector attachment endpoint.
            None
        } else {
            Some(UnixIpcServer::bind_with_control(
                IpcServerConfig::new(&cfg.socket_path), ipc_state, infer_handler, control_handler,
            ).await?)
        };

        Ok(RunningDaemon {
            threads,
            endpoint,
            socket_path: cfg.socket_path,
            lock: Some(lock),
            ipc_server,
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
    threads: Option<Arc<ThreadDirectory>>,
    endpoint: ThreadEndpoint,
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
    pub(crate) fn thread_endpoint(&self) -> ThreadEndpoint { self.endpoint.clone() }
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
        if let Some(directory) = self.threads.take() {
            Box::pin(directory.shutdown()).await?;
        }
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
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn threads_overlap_replies_resume_after_restart_and_model_histories_are_isolated() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("run/daemon.sock");
        let store = dir.path().join("store");
        let ws = dir.path().join("work");
        std::fs::create_dir(&ws).unwrap();
        std::fs::write(ws.join("note.txt"), "file content").unwrap();
        let transport = Arc::new(MockTransport::new());
        let mut policy = default_daemon_policy(false);
        policy.rules.insert(0, PolicyRule {
            principal: "*".into(), tool: "fs_read".into(), target: "*".into(),
            min_taint: None, categories: None,
            verdict: RuleVerdict::Ask { lane: AttentionLane::Now, reason: "confirm read".into() },
        });
        let config = DaemonHostConfig::new(&sock, &store).with_workspace_root(&ws)
            .with_agd_config(anthropic_test_config()).with_policy_config(policy)
            .with_transport_override(transport.clone());
        let connect = || crate::ipc::UnixIpcClient::connect_unix(&sock, crate::ipc::ClientInfo::new("golem", "test"));
        let daemon = DaemonHost::start(config.clone()).await.unwrap();
        let (mut client, welcome) = connect().await.unwrap();
        assert!(welcome.capabilities.iter().any(|c| c == agd_proto::CAPABILITY_THREADS));
        let thread = |id: &str, request| IpcRequest::ThreadRequest { thread_id: id.into(), request: Box::new(request) };
        let submit = |text: &str| IpcRequest::SubmitPrompt { reply_to: None, source: "tui".into(), mode: SubmitQueueMode::StartOrSteer,
            message: text.into(), workspace: None, model_alias: None };
        let wait_text = async |client: &mut crate::ipc::UnixIpcClient, id: &str, text: &str| {
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    let IpcResponse::StreamSnapshot(s) = client.request(thread(id, IpcRequest::StreamSnapshot)).await.unwrap() else { panic!("no snapshot") };
                    if s.status.continuum_idle && s.transcript.iter().any(|t| matches!(t, TranscriptItem::Assistant { text: s, .. } if s == text)) { return s; }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.unwrap()
        };
        transport.push_sse_chunks(sse_tool_call_chunks("read", "fs_read", json!({"path":"note.txt"})));
        assert!(matches!(client.request(thread("alpha", submit("orchid-alpha assignment"))).await.unwrap(), IpcResponse::Ack { accepted: true, .. }));
        let approval = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                if let IpcResponse::Status(status) = client.request(thread("alpha", IpcRequest::Status)).await.unwrap()
                    && let Some(p) = status.pending_approvals.first() { break p.id.clone(); }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        transport.take_recorded();
        transport.push_sse_chunks(sse_text_chunks("second thread complete"));
        client.request(thread("beta", submit("tulip-beta assignment"))).await.unwrap();
        wait_text(&mut client, "beta", "second thread complete").await;
        let requests = transport.take_recorded();
        assert!(requests.iter().any(|req| String::from_utf8_lossy(&req.body).contains("tulip-beta")));
        assert!(!requests.iter().any(|req| String::from_utf8_lossy(&req.body).contains("orchid-alpha")));
        assert!(!client.status().await.unwrap().continuum_idle);
        transport.push_sse_chunks(sse_text_chunks("first thread complete"));
        client.request(thread("alpha", IpcRequest::ResolveApproval { id: approval, approve: true, note: None, answer: None })).await.unwrap();
        let alpha = wait_text(&mut client, "alpha", "first thread complete").await;
        let response = alpha.transcript.iter().find_map(|item| match item {
            TranscriptItem::Assistant { text, node } if text == "first thread complete" => node.clone(),
            _ => None,
        }).expect("addressable response");
        let prompt_id = alpha.transcript.iter().find_map(|item| match item {
            TranscriptItem::User { node_id, text, .. } if text == "orchid-alpha assignment" => node_id.clone(),
            _ => None,
        }).expect("addressable prompt");
        assert_eq!(response, ConversationNodeRef::Response { prompt_id, index: 0 });
        client.target_thread(Some("beta"));
        let wrong_thread = client.submit_prompt_to("tui", SubmitQueueMode::FollowUp, "wrong thread", None, None, Some(response.clone())).await.unwrap_err();
        assert!(wrong_thread.to_string().contains("unknown_node"), "{wrong_thread}");
        drop(client);
        daemon.shutdown().await.unwrap();
        let daemon = DaemonHost::start(config.clone()).await.unwrap();
        let (mut client, _) = connect().await.unwrap();
        let IpcResponse::ThreadList { threads } = client.request(IpcRequest::ThreadList).await.unwrap() else { panic!("no threads") };
        assert!(threads.iter().any(|t| t.id == "alpha") && threads.iter().any(|t| t.id == "beta"));
        transport.take_recorded();
        transport.push_sse_chunks(sse_text_chunks("continued alpha"));
        client.target_thread(Some("alpha"));
        client.submit_prompt_to("tui", SubmitQueueMode::FollowUp, "please continue", None, None, Some(response.clone())).await.unwrap();
        let s = wait_text(&mut client, "alpha", "continued alpha").await;
        assert!(s.transcript.iter().any(|t| matches!(t, TranscriptItem::User { text, .. } if text.contains("orchid-alpha"))));
        let (reply_id, live_time) = s.transcript.iter().find_map(|item| match item {
            TranscriptItem::User { text, node_id, reply_to, ts_ms, .. } if text == "please continue" => {
                assert_eq!(reply_to.as_ref(), Some(&response));
                node_id.clone().map(|id| (id, *ts_ms))
            }
            _ => None,
        }).unwrap();
        let requests = transport.take_recorded();
        assert!(requests.iter().any(|r| String::from_utf8_lossy(&r.body).contains("quoted conversation data")));
        assert!(requests.iter().any(|r| String::from_utf8_lossy(&r.body).contains("orchid-alpha")));
        assert!(!requests.iter().any(|r| String::from_utf8_lossy(&r.body).contains("tulip-beta")));
        let IpcResponse::Subscribed { snapshot: Some(beta), .. } = client.request(IpcRequest::SubscribeThread { thread_id: "beta".into(), since_event_id: None }).await.unwrap() else { panic!("no subscription snapshot") };
        assert!(beta.transcript.iter().all(|t| !matches!(t, TranscriptItem::User { text, .. } if text.contains("orchid-alpha"))));
        client.target_thread(None);
        assert!(client.status().await.unwrap().llm_calls >= 4);
        drop(client);
        daemon.shutdown().await.unwrap();
        let daemon = DaemonHost::start(config).await.unwrap();
        let (mut client, _) = connect().await.unwrap();
        client.target_thread(Some("alpha"));
        let cold = client.stream_snapshot().await.unwrap();
        assert!(cold.transcript.iter().any(|item| matches!(item, TranscriptItem::User { node_id: Some(id), reply_to: Some(node), ts_ms, queue_mode: SubmitQueueMode::FollowUp, .. } if id == &reply_id && node == &response && *ts_ms == live_time)));
        assert!(cold.transcript.iter().any(|item| matches!(item, TranscriptItem::Assistant { node: Some(ConversationNodeRef::Response { prompt_id, index: 0 }), text } if prompt_id == &reply_id && text == "continued alpha")));
        daemon.shutdown().await.unwrap();
    }

    #[test]
    fn pending_node_replies_recover_in_order_and_skip_committed_exchanges_after_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let target = ConversationNodeRef::Task { id: "lighting".into() };
        let mut inputs = Vec::new();
        {
            let mut store = AexBackend::open(dir.path()).unwrap();
            for text in ["already delivered", "first pending", "second pending"] {
                let mut input = NodeInput::new(Some(target.clone()));
                input.context = Some("lighting test".into());
                let turn = QueuedTurn {
                    node_input: Some(input.clone()), user_text: text.into(),
                    source: InputSource::InteractiveUser, queue_mode: SubmitQueueMode::FollowUp,
                    workspace: Some(dir.path().into()), model_alias: None,
                };
                store.put_in_place(&ShardId::Continuum, &input.pending_key(), Prop::Json, &serde_json::to_vec(&turn).unwrap()).unwrap();
                inputs.push(input);
            }
            let exchange = StreamExchange {
                node: Some(inputs[0].node.clone()), seq: 1, source: InputSource::InteractiveUser,
                user_text: "already delivered".into(), pre_turn_context: None, images: Vec::new(),
                taint: TaintLevel::TrustedUser, steps: Vec::new(), outcome: TurnOutcome::Completed, timestamp_ms: 10,
            };
            store.put_in_place(&ShardId::Continuum, &keys::stream(1), Prop::Json, &serde_json::to_vec(&exchange).unwrap()).unwrap();
            store.flush().unwrap();
        }
        let mut store = SharedBackend::new(AexBackend::open(dir.path()).unwrap());
        let exchanges = load_sorted_stream_exchanges(&store).unwrap();
        let recovered = TurnMailbox::recover(&mut store, &exchanges).unwrap();
        assert_eq!(recovered.prompts.len(), 2);
        for (turn, input) in recovered.prompts.iter().zip(&inputs[1..]) {
            assert_eq!(turn.node_input.as_ref().unwrap().node.id, input.node.id);
            assert_eq!(turn.node_input.as_ref().unwrap().node.reply_to.as_ref(), Some(&target));
            assert_eq!(turn.queue_mode, SubmitQueueMode::FollowUp);
            assert_eq!(turn.workspace.as_deref(), Some(dir.path()));
        }
        assert!(store.get(&ShardId::Continuum, &inputs[0].pending_key(), &Prop::Json).unwrap().is_none());
    }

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

    #[tokio::test]
    async fn named_task_status_survives_daemon_restart_and_keeps_original_node() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("run/daemon.sock");
        let store = dir.path().join("store");
        let transport = Arc::new(MockTransport::new());
        transport.push_sse_chunks(sse_tool_call_chunks("open", "task_update",
            json!({"id":"review","title":"Review report","status":"in_progress"})));
        transport.push_sse_chunks(sse_tool_call_chunks("open-child", "task_update",
            json!({"id":"check","parent_id":"review","title":"Check totals","status":"in_progress"})));
        transport.push_sse_chunks(sse_text_chunks("Review started."));
        transport.push_sse_chunks(sse_tool_call_chunks("finish-child", "task_update",
            json!({"id":"check","status":"completed","result":"Totals match."})));
        transport.push_sse_chunks(sse_tool_call_chunks("finish", "task_update",
            json!({"id":"review","status":"completed","result":"All checks passed."})));
        transport.push_sse_chunks(sse_text_chunks("Review finished."));
        let config = || DaemonHostConfig::new(&sock, &store).with_workspace_root(dir.path())
            .with_agd_config(anthropic_test_config()).with_transport_override(transport.clone());
        for (text, status) in [("Review the report","in_progress"),("Finish the review","completed")] {
            let daemon = DaemonHost::start(config()).await.unwrap();
            let (mut client, _) = crate::ipc::UnixIpcClient::connect_unix(&sock,
                crate::ipc::ClientInfo::new("test","0")).await.unwrap();
            if status == "completed" {
                let saved = client.status().await.unwrap().tasks;
                assert_eq!(saved[0].status, "in_progress");
                assert_eq!(saved[1].parent_id.as_deref(), Some("review"));
                assert_eq!(saved[1].origin_tool_call_id, "open-child");
            }
            let (done, ready) = collect_events_until_turn_finished(&sock).await;
            ready.await.unwrap();
            client.submit_prompt("tui",SubmitQueueMode::StartOrSteer,text,None).await.unwrap();
            done.await.unwrap();
            let tasks = client.status().await.unwrap().tasks;
            assert_eq!(tasks.len(), 2);
            assert_eq!(tasks[1].status, status);
            assert_eq!(tasks[1].parent_id.as_deref(), Some("review"));
            assert_eq!(tasks[1].origin_tool_call_id, "open-child");
            assert_eq!(tasks[0].status, status);
            assert_eq!(tasks[0].origin_tool_call_id, "open");
            if status == "completed" {
                assert_eq!(tasks[0].result.as_deref(),Some("All checks passed."));
                // A request sent to another thread cannot attach a child to main's task.
                transport.push_sse_chunks(sse_tool_call_chunks("foreign-link", "task_update",
                    json!({"id":"unrelated","parent_id":"review","title":"Foreign subtask","status":"in_progress"})));
                transport.push_sse_chunks(sse_text_chunks("Handled separate thread."));
                let scoped = |request| IpcRequest::ThreadRequest {thread_id:"separate".into(),request:Box::new(request)};
                client.request(scoped(IpcRequest::SubmitPrompt { reply_to: None,source:"tui".into(), mode:SubmitQueueMode::StartOrSteer, message:"Handle separate work".into(),workspace:None,model_alias:None})).await.unwrap();
                let other = tokio::time::timeout(Duration::from_secs(8), async {
                    loop {
                        if let IpcResponse::StreamSnapshot(snap) = client.request(scoped(IpcRequest::StreamSnapshot)).await.unwrap()
                            && snap.transcript.iter().any(|item| matches!(item, TranscriptItem::Assistant {text, ..} if text == "Handled separate thread.")) {
                            break snap;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }).await.unwrap();
                assert!(other.status.tasks.is_empty());
                assert_eq!(client.status().await.unwrap().tasks, tasks);
            }
            drop(client);
            daemon.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn pending_question_survives_independent_work_and_restart_and_accepts_one_answer() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("run/daemon.sock");
        let store = dir.path().join("store");
        let transport = Arc::new(MockTransport::new());
        let question = "Surf is unavailable. Should I inspect the source?";
        transport.push_sse_chunks(sse_tool_call_chunks(
            "ask",
            "ask_user",
            json!({"question": question}),
        ));
        transport.push_sse_chunks(sse_text_chunks("Independent review finished."));
        transport.push_sse_chunks(sse_text_chunks("Source inspection resumed."));
        let config = || {
            DaemonHostConfig::new(&sock, &store)
                .with_workspace_root(dir.path())
                .with_agd_config(anthropic_test_config())
                .with_transport_override(transport.clone())
        };
        let connect = || {
            crate::ipc::UnixIpcClient::connect_unix(&sock, crate::ipc::ClientInfo::new("test", "0"))
        };
        let daemon = DaemonHost::start(config()).await.unwrap();
        let (mut client, _) = connect().await.unwrap();
        let (done, ready) = collect_events_until_turn_finished(&sock).await;
        ready.await.unwrap();
        client
            .submit_prompt(
                "tui",
                SubmitQueueMode::StartOrSteer,
                "Review the report",
                None,
            )
            .await
            .unwrap();
        done.await.unwrap();
        let snap = client.stream_snapshot().await.unwrap();
        assert!(snap.transcript.iter().any(|item| matches!(item, TranscriptItem::Assistant { text, .. } if text == "Independent review finished.")));
        assert_eq!(snap.status.pending_questions.len(), 1);
        let pending = snap.status.pending_questions[0].clone();
        assert_eq!(pending.question, question);
        let owner = snap.transcript.iter().find_map(|item| match item {
            TranscriptItem::User { node_id: Some(id), .. } => Some(ConversationNodeRef::Prompt { id: id.clone() }),
            _ => None,
        }).unwrap();
        assert_eq!(pending.owner.as_ref(), Some(&owner));
        assert_eq!(pending.origin_tool_call_id.as_deref(), Some("ask"));
        drop(client);
        daemon.shutdown().await.unwrap();
        let daemon = DaemonHost::start(config()).await.unwrap();
        let (mut client, _) = connect().await.unwrap();
        assert_eq!(
            client.status().await.unwrap().pending_questions,
            [pending.clone()]
        );
        let (done, ready) = collect_events_until_turn_finished(&sock).await;
        ready.await.unwrap();
        client
            .answer_question(pending.id.clone(), "Use the source".into())
            .await
            .unwrap();
        done.await.unwrap();
        let snap = client.stream_snapshot().await.unwrap();
        assert!(snap.status.pending_questions.is_empty());
        assert!(
            snap.transcript
                .iter()
                .any(|item| matches!(item, TranscriptItem::User { text, reply_to, .. }
            if text == "Use the source" && reply_to.as_ref() == Some(&owner)))
        );
        let sent = transport.take_recorded();
        let body = String::from_utf8_lossy(&sent.last().unwrap().body);
        assert!(body.contains("answers pending question") && body.contains("Should I inspect the source?"));
        assert!(
            client
                .answer_question(pending.id, "Duplicate".into())
                .await
                .is_err()
        );
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn legacy_question_finds_its_owner_and_closes_without_repeating_an_ordinary_reply() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("run/daemon.sock");
        let store = dir.path().join("store");
        let transport = Arc::new(MockTransport::new());
        let question = "Which project should I inspect?";
        let config = || DaemonHostConfig::new(&sock, &store).with_workspace_root(dir.path())
            .with_agd_config(anthropic_test_config()).with_transport_override(transport.clone());
        let connect = || crate::ipc::UnixIpcClient::connect_unix(&sock, crate::ipc::ClientInfo::new("test","0"));
        let daemon = DaemonHost::start(config()).await.unwrap();
        let (mut client, _) = connect().await.unwrap();

        transport.push_sse_chunks(sse_tool_call_chunks("choose-project", "ask_user", json!({"question": question})));
        transport.push_sse_chunks(sse_text_chunks("Independent task completed."));
        let (done, ready) = collect_events_until_turn_finished(&sock).await; ready.await.unwrap();
        client.submit_prompt("tui", SubmitQueueMode::StartOrSteer, "Examine the project", None).await.unwrap();
        done.await.unwrap();
        let pending = client.status().await.unwrap().pending_questions.remove(0);
        let owner = pending.owner.clone().unwrap();
        // FollowUp remains ordinary work even on the question's branch.
        transport.push_sse_chunks(sse_text_chunks("Examined aessence."));
        let (done, ready) = collect_events_until_turn_finished(&sock).await; ready.await.unwrap();
        client.submit_prompt_to("tui", SubmitQueueMode::FollowUp, "aessence", None, None, Some(owner.clone())).await.unwrap();
        done.await.unwrap();
        assert_eq!(client.status().await.unwrap().pending_questions, [pending.clone()]);
        drop(client);
        daemon.shutdown().await.unwrap();

        // The pre-node daemon stored only question text. Its tool receipt still identifies
        // the issuing call, even after shutdown or changing to a different client.
        {
            let mut store = AexBackend::open(&store).unwrap();
            let key = format!("{}{}", crate::questions::PREFIX, pending.id);
            store.eject(&ShardId::Continuum, &key, &Prop::Json).unwrap();
            store.put_in_place(&ShardId::Continuum, &key, Prop::Text, question.as_bytes()).unwrap();
            store.flush().unwrap();
        }
        let daemon = DaemonHost::start(config()).await.unwrap();
        let (mut client, _) = connect().await.unwrap();
        assert_eq!(client.status().await.unwrap().pending_questions, [pending.clone()]);
        assert_eq!(transport.take_recorded().len(), 3);
        client.answer_question(pending.id, "aessence".into()).await.unwrap();
        let snap = client.stream_snapshot().await.unwrap();
        assert!(snap.status.pending_questions.is_empty());
        assert_eq!(snap.status.queued_follow_ups, 0);
        assert!(snap.status.continuum_idle);
        assert_eq!(snap.transcript.iter().filter(|item| matches!(item, TranscriptItem::User { text, .. } if text == "aessence")).count(), 1);
        assert!(transport.take_recorded().is_empty());

        // Older clients sending an ordinary focused Enter to the sole question owner also
        // resolve the decision. Its follow-up contains exactly what the user typed.
        transport.push_sse_chunks(sse_tool_call_chunks("choose-next", "ask_user", json!({"question":"Which file?"})));
        transport.push_sse_chunks(sse_text_chunks("Ready for a file."));
        let (done, ready) = collect_events_until_turn_finished(&sock).await; ready.await.unwrap();
        client.submit_prompt("tui", SubmitQueueMode::StartOrSteer, "Review another file", None).await.unwrap();
        done.await.unwrap();
        let pending = client.status().await.unwrap().pending_questions.remove(0);
        transport.push_sse_chunks(sse_text_chunks("File reviewed."));
        let (done, ready) = collect_events_until_turn_finished(&sock).await; ready.await.unwrap();
        let ack = client.submit_prompt_to("tui", SubmitQueueMode::StartOrSteer, "results.csv", None, None, pending.owner.clone()).await.unwrap();
        assert_eq!(ack, "answer queued");
        done.await.unwrap();
        let snap = client.stream_snapshot().await.unwrap();
        assert!(snap.status.pending_questions.is_empty());
        assert!(snap.transcript.iter().any(|item| matches!(item, TranscriptItem::User { text, reply_to, .. } if text == "results.csv" && reply_to == &pending.owner)));
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn parent_runs_past_sixteen_steps_and_publishes_worker_progress_and_reply() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("run/daemon.sock");
        let workspace = dir.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::write(workspace.join("notes.txt"), "example").unwrap();
        let transport = Arc::new(MockTransport::new());
        for i in 1..16 {
            transport.push_sse_chunks(sse_tool_call_chunks(
                &format!("read-{i}"), "fs_read", json!({"path":"notes.txt"}),
            ));
        }
        transport.push_sse_chunks(sse_tool_call_chunks("delegate", "subagent_spawn",
            json!({"id":"reviewer", "role":"explore", "prompt":"Check the notes"})));
        transport.push_sse_chunks(sse_tool_call_chunks("worker-read", "fs_read", json!({"path":"notes.txt"})));
        transport.push_sse_chunks(sse_text_chunks("Reviewed the notes."));
        transport.push_sse_chunks(sse_text_chunks("Parent completed."));
        transport.push_sse_chunks(sse_text_chunks("Answered about the reviewer."));
        let mut policy = default_daemon_policy(false);
        policy.rules.insert(0, PolicyRule {
            principal: "subagent:explore".into(), tool: "fs_read".into(), target: "*".into(),
            min_taint: None, categories: None,
            verdict: RuleVerdict::Ask { lane: AttentionLane::Now, reason: "review file".into() },
        });
        let daemon = DaemonHost::start(DaemonHostConfig::new(&sock, dir.path().join("store"))
            .with_workspace_root(&workspace)
            .with_agd_config(anthropic_test_config())
            .with_policy_config(policy)
            .with_transport_override(transport)).await.unwrap();
        let (mut client, _) = crate::ipc::UnixIpcClient::connect_unix(
            &sock, crate::ipc::ClientInfo::new("test", "0")
        ).await.unwrap();
        let (collector, ready) = collect_events_until_turn_finished(&sock).await;
        ready.await.unwrap();
        client.submit_prompt("test", SubmitQueueMode::StartOrSteer, "Review the notes", None).await.unwrap();
        let (id, run_id) = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let snap = client.stream_snapshot().await.unwrap();
                if let Some(approval) = snap.status.pending_approvals.first() {
                    assert_eq!(snap.status.active_workers, 1);
                    let worker = &snap.status.worker_activity[0];
                    assert_eq!((&*worker.id, worker.step), ("reviewer", 1));
                    assert_eq!(worker.tools, ["fs_read"]);
                    break (approval.id.clone(), worker.run_id.clone());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("worker visible on step 16");
        let worker_target = ConversationNodeRef::Worker { run_id };
        let detail = client.submit_prompt_to("tui", SubmitQueueMode::FollowUp, "What is left?", None, None, Some(worker_target.clone())).await.unwrap();
        assert_eq!(detail, "follow_up_queued");
        assert_eq!(daemon.backend.list_prefix(&ShardId::Continuum, crate::node_reply::PENDING_PREFIX, 2).unwrap().len(), 1);
        client.resolve_approval(&id, true, None, None).await.unwrap();
        let events = collector.await.unwrap();
        assert!(events.iter().any(|e| matches!(&e.kind, TurnEventKind::StatusChanged { status }
            if status.worker_activity.iter().any(|worker| worker.id == "reviewer"))));
        assert!(events.iter().any(|e| matches!(&e.kind, TurnEventKind::ToolCallFinished { tool_call_id, summary: Some(s), .. }
            if tool_call_id == "delegate" && s.contains("Reviewed the notes."))));
        assert!(events.iter().any(|e| matches!(&e.kind, TurnEventKind::TurnFinished {outcome: TurnOutcome::Completed})));
        assert_eq!(client.status().await.unwrap().active_workers, 0);
        let snapshot = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let snapshot = client.stream_snapshot().await.unwrap();
                if snapshot.status.continuum_idle && snapshot.transcript.iter().any(|item| matches!(item, TranscriptItem::Assistant { text, .. } if text == "Answered about the reviewer.")) {
                    break snapshot;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        assert!(snapshot.transcript.iter().any(|item| matches!(item, TranscriptItem::User { reply_to: Some(target), .. } if target == &worker_target)));
        assert!(daemon.backend.list_prefix(&ShardId::Continuum, crate::node_reply::PENDING_PREFIX, 2).unwrap().is_empty());
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_launch_directories_keep_relative_reads_and_followups_in_their_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("run/daemon.sock");
        let startup = dir.path().join("startup");
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        for (root, value) in [
            (&startup, "startup copy"),
            (&first, "first copy"),
            (&second, "second copy"),
        ] {
            std::fs::create_dir(root).unwrap();
            std::fs::write(root.join("note.txt"), value).unwrap();
        }
        let transport = Arc::new(MockTransport::new());
        for id in ["first-read", "second-read", "return-read"] {
            transport.push_sse_chunks(sse_tool_call_chunks(
                id,
                "fs_read",
                json!({"path":"note.txt", "force_full":true}),
            ));
            if id == "second-read" {
                transport.push_sse_chunks(sse_tool_call_chunks(
                    "delegate",
                    "subagent_spawn",
                    json!({
                        "id":"reader", "role":"explore", "prompt":"Read worker.txt"
                    }),
                ));
                transport.push_sse_chunks(sse_tool_call_chunks(
                    "worker-read",
                    "fs_read",
                    json!({"path":"worker.txt"}),
                ));
                transport.push_sse_chunks(sse_text_chunks("worker done"));
            }
            transport.push_sse_chunks(sse_text_chunks("finished"));
        }
        std::fs::write(second.join("worker.txt"), "worker workspace verified").unwrap();
        let mut policy = default_daemon_policy(false);
        policy.rules.insert(
            0,
            PolicyRule {
                principal: "*".into(),
                tool: "fs_read".into(),
                target: first.join("note.txt").display().to_string(),
                min_taint: None,
                categories: None,
                verdict: RuleVerdict::Ask {
                    lane: AttentionLane::Now,
                    reason: "confirm first read".into(),
                },
            },
        );
        let daemon = DaemonHost::start(
            DaemonHostConfig::new(&sock, dir.path().join("store"))
                .with_workspace_root(&startup)
                .with_agd_config(anthropic_test_config())
                .with_policy_config(policy)
                .with_transport_override(transport.clone()),
        )
        .await
        .unwrap();
        let connect = || {
            crate::ipc::UnixIpcClient::connect_unix(
                &sock,
                crate::ipc::ClientInfo::new("golem", "test"),
            )
        };
        let (mut a, welcome) = connect().await.unwrap();
        let (mut b, _) = connect().await.unwrap();
        assert!(
            welcome
                .capabilities
                .iter()
                .any(|c| c == agd_proto::CAPABILITY_LOCAL_WORKSPACE)
        );
        let root = |p: &Path| Some(p.display().to_string());
        assert!(
            b.submit_prompt_in(
                "tui",
                SubmitQueueMode::StartOrSteer,
                "bad root",
                None,
                root(&dir.path().join("gone"))
            )
            .await
            .is_err()
        );
        a.submit_prompt_in(
            "tui",
            SubmitQueueMode::StartOrSteer,
            "read the marker",
            None,
            root(&first),
        )
        .await
        .unwrap();
        let wait_approval = async |c: &mut crate::ipc::UnixIpcClient| {
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    if let Some(q) = c.status().await.unwrap().pending_approvals.first() {
                        break q.id.clone();
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap()
        };
        let id = wait_approval(&mut a).await;
        assert_eq!(
            b.submit_prompt_in(
                "tui",
                SubmitQueueMode::Steer,
                "read the other marker",
                None,
                root(&second)
            )
            .await
            .unwrap(),
            "follow_up_queued"
        );
        a.submit_prompt_in(
            "tui",
            SubmitQueueMode::FollowUp,
            "check the first marker again",
            None,
            root(&first),
        )
        .await
        .unwrap();
        a.resolve_approval(&id, true, None, None).await.unwrap();
        let id = wait_approval(&mut a).await;
        a.resolve_approval(&id, true, None, None).await.unwrap();
        let snapshot = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let s = a.stream_snapshot().await.unwrap();
                if s.status.continuum_idle && s.transcript.iter().any(|t| matches!(t, TranscriptItem::Tool { tool_call_id, status: ToolStatus::Ok, .. } if tool_call_id == "return-read")) { break s }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        for (id, value) in [
            ("first-read", "first copy"),
            ("second-read", "second copy"),
            ("return-read", "first copy"),
        ] {
            assert!(
                snapshot
                    .transcript
                    .iter()
                    .any(|t| matches!(t, TranscriptItem::Tool {
                tool_call_id, summary: Some(s), status: ToolStatus::Ok, ..
            } if tool_call_id == id && s.contains(value))),
                "{id}: {:?}",
                snapshot.transcript
            );
        }
        assert!(
            transport.take_recorded().iter().any(|r| {
                let body = String::from_utf8_lossy(&r.body);
                body.contains("worker-read") && body.contains("worker workspace verified")
            }),
            "the worker received the file from the second workspace"
        );
        daemon.shutdown().await.unwrap();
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
            worker_activity: Vec::new(),
            recent_workers: Vec::new(),
            tasks: Vec::new(),
            pending_questions: Vec::new(),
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
        TurnEventKind::UserMessage { node_id: None, reply_to: None,
            text: text.into(),
            source: "user".into(),
            queue_mode: SubmitQueueMode::StartOrSteer,
        }
    }

    fn tool_started(id: &str) -> TurnEventKind {
        TurnEventKind::ToolCallStarted {
            follows_response: false,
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
        assert!(matches!(&it[2], TranscriptItem::Assistant { text, .. } if text == "let me "));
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
        assert!(matches!(&it[it.len() - 2], TranscriptItem::Assistant { text, .. } if text == "done"));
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
        assert!(matches!(&s.transcript[2], TranscriptItem::Assistant { text, .. } if text == "partial"));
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
            node: None,
            seq: 1,
            source: InputSource::ExternalEvent { tag: "cron".into() },
            user_text: format!("hi {TSECRET}"),
            pre_turn_context: None,
            images: vec![],
            taint: TaintLevel::TrustedUser,
            steps: vec![agd_core::schema::AssistantStep {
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
        let it = exchanges_to_transcript_items(&[ex], &r, &Default::default());
        assert!(matches!(&it[0], TranscriptItem::User { source, ts_ms: 77, text, .. }
            if source == "cron" && !text.contains("daemon-secret")));
        assert!(matches!(&it[1], TranscriptItem::Tool { status: ToolStatus::Ok, summary, .. }
            if summary.as_deref() == Some("contents")));
        assert!(matches!(&it[2], TranscriptItem::Tool { status: ToolStatus::Error, .. }));
        assert!(matches!(&it[3], TranscriptItem::Assistant { text, .. } if text == "answer"));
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
            .position(|e| matches!(&e.kind, TurnEventKind::UserMessage { text, source, queue_mode, .. }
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
            |i| matches!(i, TranscriptItem::Assistant { text, .. } if text == "read done")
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

    #[test]
    fn decider_resolve_tiered_model_alias_maps_fast_standard_deep_with_fallbacks() {
        let mut cfg = anthropic_test_config();
        cfg.decider.fast_model = Some("haiku".into());
        cfg.decider.deep_model = Some("opus".into());
        let router = cfg.build_model_router(Arc::new(MockTransport::new()));

        assert_eq!(
            resolve_tiered_model_alias(&cfg.decider, &router, "sonnet", ModelTierChoice::Fast),
            "haiku"
        );
        assert_eq!(
            resolve_tiered_model_alias(&cfg.decider, &router, "sonnet", ModelTierChoice::Standard),
            "sonnet"
        );
        assert_eq!(
            resolve_tiered_model_alias(&cfg.decider, &router, "sonnet", ModelTierChoice::Deep),
            "opus"
        );

        // Unconfigured or unresolvable tier models fall back to standard_fallback.
        let mut partial = cfg.clone();
        partial.decider.fast_model = None;
        partial.decider.deep_model = Some("unknown_provider:model".into());
        assert_eq!(
            resolve_tiered_model_alias(&partial.decider, &router, "sonnet", ModelTierChoice::Fast),
            "sonnet"
        );
        assert_eq!(
            resolve_tiered_model_alias(&partial.decider, &router, "sonnet", ModelTierChoice::Deep),
            "sonnet"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn decider_auto_tiering_requires_auto_mode_and_respects_explicit_models() {
        let tmp = tempfile::tempdir().unwrap();
        let store_dir = tmp.path().join("store");
        let workspace = tmp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let sock_path = tmp.path().join("tiering.sock");

        let mut cfg = anthropic_test_config();
        cfg.default_model = "anthropic:claude-sonnet-4-5".to_string();
        cfg.decider.enabled = true;
        cfg.decider.fast_model = Some("haiku".to_string());
        cfg.decider.deep_model = Some("opus".to_string());

        let transport = Arc::new(MockTransport::new());
        for reply in [
            "fast reply",
            "standard reply",
            "deep reply",
            "explicit override reply",
            "auto mode fast reply",
            "some auto standard reply",
        ] {
            transport.push_sse_chunks(sse_text_chunks(reply));
        }

        let daemon = DaemonHost::start(
            DaemonHostConfig::new(&sock_path, &store_dir)
                .with_workspace_root(&workspace)
                .with_agd_config(cfg)
                .with_transport_override(transport.clone()),
        )
        .await
        .unwrap();

        let mut client = crate::ipc::UnixIpcClient::connect_unix(
            &sock_path,
            crate::ipc::ClientInfo::new("test", "0"),
        )
        .await
        .unwrap()
        .0;

        async fn submit_and_wait(
            client: &mut crate::ipc::UnixIpcClient,
            prompt: &str,
            model_alias: Option<String>,
            needle: &str,
        ) {
            client
                .submit_prompt("cli", SubmitQueueMode::StartOrSteer, prompt, model_alias)
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let s = client.stream_snapshot().await.unwrap();
                    if s.status.continuum_idle
                        && s.committed_lines.iter().any(|l| l.contains(needle))
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            })
            .await
            .expect("turn should complete");
        }

        client.set_model("auto").await.unwrap();

        // 1. Unpinned Fast prompt in auto mode -> fast_model (haiku).
        submit_and_wait(&mut client, "hey, status check?", None, "fast reply").await;
        // 2. Unpinned Standard prompt in auto mode -> concrete fallback (sonnet).
        submit_and_wait(
            &mut client,
            "refactor crates/a.rs and crates/b.rs",
            None,
            "standard reply",
        )
        .await;
        // 3. Unpinned Deep prompt in auto mode -> deep_model (opus).
        submit_and_wait(
            &mut client,
            "deep security audit across all crates",
            None,
            "deep reply",
        )
        .await;
        // 4. Explicit override on a Deep prompt -> stays haiku, not overwritten by deep_model.
        submit_and_wait(
            &mut client,
            "deep security audit across all crates",
            Some("haiku".to_string()),
            "explicit override reply",
        )
        .await;

        // 5. Switch concrete fallback back to sonnet, then `/model auto` activates auto mode
        //    without setting fallback to literal "auto".
        client.set_model("sonnet").await.unwrap();
        let ack = client.set_model("auto").await.unwrap();
        assert_eq!(ack, "model set to auto");
        assert_eq!(client.status().await.unwrap().active_model, "auto");

        submit_and_wait(
            &mut client,
            "hey, status check?",
            None,
            "auto mode fast reply",
        )
        .await;
        // 6. `Some("auto")` on a Standard prompt resolves Standard to concrete fallback, never "auto".
        submit_and_wait(
            &mut client,
            "refactor crates/a.rs and crates/b.rs",
            Some("auto".to_string()),
            "some auto standard reply",
        )
        .await;

        let recorded = transport.take_recorded();
        let models: Vec<String> = recorded
            .iter()
            .filter(|r| r.method == agd_providers::HttpMethod::Post)
            .map(|r| {
                let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
                v["model"].as_str().unwrap().to_string()
            })
            .collect();
        assert_eq!(
            models,
            vec![
                "claude-haiku-4-5",
                "claude-sonnet-4-5",
                "claude-opus-4-1",
                "claude-haiku-4-5",
                "claude-haiku-4-5",
                "claude-sonnet-4-5",
            ]
        );
        assert!(!models.iter().any(|m| m == "auto"));

        drop(client);
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn decider_fast_turn_escalates_to_deep_after_two_consecutive_tool_errors_and_records_escalated() {
        use crate::apperception::{AexRecordStore, RecordStore};

        let tmp = tempfile::tempdir().unwrap();
        let store_dir = tmp.path().join("store");
        let workspace = tmp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let sock_path = tmp.path().join("escalate.sock");

        let mut cfg = anthropic_test_config();
        cfg.default_model = "anthropic:claude-sonnet-4-5".to_string();
        cfg.decider.enabled = true;
        cfg.decider.fast_model = Some("haiku".to_string());
        cfg.decider.deep_model = Some("opus".to_string());

        let transport = Arc::new(MockTransport::new());
        // Step 1 (haiku): tool call to nonexistent file -> tool error #1.
        transport.push_sse_chunks(sse_tool_call_chunks(
            "call_err_1",
            "fs_read",
            serde_json::json!({ "path": "does_not_exist_1.txt" }),
        ));
        // Step 2 (haiku): second consecutive tool error -> triggers mid-turn escalation to opus.
        transport.push_sse_chunks(sse_tool_call_chunks(
            "call_err_2",
            "fs_read",
            serde_json::json!({ "path": "does_not_exist_2.txt" }),
        ));
        // Step 3 (opus): completes cleanly after escalation.
        transport.push_sse_chunks(sse_text_chunks("resolved cleanly on deep tier"));

        let daemon = DaemonHost::start(
            DaemonHostConfig::new(&sock_path, &store_dir)
                .with_workspace_root(&workspace)
                .with_agd_config(cfg)
                .with_transport_override(transport.clone()),
        )
        .await
        .unwrap();

        let mut client = crate::ipc::UnixIpcClient::connect_unix(
            &sock_path,
            crate::ipc::ClientInfo::new("test", "0"),
        )
        .await
        .unwrap()
        .0;

        client.set_model("auto").await.unwrap();
        client
            .submit_prompt(
                "cli",
                SubmitQueueMode::StartOrSteer,
                "hey, quick status check?",
                None,
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let s = client.stream_snapshot().await.unwrap();
                if s.status.continuum_idle
                    && s.committed_lines
                        .iter()
                        .any(|l| l.contains("resolved cleanly on deep tier"))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("escalated turn should complete");

        let recorded = transport.take_recorded();
        let posts: Vec<_> = recorded
            .iter()
            .filter(|r| r.method == agd_providers::HttpMethod::Post)
            .collect();
        let models: Vec<String> = posts
            .iter()
            .map(|r| {
                let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
                v["model"].as_str().unwrap().to_string()
            })
            .collect();
        assert_eq!(
            models,
            vec!["claude-haiku-4-5", "claude-haiku-4-5", "claude-opus-4-1"]
        );
        let third_body = String::from_utf8_lossy(&posts[2].body);
        assert!(
            third_body.contains(ESCALATION_STEERING_NOTE),
            "escalated step should carry steering note; got: {third_body}"
        );
        let first_body = String::from_utf8_lossy(&posts[0].body);
        assert!(
            first_body.contains("zero prose or narration"),
            "default core/instructions should be seeded into tier 0"
        );

        drop(client);
        daemon.shutdown().await.unwrap();

        let reopened = SharedBackend::new(AexBackend::open(&store_dir).unwrap());
        let store = AexRecordStore(reopened);
        let records = store.scan("rec/", 16, true).unwrap();
        assert!(!records.is_empty(), "expected decision record in AexRecordStore");
        let parsed: Vec<agd_core::apperception::DecisionRecord> = records
            .iter()
            .map(|(_, bytes)| serde_json::from_slice(bytes).unwrap())
            .collect();
        let route_rec = parsed
            .iter()
            .find(|r| r.kind == agd_core::apperception::KIND_ROUTE)
            .expect("expected route decision record");
        let outcome = route_rec
            .outcome
            .as_ref()
            .expect("expected completed outcome on route decision record");
        assert!(outcome.escalated, "expected DecisionOutcome.escalated == true");
        assert_eq!(outcome.turn_outcome, "completed");
        assert!(outcome.tool_errors >= 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn decider_local_scout_hands_brief_to_frontier_builder_for_coding_turn() {
        let tmp = tempfile::tempdir().unwrap();
        let store_dir = tmp.path().join("store");
        let workspace = tmp.path().join("ws");
        std::fs::create_dir_all(workspace.join("src")).unwrap();
        std::fs::write(workspace.join("src/app.py"), "def broken():\n    return 1\n").unwrap();
        let sock_path = tmp.path().join("scout.sock");

        let mut cfg = anthropic_test_config();
        cfg.default_model = "anthropic:claude-sonnet-4-5".to_string();
        cfg.providers.local.base_url = "http://127.0.0.1:8080/v1".to_string();
        cfg.decider.enabled = true;
        cfg.decider.fast_model = Some("local:default".to_string());

        let transport = Arc::new(MockTransport::new());
        // Case 1 (blind/unnamed prompt -> triggers Local Scout, then Frontier Builder):
        let scout_brief = "1. Failure: test_broken expects 2.\n2. Target: src/app.py L2.\n3. Fix: return 2.";
        let scout_delta = serde_json::json!({
            "choices": [{ "delta": { "content": scout_brief }, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 120, "completion_tokens": 24 }
        });
        transport.push_sse_chunks(vec![
            format!("data: {scout_delta}\n\n"),
            "data: [DONE]\n\n".to_string(),
        ]);
        transport.push_sse_chunks(sse_text_chunks("builder applied blind fix cleanly"));

        // Case 2 (named small file prehydrates -> skips Scout, goes directly to Builder):
        transport.push_sse_chunks(sse_text_chunks("builder edited prehydrated file directly"));

        // Case 3 (Fast tier -> routes solo to local_fast with frontier escalation):
        let fast_delta = serde_json::json!({
            "choices": [{ "delta": { "content": "local fast solved targeted fix cleanly" }, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 110, "completion_tokens": 10 }
        });
        transport.push_sse_chunks(vec![
            format!("data: {fast_delta}\n\n"),
            "data: [DONE]\n\n".to_string(),
        ]);

        let daemon = DaemonHost::start(
            DaemonHostConfig::new(&sock_path, &store_dir)
                .with_workspace_root(&workspace)
                .with_agd_config(cfg)
                .with_transport_override(transport.clone()),
        )
        .await
        .unwrap();

        let mut client = crate::ipc::UnixIpcClient::connect_unix(
            &sock_path,
            crate::ipc::ClientInfo::new("test", "0"),
        )
        .await
        .unwrap()
        .0;

        client.set_model("auto").await.unwrap();
        client
            .submit_prompt(
                "cli",
                SubmitQueueMode::StartOrSteer,
                "refactor across modules to find the bug in this architecture",
                None,
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let s = client.stream_snapshot().await.unwrap();
                if s.status.continuum_idle
                    && s.committed_lines
                        .iter()
                        .any(|l| l.contains("builder applied blind fix cleanly"))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("blind scout + builder turn should complete");

        let recorded1 = transport.take_recorded();
        let posts1: Vec<_> = recorded1
            .iter()
            .filter(|r| r.method == agd_providers::HttpMethod::Post)
            .collect();
        assert_eq!(posts1.len(), 2, "expected 1 local scout call + 1 builder call");
        assert!(
            posts1[0].url.contains("127.0.0.1:8080"),
            "call 1 should hit local scout endpoint, got {}",
            posts1[0].url
        );
        let scout_req: serde_json::Value = serde_json::from_slice(&posts1[0].body).unwrap();
        assert_eq!(
            scout_req["chat_template_kwargs"]["enable_thinking"],
            serde_json::json!(false),
            "local scout should disable thinking via chat_template_kwargs"
        );
        let scout_body = String::from_utf8_lossy(&posts1[0].body);
        assert!(
            scout_body.contains("<workspace_files>") && scout_body.contains("src/app.py"),
            "scout prompt should include workspace file listing; got: {scout_body}"
        );
        let scout_tools: Vec<&str> = scout_req["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        assert!(scout_tools.contains(&"bash"));
        assert!(scout_tools.contains(&"fs_read"));
        assert!(scout_tools.contains(&"search_code"));
        assert!(!scout_tools.contains(&"fs_write"));
        assert!(!scout_tools.contains(&"fs_edit_hashline"));

        let builder_req: serde_json::Value = serde_json::from_slice(&posts1[1].body).unwrap();
        assert_eq!(builder_req["model"], "claude-sonnet-4-5");
        let builder_body = String::from_utf8_lossy(&posts1[1].body);
        assert!(
            builder_body.contains("<local_scout_brief>") && builder_body.contains("test_broken expects 2"),
            "builder prompt should include <local_scout_brief>; got: {builder_body}"
        );

        // Case 2: Standard turn with named prehydrated file skips Scout and hits Builder directly.
        client
            .submit_prompt(
                "cli",
                SubmitQueueMode::StartOrSteer,
                "refactor across modules starting with src/app.py and run tests",
                None,
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let s = client.stream_snapshot().await.unwrap();
                if s.status.continuum_idle
                    && s.committed_lines
                        .iter()
                        .any(|l| l.contains("builder edited prehydrated file directly"))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("prehydrated direct builder turn should complete");

        let recorded2 = transport.take_recorded();
        let posts2: Vec<_> = recorded2
            .iter()
            .filter(|r| r.method == agd_providers::HttpMethod::Post)
            .collect();
        assert_eq!(posts2.len(), 1, "expected named small file to skip Scout and make 1 builder call");
        let direct_req: serde_json::Value = serde_json::from_slice(&posts2[0].body).unwrap();
        assert_eq!(direct_req["model"], "claude-sonnet-4-5");
        let direct_last_msg = direct_req["messages"]
            .as_array()
            .and_then(|msgs| msgs.last())
            .map(ToString::to_string)
            .unwrap_or_default();
        assert!(
            direct_last_msg.contains("<pre_hydrated_files>") && direct_last_msg.contains("def broken"),
            "direct builder turn should include <pre_hydrated_files>; got: {direct_last_msg}"
        );
        assert!(!direct_last_msg.contains("<local_scout_brief>"));

        // Case 3: Fast tier routes solo to local_fast (no Scout, builder kept as escalation).
        client
            .submit_prompt(
                "cli",
                SubmitQueueMode::StartOrSteer,
                "fix the bug in src/app.py and run tests",
                None,
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let s = client.stream_snapshot().await.unwrap();
                if s.status.continuum_idle
                    && s.committed_lines
                        .iter()
                        .any(|l| l.contains("local fast solved targeted fix cleanly"))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("fast tier local solo turn should complete");

        let recorded3 = transport.take_recorded();
        let posts3: Vec<_> = recorded3
            .iter()
            .filter(|r| r.method == agd_providers::HttpMethod::Post)
            .collect();
        assert_eq!(posts3.len(), 1, "expected Fast tier to run solo on local_fast");
        assert!(
            posts3[0].url.contains("127.0.0.1:8080"),
            "Fast tier call should hit local endpoint, got {}",
            posts3[0].url
        );

        drop(client);
        daemon.shutdown().await.unwrap();
    }

    #[test]
    fn should_run_local_scout_gates_selectively() {
        assert!(!should_run_local_scout(
            ExecutionStrategy::DirectInline,
            "check status",
            false
        ));
        assert!(should_run_local_scout(
            ExecutionStrategy::DelegateExplore,
            "inspect src/lib.rs",
            true
        ));
        assert!(should_run_local_scout(
            ExecutionStrategy::BatchEditVerify,
            "the unit tests fail in this folder",
            false
        ));
        assert!(!should_run_local_scout(
            ExecutionStrategy::BatchEditVerify,
            "fix the bug in src/app.py and run tests",
            true
        ));
        assert!(should_run_local_scout(
            ExecutionStrategy::BatchEditVerify,
            "find the bug from worker.log and fix src/worker.py",
            true
        ));
        assert!(should_run_local_scout(
            ExecutionStrategy::BatchEditVerify,
            "read several files including rules.md and compute shipping",
            true
        ));
    }

    /// First provider request's tool definitions as `(name, serialized bytes)` for a turn
    /// submitted with `source`, plus whether every request of the turn carried the same list.
    async fn first_request_tools(source: &str, prompt: &str, cfg: AgdConfig) -> (Vec<(String, usize)>, bool) {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("run/daemon.sock");
        let store = dir.path().join("store");
        let transport = Arc::new(MockTransport::new());
        std::fs::write(dir.path().join("a.txt"), "x").unwrap();
        transport.push_sse_chunks(sse_tool_call_chunks("r1", "fs_read", json!({"path":"a.txt"})));
        transport.push_sse_chunks(sse_tool_call_chunks("r2", "fs_read", json!({"path":"a.txt"})));
        transport.push_sse_chunks(sse_text_chunks("done"));
        let daemon = DaemonHost::start(
            DaemonHostConfig::new(&sock, &store)
                .with_workspace_root(dir.path())
                .with_agd_config(cfg)
                .with_transport_override(transport.clone()),
        )
        .await
        .unwrap();
        let (mut client, _) = crate::ipc::UnixIpcClient::connect_unix(&sock, crate::ipc::ClientInfo::new("test", "0"))
            .await
            .unwrap();
        let (done, ready) = collect_events_until_turn_finished(&sock).await;
        ready.await.unwrap();
        client.submit_prompt(source, SubmitQueueMode::StartOrSteer, prompt, None).await.unwrap();
        done.await.unwrap();
        let bodies: Vec<serde_json::Value> = transport
            .take_recorded()
            .iter()
            .filter(|r| r.method == agd_providers::HttpMethod::Post)
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect();
        daemon.shutdown().await.unwrap();
        assert!(bodies.len() >= 3, "expected three model calls, saw {}", bodies.len());
        let stable = bodies.iter().all(|b| b["tools"] == bodies[0]["tools"]);
        let tools = bodies[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| (t["name"].as_str().unwrap().to_string(), serde_json::to_string(t).unwrap().len()))
            .collect();
        (tools, stable)
    }

    /// The tool list is part of the cached prefix, so its size is pinned: raise a budget only
    /// on purpose. Deferred tools are named in `tool_search`'s description instead of sent.
    #[tokio::test]
    async fn always_on_tool_definitions_stay_within_budget_and_do_not_change_during_a_turn() {
        const EVAL_BUDGET: usize = 3_900;
        const INTERACTIVE_BUDGET: usize = 4_650;
        let core = ["bash", "call_deferred", "fs_edit_hashline", "fs_read", "fs_write", "search_code", "subagent_spawn", "tool_search"];
        for (source, prompt, extra, budget) in [
            ("eval", "Fix the bug in a.txt", &[][..], EVAL_BUDGET),
            ("eval", "Remember a note in memory about a.txt", &[][..], EVAL_BUDGET),
            ("tui", "Fix the bug in a.txt", &["ask_user", "task_update"][..], INTERACTIVE_BUDGET),
        ] {
            let (tools, stable) = first_request_tools(source, prompt, anthropic_test_config()).await;
            assert!(stable, "{source}: tool list changed within a turn");
            let mut names: Vec<&str> = tools.iter().map(|(n, _)| n.as_str()).collect();
            names.sort_unstable();
            let mut want: Vec<&str> = core.iter().chain(extra).copied().collect();
            want.sort_unstable();
            assert_eq!(names, want, "{source}: {prompt}");
            let total: usize = tools.iter().map(|(_, n)| n).sum();
            assert!(total <= budget, "{source}: always-on tools are {total} bytes, budget {budget}: {tools:?}");
        }
    }

    #[tokio::test]
    async fn configured_always_on_tools_replace_the_default_set() {
        let mut cfg = anthropic_test_config();
        cfg.always_on_tools = ["fs_read", "bash", "shard_write"].map(String::from).to_vec();
        let (tools, stable) = first_request_tools("eval", "Fix the bug in a.txt", cfg).await;
        assert!(stable);
        let mut names: Vec<&str> = tools.iter().map(|(n, _)| n.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["bash", "fs_read", "shard_write"]);
    }

    #[test]
    fn epoch_tool_names_follow_interactivity_and_the_full_set_keywords() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let registered = s(&["fs_read", "bash", "shard_write", "ask_user", "task_update", "apply_patch"]);
        let (on, inter) = (s(&["fs_read", "bash"]), s(&["task_update", "ask_user"]));
        let pick = |decided: Option<Vec<String>>, enabled, interactive| {
            epoch_tool_names(decided, enabled, interactive, &registered, &on, &inter)
        };
        assert_eq!(pick(Some(vec![]), true, false), Some(s(&["fs_read", "bash"])));
        assert_eq!(pick(Some(vec![]), true, true), Some(s(&["fs_read", "bash", "ask_user", "task_update"])));
        assert_eq!(pick(None, true, true), None);
        assert_eq!(pick(None, true, false), Some(s(&["fs_read", "bash", "shard_write", "apply_patch"])));
        assert_eq!(pick(None, false, false), Some(s(&["fs_read", "bash"])));
    }

    #[test]
    fn edited_without_post_edit_verification_tracks_edits_and_checks() {
        use agd_core::schema::{AssistantStep, ToolCall, ToolResult};
        let mk_ex = |name: &str, args: serde_json::Value, content: &str, is_err: bool| StreamExchange {
            node: None,
            seq: 1,
            source: InputSource::InteractiveUser,
            user_text: "fix".to_string(),
            pre_turn_context: None,
            images: Vec::new(),
            taint: TaintLevel::LocalRepo,
            steps: vec![AssistantStep {
                model: ModelId::new(ProviderId::Local, "test"),
                blocks: vec![ContentBlock::ToolUse(ToolCall {
                    id: "c1".to_string(),
                    name: name.to_string(),
                    arguments: args,
                    malformed: None,
                    repaired: false,
                })],
                tool_results: vec![ToolResult {
                    tool_call_id: "c1".to_string(),
                    content: content.to_string(),
                    is_error: is_err,
                    taint: TaintLevel::LocalRepo,
                }],
                post_tool_notices: Vec::new(),
            }],
            outcome: TurnOutcome::Completed,
            timestamp_ms: 1,
        };

        // Read-only turn -> None
        assert_eq!(
            edited_without_post_edit_verification(&[mk_ex("fs_read", serde_json::json!({"path":"a.py"}), "x", false)]),
            None
        );
        // Edit without verify_cmd -> Some(true)
        assert_eq!(
            edited_without_post_edit_verification(&[mk_ex("fs_edit_hashline", serde_json::json!({"path":"a.py"}), "ok", false)]),
            Some(true)
        );
        // Edit with verify_cmd -> Some(false)
        assert_eq!(
            edited_without_post_edit_verification(&[mk_ex("fs_edit_hashline", serde_json::json!({"path":"a.py","verify_cmd":"pytest"}), "ok", false)]),
            Some(false)
        );
        // Edit followed by bash -> Some(false)
        assert_eq!(
            edited_without_post_edit_verification(&[
                mk_ex("fs_edit_hashline", serde_json::json!({"path":"a.py"}), "ok", false),
                mk_ex("bash", serde_json::json!({"command":"pytest"}), "OK", false),
            ]),
            Some(false)
        );
    }
}
