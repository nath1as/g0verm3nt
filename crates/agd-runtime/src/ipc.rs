//! Unix domain socket IPC (`0600` + `SO_PEERCRED` UID verification), `daemon.lock`
//! (`flock`), lock-free headless `agd infer --no-hooks` dispatch, two-queue `steer` /
//! `followUp` routing, and bounded `TurnEventRingBuffer` replay (`ARCHITECTURE.md` §5.3, §8.2, §9).

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use agd_core::pricing::UsageReport;
use agd_core::schema::{AttentionLane, ShardId, TaintLevel, TurnOutcome};
use rustix::fs::{FlockOperation, flock};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::scheduler::{Intention, PendingApproval};

/// Default maximum length-prefixed JSON IPC frame size (16 MiB).
pub const DEFAULT_MAX_IPC_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Unified error type for daemon locking, Unix socket IPC, and lock-free inference dispatch.
#[derive(Debug, Error)]
pub enum IpcError {
    #[error("daemon already running (lock held at {lock_path}): {holder_detail}")]
    AlreadyRunning {
        lock_path: PathBuf,
        holder_detail: String,
    },
    #[error("unauthorized peer uid {peer_uid} (expected {expected_uid})")]
    UnauthorizedPeer { peer_uid: u32, expected_uid: u32 },
    #[error("IPC frame size {size} bytes exceeds maximum {max} bytes")]
    FrameTooLarge { size: usize, max: usize },
    #[error("IPC connection closed unexpectedly")]
    ConnectionClosed,
    #[error("inference error: {0}")]
    InferFailed(String),
    #[error("daemon error ({code}): {message}")]
    Remote { code: String, message: String },
    #[error("invalid IPC state/configuration: {0}")]
    InvalidConfig(String),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, IpcError>;

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Metadata written inside `daemon.lock` once exclusive `flock` succeeds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonLockInfo {
    pub pid: u32,
    pub socket_path: PathBuf,
    pub started_ms: u64,
}

/// Exclusive OS non-blocking file lock (`rustix::fs::flock`) guarding single-daemon ownership.
#[derive(Debug)]
pub struct DaemonLock {
    file: File,
    path: PathBuf,
    info: DaemonLockInfo,
}

impl DaemonLock {
    /// Acquire an exclusive non-blocking `flock` on `lock_path` and persist PID/socket JSON.
    ///
    /// Fails immediately with [`IpcError::AlreadyRunning`] if another daemon holds the lock,
    /// without truncating or corrupting the existing holder's lock metadata.
    pub fn acquire(lock_path: impl AsRef<Path>, socket_path: impl AsRef<Path>) -> Result<Self> {
        let lock_path = lock_path.as_ref().to_path_buf();
        let socket_path = socket_path.as_ref().to_path_buf();

        if let Some(parent) = lock_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
        }

        // Open without truncating first so a contended contender never wipes holder metadata.
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)?;

        if let Err(errno) = flock(&file, FlockOperation::NonBlockingLockExclusive) {
            if errno.kind() == std::io::ErrorKind::WouldBlock {
                let mut existing = String::new();
                let _ = file.read_to_string(&mut existing);
                let holder_detail = match serde_json::from_str::<DaemonLockInfo>(&existing) {
                    Ok(holder) => format!(
                        "pid={}, socket={}",
                        holder.pid,
                        holder.socket_path.display()
                    ),
                    Err(_) => {
                        let trimmed = existing.trim();
                        if trimmed.is_empty() {
                            "held by another process".to_string()
                        } else {
                            trimmed.to_string()
                        }
                    }
                };
                return Err(IpcError::AlreadyRunning {
                    lock_path,
                    holder_detail,
                });
            }
            return Err(IpcError::Io(std::io::Error::from(errno)));
        }

        let info = DaemonLockInfo {
            pid: std::process::id(),
            socket_path,
            started_ms: now_epoch_ms(),
        };
        let encoded = serde_json::to_vec_pretty(&info)?;

        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&encoded)?;
        file.write_all(b"\n")?;
        file.sync_all()?;

        Ok(Self {
            file,
            path: lock_path,
            info,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn info(&self) -> &DaemonLockInfo {
        &self.info
    }
}

impl Drop for DaemonLock {
    fn drop(&mut self) {
        // Keep the lockfile path in place (avoiding unlink-recreate races) and let
        // explicit unlock + fd close release the advisory OS flock cleanly.
        let _ = flock(&self.file, FlockOperation::Unlock);
    }
}

fn default_true() -> bool {
    true
}

/// Request payload for lock-free headless inference (`agd infer --no-hooks`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InferRequest {
    pub model_alias: String,
    #[serde(default)]
    pub system_prompt: Option<String>,
    pub prompt: String,
    #[serde(default)]
    pub json_mode: bool,
    #[serde(default = "default_true")]
    pub no_hooks: bool,
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    #[serde(default)]
    pub temperature: Option<f32>,
}

/// Response returned by lock-free headless inference (`agd infer --no-hooks`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InferResponse {
    pub model: String,
    pub output_text: String,
    #[serde(default)]
    pub json_output: Option<serde_json::Value>,
    #[serde(default)]
    pub usage: UsageReport,
    pub no_hooks_enforced: bool,
}

fn default_submit_source() -> String {
    "cli".to_string()
}

/// Queue routing mode for [`IpcRequest::SubmitPrompt`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmitQueueMode {
    StartOrSteer,
    Steer,
    FollowUp,
}

/// Outcome returned by `/clean` (`IpcRequest::Clean`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanReport {
    pub unmounted_external: Vec<String>,
    pub effective_taint: TaintLevel,
    pub rebased: bool,
}

/// Summary of a shard mounted on `ShardId::Continuum`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcShardSummary {
    pub mount_name: String,
    pub shard: ShardId,
    pub pinned_time: u64,
    pub pinned: bool,
    pub stale: bool,
    pub taint: TaintLevel,
}

/// Lock-free status snapshot returned by [`IpcRequest::Status`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DaemonStatusSnapshot {
    pub continuum_idle: bool,
    pub active_model: String,
    pub effective_taint: TaintLevel,
    pub kv_cache_hit_pct: f64,
    pub total_billed_usd: f64,
    #[serde(default)]
    pub total_usage: UsageReport,
    #[serde(default)]
    pub llm_calls: u64,
    pub active_workers: usize,
    pub pending_approvals: Vec<PendingApproval>,
    pub queued_steers: usize,
    pub queued_follow_ups: usize,
    pub shards: Vec<IpcShardSummary>,
    pub intentions_count: usize,
    pub sleep_triggers: u64,
}

