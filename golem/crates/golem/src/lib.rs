#![deny(unsafe_code)]
#![warn(clippy::all)]

//! golem: the differential 3-lane terminal UI client for `agathodaemond`.
//!
//! Depends only on `agd-proto` (wire types) and `agd-client` (transport); it contains no
//! daemon or core logic.

pub mod cli;
pub mod commands;
pub mod executor;
pub mod guard;
#[cfg(feature = "hosted")]
pub mod hosted;
pub mod provider_cli;
pub mod tty;
pub mod tui;

use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use agd_client::{
    Client, ClientError, ServerMessage, Subscription, Transport, UnixClient, Welcome,
};
use agd_proto::{
    ClientInfo, DaemonStatusSnapshot, SequencedTurnEvent, ShardId, StreamSnapshotData,
    SubmitQueueMode, TurnEventKind, TurnOutcome,
};
use clap::Args;
use thiserror::Error;
use tokio::sync::mpsc;

use crate::executor::{EffectEvent, EffectLink, PromptAnswer};
use crate::tty::{RawTtyGuard, is_stdin_tty, is_stdout_tty, terminal_size};
use crate::tui::{
    DiffRenderer, InputAction, MountedShardBadge, NextItem, NextKind, NowItem, NowKind, TuiState,
    UserAction, parse_key_sequence,
};

/// Unified error type for golem.
#[derive(Debug, Error)]
pub enum GolemError {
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
    #[error(
        "daemon unavailable at `{socket}`: {source} (for a hosted mind, run `golem login` first)"
    )]
    NothingToConnectTo {
        socket: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{0}")]
    Hosted(String),
    #[error("daemon protocol error: {0}")]
    DaemonProtocol(String),
    #[error("daemon returned error: {0}")]
    DaemonReturned(String),
}

pub type Result<T> = std::result::Result<T, GolemError>;

/// Arguments for the golem terminal UI (same flags as the former `agd tui`).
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
    /// Connect to the hosted mind using the credentials stored by `golem login`.
    #[arg(long, conflicts_with = "socket")]
    pub hosted: bool,
    /// Render one snapshot frame and exit without attaching raw TTY input.
    #[arg(long)]
    pub once: bool,
    /// Directory the daemon's tools work in when it runs them on this machine (default: the
    /// current directory).
    #[arg(long, value_name = "DIR")]
    pub workspace: Option<PathBuf>,
}

/// Where the TUI connects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Local Unix socket, chosen explicitly or because the default socket exists.
    Local(PathBuf),
    /// Hosted, via the stored credentials.
    Hosted,
    /// Nothing is available: try the default socket anyway so the user gets the usual
    /// "daemon unavailable" error, extended with a hint about `golem login`.
    NothingAvailable(PathBuf),
}

/// Pure target selection: `--socket` wins, then `--hosted`, then the default socket if it
/// exists, then stored credentials, else [`Target::NothingAvailable`].
pub fn select_target(
    socket: Option<&Path>,
    hosted: bool,
    default_socket: &Path,
    default_socket_exists: bool,
    has_credentials: bool,
) -> Target {
    if let Some(path) = socket {
        Target::Local(path.to_path_buf())
    } else if hosted {
        Target::Hosted
    } else if default_socket_exists {
        Target::Local(default_socket.to_path_buf())
    } else if has_credentials {
        Target::Hosted
    } else {
        Target::NothingAvailable(default_socket.to_path_buf())
    }
}

/// Why a reconnect attempt failed, as far as the session loop cares.
pub trait ConnectFailure {
    /// Whether to keep retrying with backoff.
    fn retryable(&self) -> bool;
    /// One-line text for the ambient bar, if the failure deserves one.
    fn message(&self) -> Option<String>;
}

impl ConnectFailure for ClientError {
    fn retryable(&self) -> bool {
        true
    }
    fn message(&self) -> Option<String> {
        None
    }
}

/// Default Unix socket path for `agathodaemond` (duplicated from `agd-cli`).
pub fn default_socket_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|s| !s.is_empty()) {
        PathBuf::from(dir).join("agathodaemon").join("daemon.sock")
    } else {
        std::env::temp_dir()
            .join("agathodaemon")
            .join("daemon.sock")
    }
}

/// Parse a shard slug into [`ShardId`] (duplicated from `agd-cli`).
pub fn parse_shard_slug(slug: &str) -> Result<ShardId> {
    let trimmed = slug.trim();
    if trimmed == "continuum" {
        return Ok(ShardId::Continuum);
    }
    let Some((kind, id)) = trimmed.split_once(':') else {
        return Err(GolemError::InvalidArgument(format!(
            "invalid shard slug `{slug}` (expected `project:<id>`, `topic:<slug>`, or `external:<source>`)"
        )));
    };
    if id.is_empty() {
        return Err(GolemError::InvalidArgument(format!(
            "empty shard identifier in `{slug}`"
        )));
    }
    match kind {
        "project" => Ok(ShardId::Project(id.to_string())),
        "topic" => Ok(ShardId::Topic(id.to_string())),
        "external" => Ok(ShardId::External(id.to_string())),
        "agent" => Ok(ShardId::Agent(id.to_string())),
        "swarm" => Ok(ShardId::Swarm(id.to_string())),
        _ => Err(GolemError::InvalidArgument(format!(
            "unknown shard kind `{kind}` in `{slug}`"
        ))),
    }
}

fn map_connect_error(socket: &Path, err: ClientError) -> GolemError {
    match err {
        ClientError::Io(source) => GolemError::DaemonUnavailable {
            socket: socket.to_path_buf(),
            source,
        },
        other => GolemError::DaemonProtocol(other.to_string()),
    }
}

fn map_client_error(err: ClientError) -> GolemError {
    match err {
        ClientError::Remote { message, .. } | ClientError::InferFailed(message) => {
            GolemError::DaemonReturned(message)
        }
        ClientError::Io(source) => GolemError::Io(source),
        ClientError::Json(source) => GolemError::Json(source),
        other => GolemError::DaemonProtocol(other.to_string()),
    }
}

/// Fetch a stream snapshot over any [`Client`].
pub async fn fetch_snapshot<T: Transport>(client: &mut Client<T>) -> Result<StreamSnapshotData> {
    client.stream_snapshot().await.map_err(map_client_error)
}

