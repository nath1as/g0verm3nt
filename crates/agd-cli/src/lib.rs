#![forbid(unsafe_code)]
#![warn(clippy::all)]

//! CLI command surface, IPC wire client, daemon launcher, and differential 3-lane terminal UI for `agd`.

pub mod tui;

use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agd_core::pricing::ModelPricing;
use agd_core::schema::{CoreError, ModelId, ProviderId, ShardId, TaintLevel, TurnOutcome};
use agd_providers::ProviderError;
use agd_runtime::config::{default_config_path, default_hooks_path};
use agd_runtime::daemon::{DaemonHost, DaemonHostConfig};
use agd_runtime::ipc::{
    DaemonStatusSnapshot, InferRequest, IpcError, IpcRequest, IpcResponse, StreamSnapshotData,
    SubmitQueueMode, TurnEventKind, UnixIpcClient,
};
use agd_runtime::mcp::default_mcp_config_path;
use agd_runtime::scheduler::Intention;
use agd_runtime::tty::{RawTtyGuard, is_stdin_tty, is_stdout_tty, terminal_size};
use clap::{Args, Parser, Subcommand};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::mpsc;

use crate::tui::{
    DiffRenderer, InputAction, MountedShardBadge, NextItem, NextKind, NowItem, NowKind, TuiState,
    UserAction, parse_key_sequence,
};

/// Environment variable disabling lifecycle hooks for lock-free headless `agd infer`.
pub const ENV_NO_HOOKS: &str = "AGD_NO_HOOKS";