/// Complete stream + status hydration payload returned by [`IpcRequest::StreamSnapshot`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamSnapshotData {
    pub committed_lines: Vec<String>,
    #[serde(default)]
    pub provisional_buffer: String,
    pub status: DaemonStatusSnapshot,
    #[serde(default)]
    pub latest_event_id: Option<u64>,
}

/// IPC requests framed over the local Unix domain socket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IpcRequest {
    Infer(InferRequest),
    Steer { message: String },
    FollowUp { message: String },
    ClientAttach {
        #[serde(default)]
        last_seen_event_id: Option<u64>,
    },
    ClientDetach,
    Ping,
    SubmitPrompt {
        #[serde(default = "default_submit_source")]
        source: String,
        mode: SubmitQueueMode,
        message: String,
        #[serde(default)]
        model_alias: Option<String>,
    },
    Clean,
    ShardMount {
        shard: ShardId,
        #[serde(default)]
        mount_name: Option<String>,
        #[serde(default)]
        pinned: bool,
    },
    ShardUnmount {
        target: String,
    },
    ShardRefresh {
        #[serde(default)]
        target: Option<String>,
    },
    ShardList,
    Status,
    ResolveApproval {
        id: String,
        approve: bool,
        #[serde(default)]
        note: Option<String>,
    },
    IntentionAdd {
        intention: Intention,
    },
    IntentionList,
    IntentionCancel {
        id: String,
    },
    StreamSnapshot,
    Shutdown,
}

/// IPC responses returned over the local Unix domain socket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IpcResponse {
    Infer(InferResponse),
    Ack {
        accepted: bool,
        #[serde(default)]
        detail: Option<String>,
    },
    AttachReplay {
        events: Vec<SequencedTurnEvent>,
        #[serde(default)]
        latest_event_id: Option<u64>,
        #[serde(default)]
        gap_detected: bool,
    },
    Pong {
        continuum_idle: bool,
    },
    Clean(CleanReport),
    ShardList {
        shards: Vec<IpcShardSummary>,
    },
    Status(DaemonStatusSnapshot),
    IntentionList {
        intentions: Vec<Intention>,
    },
    StreamSnapshot(StreamSnapshotData),
    Error {
        code: String,
        message: String,
    },
}

/// Active-turn telemetry events captured in [`TurnEventRingBuffer`] for TUI reconnect replay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TurnEventKind {
    TurnStarted { exchange_seq: u64 },
    TextDelta { text: String },
    ReasoningDelta { text: String },
    ToolCallStarted { tool_call_id: String, tool_name: String },
    ToolCallFinished { tool_call_id: String, is_error: bool },
    StopBlocked { reason: String, retry_count: usize },
    SteerInjected { message: String },
    AttentionUpdate { lane: AttentionLane, summary: String },
    TurnFinished { outcome: TurnOutcome },
}

/// Monotonically sequenced turn event stored inside [`TurnEventRingBuffer`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SequencedTurnEvent {
    pub event_id: u64,
    pub timestamp_ms: u64,
    pub kind: TurnEventKind,
}

/// Two-queue steering mailbox separating immediate `steer` (`Enter`) from
/// post-turn `followUp` (`Alt+Enter`) messages (`ARCHITECTURE.md` §9).
#[derive(Debug, Default)]
pub struct SteeringQueue {
    inner: Mutex<SteeringInner>,
}

#[derive(Debug, Default)]
struct SteeringInner {
    steer: VecDeque<String>,
    follow_up: VecDeque<String>,
}

impl SteeringQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue an immediate `steer` message (checked between tool calls).
    pub fn push_steer(&self, message: impl Into<String>) {
        let mut guard = self.inner.lock().expect("steering mutex poisoned");
        guard.steer.push_back(message.into());
    }

    /// Queue a deferred `followUp` message (checked only after the active turn loop completes).
    pub fn push_follow_up(&self, message: impl Into<String>) {
        let mut guard = self.inner.lock().expect("steering mutex poisoned");
        guard.follow_up.push_back(message.into());
    }

    /// Pop the next `steer` message between tool calls without disturbing `followUp`.
    pub fn take_steer(&self) -> Option<String> {
        let mut guard = self.inner.lock().expect("steering mutex poisoned");
        guard.steer.pop_front()
    }

    /// Drain all currently queued `steer` messages in FIFO order.
    pub fn drain_steers(&self) -> Vec<String> {
        let mut guard = self.inner.lock().expect("steering mutex poisoned");
        guard.steer.drain(..).collect()
    }

    /// Pop the next `followUp` message after the active turn loop completes.
    pub fn pop_follow_up(&self) -> Option<String> {
        let mut guard = self.inner.lock().expect("steering mutex poisoned");
        guard.follow_up.pop_front()
    }

    pub fn has_steer(&self) -> bool {
        let guard = self.inner.lock().expect("steering mutex poisoned");
        !guard.steer.is_empty()
    }

    pub fn steer_len(&self) -> usize {
        let guard = self.inner.lock().expect("steering mutex poisoned");
        guard.steer.len()
    }

    pub fn follow_up_len(&self) -> usize {
        let guard = self.inner.lock().expect("steering mutex poisoned");
        guard.follow_up.len()
    }
}

/// Replay slice returned by [`TurnEventRingBuffer::replay_since`].
#[derive(Debug, Clone, PartialEq)]
pub struct EventReplay {
    pub events: Vec<SequencedTurnEvent>,
    pub latest_event_id: Option<u64>,
    pub gap_detected: bool,
}

/// Bounded active-turn event ring buffer enabling detach-safe TUI reconnect replay.
#[derive(Debug)]
pub struct TurnEventRingBuffer {
    capacity: usize,
    inner: Mutex<RingBufferInner>,
}

#[derive(Debug)]
struct RingBufferInner {
    next_event_id: u64,
    events: VecDeque<SequencedTurnEvent>,
}

