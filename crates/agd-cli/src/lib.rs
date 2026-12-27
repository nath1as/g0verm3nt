#![forbid(unsafe_code)]
#![warn(clippy::all)]

//! CLI command surface, IPC wire client, daemon launcher, and differential 3-lane terminal UI for `agd`.

pub mod agatho;
pub mod apperception;
pub mod eval;
pub mod shim;
pub mod store;

use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use agd_core::pricing::{ModelPricing, UsageReportExt};
use agd_core::schema::{CoreError, ModelId, ShardId, TaintLevel};
use agd_providers::ProviderError;
use agd_runtime::config::{default_config_path, default_hooks_path};
use agd_runtime::daemon::{DaemonHost, DaemonHostConfig};
use agd_runtime::ipc::{
    ClientInfo, InferRequest, IpcError, IpcRequest, IpcResponse, SubmitQueueMode, UnixIpcClient,
};
use agd_runtime::mcp::default_mcp_config_path;
use agd_runtime::scheduler::Intention;
use clap::{Args, Parser, Subcommand};
use serde::{Deserialize, Serialize};
use thiserror::Error;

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
    /// Another instance took the store's home; this daemon stopped (exit status
    /// [`agd_runtime::store_home::EXIT_FENCED`]).
    #[error("{}", agd_runtime::store_home::FENCED_NOTICE)]
    Fenced,
}

impl CliError {
    /// The process exit status: 75 for a fenced daemon, 1 for everything else.
    pub fn exit_status(&self) -> u8 {
        match self {
            CliError::Fenced => agd_runtime::store_home::EXIT_FENCED,
            _ => 1,
        }
    }
}

pub type Result<T> = std::result::Result<T, CliError>;

/// Top-level `agd` CLI definition.
#[derive(Debug, Clone, PartialEq, Parser)]
#[command(
    name = "agd",
    version,
    about = "agathodaemon personal computer-wide AI Continuum harness"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Clone, PartialEq, Subcommand)]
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
    /// Print the daemon's stream snapshot (structured transcript included) as JSON.
    #[command(hide = true)]
    Snapshot(SnapshotArgs),
    /// Show what the mind is holding and how full its context is.
    Context(ContextArgs),
    /// Measured and estimated cost, cache, quality and latency figures (`/agatho`).
    Agatho(AgathoArgs),
    /// The decision record of the small decider: inspect stats or export JSONL.
    Apperception(ApperceptionArgs),
    /// Gracefully shut down the running `agathodaemond` daemon.
    Shutdown(ShutdownArgs),
    /// Run or inspect empirical A/B/C KV-cache and cost benchmarks.
    Bench(BenchArgs),
    /// Run a local loopback proxy shim enabling automatic delta wire transport for unmodified harnesses.
    Shim(shim::ShimArgs),
    /// The controlled experiment: agathodaemon against a plain append-only loop on tasks with a check.
    Eval(eval::EvalArgs),
    /// What the store holds and how to take it elsewhere (`usage`, `export`, `import-state`).
    #[command(hide = true)]
    Store(store::StoreArgs),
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
pub struct SnapshotArgs {
    /// Emit JSON (the only format; accepted for symmetry with `status --json`).
    #[arg(long)]
    pub json: bool,
    /// Path to the `agathodaemond` Unix domain socket.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct ContextArgs {
    /// Emit the daemon's answer as JSON.
    #[arg(long)]
    pub json: bool,
    /// Path to the `agathodaemond` Unix domain socket.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct AgathoArgs {
    /// Window: `turn`, `hour`, `day` (default), `week` or `all`.
    #[arg(long, value_name = "WINDOW", default_value = "day", value_parser = parse_window_arg)]
    pub window: agd_proto::AgathoWindow,
    /// Emit the report as JSON.
    #[arg(long)]
    pub json: bool,
    /// Path to the `agathodaemond` Unix domain socket.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct ApperceptionArgs {
    #[command(subcommand)]
    pub action: ApperceptionCommand,
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum ApperceptionCommand {
    /// Write the decision record as JSON lines on stdout (it holds the user's words, secrets
    /// redacted: the future training and evaluation set).
    Export(ApperceptionExportArgs),
    /// Count the recorded decisions by question kind.
    Stats(ApperceptionStatsArgs),
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct ApperceptionExportArgs {
    /// Only this question kind (`route`, `is_command`).
    #[arg(long, value_name = "KIND")]
    pub kind: Option<String>,
    /// Only records of the last this many days.
    #[arg(long, value_name = "DAYS")]
    pub since: Option<u64>,
    /// One JSON object per line (the only format; accepted for clarity).
    #[arg(long)]
    pub jsonl: bool,
    /// Path to the durable Continuum store directory (reads `<DIR>/aex` directly).
    #[arg(long, value_name = "DIR")]
    pub store: Option<PathBuf>,
    /// Write JSONL records to FILE instead of stdout.
    #[arg(long, value_name = "FILE")]
    pub out: Option<PathBuf>,
    /// Path to the `agathodaemond` Unix domain socket.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct ApperceptionStatsArgs {
    /// Path to the durable Continuum store directory (reads `<DIR>/aex` directly).
    #[arg(long, value_name = "DIR")]
    pub store: Option<PathBuf>,
    /// Emit structured JSON summary.
    #[arg(long)]
    pub json: bool,
    /// Path to the `agathodaemond` Unix domain socket.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
}

fn parse_window_arg(s: &str) -> std::result::Result<agd_proto::AgathoWindow, String> {
    agatho::parse_window(s).ok_or_else(|| format!("unknown window `{s}`: use turn, hour, day, week or all"))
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
    } else if let Some(runtime) = user_runtime_dir() {
        // The daemon resolves `XDG_RUNTIME_DIR` from its *own* environment, so a
        // client started without it has to look in the same place instead of /tmp.
        // Otherwise `agd agatho` reports "daemon unavailable" while the daemon is
        // running and recording -- which makes a headless client look like no data
        // (systemd units, CI, agent sandboxes, `env -u XDG_RUNTIME_DIR`).
        runtime.join("agathodaemon").join("daemon.sock")
    } else {
        std::env::temp_dir().join("agathodaemon").join("daemon.sock")
    }
}

/// `/run/user/<uid>`, when it exists: the usual `XDG_RUNTIME_DIR` for a login
/// session, and where the daemon's socket lands when the client's environment
/// does not carry the variable.
#[cfg(unix)]
fn user_runtime_dir() -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let uid = std::fs::metadata("/proc/self").ok()?.uid();
    let dir = PathBuf::from(format!("/run/user/{uid}"));
    dir.is_dir().then_some(dir)
}

