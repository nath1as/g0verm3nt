#![deny(unsafe_code)]
#![warn(clippy::all)]

//! golem: the terminal client for `agathodaemond` (Claude Code's screen, Neovim's modes).
//!
//! Depends only on `agd-proto` (wire types) and `agd-client` (transport); it contains no
//! daemon or core logic.

mod activity;
pub mod agatho;
pub mod app;
pub mod cli;
pub mod commands;
pub mod executor;
#[cfg(feature = "hosted")]
pub mod hosted;
pub mod input;
pub mod items;
pub mod keymap;
pub mod markdown;
pub mod permissions;
pub mod perms;
pub mod picker;
pub mod provider_cli;
pub mod rowmark;
pub mod secret_cli;
pub mod synth;
pub mod term;
pub mod theme;
pub mod transcript;
pub mod tty;
pub mod tui;
pub mod view;
pub mod vim;

use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use agd_client::{
    Client, ClientError, ServerMessage, Subscription, Transport, UnixClient, Welcome,
};
use agd_proto::{
    ClientInfo, NoticeKind, SequencedTurnEvent, StreamSnapshotData, SubmitQueueMode, TurnEventKind,
};
use clap::Args;
use crossterm::event::{Event, EventStream};
use futures_util::StreamExt as _;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::{TerminalOptions, Viewport};
use thiserror::Error;
use tokio::sync::mpsc;

use crate::app::{Action, App, Approval, ConnInfo, GuardAnswer, Mode};
use crate::executor::{EffectEvent, EffectLink, PromptAnswer};
use crate::perms::{Perms, local_action};

use crate::theme::Theme;
use crate::tty::{is_stdin_tty, is_stdout_tty, terminal_size};
use crate::tui::UserAction;
/// The permission engine's types, for callers that build an engine of their own (tests).
pub use agd_permissions as engine;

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

/// The current time on the clock the session loop runs on (tokio's, so tests can pause it).
fn clock() -> Instant {
    tokio::time::Instant::now().into_std()
}

/// Fetch one snapshot over `transport` and render it as one plain-text frame.
pub async fn render_once<T: Transport>(
    client: &mut Client<T>,
    width: u16,
    height: u16,
) -> Result<String> {
    render_once_with(client, None, ConnInfo::default(), width, height).await
}

/// [`render_once`] with the capabilities from the handshake and where the session is connected.
pub async fn render_once_with<T: Transport>(
    client: &mut Client<T>,
    capabilities: Option<Vec<String>>,
    conn: ConnInfo,
    width: u16,
    height: u16,
) -> Result<String> {
    let mut app = App::new(clock());
    app.capabilities = capabilities;
    if app.thread_overview() {
        refresh_thread_list(client, &mut app).await.map_err(map_client_error)?;
    } else {
        app.load_snapshot(&fetch_snapshot(client).await?, clock());
    }
    app.conn = conn;
    Ok(view::render_plain(
        &mut app,
        width,
        height,
        &Theme::from_env(),
    ))
}

/// Hydrate a complete [`App`] from a daemon [`StreamSnapshotData`] payload.
pub fn hydrate_app(snapshot: &StreamSnapshotData, capabilities: Option<Vec<String>>) -> App {
    let mut app = App::new(clock());
    app.capabilities = capabilities;
    app.load_snapshot(snapshot, clock());
    app
}

/// Fold a [`Subscription`] into the view: a snapshot replaces the transcript (keeping what the
/// user is typing); otherwise the replayed events are applied. Updates `last_seen`.
fn apply_subscription(app: &mut App, last_seen: &mut Option<u64>, sub: Subscription) {
    match sub.snapshot {
        Some(snapshot) => {
            app.load_snapshot(&snapshot, clock());
            *last_seen = snapshot.latest_event_id.max(sub.latest_event_id);
        }
        None => {
            for ev in sub.events {
                apply_sequenced_event(app, last_seen, ev);
            }
            *last_seen = (*last_seen).max(sub.latest_event_id);
        }
    }
}

async fn read_thread_preview<T: Transport>(client: &mut Client<T>, id: &str) -> agd_client::Result<StreamSnapshotData> {
    use agd_proto::{IpcRequest as Request, IpcResponse as Response};
    match client.request(Request::ThreadRequest { thread_id: id.into(), request: Box::new(Request::StreamSnapshot) }).await? {
        Response::StreamSnapshot(snap) => Ok(snap),
        Response::Error { code, message } => Err(ClientError::Remote { code, message }),
        _ => Err(ClientError::Protocol("expected a thread snapshot".into())),
    }
}

async fn refresh_thread_list<T: Transport>(
    client: &mut Client<T>,
    app: &mut App,
) -> agd_client::Result<()> {
    let threads = client.thread_list().await?;
    let mut changed = false;
    for thread in &threads {
        if let Some(preview) = app.thread_previews.get_mut(&thread.id)
            && (thread.running || !preview.status.continuum_idle || preview.status.active_workers > 0
                || thread.latest_event_id.is_some() && thread.latest_event_id != preview.latest_event_id) {
            let snapshot = read_thread_preview(client, &thread.id).await?;
            if *preview != snapshot { *preview = snapshot; changed = true; }
        }
    }
    if app.threads != threads {
        app.update_threads(threads);
    } else if changed {
        app.show_thread_nodes();
    }
    let status = client.status().await?;
    app.ambient.total_usage = Some(status.total_usage);
    app.ambient.kv_pct = status.kv_cache_hit_pct;
    app.ambient.billed_usd = status.total_billed_usd;
    app.ambient.model = Some(status.active_model);
    Ok(())
}

async fn subscribe_view<T: Transport>(
    client: &mut Client<T>,
    app: &mut App,
    last_seen: &mut Option<u64>,
) -> agd_client::Result<()> {
    client.target_thread(app.thread_id.as_deref());
    if app.thread_overview() {
        if client.is_subscribed() {
            client.unsubscribe().await?;
        }
        *last_seen = None;
        refresh_thread_list(client, app).await
    } else {
        let sub = client.subscribe(*last_seen).await?;
        apply_subscription(app, last_seen, sub);
        Ok(())
    }
}

/// Apply one pushed event unless it is already reflected (`event_id <= last_seen`).
/// `Gap` markers never advance `last_seen`.
fn apply_sequenced_event(app: &mut App, last_seen: &mut Option<u64>, ev: SequencedTurnEvent) {
    if matches!(ev.kind, TurnEventKind::Gap { .. }) {
        return;
    }
    if last_seen.is_some_and(|seen| ev.event_id <= seen) {
        return;
    }
    *last_seen = Some(ev.event_id);
    app.on_turn_event(&ev, clock());
}

pub(crate) fn write_text_to_stdout(text: &str) -> Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    let mut stdout = io::stdout().lock();
    stdout.write_all(text.as_bytes())?;
    stdout.flush()?;
    Ok(())
}

/// Terminal output used by [`session_loop`] (a seam for tests).
trait LoopIo {
    fn draw(&mut self, app: &mut App) -> Result<()>;
    fn resize(&mut self, width: u16, height: u16);
    fn copy(&mut self, text: &str) -> Result<()>;
    /// Ctrl-z: give the terminal back, stop until continued, take it again.
    fn suspend(&mut self) -> Result<()>;
}

/// The real terminal: ratatui over crossterm, in a fixed full-screen viewport.
struct TermIo {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
    theme: Theme,
    cursor_mode: Option<Mode>,
}

impl TermIo {
    fn new(width: u16, height: u16, theme: Theme) -> Result<Self> {
        let terminal = Terminal::with_options(
            CrosstermBackend::new(io::stdout()),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, width, height)),
            },
        )?;
        Ok(Self {
            terminal,
            theme,
            cursor_mode: None,
        })
    }
}

impl LoopIo for TermIo {
    fn draw(&mut self, app: &mut App) -> Result<()> {
        let theme = self.theme;
        self.terminal.draw(|f| view::draw(f, app, &theme))?;
        let mode = app.current_mode();
        if self.cursor_mode != Some(mode) {
            self.cursor_mode = Some(mode);
            crossterm::execute!(self.terminal.backend_mut(), term::cursor_style(mode))?;
        }
        Ok(())
    }

    fn resize(&mut self, width: u16, height: u16) {
        let _ = self.terminal.resize(Rect::new(0, 0, width, height));
    }

    fn copy(&mut self, text: &str) -> Result<()> {
        use std::io::Write as _;
        let backend = self.terminal.backend_mut();
        backend.write_all(app::osc52(text).as_bytes())?;
        backend.flush()?;
        Ok(())
    }

    fn suspend(&mut self) -> Result<()> {
        term::suspend()?;
        // The shell drew over the screen: forget what we think is on it and the cursor shape.
        self.cursor_mode = None;
        // Not `Terminal::clear()`: it asks the terminal for the cursor position and waits for the
        // reply on stdin, which the key reader consumes, so it times out. `resize` clears the
        // viewport and the back buffer without asking, and also picks up a window that changed
        // size while golem was stopped.
        let (width, height) = crossterm::terminal::size()?;
        self.terminal.resize(Rect::new(0, 0, width, height))?;
        Ok(())
    }
}

const RECONNECT_MIN: Duration = Duration::from_millis(500);
const RECONNECT_MAX: Duration = Duration::from_secs(5);
/// Spinner frame interval, ticking only while a turn runs.
const SPINNER_TICK: Duration = Duration::from_millis(100);
/// What this process holds on the local machine: the executor's link (when the daemon offered
/// `effector.v1`) and the handle on the permission engine behind `/permissions`, `/undo` and
/// `/secret` (also without an effector).
#[derive(Default)]
pub(crate) struct Local {
    pub link: Option<EffectLink>,
    pub perms: Option<Perms>,
    /// The secret index (names and descriptions) the daemon was last told about; `None` until
    /// it was sent on this connection.
    pub sent_index: Option<Vec<agd_proto::SecretEntry>>,
    /// The opened folders the daemon was last told about (client-effector mode).
    pub sent_folders: Option<Vec<agd_proto::effect::FolderEntry>>,
}

impl Local {
    #[cfg(test)]
    pub(crate) fn none() -> Self {
        Self::default()
    }
}

/// How often to look for guard questions whose operation ended (only while one is on screen).
const STALE_CHECK: Duration = Duration::from_millis(250);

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
async fn recv_effect_event(local: &mut Local) -> Option<EffectEvent> {
    match &mut local.link {
        Some(link) => link.next_event().await,
        None => std::future::pending().await,
    }
}

/// The result line of a daemon call: errors in red, the rest plain.
fn report(app: &mut App, text: String, is_error: bool) {
    if is_error {
        app.flash_error(text);
    } else {
        app.flash(text);
    }
}

/// The result line of `/forget-untrusted`, in plain words.
fn clean_result(dropped: usize, rebuilt: bool) -> String {
    if dropped == 0 {
        return "nothing untrusted to drop".to_string();
    }
    let what = if dropped == 1 { "source" } else { "sources" };
    let tail = if rebuilt { "; context rebuilt" } else { "" };
    format!("dropped {dropped} untrusted {what}{tail}")
}

/// Client-effector mode: tells the daemon the names and descriptions (never values) of the
/// secrets in this machine's secrets file, whenever they differ from what it was last told. An
/// older daemon answers with an error; that is not retried.
async fn sync_secret_index<T: Transport>(client: Option<&mut Client<T>>, local: &mut Local) {
    let (Some(client), Some(_), Some(perms)) = (client, local.link.as_ref(), local.perms.as_ref())
    else {
        return;
    };
    let index = perms.secret_index();
    if local.sent_index.as_ref() != Some(&index) {
        let _ = client.secret_index(index.clone()).await;
        local.sent_index = Some(index);
    }
    // The folders open on this machine, so the mind is told which ones commands can see.
    let folders = perms.opened_entries();
    if local.sent_folders.as_ref() != Some(&folders) {
        let _ = client.opened_folders(folders.clone()).await;
        local.sent_folders = Some(folders);
    }
}

/// Approves a daemon approval. `answer` is sent along only for a question of the daemon's
/// permission engine (it offered answers); a plain approval is yes or no.
async fn approve_daemon<T: Transport>(
    client: &mut Client<T>,
    app: &mut App,
    local: &Local,
    id: String,
    answer: GuardAnswer,
) {
    // What the user saw for this approval; the guard remembers it so the effect that follows is
    // not asked about a second time.
    let shown = app.approval_meta.remove(&id);
    let wire = shown
        .as_ref()
        .filter(|p| !p.offered.is_empty())
        .map(|_| answer.to_wire());
    match client.resolve_approval(id.clone(), true, None, wire).await {
        Ok(_) => {
            if let (Some(link), Some(p)) = (local.link.as_ref(), shown) {
                link.executor()
                    .remember_approval(&id, p.category, &p.target);
            }
        }
        Err(err) => app.flash_error(format!("[approve_err] {err}")),
    }
}