impl TurnEventRingBuffer {
    /// Construct a bounded ring buffer retaining up to `capacity` most recent turn events.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            inner: Mutex::new(RingBufferInner {
                next_event_id: 1,
                events: VecDeque::with_capacity(capacity),
            }),
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Append `kind` with a fresh monotonic `event_id`, evicting the oldest event if full.
    pub fn push(&self, kind: TurnEventKind) -> SequencedTurnEvent {
        let mut guard = self.inner.lock().expect("ring buffer mutex poisoned");
        let event_id = guard.next_event_id;
        guard.next_event_id = guard.next_event_id.saturating_add(1);

        let item = SequencedTurnEvent {
            event_id,
            timestamp_ms: now_epoch_ms(),
            kind,
        };

        if self.capacity > 0 {
            if guard.events.len() == self.capacity {
                guard.events.pop_front();
            }
            guard.events.push_back(item.clone());
        }
        item
    }

    /// Replay buffered events strictly newer than `last_seen_event_id` (or all buffered
    /// events when `None`). Reports `gap_detected = true` if events were evicted since
    /// `last_seen_event_id`.
    pub fn replay_since(&self, last_seen_event_id: Option<u64>) -> EventReplay {
        let guard = self.inner.lock().expect("ring buffer mutex poisoned");
        let latest_event_id = (guard.next_event_id > 1).then_some(guard.next_event_id - 1);

        match last_seen_event_id {
            None => EventReplay {
                events: guard.events.iter().cloned().collect(),
                latest_event_id,
                gap_detected: false,
            },
            Some(last_id) => {
                let oldest_retained = guard.events.front().map(|e| e.event_id);
                let gap_detected = match oldest_retained {
                    Some(oldest) => oldest > last_id.saturating_add(1),
                    None => latest_event_id.is_some_and(|latest| latest > last_id),
                };
                let events = guard
                    .events
                    .iter()
                    .filter(|e| e.event_id > last_id)
                    .cloned()
                    .collect();
                EventReplay {
                    events,
                    latest_event_id,
                    gap_detected,
                }
            }
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().expect("ring buffer mutex poisoned").events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn latest_event_id(&self) -> Option<u64> {
        let guard = self.inner.lock().expect("ring buffer mutex poisoned");
        (guard.next_event_id > 1).then_some(guard.next_event_id - 1)
    }
}

/// Boxed `Send` future returned by [`InferHandler::infer`].
pub type InferFuture<'a> = Pin<Box<dyn Future<Output = Result<InferResponse>> + Send + 'a>>;

/// Independent async handler for lock-free headless inference (`agd infer --no-hooks`).
///
/// Implementations MUST NOT acquire `turn_mutex` or `continuum`'s `Present`.
pub trait InferHandler: Send + Sync {
    fn infer<'a>(&'a self, req: InferRequest) -> InferFuture<'a>;
}

/// Boxed `Send` future returned by [`ControlHandler::handle`].
pub type ControlFuture<'a> = Pin<Box<dyn Future<Output = Result<IpcResponse>> + Send + 'a>>;

/// Lock-free async handler for daemon control, shard, status, approval, intention, and TUI IPC calls.
///
/// Implementations MUST NOT acquire `turn_mutex` while a Continuum turn is active.
pub trait ControlHandler: Send + Sync {
    fn handle<'a>(&'a self, req: IpcRequest) -> ControlFuture<'a>;
}

/// Shared Continuum IPC state accessed without ever acquiring `turn_mutex`.
#[derive(Debug)]
pub struct ContinuumIpcState {
    pub steering: Arc<SteeringQueue>,
    pub events: Arc<TurnEventRingBuffer>,
    continuum_idle: AtomicBool,
    detach_count: AtomicU64,
    sleep_triggers: AtomicU64,
}

impl ContinuumIpcState {
    pub fn new(event_ring_capacity: usize) -> Self {
        Self {
            steering: Arc::new(SteeringQueue::new()),
            events: Arc::new(TurnEventRingBuffer::new(event_ring_capacity)),
            continuum_idle: AtomicBool::new(true),
            detach_count: AtomicU64::new(0),
            sleep_triggers: AtomicU64::new(0),
        }
    }

    pub fn set_continuum_idle(&self, idle: bool) {
        self.continuum_idle.store(idle, Ordering::Release);
    }

    pub fn is_continuum_idle(&self) -> bool {
        self.continuum_idle.load(Ordering::Acquire)
    }

    pub fn detach_count(&self) -> u64 {
        self.detach_count.load(Ordering::Acquire)
    }

    pub fn sleep_triggers(&self) -> u64 {
        self.sleep_triggers.load(Ordering::Acquire)
    }

    pub fn record_sleep_trigger(&self) {
        self.sleep_triggers.fetch_add(1, Ordering::AcqRel);
    }
}

impl Default for ContinuumIpcState {
    fn default() -> Self {
        Self::new(256)
    }
}

/// Configuration for [`UnixIpcServer`].
#[derive(Debug, Clone)]
pub struct IpcServerConfig {
    pub socket_path: PathBuf,
    pub expected_uid: Option<u32>,
    pub max_frame_bytes: usize,
}

impl IpcServerConfig {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
            expected_uid: None,
            max_frame_bytes: DEFAULT_MAX_IPC_FRAME_BYTES,
        }
    }

    pub fn with_expected_uid(mut self, uid: u32) -> Self {
        self.expected_uid = Some(uid);
        self
    }

    pub fn with_max_frame_bytes(mut self, max_bytes: usize) -> Self {
        self.max_frame_bytes = max_bytes;
        self
    }
}

/// Resolve the current process's effective UID safely without `unsafe` or extra crate features.
pub fn current_uid() -> Result<u32> {
    if tokio::runtime::Handle::try_current().is_ok()
        && let Ok((probe, _peer)) = UnixStream::pair()
        && let Ok(cred) = probe.peer_cred()
    {
        return Ok(cred.uid());
    }

    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                let mut cols = rest.split_whitespace();
                let real_uid = cols.next();
                let eff_uid = cols.next().or(real_uid);
                if let Some(uid_str) = eff_uid
                    && let Ok(uid) = uid_str.parse::<u32>()
                {
                    return Ok(uid);
                }
            }
        }
    }

    Err(IpcError::InvalidConfig(
        "unable to determine current process UID".into(),
    ))
}

/// Running Unix domain socket IPC server handle supporting clean shutdown.
#[derive(Debug)]
pub struct UnixIpcServer {
    socket_path: PathBuf,
    expected_uid: u32,
    shutdown_tx: watch::Sender<bool>,
    accept_task: Option<JoinHandle<()>>,
}

impl UnixIpcServer {
    /// Bind a `0600` Unix domain socket inside a `0700` parent directory, verify
    /// `SO_PEERCRED` UID on every accepted peer, and spawn the concurrent IPC loop.
    pub async fn bind(
        config: IpcServerConfig,
        state: Arc<ContinuumIpcState>,
        infer_handler: Arc<dyn InferHandler>,
    ) -> Result<Self> {
        Self::bind_internal(config, state, infer_handler, None).await
    }

    /// Bind a `0600` Unix domain socket with both lock-free `infer_handler` and
    /// `control_handler` for full daemon lifecycle/status/shard/approval/TUI requests.
    pub async fn bind_with_control(
        config: IpcServerConfig,
        state: Arc<ContinuumIpcState>,
        infer_handler: Arc<dyn InferHandler>,
        control_handler: Arc<dyn ControlHandler>,
    ) -> Result<Self> {
        Self::bind_internal(config, state, infer_handler, Some(control_handler)).await
    }

