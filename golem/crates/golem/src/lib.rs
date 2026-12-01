#![deny(unsafe_code)]
#![warn(clippy::all)]

//! golem: the differential 3-lane terminal UI client for `agathodaemond`.
//!
//! Depends only on `agd-proto` (wire types) and `agd-client` (transport); it contains no
//! daemon or core logic.

pub mod tty;
pub mod tui;

use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use agd_client::{ClientError, Transport, UnixIpcClient};
use agd_proto::{
    DaemonStatusSnapshot, IpcRequest, IpcResponse, ShardId, StreamSnapshotData, SubmitQueueMode,
    TurnEventKind, TurnOutcome,
};
use clap::Args;
use thiserror::Error;
use tokio::sync::mpsc;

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
    /// Render one snapshot frame and exit without attaching raw TTY input.
    #[arg(long)]
    pub once: bool,
}

/// Default Unix socket path for `agathodaemond` (duplicated from `agd-cli`).
pub fn default_socket_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|s| !s.is_empty()) {
        PathBuf::from(dir).join("agathodaemon").join("daemon.sock")
    } else {
        std::env::temp_dir().join("agathodaemon").join("daemon.sock")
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

/// Fetch a stream snapshot over any [`Transport`].
pub async fn fetch_snapshot<T: Transport>(transport: &mut T) -> Result<StreamSnapshotData> {
    match transport
        .request(IpcRequest::StreamSnapshot)
        .await
        .map_err(map_client_error)?
    {
        IpcResponse::StreamSnapshot(data) => Ok(data),
        IpcResponse::Error { message, .. } => Err(GolemError::DaemonReturned(message)),
        other => Err(GolemError::DaemonProtocol(format!(
            "unexpected response to StreamSnapshot: {other:?}"
        ))),
    }
}

/// Fetch one snapshot over `transport` and render it as a single full frame.
pub async fn render_once<T: Transport>(transport: &mut T, width: u16, height: u16) -> Result<String> {
    let snapshot = fetch_snapshot(transport).await?;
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

/// Run the golem terminal UI (or a single frame when `--once` or not on a TTY).
pub async fn run(args: TuiArgs) -> Result<()> {
    let socket = args.socket.unwrap_or_else(default_socket_path);
    let mut client = UnixIpcClient::connect(&socket)
        .await
        .map_err(|e| map_connect_error(&socket, e))?;
    let snapshot = client.stream_snapshot().await.map_err(map_client_error)?;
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


#[cfg(test)]
mod tests {
    use super::*;
    use agd_client::MockTransport;
    use agd_proto::{ActionCategory, PendingApproval, TaintLevel, UsageReport};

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
        assert!(state.stream_lines.contains(&"partial reply +more".to_string()));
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
        let frame = render_once(&mut t, 100, 30).await.unwrap();
        assert!(matches!(t.requests(), [IpcRequest::StreamSnapshot]));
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
        let err = render_once(&mut t, 100, 30).await.unwrap_err();
        assert!(matches!(err, GolemError::DaemonReturned(m) if m == "boom"));
    }
}