/// Carry out one user action against the daemon. Returns `true` to quit.
async fn dispatch_action<T: Transport>(
    client: Option<&mut Client<T>>,
    app: &mut App,
    action: UserAction,
    preferred_model_override: &mut Option<String>,
    local: &mut Local,
) -> bool {
    // Answers to this machine's own guard questions never go to the daemon.
    if let Some(link) = local.link.as_mut() {
        let answered = match &action {
            UserAction::ApproveNow { id } => link.answer_prompt(id, PromptAnswer::Once),
            UserAction::ApproveAlways { id } => link.answer_prompt(id, PromptAnswer::Here),
            UserAction::ApproveEverywhere { id } => {
                link.answer_prompt(id, PromptAnswer::Everywhere)
            }
            UserAction::DenyNow { id, .. } => link.answer_prompt(id, PromptAnswer::No),
            UserAction::DenyNever { id } => link.answer_prompt(id, PromptAnswer::Never),
            _ => false,
        };
        if answered {
            return false;
        }
    }
    // Everything about this machine's own permissions, undo journal and secrets is answered
    // here, with or without a daemon.
    let secrets_touched = matches!(
        action,
        UserAction::SecretStore { .. }
            | UserAction::SecretRemove { .. }
            | UserAction::FolderOpen { .. }
            | UserAction::FolderClose { .. }
            | UserAction::PermFolderMode { .. }
    );
    let mut client = client;
    let Some(action) = local_action(app, local.perms.as_ref(), local.link.is_some(), action) else {
        if secrets_touched {
            sync_secret_index(client.as_deref_mut(), local).await;
        }
        return false;
    };
    match action {
        UserAction::Quit => return true,
        UserAction::SwitchModel { model } => {
            *preferred_model_override = Some(model.clone());
            app.flash(format!("[model] active model set to {model}"));
            return false;
        }
        _ => {}
    }
    let Some(client) = client else {
        if let UserAction::LoadChoices(list) = &action {
            app.picker_failed(*list, "[ipc_error] not connected; reconnecting");
        }
        if let UserAction::AgathoReport { window } = &action {
            app.agatho_failed(*window, "not connected; reconnecting");
        }
        app.flash_error("[ipc_error] not connected; reconnecting");
        if let UserAction::NewThread(text) = &action { app.input.set(text); }
        if let UserAction::StartTurn(t) | UserAction::Steer(t) | UserAction::FollowUp(t) = &action {
            app.drop_pending(t);
            if app.input.is_empty() { app.input.set(t); }
        }
        return false;
    };
    let prompt = match &action {
        UserAction::StartTurn(msg) | UserAction::NewThread(msg) => Some((SubmitQueueMode::StartOrSteer, msg)),
        UserAction::Steer(msg) => Some((SubmitQueueMode::Steer, msg)),
        UserAction::FollowUp(msg) => Some((SubmitQueueMode::FollowUp, msg)),
        _ => None,
    };
    let workspace = if (prompt.is_some() || matches!(action, UserAction::AnswerQuestion { .. }))
        && app.has_capability(agd_proto::CAPABILITY_LOCAL_WORKSPACE)
    {
        let Some(perms) = local.perms.as_ref() else {
            if let Some((_, msg)) = prompt {
                app.drop_pending(msg);
                if app.input.is_empty() { app.input.set(msg); }
            }
            app.flash_error("Cannot submit from this workspace: local permissions failed to load");
            return false;
        };
        Some(perms.host().info().workspace_root.clone())
    } else {
        None
    };
    if let Some((mode, msg)) = prompt {
        let new_id = if matches!(action, UserAction::NewThread(_)) {
            match random_id() {
                Ok(id) => Some(id),
                Err(err) => {
                    app.input.set(msg);
                    app.flash_error(format!("Cannot create thread: {err}"));
                    return false;
                }
            }
        } else { None };
        if let Some(perms) = local.perms.as_ref() {
            perms.note_user_text(msg);
        }
        sync_secret_index(Some(&mut *client), local).await;
        client.target_thread(new_id.as_deref().or(app.thread_id.as_deref()));
        if mode == SubmitQueueMode::StartOrSteer {
            app.set_running(true, clock());
        }
        let reply_to = if new_id.is_none() {
            app.reply_target.clone()
        } else { None };
        let submitted = client.submit_prompt_to("tui", mode, msg, preferred_model_override.clone(), workspace, reply_to).await;
        let sent = submitted.is_ok();
        match submitted {
            Ok(_) if new_id.is_some() => {
                app.switch_thread(new_id);
            }
            Ok(detail) if detail == "answer queued" || detail == "existing answer recorded" => {
                app.drop_pending(msg);
                if let Some(id) = app.composer_question().map(|question| question.id.clone()) {
                    app.dismiss_question(id);
                }
                app.flash(if detail == "existing answer recorded" { "Answer recorded" } else { "Answer queued" });
            }
            Ok(detail) if detail == "follow_up_queued" => {
                if let Some(p) = app.pending.iter_mut().rev().find(|p| p.text == *msg) {
                    p.kind = crate::app::PendingKind::FollowUp;
                }
            }
            Ok(_) => {}
            Err(err) => {
                if mode == SubmitQueueMode::StartOrSteer {
                    app.set_running(false, clock());
                }
                app.drop_pending(msg);
                if new_id.is_some() {
                    client.target_thread(app.thread_id.as_deref());
                }
                if app.input.is_empty() { app.input.set(msg); }
                app.flash_error(format!("[ipc_error] {err}"));
            }
        }
        if sent { app.reply_sent(); }
        return false;
    }
    match action {
        UserAction::AnswerQuestion { id, answer } => {
            if let Some(perms) = local.perms.as_ref() {
                perms.note_user_text(&answer);
            }
            match client.answer_question_in(id.clone(), answer.clone(), workspace).await {
                Ok(detail) => {
                    app.dismiss_question(id);
                    if detail != "existing answer recorded" {
                        app.reply_sent();
                    } else if app.mode.is_typing() && app.input.is_empty() {
                        app.reply_sent();
                    }
                    app.flash(if detail == "existing answer recorded" { "Answer recorded" } else { "Answer queued" });
                }
                Err(ClientError::Remote { code, .. }) if code == "unknown_question" => {
                    app.dismiss_question(id);
                    app.flash("Question already closed");
                }
                Err(err) => {
                    if app.composer_question().is_some_and(|q| q.id == id) && app.input.is_empty() {
                        app.input.set(&answer);
                    }
                    app.flash_error(format!("[ipc_error] {err}"));
                }
            }
        }
        UserAction::Clean => match client.clean().await {
            Ok(rep) => app.flash(clean_result(rep.unmounted_external.len(), rep.rebased)),
            Err(err) => app.flash_error(format!("[clean_err] {}", remote_text(&err))),
        },
        UserAction::ContextReport => match client.context_report().await {
            Ok(c) => {
                let ascii = app.theme.glyphs.bar == "|";
                app.local_output(agatho::context_lines(&c, ascii));
            }
            Err(err) => app.flash_error(format!("[context_err] {}", remote_text(&err))),
        },
        UserAction::AgathoReport { window } => match client.agatho_report(window).await {
            Ok(report) => app.agatho_loaded(report),
            Err(err) => app.agatho_failed(window, remote_text(&err)),
        },
        UserAction::ApproveNow { id } => {
            approve_daemon(client, app, local, id, GuardAnswer::Once).await
        }
        UserAction::ApproveAlways { id } => {
            approve_daemon(client, app, local, id, GuardAnswer::Here).await
        }
        UserAction::ApproveEverywhere { id } => {
            approve_daemon(client, app, local, id, GuardAnswer::Everywhere).await
        }
        UserAction::DenyNever { id } => {
            let shown = app.approval_meta.remove(&id);
            let wire = shown
                .as_ref()
                .filter(|p| !p.offered.is_empty())
                .map(|_| GuardAnswer::Never.to_wire());
            if let Err(err) = client
                .resolve_approval(id, false, Some("denied by user".into()), wire)
                .await
            {
                app.flash_error(format!("[deny_err] {err}"));
            }
        }
        UserAction::DenyNow { id, note } => {
            let shown = app.approval_meta.remove(&id);
            let wire = shown
                .as_ref()
                .filter(|p| !p.offered.is_empty())
                .map(|_| GuardAnswer::No.to_wire());
            if let Err(err) = client.resolve_approval(id, false, Some(note), wire).await {
                app.flash_error(format!("[deny_err] {err}"));
            }
        }
        UserAction::Status => match client.status().await {
            Ok(s) => app.local_output(vec![
                format!(
                    "[status] {} model={} taint={:?}",
                    if s.continuum_idle { "idle" } else { "active" },
                    s.active_model,
                    s.effective_taint
                ),
                format!(
                    "  workers={} approvals={} intentions={}",
                    s.active_workers,
                    s.pending_approvals.len(),
                    s.intentions_count
                ),
                format!(
                    "  queued steers={} follow-ups={} billed=${:.4}",
                    s.queued_steers, s.queued_follow_ups, s.total_billed_usd
                ),
            ]),
            Err(err) => app.flash_error(format!("[status_err] {err}")),
        },
        UserAction::ListIntentions => match client.intention_list().await {
            Ok(list) if list.is_empty() => app.flash("[intentions] (none scheduled)"),
            Ok(list) => app.local_output(
                list.into_iter()
                    .map(|i| {
                        let on = if i.enabled { "" } else { " [DISABLED]" };
                        format!(
                            "[intention] {} {:?} fired={}{on}: {}",
                            i.id, i.schedule, i.fired_count, i.prompt
                        )
                    })
                    .collect(),
            ),
            Err(err) => app.flash_error(format!("[intention_err] {err}")),
        },
        UserAction::CancelIntention { id } => match client.intention_cancel(id).await {
            Ok(msg) => app.flash(format!("[intention] {msg}")),
            Err(err) => app.flash_error(format!("[intention_err] {err}")),
        },
        UserAction::ProviderList => match client.provider_list().await {
            Ok(providers) => app.local_output(
                providers
                    .into_iter()
                    .map(|p| {
                        let default = p
                            .default_model
                            .map(|m| format!(" (default model {m})"))
                            .unwrap_or_default();
                        match p.source {
                            Some(source) if p.configured => {
                                format!("[provider] {}: key from {source}{default}", p.id)
                            }
                            _ => format!(
                                "[provider] {}: no key (/provider add {}){default}",
                                p.id, p.id
                            ),
                        }
                    })
                    .collect(),
            ),
            Err(err) => app.flash_error(format!("[provider_err] {}", remote_text(&err))),
        },
        UserAction::ProviderRemove { name } => match client.provider_clear(name.clone()).await {
            Ok(detail) => report(app, format!("{name}: {detail}"), false),
            Err(err) => report(app, format!("{name}: {}", remote_text(&err)), true),
        },
        UserAction::SetProviderKey { provider, secret } => {
            let result = client
                .provider_set_credential(provider.clone(), secret.clone())
                .await;
            let (text, is_error) = match result {
                Ok(detail) => (detail, false),
                Err(err) => (remote_text(&err), true),
            };
            // The daemon never echoes a key; a misbehaving one still must not reach the screen.
            let text = text.replace(secret.expose(), "<redacted>");
            report(app, format!("{provider}: {text}"), is_error);
        }
        UserAction::SetModel { model } => match client.set_model(model).await {
            Ok(detail) => app.flash(format!("[model] {detail}")),
            Err(err) => app.flash_error(format!("[model] {}", remote_text(&err))),
        },
        UserAction::PreviewThread(id) => match read_thread_preview(client, &id).await {
            Ok(snapshot) => {
                app.thread_previews.insert(id, snapshot);
                app.show_thread_nodes();
                app.twin.cur.off = 0;
            }
            Err(err) => app.flash_error(format!("Cannot open thread: {err}")),
        },
        UserAction::LoadChoices(list) => load_choices(client, app, list).await,
        UserAction::NewThread(_) | UserAction::StartTurn(_) | UserAction::Steer(_) | UserAction::FollowUp(_)
        | UserAction::Quit | UserAction::SwitchModel { .. } | UserAction::Refresh => unreachable!("handled by the session loop or above"),
        UserAction::PermOpen
        | UserAction::PermSetMode { .. }
        | UserAction::PermAddRule { .. }
        | UserAction::PermEditRule { .. }
        | UserAction::PermDeleteRule { .. }
        | UserAction::PermUndoConfig
        | UserAction::PermAuditLog
        | UserAction::Undo { .. }
        | UserAction::SecretList
        | UserAction::SecretRemove { .. }
        | UserAction::SecretStore { .. }
        | UserAction::FolderOpen { .. }
        | UserAction::FolderClose { .. }
        | UserAction::PermFolderMode { .. } => unreachable!("handled by local_action"),
    }
    false
}

/// Fetch the list a picker is waiting for and hand it to the app (or its failure).
async fn load_choices<T: Transport>(
    client: &mut Client<T>,
    app: &mut App,
    list: picker::RemoteList,
) {
    use picker::RemoteList;
    match list {
        RemoteList::Models => match client.list_models().await {
            Ok((active, models)) => {
                app.picker_loaded(list, picker::model_choices(&active, &models))
            }
            Err(err) => app.picker_failed(list, format!("[model_err] {}", remote_text(&err))),
        },
        RemoteList::Providers => match client.provider_list().await {
            Ok(providers) => app.picker_loaded(list, picker::provider_choices(&providers)),
            Err(err) => app.picker_failed(list, format!("[provider_err] {}", remote_text(&err))),
        },
        RemoteList::Undo | RemoteList::Secrets | RemoteList::Folders => {
            unreachable!("local lists are loaded by local_action")
        }
        RemoteList::Intentions => match client.intention_list().await {
            Ok(intentions) => {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(0));
                app.picker_loaded(list, picker::intention_choices(&intentions, now_ms));
            }
            Err(err) => app.picker_failed(list, format!("[intention_err] {}", remote_text(&err))),
        },
    }
}

/// The daemon's message of a refused request, else the error's own text.
fn remote_text(err: &ClientError) -> String {
    match err {
        ClientError::Remote { message, .. } => message.clone(),
        other => other.to_string(),
    }
}