/// Unified error type for `agd-cli`.
#[derive(Debug, Error)]
pub enum CliError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("daemon unavailable at `{socket}`: {source}")]
    DaemonUnavailable {
        socket: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("daemon protocol error: {0}")]
    DaemonProtocol(String),
    #[error("daemon returned error: {0}")]
    DaemonReturned(String),
    #[error(transparent)]
    Core(#[from] CoreError),
    #[error(transparent)]
    Provider(#[from] ProviderError),
}

pub type Result<T> = std::result::Result<T, CliError>;

/// Top-level `agd` CLI definition.
#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(
    name = "agd",
    version,
    about = "agathodaemon personal computer-wide AI Continuum harness"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum Command {
    /// Attach the interactive 3-lane differential terminal UI to `agathodaemond`.
    Tui(TuiArgs),
    /// Run the `agathodaemond` Continuum daemon.
    Daemon(DaemonArgs),
    /// Lock-free headless inference endpoint (`AGD_NO_HOOKS=1` with `--no-hooks`).
    Infer(InferArgs),
    /// Submit a non-interactive event/cron message or steer the active Continuum.
    Send(SendArgs),
    /// Unmount `external:*` shards and force a hard Tier 1+2 rebase to clear `UntrustedExternal` taint.
    Clean(CleanArgs),
    /// Manage mounted Continuum shards (`mount`, `unmount`, `refresh`, `list`).
    Shard(ShardArgs),
    /// Manage durable scheduled intentions (`add`, `list`, `cancel`).
    Intention(IntentionArgs),
    /// Approve a pending `Now`-lane escalation by approval ID.
    Approve(ApprovalActionArgs),
    /// Deny a pending `Now`-lane escalation by approval ID.
    Deny(ApprovalActionArgs),
    /// Query Continuum status, mounted shards, taint, and cost telemetry.
    Status(StatusArgs),
    /// Gracefully shut down the running `agathodaemond` daemon.
    Shutdown(ShutdownArgs),
    /// Run or inspect empirical A/B/C KV-cache and cost benchmarks.
    Bench(BenchArgs),
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct TuiArgs {
    /// Path to the `agathodaemond` Unix domain socket.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// Initial terminal width override (columns).
    #[arg(long, default_value_t = 100)]
    pub width: u16,
    /// Initial terminal height override (rows).
    #[arg(long, default_value_t = 30)]
    pub height: u16,
    /// Render one snapshot frame and exit without attaching raw TTY input.
    #[arg(long)]
    pub once: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct DaemonArgs {
    /// Path to bind the `agathodaemond` Unix domain socket.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// Path to the durable Continuum store directory.
    #[arg(long, value_name = "DIR")]
    pub store: Option<PathBuf>,
    /// Path to `policy.toml`.
    #[arg(long, value_name = "PATH")]
    pub policy: Option<PathBuf>,
    /// Path to `config.toml`.
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,
    /// Path to `hooks.toml`.
    #[arg(long, value_name = "PATH")]
    pub hooks: Option<PathBuf>,
    /// Workspace root directory for built-in file/shell tools.
    #[arg(long, value_name = "DIR")]
    pub workspace: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct InferArgs {
    /// Target model alias or `provider:model` identifier (e.g., `sonnet`, `opus`, `gpt-4.1`).
    #[arg(long, value_name = "ALIAS")]
    pub model: String,
    /// Bypass all lifecycle hooks (`AGD_NO_HOOKS=1` semantics) to prevent hook deadlocks.
    #[arg(long)]
    pub no_hooks: bool,
    /// Optional path to a system prompt file.
    #[arg(long, value_name = "PATH")]
    pub system_file: Option<PathBuf>,
    /// Maximum output tokens to generate.
    #[arg(long, value_name = "N")]
    pub max_tokens: Option<u32>,
    /// Emit structured JSON output instead of plain text.
    #[arg(long)]
    pub json: bool,
    /// Path to the `agathodaemond` Unix domain socket.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// User prompt (reads stdin if omitted).
    #[arg(value_name = "PROMPT")]
    pub prompt: Option<String>,
}

impl InferArgs {
    /// Returns `true` when `--no-hooks` was passed or `AGD_NO_HOOKS=1` / `true` is set.
    pub fn hooks_disabled(&self) -> bool {
        self.no_hooks
            || std::env::var_os(ENV_NO_HOOKS)
                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    }

    /// Child-process environment pairs enforcing `AGD_NO_HOOKS=1` without `unsafe` mutation.
    pub fn child_env_pairs(&self) -> Vec<(&'static str, &'static str)> {
        if self.hooks_disabled() {
            vec![(ENV_NO_HOOKS, "1")]
        } else {
            Vec::new()
        }
    }
}

/// Queue routing mode for `agd send`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SendMode {
    FollowUp,
    Steer,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct SendArgs {
    /// Logical source tag (e.g., `cron`, `webhook`, `hook:sleep`).
    #[arg(long, value_name = "TAG")]
    pub source: String,
    /// Queue the message to run after the active Continuum loop settles.
    #[arg(long, conflicts_with = "steer")]
    pub follow_up: bool,
    /// Steer an active Continuum turn immediately after the current tool completes.
    #[arg(long, conflicts_with = "follow_up")]
    pub steer: bool,
    /// Path to the `agathodaemond` Unix domain socket.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// Message payload to submit.
    #[arg(value_name = "MESSAGE")]
    pub message: String,
}

impl SendArgs {
    pub fn mode(&self) -> SendMode {
        if self.steer {
            SendMode::Steer
        } else {
            SendMode::FollowUp
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct CleanArgs {
    /// Path to the `agathodaemond` Unix domain socket.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct ShardArgs {
    #[command(subcommand)]
    pub action: ShardCommand,
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum ShardCommand {
    /// Mount a shard into the Continuum `Present`.
    Mount(ShardMountArgs),
    /// Unmount a shard from the Continuum `Present`.
    Unmount(ShardUnmountArgs),
    /// Refresh mounted shard derivations (`Present::refresh`).
    Refresh(ShardRefreshArgs),
    /// List mounted shards and their `[PIN]`/`[STALE]` status.
    List(ShardListArgs),
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct ShardMountArgs {
    /// Shard slug (`project:<id>`, `topic:<slug>`, `external:<source>`, `agent:<id>`, `swarm:<id>`).
    #[arg(value_name = "SHARD")]
    pub shard: String,
    /// Optional mount alias name under `mounts/<name>`.
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
    /// Apply a Focus lock (`pin = true`) preventing automatic eviction.
    #[arg(long)]
    pub pin: bool,
    /// Path to the `agathodaemond` Unix domain socket.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct ShardUnmountArgs {
    /// Mount name or shard slug to unmount.
    #[arg(value_name = "TARGET")]
    pub target: String,
    /// Path to the `agathodaemond` Unix domain socket.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct ShardRefreshArgs {
    /// Specific mount name or shard slug to refresh (refreshes all if omitted).
    #[arg(value_name = "TARGET")]
    pub target: Option<String>,
    /// Path to the `agathodaemond` Unix domain socket.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct ShardListArgs {
    /// Emit structured JSON output.
    #[arg(long)]
    pub json: bool,
    /// Path to the `agathodaemond` Unix domain socket.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct IntentionArgs {
    #[command(subcommand)]
    pub action: IntentionCommand,
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum IntentionCommand {
    /// Schedule a one-shot or recurring interval intention.
    Add(IntentionAddArgs),
    /// List active scheduled intentions.
    List(IntentionListArgs),
    /// Cancel a scheduled intention by ID.
    Cancel(IntentionCancelArgs),
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct IntentionAddArgs {
    /// Unique identifier for this scheduled intention.
    #[arg(long, value_name = "ID")]
    pub id: String,
    /// Recurring interval in seconds.
    #[arg(long, value_name = "SECS", conflicts_with = "in_secs")]
    pub every_secs: Option<u64>,
    /// One-shot delay in seconds from now (defaults to immediate one-shot if omitted).
    #[arg(long, value_name = "SECS", conflicts_with = "every_secs")]
    pub in_secs: Option<u64>,
    /// Logical source label stored on the intention.
    #[arg(long, value_name = "TAG", default_value = "intention")]
    pub source: String,
    /// Path to the `agathodaemond` Unix domain socket.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// Prompt text to deliver when the intention fires.
    #[arg(value_name = "PROMPT")]
    pub prompt: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct IntentionListArgs {
    /// Emit structured JSON output.
    #[arg(long)]
    pub json: bool,
    /// Path to the `agathodaemond` Unix domain socket.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct IntentionCancelArgs {
    /// Identifier of the scheduled intention to cancel.
    #[arg(value_name = "ID")]
    pub id: String,
    /// Path to the `agathodaemond` Unix domain socket.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct ApprovalActionArgs {
    /// Pending approval ID (e.g. `apr-000001`).
    #[arg(value_name = "ID")]
    pub id: String,
    /// Optional note attached to the decision.
    #[arg(long, value_name = "NOTE")]
    pub note: Option<String>,
    /// Path to the `agathodaemond` Unix domain socket.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct StatusArgs {
    /// Emit structured JSON output.
    #[arg(long)]
    pub json: bool,
    /// Path to the `agathodaemond` Unix domain socket.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct ShutdownArgs {
    /// Path to the `agathodaemond` Unix domain socket.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct BenchArgs {
    /// Emit structured JSON output.
    #[arg(long)]
    pub json: bool,
    /// Optional benchmark suite selector (e.g., `abc`, `cache`, `all`, `models`, `matrix`).
    #[arg(long, value_name = "SUITE")]
    pub suite: Option<String>,
    /// Optional model alias for pricing/cache simulation (e.g. `gemini-flash-lite`, `gemini-flash`, `sonnet`, `gpt-4.1`).
    #[arg(long, value_name = "ALIAS")]
    pub model: Option<String>,
    /// Run the cross-provider multi-model comparison matrix (Gemini Flash-Lite/Flash/Pro, Sonnet, GPT-4.1, DeepSeek).
    #[arg(long)]
    pub all_models: bool,
    /// Path to the `agathodaemond` Unix domain socket.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
}

/// Default Unix socket path for `agathodaemond`.
pub fn default_socket_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|s| !s.is_empty()) {
        PathBuf::from(dir).join("agathodaemon").join("daemon.sock")
    } else {
        std::env::temp_dir().join("agathodaemon").join("daemon.sock")
    }
}

/// Default durable store path (`~/.local/share/agathodaemon/store`).
pub fn default_store_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_DATA_HOME").filter(|s| !s.is_empty()) {
        PathBuf::from(dir).join("agathodaemon").join("store")
    } else if let Some(home) = std::env::var_os("HOME").filter(|s| !s.is_empty()) {
        PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("agathodaemon")
            .join("store")
    } else {
        PathBuf::from(".agathodaemon").join("store")
    }
}

/// Default declarative capability policy path (`~/.config/agathodaemon/policy.toml`).
pub fn default_policy_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
        PathBuf::from(dir).join("agathodaemon").join("policy.toml")
    } else if let Some(home) = std::env::var_os("HOME").filter(|s| !s.is_empty()) {
        PathBuf::from(home)
            .join(".config")
            .join("agathodaemon")
            .join("policy.toml")
    } else {
        PathBuf::from("policy.toml")
    }
}

/// Parse a CLI model alias or `provider:model` specification into a canonical [`ModelId`].
pub fn resolve_model_alias(alias: &str) -> Result<ModelId> {
    let trimmed = alias.trim();
    if trimmed.is_empty() {
        return Err(CliError::InvalidArgument(
            "model alias must not be empty".to_string(),
        ));
    }

    if let Some((provider_raw, model_name)) = trimmed.split_once(':') {
        let model_name = model_name.trim();
        if model_name.is_empty() {
            return Err(CliError::InvalidArgument(format!(
                "missing model name in `{trimmed}`"
            )));
        }
        let provider = match provider_raw.trim().to_ascii_lowercase().as_str() {
            "anthropic" => ProviderId::Anthropic,
            "openai" => ProviderId::OpenAi,
            "gemini" => ProviderId::Gemini,
            "synthetic" | "syn" => ProviderId::Synthetic,
            "local" => ProviderId::Local,
            "agy" => ProviderId::Agy,
            other => {
                return Err(CliError::InvalidArgument(format!(
                    "unknown provider prefix `{other}` in `{trimmed}`"
                )));
            }
        };
        return Ok(ModelId::new(provider, model_name));
    }

    let lower = trimmed.to_ascii_lowercase();
    let resolved = match lower.as_str() {
        "sonnet" => ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-5"),
        "opus" => ModelId::new(ProviderId::Anthropic, "claude-opus-4-1"),
        "haiku" => ModelId::new(ProviderId::Anthropic, "claude-haiku-4-5"),
        "gpt-4o" => ModelId::new(ProviderId::OpenAi, "gpt-4o"),
        "gpt-4.1" => ModelId::new(ProviderId::OpenAi, "gpt-4.1"),
        "gpt-5" => ModelId::new(ProviderId::OpenAi, "gpt-5"),
        "o3" => ModelId::new(ProviderId::OpenAi, "o3"),
        "gemini" | "gemini-pro" => ModelId::new(ProviderId::Gemini, "gemini-2.5-pro"),
        "gemini-flash" => ModelId::new(ProviderId::Gemini, "gemini-2.5-flash"),
        "gemini-flash-lite" | "gemini-lite" => {
            ModelId::new(ProviderId::Gemini, "gemini-2.5-flash-lite")
        }
        "deepseek" => ModelId::new(ProviderId::Synthetic, "deepseek-r1"),
        "kimi" => ModelId::new(ProviderId::Synthetic, "kimi-k3.1-pro"),
        "glm" => ModelId::new(ProviderId::Synthetic, "glm-4.5"),
        "agy" | "agy-flash" => ModelId::new(ProviderId::Agy, "gemini-3.8-flash-high"),
        "agy-lite" | "agy-fast" => ModelId::new(ProviderId::Agy, "gemini-3.8-flash-low"),
        "agy-pro" | "agy-neon" => ModelId::new(ProviderId::Agy, "gemini-4-neon-medium"),
        "agy-high" => ModelId::new(ProviderId::Agy, "gemini-4-neon-high"),
        "local" => ModelId::new(ProviderId::Local, "default"),
        _ if lower.starts_with("claude-") => ModelId::new(ProviderId::Anthropic, trimmed),
        _ if lower.starts_with("gpt-") || lower.starts_with("o3") || lower.starts_with("o4") => {
            ModelId::new(ProviderId::OpenAi, trimmed)
        }
        _ if lower.starts_with("gemini-") => ModelId::new(ProviderId::Gemini, trimmed),
        _ => ModelId::new(ProviderId::Local, trimmed),
    };
    Ok(resolved)
}

/// Parse a shard slug (`continuum`, `project:<id>`, `topic:<slug>`, `external:<source>`,
/// `agent:<id>`, `swarm:<id>`) into [`ShardId`].
pub fn parse_shard_slug(slug: &str) -> Result<ShardId> {
    let trimmed = slug.trim();
    if trimmed == "continuum" {
        return Ok(ShardId::Continuum);
    }
    let Some((kind, id)) = trimmed.split_once(':') else {
        return Err(CliError::InvalidArgument(format!(
            "invalid shard slug `{slug}` (expected `project:<id>`, `topic:<slug>`, or `external:<source>`)"
        )));
    };
    if id.is_empty() {
        return Err(CliError::InvalidArgument(format!(
            "empty shard identifier in `{slug}`"
        )));
    }
    match kind {
        "project" => Ok(ShardId::Project(id.to_string())),
        "topic" => Ok(ShardId::Topic(id.to_string())),
        "external" => Ok(ShardId::External(id.to_string())),
        "agent" => Ok(ShardId::Agent(id.to_string())),
        "swarm" => Ok(ShardId::Swarm(id.to_string())),
        _ => Err(CliError::InvalidArgument(format!(
            "unknown shard kind `{kind}` in `{slug}`"
        ))),
    }
}

/// Mounted shard status summary rendered by `agd shard list` and `agd status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShardSummary {
    pub mount_name: String,
    pub shard: String,
    pub pinned: bool,
    pub stale: bool,
    pub taint: TaintLevel,
}

fn map_ipc_connect_error(socket: &Path, err: IpcError) -> CliError {
    match err {
        IpcError::Io(source) => CliError::DaemonUnavailable {
            socket: socket.to_path_buf(),
            source,
        },
        other => CliError::DaemonProtocol(other.to_string()),
    }
}

fn map_ipc_error(err: IpcError) -> CliError {
    match err {
        IpcError::Remote { message, .. } | IpcError::InferFailed(message) => {
            CliError::DaemonReturned(message)
        }
        IpcError::Io(source) => CliError::Io(source),
        IpcError::Json(source) => CliError::Json(source),
        other => CliError::DaemonProtocol(other.to_string()),
    }
}

async fn connect_client(socket: &Path) -> Result<UnixIpcClient> {
    UnixIpcClient::connect(socket)
        .await
        .map_err(|e| map_ipc_connect_error(socket, e))
}

/// Send one length-prefixed JSON [`IpcRequest`] to `socket` via [`UnixIpcClient`] and await [`IpcResponse`].
pub async fn send_daemon_request(socket: &Path, request: &IpcRequest) -> Result<IpcResponse> {
    let mut client = connect_client(socket).await?;
    let response = client.request(request).await.map_err(map_ipc_error)?;
    if let IpcResponse::Error { message, .. } = response {
        return Err(CliError::DaemonReturned(message));
    }
    Ok(response)
}

/// Dispatch the parsed CLI command.
pub async fn dispatch(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Tui(args) => run_tui_client(args).await,
        Command::Daemon(args) => run_daemon(args).await,
        Command::Infer(args) => run_infer(args).await,
        Command::Send(args) => run_send(args).await,
        Command::Clean(args) => run_clean(args).await,
        Command::Shard(args) => run_shard(args).await,
        Command::Intention(args) => run_intention(args).await,
        Command::Approve(args) => run_approval(args, true).await,
        Command::Deny(args) => run_approval(args, false).await,
        Command::Status(args) => run_status(args).await,
        Command::Shutdown(args) => run_shutdown(args).await,
        Command::Bench(args) => run_bench(args).await,
    }
}

/// Boot and run the live `agathodaemond` Continuum daemon until IPC `Shutdown` or `Ctrl-C`.
pub async fn run_daemon(args: DaemonArgs) -> Result<()> {
    let socket = args.socket.unwrap_or_else(default_socket_path);
    let store = args.store.unwrap_or_else(default_store_dir);
    let policy = args.policy.unwrap_or_else(default_policy_path);
    let config = args.config.unwrap_or_else(default_config_path);
    let hooks = args.hooks.unwrap_or_else(default_hooks_path);
    let workspace = args
        .workspace
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    let cfg = DaemonHostConfig::new(socket, store)
        .with_workspace_root(workspace)
        .with_config_path(config)
        .with_policy_path(policy)
        .with_hooks_path(hooks)
        .with_mcp_path(default_mcp_config_path());

    let daemon = DaemonHost::start(cfg)
        .await
        .map_err(|e| CliError::DaemonProtocol(e.to_string()))?;

    eprintln!(
        "agathodaemond listening on {}",
        daemon.socket_path().display()
    );

    tokio::select! {
        _ = daemon.wait_for_ipc_shutdown() => {}
        res = tokio::signal::ctrl_c() => {
            if let Err(err) = res {
                tracing::warn!(error = %err, "ctrl_c listener error");
            }
        }
    }

    daemon
        .shutdown()
        .await
        .map_err(|e| CliError::DaemonProtocol(e.to_string()))?;
    Ok(())
}

/// Hydrate a complete [`TuiState`] from a daemon [`StreamSnapshotData`] payload.
pub fn hydrate_tui_state(snapshot: &StreamSnapshotData) -> TuiState {
    let mut state = TuiState::new();
    for line in &snapshot.committed_lines {
        state.commit_line(line.clone());
    }
    if !snapshot.provisional_buffer.is_empty() {
        state.begin_provisional_draft();
        state.append_provisional_delta(&snapshot.provisional_buffer);
    }
    apply_status_to_tui(&mut state, &snapshot.status);
    state
}

fn apply_status_to_tui(state: &mut TuiState, status: &DaemonStatusSnapshot) {
    state.set_active(!status.continuum_idle);
    state.ambient.active_model = Some(status.active_model.clone());
    state.ambient.effective_taint = status.effective_taint;
    let prev_kv = state.ambient.kv_cache_hit_pct;
    state.ambient.kv_cache_hit_pct = status.kv_cache_hit_pct;
    if (status.kv_cache_hit_pct - prev_kv).abs() >= 0.05 {
        state.ambient.push_kv_sample(status.kv_cache_hit_pct);
    }
    state.ambient.total_billed_usd = status.total_billed_usd;
    state.ambient.active_workers = status.active_workers;
    state.ambient.mounted_shards = status
        .shards
        .iter()
        .map(|s| MountedShardBadge {
            name: s.mount_name.clone(),
            pinned: s.pinned,
            stale: s.stale,
            taint: s.taint,
        })
        .collect();

    state.now_lane = status
        .pending_approvals
        .iter()
        .map(|p| NowItem {
            id: p.id.clone(),
            title: format!("{:?}", p.category),
            detail: p.reason.clone(),
            kind: NowKind::PolicyApproval {
                principal: "continuum".to_string(),
                tool: format!("{:?}", p.category),
                target: p.target.clone(),
                taint: p.taint,
            },
        })
        .collect();

    if status.queued_follow_ups == 0 {
        state
            .next_lane
            .retain(|item| !matches!(item.kind, NextKind::QueuedFollowUp { .. }));
    } else if !state
        .next_lane
        .iter()
        .any(|item| matches!(item.kind, NextKind::QueuedFollowUp { .. }))
    {
        state.next_lane.push(NextItem {
            id: "queued-followups".to_string(),
            kind: NextKind::QueuedFollowUp {
                source: "daemon".to_string(),
                text: format!("{} queued follow-up(s)", status.queued_follow_ups),
            },
        });
    }
}

fn apply_turn_event_to_tui(state: &mut TuiState, kind: TurnEventKind) {
    match kind {
        TurnEventKind::TurnStarted { .. } => {
            state.set_active(true);
        }
        TurnEventKind::TextDelta { text } => {
            state.append_provisional_delta(&text);
        }
        TurnEventKind::ReasoningDelta { .. } => {}
        TurnEventKind::ToolCallStarted {
            tool_call_id,
            tool_name,
        } => {
            state.commit_line(format!("[tool] {tool_name} ({tool_call_id})"));
        }
        TurnEventKind::ToolCallFinished {
            tool_call_id,
            is_error,
        } => {
            if is_error {
                state.commit_line(format!("[tool_err] {tool_call_id}"));
            }
        }
        TurnEventKind::StopBlocked {
            reason,
            retry_count,
        } => {
            state.discard_provisional_draft();
            state.commit_line(format!("[stop_blocked #{retry_count}] {reason}"));
        }
        TurnEventKind::SteerInjected { message } => {
            state.commit_line(format!("[steer] {message}"));
        }
        TurnEventKind::AttentionUpdate { lane, summary } => {
            state.commit_line(format!("[{lane:?}] {summary}"));
        }
        TurnEventKind::TurnFinished { outcome } => {
            state.commit_provisional_draft();
            if !matches!(outcome, TurnOutcome::Completed) {
                state.commit_line(format!("[turn] {outcome:?}"));
            }
        }
    }
}

fn write_frame_to_stdout(frame: &str) -> Result<()> {
    if frame.is_empty() {
        return Ok(());
    }
    let mut stdout = io::stdout().lock();
    stdout.write_all(frame.as_bytes())?;
    stdout.flush()?;
    Ok(())
}

async fn run_tui_client(args: TuiArgs) -> Result<()> {
    let socket = args.socket.unwrap_or_else(default_socket_path);
    let mut client = connect_client(&socket).await?;
    let snapshot = client.stream_snapshot().await.map_err(map_ipc_error)?;
    let mut state = hydrate_tui_state(&snapshot);
    let mut renderer = DiffRenderer::new();

    if args.once || !is_stdin_tty() || !is_stdout_tty() {
        let (width, height) = terminal_size().map_or((args.width, args.height), |s| (s.cols, s.rows));
        let frame = renderer.render(&state, width, height);
        write_frame_to_stdout(&frame)?;
        let _ = client.client_detach().await;
        return Ok(());
    }

    let mut tty_guard = RawTtyGuard::acquire_stdin()?;
    tty_guard.enter_alt_screen()?;

    let (mut width, mut height) =
        terminal_size().map_or((args.width, args.height), |s| (s.cols, s.rows));
    let initial_frame = renderer.render(&state, width, height);
    write_frame_to_stdout(&initial_frame)?;

    let (key_tx, mut key_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut stdin = io::stdin();
        let mut buf = [0u8; 256];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if key_tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });

    let mut pending_bytes = Vec::new();
    let mut last_seen_event_id = snapshot.latest_event_id;
    let mut preferred_model_override: Option<String> = None;
    let mut poll_tick = tokio::time::interval(Duration::from_millis(60));
    poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        let mut needs_render = false;

        tokio::select! {
            maybe_bytes = key_rx.recv() => {
                let Some(bytes) = maybe_bytes else {
                    break;
                };
                pending_bytes.extend_from_slice(&bytes);

                let mut should_quit = false;
                while let Some((key, consumed)) = parse_key_sequence(&pending_bytes) {
                    pending_bytes.drain(..consumed);
                    match state.handle_key(key) {
                        InputAction::Noop => {}
                        InputAction::Redraw => {
                            needs_render = true;
                        }
                        InputAction::Dispatch(action) => {
                            needs_render = true;
                            match action {
                                UserAction::Quit => {
                                    should_quit = true;
                                    break;
                                }
                                UserAction::ScrollUp(_) | UserAction::ScrollDown(_) => {}
                                UserAction::StartTurn(msg) => {
                                    state.set_active(true);
                                    state.commit_line(format!("User: {msg}"));
                                    if let Err(err) = client
                                        .submit_prompt(
                                            "tui",
                                            SubmitQueueMode::StartOrSteer,
                                            msg,
                                            preferred_model_override.clone(),
                                        )
                                        .await
                                    {
                                        state.commit_line(format!("[ipc_error] {err}"));
                                    }
                                }
                                UserAction::Steer(msg) => {
                                    if let Err(err) = client
                                        .submit_prompt(
                                            "tui",
                                            SubmitQueueMode::Steer,
                                            msg,
                                            preferred_model_override.clone(),
                                        )
                                        .await
                                    {
                                        state.commit_line(format!("[ipc_error] {err}"));
                                    }
                                }
                                UserAction::FollowUp(msg) => {
                                    if let Err(err) = client
                                        .submit_prompt(
                                            "tui",
                                            SubmitQueueMode::FollowUp,
                                            msg,
                                            preferred_model_override.clone(),
                                        )
                                        .await
                                    {
                                        state.commit_line(format!("[ipc_error] {err}"));
                                    }
                                }
                                UserAction::Clean => {
                                    match client.clean().await {
                                        Ok(rep) => {
                                            state.commit_line(format!(
                                                "[clean] unmounted {} external shard(s); taint={:?}",
                                                rep.unmounted_external.len(),
                                                rep.effective_taint
                                            ));
                                        }
                                        Err(err) => state.commit_line(format!("[clean_err] {err}")),
                                    }
                                }
                                UserAction::ApproveNow { id } => {
                                    if let Err(err) = client.resolve_approval(id, true, None).await {
                                        state.commit_line(format!("[approve_err] {err}"));
                                    }
                                }
                                UserAction::DenyNow { id, note } => {
                                    if let Err(err) = client.resolve_approval(id, false, Some(note)).await {
                                        state.commit_line(format!("[deny_err] {err}"));
                                    }
                                }
                                UserAction::MountShard { shard, name, pin } => {
                                    match parse_shard_slug(&shard) {
                                        Ok(shard_id) => match client.shard_mount(shard_id, name, pin).await {
                                            Ok(msg) => state.commit_line(format!("[shard] {msg}")),
                                            Err(err) => state.commit_line(format!("[shard_err] {err}")),
                                        },
                                        Err(err) => state.commit_line(format!("[shard_err] {err}")),
                                    }
                                }
                                UserAction::UnmountShard { target } => {
                                    match client.shard_unmount(target).await {
                                        Ok(msg) => state.commit_line(format!("[shard] {msg}")),
                                        Err(err) => state.commit_line(format!("[shard_err] {err}")),
                                    }
                                }
                                UserAction::RefreshShard { target } => {
                                    match client.shard_refresh(target).await {
                                        Ok(msg) => state.commit_line(format!("[shard] {msg}")),
                                        Err(err) => state.commit_line(format!("[shard_err] {err}")),
                                    }
                                }
                                UserAction::ListShards => {
                                    match client.shard_list().await {
                                        Ok(shards) => {
                                            if shards.is_empty() {
                                                state.commit_line("[shards] (none mounted)");
                                            } else {
                                                for s in shards {
                                                    let pin = if s.pinned { " [PIN]" } else { "" };
                                                    let stale = if s.stale { " [STALE]" } else { "" };
                                                    state.commit_line(format!(
                                                        "[shard] {} -> {} ({:?}){pin}{stale}",
                                                        s.mount_name,
                                                        s.shard.slug(),
                                                        s.taint
                                                    ));
                                                }
                                            }
                                        }
                                        Err(err) => state.commit_line(format!("[shard_err] {err}")),
                                    }
                                }
                                UserAction::SwitchModel { model } => {
                                    preferred_model_override = Some(model.clone());
                                    state.commit_line(format!("[model] active model set to {model}"));
                                }
                            }
                        }
                    }
                }
                if should_quit {
                    break;
                }
                if !pending_bytes.is_empty()
                    && let Err(err) = std::str::from_utf8(&pending_bytes)
                    && let Some(bad_len) = err.error_len()
                {
                    let drop_n = err.valid_up_to() + bad_len;
                    pending_bytes.drain(..drop_n.max(1));
                }
            }
            _ = poll_tick.tick() => {
                if let Some(sz) = terminal_size()
                    && (sz.cols != width || sz.rows != height)
                {
                    width = sz.cols;
                    height = sz.rows;
                    needs_render = true;
                }

                if let Ok(replay) = client.client_attach(last_seen_event_id).await {
                    if replay.gap_detected {
                        if let Ok(fresh) = client.stream_snapshot().await {
                            state = hydrate_tui_state(&fresh);
                            last_seen_event_id = fresh.latest_event_id;
                            needs_render = true;
                        }
                    } else if !replay.events.is_empty() {
                        for ev in replay.events {
                            last_seen_event_id = Some(ev.event_id);
                            apply_turn_event_to_tui(&mut state, ev.kind);
                        }
                        needs_render = true;
                    }
                }

                if let Ok(status) = client.status().await {
                    let prev_ambient = state.ambient.clone();
                    let prev_now = state.now_lane.clone();
                    let prev_next = state.next_lane.clone();
                    apply_status_to_tui(&mut state, &status);
                    if state.ambient != prev_ambient
                        || state.now_lane != prev_now
                        || state.next_lane != prev_next
                    {
                        needs_render = true;
                    }
                }
            }
        }

        if needs_render {
            let frame = renderer.render(&state, width, height);
            write_frame_to_stdout(&frame)?;
        }
    }

    let _ = client.client_detach().await;
    let _ = tty_guard.leave_alt_screen();
    drop(tty_guard);
    Ok(())
}

async fn run_infer(args: InferArgs) -> Result<()> {
    let no_hooks = args.hooks_disabled();
    let model_id = resolve_model_alias(&args.model)?;
    let system_prompt = args
        .system_file
        .as_deref()
        .map(std::fs::read_to_string)
        .transpose()?;
    let prompt = match args.prompt {
        Some(p) => p,
        None => {
            let mut buf = String::new();
            io::stdin().read_to_string(&mut buf)?;
            buf
        }
    };
    if prompt.trim().is_empty() {
        return Err(CliError::InvalidArgument(
            "infer prompt must not be empty".to_string(),
        ));
    }

    let socket = args.socket.unwrap_or_else(default_socket_path);
    let mut client = connect_client(&socket).await?;
    let resp = client
        .infer(InferRequest {
            model_alias: args.model,
            system_prompt,
            prompt,
            json_mode: args.json,
            no_hooks,
            max_output_tokens: args.max_tokens,
            temperature: None,
        })
        .await
        .map_err(map_ipc_error)?;

    if args.json {
        let billed_model = resolve_model_alias(&resp.model).unwrap_or(model_id);
        let pricing = ModelPricing::for_model(&billed_model);
        let cost_usd = resp.usage.cost_usd(&pricing);
        let out = serde_json::json!({
            "model": resp.model,
            "text": resp.output_text,
            "json_output": resp.json_output,
            "usage": resp.usage,
            "cost_usd": cost_usd,
            "no_hooks": resp.no_hooks_enforced,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!("{}", resp.output_text);
    }
    Ok(())
}

async fn run_send(args: SendArgs) -> Result<()> {
    let mode = match args.mode() {
        SendMode::Steer => SubmitQueueMode::Steer,
        SendMode::FollowUp => SubmitQueueMode::FollowUp,
    };
    let socket = args.socket.unwrap_or_else(default_socket_path);
    let mut client = connect_client(&socket).await?;
    let detail = client
        .submit_prompt(args.source, mode, args.message, None)
        .await
        .map_err(map_ipc_error)?;
    println!("{detail}");
    Ok(())
}

async fn run_clean(args: CleanArgs) -> Result<()> {
    let socket = args.socket.unwrap_or_else(default_socket_path);
    let mut client = connect_client(&socket).await?;
    let rep = client.clean().await.map_err(map_ipc_error)?;
    println!(
        "cleaned {} external shard(s); effective_taint={:?}; rebased={}",
        rep.unmounted_external.len(),
        rep.effective_taint,
        rep.rebased
    );
    Ok(())
}

async fn run_shard(args: ShardArgs) -> Result<()> {
    match args.action {
        ShardCommand::Mount(mount) => {
            let shard = parse_shard_slug(&mount.shard)?;
            let socket = mount.socket.unwrap_or_else(default_socket_path);
            let mut client = connect_client(&socket).await?;
            let msg = client
                .shard_mount(shard, mount.name, mount.pin)
                .await
                .map_err(map_ipc_error)?;
            println!("{msg}");
            Ok(())
        }
        ShardCommand::Unmount(unmount) => {
            let socket = unmount.socket.unwrap_or_else(default_socket_path);
            let mut client = connect_client(&socket).await?;
            let msg = client
                .shard_unmount(unmount.target)
                .await
                .map_err(map_ipc_error)?;
            println!("{msg}");
            Ok(())
        }
        ShardCommand::Refresh(refresh) => {
            let socket = refresh.socket.unwrap_or_else(default_socket_path);
            let mut client = connect_client(&socket).await?;
            let msg = client
                .shard_refresh(refresh.target)
                .await
                .map_err(map_ipc_error)?;
            println!("{msg}");
            Ok(())
        }
        ShardCommand::List(list) => {
            let socket = list.socket.unwrap_or_else(default_socket_path);
            let mut client = connect_client(&socket).await?;
            let shards = client.shard_list().await.map_err(map_ipc_error)?;
            let summaries: Vec<ShardSummary> = shards
                .into_iter()
                .map(|s| ShardSummary {
                    mount_name: s.mount_name,
                    shard: s.shard.slug(),
                    pinned: s.pinned,
                    stale: s.stale,
                    taint: s.taint,
                })
                .collect();

            if list.json {
                println!("{}", serde_json::to_string_pretty(&summaries)?);
            } else if summaries.is_empty() {
                println!("(no mounted shards)");
            } else {
                for s in summaries {
                    let pin = if s.pinned { " [PIN]" } else { "" };
                    let stale = if s.stale { " [STALE]" } else { "" };
                    println!("{} -> {} ({:?}){pin}{stale}", s.mount_name, s.shard, s.taint);
                }
            }
            Ok(())
        }
    }
}

fn current_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

async fn run_intention(args: IntentionArgs) -> Result<()> {
    match args.action {
        IntentionCommand::Add(add) => {
            if add.id.trim().is_empty() {
                return Err(CliError::InvalidArgument(
                    "intention --id must not be empty".to_string(),
                ));
            }
            if add.prompt.trim().is_empty() {
                return Err(CliError::InvalidArgument(
                    "intention prompt must not be empty".to_string(),
                ));
            }
            let now_ms = current_epoch_ms();
            let mut intention = if let Some(every) = add.every_secs {
                let interval_ms = every.saturating_mul(1_000).max(1_000);
                Intention::interval(
                    add.id,
                    add.prompt,
                    interval_ms,
                    now_ms.saturating_add(interval_ms),
                    now_ms,
                )
            } else {
                let delay_ms = add.in_secs.unwrap_or(0).saturating_mul(1_000);
                Intention::once(add.id, add.prompt, now_ms.saturating_add(delay_ms), now_ms)
            };
            intention.source = add.source;

            let socket = add.socket.unwrap_or_else(default_socket_path);
            let mut client = connect_client(&socket).await?;
            let msg = client
                .intention_add(intention)
                .await
                .map_err(map_ipc_error)?;
            println!("{msg}");
            Ok(())
        }
        IntentionCommand::List(list) => {
            let socket = list.socket.unwrap_or_else(default_socket_path);
            let mut client = connect_client(&socket).await?;
            let intentions = client.intention_list().await.map_err(map_ipc_error)?;
            if list.json {
                println!("{}", serde_json::to_string_pretty(&intentions)?);
            } else if intentions.is_empty() {
                println!("(no scheduled intentions)");
            } else {
                for item in intentions {
                    println!(
                        "{} [{}] enabled={} fired={} next_ms={} :: {}",
                        item.id,
                        item.source,
                        item.enabled,
                        item.fired_count,
                        item.schedule.next_fire_ms(),
                        item.prompt
                    );
                }
            }
            Ok(())
        }
        IntentionCommand::Cancel(cancel) => {
            let socket = cancel.socket.unwrap_or_else(default_socket_path);
            let mut client = connect_client(&socket).await?;
            let msg = client
                .intention_cancel(cancel.id)
                .await
                .map_err(map_ipc_error)?;
            println!("{msg}");
            Ok(())
        }
    }
}

async fn run_approval(args: ApprovalActionArgs, approve: bool) -> Result<()> {
    let socket = args.socket.unwrap_or_else(default_socket_path);
    let mut client = connect_client(&socket).await?;
    let msg = client
        .resolve_approval(args.id, approve, args.note)
        .await
        .map_err(map_ipc_error)?;
    println!("{msg}");
    Ok(())
}

async fn run_status(args: StatusArgs) -> Result<()> {
    let socket = args.socket.unwrap_or_else(default_socket_path);
    let mut client = connect_client(&socket).await?;
    let status = client.status().await.map_err(map_ipc_error)?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&status)?);
    } else {
        let state_label = if status.continuum_idle { "IDLE" } else { "ACTIVE" };
        let taint_label = match status.effective_taint {
            TaintLevel::TrustedUser => "TRUSTED",
            TaintLevel::LocalRepo => "LOCAL",
            TaintLevel::UntrustedExternal => "UNTRUSTED",
        };
        println!(
            "status={} model={} taint={} kv_hit={:.1}% billed=${:.4} workers={} now={} steers={} follow_ups={} shards={} intentions={} sleep_triggers={}",
            state_label,
            status.active_model,
            taint_label,
            status.kv_cache_hit_pct,
            status.total_billed_usd,
            status.active_workers,
            status.pending_approvals.len(),
            status.queued_steers,
            status.queued_follow_ups,
            status.shards.len(),
            status.intentions_count,
            status.sleep_triggers
        );
    }
    Ok(())
}

async fn run_shutdown(args: ShutdownArgs) -> Result<()> {
    let socket = args.socket.unwrap_or_else(default_socket_path);
    let mut client = connect_client(&socket).await?;
    client.shutdown_daemon().await.map_err(map_ipc_error)?;
    println!("daemon shutdown requested");
    Ok(())
}

async fn run_bench(args: BenchArgs) -> Result<()> {
    let _ = &args.socket;
    let is_matrix = args.all_models
        || matches!(
            args.suite.as_deref().map(str::trim),
            Some("models") | Some("matrix")
        );
    if is_matrix {
        let matrix = agd_runtime::bench::run_multi_model_matrix();
        if args.json {
            println!("{}", serde_json::to_string_pretty(&matrix)?);
        } else {
            print!("{}", matrix.to_markdown());
        }
        return Ok(());
    }

    let report = if let Some(alias) = &args.model {
        let model_id = resolve_model_alias(alias)?;
        agd_runtime::bench::run_canonical_benchmark_for_model(model_id)
    } else {
        agd_runtime::bench::run_canonical_benchmark()
    };
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", report.to_markdown());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_core::policy::ActionCategory;
    use agd_core::pricing::UsageReport;
    use agd_runtime::scheduler::PendingApproval;

    #[test]
    fn parses_infer_no_hooks_model_and_json() {
        let cli = Cli::try_parse_from([
            "agd",
            "infer",
            "--no-hooks",
            "--model",
            "sonnet",
            "--json",
            "summarize diff",
        ])
        .expect("valid infer cli");

        match cli.command {
            Command::Infer(args) => {
                assert!(args.no_hooks);
                assert!(args.hooks_disabled());
                assert_eq!(args.child_env_pairs(), vec![("AGD_NO_HOOKS", "1")]);
                assert_eq!(args.model, "sonnet");
                assert!(args.json);
                assert_eq!(args.prompt.as_deref(), Some("summarize diff"));
                assert_eq!(
                    resolve_model_alias(&args.model).unwrap(),
                    ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-5")
                );
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parses_infer_system_file_and_max_tokens() {
        let cli = Cli::try_parse_from([
            "agd",
            "infer",
            "--model",
            "opus",
            "--system-file",
            "/tmp/sys.txt",
            "--max-tokens",
            "2048",
        ])
        .expect("valid infer options");

        match cli.command {
            Command::Infer(args) => {
                assert_eq!(args.model, "opus");
                assert_eq!(args.system_file, Some(PathBuf::from("/tmp/sys.txt")));
                assert_eq!(args.max_tokens, Some(2048));
                assert!(!args.no_hooks);
                assert!(args.prompt.is_none());
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parses_send_source_steer_and_rejects_conflicting_flags() {
        let cli = Cli::try_parse_from([
            "agd",
            "send",
            "--source",
            "cron",
            "--steer",
            "abort current run",
        ])
        .expect("valid send --steer");

        match cli.command {
            Command::Send(args) => {
                assert_eq!(args.source, "cron");
                assert!(args.steer);
                assert!(!args.follow_up);
                assert_eq!(args.mode(), SendMode::Steer);
                assert_eq!(args.message, "abort current run");
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let follow = Cli::try_parse_from([
            "agd",
            "send",
            "--source",
            "hook:sleep",
            "--follow-up",
            "compact topic",
        ])
        .expect("valid send --follow-up");
        match follow.command {
            Command::Send(args) => {
                assert_eq!(args.mode(), SendMode::FollowUp);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let conflict = Cli::try_parse_from([
            "agd",
            "send",
            "--source",
            "cron",
            "--steer",
            "--follow-up",
            "invalid",
        ]);
        assert!(
            conflict.is_err(),
            "--steer and --follow-up must be mutually exclusive"
        );
    }

    #[test]
    fn parses_clean_shard_daemon_tui_intention_approval_status_and_bench() {
        let clean = Cli::try_parse_from(["agd", "clean", "--socket", "/tmp/agd.sock"])
            .expect("valid clean");
        assert_eq!(
            clean.command,
            Command::Clean(CleanArgs {
                socket: Some(PathBuf::from("/tmp/agd.sock")),
            })
        );

        let shard_mount = Cli::try_parse_from([
            "agd",
            "shard",
            "mount",
            "project:abc123",
            "--name",
            "main",
            "--pin",
        ])
        .expect("valid shard mount");
        match shard_mount.command {
            Command::Shard(ShardArgs {
                action: ShardCommand::Mount(m),
            }) => {
                assert_eq!(m.shard, "project:abc123");
                assert_eq!(m.name.as_deref(), Some("main"));
                assert!(m.pin);
                assert_eq!(
                    parse_shard_slug(&m.shard).unwrap(),
                    ShardId::Project("abc123".into())
                );
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let daemon = Cli::try_parse_from([
            "agd",
            "daemon",
            "--socket",
            "/tmp/d.sock",
            "--store",
            "/tmp/store",
            "--policy",
            "/tmp/policy.toml",
            "--config",
            "/tmp/config.toml",
            "--hooks",
            "/tmp/hooks.toml",
            "--workspace",
            "/tmp/ws",
        ])
        .expect("valid daemon");
        assert_eq!(
            daemon.command,
            Command::Daemon(DaemonArgs {
                socket: Some(PathBuf::from("/tmp/d.sock")),
                store: Some(PathBuf::from("/tmp/store")),
                policy: Some(PathBuf::from("/tmp/policy.toml")),
                config: Some(PathBuf::from("/tmp/config.toml")),
                hooks: Some(PathBuf::from("/tmp/hooks.toml")),
                workspace: Some(PathBuf::from("/tmp/ws")),
            })
        );

        let tui = Cli::try_parse_from(["agd", "tui", "--socket", "/tmp/d.sock", "--once"])
            .expect("valid tui");
        match tui.command {
            Command::Tui(args) => {
                assert_eq!(args.socket, Some(PathBuf::from("/tmp/d.sock")));
                assert!(args.once);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let intention_add = Cli::try_parse_from([
            "agd",
            "intention",
            "add",
            "--id",
            "morning",
            "--every-secs",
            "3600",
            "check build",
        ])
        .expect("valid intention add");
        match intention_add.command {
            Command::Intention(IntentionArgs {
                action: IntentionCommand::Add(a),
            }) => {
                assert_eq!(a.id, "morning");
                assert_eq!(a.every_secs, Some(3600));
                assert!(a.in_secs.is_none());
                assert_eq!(a.prompt, "check build");
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let approve = Cli::try_parse_from(["agd", "approve", "apr-000001", "--note", "ok"])
            .expect("valid approve");
        assert_eq!(
            approve.command,
            Command::Approve(ApprovalActionArgs {
                id: "apr-000001".into(),
                note: Some("ok".into()),
                socket: None,
            })
        );

        let deny = Cli::try_parse_from(["agd", "deny", "apr-000002", "--note", "nope"])
            .expect("valid deny");
        assert_eq!(
            deny.command,
            Command::Deny(ApprovalActionArgs {
                id: "apr-000002".into(),
                note: Some("nope".into()),
                socket: None,
            })
        );

        let shutdown = Cli::try_parse_from(["agd", "shutdown", "--socket", "/tmp/d.sock"])
            .expect("valid shutdown");
        assert_eq!(
            shutdown.command,
            Command::Shutdown(ShutdownArgs {
                socket: Some(PathBuf::from("/tmp/d.sock")),
            })
        );

        let intention_list =
            Cli::try_parse_from(["agd", "intention", "list", "--json"]).expect("valid list");
        assert!(matches!(
            intention_list.command,
            Command::Intention(IntentionArgs {
                action: IntentionCommand::List(IntentionListArgs { json: true, .. })
            })
        ));

        let intention_cancel =
            Cli::try_parse_from(["agd", "intention", "cancel", "morning"]).expect("valid cancel");
        assert!(matches!(
            intention_cancel.command,
            Command::Intention(IntentionArgs {
                action: IntentionCommand::Cancel(IntentionCancelArgs { ref id, .. })
            }) if id == "morning"
        ));

        let status = Cli::try_parse_from(["agd", "status", "--json"]).expect("valid status");
        assert_eq!(
            status.command,
            Command::Status(StatusArgs {
                json: true,
                socket: None,
            })
        );

        let bench = Cli::try_parse_from(["agd", "bench", "--json"]).expect("valid bench");
        assert_eq!(
            bench.command,
            Command::Bench(BenchArgs {
                json: true,
                suite: None,
                model: None,
                all_models: false,
                socket: None,
            })
        );

        let bench_model =
            Cli::try_parse_from(["agd", "bench", "--model", "gemini-flash-lite"])
                .expect("valid bench --model");
        assert_eq!(
            bench_model.command,
            Command::Bench(BenchArgs {
                json: false,
                suite: None,
                model: Some("gemini-flash-lite".into()),
                all_models: false,
                socket: None,
            })
        );

        let bench_matrix =
            Cli::try_parse_from(["agd", "bench", "--all-models"]).expect("valid bench --all-models");
        assert_eq!(
            bench_matrix.command,
            Command::Bench(BenchArgs {
                json: false,
                suite: None,
                model: None,
                all_models: true,
                socket: None,
            })
        );
    }

    #[test]
    fn resolves_model_aliases_and_shard_slugs() {
        assert_eq!(
            resolve_model_alias("sonnet").unwrap(),
            ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-5")
        );
        assert_eq!(
            resolve_model_alias("gpt-4.1").unwrap(),
            ModelId::new(ProviderId::OpenAi, "gpt-4.1")
        );
        assert_eq!(
            resolve_model_alias("gemini-flash").unwrap(),
            ModelId::new(ProviderId::Gemini, "gemini-2.5-flash")
        );
        assert_eq!(
            resolve_model_alias("gemini-flash-lite").unwrap(),
            ModelId::new(ProviderId::Gemini, "gemini-2.5-flash-lite")
        );
        assert_eq!(
            resolve_model_alias("synthetic:kimi-k3.1-pro").unwrap(),
            ModelId::new(ProviderId::Synthetic, "kimi-k3.1-pro")
        );
        assert_eq!(
            resolve_model_alias("local:qwen3-32b").unwrap(),
            ModelId::new(ProviderId::Local, "qwen3-32b")
        );

        assert_eq!(
            parse_shard_slug("external:mcp-fetch").unwrap(),
            ShardId::External("mcp-fetch".into())
        );
        assert_eq!(
            parse_shard_slug("topic:architecture").unwrap(),
            ShardId::Topic("architecture".into())
        );
        assert!(parse_shard_slug("unknown:foo").is_err());
    }

    #[test]
    fn ipc_request_json_roundtrip_and_tui_hydration() {
        let req = IpcRequest::Infer(InferRequest {
            model_alias: "sonnet".into(),
            system_prompt: None,
            prompt: "hello".into(),
            json_mode: false,
            no_hooks: true,
            max_output_tokens: Some(512),
            temperature: None,
        });
        let encoded = serde_json::to_string(&req).unwrap();
        let decoded: IpcRequest = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, req);

        let snap = StreamSnapshotData {
            committed_lines: vec!["User: ping".into()],
            provisional_buffer: "partial reply".into(),
            status: DaemonStatusSnapshot {
                continuum_idle: false,
                active_model: "sonnet".into(),
                effective_taint: TaintLevel::UntrustedExternal,
                kv_cache_hit_pct: 75.0,
                total_billed_usd: 0.0123,
                total_usage: UsageReport::default(),
                llm_calls: 0,
                active_workers: 1,
                pending_approvals: vec![PendingApproval {
                    id: "apr-000001".into(),
                    category: ActionCategory::HostShell,
                    target: "echo hi".into(),
                    reason: "confirm".into(),
                    taint: TaintLevel::TrustedUser,
                    requested_ms: 100,
                }],
                queued_steers: 0,
                queued_follow_ups: 1,
                shards: Vec::new(),
                intentions_count: 1,
                sleep_triggers: 0,
            },
            latest_event_id: Some(7),
        };

        let mut state = hydrate_tui_state(&snap);
        assert_eq!(state.ambient.status, crate::tui::ContinuumStatus::Active);
        assert_eq!(state.ambient.effective_taint, TaintLevel::UntrustedExternal);
        assert_eq!(state.now_lane.len(), 1);
        assert_eq!(state.next_lane.len(), 1);
        assert!(state.is_provisional());

        apply_turn_event_to_tui(
            &mut state,
            TurnEventKind::TextDelta {
                text: " +more".into(),
            },
        );
        apply_turn_event_to_tui(
            &mut state,
            TurnEventKind::TurnFinished {
                outcome: TurnOutcome::Completed,
            },
        );
        assert!(!state.is_provisional());
        assert!(state.stream_lines.contains(&"partial reply +more".to_string()));
    }
}