/// Fetch one snapshot over `transport` and render it as a single full frame.
pub async fn render_once<T: Transport>(
    client: &mut Client<T>,
    width: u16,
    height: u16,
) -> Result<String> {
    let snapshot = fetch_snapshot(client).await?;
    let state = hydrate_tui_state(&snapshot);
    Ok(DiffRenderer::new().render(&state, width, height))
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

    state.approval_meta = status
        .pending_approvals
        .iter()
        .map(|p| (p.id.clone(), p.clone()))
        .collect();
    // Keep this machine's own guard questions: they never come from the daemon.
    let guard_questions: Vec<NowItem> = state
        .now_lane
        .iter()
        .filter(|i| matches!(i.kind, NowKind::GuardQuestion { .. }))
        .cloned()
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
    state.now_lane.extend(guard_questions);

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
        // Not rendered by this TUI yet (a later rewrite consumes transcript.v1).
        TurnEventKind::UserMessage { .. } => {}
        TurnEventKind::ToolCallStarted {
            tool_call_id,
            tool_name,
            args_preview,
        } => match args_preview {
            Some(preview) => {
                state.commit_line(format!("[tool] {tool_name} ({tool_call_id}) {preview}"))
            }
            None => state.commit_line(format!("[tool] {tool_name} ({tool_call_id})")),
        },
        TurnEventKind::ToolCallFinished {
            tool_call_id,
            is_error,
            summary,
        } => {
            if is_error {
                match summary {
                    Some(summary) => {
                        state.commit_line(format!("[tool_err] {tool_call_id}: {summary}"))
                    }
                    None => state.commit_line(format!("[tool_err] {tool_call_id}")),
                }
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
        // Totals and cost arrive with `StatusChanged`.
        TurnEventKind::Usage { .. } => {}
        TurnEventKind::StatusChanged { status } => apply_status_to_tui(state, &status),
        TurnEventKind::ApprovalRequested { approval } => {
            state
                .approval_meta
                .insert(approval.id.clone(), approval.clone());
            if !state.now_lane.iter().any(|i| i.id == approval.id) {
                state.now_lane.push(NowItem {
                    id: approval.id,
                    title: format!("{:?}", approval.category),
                    detail: approval.reason,
                    kind: NowKind::PolicyApproval {
                        principal: "continuum".to_string(),
                        tool: format!("{:?}", approval.category),
                        target: approval.target,
                        taint: approval.taint,
                    },
                });
            }
        }
        TurnEventKind::ApprovalResolved { id, .. } => {
            state.now_lane.retain(|i| i.id != id);
        }
        TurnEventKind::ModelChanged { model } => {
            state.ambient.active_model = Some(model);
        }
        TurnEventKind::RebasePerformed { trigger } => {
            state.commit_line(format!("[rebase] {trigger}"));
        }
        // The session loop resubscribes on a gap.
        TurnEventKind::Gap { .. } => {}
    }
}

/// Fold a [`Subscription`] into the view: a snapshot replaces the transcript (keeping what the
/// user is typing); otherwise the replayed events are applied. Updates `last_seen`.
fn apply_subscription(state: &mut TuiState, last_seen: &mut Option<u64>, sub: Subscription) {
    match sub.snapshot {
        Some(snapshot) => {
            let mut fresh = hydrate_tui_state(&snapshot);
            fresh.input_buffer = std::mem::take(&mut state.input_buffer);
            fresh.inspector_open = state.inspector_open;
            fresh.inspector_filter = state.inspector_filter.take();
            fresh.ambient.reconnecting = state.ambient.reconnecting;
            *state = fresh;
            *last_seen = snapshot.latest_event_id.max(sub.latest_event_id);
        }
        None => {
            for ev in sub.events {
                apply_sequenced_event(state, last_seen, ev);
            }
            *last_seen = (*last_seen).max(sub.latest_event_id);
        }
    }
}

/// Apply one pushed event unless it is already reflected (`event_id <= last_seen`).
/// `Gap` markers never advance `last_seen`.
fn apply_sequenced_event(
    state: &mut TuiState,
    last_seen: &mut Option<u64>,
    ev: SequencedTurnEvent,
) {
    if matches!(ev.kind, TurnEventKind::Gap { .. }) {
        return;
    }
    if last_seen.is_some_and(|seen| ev.event_id <= seen) {
        return;
    }
    *last_seen = Some(ev.event_id);
    apply_turn_event_to_tui(state, ev.kind);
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

/// Terminal output and geometry used by [`session_loop`] (a seam for tests).
trait LoopIo {
    fn size(&self) -> Option<(u16, u16)>;
    fn draw(&mut self, frame: &str) -> Result<()>;
}

struct StdoutIo;

impl LoopIo for StdoutIo {
    fn size(&self) -> Option<(u16, u16)> {
        terminal_size().map(|s| (s.cols, s.rows))
    }

    fn draw(&mut self, frame: &str) -> Result<()> {
        write_frame_to_stdout(frame)
    }
}

const RECONNECT_MIN: Duration = Duration::from_millis(500);
const RECONNECT_MAX: Duration = Duration::from_secs(5);
/// Local housekeeping tick (terminal resize). Sends nothing to the daemon.
const RENDER_TICK: Duration = Duration::from_millis(100);

/// Next server-initiated message, or never when there is no connection.
async fn recv_server_message<T: Transport>(
    conn: &mut Option<Client<T>>,
) -> std::result::Result<Option<ServerMessage>, ClientError> {
    match conn {
        Some(client) => client.next_event().await,
        None => std::future::pending().await,
    }
}

/// Next finished effect or guard question (never when this session runs no effects).
async fn recv_effect_event(effects: &mut Option<EffectLink>) -> Option<EffectEvent> {
    match effects {
        Some(link) => link.next_event().await,
        None => std::future::pending().await,
    }
}

/// Carry out one user action against the daemon. Returns `true` to quit.
async fn dispatch_action<T: Transport>(
    client: Option<&mut Client<T>>,
    state: &mut TuiState,
    action: UserAction,
    preferred_model_override: &mut Option<String>,
    effects: &mut Option<EffectLink>,
) -> bool {
    // Answers to this machine's own guard questions never go to the daemon.
    if let Some(link) = effects.as_mut() {
        let answered = match &action {
            UserAction::ApproveNow { id } => link.answer_prompt(id, PromptAnswer::Allow),
            UserAction::ApproveAlways { id } => link.answer_prompt(id, PromptAnswer::AllowAlways),
            UserAction::DenyNow { id, .. } => link.answer_prompt(id, PromptAnswer::Deny),
            _ => false,
        };
        if answered {
            return false;
        }
    }
    match action {
        UserAction::Quit => return true,
        UserAction::ScrollUp(_) | UserAction::ScrollDown(_) => return false,
        UserAction::SwitchModel { model } => {
            *preferred_model_override = Some(model.clone());
            state.commit_line(format!("[model] active model set to {model}"));
            return false;
        }
        _ => {}
    }
    let Some(client) = client else {
        state.commit_line("[ipc_error] not connected; reconnecting");
        return false;
    };
    match action {
        UserAction::StartTurn(msg) => {
            state.set_active(true);
            state.commit_line(format!("User: {msg}"));
            if let Err(err) = client
                .submit_prompt("tui", SubmitQueueMode::StartOrSteer, msg, preferred_model_override.clone())
                .await
            {
                state.commit_line(format!("[ipc_error] {err}"));
            }
        }
        UserAction::Steer(msg) => {
            if let Err(err) = client
                .submit_prompt("tui", SubmitQueueMode::Steer, msg, preferred_model_override.clone())
                .await
            {
                state.commit_line(format!("[ipc_error] {err}"));
            }
        }
        UserAction::FollowUp(msg) => {
            if let Err(err) = client
                .submit_prompt("tui", SubmitQueueMode::FollowUp, msg, preferred_model_override.clone())
                .await
            {
                state.commit_line(format!("[ipc_error] {err}"));
            }
        }
        UserAction::Clean => match client.clean().await {
            Ok(rep) => {
                state.commit_line(format!(
                    "[clean] unmounted {} external shard(s); taint={:?}",
                    rep.unmounted_external.len(),
                    rep.effective_taint
                ));
            }
            Err(err) => state.commit_line(format!("[clean_err] {err}")),
        },
        UserAction::ApproveNow { id } | UserAction::ApproveAlways { id } => {
            // What the user saw for this approval; the guard remembers it so the effect that
            // follows is not asked about a second time.
            let shown = state.approval_meta.remove(&id);
            match client.resolve_approval(id.clone(), true, None).await {
                Ok(_) => {
                    if let (Some(link), Some(p)) = (effects.as_ref(), shown) {
                        link.executor().remember_approval(&id, p.category, &p.target);
                    }
                }
                Err(err) => state.commit_line(format!("[approve_err] {err}")),
            }
        }
        UserAction::DenyNow { id, note } => {
            if let Err(err) = client.resolve_approval(id, false, Some(note)).await {
                state.commit_line(format!("[deny_err] {err}"));
            }
        }
        UserAction::MountShard { shard, name, pin } => match parse_shard_slug(&shard) {
            Ok(shard_id) => match client.shard_mount(shard_id, name, pin).await {
                Ok(msg) => state.commit_line(format!("[shard] {msg}")),
                Err(err) => state.commit_line(format!("[shard_err] {err}")),
            },
            Err(err) => state.commit_line(format!("[shard_err] {err}")),
        },
        UserAction::UnmountShard { target } => match client.shard_unmount(target).await {
            Ok(msg) => state.commit_line(format!("[shard] {msg}")),
            Err(err) => state.commit_line(format!("[shard_err] {err}")),
        },
        UserAction::RefreshShard { target } => match client.shard_refresh(target).await {
            Ok(msg) => state.commit_line(format!("[shard] {msg}")),
            Err(err) => state.commit_line(format!("[shard_err] {err}")),
        },
        UserAction::Status => match client.status().await {
            Ok(s) => state.commit_line(format!(
                "[status] {} model={} taint={:?} workers={} approvals={} shards={} intentions={} queued={}/{} billed=${:.4}",
                if s.continuum_idle { "idle" } else { "active" },
                s.active_model,
                s.effective_taint,
                s.active_workers,
                s.pending_approvals.len(),
                s.shards.len(),
                s.intentions_count,
                s.queued_steers,
                s.queued_follow_ups,
                s.total_billed_usd
            )),
            Err(err) => state.commit_line(format!("[status_err] {err}")),
        },
        UserAction::ListIntentions => match client.intention_list().await {
            Ok(list) if list.is_empty() => state.commit_line("[intentions] (none scheduled)"),
            Ok(list) => {
                for i in list {
                    let on = if i.enabled { "" } else { " [DISABLED]" };
                    state.commit_line(format!(
                        "[intention] {} {:?} fired={}{on}: {}",
                        i.id, i.schedule, i.fired_count, i.prompt
                    ));
                }
            }
            Err(err) => state.commit_line(format!("[intention_err] {err}")),
        },
        UserAction::CancelIntention { id } => match client.intention_cancel(id).await {
            Ok(msg) => state.commit_line(format!("[intention] {msg}")),
            Err(err) => state.commit_line(format!("[intention_err] {err}")),
        },
        UserAction::ListShards => match client.shard_list().await {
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
        },
        UserAction::ProviderList => match client.provider_list().await {
            Ok(providers) => {
                for p in providers {
                    let default = p
                        .default_model
                        .map(|m| format!(" (default model {m})"))
                        .unwrap_or_default();
                    match p.source {
                        Some(source) if p.configured => {
                            state.commit_line(format!("[provider] {}: key from {source}{default}", p.id));
                        }
                        _ => state.commit_line(format!(
                            "[provider] {}: no key (/provider add {}){default}",
                            p.id, p.id
                        )),
                    }
                }
            }
            Err(err) => state.commit_line(format!("[provider_err] {}", remote_text(&err))),
        },
        UserAction::ProviderRemove { name } => match client.provider_clear(name.clone()).await {
            Ok(detail) => state.commit_line(format!("{name}: {detail}")),
            Err(err) => state.commit_line(format!("{name}: {}", remote_text(&err))),
        },
        UserAction::SetProviderKey { provider, secret } => {
            let result = client
                .provider_set_credential(provider.clone(), secret.clone())
                .await;
            let text = match result {
                Ok(detail) => detail,
                Err(err) => remote_text(&err),
            };
            // The daemon never echoes a key; a misbehaving one still must not reach the screen.
            let text = text.replace(secret.expose(), "<redacted>");
            state.commit_line(format!("{provider}: {text}"));
        }
        UserAction::Quit
        | UserAction::ScrollUp(_)
        | UserAction::ScrollDown(_)
        | UserAction::SwitchModel { .. } => unreachable!("handled above"),
    }
    false
}

/// The daemon's message of a refused request, else the error's own text.
fn remote_text(err: &ClientError) -> String {
    match err {
        ClientError::Remote { message, .. } => message.clone(),
        other => other.to_string(),
    }
}

/// The interactive loop: a `select!` over keyboard input, pushed daemon events, a local
/// housekeeping tick and, while disconnected, the reconnect timer. Nothing is polled: an idle
/// loop sends no frames. `connect` must perform the handshake (not the subscription).
///
/// Returns the live client (if any) when the user quits or stdin closes.
#[allow(clippy::too_many_arguments)]
async fn session_loop<T, C, Fut, E>(
    client: Client<T>,
    mut connect: C,
    state: &mut TuiState,
    last_seen: &mut Option<u64>,
    key_rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
    io: &mut dyn LoopIo,
    renderer: &mut DiffRenderer,
    mut width: u16,
    mut height: u16,
    effects: &mut Option<EffectLink>,
) -> Result<Option<Client<T>>>
where
    T: Transport,
    C: FnMut() -> Fut,
    Fut: Future<Output = std::result::Result<Client<T>, E>>,
    E: ConnectFailure,
{
    let mut conn = Some(client);
    let mut gave_up = false;
    let mut backoff = RECONNECT_MIN;
    let mut reconnect_at = tokio::time::Instant::now();
    let mut pending_bytes = Vec::new();
    let mut preferred_model_override: Option<String> = None;
    let mut tick = tokio::time::interval(RENDER_TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        let mut needs_render = false;
        let mut lost = false;
        let mut resubscribe = false;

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
                        InputAction::Redraw => needs_render = true,
                        InputAction::Dispatch(action) => {
                            needs_render = true;
                            if dispatch_action(conn.as_mut(), state, action, &mut preferred_model_override, effects).await {
                                should_quit = true;
                                break;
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
            msg = recv_server_message(&mut conn) => {
                match msg {
                    Ok(Some(ServerMessage::Event(ev))) => {
                        if matches!(ev.kind, TurnEventKind::Gap { .. }) {
                            resubscribe = true;
                        } else {
                            let before = *last_seen;
                            apply_sequenced_event(state, last_seen, ev);
                            needs_render = *last_seen != before;
                        }
                    }
                    Ok(Some(ServerMessage::Request { id, body })) => match effects.as_mut() {
                        Some(link) => link.on_sreq(id, body),
                        None => {
                            if let Some(c) = conn.as_mut() {
                                let _ = c
                                    .respond_unsupported(id, "client does not handle server requests")
                                    .await;
                            }
                        }
                    },
                    Ok(None) | Err(_) => lost = true,
                }
            }
            event = recv_effect_event(effects) => match event {
                Some(EffectEvent::Result(id, body)) => {
                    if let Some(c) = conn.as_mut()
                        && c.respond(id, body).await.is_err()
                    {
                        lost = true;
                    }
                }
                Some(EffectEvent::Prompt(prompt)) => {
                    if let Some(link) = effects.as_mut() {
                        let (id, q) = link.show_prompt(prompt);
                        state.commit_line(format!(
                            "[guard] the mind wants to {}: {} ({}) -- /approve {id} | /deny {id}",
                            q.operation, q.subject, q.why
                        ));
                        state.push_now(NowItem {
                            id,
                            title: q.operation.clone(),
                            detail: q.why.clone(),
                            kind: NowKind::GuardQuestion {
                                operation: q.operation,
                                subject: q.subject,
                                why: q.why,
                                can_always: q.always.is_some(),
                            },
                        });
                        needs_render = true;
                    }
                }
                None => {}
            },
            _ = tick.tick() => {
                if let Some(link) = effects.as_mut() {
                    let stale = link.take_stale_prompts();
                    if !stale.is_empty() {
                        state.now_lane.retain(|i| !stale.contains(&i.id));
                        needs_render = true;
                    }
                }
                if let Some((w, h)) = io.size()
                    && (w != width || h != height)
                {
                    width = w;
                    height = h;
                    needs_render = true;
                }
            }
            _ = tokio::time::sleep_until(reconnect_at), if conn.is_none() && !gave_up => {
                match connect().await {
                    Ok(mut fresh) => {
                    // A fresh connection has no effector attached: do it again.
                    if let Some(link) = effects.as_ref() {
                        fresh.set_handle_server_requests(true);
                        if let Err(err) = fresh.effector_attach(link.executor().host_info().clone()).await {
                            state.commit_line(format!("[effector] attach failed: {err}"));
                        }
                    }
                    match fresh.subscribe(*last_seen).await {
                        Ok(sub) => {
                            apply_subscription(state, last_seen, sub);
                            state.ambient.reconnecting = false;
                            state.ambient.notice = None;
                            conn = Some(fresh);
                            backoff = RECONNECT_MIN;
                            needs_render = true;
                        }
                        Err(_) => {
                            backoff = (backoff * 2).min(RECONNECT_MAX);
                            reconnect_at = tokio::time::Instant::now() + backoff;
                        }
                    }
                }
                Err(err) => {
                        if let Some(msg) = err.message() {
                            state.ambient.notice = Some(msg);
                            needs_render = true;
                        }
                        if err.retryable() {
                            backoff = (backoff * 2).min(RECONNECT_MAX);
                            reconnect_at = tokio::time::Instant::now() + backoff;
                        } else {
                            gave_up = true;
                            state.ambient.reconnecting = false;
                            needs_render = true;
                        }
                    }
                }
            }
        }

        if resubscribe && let Some(client) = conn.as_mut() {
            match client.subscribe(*last_seen).await {
                Ok(sub) => {
                    apply_subscription(state, last_seen, sub);
                    needs_render = true;
                }
                Err(_) => lost = true,
            }
        }
        if lost && conn.is_some() {
            conn = None;
            // The server failed its waiters when the connection dropped: stop what is running.
            if let Some(link) = effects.as_mut() {
                link.abort();
                state
                    .now_lane
                    .retain(|i| !matches!(i.kind, NowKind::GuardQuestion { .. }));
            }
            state.ambient.reconnecting = true;
            backoff = RECONNECT_MIN;
            reconnect_at = tokio::time::Instant::now() + backoff;
            needs_render = true;
        }

        if needs_render {
            let frame = renderer.render(state, width, height);
            io.draw(&frame)?;
        }
    }
    Ok(conn)
}

/// Whether to render one frame and exit instead of running the interactive UI.
fn one_shot(args: &TuiArgs) -> bool {
    args.once || !is_stdin_tty() || !is_stdout_tty()
}

fn frame_size(args: &TuiArgs) -> (u16, u16) {
    terminal_size().map_or((args.width, args.height), |s| (s.cols, s.rows))
}

/// Run the golem terminal UI (or a single frame when `--once` or not on a TTY).
pub async fn run(args: TuiArgs) -> Result<()> {
    let default_socket = default_socket_path();
    let auto = args.socket.is_none() && !args.hosted;
    let socket_exists = auto && default_socket.exists();
    let has_credentials = auto && !socket_exists && stored_credentials_present()?;
    match select_target(
        args.socket.as_deref(),
        args.hosted,
        &default_socket,
        socket_exists,
        has_credentials,
    ) {
        Target::Local(socket) => run_local(&args, &socket, false).await,
        Target::NothingAvailable(socket) => run_local(&args, &socket, true).await,
        Target::Hosted => run_hosted_target(&args).await,
    }
}

#[cfg(feature = "hosted")]
fn stored_credentials_present() -> Result<bool> {
    crate::hosted::credentials_present()
}

#[cfg(not(feature = "hosted"))]
fn stored_credentials_present() -> Result<bool> {
    Ok(false)
}

#[cfg(feature = "hosted")]
async fn run_hosted_target(args: &TuiArgs) -> Result<()> {
    crate::hosted::run_hosted(args).await
}

#[cfg(not(feature = "hosted"))]
async fn run_hosted_target(_args: &TuiArgs) -> Result<()> {
    Err(GolemError::InvalidArgument(
        "this build of golem has no hosted support (rebuild with the `hosted` feature)".into(),
    ))
}

async fn run_local(args: &TuiArgs, socket: &Path, hint_login: bool) -> Result<()> {
    let info = || ClientInfo::new("golem", env!("CARGO_PKG_VERSION"));
    let offered = if one_shot(args) {
        Vec::new()
    } else {
        vec![agd_proto::CAPABILITY_EFFECTOR_V1.to_string()]
    };
    let (mut client, welcome) =
        UnixClient::connect_unix_with_capabilities(socket, info(), offered.clone())
            .await
            .map_err(|e| match map_connect_error(socket, e) {
                GolemError::DaemonUnavailable { socket, source }
                    if hint_login && cfg!(feature = "hosted") =>
                {
                    GolemError::NothingToConnectTo { socket, source }
                }
                other => other,
            })?;
    if one_shot(args) {
        return write_once(&mut client, args).await;
    }
    drive(client, welcome, args, || async {
        UnixClient::connect_unix_with_capabilities(socket, info(), offered.clone())
            .await
            .map(|(client, _welcome)| client)
    })
    .await
}

/// Fetch one snapshot, render a full frame and write it to stdout.
async fn write_once<T: Transport>(client: &mut Client<T>, args: &TuiArgs) -> Result<()> {
    let (width, height) = frame_size(args);
    let frame = render_once(client, width, height).await?;
    write_frame_to_stdout(&frame)
}

/// When the daemon offers `effector.v1`, become its effector client: start the executor (guard
/// and host) on the workspace and attach. `None` when the daemon does not offer it or attaching
/// failed; the reason is shown in the stream.
async fn attach_effector<T: Transport>(
    client: &mut Client<T>,
    welcome: &Welcome,
    args: &TuiArgs,
    state: &mut TuiState,
) -> Option<EffectLink> {
    if !welcome
        .capabilities
        .iter()
        .any(|c| c == agd_proto::CAPABILITY_EFFECTOR_V1)
    {
        return None;
    }
    let setup = (|| -> std::result::Result<EffectLink, String> {
        let dir = guard::golem_config_dir().ok_or("cannot determine golem's config directory")?;
        let guard_path = dir.join("guard.toml");
        // A broken guard.toml must never fall back to something looser: do not attach.
        let config = guard::GuardConfig::load(&guard_path)?;
        let host_id = load_or_create_host_id(&dir).map_err(|e| format!("host id: {e}"))?;
        let workspace = match &args.workspace {
            Some(w) => w.clone(),
            None => std::env::current_dir().map_err(|e| format!("current directory: {e}"))?,
        };
        Ok(EffectLink::start(
            &workspace,
            &host_id,
            config,
            Some(guard_path),
        ))
    })();
    let link = match setup {
        Ok(link) => link,
        Err(err) => {
            state.commit_line(format!("[effector] not attaching: {err}"));
            return None;
        }
    };
    client.set_handle_server_requests(true);
    match client
        .effector_attach(link.executor().host_info().clone())
        .await
    {
        Ok(()) => {
            state.commit_line(format!(
                "[effector] tools run on this machine in {}",
                guard::sanitize(&link.executor().host_info().workspace_root)
            ));
            Some(link)
        }
        Err(err) => {
            client.set_handle_server_requests(false);
            state.commit_line(format!("[effector] attach failed: {err}"));
            None
        }
    }
}

/// The stable random host id stored in golem's config directory (created on first use).
pub fn load_or_create_host_id(dir: &Path) -> io::Result<String> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let path = dir.join("host_id");
    if let Ok(text) = std::fs::read_to_string(&path) {
        let id = text.trim();
        if id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(id.to_string());
        }
    }
    let mut bytes = [0_u8; 16];
    let urandom_ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_ok();
    if !urandom_ok {
        return Err(io::Error::other("cannot read /dev/urandom"));
    }
    let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)?;
    writeln!(file, "{id}")?;
    Ok(id)
}