#[cfg(not(unix))]
fn user_runtime_dir() -> Option<PathBuf> {
    None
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

    if let Some(model) = agd_runtime::config::parse_model_spec(trimmed) {
        return Ok(model);
    }
    // Only a `prefix:model` spec can fail to parse (empty model name or unknown provider).
    let (provider_raw, model_name) = trimmed.split_once(':').unwrap_or((trimmed, ""));
    if model_name.trim().is_empty() {
        return Err(CliError::InvalidArgument(format!(
            "missing model name in `{trimmed}`"
        )));
    }
    Err(CliError::InvalidArgument(format!(
        "unknown provider prefix `{}` in `{trimmed}`",
        provider_raw.trim().to_ascii_lowercase()
    )))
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

fn map_ipc_connect_error(socket: &Path, err: impl Into<IpcError>) -> CliError {
    let err: IpcError = err.into();
    match err {
        IpcError::Io(source) => CliError::DaemonUnavailable {
            socket: socket.to_path_buf(),
            source,
        },
        other => CliError::DaemonProtocol(other.to_string()),
    }
}

fn map_ipc_error(err: impl Into<IpcError>) -> CliError {
    match err.into() {
        IpcError::Remote { message, .. } | IpcError::InferFailed(message) => {
            CliError::DaemonReturned(message)
        }
        IpcError::Io(source) => CliError::Io(source),
        IpcError::Json(source) => CliError::Json(source),
        other => CliError::DaemonProtocol(other.to_string()),
    }
}

async fn connect_client(socket: &Path) -> Result<UnixIpcClient> {
    UnixIpcClient::connect_unix(socket, ClientInfo::new("agd", env!("CARGO_PKG_VERSION")))
        .await
        .map(|(client, _welcome)| client)
        .map_err(|e| map_ipc_connect_error(socket, e))
}

/// Send one length-prefixed JSON [`IpcRequest`] to `socket` via [`UnixIpcClient`] and await [`IpcResponse`].
pub async fn send_daemon_request(socket: &Path, request: &IpcRequest) -> Result<IpcResponse> {
    let mut client = connect_client(socket).await?;
    let response = client.request(request.clone()).await.map_err(map_ipc_error)?;
    if let IpcResponse::Error { message, .. } = response {
        return Err(CliError::DaemonReturned(message));
    }
    Ok(response)
}

/// Dispatch the parsed CLI command.
pub async fn dispatch(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Tui(args) => run_tui_client(args),
        Command::Daemon(args) => run_daemon(args).await,
        Command::Infer(args) => run_infer(args).await,
        Command::Send(args) => run_send(args).await,
        Command::Clean(args) => run_clean(args).await,
        Command::Shard(args) => run_shard(args).await,
        Command::Intention(args) => run_intention(args).await,
        Command::Approve(args) => run_approval(args, true).await,
        Command::Deny(args) => run_approval(args, false).await,
        Command::Status(args) => run_status(args).await,
        Command::Snapshot(args) => run_snapshot(args).await,
        Command::Context(args) => run_context(args).await,
        Command::Agatho(args) => run_agatho(args).await,
        Command::Apperception(args) => run_apperception(args).await,
        Command::Shutdown(args) => run_shutdown(args).await,
        Command::Bench(args) => run_bench(args).await,
        Command::Shim(args) => shim::run_shim(args).await,
        Command::Eval(args) => eval::run_eval(args).await,
        Command::Store(args) => store::run_store(args).await,
    }
}