/// When the loop next has to wake up on its own: the spinner frame while a turn runs, the end
/// of a message or guard window, a look for stale guard questions while one is on screen.
/// `None` when idle: nothing is polled and nothing is redrawn.
fn next_wake(app: &App, guard_questions: bool, now: Instant) -> Option<Instant> {
    let mut wake = app.next_deadline();
    let mut earlier = |t: Instant| wake = Some(wake.map_or(t, |w| w.min(t)));
    if app.spinner_active() {
        earlier(now + SPINNER_TICK);
    }
    if guard_questions {
        earlier(now + STALE_CHECK);
    }
    wake
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionExit {
    Quit,
    Refresh,
}

/// Carry out the update and report any requested exit from this frontend.
async fn run_actions<T: Transport>(
    actions: Vec<Action>,
    conn: &mut Option<Client<T>>,
    app: &mut App,
    io: &mut dyn LoopIo,
    preferred_model_override: &mut Option<String>,
    local: &mut Local,
) -> Result<Option<SessionExit>> {
    for action in actions {
        match action {
            Action::User(UserAction::Refresh) => return Ok(Some(SessionExit::Refresh)),
            Action::User(a) => {
                if matches!(a, UserAction::LoadChoices(_)) {
                    // The daemon may take a few seconds (a live model catalogue): show the
                    // picker's `loading…` row before waiting for it.
                    io.draw(app)?;
                }
                if dispatch_action(conn.as_mut(), app, a, preferred_model_override, local).await {
                    return Ok(Some(SessionExit::Quit));
                }
            }
            Action::Copy(text) => io.copy(&text)?,
            Action::Suspend => {
                io.suspend()?;
                io.draw(app)?;
            }
        }
    }
    Ok(None)
}

/// The interactive loop: a `select!` over terminal events, pushed daemon events, a wake-up
/// timer that exists only while something animates or expires, and, while disconnected, the
/// reconnect timer. Nothing is polled: an idle loop sends no frames and draws nothing.
/// `connect` must perform the handshake (not the subscription).
///
/// Returns the live client (if any) when the user quits or the terminal's input closes.
async fn session_loop<T, C, Fut, E>(
    client: Client<T>,
    mut connect: C,
    app: &mut App,
    last_seen: &mut Option<u64>,
    events: &mut mpsc::UnboundedReceiver<Event>,
    io: &mut dyn LoopIo,
    local: &mut Local,
) -> Result<(Option<Client<T>>, SessionExit)>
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
    let mut preferred_model_override: Option<String> = None;
    let mut subscribed_thread = app.thread_id.clone();
    let mut catalog_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(2), Duration::from_secs(2),
    );
    catalog_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        let mut needs_render = false;
        let mut lost = false;
        let mut resubscribe = false;
        let guard_questions = local.link.is_some() && app.approvals.iter().any(|a| a.guard);
        let wake = next_wake(app, guard_questions, clock());
        let wake_at = wake.map(tokio::time::Instant::from_std);

        tokio::select! {
            _ = catalog_tick.tick(), if app.thread_overview() && conn.is_some() => {
                if let Err(err) = refresh_thread_list(conn.as_mut().unwrap(), app).await {
                    app.flash_error(format!("Cannot refresh threads: {err}"));
                    lost = true;
                }
                needs_render = true;
            }
            maybe_event = events.recv() => {
                let Some(event) = maybe_event else {
                    return Ok((conn, SessionExit::Quit));
                };
                let now = clock();
                let actions = match event {
                    Event::Key(key) => {
                        needs_render = true;
                        app.on_key(key, now)
                    }
                    Event::Paste(text) => {
                        needs_render = true;
                        app.on_paste(&text, now)
                    }
                    Event::Resize(w, h) => {
                        io.resize(w, h);
                        needs_render = true;
                        Vec::new()
                    }
                    _ => Vec::new(),
                };
                if let Some(exit) = run_actions(actions, &mut conn, app, io, &mut preferred_model_override, local).await? {
                    return Ok((conn, exit));
                }
            }
            msg = recv_server_message(&mut conn) => {
                match msg {
                    Ok(Some(ServerMessage::Event(ev))) => {
                        if app.thread_overview() {
                            // Unsubscribe can leave events queued before its acknowledgement.
                        } else if matches!(ev.kind, TurnEventKind::Gap { .. }) {
                            resubscribe = true;
                        } else {
                            let before = *last_seen;
                            apply_sequenced_event(app, last_seen, ev);
                            needs_render = *last_seen != before;
                        }
                    }
                    Ok(Some(ServerMessage::Request { id, body })) => match local.link.as_mut() {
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
            event = recv_effect_event(local) => match event {
                Some(EffectEvent::Result(id, body)) => {
                    if let Some(c) = conn.as_mut()
                        && c.respond(id, body).await.is_err()
                    {
                        lost = true;
                    }
                    // A file the user edited by hand may have been reloaded: say if it was bad.
                    if let Some(p) = local.perms.as_ref() {
                        let notices = p.take_notices();
                        if !notices.is_empty() {
                            app.now = clock();
                            app.flash_error(notices.join("; "));
                            needs_render = true;
                        }
                    }
                }
                Some(EffectEvent::Notice(text)) => {
                    app.now = clock();
                    app.flash(text);
                    if let Some(p) = local.perms.as_ref() {
                        app.perm_refresh(p.view());
                    }
                    needs_render = true;
                }
                Some(EffectEvent::Prompt(prompt)) => {
                    if let Some(link) = local.link.as_mut() {
                        let (id, q) = link.show_prompt(prompt);
                        app.now = clock();
                        app.push_approval(Approval::from_guard(id, &q));
                        needs_render = true;
                    }
                }
                None => {}
            },
            _ = tokio::time::sleep_until(wake_at.unwrap_or_else(tokio::time::Instant::now)), if wake_at.is_some() => {
                let now = clock();
                if let Some(link) = local.link.as_mut() {
                    let stale = link.take_stale_prompts();
                    if !stale.is_empty() {
                        app.now = now;
                        app.remove_approvals_where(|a| stale.contains(&a.id));
                        needs_render = true;
                    }
                }
                needs_render |= app.tick(now);
            }
            _ = tokio::time::sleep_until(reconnect_at), if conn.is_none() && !gave_up => {
                match connect().await {
                    Ok(mut fresh) => {
                        // A fresh connection has no effector attached: do it again.
                        if let Some(link) = local.link.as_ref() {
                            fresh.set_handle_server_requests(true);
                            if let Err(err) = fresh.effector_attach(link.executor().host_info().clone()).await {
                                app.note(NoticeKind::Error, format!("[effector] attach failed: {err}"));
                            }
                        }
                        // The new daemon connection knows no index yet.
                        local.sent_index = None;
                        local.sent_folders = None;
                        sync_secret_index(Some(&mut fresh), local).await;
                        match subscribe_view(&mut fresh, app, last_seen).await {
                            Ok(()) => {
                                subscribed_thread = app.thread_id.clone();
                                app.reconnecting = false;
                                app.notice = None;
                                app.note(NoticeKind::Info, "connection restored");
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
                            app.notice = Some(msg);
                            needs_render = true;
                        }
                        if err.retryable() {
                            backoff = (backoff * 2).min(RECONNECT_MAX);
                            reconnect_at = tokio::time::Instant::now() + backoff;
                        } else {
                            gave_up = true;
                            app.reconnecting = false;
                            needs_render = true;
                        }
                    }
                }
            }
        }

        let changed_thread = subscribed_thread != app.thread_id;
        if changed_thread { *last_seen = None; }
        if (changed_thread || resubscribe) && let Some(client) = conn.as_mut() {
            match subscribe_view(client, app, last_seen).await {
                Ok(()) => {
                    subscribed_thread = app.thread_id.clone();
                    needs_render = true;
                }
                Err(ClientError::Remote { message, .. }) if changed_thread && app.thread_id.is_some() => {
                    app.switch_thread(None);
                    app.flash_error(format!("Cannot open thread: {message}"));
                    subscribed_thread = None;
                    lost = subscribe_view(client, app, last_seen).await.is_err();
                    needs_render = true;
                }
                Err(_) => lost = true,
            }
        }
        if lost && conn.is_some() {
            conn = None;
            // The server failed its waiters when the connection dropped: stop what is running.
            if let Some(link) = local.link.as_mut() {
                link.abort();
                app.now = clock();
                app.remove_approvals_where(|a| a.guard);
            }
            app.reconnecting = true;
            app.note(NoticeKind::Error, "connection lost; reconnecting");
            backoff = RECONNECT_MIN;
            reconnect_at = tokio::time::Instant::now() + backoff;
            needs_render = true;
        }

        if needs_render {
            io.draw(app)?;
        }
    }
}

/// Whether to render one frame and exit instead of running the interactive UI.
fn one_shot(args: &TuiArgs) -> bool {
    args.once || !is_stdin_tty() || !is_stdout_tty()
}

fn frame_size(args: &TuiArgs) -> (u16, u16) {
    terminal_size().map_or((args.width, args.height), |s| (s.cols, s.rows))
}

/// The workspace shown in the welcome block and the status line.
fn workspace_label(args: Option<&TuiArgs>) -> String {
    let dir = args
        .and_then(|a| a.workspace.clone())
        .or_else(|| std::env::current_dir().ok())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    view::tilde(&dir)
}

/// What the interface says about where it is connected.
pub(crate) fn conn_info(target: String, short: &str, args: Option<&TuiArgs>) -> ConnInfo {
    ConnInfo {
        target,
        short: short.to_string(),
        workspace: workspace_label(args),
        version: env!("CARGO_PKG_VERSION").to_string(),
    }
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
    let conn = conn_info(
        format!("local socket {}", view::tilde(&socket.to_string_lossy())),
        "local",
        Some(args),
    );
    if one_shot(args) {
        return write_once(&mut client, &welcome, conn, args).await;
    }
    drive(client, welcome, args, conn, true, || async {
        UnixClient::connect_unix_with_capabilities(socket, info(), offered.clone())
            .await
            .map(|(client, _welcome)| client)
    })
    .await
}

/// Fetch one snapshot, render a full frame as plain text and write it to stdout.
async fn write_once<T: Transport>(
    client: &mut Client<T>,
    welcome: &Welcome,
    conn: ConnInfo,
    args: &TuiArgs,
) -> Result<()> {
    let (width, height) = frame_size(args);
    let frame = render_once_with(
        client,
        Some(welcome.capabilities.clone()),
        conn,
        width,
        height,
    )
    .await?;
    write_text_to_stdout(&frame)
}

/// Opens the permission engine for the workspace (also without an effector: `/permissions`,
/// `/undo`, `/secret` and the status line need it). A broken `permissions.toml` or
/// `secrets.toml` is reported and nothing attaches: golem never falls back to something looser.
fn open_perms(args: &TuiArgs, welcome: &Welcome, app: &mut App) -> Option<Perms> {
    let effector = welcome
        .capabilities
        .iter()
        .any(|c| c == agd_proto::CAPABILITY_EFFECTOR_V1);
    let workspace = match &args.workspace {
        Some(w) => w.clone(),
        None => match std::env::current_dir() {
            Ok(d) => d,
            Err(e) => {
                app.note(
                    NoticeKind::Error,
                    format!("[permissions] unavailable: current directory: {e}"),
                );
                return None;
            }
        },
    };
    let dirs = engine::Dirs::from_env();
    let host_id = match (&dirs, effector) {
        (Some(d), true) => match load_or_create_host_id(&d.config) {
            Ok(id) => id,
            Err(e) => {
                app.note(
                    NoticeKind::Error,
                    format!("[effector] not attaching: host id: {e}"),
                );
                return None;
            }
        },
        _ => "unattached".to_string(),
    };
    let result = match dirs {
        Some(dirs) => {
            let host =
                std::sync::Arc::new(agd_effector::Host::probe(&workspace).with_host_id(host_id));
            Perms::open_in(dirs, host)
        }
        None => Err("cannot determine golem's directories (no HOME)".to_string()),
    };
    match result {
        Ok(perms) => {
            let notices = perms.take_notices();
            if !notices.is_empty() {
                app.flash(notices.join("; "));
            }
            app.set_perms_status(perms.status());
            Some(perms)
        }
        Err(err) => {
            app.note(
                NoticeKind::Error,
                format!("[permissions] unavailable, tools will not run on this machine: {err}"),
            );
            None
        }
    }
}

/// When the daemon offers `effector.v1`, become its effector client: start the executor (engine
/// and host) on the workspace and attach. `None` when the daemon does not offer it or attaching
/// failed; the reason is shown in the transcript.
async fn attach_effector<T: Transport>(
    client: &mut Client<T>,
    welcome: &Welcome,
    perms: Option<&Perms>,
    app: &mut App,
) -> Option<EffectLink> {
    if !welcome
        .capabilities
        .iter()
        .any(|c| c == agd_proto::CAPABILITY_EFFECTOR_V1)
    {
        return None;
    }
    let perms = perms?;
    let link = EffectLink::start(perms);
    client.set_handle_server_requests(true);
    match client
        .effector_attach(link.executor().host_info().clone())
        .await
    {
        Ok(()) => {
            app.note(
                NoticeKind::Info,
                format!(
                    "[effector] tools run on this machine in {}",
                    engine::paths::sanitize(&link.executor().host_info().workspace_root)
                ),
            );
            Some(link)
        }
        Err(err) => {
            client.set_handle_server_requests(false);
            app.note(
                NoticeKind::Error,
                format!("[effector] attach failed: {err}"),
            );
            None
        }
    }
}

fn random_id() -> io::Result<String> {
    let mut bytes = [0_u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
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
    let id = random_id()?;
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
    conn: ConnInfo,
    machine_tools: bool,
    connect: C,
) -> Result<()>
where
    T: Transport,
    C: FnMut() -> Fut,
    Fut: Future<Output = std::result::Result<Client<T>, E>>,
    E: ConnectFailure,
{
    // Resolve the installed path while our executable is still linked. After an upgrade,
    // /proc/self/exe may identify the old inode as "(deleted)".
    let executable = std::env::current_exe();
    let mut app = App::new(clock());
    app.conn = conn;
    app.set_capabilities(welcome.capabilities.clone());
    let mut last_seen_event_id = None;
    subscribe_view(&mut client, &mut app, &mut last_seen_event_id).await.map_err(map_client_error)?;
    // After the subscription: its snapshot replaces the transcript, and the attach notice must stay.
    let perms = if machine_tools { open_perms(args, &welcome, &mut app) } else { None };
    let link = attach_effector(&mut client, &welcome, perms.as_ref(), &mut app).await;
    let mut local = Local {
        link,
        perms,
        sent_index: None,
        sent_folders: None,
    };
    sync_secret_index(Some(&mut client), &mut local).await;

    term::install_panic_hook();
    let (width, height) = frame_size(args);
    let mut io = TermIo::new(width, height, Theme::from_env())?;
    let guard = term::TerminalGuard::enter()?;
    // Clears the viewport without asking the terminal where its cursor is (no reply is
    // guaranteed, and `Terminal::clear` would wait for one).
    io.resize(width, height);
    io.draw(&mut app)?;

    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<Event>();
    let reader = tokio::spawn(async move {
        let mut stream = EventStream::new();
        while let Some(Ok(event)) = stream.next().await {
            if event_tx.send(event).is_err() {
                break;
            }
        }
    });

    // A terminated or hung-up golem must not leave the terminal raw on the alternate screen.
    let signals = tokio::spawn(async {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut term), Ok(mut hup)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::hangup()),
        ) else {
            return;
        };
        let code = tokio::select! {
            _ = term.recv() => 143,
            _ = hup.recv() => 129,
        };
        let _ = term::restore();
        std::process::exit(code);
    });

    let result = session_loop(
        client,
        connect,
        &mut app,
        &mut last_seen_event_id,
        &mut event_rx,
        &mut io,
        &mut local,
    )
    .await;
    reader.abort();
    signals.abort();
    // Quitting kills whatever the mind still has running on this machine.
    drop(local);

    drop(guard);
    let (client, exit) = result?;
    if let Some(mut client) = client {
        let _ = client.client_detach().await;
    }
    if exit == SessionExit::Refresh {
        use std::os::unix::process::CommandExt;
        let err = std::process::Command::new(executable?)
            .args(std::env::args_os().skip(1))
            .exec();
        return Err(err.into());
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use agd_client::MockTransport;

    /// A permission engine over a temporary configuration directory (never the real one).
    fn test_perms(base: &Path, ws: &Path) -> Perms {
        let dirs = engine::Dirs::new(
            base.join("config/golem"),
            base.join("state/golem"),
            base.join("data/golem"),
        );
        Perms::open_in(
            dirs,
            std::sync::Arc::new(agd_effector::Host::probe(ws).with_host_id("h")),
        )
        .unwrap()
    }
    use agd_proto::{
        ActionCategory, DaemonStatusSnapshot, PendingApproval, TaintLevel, TurnOutcome, UsageReport,
    };
    use agd_proto::{IpcRequest, IpcResponse};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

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
                worker_activity: Vec::new(),
                recent_workers: Vec::new(),
                tasks: Vec::new(),
                pending_questions: Vec::new(),
                pending_approvals: vec![PendingApproval {
                    id: "apr-000001".into(),
                    category: ActionCategory::HostShell,
                    target: "echo hi".into(),
                    reason: "confirm".into(),
                    taint: TaintLevel::TrustedUser,
                    requested_ms: 100,
                    operation: None,
                    why: None,
                    offered: Vec::new(),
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

    fn ev_at(id: u64, kind: TurnEventKind) -> SequencedTurnEvent {
        SequencedTurnEvent {
            event_id: id,
            timestamp_ms: id * 10,
            kind,
        }
    }

    #[test]
    fn o_on_a_node_opens_a_reply_and_escape_closes_it_in_one_key_without_losing_the_draft() {
        use crate::app::Focus;
        let now = clock();
        let press = |app: &mut App, key| app.on_key(KeyEvent::new(key, KeyModifiers::NONE), now);
        let screen = |app: &mut App| view::render_plain(app, 70, 24, &Theme::new(false, true));
        let mut app = App::new(now);
        app.set_capabilities(vec![agd_proto::CAPABILITY_THREADS.into()]);
        app.update_threads(vec![agd_proto::ConversationThread {
            latest_event_id: None,
            id: "work".into(), title: "Verify output".into(), running: false, pending_question_count: 0, task_summary: None,
        }]);
        screen(&mut app);
        press(&mut app, KeyCode::Char('o'));
        assert_eq!(app.thread_id.as_deref(), Some("work"));
        assert!(app.input.is_empty());
        app.input.set("draft line one\ndraft line two");
        press(&mut app, KeyCode::Esc);
        assert!(app.thread_overview() && app.focus == Focus::Transcript && app.mode == Mode::Normal);
        assert_eq!(app.transcript.selected, Some(0));
        assert!(!screen(&mut app).contains("draft line two"));
        press(&mut app, KeyCode::Char('o'));
        assert_eq!(app.input.text(), "draft line one\ndraft line two");
        press(&mut app, KeyCode::Esc);
        screen(&mut app);
        press(&mut app, KeyCode::Enter);
        app.transcript.push(crate::transcript::Item::Daemon(agd_proto::TranscriptItem::Assistant { node: None, text: "Owner response".into() }));
        screen(&mut app);
        press(&mut app, KeyCode::Esc);
        assert!(app.thread_overview() && app.focus == Focus::Transcript && app.mode == Mode::Normal);
        assert!(!screen(&mut app).contains("draft line two"));
        press(&mut app, KeyCode::Char('o'));
        assert_eq!(app.input.text(), "draft line one\ndraft line two");
    }

    #[tokio::test]
    async fn answering_dismisses_only_that_question_even_with_an_older_status_in_flight() {
        let mut app = App::new(clock());
        let mut status = sample_snapshot().status;
        status.pending_approvals.clear();
        status.pending_questions = ["one", "two"].into_iter().map(|id| agd_proto::PendingQuestion {
            id: id.into(), question: format!("Choose {id}?"), origin_tool_call_id: None, owner: None,
        }).collect();
        app.apply_status(&status, clock());
        app.input.set("draft");
        let mut transport = MockTransport::new();
        transport.push_response(IpcResponse::Ack { accepted: true, detail: None });
        transport.push_response(IpcResponse::Ack { accepted: false, detail: Some("retry".into()) });
        transport.push_response(IpcResponse::Error { code: "unknown_question".into(), message: "already answered".into() });
        let mut client = Client::new(transport);
        for (id, remaining) in [("one", 1), ("two", 1), ("two", 0)] {
            dispatch_action(Some(&mut client), &mut app,
                UserAction::AnswerQuestion { id: id.into(), answer: "yes".into() },
                &mut None, &mut Local::none()).await;
            assert_eq!(app.ambient.pending_questions.len(), remaining);
            app.apply_status(&status, clock());
            assert_eq!(app.ambient.pending_questions.len(), remaining);
            let screen = view::render_plain(&mut app, 80, 30, &Theme::new(false, true));
            assert!(!screen.contains("Choose one?"));
            assert_eq!(screen.contains("Pending question"), remaining != 0);
            assert_eq!(app.input.text(), "draft");
        }
    }

    #[tokio::test]
    async fn overview_space_reads_one_thread_and_navigation_skips_its_folded_children() {
        use agd_proto::TranscriptItem;
        let mut app = App::new(clock());
        app.set_capabilities(vec![agd_proto::CAPABILITY_THREADS.into()]);
        let thread = |id: &str| agd_proto::ConversationThread {
            id: id.into(), title: id.into(), running: false, latest_event_id: None,
            pending_question_count: 0, task_summary: None,
        };
        app.update_threads(vec![thread("alpha"), thread("beta")]);
        let render = |app: &mut App| view::render_plain(app, 80, 36, &Theme::new(false, true));
        let key = |app: &mut App, key| app.on_key(KeyEvent::new(key, KeyModifiers::NONE), clock());
        render(&mut app);
        for c in "gg".chars() { key(&mut app, KeyCode::Char(c)); }
        let mut snapshot = sample_snapshot();
        let alpha = agd_proto::ConversationNodeRef::Response { prompt_id: "alpha-root".into(), index: 0 };
        let prompt = |id: &str, text: &str, reply_to| TranscriptItem::User {
            node_id: Some(id.into()), reply_to, text: text.into(), source: "user".into(),
            queue_mode: SubmitQueueMode::StartOrSteer, ts_ms: 0,
        };
        snapshot.transcript = vec![
            prompt("alpha-root", "Alpha root prompt", None),
            TranscriptItem::Assistant { node: Some(alpha.clone()), text: "Alpha answer".into() },
            prompt("sibling", "Separate branch", None),
            prompt("child", "Reply addressed to Alpha answer", Some(alpha)),
        ];
        let mut transport = MockTransport::new();
        transport.push_response(IpcResponse::StreamSnapshot(snapshot));
        let mut client = Client::new(transport);
        let actions = key(&mut app, KeyCode::Char(' '));
        let [Action::User(action @ UserAction::PreviewThread(id))] = &actions[..] else { panic!("{actions:?}") };
        assert_eq!(id, "alpha");
        dispatch_action(Some(&mut client), &mut app, action.clone(), &mut None, &mut Local::none()).await;
        assert!(matches!(client.transport().requests().as_slice(),
            [IpcRequest::ThreadRequest { thread_id, request }] if thread_id == "alpha" && matches!(request.as_ref(), IpcRequest::StreamSnapshot)));
        assert!(app.thread_overview());
        let visible = render(&mut app);
        assert_eq!(visible.matches("Alpha root prompt").count(), 1);
        assert!(visible.contains("├─┬─ Golem ") && visible.contains("Alpha answer") && visible.contains("beta"), "{visible}");
        key(&mut app, KeyCode::Char('j'));
        assert!(visible.find("Separate branch").unwrap() < visible.find("Reply addressed to Alpha answer").unwrap());
        key(&mut app, KeyCode::Char('j'));
        assert!(matches!(&app.transcript.entries[app.twin.anchor().slot].item,
            crate::transcript::Item::Daemon(TranscriptItem::User { text, .. }) if text == "Separate branch"));
        key(&mut app, KeyCode::Char('k'));
        key(&mut app, KeyCode::Char('o'));
        assert_eq!(app.thread_id.as_deref(), Some("alpha"));
        app.input.set("draft on alpha");
        key(&mut app, KeyCode::Esc);
        assert!(app.thread_overview());
        assert_eq!(app.transcript.selected, Some(1));
        render(&mut app);
        key(&mut app, KeyCode::Char('k'));
        assert!(key(&mut app, KeyCode::Char(' ')).is_empty());
        assert!(!render(&mut app).contains("Alpha answer"));
        key(&mut app, KeyCode::Char('j'));
        assert_eq!(app.transcript.selected, app.transcript.thread_slot("beta"));
        key(&mut app, KeyCode::Char('k'));
        assert_eq!(app.transcript.selected, app.transcript.thread_slot("alpha"));
    }

    #[tokio::test]
    async fn insert_from_a_response_appends_to_the_full_thread_and_pins_its_usage_and_processes() {
        use agd_proto::{ConversationNodeRef as Node, TranscriptItem as Item};
        let now = clock();
        let press = |app: &mut App, key| app.on_key(KeyEvent::new(key, KeyModifiers::NONE), now);
        let render = |app: &mut App| view::render_plain(app, 96, 28, &Theme::new(false, true));
        let user = |id: &str, text: &str, parent| Item::User {
            node_id: Some(id.into()), reply_to: parent, text: text.into(), source: "user".into(),
            queue_mode: SubmitQueueMode::FollowUp, ts_ms: 10,
        };
        let response = |id: &str, text: &str| Item::Assistant {
            node: Some(Node::Response { prompt_id: id.into(), index: 0 }), text: text.into()
        };
        let target = Node::Response { prompt_id: "root".into(), index: 0 };
        let mut app = App::new(now);
        app.set_capabilities(vec![agd_proto::CAPABILITY_THREADS.into(), "transcript.v1".into()]);
        app.switch_thread(Some("alpha".into()));
        let mut snap = sample_snapshot();
        snap.status.pending_approvals.clear();
        snap.transcript = vec![
            user("root","Check release",None),
            response("root","Verify packaging"),
            user("child","Audit artifacts",Some(target.clone())),
            response("child",&"Nested progress row\n".repeat(32)),
            user("other","Sibling only", None),
            response("other","Unrelated answer"),
            Item::Tool { tool_call_id: "shell".into(), follows_response: true, name: "bash".into(),
                args_preview: Some(r#"{"command":"python verify_build.py"}"#.into()), status: agd_proto::ToolStatus::Running, summary: None },
        ];
        snap.status.tasks.push(agd_proto::TaskActivity {
            id: "signatures".into(), parent_id: None, title: "Verify signatures".into(),
            status: "in_progress".into(), result: None, origin_tool_call_id: "missing".into(),
        });
        snap.status.worker_activity = vec![agd_proto::WorkerActivity {
            id: "packager".into(), role: "coder".into(), task: "Inspect archive".into(), step: 2,
            running_command: Some("python check_tar.py".into()), ..Default::default()
        }];
        app.load_snapshot(&snap,now);
        assert!(app.node_focus.is_some());
        // Browse the entire conversation, then focus its first assistant response.
        app.mode = Mode::Normal;
        app.focus = crate::app::Focus::Transcript;
        app.node_focus = None;
        render(&mut app);
        for c in "ggj".chars() { press(&mut app, KeyCode::Char(c)); }
        press(&mut app, KeyCode::Insert);
        assert_eq!(app.node_focus_ref.as_ref(), Some(&Node::Prompt { id: "root".into() }));
        let frame = render(&mut app);
        let screen_lines: Vec<_> = frame.lines().collect();
        let header = screen_lines.iter().position(|l| l.contains("Check release")).unwrap();
        let meter = screen_lines.iter().position(|l| l.contains("Thread tokens")).unwrap();
        let script = screen_lines.iter().position(|l| l.contains("verify_build.py")).unwrap();
        let agent = screen_lines.iter().position(|l| l.contains("Inspect archive")).unwrap();
        assert!(screen_lines[agent].contains("check_tar.py"));
        let input = screen_lines.iter().rposition(|l| l.starts_with("├──")).unwrap();
        assert!(screen_lines[header].starts_with("╭─┤"), "{frame}");
        assert!(screen_lines[header+1..input].iter().all(|l| l.starts_with('│')), "{frame}");
        assert!(frame.contains("Thread · Check release"), "{frame}");
        let task = screen_lines.iter().position(|l| l.contains("In progress · Verify signatures")).unwrap();
        assert!(meter < script && script < agent && agent < task && task < header, "{frame}");
        assert_eq!(frame.matches("Thread tokens").count(), 1);
        assert!(frame.contains("Unrelated answer") && frame.contains("Sibling only"), "{frame}");
        app.input.set("Please verify signatures");
        let actions = press(&mut app, KeyCode::Enter);
        let [Action::User(action @ UserAction::FollowUp(_))] = &actions[..] else { panic!("{actions:?}"); };
        let mut transport = MockTransport::new();
        transport.push_response(IpcResponse::Ack { accepted: true, detail: None });
        let mut client = Client::new(transport);
        dispatch_action(Some(&mut client), &mut app, action.clone(),
            &mut None, &mut Local::none()).await;
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.follow && app.thread_id.as_deref() == Some("alpha"));
        assert!(matches!(client.transport().requests().last(), Some(IpcRequest::ThreadRequest { thread_id, request })
            if thread_id == "alpha" && matches!(request.as_ref(), IpcRequest::SubmitPrompt { reply_to: None, mode: SubmitQueueMode::FollowUp, .. })));
        press(&mut app, KeyCode::PageUp);
        let top = render(&mut app);
        assert!(top.lines().nth(header).unwrap().contains("Check release") && top.lines().nth(meter).unwrap().contains("Thread tokens"), "{top}");
        assert!(top.contains("Verify packaging") && top.contains("Audit artifacts"), "{top}");
        if let Some(Item::Tool { status, .. }) = snap.transcript.last_mut() { *status = agd_proto::ToolStatus::Ok; }
        snap.status.worker_activity.clear();
        snap.status.tasks.clear();
        snap.status.active_workers = 0;
        snap.status.continuum_idle = true;
        app.load_snapshot(&snap, now);
        let done = render(&mut app);
        assert!(!done.contains("verify_build.py") && !done.contains("Inspect archive") && done.contains("Thread tokens"), "{done}");
    }

    #[test]
    fn inline_reply_line_reaches_its_target_and_survives_resize_and_ascii() {
        use agd_proto::{TranscriptItem as Item, ConversationNodeRef as Node};
        let now = clock();
        let mut app = App::new(now);
        app.set_capabilities(vec![agd_proto::CAPABILITY_THREADS.into(), "transcript.v1".into()]);
        app.switch_thread(Some("build".into()));
        let mut snapshot = sample_snapshot();
        snapshot.status.pending_approvals.clear();
        snapshot.transcript = vec![
            Item::User { node_id: Some("root".into()), reply_to: None, text: "Build".into(),
                source: "user".into(), queue_mode: SubmitQueueMode::StartOrSteer, ts_ms: 0 },
            Item::Assistant { node: Some(Node::Response { prompt_id: "root".into(), index: 0 }),
                text: "Inspect archive".into() },
            Item::Assistant { node: None, text: "Stale progress".into() },
            Item::Assistant { node: None, text: "Recent observation".into() },
            Item::Assistant { node: None, text: "Newer observation".into() },
            Item::Assistant { node: Some(Node::Response { prompt_id: "root".into(), index: 1 }),
                text: "Latest model response".into() },
        ];
        app.load_snapshot(&snapshot, now);
        let key = |app: &mut App, code| app.on_key(KeyEvent::new(code, KeyModifiers::NONE), now);
        app.mode = Mode::Normal;
        app.focus = crate::app::Focus::Transcript;
        app.node_focus = None;
        view::render_plain(&mut app, 76, 22, &Theme::new(false, true));
        for c in "ggjo".chars() { key(&mut app, KeyCode::Char(c)); }
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(76, 40)).unwrap();
        let colors = |app: &mut App, term: &mut ratatui::Terminal<ratatui::backend::TestBackend>| {
            term.draw(|frame| view::draw(frame, app, &Theme::new(true, true))).unwrap();
            let buffer = term.backend().buffer();
            let fg = |text| {
                (0..40).find_map(|y| {
                    let line: String = (0..76).map(|x| buffer[(x, y)].symbol()).collect();
                    let at = line.find(text)?;
                    Some(buffer[(line[..at].chars().count() as u16, y)].fg)
                }).unwrap()
            };
            (fg("Inspect archive"), fg("Stale progress"), fg("Recent observation"), fg("Latest model response"), fg("┬─ Golem"))
        };
        use ratatui::style::Color;
        let (target, stale, recent, latest, connector) = colors(&mut app, &mut term);
        assert_ne!(target, Color::DarkGray);
        assert_eq!(stale, Color::DarkGray);
        assert_ne!(recent, Color::DarkGray);
        assert_ne!(latest, Color::DarkGray);
        assert_eq!(connector, Color::Gray);
        for (width, unicode) in [(76, true), (24, false), (12, true)] {
            let frame = view::render_plain(&mut app, width, 22, &Theme::new(false, unicode));
            let rows: Vec<_> = frame.lines().collect();
            let start = rows.iter().position(|l| l.starts_with(if unicode {"╭─"} else {"+-"})).unwrap();
            let end = rows.iter().position(|l| l.contains("> type")).unwrap() - 1;
            assert!(start < end && rows[start + 1..end].iter().all(|l| l.starts_with(if unicode {'│'} else {'|'})), "{frame}");
            if width == 76 {
                assert!(rows[start].contains("┬─ Golem"), "{frame}");
                assert!(frame.contains("Thread · Build"), "{frame}");
            }
            if !unicode { assert!(rows[end].starts_with("+-"), "{frame}"); }
        }
        app.mode = Mode::Normal;
        app.focus = crate::app::Focus::Transcript;
        key(&mut app, KeyCode::Insert);
        let (older, stale, recent, latest, connector) = colors(&mut app, &mut term);
        assert_eq!(older, Color::DarkGray);
        assert_eq!(stale, Color::DarkGray);
        assert_ne!(recent, Color::DarkGray);
        assert_ne!(latest, Color::DarkGray);
        assert_eq!(connector, Color::Gray);
    }

    #[test]
    fn header_tabs_reveal_older_questions_and_keep_the_overview_draft() {
        use agd_proto::{ConversationNodeRef as Node, TranscriptItem as Item};
        use crate::app::Focus;
        let now = clock();
        let mut app = App::new(now);
        app.set_capabilities(vec![agd_proto::CAPABILITY_THREADS.into(), "transcript.v1".into(), "questions.v1".into()]);
        app.update_threads(vec![agd_proto::ConversationThread {
            id: "audit".into(), title: "Check report".into(), latest_event_id: None, running: true,
            pending_question_count: 1, task_summary: None,
        }]);
        app.input.set("draft for another task");
        let press = |app: &mut App, key, mods| app.on_key(KeyEvent::new(key, mods), now);
        let render = |app: &mut App| view::render_plain(app, 86, 24, &Theme::new(false, true));
        let overview = render(&mut app);
        assert!(overview.lines().next().unwrap().contains("Alt+2 Questions 1"));
        press(&mut app, KeyCode::Char('2'), KeyModifiers::ALT);
        assert!(render(&mut app).contains("Check report"));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.thread_id.as_deref(), Some("audit"));
        let target = Node::Response { prompt_id: "root".into(), index: 0 };
        let mut snap = sample_snapshot();
        snap.status.pending_approvals.clear();
        snap.status.pending_questions = vec![agd_proto::PendingQuestion {
            id: "q-old".into(), question: "Which report should I compare?".into(),
            origin_tool_call_id: None, owner: Some(target.clone()),
        }];
        snap.transcript = vec![
            Item::User { node_id: Some("root".into()), reply_to: None, text: "Check the report".into(),
                source: "user".into(), queue_mode: SubmitQueueMode::StartOrSteer, ts_ms: 0 },
            Item::Assistant { node: Some(target), text: "Found two editions".into() },
            Item::Assistant { node: None, text: "Later independent work.\n\n".repeat(60) },
        ];
        app.load_snapshot(&snap, now);
        assert_eq!(app.mode, Mode::Command);
        assert_eq!(app.focus, Focus::Transcript);
        assert!(!app.follow);
        let question = render(&mut app);
        assert_eq!(question.matches("Which report should I compare?").count(), 1, "{question}");
        assert!(question.contains("Found two editions"), "{question}");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('1'), KeyModifiers::ALT);
        assert!(app.thread_overview());
        assert_eq!(app.input.text(), "draft for another task");
        press(&mut app, KeyCode::Char('3'), KeyModifiers::ALT);
        assert_eq!(app.picker.as_ref().map(|picker| picker.choices), Some(crate::commands::Choices::RunningThreads));
    }

    #[tokio::test]
    async fn thread_composers_preserve_drafts_and_target_selection_across_subscriptions() {
        let mut app = App::new(clock());
        app.set_capabilities(vec![
            agd_proto::CAPABILITY_THREADS.into(),
            "transcript.v1".into(),
        ]);
        let primary = agd_proto::ConversationThread {
            latest_event_id: None,
            id: "main".into(),
            title: "Initial conversation".into(),
            running: false,
            pending_question_count: 0,
            task_summary: None,
        };
        let audit = agd_proto::ConversationThread {
            latest_event_id: None,
            id: "audit".into(),
            title: "Check report".into(),
            running: true,
            pending_question_count: 1,
            task_summary: Some("Reviewing render output".into()),
        };
        app.update_threads(vec![primary, audit]);
        let render =
            |app: &mut App, width| view::render_plain(app, width, 24, &Theme::new(false, true));
        let press =
            |app: &mut App, key| app.on_key(KeyEvent::new(key, KeyModifiers::NONE), clock());
        let overview = render(&mut app, 70);
        assert!(
            overview.contains("Reviewing render output")
                && overview.contains("Pending questions · 1")
                && overview.contains("Tokens across threads")
                && overview.lines().any(|l| l.starts_with("╭ New thread ")),
            "{overview}"
        );
        app.input.set("draft for a separate task");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.thread_id.as_deref(), Some("audit"));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.focus, crate::app::Focus::Transcript);
        assert!(app.input.is_empty());
        for width in [22, 70] {
            let screen = render(&mut app, width);
            assert!(
                screen
                    .lines()
                    .any(|l| l.starts_with("├──")) && screen.contains("Thread"),
                "{screen}"
            );
        }
        app.input.set("draft reply");
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.input.text(), "draft for a separate task");
        render(&mut app, 70);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.input.text(), "draft reply");
        assert_eq!(app.mode, Mode::Normal);
        press(&mut app, KeyCode::Char('i'));
        assert_eq!(app.mode, Mode::Insert);

        let mut snapshot = sample_snapshot();
        snapshot.partial_text = Some("new thread content".into());
        snapshot.latest_event_id = Some(2);
        let mut mock = MockTransport::new();
        mock.push_frame(agd_proto::Frame::Evt {
            id: 345,
            body: ev_at(
                345,
                TurnEventKind::TextDelta {
                    text: "previous thread delta".into(),
                },
            ),
        });
        mock.push_response(IpcResponse::Subscribed {
            events: vec![],
            latest_event_id: Some(2),
            gap_detected: false,
            snapshot: Some(snapshot),
        });
        mock.push_response(IpcResponse::Ack {
            accepted: true,
            detail: None,
        });
        let mut client = Client::new(mock);
        let mut seen = None;
        subscribe_view(&mut client, &mut app, &mut seen)
            .await
            .unwrap();
        assert_eq!(seen, Some(2));
        let screen = render(&mut app, 70);
        assert!(
            screen.contains("Thread tokens")
                && screen.contains("new thread content")
                && !screen.contains("previous thread delta"),
            "{screen}"
        );
        assert_eq!(app.input.text(), "draft reply");
        dispatch_action(
            Some(&mut client),
            &mut app,
            UserAction::FollowUp("continue check".into()),
            &mut None,
            &mut Local::none(),
        )
        .await;
        assert!(matches!(client.transport().requests().as_slice(),
            [IpcRequest::SubscribeThread { thread_id, .. }, IpcRequest::ThreadRequest { thread_id: target, request }]
            if thread_id == "audit" && target == "audit" && matches!(request.as_ref(),
                IpcRequest::SubmitPrompt { mode: SubmitQueueMode::FollowUp, message, .. } if message == "continue check")));
        client.transport_mut().push_response(IpcResponse::Error {
            code: "no_samples".into(),
            message: "no samples".into(),
        });
        assert!(
            client
                .agatho_report(agd_proto::AgathoWindow::Day)
                .await
                .is_err()
        );
        assert!(
            matches!(client.transport().requests().last(), Some(IpcRequest::ThreadRequest { thread_id, request })
            if thread_id == "audit" && matches!(request.as_ref(), IpcRequest::AgathoReport { .. }))
        );
        assert!(client.next_event().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_query_in_the_overview_creates_an_independent_named_thread() {
        let mut app = App::new(clock());
        app.set_capabilities(vec![agd_proto::CAPABILITY_THREADS.into()]);
        let mut mock = MockTransport::new();
        mock.push_response(IpcResponse::Ack {
            accepted: true,
            detail: None,
        });
        let mut client = Client::new(mock);
        dispatch_action(
            Some(&mut client),
            &mut app,
            UserAction::NewThread("new task".into()),
            &mut None,
            &mut Local::none(),
        )
        .await;
        let id = app.thread_id.as_deref().unwrap();
        assert!(
            matches!(client.transport().requests().as_slice(), [IpcRequest::ThreadRequest { thread_id, request }]
            if thread_id == id && thread_id != "main" && matches!(request.as_ref(), IpcRequest::SubmitPrompt { message, .. } if message == "new task"))
        );
    }

    #[test]
    fn hydration_and_turn_events_without_transcript_v1_fall_back_to_lines() {
        let snap = sample_snapshot();
        let mut app = hydrate_app(&snap, None);
        assert!(app.legacy, "no structured transcript: plain lines");
        assert!(app.running);
        assert_eq!(app.ambient.taint, Some(TaintLevel::UntrustedExternal));
        assert_eq!(app.approvals.len(), 1);
        assert_eq!(app.approvals[0].operation, "run command");
        assert_eq!(app.ambient.queued_follow_ups, 1);
        assert_eq!(app.transcript.live.text, "partial reply");
        assert!(matches!(
            &app.transcript.entries[0].item,
            crate::transcript::Item::Note { kind: NoticeKind::Info, text } if text == "User: ping"
        ));

        app.on_turn_event(
            &ev_at(
                8,
                TurnEventKind::TextDelta {
                    text: " +more".into(),
                },
            ),
            clock(),
        );
        app.on_turn_event(
            &ev_at(
                9,
                TurnEventKind::TurnFinished {
                    outcome: TurnOutcome::Completed,
                },
            ),
            clock(),
        );
        assert!(app.transcript.live.text.is_empty());
        assert!(app.transcript.daemon_items().iter().any(|i| matches!(
            i,
            agd_proto::TranscriptItem::Assistant { text, .. } if text == "partial reply +more"
        )));
    }

    #[test]
    fn capability_gates_the_structured_transcript() {
        let mut snap = sample_snapshot();
        snap.transcript = vec![agd_proto::TranscriptItem::Assistant {
            node: None,
            text: "structured".into(),
        }];
        snap.committed_lines = vec!["old line".into()];
        let with = hydrate_app(&snap, Some(vec!["transcript.v1".into()]));
        assert!(!with.legacy);
        assert_eq!(with.transcript.daemon_items().len(), 1);
        let without = hydrate_app(&snap, Some(vec!["subscribe".into()]));
        assert!(without.legacy);
        assert!(without.transcript.daemon_items().is_empty());
        assert_eq!(
            without.transcript.entries.len(),
            1,
            "committed_lines as notices"
        );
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
        assert!(frame.contains("User: ping"), "frame: {frame}");
        assert!(frame.contains("partial reply"), "frame: {frame}");
        assert!(!frame.contains('\x1b'), "plain text, no escape sequences");
    }

    #[tokio::test]
    async fn render_once_shows_the_welcome_block_on_an_empty_transcript() {
        let mut snap = sample_snapshot();
        snap.committed_lines.clear();
        snap.provisional_buffer.clear();
        let mut t = MockTransport::new();
        t.push_response(IpcResponse::StreamSnapshot(snap));
        let mut c = Client::new(t);
        let conn = ConnInfo {
            target: "local socket /run/x.sock".into(),
            short: "local".into(),
            workspace: "~/proj".into(),
            version: "0.1.0".into(),
        };
        let frame = render_once_with(&mut c, Some(vec!["transcript.v1".into()]), conn, 80, 24)
            .await
            .unwrap();
        for needle in [
            "golem",
            "minds for hire",
            "local socket /run/x.sock",
            "sonnet",
            "~/proj",
            "Tips",
        ] {
            assert!(frame.contains(needle), "{needle}: {frame}");
        }
    }

    #[tokio::test]
    async fn render_once_shows_the_last_items_of_a_long_transcript() {
        let mut snap = sample_snapshot();
        snap.committed_lines.clear();
        snap.provisional_buffer.clear();
        snap.transcript = (0..200)
            .map(|i| agd_proto::TranscriptItem::Assistant {
                node: None,
                text: format!("answer number {i}"),
            })
            .collect();
        let mut t = MockTransport::new();
        t.push_response(IpcResponse::StreamSnapshot(snap));
        let mut c = Client::new(t);
        let frame = render_once_with(
            &mut c,
            Some(vec!["transcript.v1".into()]),
            ConnInfo::default(),
            80,
            24,
        )
        .await
        .unwrap();
        assert!(frame.contains("answer number 199"), "{frame}");
        assert!(!frame.contains("answer number 0\n") && !frame.contains("answer number 1\n"));
        assert!(!frame.contains("minds for hire"));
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
    use agd_proto::Frame;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    /// Transport with scripted incoming frames that never reports end-of-stream by itself:
    /// once the script is empty `recv` pends, like a quiet socket. `Close` ends the stream.
    #[allow(clippy::large_enum_variant)]
    enum Step {
        Frame(Frame),
        Close,
        /// Hold everything after this until the client has sent at least this many frames.
        Gate(usize),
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
            if let Some(Step::Gate(n)) = self.script.front() {
                if self.sent.lock().unwrap().len() < *n {
                    return std::future::pending().await;
                }
                self.script.pop_front();
            }
            match self.script.pop_front() {
                Some(Step::Frame(f)) => Ok(Some(f)),
                Some(Step::Close) => Ok(None),
                Some(Step::Gate(_)) | None => std::future::pending().await,
            }
        }
    }

    /// Draws on a test backend and keeps every frame as text.
    struct CaptureIo {
        terminal: Terminal<ratatui::backend::TestBackend>,
        theme: Theme,
        frames: Vec<String>,
        copied: Vec<String>,
        suspended: usize,
    }

    impl Default for CaptureIo {
        fn default() -> Self {
            Self {
                terminal: Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap(),
                theme: Theme::new(false, true),
                frames: Vec::new(),
                copied: Vec::new(),
                suspended: 0,
            }
        }
    }

    impl LoopIo for CaptureIo {
        fn draw(&mut self, app: &mut App) -> Result<()> {
            let theme = self.theme;
            let _ = self.terminal.draw(|f| view::draw(f, app, &theme));
            self.frames
                .push(view::buffer_lines(self.terminal.backend().buffer()).join("\n"));
            Ok(())
        }

        fn resize(&mut self, width: u16, height: u16) {
            self.terminal.backend_mut().resize(width, height);
            let _ = self.terminal.resize(Rect::new(0, 0, width, height));
        }

        fn copy(&mut self, text: &str) -> Result<()> {
            self.copied.push(text.to_string());
            Ok(())
        }

        fn suspend(&mut self) -> Result<()> {
            // The real one raises SIGTSTP; a test process must not stop.
            self.suspended += 1;
            Ok(())
        }
    }

    fn evt(id: u64, kind: TurnEventKind) -> Step {
        Step::Frame(Frame::Evt {
            id,
            body: SequencedTurnEvent {
                event_id: id,
                timestamp_ms: id * 10,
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

    fn key_event(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    /// Send `text` as key presses, then Enter.
    fn type_line(tx: &mpsc::UnboundedSender<Event>, text: &str) {
        // The interface starts in NORMAL mode: `i` goes to the prompt.
        tx.send(key_event(KeyCode::Char('i'))).unwrap();
        for c in text.chars() {
            tx.send(key_event(KeyCode::Char(c))).unwrap();
        }
        tx.send(key_event(KeyCode::Enter)).unwrap();
    }

    fn app_with_caps() -> App {
        let mut app = App::new(clock());
        app.set_capabilities(vec!["subscribe".into(), "transcript.v1".into()]);
        app
    }

    #[tokio::test(start_paused = true)]
    async fn idle_loop_sends_no_frames_and_draws_nothing_for_five_seconds() {
        let (client, sent) = subscribed_client(vec![subscribed(1, None)]).await;
        assert_eq!(sent.lock().unwrap().len(), 1, "only the subscribe so far");
        let (_key_tx, mut key_rx) = mpsc::unbounded_channel::<Event>();
        let mut app = app_with_caps();
        let mut last_seen = None;
        let mut io = CaptureIo::default();
        let ran = tokio::time::timeout(
            Duration::from_secs(5),
            session_loop(
                client,
                || async { Err::<Client<ScriptTransport>, _>(ClientError::ConnectionClosed) },
                &mut app,
                &mut last_seen,
                &mut key_rx,
                &mut io,
                &mut Local::none(),
            ),
        )
        .await;
        assert!(ran.is_err(), "the loop must still be running (idle)");
        assert_eq!(
            sent.lock().unwrap().len(),
            1,
            "an idle loop must send nothing"
        );
        assert!(io.frames.is_empty(), "an idle loop must not redraw");
        assert!(
            next_wake(&app, false, clock()).is_none(),
            "no timer is armed when idle"
        );
    }

    #[test]
    fn the_timer_exists_only_while_something_animates_or_expires() {
        let now = clock();
        let mut app = App::new(now);
        assert_eq!(next_wake(&app, false, now), None);
        // A running turn animates the spinner.
        app.set_running(true, now);
        assert_eq!(next_wake(&app, false, now), Some(now + SPINNER_TICK));
        app.set_running(false, now);
        assert_eq!(next_wake(&app, false, now), None);
        // A transient message expires.
        app.flash("hello");
        assert_eq!(
            next_wake(&app, false, now),
            Some(now + crate::app::MESSAGE_TTL)
        );
        assert!(app.tick(now + crate::app::MESSAGE_TTL));
        assert_eq!(next_wake(&app, false, now + crate::app::MESSAGE_TTL), None);
    }

    #[tokio::test(start_paused = true)]
    async fn spinner_ticks_only_while_a_turn_runs() {
        let (client, _sent) = subscribed_client(vec![
            subscribed(1, None),
            evt(2, TurnEventKind::TurnStarted { exchange_seq: 1 }),
        ])
        .await;
        let (_key_tx, mut key_rx) = mpsc::unbounded_channel::<Event>();
        let mut app = app_with_caps();
        let mut last_seen = None;
        let mut io = CaptureIo::default();
        let _ = tokio::time::timeout(
            Duration::from_secs(1),
            session_loop(
                client,
                || async { Err::<Client<ScriptTransport>, _>(ClientError::ConnectionClosed) },
                &mut app,
                &mut last_seen,
                &mut key_rx,
                &mut io,
                &mut Local::none(),
            ),
        )
        .await;
        assert!(
            io.frames.len() >= 8,
            "about ten spinner frames in a second: {}",
            io.frames.len()
        );
        assert!(io.frames.last().unwrap().contains("Awaiting update"));
    }

    #[tokio::test(start_paused = true)]
    async fn unknown_slash_command_is_a_local_error_and_sends_no_frame() {
        let (client, sent) = subscribed_client(vec![subscribed(1, None)]).await;
        let (key_tx, mut key_rx) = mpsc::unbounded_channel::<Event>();
        type_line(&key_tx, "/nope");
        let mut app = app_with_caps();
        let mut last_seen = None;
        let mut io = CaptureIo::default();
        let ran = tokio::time::timeout(
            Duration::from_secs(2),
            session_loop(
                client,
                || async { Err::<Client<ScriptTransport>, _>(ClientError::ConnectionClosed) },
                &mut app,
                &mut last_seen,
                &mut key_rx,
                &mut io,
                &mut Local::none(),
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
    async fn ctrl_l_clears_the_view_and_sends_no_frame() {
        let (client, sent) = subscribed_client(vec![subscribed(1, None)]).await;
        let (key_tx, mut key_rx) = mpsc::unbounded_channel::<Event>();
        key_tx
            .send(Event::Key(KeyEvent::new(
                KeyCode::Char('l'),
                KeyModifiers::CONTROL,
            )))
            .unwrap();
        let mut app = app_with_caps();
        app.transcript
            .push_local(vec!["old output one".into(), "old output two".into()]);
        let mut last_seen = None;
        let mut io = CaptureIo::default();
        let ran = tokio::time::timeout(
            Duration::from_secs(2),
            session_loop(
                client,
                || async { Err::<Client<ScriptTransport>, _>(ClientError::ConnectionClosed) },
                &mut app,
                &mut last_seen,
                &mut key_rx,
                &mut io,
                &mut Local::none(),
            ),
        )
        .await;
        assert!(ran.is_err());
        assert_eq!(sent.lock().unwrap().len(), 1, "only the subscribe");
        assert_eq!(app.transcript.entries.len(), 1, "nothing deleted");
        assert!(app.transcript.clear.is_some());
        let last = io.frames.last().expect("a frame was drawn");
        assert!(!last.contains("old output"), "the view is cleared:\n{last}");
    }

    #[tokio::test(start_paused = true)]
    async fn ctrl_z_suspends_through_the_loop_and_redraws_on_resume_and_quiet_q_timer() {
        let (client, sent) = subscribed_client(vec![subscribed(1, None)]).await;
        let (key_tx, mut key_rx) = mpsc::unbounded_channel::<Event>();
        let ctrl_z = Event::Key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL));
        key_tx.send(ctrl_z).unwrap();
        // A lone `q` arms the only new timer; after its second it is gone again.
        let q = || Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        let tx2 = key_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            tx2.send(q()).unwrap();
            std::future::pending::<()>().await;
        });
        let mut app = app_with_caps();
        let mut last_seen = None;
        let mut io = CaptureIo::default();
        let ran = tokio::time::timeout(
            Duration::from_secs(5),
            session_loop(
                client,
                || async { Err::<Client<ScriptTransport>, _>(ClientError::ConnectionClosed) },
                &mut app,
                &mut last_seen,
                &mut key_rx,
                &mut io,
                &mut Local::none(),
            ),
        )
        .await;
        assert!(ran.is_err());
        assert_eq!(
            io.suspended, 1,
            "Ctrl-z asked the terminal layer to suspend once"
        );
        assert!(
            !io.frames.is_empty(),
            "the screen was redrawn after the resume"
        );
        assert_eq!(
            sent.lock().unwrap().len(),
            1,
            "nothing was sent to the daemon"
        );
        assert_eq!(app.pending_keys(), "", "the first q timed out");
        assert!(app.next_deadline().is_none(), "idle again: no timer");
    }

    #[tokio::test(start_paused = true)]
    async fn a_typed_prompt_is_sent_and_shown_once_reconciled_with_the_user_message_event() {
        // The scripted daemon echoes the prompt as a UserMessage event after the submit ack.
        let (client, sent) = subscribed_client(vec![
            subscribed(1, None),
            Step::Gate(2),
            res(
                2,
                IpcResponse::Ack {
                    accepted: true,
                    detail: None,
                },
            ),
            evt(
                2,
                TurnEventKind::UserMessage {
                    node_id: None,
                    reply_to: None,
                    text: "fix the test".into(),
                    source: "user".into(),
                    queue_mode: SubmitQueueMode::StartOrSteer,
                },
            ),
            evt(3, TurnEventKind::TurnStarted { exchange_seq: 1 }),
        ])
        .await;
        let (key_tx, mut key_rx) = mpsc::unbounded_channel::<Event>();
        type_line(&key_tx, "fix the test");
        let mut app = app_with_caps();
        let mut last_seen = None;
        let mut io = CaptureIo::default();
        let _ = tokio::time::timeout(
            Duration::from_secs(1),
            session_loop(
                client,
                || async { Err::<Client<ScriptTransport>, _>(ClientError::ConnectionClosed) },
                &mut app,
                &mut last_seen,
                &mut key_rx,
                &mut io,
                &mut Local::none(),
            ),
        )
        .await;
        assert_eq!(sent.lock().unwrap().len(), 2, "subscribe + prompt");
        assert!(app.pending.is_empty(), "reconciled by the event");
        let last = io.frames.last().unwrap();
        assert_eq!(
            last.matches("fix the test").count(),
            1,
            "shown exactly once:\n{last}"
        );
        // Every frame shows it at most once: no duplicate while the two views overlap.
        assert!(
            io.frames
                .iter()
                .all(|f| f.matches("> fix the test").count() <= 1)
        );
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
        let (_key_tx, mut key_rx) = mpsc::unbounded_channel::<Event>();
        let mut app = app_with_caps();
        let mut last_seen = Some(4);
        let mut io = CaptureIo::default();
        let ran = tokio::time::timeout(
            Duration::from_secs(2),
            session_loop(
                client,
                || async { Err::<Client<ScriptTransport>, _>(ClientError::ConnectionClosed) },
                &mut app,
                &mut last_seen,
                &mut key_rx,
                &mut io,
                &mut Local::none(),
            ),
        )
        .await;
        assert!(ran.is_err());
        assert_eq!(last_seen, Some(7));
        let screen = io.frames.concat();
        assert!(screen.contains("hello pushed world"), "{screen}");
        assert!(!screen.contains("stale"));
        assert_eq!(app.ambient.model.as_deref(), Some("sonnet"));
        assert_eq!(app.approvals.len(), 1);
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
        let (_key_tx, mut key_rx) = mpsc::unbounded_channel::<Event>();
        let mut app = app_with_caps();
        let mut last_seen = None;
        let mut io = CaptureIo::default();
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
                &mut app,
                &mut last_seen,
                &mut key_rx,
                &mut io,
                &mut Local::none(),
            ),
        )
        .await;
        assert!(ran.is_err(), "loop keeps running (user can still quit)");
        assert_eq!(
            *attempts.lock().unwrap(),
            1,
            "no retry after a fatal failure"
        );
        assert!(!app.reconnecting);
        assert_eq!(app.notice.as_deref(), Some("no hosted mind yet"));
        let screen = io.frames.join("");
        assert!(
            screen.contains("no hosted mind yet") && screen.contains("offline"),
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

        let (_key_tx, mut key_rx) = mpsc::unbounded_channel::<Event>();
        let mut app = app_with_caps();
        let mut last_seen = None;
        let mut io = CaptureIo::default();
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
                &mut app,
                &mut last_seen,
                &mut key_rx,
                &mut io,
                &mut Local::none(),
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
        assert!(!app.reconnecting);
        let screen = io.frames.concat();
        assert!(
            screen.contains("reconnecting"),
            "the status line must show reconnecting"
        );
        assert!(
            screen.contains("connection lost"),
            "a notice in the transcript"
        );
        assert!(
            screen.contains("before drop"),
            "screen is kept while reconnecting"
        );
        assert!(screen.contains("and after"));
        assert!(screen.contains("connection restored"));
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
        let (_key_tx, mut key_rx) = mpsc::unbounded_channel::<Event>();
        let mut app = App::new(clock());
        let mut last_seen = None;
        let mut io = CaptureIo::default();
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            session_loop(
                client,
                || async { Err::<Client<ScriptTransport>, _>(ClientError::ConnectionClosed) },
                &mut app,
                &mut last_seen,
                &mut key_rx,
                &mut io,
                &mut Local::none(),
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
        let mut app = App::new(clock());
        let now = clock();
        app.on_turn_event(
            &ev_at(
                1,
                TurnEventKind::ToolCallStarted {
                    follows_response: false,
                    tool_call_id: "t1".into(),
                    tool_name: "bash".into(),
                    args_preview: Some("{\"command\":\"ls\"}".into()),
                },
            ),
            now,
        );
        app.on_turn_event(
            &ev_at(
                2,
                TurnEventKind::ToolCallFinished {
                    tool_call_id: "t1".into(),
                    is_error: true,
                    summary: Some("exit 2".into()),
                },
            ),
            now,
        );
        app.on_turn_event(
            &ev_at(
                3,
                TurnEventKind::ModelChanged {
                    model: "smart".into(),
                },
            ),
            now,
        );
        app.on_turn_event(
            &ev_at(
                4,
                TurnEventKind::RebasePerformed {
                    trigger: "free_model_switch".into(),
                },
            ),
            now,
        );
        let items = app.transcript.daemon_items();
        assert!(
            matches!(&items[0], agd_proto::TranscriptItem::Tool { name, status: agd_proto::ToolStatus::Error, summary, .. }
            if name == "bash" && summary.as_deref() == Some("exit 2"))
        );
        assert!(
            matches!(&items[2], agd_proto::TranscriptItem::Notice { kind: NoticeKind::Rebase, text }
            if text == "context rebased (free_model_switch)")
        );
        assert_eq!(app.ambient.model.as_deref(), Some("smart"));
        let screen = view::render_plain(&mut app, 100, 30, &Theme::new(false, true));
        assert!(!screen.contains("bash(ls)"), "{screen}");
        assert!(!screen.contains("exit 2"), "{screen}");
        assert!(!screen.contains("context rebased (free_model_switch)"));
        app.mode = crate::app::Mode::Visual;
        let screen = view::render_plain(&mut app, 100, 30, &Theme::new(false, true));
        assert!(screen.contains("bash(ls)"), "{screen}");
        assert!(screen.contains("exit 2"));
        assert!(screen.contains("context rebased (free_model_switch)"));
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
        let perms = test_perms(tmp.path(), &ws);
        let mut link = EffectLink::start(&perms);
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
        let mut app = App::new(clock());
        app.push_approval(Approval::from_guard(id.clone(), &q));
        app.on_key(
            KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE),
            clock(),
        );
        app.input.set("/approve guard-7");
        let actions = app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), clock());
        let [Action::User(action)] = &actions[..] else {
            panic!("{actions:?}")
        };
        let mut effects = Local {
            sent_index: None,
            sent_folders: None,
            link: Some(link),
            perms: Some(perms),
        };
        let mut model = None;
        // No daemon connection at all: a guard answer must not need one.
        let quit = dispatch_action::<agd_client::MockTransport>(
            None,
            &mut app,
            action.clone(),
            &mut model,
            &mut effects,
        )
        .await;
        assert!(!quit);
        assert!(app.approvals.is_empty());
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
        let perms = test_perms(tmp.path(), &ws);
        let mut link = EffectLink::start(&perms);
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
        let mut app = App::new(clock());
        let mut effects = Local {
            sent_index: None,
            sent_folders: None,
            link: Some(link),
            perms: Some(perms),
        };
        let mut model = None;
        let action = UserAction::DenyNow {
            id,
            note: "no".into(),
        };
        dispatch_action::<agd_client::MockTransport>(
            None,
            &mut app,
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
        let perms = test_perms(tmp.path(), &ws);
        let link = EffectLink::start(&perms);
        let git = ws.join(".git/config").to_string_lossy().into_owned();

        // The daemon's status shows an approval; the user approves it.
        let mut app = App::new(clock());
        let status = DaemonStatusSnapshot {
            continuum_idle: false,
            active_model: "m".into(),
            effective_taint: agd_proto::TaintLevel::TrustedUser,
            kv_cache_hit_pct: 0.0,
            total_billed_usd: 0.0,
            total_usage: Default::default(),
            llm_calls: 0,
            active_workers: 0,
            worker_activity: Vec::new(),
            recent_workers: Vec::new(),
            tasks: Vec::new(),
            pending_questions: Vec::new(),
            pending_approvals: vec![PendingApproval {
                id: "apr-000009".into(),
                category: agd_proto::ActionCategory::WorktreeEdit,
                target: git.clone(),
                reason: "confirm".into(),
                taint: agd_proto::TaintLevel::TrustedUser,
                requested_ms: 0,
                operation: None,
                why: None,
                offered: Vec::new(),
            }],
            queued_steers: 0,
            queued_follow_ups: 0,
            shards: vec![],
            intentions_count: 0,
            sleep_triggers: 0,
        };
        app.apply_status(&status, clock());
        assert!(app.approval_meta.contains_key("apr-000009"));
        app.on_key(
            KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE),
            clock(),
        );
        app.input.set("/approve apr-000009");
        let actions = app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), clock());
        let [Action::User(action)] = &actions[..] else {
            panic!("{actions:?}")
        };

        // A scripted daemon that accepts the resolution.
        let mut client = scripted_client_acking_resolve().await;
        let mut effects = Local {
            sent_index: None,
            sent_folders: None,
            link: Some(link),
            perms: Some(perms),
        };
        let mut model = None;
        dispatch_action(
            Some(&mut client),
            &mut app,
            action.clone(),
            &mut model,
            &mut effects,
        )
        .await;
        let link = effects.link.take().unwrap();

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
        let mut app = App::new(clock());
        app.push_approval(Approval {
            id: "guard-1".into(),
            operation: "run command".into(),
            subject: "make".into(),
            why: "no sandbox".into(),
            taint: TaintLevel::TrustedUser,
            answers: Vec::new(),
            guard: true,
        });
        let snap = sample_snapshot();
        app.apply_status(&snap.status, clock());
        assert!(app.approvals.iter().any(|i| i.id == "guard-1"));
        assert_eq!(
            app.approvals.len(),
            2,
            "the daemon's approval and the guard's"
        );
    }

    const PROVIDER_TEST_KEY: &str = "zq81-plainkey-not-a-known-prefix-77aa";

    async fn run_provider_action(
        action: UserAction,
        responses: Vec<IpcResponse>,
    ) -> (App, Vec<agd_proto::Request>) {
        let mut mock = MockTransport::new();
        for r in responses {
            mock.push_response(r);
        }
        let mut client = Client::new(mock);
        let mut app = App::new(clock());
        let mut model = None;
        let mut effects = Local::none();
        dispatch_action(
            Some(&mut client),
            &mut app,
            action,
            &mut model,
            &mut effects,
        )
        .await;
        let sent = client.transport().requests().into_iter().cloned().collect();
        (app, sent)
    }

    fn engine_approval() -> agd_proto::PendingApproval {
        use agd_proto::{ApprovalAnswer as W, OfferedAnswer};
        let o = |answer, rule: Option<&str>| OfferedAnswer {
            answer,
            rule: rule.map(str::to_string),
        };
        agd_proto::PendingApproval {
            operation: Some("run command".into()),
            why: Some("destructive action: recursive or forced removal".into()),
            offered: vec![
                o(W::Once, None),
                o(
                    W::Here,
                    Some("allow exec \"rm -rf build\" sandbox=confined \u{b7} in ~/proj"),
                ),
                o(
                    W::Everywhere,
                    Some("allow exec \"rm -rf build\" sandbox=confined \u{b7} everywhere"),
                ),
                o(W::No, None),
                o(
                    W::Never,
                    Some("deny exec \"rm -rf build\" \u{b7} everywhere"),
                ),
            ],
            ..agd_proto::PendingApproval::new(
                "apr-000077",
                agd_proto::ActionCategory::HostShell,
                "rm -rf build",
                "destructive action: recursive or forced removal",
                agd_proto::TaintLevel::TrustedUser,
                1,
            )
        }
    }

    #[test]
    fn a_daemon_question_with_offered_answers_uses_the_guard_box_and_keys() {
        let p = engine_approval();
        let a = Approval::from_daemon(&p);
        assert!(!a.guard, "it is still answered through the daemon");
        assert_eq!(a.operation, "run command");
        assert_eq!(a.why, "destructive action: recursive or forced removal");
        let keys: Vec<char> = a.answers.iter().map(|c| c.answer.key()).collect();
        assert_eq!(keys, ['y', 'a', 'A', 'n', 'N']);
        assert_eq!(
            a.choice(crate::app::GuardAnswer::Here)
                .and_then(|c| c.rule.clone())
                .as_deref(),
            Some("allow exec \"rm -rf build\" sandbox=confined \u{b7} in ~/proj")
        );
        for k in [
            crate::app::GuardAnswer::Once,
            crate::app::GuardAnswer::Here,
            crate::app::GuardAnswer::Everywhere,
            crate::app::GuardAnswer::No,
            crate::app::GuardAnswer::Never,
        ] {
            assert!(a.offers(k));
        }
        // A plain daemon approval still has y and n only.
        let plain = agd_proto::PendingApproval::new(
            "apr-1",
            agd_proto::ActionCategory::HostShell,
            "ls",
            "x",
            agd_proto::TaintLevel::TrustedUser,
            0,
        );
        let a = Approval::from_daemon(&plain);
        assert!(a.offers(crate::app::GuardAnswer::Once) && a.offers(crate::app::GuardAnswer::No));
        assert!(
            !a.offers(crate::app::GuardAnswer::Here) && !a.offers(crate::app::GuardAnswer::Never)
        );
    }

    async fn answer_with(
        p: &agd_proto::PendingApproval,
        action: fn(String) -> UserAction,
    ) -> Vec<agd_proto::Request> {
        let mut mock = MockTransport::new();
        mock.push_response(IpcResponse::Ack {
            accepted: true,
            detail: None,
        });
        let mut client = Client::new(mock);
        let mut app = App::new(clock());
        app.approval_meta.insert(p.id.clone(), p.clone());
        app.push_approval(Approval::from_daemon(p));
        let mut model = None;
        let mut effects = Local::none();
        dispatch_action(
            Some(&mut client),
            &mut app,
            action(p.id.clone()),
            &mut model,
            &mut effects,
        )
        .await;
        client.transport().requests().into_iter().cloned().collect()
    }

    #[tokio::test]
    async fn the_chosen_answer_goes_to_the_daemon_for_an_engine_question_only() {
        use agd_proto::{ApprovalAnswer as W, Request};
        let p = engine_approval();
        let sent = answer_with(&p, |id| UserAction::ApproveAlways { id }).await;
        assert_eq!(
            sent,
            [Request::ResolveApproval {
                id: p.id.clone(),
                approve: true,
                note: None,
                answer: Some(W::Here)
            }]
        );
        let sent = answer_with(&p, |id| UserAction::ApproveEverywhere { id }).await;
        assert!(matches!(
            &sent[0],
            Request::ResolveApproval {
                answer: Some(W::Everywhere),
                approve: true,
                ..
            }
        ));
        let sent = answer_with(&p, |id| UserAction::ApproveNow { id }).await;
        assert!(matches!(
            &sent[0],
            Request::ResolveApproval {
                answer: Some(W::Once),
                approve: true,
                ..
            }
        ));
        let sent = answer_with(&p, |id| UserAction::DenyNever { id }).await;
        assert!(matches!(
            &sent[0],
            Request::ResolveApproval {
                answer: Some(W::Never),
                approve: false,
                ..
            }
        ));
        let sent = answer_with(&p, |id| UserAction::DenyNow {
            id,
            note: "no".into(),
        })
        .await;
        assert!(matches!(
            &sent[0],
            Request::ResolveApproval {
                answer: Some(W::No),
                approve: false,
                ..
            }
        ));

        // The policy layer's own approvals (nothing offered) are answered the old way.
        let plain = agd_proto::PendingApproval::new(
            "apr-2",
            agd_proto::ActionCategory::HostShell,
            "ls",
            "x",
            agd_proto::TaintLevel::TrustedUser,
            0,
        );
        let sent = answer_with(&plain, |id| UserAction::ApproveNow { id }).await;
        assert!(matches!(
            &sent[0],
            Request::ResolveApproval {
                answer: None,
                approve: true,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn the_secret_index_goes_to_a_client_effector_daemon_when_it_changes_and_never_a_value() {
        use agd_proto::Request;
        let tmp = tempfile::tempdir().unwrap();
        let (mut local, _ws) = local_with_perms(tmp.path());
        local.link = Some(EffectLink::start(local.perms.as_ref().unwrap()));
        let value = "ghp_Ab3dEf9hIjKlMnOpQrStUvWxYz0123456789";
        local
            .perms
            .as_ref()
            .unwrap()
            .secret_add("GITHUB_TOKEN", value, "GitHub token for gh", None)
            .unwrap();
        let mut mock = MockTransport::new();
        for _ in 0..3 {
            mock.push_response(IpcResponse::Ack {
                accepted: true,
                detail: None,
            });
        }
        let mut client = Client::new(mock);
        // After attaching: the index is sent once; unchanged it is not sent again.
        sync_secret_index(Some(&mut client), &mut local).await;
        sync_secret_index(Some(&mut client), &mut local).await;
        // A change (golem's /secret add) sends the new list.
        local
            .perms
            .as_ref()
            .unwrap()
            .secret_add("NPM_TOKEN", "npm_0123456789abcdefghijklmnop", "npm", None)
            .unwrap();
        sync_secret_index(Some(&mut client), &mut local).await;
        let sent: Vec<Request> = client.transport().requests().into_iter().cloned().collect();
        assert_eq!(sent.len(), 3, "{sent:?}");
        let Request::SecretIndex { secrets } = &sent[0] else {
            panic!("{sent:?}")
        };
        assert_eq!(secrets.len(), 1);
        assert_eq!(secrets[0].name, "GITHUB_TOKEN");
        assert_eq!(secrets[0].description, "GitHub token for gh");
        // The opened folders are told once as well (none yet).
        assert_eq!(sent[1], Request::OpenedFolders { folders: vec![] });
        let Request::SecretIndex { secrets } = &sent[2] else {
            panic!("{sent:?}")
        };
        assert_eq!(secrets.len(), 2);
        // Never a value, in any form.
        let wire = format!("{sent:?}");
        assert!(
            !wire.contains(value) && !wire.contains("npm_0123"),
            "{wire}"
        );
        // Without a client effector nothing is sent.
        let (mut plain, _) = local_with_perms(tmp.path());
        let mut client = Client::new(MockTransport::new());
        sync_secret_index(Some(&mut client), &mut plain).await;
        assert!(client.transport().requests().is_empty());
    }

    #[tokio::test]
    async fn setting_a_key_shows_one_result_line_and_never_the_key() {
        let key = agd_proto::Secret::new(PROVIDER_TEST_KEY);
        let (app, sent) = run_provider_action(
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
            app.message_text(),
            Some("synthetic: key accepted, using synthetic:syn:small:text")
        );
        assert!(!app.msg.as_ref().unwrap().error);
        assert!(
            matches!(&sent[0], agd_proto::Request::ProviderSetCredential { provider, secret }
            if provider == "synthetic" && *secret == key)
        );

        // A refusal is shown as one line; a daemon that wrongly echoes the key is scrubbed.
        let (app, _) = run_provider_action(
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
        let text = app.message_text().unwrap();
        assert!(text.starts_with("synthetic: synthetic rejected the key <redacted>"));
        assert!(!text.contains(PROVIDER_TEST_KEY));
        assert!(app.msg.as_ref().unwrap().error);
        assert!(app.local_lines().is_empty());
    }

    #[tokio::test]
    async fn provider_list_and_remove_print_state_and_source() {
        let (app, _) = run_provider_action(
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
            app.local_lines(),
            vec![
                "[provider] synthetic: key from vault (default model synthetic:syn:small:text)",
                "[provider] openai: no key (/provider add openai)",
            ]
        );
        let (app, sent) = run_provider_action(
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
            app.message_text(),
            Some("synthetic: vault entry removed; no key remains")
        );
        assert!(
            matches!(&sent[0], agd_proto::Request::ProviderClear { provider } if provider == "synthetic")
        );
    }

    #[test]
    fn events_at_or_before_the_snapshots_latest_event_id_are_ignored() {
        let mut snap = sample_snapshot();
        snap.committed_lines.clear();
        snap.provisional_buffer.clear();
        snap.latest_event_id = Some(10);
        snap.transcript = vec![agd_proto::TranscriptItem::Assistant {
            node: None,
            text: "already there".into(),
        }];
        let mut app = App::new(clock());
        app.set_capabilities(vec!["transcript.v1".into()]);
        let mut last_seen = None;
        apply_subscription(
            &mut app,
            &mut last_seen,
            Subscription {
                // A snapshot already reflects these; they must not be applied twice.
                events: vec![ev_at(9, TurnEventKind::TextDelta { text: "dup".into() })],
                latest_event_id: Some(10),
                gap_detected: false,
                snapshot: Some(snap),
            },
        );
        assert_eq!(last_seen, Some(10));
        assert!(app.transcript.live.text.is_empty());
        for (id, delta) in [(9, "old"), (10, "edge"), (11, "new")] {
            apply_sequenced_event(
                &mut app,
                &mut last_seen,
                SequencedTurnEvent {
                    event_id: id,
                    timestamp_ms: id,
                    kind: TurnEventKind::TextDelta { text: delta.into() },
                },
            );
        }
        assert_eq!(app.transcript.live.text, "new");
        assert_eq!(last_seen, Some(11));
        assert_eq!(app.transcript.daemon_items().len(), 1);
    }

    #[test]
    fn effector_notice_stays_in_the_transcript() {
        let mut app = App::new(clock());
        app.note(
            NoticeKind::Info,
            "[effector] tools run on this machine in /w",
        );
        let screen = view::render_plain(&mut app, 100, 30, &Theme::new(false, true));
        assert!(
            screen.contains("tools run on this machine in /w"),
            "{screen}"
        );
        assert!(
            !screen.contains("minds for hire"),
            "a notice replaces the welcome block"
        );
    }

    // ---- pickers and models on the server ----

    fn model_list() -> IpcResponse {
        let info =
            |spec: &str, provider: &str, aliases: &[&str], available: bool| agd_proto::ModelInfo {
                spec: spec.into(),
                provider: provider.into(),
                aliases: aliases.iter().map(|a| (*a).to_string()).collect(),
                available,
                is_default: false,
                note: None,
                context_length: None,
                input_per_mtok_usd: None,
                output_per_mtok_usd: None,
            };
        IpcResponse::ModelList {
            active: "synthetic:syn:small:text".into(),
            models: vec![
                info("synthetic:syn:small:text", "synthetic", &["flash"], true),
                info("synthetic:hf:zai-org/GLM-5.3", "synthetic", &["glm"], true),
                info("openai:gpt-4o", "openai", &[], false),
            ],
        }
    }

    fn models_app() -> App {
        let mut app = App::new(clock());
        app.set_capabilities(vec![
            "subscribe".into(),
            "transcript.v1".into(),
            "models".into(),
        ]);
        app
    }

    #[tokio::test(start_paused = true)]
    async fn model_picker_round_trip_list_choose_set_and_the_status_line_follows_model_changed() {
        let (client, sent) = subscribed_client(vec![
            subscribed(1, None),
            Step::Gate(2),
            res(2, model_list()),
            Step::Gate(3),
            res(
                3,
                IpcResponse::Ack {
                    accepted: true,
                    detail: Some("model set to synthetic:hf:zai-org/GLM-5.3".into()),
                },
            ),
            evt(
                4,
                TurnEventKind::ModelChanged {
                    model: "synthetic:hf:zai-org/GLM-5.3".into(),
                },
            ),
        ])
        .await;
        let (key_tx, mut key_rx) = mpsc::unbounded_channel::<Event>();
        // `/model` + Enter now; the choice only after the list had time to arrive.
        for c in "i/model".chars() {
            key_tx.send(key_event(KeyCode::Char(c))).unwrap();
        }
        key_tx.send(key_event(KeyCode::Enter)).unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            key_tx.send(key_event(KeyCode::Down)).unwrap();
            key_tx.send(key_event(KeyCode::Enter)).unwrap();
            // Keep the sender alive: the loop must not see the terminal close.
            std::future::pending::<()>().await;
        });
        let mut app = models_app();
        app.ambient.model = Some("synthetic:syn:small:text".into());
        let mut last_seen = None;
        let mut io = CaptureIo::default();
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            session_loop(
                client,
                || async { Err::<Client<ScriptTransport>, _>(ClientError::ConnectionClosed) },
                &mut app,
                &mut last_seen,
                &mut key_rx,
                &mut io,
                &mut Local::none(),
            ),
        )
        .await;
        let requests: Vec<agd_proto::Request> = sent
            .lock()
            .unwrap()
            .iter()
            .filter_map(|f| match f {
                Frame::Req { body, .. } => Some(body.clone()),
                _ => None,
            })
            .collect();
        assert!(matches!(requests[0], agd_proto::Request::Subscribe { .. }));
        assert_eq!(requests[1], agd_proto::Request::ListModels);
        assert_eq!(
            requests[2],
            agd_proto::Request::SetModel {
                model: "synthetic:hf:zai-org/GLM-5.3".into()
            }
        );
        assert_eq!(requests.len(), 3, "no prompt, no other request");
        let frames = io.frames.concat();
        assert!(
            frames.contains("loading"),
            "the picker showed a loading row"
        );
        assert!(
            frames.contains("no key"),
            "the unconfigured provider is dim with its reason"
        );
        assert!(app.picker.is_none());
        assert_eq!(
            app.ambient.model.as_deref(),
            Some("synthetic:hf:zai-org/GLM-5.3")
        );
        let last = io.frames.last().unwrap();
        assert!(
            last.contains("synthetic:hf:zai-org/GLM-5.3"),
            "status line:\n{last}"
        );
        assert!(frames.contains("[model] model set to synthetic:hf:zai-org/GLM-5.3"));
    }

    #[tokio::test]
    async fn a_failed_list_closes_the_picker_with_the_error_on_the_message_line() {
        let mut app = models_app();
        let mut mock = MockTransport::new();
        mock.push_response(IpcResponse::Error {
            code: "boom".into(),
            message: "no luck".into(),
        });
        let mut client = Client::new(mock);
        let action = app
            .open_picker(commands::PickerSpec {
                command: "/model".into(),
                choices: commands::Choices::Models,
            })
            .unwrap();
        assert!(app.picker.as_ref().unwrap().items.is_none());
        dispatch_action(
            Some(&mut client),
            &mut app,
            action,
            &mut None,
            &mut Local::none(),
        )
        .await;
        assert!(app.picker.is_none());
        assert_eq!(app.message_text(), Some("[model_err] no luck"));
        assert!(app.msg.as_ref().unwrap().error);

        // Not connected: the same.
        let action = app
            .open_picker(commands::PickerSpec {
                command: "/model".into(),
                choices: commands::Choices::Models,
            })
            .unwrap();
        dispatch_action::<agd_client::MockTransport>(
            None,
            &mut app,
            action,
            &mut None,
            &mut Local::none(),
        )
        .await;
        assert!(app.picker.is_none());
        assert!(app.msg.as_ref().unwrap().error);
    }

    #[tokio::test]
    async fn set_model_shows_the_daemons_ack_or_error_on_the_message_line() {
        let (app, sent) = run_provider_action(
            UserAction::SetModel {
                model: "glm".into(),
            },
            vec![IpcResponse::Ack {
                accepted: true,
                detail: Some(
                    "model set to synthetic:hf:zai-org/GLM-5.3 after the current turn".into(),
                ),
            }],
        )
        .await;
        assert_eq!(
            sent,
            vec![agd_proto::Request::SetModel {
                model: "glm".into()
            }]
        );
        assert_eq!(
            app.message_text(),
            Some("[model] model set to synthetic:hf:zai-org/GLM-5.3 after the current turn")
        );
        assert!(!app.msg.as_ref().unwrap().error);
        let (app, _) = run_provider_action(
            UserAction::SetModel { model: "x".into() },
            vec![IpcResponse::Error {
                code: "unknown_model".into(),
                message: "no such model `x`".into(),
            }],
        )
        .await;
        assert_eq!(app.message_text(), Some("[model] no such model `x`"));
        assert!(app.msg.as_ref().unwrap().error);
    }
    // ---- /agatho, /context and /forget-untrusted ----

    fn blank_report(window: agd_proto::AgathoWindow, calls: u64) -> agd_proto::AgathoReport {
        agd_proto::AgathoReport {
            window,
            generated_ms: 1,
            first_ms: None,
            last_ms: None,
            calls,
            turns: 1,
            cost: Default::default(),
            cache: Default::default(),
            context: Default::default(),
            savings: Default::default(),
            quality: Default::default(),
            latency: Default::default(),
            per_model: vec![],
            apperception: vec![],
            verified: None,
            notes: vec![],
        }
    }

    fn requests_of(sent: &Arc<Mutex<Vec<Frame>>>) -> Vec<agd_proto::Request> {
        sent.lock()
            .unwrap()
            .iter()
            .filter_map(|f| match f {
                Frame::Req { body, .. } => Some(body.clone()),
                _ => None,
            })
            .collect()
    }

    fn feature_app() -> App {
        let mut app = App::new(clock());
        app.set_capabilities(vec![
            "subscribe".into(),
            "transcript.v1".into(),
            "agatho.v1".into(),
            "context".into(),
        ]);
        app
    }

    #[tokio::test(start_paused = true)]
    async fn agatho_sends_the_day_window_renders_the_answer_and_w_sends_the_next_window() {
        use agd_proto::AgathoWindow;
        let (client, sent) = subscribed_client(vec![
            subscribed(1, None),
            Step::Gate(2),
            res(
                2,
                IpcResponse::AgathoReport {
                    report: Box::new(blank_report(AgathoWindow::Day, 7)),
                },
            ),
            Step::Gate(3),
            res(
                3,
                IpcResponse::AgathoReport {
                    report: Box::new(blank_report(AgathoWindow::Week, 31)),
                },
            ),
        ])
        .await;
        let (key_tx, mut key_rx) = mpsc::unbounded_channel::<Event>();
        type_line(&key_tx, "/agatho");
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            key_tx.send(key_event(KeyCode::Char('w'))).unwrap();
            std::future::pending::<()>().await;
        });
        let mut app = feature_app();
        let mut last_seen = None;
        let mut io = CaptureIo::default();
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            session_loop(
                client,
                || async { Err::<Client<ScriptTransport>, _>(ClientError::ConnectionClosed) },
                &mut app,
                &mut last_seen,
                &mut key_rx,
                &mut io,
                &mut Local::none(),
            ),
        )
        .await;
        let requests = requests_of(&sent);
        assert!(matches!(requests[0], agd_proto::Request::Subscribe { .. }));
        assert_eq!(
            requests[1],
            agd_proto::Request::AgathoReport {
                window: AgathoWindow::Day
            }
        );
        assert_eq!(
            requests[2],
            agd_proto::Request::AgathoReport {
                window: AgathoWindow::Week
            }
        );
        assert_eq!(requests.len(), 3, "nothing else was sent");
        let frames = io.frames.concat();
        assert!(frames.contains("agatho · day · 7 calls"), "the day answer");
        let last = io.frames.last().unwrap();
        assert!(last.contains("agatho · week · 31 calls"), "{last}");
        assert!(last.contains("COST"), "{last}");
    }

    #[tokio::test(start_paused = true)]
    async fn context_sends_a_context_report_request_and_shows_the_block() {
        let (client, sent) = subscribed_client(vec![
            subscribed(1, None),
            Step::Gate(2),
            res(
                2,
                IpcResponse::ContextReport {
                    budget_tokens: 128_000,
                    used_tokens: 52_800,
                    parts: vec![agd_proto::ContextPart {
                        label: "instructions".into(),
                        tokens: 6_200,
                    }],
                    last_rebase: Some(agd_proto::ContextRebase {
                        age_ms: 840_000,
                        reason: "free_ttl_expired".into(),
                    }),
                    last_cache_hit_pct: Some(71.0),
                    untrusted_sources: 0,
                    estimated: false,
                    split_estimated: true,
                    stale_notes: 0,
                },
            ),
        ])
        .await;
        let (key_tx, mut key_rx) = mpsc::unbounded_channel::<Event>();
        type_line(&key_tx, "/context");
        let mut app = feature_app();
        let mut last_seen = None;
        let mut io = CaptureIo::default();
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            session_loop(
                client,
                || async { Err::<Client<ScriptTransport>, _>(ClientError::ConnectionClosed) },
                &mut app,
                &mut last_seen,
                &mut key_rx,
                &mut io,
                &mut Local::none(),
            ),
        )
        .await;
        assert_eq!(
            requests_of(&sent)[1..],
            [agd_proto::Request::ContextReport],
            "one request, nothing else"
        );
        let last = io.frames.last().unwrap();
        assert!(last.contains("context · 41% of 128k tokens"), "{last}");
        assert!(last.contains("instructions"), "{last}");
        assert!(
            last.contains("last rebuilt 14 min ago (cache expired)"),
            "{last}"
        );
        assert!(
            app.overlay.is_none(),
            "a block in the transcript, not an overlay"
        );
    }

    #[tokio::test]
    async fn a_failed_agatho_request_shows_the_error_in_the_overlay() {
        use agd_proto::AgathoWindow;
        let (mut app, sent) = run_provider_action(
            UserAction::AgathoReport {
                window: AgathoWindow::Day,
            },
            vec![IpcResponse::Error {
                code: "unavailable".into(),
                message: "telemetry is not recorded for a hosted mind".into(),
            }],
        )
        .await;
        assert_eq!(
            sent,
            [agd_proto::Request::AgathoReport {
                window: AgathoWindow::Day
            }]
        );
        // The overlay was not open in this bare App, so nothing changed; open it and ask again.
        app.set_capabilities(vec!["agatho.v1".into()]);
        app.open_agatho(AgathoWindow::Day);
        let mut mock = MockTransport::new();
        mock.push_response(IpcResponse::Error {
            code: "unavailable".into(),
            message: "telemetry is not recorded for a hosted mind".into(),
        });
        let mut client = Client::new(mock);
        dispatch_action(
            Some(&mut client),
            &mut app,
            UserAction::AgathoReport {
                window: AgathoWindow::Day,
            },
            &mut None,
            &mut Local::none(),
        )
        .await;
        let screen = view::render_plain(&mut app, 100, 30, &Theme::new(false, true));
        assert!(
            screen.contains("telemetry is not recorded for a hosted mind"),
            "{screen}"
        );
        // Not connected: the overlay says so too.
        app.open_agatho(AgathoWindow::Day);
        dispatch_action::<MockTransport>(
            None,
            &mut app,
            UserAction::AgathoReport {
                window: AgathoWindow::Day,
            },
            &mut None,
            &mut Local::none(),
        )
        .await;
        let screen = view::render_plain(&mut app, 100, 30, &Theme::new(false, true));
        assert!(screen.contains("not connected"), "{screen}");
    }

    #[test]
    fn the_forget_untrusted_result_is_plain_words() {
        assert_eq!(clean_result(0, false), "nothing untrusted to drop");
        assert_eq!(clean_result(0, true), "nothing untrusted to drop");
        assert_eq!(
            clean_result(1, true),
            "dropped 1 untrusted source; context rebuilt"
        );
        assert_eq!(
            clean_result(2, true),
            "dropped 2 untrusted sources; context rebuilt"
        );
        assert_eq!(clean_result(2, false), "dropped 2 untrusted sources");
    }

    #[tokio::test]
    async fn forget_untrusted_flashes_the_result_line() {
        let clean = |n: usize, rebased: bool| {
            IpcResponse::Clean(agd_proto::CleanReport {
                unmounted_external: (0..n).map(|i| format!("external:{i}")).collect(),
                effective_taint: agd_proto::TaintLevel::TrustedUser,
                rebased,
            })
        };
        let (app, sent) = run_provider_action(UserAction::Clean, vec![clean(2, true)]).await;
        assert_eq!(sent, [agd_proto::Request::Clean]);
        assert_eq!(
            app.message_text(),
            Some("dropped 2 untrusted sources; context rebuilt")
        );
        let (app, _) = run_provider_action(UserAction::Clean, vec![clean(0, false)]).await;
        assert_eq!(app.message_text(), Some("nothing untrusted to drop"));
    }

    // ---- this machine's own permissions, undo journal and secrets (no daemon) ----------------

    fn local_with_perms(tmp: &Path) -> (Local, PathBuf) {
        let ws = tmp.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let ws = std::fs::canonicalize(&ws).unwrap();
        let perms = test_perms(tmp, &ws);
        (
            Local {
                link: None,
                perms: Some(perms),
                sent_index: None,
                sent_folders: None,
            },
            ws,
        )
    }

    async fn act(app: &mut App, local: &mut Local, action: UserAction) {
        let mut model = None;
        let quit = dispatch_action::<MockTransport>(None, app, action, &mut model, local).await;
        assert!(!quit);
    }

    #[tokio::test]
    async fn local_prompt_uses_the_permission_engines_workspace_for_every_queue_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut local, root) = local_with_perms(tmp.path());
        let mut app = App::new(clock());
        app.set_capabilities(vec![agd_proto::CAPABILITY_LOCAL_WORKSPACE.into()]);
        let mut transport = MockTransport::new();
        for _ in 0..3 {
            transport.push_response(IpcResponse::Ack {
                accepted: true,
                detail: Some("queued".into()),
            });
        }
        let mut client = Client::new(transport);
        for action in [
            UserAction::StartTurn("one".into()),
            UserAction::Steer("two".into()),
            UserAction::FollowUp("three".into()),
        ] {
            dispatch_action(Some(&mut client), &mut app, action, &mut None, &mut local).await;
        }
        let requests = client.transport().requests();
        assert_eq!(requests.len(), 3);
        for request in requests {
            assert!(
                matches!(request, agd_proto::Request::SubmitPrompt { workspace: Some(w), .. }
                if Path::new(w) == root),
                "{request:?}"
            );
        }
    }

    #[tokio::test]
    async fn permission_actions_change_the_files_and_refresh_the_overlay_and_status() {
        use agd_permissions::{Action as RA, Mode as PM, Rule, RuleDecision};
        let tmp = tempfile::tempdir().unwrap();
        let (mut local, ws) = local_with_perms(tmp.path());
        let mut app = App::new(clock());
        act(&mut app, &mut local, UserAction::PermOpen).await;
        assert_eq!(app.overlay, Some(crate::app::Overlay::Permissions));
        let data = &app.perm.as_ref().unwrap().data;
        assert!(
            data.mode_text
                .starts_with("auto · works within this folder"),
            "{}",
            data.mode_text
        );
        assert!(data.rules.is_empty());
        // A mode, for this folder.
        act(
            &mut app,
            &mut local,
            UserAction::PermSetMode {
                mode: PM::Readonly,
                system: false,
                typed: vec![],
            },
        )
        .await;
        assert_eq!(app.perms_status.unwrap().mode, PM::Readonly);
        assert!(
            app.perm
                .as_ref()
                .unwrap()
                .data
                .mode_text
                .starts_with("readonly · observes · from ")
        );
        let text =
            std::fs::read_to_string(tmp.path().join("config/golem/permissions.toml")).unwrap();
        assert!(
            text.contains("[folders.") && text.contains("readonly"),
            "{text}"
        );
        // Dangerzone is refused without the word typed at its prompt, and nothing changes.
        for typed in [
            vec![],
            vec!["danger".to_string()],
            vec!["dangerzone".to_string()],
        ] {
            let system = typed.len() == 1 && typed[0] == "dangerzone";
            act(
                &mut app,
                &mut local,
                UserAction::PermSetMode {
                    mode: PM::Dangerzone,
                    system,
                    typed: typed.clone(),
                },
            )
            .await;
            if system {
                // One word is not enough for the system.
                assert_eq!(app.perms_status.unwrap().mode, PM::Readonly, "{typed:?}");
                assert!(app.msg.as_ref().unwrap().error);
            } else {
                assert_eq!(app.perms_status.unwrap().mode, PM::Readonly, "{typed:?}");
            }
        }
        act(
            &mut app,
            &mut local,
            UserAction::PermSetMode {
                mode: PM::Dangerzone,
                system: false,
                typed: vec!["dangerzone".into()],
            },
        )
        .await;
        assert_eq!(app.perms_status.unwrap().mode, PM::Dangerzone);
        let screen = view::render_plain(&mut app, 100, 30, &Theme::new(false, true));
        assert!(screen.contains("dangerzone · owns this folder"), "{screen}");
        act(
            &mut app,
            &mut local,
            UserAction::PermSetMode {
                mode: PM::Dangerzone,
                system: true,
                typed: vec!["dangerzone".into(), "dangerzone".into()],
            },
        )
        .await;
        act(
            &mut app,
            &mut local,
            UserAction::PermSetMode {
                mode: PM::Auto,
                system: false,
                typed: vec![],
            },
        )
        .await;
        assert_eq!(app.perms_status.unwrap().mode, PM::Auto);
        // Rules: this folder, the system, edit, delete, undo.
        let rule = Rule::new(RA::Exec, "cargo publish*", RuleDecision::Deny);
        act(
            &mut app,
            &mut local,
            UserAction::PermAddRule {
                rule: rule.clone(),
                system: false,
            },
        )
        .await;
        act(
            &mut app,
            &mut local,
            UserAction::PermAddRule {
                rule: Rule::new(RA::Exec, "make*", RuleDecision::Allow),
                system: true,
            },
        )
        .await;
        let perms = local.perms.as_ref().unwrap();
        let rules = perms.engine().lock().unwrap().config().rules.clone();
        assert_eq!(rules.len(), 2);
        assert_eq!(
            rules[0].folder.as_deref(),
            Some(ws.to_string_lossy().as_ref())
        );
        assert_eq!(rules[1].folder, None);
        assert_eq!(app.perm.as_ref().unwrap().data.rules.len(), 2);
        let mut edited = rules[1].clone();
        edited.pattern = Some("make all".into());
        act(
            &mut app,
            &mut local,
            UserAction::PermEditRule {
                index: 1,
                rule: edited,
            },
        )
        .await;
        act(
            &mut app,
            &mut local,
            UserAction::PermDeleteRule { index: 0 },
        )
        .await;
        let rules = local
            .perms
            .as_ref()
            .unwrap()
            .engine()
            .lock()
            .unwrap()
            .config()
            .rules
            .clone();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern.as_deref(), Some("make all"));
        act(&mut app, &mut local, UserAction::PermUndoConfig).await;
        assert_eq!(
            app.perm.as_ref().unwrap().data.rules.len(),
            2,
            "the deleted rule is back"
        );
        // The audit log view.
        act(&mut app, &mut local, UserAction::PermAuditLog).await;
        assert!(app.perm.as_ref().unwrap().log.is_some());
        // An invalid rule is an error on the message line, not a change.
        act(
            &mut app,
            &mut local,
            UserAction::PermAddRule {
                rule: Rule::new(RA::Exec, "", RuleDecision::Allow),
                system: true,
            },
        )
        .await;
        assert!(app.msg.as_ref().unwrap().error);
    }

    #[tokio::test]
    async fn without_an_engine_permission_commands_say_so() {
        let mut app = App::new(clock());
        let mut local = Local::none();
        act(&mut app, &mut local, UserAction::PermOpen).await;
        assert!(app.msg.as_ref().unwrap().error);
        assert!(app.overlay.is_none());
        act(&mut app, &mut local, UserAction::SecretList).await;
        assert!(app.msg.as_ref().unwrap().error);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn undo_restores_what_the_agent_wrote_and_confirms_a_changed_file() {
        use agd_proto::effect::{EffectRequest, EffectResponse, FileContent, WriteExpectation};
        let tmp = tempfile::tempdir().unwrap();
        let (mut local, ws) = local_with_perms(tmp.path());
        let link = EffectLink::start(local.perms.as_ref().unwrap());
        let exec = std::sync::Arc::clone(link.executor());
        let path = ws.join("doc.txt");
        let write = |text: &str| EffectRequest::FsWrite {
            path: path.to_string_lossy().into_owned(),
            content: FileContent::Utf8(text.into()),
            create_dirs: false,
            expect: WriteExpectation::Any,
            approval: None,
        };
        for (i, text) in ["one", "two"].into_iter().enumerate() {
            let r = exec.handle(i as u64, write(text)).await;
            assert!(matches!(r, EffectResponse::Written { .. }), "{r:?}");
        }
        let mut app = App::new(clock());
        // Nothing to undo in a fresh journal says so (see below); here: the picker rows.
        act(
            &mut app,
            &mut local,
            UserAction::LoadChoices(picker::RemoteList::Undo),
        )
        .await;
        assert!(
            app.choice_cache
                .get(&picker::RemoteList::Undo)
                .is_some_and(|c| c.len() == 2)
        );
        // /undo restores the last change.
        act(
            &mut app,
            &mut local,
            UserAction::Undo {
                target: crate::perms::UndoTarget::Last,
                force: false,
            },
        )
        .await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one");
        assert!(
            app.message_text().unwrap().contains("restored"),
            "{:?}",
            app.message_text()
        );
        // The file was edited by hand since the entry: confirm first, then restore with force.
        std::fs::write(&path, "edited by hand, longer").unwrap();
        act(
            &mut app,
            &mut local,
            UserAction::Undo {
                target: crate::perms::UndoTarget::Nth(2),
                force: false,
            },
        )
        .await;
        let Some(crate::app::Confirm::Undo { id, text }) = app.confirm.clone() else {
            panic!("a changed file must be confirmed: {:?}", app.message_text())
        };
        assert!(text.contains("doc.txt changed since"), "{text}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "edited by hand, longer"
        );
        app.confirm = None;
        act(
            &mut app,
            &mut local,
            UserAction::Undo {
                target: crate::perms::UndoTarget::Id(id),
                force: true,
            },
        )
        .await;
        assert!(
            !path.exists() || std::fs::read_to_string(&path).unwrap() != "edited by hand, longer"
        );
        // An empty journal: plain words, and the picker closes with them.
        let tmp2 = tempfile::tempdir().unwrap();
        let (mut empty, _) = local_with_perms(tmp2.path());
        act(
            &mut app,
            &mut empty,
            UserAction::Undo {
                target: crate::perms::UndoTarget::Last,
                force: false,
            },
        )
        .await;
        assert!(
            app.message_text().unwrap().contains("nothing to undo"),
            "{:?}",
            app.message_text()
        );
        app.open_picker(commands::PickerSpec {
            command: "/undo list".into(),
            choices: commands::Choices::UndoEntries,
        });
        act(
            &mut app,
            &mut empty,
            UserAction::LoadChoices(picker::RemoteList::Undo),
        )
        .await;
        assert!(app.picker.is_none());
        drop(link);
    }

    #[tokio::test]
    async fn secret_actions_store_list_and_remove_without_echoing_a_value() {
        let value = "zq81-plainkey-not-a-known-prefix-77aa";
        let tmp = tempfile::tempdir().unwrap();
        let (mut local, _ws) = local_with_perms(tmp.path());
        let mut app = App::new(clock());
        act(&mut app, &mut local, UserAction::SecretList).await;
        assert!(app.message_text().unwrap().contains("no secrets stored"));
        act(
            &mut app,
            &mut local,
            UserAction::SecretStore {
                name: "GITHUB_TOKEN".into(),
                secret: agd_proto::Secret::new(value),
                description: "GitHub token for gh".into(),
            },
        )
        .await;
        assert!(app.message_text().unwrap().contains("GITHUB_TOKEN stored"));
        assert!(!format!("{app:?}").contains(value));
        // The value is scrubbed from now on, in the engine behind the executor.
        assert_eq!(
            local
                .perms
                .as_ref()
                .unwrap()
                .engine()
                .lock()
                .unwrap()
                .scrub(&format!("x {value} y")),
            "x [REDACTED] y"
        );
        act(&mut app, &mut local, UserAction::SecretList).await;
        let lines = app.local_lines().join("\n");
        assert!(
            lines.contains("GITHUB_TOKEN  GitHub token for gh") && !lines.contains(value),
            "{lines}"
        );
        act(
            &mut app,
            &mut local,
            UserAction::LoadChoices(picker::RemoteList::Secrets),
        )
        .await;
        assert!(app.choice_cache[&picker::RemoteList::Secrets][0].value == "GITHUB_TOKEN");
        // A value that is refused (too short) is not echoed either.
        act(
            &mut app,
            &mut local,
            UserAction::SecretStore {
                name: "SHORT".into(),
                secret: agd_proto::Secret::new("abc"),
                description: String::new(),
            },
        )
        .await;
        assert!(app.msg.as_ref().unwrap().error && !app.message_text().unwrap().contains("abc\""));
        act(
            &mut app,
            &mut local,
            UserAction::SecretRemove {
                name: "GITHUB_TOKEN".into(),
            },
        )
        .await;
        assert!(app.message_text().unwrap().contains("removed"));
        act(
            &mut app,
            &mut local,
            UserAction::SecretRemove {
                name: "GITHUB_TOKEN".into(),
            },
        )
        .await;
        assert!(app.msg.as_ref().unwrap().error);
    }

    #[test]
    fn opening_the_engine_migrates_guard_toml_once_and_says_so() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let cfg = tmp.path().join("config/golem");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(cfg.join("guard.toml"), "exec = \"ask\"\n").unwrap();
        let perms = test_perms(tmp.path(), &ws);
        let notices = perms.take_notices();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(
            notices[0].contains("guard.toml was migrated into permissions.toml"),
            "{notices:?}"
        );
        assert!(perms.take_notices().is_empty(), "said once");
        assert!(cfg.join("permissions.toml").exists());
        // The migrated rule is in force: `exec = "ask"` became `ask exec *`.
        assert_eq!(perms.view().rules.len(), 1);
        // A second open does not migrate again.
        drop(perms);
        let again = test_perms(tmp.path(), &ws);
        assert!(again.take_notices().is_empty());
        // And the interface says it on the message line when it opens the engine.
        let mut app = App::new(clock());
        let tmp2 = tempfile::tempdir().unwrap();
        let cfg2 = tmp2.path().join("config/golem");
        std::fs::create_dir_all(&cfg2).unwrap();
        std::fs::write(cfg2.join("guard.toml"), "exec = \"ask\"\n").unwrap();
        let p = test_perms(tmp2.path(), &ws);
        let notices = p.take_notices();
        app.flash(notices.join("; "));
        assert!(app.message_text().unwrap().contains("migrated"));
    }

    #[test]
    fn a_broken_permissions_file_is_an_error_and_a_hand_edit_is_reloaded() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let cfg = tmp.path().join("config/golem");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(cfg.join("permissions.toml"), "mode = [broken").unwrap();
        let dirs = engine::Dirs::new(
            cfg.clone(),
            tmp.path().join("state/golem"),
            tmp.path().join("data/golem"),
        );
        let opened = Perms::open_in(
            dirs.clone(),
            std::sync::Arc::new(agd_effector::Host::probe(&ws).with_host_id("h")),
        );
        assert!(opened.is_err(), "never a looser fallback");
        std::fs::write(cfg.join("permissions.toml"), "mode = \"readonly\"\n").unwrap();
        let perms = Perms::open_in(
            dirs,
            std::sync::Arc::new(agd_effector::Host::probe(&ws).with_host_id("h")),
        )
        .unwrap();
        assert_eq!(perms.status().mode, engine::Mode::Readonly);
        // A hand edit is picked up at the next look, an invalid one is reported once.
        std::fs::write(cfg.join("permissions.toml"), "mode = \"auto\"\n# edited\n").unwrap();
        assert_eq!(perms.view().status.mode, engine::Mode::Auto);
        std::fs::write(cfg.join("permissions.toml"), "mode = {oops").unwrap();
        let n = perms.take_notices();
        assert_eq!(n.len(), 1, "{n:?}");
        assert!(perms.take_notices().is_empty());
        assert_eq!(
            perms.status().mode,
            engine::Mode::Auto,
            "the last good settings stay"
        );
    }
}