    async fn bind_internal(
        config: IpcServerConfig,
        state: Arc<ContinuumIpcState>,
        infer_handler: Arc<dyn InferHandler>,
        control_handler: Option<Arc<dyn ControlHandler>>,
    ) -> Result<Self> {
        let expected_uid = match config.expected_uid {
            Some(uid) => uid,
            None => current_uid()?,
        };

        if let Some(parent) = config.socket_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
        }

        if let Ok(meta) = fs::symlink_metadata(&config.socket_path) {
            if meta.file_type().is_socket() {
                fs::remove_file(&config.socket_path)?;
            } else {
                return Err(IpcError::InvalidConfig(format!(
                    "socket path {} exists and is not a socket",
                    config.socket_path.display()
                )));
            }
        }

        let listener = UnixListener::bind(&config.socket_path)?;
        fs::set_permissions(&config.socket_path, fs::Permissions::from_mode(0o600))?;

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let max_frame_bytes = config.max_frame_bytes.max(1024);

        let accept_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accept_res = listener.accept() => {
                        match accept_res {
                            Ok((stream, _addr)) => {
                                let peer_uid = match stream.peer_cred() {
                                    Ok(cred) => cred.uid(),
                                    Err(err) => {
                                        tracing::warn!(error = %err, "failed reading SO_PEERCRED; dropping peer");
                                        drop(stream);
                                        continue;
                                    }
                                };
                                if peer_uid != expected_uid {
                                    tracing::warn!(
                                        peer_uid,
                                        expected_uid,
                                        "dropping unauthorized local unix socket peer"
                                    );
                                    drop(stream);
                                    continue;
                                }

                                let state_cloned = Arc::clone(&state);
                                let infer_cloned = Arc::clone(&infer_handler);
                                let control_cloned = control_handler.clone();
                                let mut conn_shutdown = shutdown_rx.clone();
                                tokio::spawn(async move {
                                    serve_peer_connection(
                                        stream,
                                        state_cloned,
                                        infer_cloned,
                                        control_cloned,
                                        max_frame_bytes,
                                        &mut conn_shutdown,
                                    )
                                    .await;
                                });
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, "unix listener accept error");
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            socket_path: config.socket_path,
            expected_uid,
            shutdown_tx,
            accept_task: Some(accept_task),
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn expected_uid(&self) -> u32 {
        self.expected_uid
    }

    /// Gracefully stop accepting new connections and clean up the socket file.
    pub async fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(handle) = self.accept_task.take() {
            let _ = handle.await;
        }
        let _ = fs::remove_file(&self.socket_path);
    }
}

impl Drop for UnixIpcServer {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(handle) = self.accept_task.take() {
            handle.abort();
        }
        let _ = fs::remove_file(&self.socket_path);
    }
}

async fn serve_peer_connection(
    mut stream: UnixStream,
    state: Arc<ContinuumIpcState>,
    infer_handler: Arc<dyn InferHandler>,
    control_handler: Option<Arc<dyn ControlHandler>>,
    max_frame_bytes: usize,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    loop {
        let req_res = tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    return;
                }
                continue;
            }
            frame = read_frame::<_, IpcRequest>(&mut stream, max_frame_bytes) => frame,
        };

        let req = match req_res {
            Ok(Some(req)) => req,
            Ok(None) => return,
            Err(err) => {
                let _ = write_frame(
                    &mut stream,
                    &IpcResponse::Error {
                        code: "bad_request".into(),
                        message: err.to_string(),
                    },
                    max_frame_bytes,
                )
                .await;
                return;
            }
        };

        let response =
            dispatch_request(req, &state, &infer_handler, control_handler.as_deref()).await;
        if write_frame(&mut stream, &response, max_frame_bytes)
            .await
            .is_err()
        {
            return;
        }
    }
}

async fn dispatch_control(
    req: IpcRequest,
    control_handler: Option<&dyn ControlHandler>,
) -> IpcResponse {
    let Some(handler) = control_handler else {
        return IpcResponse::Error {
            code: "unsupported".into(),
            message: "daemon control handler is not configured".into(),
        };
    };
    match handler.handle(req).await {
        Ok(resp) => resp,
        Err(err) => IpcResponse::Error {
            code: "control_failed".into(),
            message: err.to_string(),
        },
    }
}

async fn dispatch_request(
    req: IpcRequest,
    state: &Arc<ContinuumIpcState>,
    infer_handler: &Arc<dyn InferHandler>,
    control_handler: Option<&dyn ControlHandler>,
) -> IpcResponse {
    match req {
        // Completely lock-free: dispatches straight to the independent InferHandler
        // without ever touching turn_mutex or Continuum's Present.
        IpcRequest::Infer(mut infer_req) => {
            infer_req.no_hooks = true;
            match infer_handler.infer(infer_req).await {
                Ok(mut resp) => {
                    resp.no_hooks_enforced = true;
                    IpcResponse::Infer(resp)
                }
                Err(err) => IpcResponse::Error {
                    code: "infer_failed".into(),
                    message: err.to_string(),
                },
            }
        }
        IpcRequest::Steer { message } => {
            if let Some(handler) = control_handler {
                dispatch_control(IpcRequest::Steer { message }, Some(handler)).await
            } else {
                state.steering.push_steer(message);
                IpcResponse::Ack {
                    accepted: true,
                    detail: Some("steered".into()),
                }
            }
        }
        IpcRequest::FollowUp { message } => {
            if let Some(handler) = control_handler {
                dispatch_control(IpcRequest::FollowUp { message }, Some(handler)).await
            } else {
                state.steering.push_follow_up(message);
                IpcResponse::Ack {
                    accepted: true,
                    detail: Some("follow_up_queued".into()),
                }
            }
        }
        IpcRequest::ClientAttach {
            last_seen_event_id,
        } => {
            let replay = state.events.replay_since(last_seen_event_id);
            IpcResponse::AttachReplay {
                events: replay.events,
                latest_event_id: replay.latest_event_id,
                gap_detected: replay.gap_detected,
            }
        }
        IpcRequest::ClientDetach => {
            // Strictly a no-op on Continuum state: never triggers Sleep or cancels swarms.
            state.detach_count.fetch_add(1, Ordering::AcqRel);
            IpcResponse::Ack {
                accepted: true,
                detail: Some("detached".into()),
            }
        }
        IpcRequest::Ping => IpcResponse::Pong {
            continuum_idle: state.is_continuum_idle(),
        },
        other => dispatch_control(other, control_handler).await,
    }
}

/// Async client for communicating with `agathodaemond` over its local Unix domain socket.
#[derive(Debug)]
pub struct UnixIpcClient {
    stream: UnixStream,
    max_frame_bytes: usize,
}

impl UnixIpcClient {
    pub async fn connect(socket_path: impl AsRef<Path>) -> Result<Self> {
        Self::connect_with_limit(socket_path, DEFAULT_MAX_IPC_FRAME_BYTES).await
    }