/// Locate the `golem` binary: `$GOLEM_BIN`, then next to the current executable, then the
/// sibling `golem/` workspace's target directory (development layout), then `PATH`.
fn golem_program() -> std::ffi::OsString {
    // An explicit override wins, so a stale sibling binary can never shadow it.
    if let Some(bin) = std::env::var_os("GOLEM_BIN").filter(|s| !s.is_empty()) {
        return bin;
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let candidate = dir.join("golem");
        if candidate.is_file() {
            return candidate.into_os_string();
        }
        // Development layout: `<repo>/target/<profile>/agd` beside `<repo>/golem/target/<profile>/golem`.
        if let Some(profile) = dir.file_name()
            && let Some(repo) = dir.parent().and_then(|target| target.parent())
        {
            let candidate = repo.join("golem").join("target").join(profile).join("golem");
            if candidate.is_file() {
                return candidate.into_os_string();
            }
        }
    }
    std::ffi::OsString::from("golem")
}

/// Arguments forwarded to `golem` for an `agd tui` invocation.
fn golem_args(args: &TuiArgs) -> Vec<std::ffi::OsString> {
    let mut out: Vec<std::ffi::OsString> = Vec::new();
    if let Some(socket) = &args.socket {
        out.push("--socket".into());
        out.push(socket.clone().into_os_string());
    }
    out.push("--width".into());
    out.push(args.width.to_string().into());
    out.push("--height".into());
    out.push(args.height.to_string().into());
    if args.once {
        out.push("--once".into());
    }
    out
}