/// Run the interactive UI over any transport; `connect` re-establishes the connection.
async fn drive<T, C, Fut, E>(
    mut client: Client<T>,
    welcome: Welcome,
    args: &TuiArgs,
    connect: C,
) -> Result<()>
where
    T: Transport,
    C: FnMut() -> Fut,
    Fut: Future<Output = std::result::Result<Client<T>, E>>,
    E: ConnectFailure,
{
    let mut renderer = DiffRenderer::new();
    let mut state = TuiState::new();
    state.set_capabilities(welcome.capabilities.clone());
    let mut last_seen_event_id = None;
    let subscription = client.subscribe(None).await.map_err(map_client_error)?;
    apply_subscription(&mut state, &mut last_seen_event_id, subscription);
    // After the subscription: its snapshot replaces the stream, and the attach notice must stay.
    let mut effects = attach_effector(&mut client, &welcome, args, &mut state).await;

    let mut tty_guard = RawTtyGuard::acquire_stdin()?;
    tty_guard.enter_alt_screen()?;

    let (width, height) = frame_size(args);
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

    let result = session_loop(
        client,
        connect,
        &mut state,
        &mut last_seen_event_id,
        &mut key_rx,
        &mut StdoutIo,
        &mut renderer,
        width,
        height,
        &mut effects,
    )
    .await;
    // Quitting kills whatever the mind still has running on this machine.
    drop(effects);

    let _ = tty_guard.leave_alt_screen();
    drop(tty_guard);
    if let Some(mut client) = result? {
        let _ = client.client_detach().await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_client::MockTransport;
    use agd_proto::{ActionCategory, PendingApproval, TaintLevel, UsageReport};
    use agd_proto::{IpcRequest, IpcResponse};

    fn sample_snapshot() -> StreamSnapshotData {
        StreamSnapshotData {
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
            transcript: vec![],
            partial_text: None,
            partial_reasoning: None,
        }
    }

    #[test]
    fn tui_hydration_and_turn_events() {
        let snap = sample_snapshot();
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
        assert!(
            state
                .stream_lines
                .contains(&"partial reply +more".to_string())
        );
    }

    #[test]
    fn shard_slug_parsing() {
        assert_eq!(parse_shard_slug("continuum").unwrap(), ShardId::Continuum);
        assert_eq!(
            parse_shard_slug("topic:rust").unwrap(),
            ShardId::Topic("rust".into())
        );
        assert!(parse_shard_slug("topic:").is_err());
        assert!(parse_shard_slug("unknown:foo").is_err());
    }

    #[tokio::test]
    async fn render_once_against_mock_transport() {
        let mut t = MockTransport::new();
        t.push_response(IpcResponse::StreamSnapshot(sample_snapshot()));
        let mut c = Client::new(t);
        let frame = render_once(&mut c, 100, 30).await.unwrap();
        assert!(matches!(
            c.transport().requests()[..],
            [IpcRequest::StreamSnapshot]
        ));
        assert!(frame.contains("User: ping"), "frame: {frame:?}");
        assert!(frame.contains("partial reply"), "frame: {frame:?}");
    }

    #[tokio::test]
    async fn render_once_surfaces_daemon_error() {
        let mut t = MockTransport::new();
        t.push_response(IpcResponse::Error {
            code: "x".into(),
            message: "boom".into(),
        });
        let err = render_once(&mut Client::new(t), 100, 30).await.unwrap_err();
        assert!(matches!(err, GolemError::DaemonReturned(m) if m == "boom"));
    }

    // ---- session loop (subscribe / push / reconnect) ----

    use agd_client::Result as ClientResult;
    use agd_proto::{Frame, SequencedTurnEvent};
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    /// Transport with scripted incoming frames that never reports end-of-stream by itself:
    /// once the script is empty `recv` pends, like a quiet socket. `Close` ends the stream.
    enum Step {
        Frame(Frame),
        Close,
    }

    struct ScriptTransport {
        script: VecDeque<Step>,
        sent: Arc<Mutex<Vec<Frame>>>,
    }

    impl ScriptTransport {
        fn new(script: Vec<Step>) -> (Self, Arc<Mutex<Vec<Frame>>>) {
            let sent = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    script: script.into(),
                    sent: Arc::clone(&sent),
                },
                sent,
            )
        }
    }

    impl Transport for ScriptTransport {
        async fn send(&mut self, frame: Frame) -> ClientResult<()> {
            self.sent.lock().unwrap().push(frame);
            Ok(())
        }

        async fn recv(&mut self) -> ClientResult<Option<Frame>> {
            match self.script.pop_front() {
                Some(Step::Frame(f)) => Ok(Some(f)),
                Some(Step::Close) => Ok(None),
                None => std::future::pending().await,
            }
        }
    }

    #[derive(Default)]
    struct CaptureIo {
        frames: Vec<String>,
    }

    impl LoopIo for CaptureIo {
        fn size(&self) -> Option<(u16, u16)> {
            Some((100, 30))
        }

        fn draw(&mut self, frame: &str) -> Result<()> {
            self.frames.push(frame.to_string());
            Ok(())
        }
    }

    fn evt(id: u64, kind: TurnEventKind) -> Step {
        Step::Frame(Frame::Evt {
            id,
            body: SequencedTurnEvent {
                event_id: id,
                timestamp_ms: 0,
                kind,
            },
        })
    }

    fn res(id: u64, body: IpcResponse) -> Step {
        Step::Frame(Frame::Res { id, body })
    }

    fn welcome(id: u64) -> Step {
        res(
            id,
            IpcResponse::Welcome {
                protocol_version: 1,
                server_version: "t".into(),
                capabilities: vec!["subscribe".into()],
                continuum_id: "c".into(),
                latest_event_id: None,
            },
        )
    }

    fn subscribed(id: u64, latest: Option<u64>) -> Step {
        res(
            id,
            IpcResponse::Subscribed {
                events: vec![],
                latest_event_id: latest,
                gap_detected: false,
                snapshot: None,
            },
        )
    }

    async fn subscribed_client(
        script: Vec<Step>,
    ) -> (Client<ScriptTransport>, Arc<Mutex<Vec<Frame>>>) {
        let (t, sent) = ScriptTransport::new(script);
        let mut c = Client::new(t);
        c.subscribe(None).await.unwrap();
        (c, sent)
    }

    #[tokio::test(start_paused = true)]
    async fn idle_loop_sends_no_frames_for_five_seconds() {
        let (client, sent) = subscribed_client(vec![subscribed(1, None)]).await;
        assert_eq!(sent.lock().unwrap().len(), 1, "only the subscribe so far");
        let (_key_tx, mut key_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let mut state = TuiState::new();
        let mut last_seen = None;
        let mut io = CaptureIo::default();
        let mut renderer = DiffRenderer::new();
        let ran = tokio::time::timeout(
            Duration::from_secs(5),
            session_loop(
                client,
                || async { Err::<Client<ScriptTransport>, _>(ClientError::ConnectionClosed) },
                &mut state,
                &mut last_seen,
                &mut key_rx,
                &mut io,
                &mut renderer,
                100,
                30,
                &mut None,
            ),
        )
        .await;
        assert!(ran.is_err(), "the loop must still be running (idle)");
        assert_eq!(
            sent.lock().unwrap().len(),
            1,
            "an idle loop must send nothing"
        );
        assert!(io.frames.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn unknown_slash_command_is_a_local_error_and_sends_no_frame() {
        let (client, sent) = subscribed_client(vec![subscribed(1, None)]).await;
        let (key_tx, mut key_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        key_tx.send(b"/nope\r".to_vec()).unwrap();
        let mut state = TuiState::new();
        let mut last_seen = None;
        let mut io = CaptureIo::default();
        let mut renderer = DiffRenderer::new();
        let ran = tokio::time::timeout(
            Duration::from_secs(2),
            session_loop(
                client,
                || async { Err::<Client<ScriptTransport>, _>(ClientError::ConnectionClosed) },
                &mut state,
                &mut last_seen,
                &mut key_rx,
                &mut io,
                &mut renderer,
                100,
                30,
                &mut None,
            ),
        )
        .await;
        assert!(ran.is_err());
        assert_eq!(
            sent.lock().unwrap().len(),
            1,
            "only the subscribe; no prompt frame"
        );
        assert!(io.frames.concat().contains("unknown command: /nope"));
    }

    #[tokio::test(start_paused = true)]
    async fn pushed_events_update_view_with_no_polling_requests() {
        let (client, sent) = subscribed_client(vec![
            subscribed(1, Some(4)),
            // 3 and 4 were already reflected: must be skipped; a Gap marker never counts.
            evt(
                4,
                TurnEventKind::TextDelta {
                    text: "stale".into(),
                },
            ),
            evt(5, TurnEventKind::TurnStarted { exchange_seq: 1 }),
            evt(
                6,
                TurnEventKind::TextDelta {
                    text: "hello pushed world".into(),
                },
            ),
            evt(
                7,
                TurnEventKind::StatusChanged {
                    status: sample_snapshot().status,
                },
            ),
        ])
        .await;
        let (_key_tx, mut key_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let mut state = TuiState::new();
        let mut last_seen = Some(4);
        let mut io = CaptureIo::default();
        let mut renderer = DiffRenderer::new();
        let ran = tokio::time::timeout(
            Duration::from_secs(2),
            session_loop(
                client,
                || async { Err::<Client<ScriptTransport>, _>(ClientError::ConnectionClosed) },
                &mut state,
                &mut last_seen,
                &mut key_rx,
                &mut io,
                &mut renderer,
                100,
                30,
                &mut None,
            ),
        )
        .await;
        assert!(ran.is_err());
        assert_eq!(last_seen, Some(7));
        let screen = io.frames.concat();
        assert!(screen.contains("hello pushed world"), "{screen:?}");
        assert!(!screen.contains("stale"));
        assert_eq!(state.ambient.active_model.as_deref(), Some("sonnet"));
        assert_eq!(state.now_lane.len(), 1);
        assert_eq!(sent.lock().unwrap().len(), 1, "no polling requests");
    }

    struct Fatal;
    impl ConnectFailure for Fatal {
        fn retryable(&self) -> bool {
            false
        }
        fn message(&self) -> Option<String> {
            Some("no hosted mind yet".into())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn non_retryable_connect_failure_stops_retrying_and_shows_notice() {
        let (client, _sent) = subscribed_client(vec![subscribed(1, None), Step::Close]).await;
        let attempts = Arc::new(Mutex::new(0u32));
        let (_key_tx, mut key_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let mut state = TuiState::new();
        let mut last_seen = None;
        let mut io = CaptureIo::default();
        let mut renderer = DiffRenderer::new();
        let a2 = Arc::clone(&attempts);
        let connect = move || {
            let a2 = Arc::clone(&a2);
            async move {
                *a2.lock().unwrap() += 1;
                Err::<Client<ScriptTransport>, _>(Fatal)
            }
        };
        let ran = tokio::time::timeout(
            Duration::from_secs(60),
            session_loop(
                client,
                connect,
                &mut state,
                &mut last_seen,
                &mut key_rx,
                &mut io,
                &mut renderer,
                100,
                30,
                &mut None,
            ),
        )
        .await;
        assert!(ran.is_err(), "loop keeps running (user can still quit)");
        assert_eq!(
            *attempts.lock().unwrap(),
            1,
            "no retry after a fatal failure"
        );
        assert!(!state.ambient.reconnecting);
        assert_eq!(state.ambient.notice.as_deref(), Some("no hosted mind yet"));
        let screen = io.frames.join("");
        assert!(
            screen.contains("no hosted mind yet") && screen.contains("OFFLINE"),
            "{screen}"
        );
    }

    #[test]
    fn target_selection_rules() {
        let def = PathBuf::from("/run/agd.sock");
        let sel = |socket: Option<&str>, hosted, exists, creds| {
            select_target(socket.map(Path::new), hosted, &def, exists, creds)
        };
        // --socket wins over everything
        assert_eq!(
            sel(Some("/x"), false, true, true),
            Target::Local("/x".into())
        );
        assert_eq!(
            sel(Some("/x"), false, false, false),
            Target::Local("/x".into())
        );
        // --hosted wins over an existing default socket
        assert_eq!(sel(None, true, true, false), Target::Hosted);
        // auto: default socket, then credentials, then nothing
        assert_eq!(sel(None, false, true, true), Target::Local(def.clone()));
        assert_eq!(sel(None, false, false, true), Target::Hosted);
        assert_eq!(
            sel(None, false, false, false),
            Target::NothingAvailable(def.clone())
        );
    }

    #[tokio::test(start_paused = true)]
    async fn connection_loss_reconnects_with_handshake_and_resubscribes_from_last_seen() {
        let (client, _sent1) = subscribed_client(vec![
            subscribed(1, None),
            evt(8, TurnEventKind::TurnStarted { exchange_seq: 1 }),
            evt(
                9,
                TurnEventKind::TextDelta {
                    text: "before drop".into(),
                },
            ),
            Step::Close,
        ])
        .await;
        let (t2, sent2) = ScriptTransport::new(vec![
            welcome(1),
            res(
                2,
                IpcResponse::Subscribed {
                    events: vec![SequencedTurnEvent {
                        event_id: 10,
                        timestamp_ms: 0,
                        kind: TurnEventKind::TextDelta {
                            text: " and after".into(),
                        },
                    }],
                    latest_event_id: Some(10),
                    gap_detected: false,
                    snapshot: None,
                },
            ),
        ]);
        let transports = Arc::new(Mutex::new(vec![t2]));
        let attempts = Arc::new(Mutex::new(0u32));

        let (_key_tx, mut key_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let mut state = TuiState::new();
        let mut last_seen = None;
        let mut io = CaptureIo::default();
        let mut renderer = DiffRenderer::new();
        let connect = {
            let transports = Arc::clone(&transports);
            let attempts = Arc::clone(&attempts);
            move || {
                let transports = Arc::clone(&transports);
                let attempts = Arc::clone(&attempts);
                async move {
                    *attempts.lock().unwrap() += 1;
                    // The first attempt fails (daemon still down), the second succeeds.
                    if *attempts.lock().unwrap() == 1 {
                        return Err(ClientError::ConnectionClosed);
                    }
                    let t = transports.lock().unwrap().pop().unwrap();
                    Client::connect(t, ClientInfo::new("golem", "0"))
                        .await
                        .map(|(c, _)| c)
                }
            }
        };
        let ran = tokio::time::timeout(
            Duration::from_secs(10),
            session_loop(
                client,
                connect,
                &mut state,
                &mut last_seen,
                &mut key_rx,
                &mut io,
                &mut renderer,
                100,
                30,
                &mut None,
            ),
        )
        .await;
        assert!(ran.is_err());
        assert_eq!(
            *attempts.lock().unwrap(),
            2,
            "one failed attempt then success (backoff)"
        );
        let frames = sent2.lock().unwrap().clone();
        match &frames[..] {
            [
                Frame::Req {
                    body: IpcRequest::Hello { .. },
                    ..
                },
                Frame::Req {
                    body:
                        IpcRequest::Subscribe {
                            since_event_id: Some(9),
                        },
                    ..
                },
            ] => {}
            other => panic!("unexpected frames on the new connection: {other:?}"),
        }
        assert_eq!(last_seen, Some(10));
        assert!(!state.ambient.reconnecting);
        let screen = io.frames.concat();
        assert!(
            screen.contains("RECONNECTING"),
            "ambient bar must show reconnecting"
        );
        assert!(
            screen.contains("before drop"),
            "screen is kept while reconnecting"
        );
        assert!(screen.contains("and after"));
    }

    #[tokio::test(start_paused = true)]
    async fn gap_event_triggers_resubscribe_and_snapshot_rebuilds_view() {
        let snap = StreamSnapshotData {
            committed_lines: vec!["rebuilt line".into()],
            provisional_buffer: String::new(),
            status: sample_snapshot().status,
            latest_event_id: Some(50),
            transcript: vec![],
            partial_text: None,
            partial_reasoning: None,
        };
        let (client, sent) = subscribed_client(vec![
            subscribed(1, None),
            evt(3, TurnEventKind::TurnStarted { exchange_seq: 1 }),
            evt(
                3,
                TurnEventKind::Gap {
                    latest_event_id: Some(50),
                },
            ),
            res(
                2,
                IpcResponse::Subscribed {
                    events: vec![],
                    latest_event_id: Some(50),
                    gap_detected: true,
                    snapshot: Some(snap),
                },
            ),
        ])
        .await;
        let (_key_tx, mut key_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let mut state = TuiState::new();
        let mut last_seen = None;
        let mut io = CaptureIo::default();
        let mut renderer = DiffRenderer::new();
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            session_loop(
                client,
                || async { Err::<Client<ScriptTransport>, _>(ClientError::ConnectionClosed) },
                &mut state,
                &mut last_seen,
                &mut key_rx,
                &mut io,
                &mut renderer,
                100,
                30,
                &mut None,
            ),
        )
        .await;
        let frames = sent.lock().unwrap().clone();
        assert!(matches!(
            &frames[1],
            Frame::Req {
                body: IpcRequest::Subscribe {
                    since_event_id: Some(3)
                },
                ..
            }
        ));
        assert_eq!(last_seen, Some(50));
        assert!(io.frames.concat().contains("rebuilt line"));
    }

    #[test]
    fn rich_events_render_into_the_view() {
        let mut state = TuiState::new();
        apply_turn_event_to_tui(
            &mut state,
            TurnEventKind::ToolCallStarted {
                tool_call_id: "t1".into(),
                tool_name: "bash".into(),
                args_preview: Some("{\"command\":\"ls\"}".into()),
            },
        );
        apply_turn_event_to_tui(
            &mut state,
            TurnEventKind::ToolCallFinished {
                tool_call_id: "t1".into(),
                is_error: true,
                summary: Some("exit 2".into()),
            },
        );
        apply_turn_event_to_tui(
            &mut state,
            TurnEventKind::ModelChanged {
                model: "smart".into(),
            },
        );
        apply_turn_event_to_tui(
            &mut state,
            TurnEventKind::RebasePerformed {
                trigger: "free_clean".into(),
            },
        );
        assert!(
            state
                .stream_lines
                .iter()
                .any(|l| l.contains("bash") && l.contains("command"))
        );
        assert!(
            state
                .stream_lines
                .iter()
                .any(|l| l.contains("[tool_err] t1: exit 2"))
        );
        assert!(
            state
                .stream_lines
                .iter()
                .any(|l| l == "[rebase] free_clean")
        );
        assert_eq!(state.ambient.active_model.as_deref(), Some("smart"));
    }

    // ---- effector client plumbing ----------------------------------------------------

    #[test]
    fn host_id_is_random_stable_and_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("golem");
        let first = load_or_create_host_id(&cfg).unwrap();
        assert_eq!(first.len(), 32);
        assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(
            load_or_create_host_id(&cfg).unwrap(),
            first,
            "stable across runs"
        );
        let mode = std::fs::metadata(cfg.join("host_id"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o077,
            0,
            "host id file must not be group/world readable"
        );
        // A different config dir is a different host.
        let other = load_or_create_host_id(&dir.path().join("other")).unwrap();
        assert_ne!(other, first);
        // A corrupt file is replaced rather than trusted.
        std::fs::write(cfg.join("host_id"), "not-an-id").unwrap();
        assert_eq!(load_or_create_host_id(&cfg).unwrap().len(), 32);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn approving_a_guard_question_answers_locally_and_remembers_nothing_for_the_daemon() {
        use crate::executor::EffectEvent;
        use agd_proto::effect::{EffectRequest, EffectResponse, FileContent, WriteExpectation};

        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let outside = tmp.path().join("outside.txt");
        let mut link = EffectLink::start(&ws, "h", crate::guard::GuardConfig::default(), None);
        let exec = std::sync::Arc::clone(link.executor());
        let req = EffectRequest::FsWrite {
            path: outside.to_string_lossy().into_owned(),
            content: FileContent::Utf8("hi".into()),
            create_dirs: false,
            expect: WriteExpectation::Any,
            approval: None,
        };
        let op = tokio::spawn(async move { exec.handle(7, req).await });
        let Some(EffectEvent::Prompt(prompt)) = link.next_event().await else {
            panic!("expected a question")
        };
        let (id, q) = link.show_prompt(prompt);
        assert_eq!(id, "guard-7");
        assert_eq!(q.operation, "write file");
        assert!(q.why.contains("outside the workspace"));
        assert!(!outside.exists(), "nothing happens before the answer");

        // `/approve guard-7` as the user types it.
        let mut state = TuiState::new();
        state.push_now(NowItem {
            id: id.clone(),
            title: q.operation.clone(),
            detail: q.why.clone(),
            kind: NowKind::GuardQuestion {
                operation: q.operation,
                subject: q.subject,
                why: q.why,
                can_always: false,
            },
        });
        state.input_buffer = "/approve guard-7".into();
        let action = match state.handle_key(crate::tui::KeyEvent::Enter) {
            InputAction::Dispatch(a) => a,
            other => panic!("{other:?}"),
        };
        let mut effects = Some(link);
        let mut model = None;
        // No daemon connection at all: a guard answer must not need one.
        let quit = dispatch_action::<agd_client::MockTransport>(
            None,
            &mut state,
            action,
            &mut model,
            &mut effects,
        )
        .await;
        assert!(!quit);
        assert!(state.now_lane.is_empty());
        let resp = op.await.unwrap();
        assert!(matches!(resp, EffectResponse::Written { .. }), "{resp:?}");
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "hi");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn denying_a_guard_question_returns_denied_by_user() {
        use crate::executor::EffectEvent;
        use agd_proto::effect::{EffectErrorCode, EffectRequest, EffectResponse};

        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let mut link = EffectLink::start(&ws, "h", crate::guard::GuardConfig::default(), None);
        let exec = std::sync::Arc::clone(link.executor());
        let outside = tmp.path().to_string_lossy().into_owned();
        let op = tokio::spawn(async move {
            exec.handle(3, EffectRequest::FsStat { path: outside })
                .await
        });
        let Some(EffectEvent::Prompt(prompt)) = link.next_event().await else {
            panic!()
        };
        let (id, _) = link.show_prompt(prompt);
        let mut state = TuiState::new();
        let mut effects = Some(link);
        let mut model = None;
        let action = UserAction::DenyNow {
            id,
            note: "no".into(),
        };
        dispatch_action::<agd_client::MockTransport>(
            None,
            &mut state,
            action,
            &mut model,
            &mut effects,
        )
        .await;
        let resp = op.await.unwrap();
        assert!(
            matches!(
                resp,
                EffectResponse::Error {
                    code: EffectErrorCode::DeniedByUser,
                    ..
                }
            ),
            "{resp:?}"
        );
    }

    async fn scripted_client_acking_resolve() -> Client<ScriptTransport> {
        let (t, _sent) = ScriptTransport::new(vec![res(
            1,
            IpcResponse::Ack {
                accepted: true,
                detail: None,
            },
        )]);
        Client::new(t)
    }

    #[tokio::test]
    async fn approvals_sent_to_the_daemon_are_remembered_with_what_was_displayed() {
        use agd_proto::PendingApproval;
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let link = EffectLink::start(&ws, "h", crate::guard::GuardConfig::default(), None);
        let git = ws.join(".git/config").to_string_lossy().into_owned();

        // The daemon's status shows an approval; the user approves it.
        let mut state = TuiState::new();
        let status = DaemonStatusSnapshot {
            continuum_idle: false,
            active_model: "m".into(),
            effective_taint: agd_proto::TaintLevel::TrustedUser,
            kv_cache_hit_pct: 0.0,
            total_billed_usd: 0.0,
            total_usage: Default::default(),
            llm_calls: 0,
            active_workers: 0,
            pending_approvals: vec![PendingApproval {
                id: "apr-000009".into(),
                category: agd_proto::ActionCategory::WorktreeEdit,
                target: git.clone(),
                reason: "confirm".into(),
                taint: agd_proto::TaintLevel::TrustedUser,
                requested_ms: 0,
            }],
            queued_steers: 0,
            queued_follow_ups: 0,
            shards: vec![],
            intentions_count: 0,
            sleep_triggers: 0,
        };
        apply_status_to_tui(&mut state, &status);
        assert!(state.approval_meta.contains_key("apr-000009"));
        state.input_buffer = "/approve apr-000009".into();
        let InputAction::Dispatch(action) = state.handle_key(crate::tui::KeyEvent::Enter) else {
            panic!()
        };

        // A scripted daemon that accepts the resolution.
        let mut client = scripted_client_acking_resolve().await;
        let mut effects = Some(link);
        let mut model = None;
        dispatch_action(
            Some(&mut client),
            &mut state,
            action,
            &mut model,
            &mut effects,
        )
        .await;
        let link = effects.unwrap();

        // The guard now lets exactly that write through without asking.
        let req = agd_proto::effect::EffectRequest::FsWrite {
            path: git,
            content: agd_proto::effect::FileContent::Utf8("x".into()),
            create_dirs: true,
            expect: agd_proto::effect::WriteExpectation::Any,
            approval: Some("apr-000009".into()),
        };
        let resp = link.executor().handle(1, req).await;
        assert!(
            matches!(resp, agd_proto::effect::EffectResponse::Written { .. }),
            "{resp:?}"
        );
    }

    #[test]
    fn guard_questions_survive_status_updates() {
        let mut state = TuiState::new();
        state.push_now(NowItem {
            id: "guard-1".into(),
            title: "t".into(),
            detail: "d".into(),
            kind: NowKind::GuardQuestion {
                operation: "run command".into(),
                subject: "make".into(),
                why: "no sandbox".into(),
                can_always: true,
            },
        });
        let snap = sample_snapshot();
        apply_status_to_tui(&mut state, &snap.status);
        assert!(state.now_lane.iter().any(|i| i.id == "guard-1"));
    }

    const PROVIDER_TEST_KEY: &str = "zq81-plainkey-not-a-known-prefix-77aa";

    async fn run_provider_action(
        action: UserAction,
        responses: Vec<IpcResponse>,
    ) -> (TuiState, Vec<agd_proto::Request>) {
        let mut mock = MockTransport::new();
        for r in responses {
            mock.push_response(r);
        }
        let mut client = Client::new(mock);
        let mut state = TuiState::new();
        let mut model = None;
        let mut effects = None;
        dispatch_action(
            Some(&mut client),
            &mut state,
            action,
            &mut model,
            &mut effects,
        )
        .await;
        let sent = client.transport().requests().into_iter().cloned().collect();
        (state, sent)
    }

    #[tokio::test]
    async fn setting_a_key_shows_one_result_line_and_never_the_key() {
        let key = agd_proto::Secret::new(PROVIDER_TEST_KEY);
        let (state, sent) = run_provider_action(
            UserAction::SetProviderKey {
                provider: "synthetic".into(),
                secret: key.clone(),
            },
            vec![IpcResponse::Ack {
                accepted: true,
                detail: Some("key accepted, using synthetic:syn:small:text".into()),
            }],
        )
        .await;
        assert_eq!(
            state.stream_lines,
            vec!["synthetic: key accepted, using synthetic:syn:small:text"]
        );
        assert!(
            matches!(&sent[0], agd_proto::Request::ProviderSetCredential { provider, secret }
            if provider == "synthetic" && *secret == key)
        );

        // A refusal is shown as one line; a daemon that wrongly echoes the key is scrubbed.
        let (state, _) = run_provider_action(
            UserAction::SetProviderKey {
                provider: "synthetic".into(),
                secret: key,
            },
            vec![IpcResponse::Error {
                code: "invalid_credential".into(),
                message: format!("synthetic rejected the key {PROVIDER_TEST_KEY} (HTTP 401)"),
            }],
        )
        .await;
        assert_eq!(state.stream_lines.len(), 1);
        assert!(
            state.stream_lines[0].starts_with("synthetic: synthetic rejected the key <redacted>")
        );
        assert!(!state.stream_lines[0].contains(PROVIDER_TEST_KEY));
    }

    #[tokio::test]
    async fn provider_list_and_remove_print_state_and_source() {
        let (state, _) = run_provider_action(
            UserAction::ProviderList,
            vec![IpcResponse::ProviderList {
                providers: vec![
                    agd_proto::ProviderStatus {
                        id: "synthetic".into(),
                        configured: true,
                        source: Some("vault".into()),
                        default_model: Some("synthetic:syn:small:text".into()),
                    },
                    agd_proto::ProviderStatus {
                        id: "openai".into(),
                        configured: false,
                        source: None,
                        default_model: None,
                    },
                ],
            }],
        )
        .await;
        assert_eq!(
            state.stream_lines,
            vec![
                "[provider] synthetic: key from vault (default model synthetic:syn:small:text)",
                "[provider] openai: no key (/provider add openai)",
            ]
        );
        let (state, sent) = run_provider_action(
            UserAction::ProviderRemove {
                name: "synthetic".into(),
            },
            vec![IpcResponse::Ack {
                accepted: true,
                detail: Some("vault entry removed; no key remains".into()),
            }],
        )
        .await;
        assert_eq!(
            state.stream_lines,
            vec!["synthetic: vault entry removed; no key remains"]
        );
        assert!(
            matches!(&sent[0], agd_proto::Request::ProviderClear { provider } if provider == "synthetic")
        );
    }
}