    pub async fn connect_with_limit(
        socket_path: impl AsRef<Path>,
        max_frame_bytes: usize,
    ) -> Result<Self> {
        let stream = UnixStream::connect(socket_path).await?;
        Ok(Self {
            stream,
            max_frame_bytes: max_frame_bytes.max(1024),
        })
    }

    pub async fn request(&mut self, req: &IpcRequest) -> Result<IpcResponse> {
        write_frame(&mut self.stream, req, self.max_frame_bytes).await?;
        read_frame::<_, IpcResponse>(&mut self.stream, self.max_frame_bytes)
            .await?
            .ok_or(IpcError::ConnectionClosed)
    }

    async fn request_ack(&mut self, req: &IpcRequest, op: &str) -> Result<String> {
        match self.request(req).await? {
            IpcResponse::Ack {
                accepted: true,
                detail,
            } => Ok(detail.unwrap_or_else(|| "ok".to_string())),
            IpcResponse::Ack {
                accepted: false,
                detail,
            } => Err(IpcError::Remote {
                code: "rejected".into(),
                message: detail.unwrap_or_else(|| format!("{op} rejected")),
            }),
            IpcResponse::Error { code, message } => Err(IpcError::Remote { code, message }),
            other => Err(IpcError::InvalidConfig(format!(
                "unexpected response to {op}: {other:?}"
            ))),
        }
    }

    pub async fn ping(&mut self) -> Result<bool> {
        match self.request(&IpcRequest::Ping).await? {
            IpcResponse::Pong { continuum_idle } => Ok(continuum_idle),
            IpcResponse::Error { code, message } => Err(IpcError::Remote { code, message }),
            other => Err(IpcError::InvalidConfig(format!(
                "unexpected response to Ping: {other:?}"
            ))),
        }
    }

    pub async fn infer(&mut self, mut req: InferRequest) -> Result<InferResponse> {
        req.no_hooks = true;
        match self.request(&IpcRequest::Infer(req)).await? {
            IpcResponse::Infer(resp) => Ok(resp),
            IpcResponse::Error { code, message } => {
                Err(IpcError::InferFailed(format!("{code}: {message}")))
            }
            other => Err(IpcError::InvalidConfig(format!(
                "unexpected response to Infer: {other:?}"
            ))),
        }
    }

    pub async fn steer(&mut self, message: impl Into<String>) -> Result<()> {
        self.request_ack(
            &IpcRequest::Steer {
                message: message.into(),
            },
            "Steer",
        )
        .await
        .map(|_| ())
    }

    pub async fn follow_up(&mut self, message: impl Into<String>) -> Result<()> {
        self.request_ack(
            &IpcRequest::FollowUp {
                message: message.into(),
            },
            "FollowUp",
        )
        .await
        .map(|_| ())
    }

    pub async fn client_attach(
        &mut self,
        last_seen_event_id: Option<u64>,
    ) -> Result<EventReplay> {
        match self
            .request(&IpcRequest::ClientAttach {
                last_seen_event_id,
            })
            .await?
        {
            IpcResponse::AttachReplay {
                events,
                latest_event_id,
                gap_detected,
            } => Ok(EventReplay {
                events,
                latest_event_id,
                gap_detected,
            }),
            IpcResponse::Error { code, message } => Err(IpcError::Remote { code, message }),
            other => Err(IpcError::InvalidConfig(format!(
                "unexpected response to ClientAttach: {other:?}"
            ))),
        }
    }

    pub async fn client_detach(&mut self) -> Result<()> {
        self.request_ack(&IpcRequest::ClientDetach, "ClientDetach")
            .await
            .map(|_| ())
    }

    pub async fn submit_prompt(
        &mut self,
        source: impl Into<String>,
        mode: SubmitQueueMode,
        message: impl Into<String>,
        model_alias: Option<String>,
    ) -> Result<String> {
        self.request_ack(
            &IpcRequest::SubmitPrompt {
                source: source.into(),
                mode,
                message: message.into(),
                model_alias,
            },
            "SubmitPrompt",
        )
        .await
    }

    pub async fn clean(&mut self) -> Result<CleanReport> {
        match self.request(&IpcRequest::Clean).await? {
            IpcResponse::Clean(report) => Ok(report),
            IpcResponse::Error { code, message } => Err(IpcError::Remote { code, message }),
            other => Err(IpcError::InvalidConfig(format!(
                "unexpected response to Clean: {other:?}"
            ))),
        }
    }

    pub async fn shard_mount(
        &mut self,
        shard: ShardId,
        mount_name: Option<String>,
        pinned: bool,
    ) -> Result<String> {
        self.request_ack(
            &IpcRequest::ShardMount {
                shard,
                mount_name,
                pinned,
            },
            "ShardMount",
        )
        .await
    }

    pub async fn shard_unmount(&mut self, target: impl Into<String>) -> Result<String> {
        self.request_ack(
            &IpcRequest::ShardUnmount {
                target: target.into(),
            },
            "ShardUnmount",
        )
        .await
    }

    pub async fn shard_refresh(&mut self, target: Option<String>) -> Result<String> {
        self.request_ack(&IpcRequest::ShardRefresh { target }, "ShardRefresh")
            .await
    }

    pub async fn shard_list(&mut self) -> Result<Vec<IpcShardSummary>> {
        match self.request(&IpcRequest::ShardList).await? {
            IpcResponse::ShardList { shards } => Ok(shards),
            IpcResponse::Error { code, message } => Err(IpcError::Remote { code, message }),
            other => Err(IpcError::InvalidConfig(format!(
                "unexpected response to ShardList: {other:?}"
            ))),
        }
    }

    pub async fn status(&mut self) -> Result<DaemonStatusSnapshot> {
        match self.request(&IpcRequest::Status).await? {
            IpcResponse::Status(status) => Ok(status),
            IpcResponse::Error { code, message } => Err(IpcError::Remote { code, message }),
            other => Err(IpcError::InvalidConfig(format!(
                "unexpected response to Status: {other:?}"
            ))),
        }
    }

    pub async fn resolve_approval(
        &mut self,
        id: impl Into<String>,
        approve: bool,
        note: Option<String>,
    ) -> Result<String> {
        self.request_ack(
            &IpcRequest::ResolveApproval {
                id: id.into(),
                approve,
                note,
            },
            "ResolveApproval",
        )
        .await
    }

    pub async fn intention_add(&mut self, intention: Intention) -> Result<String> {
        self.request_ack(&IpcRequest::IntentionAdd { intention }, "IntentionAdd")
            .await
    }