/// Replace this process with `golem` (the TUI now lives in the `golem` crate).
fn run_tui_client(args: TuiArgs) -> Result<()> {
    use std::os::unix::process::CommandExt as _;
    let err = std::process::Command::new(golem_program())
        .args(golem_args(&args))
        .exec();
    Err(CliError::Io(io::Error::new(
        err.kind(),
        format!(
            "failed to exec `golem`: {err} (build it with `cargo build` in golem/, put it on PATH, or set GOLEM_BIN)"
        ),
    )))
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

    let mut cfg = DaemonHostConfig::new(socket, store)
        .with_workspace_root(workspace)
        .with_config_path(config)
        .with_policy_path(policy)
        .with_hooks_path(hooks)
        .with_mcp_path(default_mcp_config_path())
        // One permissions.toml, secrets.toml, audit log and undo journal with golem.
        .with_golem_permission_dirs();
    // The vault encryption key for provider keys entered at runtime (see docs/specs/PROVIDERS.md).
    if let Some(key) = std::env::var(agd_runtime::vault::VAULT_KEY_ENV)
        .ok()
        .filter(|k| !k.trim().is_empty())
    {
        cfg = cfg.with_vault_key(agd_runtime::vault::Secret::new(key));
    }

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

    let fenced = daemon.fenced();
    daemon
        .shutdown()
        .await
        .map_err(|e| CliError::DaemonProtocol(e.to_string()))?;
    if fenced {
        return Err(CliError::Fenced);
    }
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
        .resolve_approval(args.id, approve, args.note, None)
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

async fn run_snapshot(args: SnapshotArgs) -> Result<()> {
    let socket = args.socket.unwrap_or_else(default_socket_path);
    let mut client = connect_client(&socket).await?;
    let snapshot = client.stream_snapshot().await.map_err(map_ipc_error)?;
    println!("{}", serde_json::to_string_pretty(&snapshot)?);
    Ok(())
}

async fn run_context(args: ContextArgs) -> Result<()> {
    let socket = args.socket.unwrap_or_else(default_socket_path);
    let mut client = connect_client(&socket).await?;
    match client.request(IpcRequest::ContextReport).await.map_err(map_ipc_error)? {
        IpcResponse::ContextReport {
            budget_tokens,
            used_tokens,
            parts,
            last_rebase,
            last_cache_hit_pct,
            untrusted_sources,
            estimated,
            split_estimated,
            stale_notes,
        } => {
            if args.json {
                let mut value = serde_json::json!({
                    "budget_tokens": budget_tokens,
                    "used_tokens": used_tokens,
                    "parts": parts,
                    "last_rebase": last_rebase,
                    "last_cache_hit_pct": last_cache_hit_pct,
                    "untrusted_sources": untrusted_sources,
                    "estimated": estimated,
                    "split_estimated": split_estimated,
                });
                if stale_notes > 0 {
                    value["stale_notes"] = stale_notes.into();
                }
                println!("{}", serde_json::to_string_pretty(&value)?);
            } else {
                print!(
                    "{}",
                    agatho::render_context(
                        budget_tokens,
                        used_tokens,
                        &parts,
                        last_rebase.as_ref(),
                        last_cache_hit_pct,
                        untrusted_sources,
                        estimated,
                        split_estimated,
                    )
                );
            }
            Ok(())
        }
        IpcResponse::Error { code, message } => Err(CliError::DaemonReturned(format!("{code}: {message}"))),
        other => Err(CliError::DaemonProtocol(format!("unexpected response to ContextReport: {other:?}"))),
    }
}

async fn run_agatho(args: AgathoArgs) -> Result<()> {
    let socket = args.socket.unwrap_or_else(default_socket_path);
    let mut client = connect_client(&socket).await?;
    match client
        .request(IpcRequest::AgathoReport { window: args.window })
        .await
        .map_err(map_ipc_error)?
    {
        IpcResponse::AgathoReport { report } => {
            if args.json {
                println!("{}", serde_json::to_string_pretty(&*report)?);
            } else {
                print!("{}", agatho::render_agatho(&report));
            }
            Ok(())
        }
        IpcResponse::Error { code, message } => Err(CliError::DaemonReturned(format!("{code}: {message}"))),
        other => Err(CliError::DaemonProtocol(format!("unexpected response to AgathoReport: {other:?}"))),
    }
}

async fn fetch_apperception_via_ipc(
    socket: &Path,
    question: Option<String>,
    since_days: Option<u64>,
    want_stats: bool,
) -> Result<(Vec<String>, bool, Option<bool>)> {
    let mut client = connect_client(socket).await?;
    let recording = if want_stats {
        match client
            .request(IpcRequest::ApperceptionStats)
            .await
            .map_err(map_ipc_error)?
        {
            IpcResponse::ApperceptionStats { recording, .. } => Some(recording),
            IpcResponse::Error { code, message } => {
                return Err(CliError::DaemonReturned(format!("{code}: {message}")));
            }
            other => {
                return Err(CliError::DaemonProtocol(format!(
                    "unexpected response to apperception stats: {other:?}"
                )));
            }
        }
    } else {
        None
    };
    match client
        .request(IpcRequest::ApperceptionExport {
            question,
            since_days,
        })
        .await
        .map_err(map_ipc_error)?
    {
        IpcResponse::ApperceptionExport { lines, truncated } => Ok((lines, truncated, recording)),
        IpcResponse::Error { code, message } => {
            Err(CliError::DaemonReturned(format!("{code}: {message}")))
        }
        other => Err(CliError::DaemonProtocol(format!(
            "unexpected response to apperception export: {other:?}"
        ))),
    }
}

async fn run_apperception(args: ApperceptionArgs) -> Result<()> {
    use std::io::Write as _;
    match args.action {
        ApperceptionCommand::Export(a) => {
            if a.store.is_some() && a.socket.is_some() {
                return Err(CliError::InvalidArgument(
                    "cannot pass both `--store` and `--socket`".to_string(),
                ));
            }
            let (lines, truncated) = if let Some(store_dir) = &a.store {
                let records = apperception::load_records_from_store(
                    store_dir,
                    a.kind.as_deref(),
                    a.since,
                    current_epoch_ms(),
                )?;
                (apperception::records_to_lines(&records)?, false)
            } else {
                let sock = a.socket.clone().unwrap_or_else(default_socket_path);
                match fetch_apperception_via_ipc(&sock, a.kind.clone(), a.since, false).await {
                    Ok((lines, truncated, _)) => (lines, truncated),
                    Err(err @ CliError::DaemonUnavailable { .. }) if a.socket.is_none() => {
                        let default_store = default_store_dir();
                        if default_store.join("aex").join("STORE").exists() {
                            let records = apperception::load_records_from_store(
                                &default_store,
                                a.kind.as_deref(),
                                a.since,
                                current_epoch_ms(),
                            )?;
                            (apperception::records_to_lines(&records)?, false)
                        } else {
                            return Err(err);
                        }
                    }
                    Err(err) => return Err(err),
                }
            };
            if let Some(out_path) = &a.out {
                apperception::write_jsonl_file(out_path, &lines)?;
                println!(
                    "exported {} records to {}",
                    lines.len(),
                    out_path.display()
                );
            } else {
                let mut out = io::stdout().lock();
                for line in &lines {
                    writeln!(out, "{line}")?;
                }
            }
            if truncated {
                eprintln!("note: the export was cut; use --since or --kind to narrow it");
            }
            Ok(())
        }
        ApperceptionCommand::Stats(a) => {
            if a.store.is_some() && a.socket.is_some() {
                return Err(CliError::InvalidArgument(
                    "cannot pass both `--store` and `--socket`".to_string(),
                ));
            }
            let (records, recording, truncated) = if let Some(store_dir) = &a.store {
                let records = apperception::load_records_from_store(
                    store_dir,
                    None,
                    None,
                    current_epoch_ms(),
                )?;
                (records, None, false)
            } else {
                let sock = a.socket.clone().unwrap_or_else(default_socket_path);
                match fetch_apperception_via_ipc(&sock, None, None, true).await {
                    Ok((lines, truncated, recording)) => {
                        let records = apperception::parse_export_lines(&lines)?;
                        (records, recording, truncated)
                    }
                    Err(err @ CliError::DaemonUnavailable { .. }) if a.socket.is_none() => {
                        let default_store = default_store_dir();
                        if default_store.join("aex").join("STORE").exists() {
                            let records = apperception::load_records_from_store(
                                &default_store,
                                None,
                                None,
                                current_epoch_ms(),
                            )?;
                            (records, None, false)
                        } else {
                            return Err(err);
                        }
                    }
                    Err(err) => return Err(err),
                }
            };
            let summary = apperception::ApperceptionSummary::from_records(
                &records,
                recording,
                truncated,
            );
            if a.json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                print!("{}", summary.render_text());
            }
            Ok(())
        }
    }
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
    use agd_core::schema::ProviderId;

    #[test]
    fn a_fenced_daemon_has_its_own_exit_status() {
        assert_eq!(CliError::Fenced.exit_status(), 75);
        assert_eq!(CliError::InvalidArgument("x".into()).exit_status(), 1);
        assert_eq!(CliError::Fenced.to_string(), "this mind was opened elsewhere; this instance is stopping");
    }

    #[tokio::test]
    async fn store_usage_and_export_work_on_a_local_store() {
        use agd_aex::AexBackend;
        use agd_core::backend::ContinuumBackend;
        use agd_core::schema::{Prop, ShardId};
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        {
            let mut b = AexBackend::open(&store).unwrap();
            b.put_in_place(&ShardId::Continuum, "k", Prop::Text, b"value").unwrap();
            b.flush().unwrap();
        }
        let config = dir.path().join("none.toml");
        let archive = dir.path().join("out.agdarchive");
        let args = |sub| store::StoreArgs { sub, store: Some(store.clone()), config: Some(config.clone()) };
        store::run_store(args(store::StoreSub::Usage { json: true })).await.unwrap();
        store::run_store(args(store::StoreSub::Export { file: archive.clone() })).await.unwrap();
        assert!(std::fs::metadata(&archive).unwrap().len() > 0);
        // An existing archive is never overwritten.
        assert!(store::run_store(args(store::StoreSub::Export { file: archive })).await.is_err());
        // There is no home to import into from a local configuration.
        let err = store::run_store(args(store::StoreSub::ImportState { from: store.clone(), vault_path: None }))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no home"), "{err}");
    }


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

        let agatho = Cli::try_parse_from(["agd", "agatho"]).expect("valid agatho");
        assert_eq!(
            agatho.command,
            Command::Agatho(AgathoArgs {
                window: agd_proto::AgathoWindow::Day,
                json: false,
                socket: None,
            })
        );
        let agatho_week =
            Cli::try_parse_from(["agd", "agatho", "--window", "week", "--json"]).expect("valid");
        assert!(matches!(
            agatho_week.command,
            Command::Agatho(AgathoArgs { window: agd_proto::AgathoWindow::Week, json: true, .. })
        ));
        assert!(Cli::try_parse_from(["agd", "agatho", "--window", "session"]).is_err());
        let export = Cli::try_parse_from([
            "agd", "apperception", "export", "--kind", "route", "--since", "30", "--jsonl",
        ])
        .expect("valid apperception export");
        assert_eq!(
            export.command,
            Command::Apperception(ApperceptionArgs {
                action: ApperceptionCommand::Export(ApperceptionExportArgs {
                    kind: Some("route".into()),
                    since: Some(30),
                    jsonl: true,
                    store: None,
                    out: None,
                    socket: None,
                })
            })
        );
        let export_file = Cli::try_parse_from([
            "agd",
            "apperception",
            "export",
            "--store",
            "/tmp/agd-store",
            "--out",
            "/tmp/out.jsonl",
        ])
        .expect("valid apperception export --store --out");
        assert_eq!(
            export_file.command,
            Command::Apperception(ApperceptionArgs {
                action: ApperceptionCommand::Export(ApperceptionExportArgs {
                    kind: None,
                    since: None,
                    jsonl: false,
                    store: Some(PathBuf::from("/tmp/agd-store")),
                    out: Some(PathBuf::from("/tmp/out.jsonl")),
                    socket: None,
                })
            })
        );
        assert_eq!(
            Cli::try_parse_from([
                "agd",
                "apperception",
                "stats",
                "--store",
                "/tmp/agd-store",
                "--json",
            ])
            .unwrap()
            .command,
            Command::Apperception(ApperceptionArgs {
                action: ApperceptionCommand::Stats(ApperceptionStatsArgs {
                    store: Some(PathBuf::from("/tmp/agd-store")),
                    json: true,
                    socket: None,
                })
            })
        );
        let context = Cli::try_parse_from(["agd", "context", "--json"]).expect("valid context");
        assert_eq!(context.command, Command::Context(ContextArgs { json: true, socket: None }));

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
            resolve_model_alias("synthetic:hf:zai-org/GLM-5.3").unwrap(),
            ModelId::new(ProviderId::Synthetic, "hf:zai-org/GLM-5.3")
        );
        assert_eq!(
            resolve_model_alias("syn:large:text").unwrap(),
            ModelId::new(ProviderId::Synthetic, "syn:large:text")
        );
        assert_eq!(
            resolve_model_alias("kimi").unwrap(),
            ModelId::new(ProviderId::Synthetic, "hf:moonshotai/Kimi-K3.1-Pro")
        );
        assert!(resolve_model_alias("agy:gemini-x").is_err());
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
    fn ipc_request_json_roundtrip() {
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
    }
}