    pub async fn intention_list(&mut self) -> Result<Vec<Intention>> {
        match self.request(&IpcRequest::IntentionList).await? {
            IpcResponse::IntentionList { intentions } => Ok(intentions),
            IpcResponse::Error { code, message } => Err(IpcError::Remote { code, message }),
            other => Err(IpcError::InvalidConfig(format!(
                "unexpected response to IntentionList: {other:?}"
            ))),
        }
    }

    pub async fn intention_cancel(&mut self, id: impl Into<String>) -> Result<String> {
        self.request_ack(
            &IpcRequest::IntentionCancel { id: id.into() },
            "IntentionCancel",
        )
        .await
    }

    pub async fn stream_snapshot(&mut self) -> Result<StreamSnapshotData> {
        match self.request(&IpcRequest::StreamSnapshot).await? {
            IpcResponse::StreamSnapshot(data) => Ok(data),
            IpcResponse::Error { code, message } => Err(IpcError::Remote { code, message }),
            other => Err(IpcError::InvalidConfig(format!(
                "unexpected response to StreamSnapshot: {other:?}"
            ))),
        }
    }

    pub async fn shutdown_daemon(&mut self) -> Result<()> {
        self.request_ack(&IpcRequest::Shutdown, "Shutdown")
            .await
            .map(|_| ())
    }
}

async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    msg: &T,
    max_frame_bytes: usize,
) -> Result<()> {
    let payload = serde_json::to_vec(msg)?;
    if payload.len() > max_frame_bytes {
        return Err(IpcError::FrameTooLarge {
            size: payload.len(),
            max: max_frame_bytes,
        });
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| IpcError::FrameTooLarge {
        size: payload.len(),
        max: max_frame_bytes,
    })?;
    writer.write_all(&len_u32.to_be_bytes()).await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
}

async fn read_frame<R: AsyncRead + Unpin, T: DeserializeOwned>(
    reader: &mut R,
    max_frame_bytes: usize,
) -> Result<Option<T>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(IpcError::Io(err)),
    }

    let len = u32::from_be_bytes(len_buf) as usize;
    if len > max_frame_bytes {
        return Err(IpcError::FrameTooLarge {
            size: len,
            max: max_frame_bytes,
        });
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    let parsed = serde_json::from_slice::<T>(&payload)?;
    Ok(Some(parsed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct MockInferHandler {
        calls: AtomicUsize,
    }

    impl MockInferHandler {
        fn new() -> Self {
            Self {
                calls: AtomicUsize::new(0),
            }
        }
    }

    impl InferHandler for MockInferHandler {
        fn infer<'a>(&'a self, req: InferRequest) -> InferFuture<'a> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::AcqRel);
                Ok(InferResponse {
                    model: req.model_alias,
                    output_text: format!("headless: {}", req.prompt),
                    json_output: req
                        .json_mode
                        .then(|| serde_json::json!({ "ok": true, "no_hooks": req.no_hooks })),
                    usage: UsageReport {
                        input_tokens: 12,
                        cached_input_tokens: 0,
                        cache_write_tokens: 0,
                        output_tokens: 6,
                        reasoning_tokens: 0,
                        latency_ms: 4,
                    },
                    no_hooks_enforced: req.no_hooks,
                })
            })
        }
    }

    #[test]
    fn daemon_lock_enforces_exclusivity_and_preserves_holder_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("run/daemon.lock");
        let sock_path = dir.path().join("run/daemon.sock");

        let lock1 = DaemonLock::acquire(&lock_path, &sock_path).unwrap();
        assert_eq!(lock1.info().pid, std::process::id());
        assert_eq!(lock1.info().socket_path, sock_path);

        // Second acquisition while first lock is held MUST fail cleanly without overwriting lock file.
        let err = DaemonLock::acquire(&lock_path, dir.path().join("run/other.sock")).unwrap_err();
        match err {
            IpcError::AlreadyRunning {
                lock_path: err_path,
                holder_detail,
            } => {
                assert_eq!(err_path, lock_path);
                assert!(holder_detail.contains(&std::process::id().to_string()));
            }
            other => panic!("expected AlreadyRunning, got {other:?}"),
        }

        let persisted: DaemonLockInfo =
            serde_json::from_str(&fs::read_to_string(&lock_path).unwrap()).unwrap();
        assert_eq!(persisted.socket_path, sock_path);

        drop(lock1);
        let lock2 = DaemonLock::acquire(&lock_path, &sock_path).unwrap();
        assert_eq!(lock2.info().pid, std::process::id());
    }

    #[tokio::test]
    async fn unix_ipc_enforces_0600_peer_cred_and_lock_free_infer_while_turn_mutex_held() {
        let dir = tempfile::tempdir().unwrap();
        let sock_dir = dir.path().join("ipc");
        let sock_path = sock_dir.join("agathodaemond.sock");

        let state = Arc::new(ContinuumIpcState::new(32));
        state.set_continuum_idle(false);
        let handler = Arc::new(MockInferHandler::new());

        let server = UnixIpcServer::bind(
            IpcServerConfig::new(&sock_path),
            Arc::clone(&state),
            handler.clone(),
        )
        .await
        .unwrap();

        // Check 0700 parent directory and 0600 socket permissions.
        let dir_mode = fs::metadata(&sock_dir).unwrap().permissions().mode() & 0o777;
        let sock_mode = fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(sock_mode, 0o600);

        // Hold a mock turn_mutex across the Infer IPC round-trip to prove zero deadlock!
        let turn_mutex = Arc::new(tokio::sync::Mutex::new(()));
        let _turn_guard = turn_mutex.lock().await;

        let mut client = UnixIpcClient::connect(&sock_path).await.unwrap();
        assert!(!client.ping().await.unwrap());

        let infer_resp = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client.infer(InferRequest {
                model_alias: "local-fast".into(),
                system_prompt: Some("classify".into()),
                prompt: "ping".into(),
                json_mode: true,
                no_hooks: false, // Server unconditionally enforces no_hooks=true.
                max_output_tokens: Some(128),
                temperature: Some(0.0),
            }),
        )
        .await
        .expect("lock-free Infer must not deadlock while turn_mutex is held")
        .unwrap();

        assert!(infer_resp.no_hooks_enforced);
        assert_eq!(infer_resp.output_text, "headless: ping");
        assert_eq!(handler.calls.load(Ordering::Acquire), 1);

        server.shutdown().await;

        // Verify SO_PEERCRED UID rejection when peer UID != expected_uid.
        let denied_sock = dir.path().join("ipc_denied/agathodaemond.sock");
        let wrong_uid = current_uid().unwrap().saturating_add(1);
        let denied_server = UnixIpcServer::bind(
            IpcServerConfig::new(&denied_sock).with_expected_uid(wrong_uid),
            Arc::clone(&state),
            handler.clone(),
        )
        .await
        .unwrap();

        let mut unauthorized_client = UnixIpcClient::connect(&denied_sock).await.unwrap();
        let res = unauthorized_client.ping().await;
        assert!(res.is_err(), "mismatched UID peer must be dropped immediately");
        assert_eq!(handler.calls.load(Ordering::Acquire), 1);

        denied_server.shutdown().await;
    }

    #[tokio::test]
    async fn steering_queue_separates_steer_from_follow_up_over_ipc() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("sock/agd.sock");
        let state = Arc::new(ContinuumIpcState::new(16));
        let handler = Arc::new(MockInferHandler::new());

        let server = UnixIpcServer::bind(
            IpcServerConfig::new(&sock_path),
            Arc::clone(&state),
            handler,
        )
        .await
        .unwrap();

        let mut client = UnixIpcClient::connect(&sock_path).await.unwrap();
        client.follow_up("run benchmark after turn").await.unwrap();
        client.steer("stop reading tests, fix parser").await.unwrap();
        client.follow_up("second follow up").await.unwrap();

        // Between tool calls, only take_steer() is consulted and never pops followUp!
        assert_eq!(
            state.steering.take_steer().as_deref(),
            Some("stop reading tests, fix parser")
        );
        assert_eq!(state.steering.take_steer(), None);

        // After the active turn loop completes, followUps drain in FIFO order.
        assert_eq!(
            state.steering.pop_follow_up().as_deref(),
            Some("run benchmark after turn")
        );
        assert_eq!(
            state.steering.pop_follow_up().as_deref(),
            Some("second follow up")
        );
        assert_eq!(state.steering.pop_follow_up(), None);

        server.shutdown().await;
    }

    #[tokio::test]
    async fn client_detach_is_noop_and_ring_buffer_replays_on_reattach() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("sock/replay.sock");
        let state = Arc::new(ContinuumIpcState::new(3));
        state.set_continuum_idle(false);
        let handler = Arc::new(MockInferHandler::new());

        let server = UnixIpcServer::bind(
            IpcServerConfig::new(&sock_path),
            Arc::clone(&state),
            handler,
        )
        .await
        .unwrap();

        let e1 = state
            .events
            .push(TurnEventKind::TurnStarted { exchange_seq: 1 });
        let e2 = state.events.push(TurnEventKind::TextDelta {
            text: "hello".into(),
        });
        assert_eq!(e1.event_id, 1);
        assert_eq!(e2.event_id, 2);

        let mut client1 = UnixIpcClient::connect(&sock_path).await.unwrap();
        let first_attach = client1.client_attach(None).await.unwrap();
        assert_eq!(first_attach.events.len(), 2);
        assert!(!first_attach.gap_detected);

        // ClientDetach MUST NOT trigger Sleep or flip Continuum idle state.
        client1.client_detach().await.unwrap();
        drop(client1);
        assert!(!state.is_continuum_idle());
        assert_eq!(state.detach_count(), 1);
        assert_eq!(state.sleep_triggers(), 0);

        // Emit more events while detached (exceeding capacity=3 to test gap detection too).
        let e3 = state.events.push(TurnEventKind::ToolCallStarted {
            tool_call_id: "tc1".into(),
            tool_name: "bash".into(),
        });
        let e4 = state.events.push(TurnEventKind::ToolCallFinished {
            tool_call_id: "tc1".into(),
            is_error: false,
        });

        let mut client2 = UnixIpcClient::connect(&sock_path).await.unwrap();
        // Reconnecting with last_seen = e2 (id=2): retained buffer holds [2, 3, 4], so no gap!
        let seamless_replay = client2.client_attach(Some(e2.event_id)).await.unwrap();
        assert!(!seamless_replay.gap_detected);
        assert_eq!(seamless_replay.events.len(), 2);
        assert_eq!(seamless_replay.events[0].event_id, e3.event_id);
        assert_eq!(seamless_replay.events[1].event_id, e4.event_id);

        // Pushing two more events evicts e2 and e3, leaving [4, 5, 6].
        let _e5 = state.events.push(TurnEventKind::TextDelta {
            text: "done".into(),
        });
        let e6 = state.events.push(TurnEventKind::TurnFinished {
            outcome: TurnOutcome::Completed,
        });

        // Reconnecting with stale last_seen=1 sees gap_detected=true and replays [4, 5, 6].
        let gapped_replay = client2.client_attach(Some(e1.event_id)).await.unwrap();
        assert!(gapped_replay.gap_detected);
        assert_eq!(gapped_replay.latest_event_id, Some(e6.event_id));
        assert_eq!(
            gapped_replay
                .events
                .iter()
                .map(|e| e.event_id)
                .collect::<Vec<_>>(),
            vec![4, 5, 6]
        );

        server.shutdown().await;
    }

    struct MockControlHandler {
        state: Arc<ContinuumIpcState>,
        calls: AtomicUsize,
        shutdown_called: AtomicBool,
    }

    impl MockControlHandler {
        fn new(state: Arc<ContinuumIpcState>) -> Self {
            Self {
                state,
                calls: AtomicUsize::new(0),
                shutdown_called: AtomicBool::new(false),
            }
        }
    }

    impl ControlHandler for MockControlHandler {
        fn handle<'a>(&'a self, req: IpcRequest) -> ControlFuture<'a> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::AcqRel);
                match req {
                    IpcRequest::SubmitPrompt {
                        source,
                        mode,
                        message,
                        ..
                    } => Ok(IpcResponse::Ack {
                        accepted: true,
                        detail: Some(format!("submitted:{source}:{mode:?}:{message}")),
                    }),
                    IpcRequest::Clean => Ok(IpcResponse::Clean(CleanReport {
                        unmounted_external: vec!["feed".to_string()],
                        effective_taint: TaintLevel::TrustedUser,
                        rebased: true,
                    })),
                    IpcRequest::ShardMount {
                        shard,
                        mount_name,
                        pinned,
                    } => Ok(IpcResponse::Ack {
                        accepted: true,
                        detail: Some(format!(
                            "mounted:{}:{}:{pinned}",
                            mount_name.unwrap_or_else(|| "auto".into()),
                            shard.slug()
                        )),
                    }),
                    IpcRequest::ShardUnmount { target } => Ok(IpcResponse::Ack {
                        accepted: true,
                        detail: Some(format!("unmounted:{target}")),
                    }),
                    IpcRequest::ShardRefresh { target } => Ok(IpcResponse::Ack {
                        accepted: true,
                        detail: Some(format!(
                            "refreshed:{}",
                            target.unwrap_or_else(|| "all".into())
                        )),
                    }),
                    IpcRequest::ShardList => Ok(IpcResponse::ShardList {
                        shards: vec![IpcShardSummary {
                            mount_name: "proj".to_string(),
                            shard: ShardId::Project("abc".into()),
                            pinned_time: 4,
                            pinned: true,
                            stale: false,
                            taint: TaintLevel::LocalRepo,
                        }],
                    }),
                    IpcRequest::Status => Ok(IpcResponse::Status(DaemonStatusSnapshot {
                        continuum_idle: self.state.is_continuum_idle(),
                        active_model: "local".to_string(),
                        effective_taint: TaintLevel::LocalRepo,
                        kv_cache_hit_pct: 88.5,
                        total_billed_usd: 0.25,
                        total_usage: UsageReport::default(),
                        llm_calls: 0,
                        active_workers: 2,
                        pending_approvals: vec![PendingApproval {
                            id: "apr-000001".to_string(),
                            category: agd_core::policy::ActionCategory::DesktopInput,
                            target: "button".to_string(),
                            reason: "confirm".to_string(),
                            taint: TaintLevel::TrustedUser,
                            requested_ms: 42,
                        }],
                        queued_steers: self.state.steering.steer_len(),
                        queued_follow_ups: self.state.steering.follow_up_len(),
                        shards: Vec::new(),
                        intentions_count: 1,
                        sleep_triggers: self.state.sleep_triggers(),
                    })),
                    IpcRequest::ResolveApproval { id, approve, note } => Ok(IpcResponse::Ack {
                        accepted: true,
                        detail: Some(format!("resolved:{id}:{approve}:{note:?}")),
                    }),
                    IpcRequest::IntentionAdd { intention } => Ok(IpcResponse::Ack {
                        accepted: true,
                        detail: Some(format!("added:{}", intention.id)),
                    }),
                    IpcRequest::IntentionList => Ok(IpcResponse::IntentionList {
                        intentions: vec![Intention::once("i1", "check", 100, 10)],
                    }),
                    IpcRequest::IntentionCancel { id } => Ok(IpcResponse::Ack {
                        accepted: true,
                        detail: Some(format!("cancelled:{id}")),
                    }),
                    IpcRequest::StreamSnapshot => Ok(IpcResponse::StreamSnapshot(StreamSnapshotData {
                        committed_lines: vec!["User: hi".to_string()],
                        provisional_buffer: "working".to_string(),
                        status: DaemonStatusSnapshot {
                            continuum_idle: false,
                            active_model: "local".to_string(),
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
                        },
                        latest_event_id: Some(3),
                    })),
                    IpcRequest::Shutdown => {
                        self.shutdown_called.store(true, Ordering::Release);
                        Ok(IpcResponse::Ack {
                            accepted: true,
                            detail: Some("shutting down".to_string()),
                        })
                    }
                    other => Ok(IpcResponse::Error {
                        code: "unsupported".into(),
                        message: format!("unexpected: {other:?}"),
                    }),
                }
            })
        }
    }

    #[tokio::test]
    async fn unified_control_handler_roundtrips_all_control_operations() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Server bound without ControlHandler rejects control requests gracefully.
        let basic_sock = dir.path().join("sock/basic.sock");
        let basic_state = Arc::new(ContinuumIpcState::new(8));
        let infer_handler = Arc::new(MockInferHandler::new());
        let basic_server = UnixIpcServer::bind(
            IpcServerConfig::new(&basic_sock),
            Arc::clone(&basic_state),
            infer_handler.clone(),
        )
        .await
        .unwrap();
        let mut basic_client = UnixIpcClient::connect(&basic_sock).await.unwrap();
        let err = basic_client.status().await.unwrap_err();
        assert!(matches!(err, IpcError::Remote { ref code, .. } if code == "unsupported"));
        drop(basic_client);
        basic_server.shutdown().await;

        // 2. Server bound with ControlHandler handles all control variants + lock-free Infer.
        let ctrl_sock = dir.path().join("sock/ctrl.sock");
        let ctrl_state = Arc::new(ContinuumIpcState::new(16));
        let control = Arc::new(MockControlHandler::new(Arc::clone(&ctrl_state)));
        let server = UnixIpcServer::bind_with_control(
            IpcServerConfig::new(&ctrl_sock),
            Arc::clone(&ctrl_state),
            infer_handler,
            control.clone(),
        )
        .await
        .unwrap();

        let mut client = UnixIpcClient::connect(&ctrl_sock).await.unwrap();
        let submit_detail = client
            .submit_prompt("cli", SubmitQueueMode::StartOrSteer, "hello", Some("sonnet".into()))
            .await
            .unwrap();
        assert!(submit_detail.contains("submitted:cli"));

        let clean = client.clean().await.unwrap();
        assert!(clean.rebased);
        assert_eq!(clean.unmounted_external, vec!["feed".to_string()]);

        let m = client
            .shard_mount(ShardId::Project("repo".into()), Some("p".into()), true)
            .await
            .unwrap();
        assert!(m.contains("mounted:p:project:repo:true"));
        assert_eq!(client.shard_list().await.unwrap().len(), 1);
        assert!(client.shard_refresh(Some("p".into())).await.unwrap().contains("refreshed:p"));
        assert!(client.shard_unmount("p").await.unwrap().contains("unmounted:p"));

        let status = client.status().await.unwrap();
        assert_eq!(status.active_workers, 2);
        assert_eq!(status.pending_approvals.len(), 1);
        assert!(
            client
                .resolve_approval("apr-000001", true, Some("ok".into()))
                .await
                .unwrap()
                .contains("resolved:apr-000001:true")
        );

        let add = client
            .intention_add(Intention::once("cron1", "ping", 100, 10))
            .await
            .unwrap();
        assert_eq!(add, "added:cron1");
        assert_eq!(client.intention_list().await.unwrap().len(), 1);
        assert_eq!(
            client.intention_cancel("cron1").await.unwrap(),
            "cancelled:cron1"
        );

        let snap = client.stream_snapshot().await.unwrap();
        assert_eq!(snap.provisional_buffer, "working");
        assert_eq!(snap.latest_event_id, Some(3));

        client.shutdown_daemon().await.unwrap();
        assert!(control.shutdown_called.load(Ordering::Acquire));
        assert_eq!(control.calls.load(Ordering::Acquire), 13);

        // Lock-free Infer still works directly alongside ControlHandler without touching it.
        let infer_resp = client
            .infer(InferRequest {
                model_alias: "local".into(),
                system_prompt: None,
                prompt: "side".into(),
                json_mode: false,
                no_hooks: true,
                max_output_tokens: Some(32),
                temperature: None,
            })
            .await
            .unwrap();
        assert_eq!(infer_resp.output_text, "headless: side");
        assert_eq!(control.calls.load(Ordering::Acquire), 13);

        drop(client);
        server.shutdown().await;
    }
}
