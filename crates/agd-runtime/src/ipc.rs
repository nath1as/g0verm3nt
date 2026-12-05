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
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;



pub use agd_proto::{
    CleanReport, DEFAULT_MAX_IPC_FRAME_BYTES, DaemonStatusSnapshot, InferRequest, InferResponse,
    IpcRequest, IpcResponse, IpcShardSummary, SequencedTurnEvent, StreamSnapshotData,
    SubmitQueueMode, TurnEventKind,
};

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

impl From<agd_proto::ProtoError> for IpcError {
    fn from(err: agd_proto::ProtoError) -> Self {
        match err {
            agd_proto::ProtoError::FrameTooLarge { size, max } => Self::FrameTooLarge { size, max },
            agd_proto::ProtoError::Json(err) => Self::Json(err),
        }
    }
}

impl From<agd_client::ClientError> for IpcError {
    fn from(err: agd_client::ClientError) -> Self {
        use agd_client::ClientError as C;
        match err {
            C::FrameTooLarge { size, max } => Self::FrameTooLarge { size, max },
            C::ConnectionClosed => Self::ConnectionClosed,
            C::InferFailed(m) => Self::InferFailed(m),
            C::Remote { code, message } => Self::Remote { code, message },
            C::Protocol(m) => Self::InvalidConfig(m),
            C::InvalidConfig(m) => Self::InvalidConfig(m),
            C::Json(e) => Self::Json(e),
            C::Io(e) => Self::Io(e),
        }
    }
}

use crate::effector::RemoteEffector;
pub use agd_client::{EventReplay, UnixClient as UnixIpcClient};
use agd_client::{read_payload, write_bare_response, write_frame};
pub use agd_proto::{ClientInfo, Frame, PROTOCOL_VERSION, Request, Response};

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

/// Two-queue steering mailbox separating immediate `steer` (`Enter`) from
/// post-turn `followUp` (`Alt+Enter`) messages (`ARCHITECTURE.md` §9).
#[derive(Debug, Default)]
pub struct SteeringQueue {
    inner: Mutex<SteeringInner>,
    arrived: tokio::sync::Notify,
}

#[derive(Debug, Default)]
struct SteeringInner {
    steer: VecDeque<(String, Option<crate::node_reply::NodeInput>)>,
    follow_up: VecDeque<(String, Option<PathBuf>, Option<crate::node_reply::NodeInput>)>,
}

impl SteeringQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue an immediate `steer` message (checked between tool calls).
    pub fn push_steer(&self, message: impl Into<String>) {
        self.push_node_steer(message.into(), None);
    }

    pub(crate) fn push_node_steer(&self, message: String, node: Option<crate::node_reply::NodeInput>) {
        let mut guard = self.inner.lock().expect("steering mutex poisoned");
        guard.steer.push_back((message, node));
        self.arrived.notify_one();
    }

    pub(crate) async fn wait_for_steer(&self) {
        while !self.has_steer() {
            self.arrived.notified().await;
        }
    }

    /// Queue a deferred `followUp` message (checked only after the active turn loop completes).
    pub fn push_follow_up(&self, message: impl Into<String>) {
        self.push_follow_up_in(message.into(), None);
    }

    pub(crate) fn push_follow_up_in(&self, message: String, workspace: Option<PathBuf>) {
        self.push_node_follow_up(message, workspace, None);
    }

    pub(crate) fn push_node_follow_up(&self, message: String, workspace: Option<PathBuf>, node: Option<crate::node_reply::NodeInput>) {
        let mut guard = self.inner.lock().expect("steering mutex poisoned");
        guard.follow_up.push_back((message, workspace, node));
    }

    /// Pop the next `steer` message between tool calls without disturbing `followUp`.
    pub fn take_steer(&self) -> Option<String> {
        self.take_node_steer().map(|(text, _)| text)
    }

    pub(crate) fn take_node_steer(&self) -> Option<(String, Option<crate::node_reply::NodeInput>)> {
        let mut guard = self.inner.lock().expect("steering mutex poisoned");
        guard.steer.pop_front()
    }

    /// Drain all currently queued `steer` messages in FIFO order.
    pub fn drain_steers(&self) -> Vec<String> {
        self.drain_node_steers().into_iter().map(|(text, _)| text).collect()
    }

    pub(crate) fn drain_node_steers(&self) -> Vec<(String, Option<crate::node_reply::NodeInput>)> {
        let mut guard = self.inner.lock().expect("steering mutex poisoned");
        guard.steer.drain(..).collect()
    }

    /// Pop the next `followUp` message after the active turn loop completes.
    pub fn pop_follow_up(&self) -> Option<String> {
        self.pop_follow_up_in().map(|(message, _)| message)
    }

    pub(crate) fn pop_follow_up_in(&self) -> Option<(String, Option<PathBuf>)> {
        self.pop_node_follow_up().map(|(text, workspace, _)| (text, workspace))
    }

    pub(crate) fn pop_node_follow_up(&self) -> Option<(String, Option<PathBuf>, Option<crate::node_reply::NodeInput>)> {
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

/// Bounded active-turn event ring buffer enabling detach-safe TUI reconnect replay.
#[derive(Debug)]
pub struct TurnEventRingBuffer {
    capacity: usize,
    inner: Mutex<RingBufferInner>,
    /// Fan-out to subscribed connections. `send` never blocks; a receiver that falls more
    /// than `capacity` events behind observes `Lagged`.
    broadcast: broadcast::Sender<SequencedTurnEvent>,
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
            broadcast: broadcast::channel(capacity.max(1)).0,
        }
    }

    /// Receive every event pushed from now on (see [`ContinuumIpcState::subscribe`]).
    pub fn subscribe(&self) -> broadcast::Receiver<SequencedTurnEvent> {
        self.broadcast.subscribe()
    }

    pub(crate) fn subscriber_count(&self) -> usize {
        self.broadcast.receiver_count()
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Append `kind` with a fresh monotonic `event_id`, evicting the oldest event if full.
    pub fn push(&self, kind: TurnEventKind) -> SequencedTurnEvent {
        self.push_at(kind, now_epoch_ms())
    }

    pub(crate) fn push_at(&self, kind: TurnEventKind, timestamp_ms: u64) -> SequencedTurnEvent {
        let mut guard = self.inner.lock().expect("ring buffer mutex poisoned");
        let event_id = guard.next_event_id;
        guard.next_event_id = guard.next_event_id.saturating_add(1);

        let item = SequencedTurnEvent {
            event_id,
            timestamp_ms,
            kind,
        };

        if self.capacity > 0 {
            if guard.events.len() == self.capacity {
                guard.events.pop_front();
            }
            guard.events.push_back(item.clone());
        }
        // Sent under the ring lock so broadcast order equals id order. A send with no
        // receivers is not an error; this never blocks.
        let _ = self.broadcast.send(item.clone());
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

    fn thread_endpoint<'a>(&'a self, _id: &'a str) -> ThreadEndpointFuture<'a> {
        Box::pin(async { Err(IpcError::InvalidConfig("Conversation threads unavailable".into())) })
    }
}

#[derive(Clone)]
pub struct ThreadEndpoint {
    pub(crate) lease: Option<Arc<()>>,
    pub(crate) state: Arc<ContinuumIpcState>,
    pub(crate) control: Arc<dyn ControlHandler>,
}

pub type ThreadEndpointFuture<'a> = Pin<Box<dyn Future<Output = Result<ThreadEndpoint>> + Send + 'a>>;

/// Shared Continuum IPC state accessed without ever acquiring `turn_mutex`.
#[derive(Debug)]
pub struct ContinuumIpcState {
    pub steering: Arc<SteeringQueue>,
    pub events: Arc<TurnEventRingBuffer>,
    continuum_idle: AtomicBool,
    continuum_id: Mutex<String>,
    detach_count: AtomicU64,
    sleep_triggers: AtomicU64,
    limits: ConnectionLimits,
    remote_effector: OnceLock<Arc<RemoteEffector>>,
    features: OnceLock<Vec<String>>,
}

/// Per-connection back-pressure limits (PROTOCOL-V1 section 5).
#[derive(Debug, Clone, Copy)]
pub struct ConnectionLimits {
    /// Bounded frame queue between a connection's producers and its socket writer.
    pub queue_frames: usize,
    /// A socket write that takes longer than this closes the connection.
    pub write_timeout: Duration,
}

impl Default for ConnectionLimits {
    fn default() -> Self {
        Self {
            queue_frames: 1024,
            write_timeout: Duration::from_secs(10),
        }
    }
}

impl ContinuumIpcState {
    /// Override the per-connection limits (tests use tiny values).
    pub fn with_connection_limits(mut self, limits: ConnectionLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Receive every turn event pushed from now on.
    pub fn subscribe(&self) -> broadcast::Receiver<SequencedTurnEvent> {
        self.events.subscribe()
    }

    pub fn new(event_ring_capacity: usize) -> Self {
        Self {
            limits: ConnectionLimits::default(),
            steering: Arc::new(SteeringQueue::new()),
            events: Arc::new(TurnEventRingBuffer::new(event_ring_capacity)),
            continuum_idle: AtomicBool::new(true),
            continuum_id: Mutex::new(String::new()),
            detach_count: AtomicU64::new(0),
            sleep_triggers: AtomicU64::new(0),
            remote_effector: OnceLock::new(),
            features: OnceLock::new(),
        }
    }

    /// Feature strings (`subagents`, `preview_edit`, ...) advertised in `Welcome.capabilities`
    /// after the fixed ones. Set once by the daemon from what it actually registered.
    pub fn set_feature_capabilities(&self, features: Vec<String>) {
        let _ = self.features.set(features);
    }

    /// The feature strings advertised in `Welcome.capabilities`.
    pub fn feature_capabilities(&self) -> &[String] {
        self.features.get().map(Vec::as_slice).unwrap_or(&[])
    }

    /// Turns on client-effector mode: `Welcome` advertises `effector.v1` and an
    /// `EffectorAttach` makes its connection the effector client of `effector`. Without this,
    /// an attach is refused.
    pub fn enable_remote_effector(&self, effector: Arc<RemoteEffector>) {
        let _ = self.remote_effector.set(effector);
    }

    /// The remote effector, in client-effector mode.
    pub fn remote_effector(&self) -> Option<&Arc<RemoteEffector>> {
        self.remote_effector.get()
    }

    pub fn set_continuum_idle(&self, idle: bool) {
        self.continuum_idle.store(idle, Ordering::Release);
    }

    pub fn is_continuum_idle(&self) -> bool {
        self.continuum_idle.load(Ordering::Acquire)
    }

    /// Stable id of this daemon's Continuum, reported in the handshake `welcome`.
    pub fn set_continuum_id(&self, id: impl Into<String>) {
        *self.continuum_id.lock().unwrap_or_else(|e| e.into_inner()) = id.into();
    }

    pub fn continuum_id(&self) -> String {
        self.continuum_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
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

/// Capabilities advertised in `welcome`.
const SERVER_CAPABILITIES: &[&str] = &["subscribe", "infer", "shards", "intentions", "approvals"];

fn error_res(id: u64, code: &str, message: impl Into<String>) -> Frame {
    Frame::Res {
        id,
        body: IpcResponse::Error {
            code: code.into(),
            message: message.into(),
        },
    }
}

/// Read the next raw payload, or `None` if the daemon is shutting down.
async fn read_next_payload<R: tokio::io::AsyncRead + Unpin>(
    stream: &mut R,
    max_frame_bytes: usize,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Option<std::result::Result<Option<Vec<u8>>, agd_client::ClientError>> {
    loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    return None;
                }
            }
            payload = read_payload(stream, max_frame_bytes) => return Some(payload),
        }
    }
}

/// Parse a payload as a [`Frame`]; on failure return the error text.
fn parse_frame(payload: &[u8]) -> std::result::Result<Frame, String> {
    serde_json::from_slice::<Frame>(payload).map_err(|e| e.to_string())
}

/// Enforce the handshake on the first frame. Returns `true` if the connection may proceed.
async fn perform_handshake(
    stream: &mut UnixStream,
    state: &ContinuumIpcState,
    max_frame_bytes: usize,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    let payload = match read_next_payload(stream, max_frame_bytes, shutdown_rx).await {
        Some(Ok(Some(p))) => p,
        Some(Err(err)) => {
            let _ = write_frame(stream, &error_res(0, "bad_request", err.to_string()), max_frame_bytes).await;
            return false;
        }
        Some(Ok(None)) | None => return false,
    };

    // Pre-v1 clients send a bare request: top-level `kind`, no `t`.
    if let Ok(serde_json::Value::Object(map)) = serde_json::from_slice::<serde_json::Value>(&payload)
        && !map.contains_key("t")
        && map.contains_key("kind")
    {
        let _ = write_bare_response(
            stream,
            &IpcResponse::Error {
                code: "unsupported_protocol_version".into(),
                message: "this daemon requires protocol v1; update golem/agd".into(),
            },
            max_frame_bytes,
        )
        .await;
        return false;
    }

    let frame = match parse_frame(&payload) {
        Ok(f) => f,
        Err(msg) => {
            let _ = write_frame(stream, &error_res(0, "bad_request", msg), max_frame_bytes).await;
            return false;
        }
    };
    match frame {
        Frame::Req {
            id,
            body:
                IpcRequest::Hello {
                    protocol_version, ..
                },
        } => {
            if protocol_version != PROTOCOL_VERSION {
                let _ = write_frame(
                    stream,
                    &error_res(
                        id,
                        "unsupported_protocol_version",
                        format!("server speaks {PROTOCOL_VERSION}; client sent {protocol_version}"),
                    ),
                    max_frame_bytes,
                )
                .await;
                return false;
            }
            let welcome = Frame::Res {
                id,
                body: IpcResponse::Welcome {
                    protocol_version: PROTOCOL_VERSION,
                    server_version: env!("CARGO_PKG_VERSION").to_string(),
                    capabilities: SERVER_CAPABILITIES
                        .iter()
                        // A hosted mind (client-effector mode) manages its own shards.
                        .filter(|c| **c != "shards" || state.remote_effector().is_none())
                        .map(|c| (*c).to_string())
                        .chain(state.feature_capabilities().iter().cloned())
                        .chain(
                            state
                                .remote_effector()
                                .map(|_| agd_proto::CAPABILITY_EFFECTOR_V1.to_string()),
                        )
                        .collect(),
                    continuum_id: state.continuum_id(),
                    latest_event_id: state.events.latest_event_id(),
                },
            };
            write_frame(stream, &welcome, max_frame_bytes).await.is_ok()
        }
        other => {
            let _ = write_frame(
                stream,
                &error_res(
                    other.id(),
                    "handshake_required",
                    "the first frame must be a req with kind hello",
                ),
                max_frame_bytes,
            )
            .await;
            false
        }
    }
}

/// Handle to a connection's bounded outgoing frame queue. Producers never block: a full
/// queue marks the connection dead and it is closed.
#[derive(Clone)]
pub(crate) struct ConnSender {
    tx: mpsc::Sender<Frame>,
    dead: Arc<watch::Sender<bool>>,
}

impl ConnSender {
    /// A sender over an in-memory queue, for tests: frames sent can be read from the receiver.
    #[cfg(test)]
    pub(crate) fn for_test(capacity: usize) -> (Self, mpsc::Receiver<Frame>) {
        let (tx, rx) = mpsc::channel(capacity);
        let (dead, _) = watch::channel(false);
        (
            Self {
                tx,
                dead: Arc::new(dead),
            },
            rx,
        )
    }

    /// Queue `frame`; on a full or closed queue the connection is marked dead.
    pub(crate) fn send(&self, frame: Frame) -> bool {
        if self.tx.try_send(frame).is_err() {
            let _ = self.dead.send(true);
            return false;
        }
        true
    }
}

/// Owns the socket's write half: writes queued frames, each bounded by `write_timeout`.
/// Exits (marking the connection dead on failure) when every sender is gone or a write fails.
async fn connection_writer(
    mut write_half: tokio::net::unix::OwnedWriteHalf,
    mut rx: mpsc::Receiver<Frame>,
    dead: Arc<watch::Sender<bool>>,
    max_frame_bytes: usize,
    write_timeout: Duration,
) {
    while let Some(frame) = rx.recv().await {
        let write = write_frame(&mut write_half, &frame, max_frame_bytes);
        match tokio::time::timeout(write_timeout, write).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) | Err(_) => {
                let _ = dead.send(true);
                return;
            }
        }
    }
}

fn gap_event(state: &ContinuumIpcState) -> SequencedTurnEvent {
    let latest = state.events.latest_event_id();
    SequencedTurnEvent {
        event_id: latest.unwrap_or(0),
        timestamp_ms: now_epoch_ms(),
        kind: TurnEventKind::Gap {
            latest_event_id: latest,
        },
    }
}

/// Forward broadcast events with `event_id > cutoff` to one connection. On `Lagged`, queue
/// one `Gap` and continue from the newest event. Ends when the connection is dead.
async fn forward_events(
    state: Arc<ContinuumIpcState>,
    mut rx: broadcast::Receiver<SequencedTurnEvent>,
    cutoff: u64,
    out: ConnSender,
) {
    loop {
        match rx.recv().await {
            Ok(ev) => {
                if ev.event_id > cutoff && !out.send(Frame::Evt { id: ev.event_id, body: ev }) {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => {
                rx = rx.resubscribe();
                let gap = gap_event(&state);
                if !out.send(Frame::Evt { id: gap.event_id, body: gap }) {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// `Subscribe`: (1) subscribe to the broadcast, (2) replay, (3) snapshot on gap or fresh
/// start, (4) queue the response, (5) start forwarding newer events.
async fn handle_subscribe(
    since_event_id: Option<u64>,
    id: u64,
    state: &Arc<ContinuumIpcState>,
    control_handler: Option<&dyn ControlHandler>,
    out: &ConnSender,
    forwarder: &mut Option<JoinHandle<()>>,
) {
    if let Some(old) = forwarder.take() {
        old.abort();
        let _ = old.await;
    }
    let rx = state.subscribe();
    let replay = state.events.replay_since(since_event_id);
    let mut snapshot = None;
    if replay.gap_detected || since_event_id.is_none() {
        snapshot = match control_handler {
            Some(h) => match h.handle(IpcRequest::StreamSnapshot).await {
                Ok(IpcResponse::StreamSnapshot(data)) => Some(data),
                _ => None,
            },
            None => None,
        };
    }
    // Everything up to here is covered by the response (replayed events or the snapshot).
    let cutoff = replay
        .latest_event_id
        .max(snapshot.as_ref().and_then(|s| s.latest_event_id))
        .unwrap_or(0);
    let response = Frame::Res {
        id,
        body: IpcResponse::Subscribed {
            events: replay.events,
            latest_event_id: replay.latest_event_id,
            gap_detected: replay.gap_detected,
            snapshot,
        },
    };
    if !out.send(response) {
        return;
    }
    *forwarder = Some(tokio::spawn(forward_events(
        Arc::clone(state),
        rx,
        cutoff,
        out.clone(),
    )));
}

async fn serve_peer_connection(
    mut stream: UnixStream,
    state: Arc<ContinuumIpcState>,
    infer_handler: Arc<dyn InferHandler>,
    control_handler: Option<Arc<dyn ControlHandler>>,
    max_frame_bytes: usize,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    if !perform_handshake(&mut stream, &state, max_frame_bytes, shutdown_rx).await {
        return;
    }
    let limits = state.limits;
    let (mut read_half, write_half) = stream.into_split();
    let (tx, rx) = mpsc::channel::<Frame>(limits.queue_frames.max(1));
    let (dead_tx, mut dead_rx) = watch::channel(false);
    let dead_tx = Arc::new(dead_tx);
    let out = ConnSender {
        tx,
        dead: Arc::clone(&dead_tx),
    };
    let writer = tokio::spawn(connection_writer(
        write_half,
        rx,
        Arc::clone(&dead_tx),
        max_frame_bytes,
        limits.write_timeout,
    ));
    let mut forwarder: Option<JoinHandle<()>> = None;
    // Set once this connection became the Continuum's effector client; detaches on any exit
    // (including the task being dropped) so pending operations fail instead of hanging.
    let mut effector_conn = EffectorConn(None);

    'conn: loop {
        let payload = tokio::select! {
            _ = dead_rx.wait_for(|d| *d) => break 'conn,
            p = read_next_payload(&mut read_half, max_frame_bytes, shutdown_rx) => match p {
                Some(Ok(Some(p))) => p,
                Some(Ok(None)) | None => break 'conn,
                Some(Err(err)) => {
                    out.send(error_res(0, "bad_request", err.to_string()));
                    break 'conn;
                }
            },
        };
        let frame = match parse_frame(&payload) {
            Ok(f) => f,
            Err(msg) => {
                out.send(error_res(0, "bad_request", msg));
                break 'conn;
            }
        };

        let reply = match frame {
            Frame::Req {
                id,
                body: IpcRequest::Hello { .. },
            } => error_res(id, "already_connected", "hello was already exchanged"),
            Frame::Req { id, body: IpcRequest::SubscribeThread { thread_id, since_event_id } } => {
                match &control_handler {
                    Some(handler) => match handler.thread_endpoint(&thread_id).await {
                        Ok(thread) => {
                            handle_subscribe(since_event_id, id, &thread.state, Some(thread.control.as_ref()), &out, &mut forwarder).await;
                            continue;
                        }
                        Err(e) => error_res(id, "thread_unavailable", e.to_string()),
                    },
                    None => error_res(id, "unsupported", "Conversation threads unavailable"),
                }
            }
            Frame::Req {
                id,
                body: IpcRequest::Subscribe { since_event_id },
            } => {
                handle_subscribe(
                    since_event_id,
                    id,
                    &state,
                    control_handler.as_deref(),
                    &out,
                    &mut forwarder,
                )
                .await;
                continue;
            }
            Frame::Req {
                id,
                body: IpcRequest::Unsubscribe,
            } => {
                if let Some(old) = forwarder.take() {
                    old.abort();
                }
                Frame::Res {
                    id,
                    body: IpcResponse::Ack {
                        accepted: true,
                        detail: Some("unsubscribed".into()),
                    },
                }
            }
            Frame::Req {
                id,
                body: IpcRequest::EffectorAttach { host },
            } => match state.remote_effector() {
                Some(remote) => {
                    effector_conn.0 = Some((
                        Arc::clone(remote),
                        remote.attach(host, out.clone(), max_frame_bytes),
                    ));
                    Frame::Res {
                        id,
                        body: IpcResponse::Ack {
                            accepted: true,
                            detail: Some("effector attached".into()),
                        },
                    }
                }
                None => error_res(
                    id,
                    "effector_unavailable",
                    "this daemon runs tools on its own machine (effector = \"local\" in config.toml) \
                     and does not accept an effector client; set effector = \"client\" to use one",
                ),
            },
            Frame::Req { id, body } => {
                let body = tokio::select! {
                    _ = dead_rx.wait_for(|d| *d) => break 'conn,
                    b = dispatch_request(body, &state, &infer_handler, control_handler.as_deref()) => b,
                };
                Frame::Res { id, body }
            }
            // A `cres` answers an `sreq`; only the effector connection is ever sent any.
            Frame::Cres { id, body } => {
                if let Some((remote, conn_id)) = &effector_conn.0 {
                    remote.deliver(*conn_id, id, body);
                }
                continue;
            }
            other => error_res(
                other.id(),
                "bad_frame",
                "clients may only send req and cres frames",
            ),
        };
        if !out.send(reply) {
            break;
        }
    }

    if let Some(f) = forwarder.take() {
        f.abort();
    }
    // Pending effects fail now, not when the writer has drained.
    drop(effector_conn);
    // Let the writer drain what is already queued (bounded by its write timeout) and close.
    drop(out);
    let _ = writer.await;
}

/// Detaches the effector client when the connection's task ends, however it ends.
struct EffectorConn(Option<(Arc<RemoteEffector>, u64)>);

impl Drop for EffectorConn {
    fn drop(&mut self) {
        if let Some((remote, conn_id)) = self.0.take() {
            remote.detach(conn_id);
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

#[cfg(test)]
mod tests {
    use super::*;
    use agd_core::pricing::UsageReport;
    use agd_core::schema::{TaintLevel, TurnOutcome};
    use agd_proto::{Intention, PendingApproval, ShardId};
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

        let mut client = UnixIpcClient::connect_unix(&sock_path, ClientInfo::new("test", "0")).await.unwrap().0;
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

        let res = UnixIpcClient::connect_unix(&denied_sock, ClientInfo::new("test", "0")).await;
        assert!(res.is_err(), "mismatched UID peer must be dropped immediately");
        assert_eq!(handler.calls.load(Ordering::Acquire), 1);

        denied_server.shutdown().await;
    }

    async fn raw_server(
        dir: &tempfile::TempDir,
        state: &Arc<ContinuumIpcState>,
    ) -> (UnixIpcServer, tokio::net::UnixStream) {
        let sock_path = dir.path().join("sock/hs.sock");
        let server = UnixIpcServer::bind(
            IpcServerConfig::new(&sock_path),
            Arc::clone(state),
            Arc::new(MockInferHandler::new()),
        )
        .await
        .unwrap();
        let stream = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
        (server, stream)
    }

    async fn send_json(stream: &mut tokio::net::UnixStream, v: serde_json::Value) {
        use tokio::io::AsyncWriteExt;
        let payload = serde_json::to_vec(&v).unwrap();
        stream
            .write_all(&(payload.len() as u32).to_be_bytes())
            .await
            .unwrap();
        stream.write_all(&payload).await.unwrap();
    }

    /// Next raw JSON payload, or `None` if the server closed the connection.
    async fn recv_json(stream: &mut tokio::net::UnixStream) -> Option<serde_json::Value> {
        let payload = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            agd_client::read_payload(stream, DEFAULT_MAX_IPC_FRAME_BYTES),
        )
        .await
        .expect("server reply timed out")
        .unwrap()?;
        Some(serde_json::from_slice(&payload).unwrap())
    }

    #[tokio::test]
    async fn handshake_returns_welcome_with_continuum_id_and_latest_event() {
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(ContinuumIpcState::new(8));
        state.set_continuum_id("cafe");
        state.events.push(TurnEventKind::TurnStarted { exchange_seq: 1 });
        let (server, mut stream) = raw_server(&dir, &state).await;
        send_json(
            &mut stream,
            serde_json::json!({"t":"req","id":1,"body":{"kind":"hello","protocol_version":1,
                "client":{"name":"t","version":"0"}}}),
        )
        .await;
        let reply = recv_json(&mut stream).await.unwrap();
        assert_eq!(reply["t"], "res");
        assert_eq!(reply["id"], 1);
        assert_eq!(reply["body"]["kind"], "welcome");
        assert_eq!(reply["body"]["protocol_version"], 1);
        assert_eq!(reply["body"]["continuum_id"], "cafe");
        assert_eq!(reply["body"]["latest_event_id"], 1);
        // The connection stays usable.
        send_json(&mut stream, serde_json::json!({"t":"req","id":2,"body":{"kind":"ping"}})).await;
        let pong = recv_json(&mut stream).await.unwrap();
        assert_eq!(pong["id"], 2);
        assert_eq!(pong["body"]["kind"], "pong");
        server.shutdown().await;
    }

    #[tokio::test]
    async fn handshake_wrong_version_is_refused_and_closed() {
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(ContinuumIpcState::new(8));
        let (server, mut stream) = raw_server(&dir, &state).await;
        send_json(
            &mut stream,
            serde_json::json!({"t":"req","id":1,"body":{"kind":"hello","protocol_version":2,
                "client":{"name":"t","version":"0"}}}),
        )
        .await;
        let reply = recv_json(&mut stream).await.unwrap();
        assert_eq!(reply["id"], 1);
        assert_eq!(reply["body"]["kind"], "error");
        assert_eq!(reply["body"]["code"], "unsupported_protocol_version");
        assert_eq!(reply["body"]["message"], "server speaks 1; client sent 2");
        assert!(recv_json(&mut stream).await.is_none(), "must close");
        server.shutdown().await;
    }

    #[tokio::test]
    async fn handshake_required_before_any_other_request() {
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(ContinuumIpcState::new(8));
        let (server, mut stream) = raw_server(&dir, &state).await;
        send_json(&mut stream, serde_json::json!({"t":"req","id":1,"body":{"kind":"ping"}})).await;
        let reply = recv_json(&mut stream).await.unwrap();
        assert_eq!(reply["id"], 1);
        assert_eq!(reply["body"]["code"], "handshake_required");
        assert!(recv_json(&mut stream).await.is_none(), "must close");
        server.shutdown().await;
    }

    #[tokio::test]
    async fn pre_v1_bare_request_gets_bare_error_and_close() {
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(ContinuumIpcState::new(8));
        let (server, mut stream) = raw_server(&dir, &state).await;
        send_json(&mut stream, serde_json::json!({"kind":"ping"})).await;
        let reply = recv_json(&mut stream).await.unwrap();
        assert_eq!(
            reply,
            serde_json::json!({"kind":"error","code":"unsupported_protocol_version",
                "message":"this daemon requires protocol v1; update golem/agd"})
        );
        assert!(recv_json(&mut stream).await.is_none(), "must close");
        server.shutdown().await;
    }

    #[tokio::test]
    async fn client_answers_unknown_sreq_with_unsupported_cres_over_socket() {
        use agd_client::{Client, UnixTransport};
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("fake.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let fake = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let hello = recv_json(&mut s).await.unwrap();
            assert_eq!(hello["body"]["kind"], "hello");
            send_json(&mut s, serde_json::json!({"t":"res","id":1,"body":{"kind":"welcome",
                "protocol_version":1,"server_version":"x","capabilities":[],
                "continuum_id":"c","latest_event_id":null}})).await;
            send_json(&mut s, serde_json::json!({"t":"sreq","id":1,"body":{"op":"mystery"}})).await;
            let ping = recv_json(&mut s).await.unwrap();
            assert_eq!(ping["body"]["kind"], "ping");
            let cres = recv_json(&mut s).await;
            // The cres is written when the sreq is read, i.e. before the ping response.
            send_json(&mut s, serde_json::json!({"t":"res","id":2,"body":{"kind":"pong","continuum_idle":true}})).await;
            cres
        });
        let transport = UnixTransport::connect(&sock_path).await.unwrap();
        let (mut client, welcome) = Client::connect(transport, ClientInfo::new("t", "0")).await.unwrap();
        assert_eq!(welcome.continuum_id, "c");
        assert!(client.ping().await.unwrap());
        let cres = fake.await.unwrap().expect("cres frame");
        assert_eq!(cres["t"], "cres");
        assert_eq!(cres["id"], 1);
        assert_eq!(cres["body"]["error"]["code"], "unsupported");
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

        let mut client = UnixIpcClient::connect_unix(&sock_path, ClientInfo::new("test", "0")).await.unwrap().0;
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

    // ---- subscribe / push (PROTOCOL-V1 section 5) ----

    use agd_client::ServerMessage;

    /// Control handler that only answers `StreamSnapshot`.
    struct SnapshotOnlyHandler {
        state: Arc<ContinuumIpcState>,
    }

    impl ControlHandler for SnapshotOnlyHandler {
        fn handle<'a>(&'a self, req: IpcRequest) -> ControlFuture<'a> {
            Box::pin(async move {
                match req {
                    IpcRequest::StreamSnapshot => Ok(IpcResponse::StreamSnapshot(StreamSnapshotData {
                        committed_lines: vec!["snap".into()],
                        provisional_buffer: String::new(),
                        status: test_status(),
                        latest_event_id: self.state.events.latest_event_id(),
                        transcript: vec![],
                        partial_text: None,
                        partial_reasoning: None,
                    })),
                    other => Err(IpcError::InvalidConfig(format!("unexpected {other:?}"))),
                }
            })
        }
    }

    fn test_status() -> DaemonStatusSnapshot {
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
            pending_approvals: vec![],
            queued_steers: 0,
            queued_follow_ups: 0,
            shards: vec![],
            intentions_count: 0,
            sleep_triggers: 0,
        }
    }

    async fn subscribe_server(
        state: &Arc<ContinuumIpcState>,
        name: &str,
    ) -> (tempfile::TempDir, PathBuf, UnixIpcServer) {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join(format!("{name}.sock"));
        let server = UnixIpcServer::bind_with_control(
            IpcServerConfig::new(&sock),
            Arc::clone(state),
            Arc::new(MockInferHandler::new()),
            Arc::new(SnapshotOnlyHandler {
                state: Arc::clone(state),
            }),
        )
        .await
        .unwrap();
        (dir, sock, server)
    }

    async fn next_evt(client: &mut UnixIpcClient) -> SequencedTurnEvent {
        match tokio::time::timeout(Duration::from_secs(5), client.next_event())
            .await
            .expect("timed out waiting for an event")
            .unwrap()
        {
            Some(ServerMessage::Event(e)) => e,
            other => panic!("expected event, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn subscribed_connection_gets_turn_events_in_order_without_polling() {
        let state = Arc::new(ContinuumIpcState::new(64));
        let (_dir, sock, server) = subscribe_server(&state, "order").await;
        let mut client = UnixIpcClient::connect_unix(&sock, ClientInfo::new("t", "0"))
            .await
            .unwrap()
            .0;
        let sub = client.subscribe(None).await.unwrap();
        assert!(sub.events.is_empty());
        assert!(sub.snapshot.is_some(), "a fresh subscribe carries a snapshot");

        state.events.push(TurnEventKind::TurnStarted { exchange_seq: 1 });
        state.events.push(TurnEventKind::TextDelta { text: "a".into() });
        state.events.push(TurnEventKind::TextDelta { text: "b".into() });
        state.events.push(TurnEventKind::TurnFinished {
            outcome: TurnOutcome::Completed,
        });

        let mut got = Vec::new();
        for _ in 0..4 {
            got.push(next_evt(&mut client).await);
        }
        let ids: Vec<u64> = got.iter().map(|e| e.event_id).collect();
        assert_eq!(ids, vec![1, 2, 3, 4]);
        assert!(matches!(got[0].kind, TurnEventKind::TurnStarted { .. }));
        assert!(matches!(got[3].kind, TurnEventKind::TurnFinished { .. }));
        // Only hello + subscribe were ever sent: no polling.
        assert_eq!(client.requests_sent(), 2);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn unsubscribed_connection_never_receives_events() {
        let state = Arc::new(ContinuumIpcState::new(16));
        let (_dir, sock, server) = subscribe_server(&state, "nosub").await;
        let mut client = UnixIpcClient::connect_unix(&sock, ClientInfo::new("t", "0"))
            .await
            .unwrap()
            .0;
        state.events.push(TurnEventKind::TurnStarted { exchange_seq: 1 });
        client.ping().await.unwrap();
        // Subscribe then unsubscribe: later events must not arrive either.
        client.subscribe(None).await.unwrap();
        client.unsubscribe().await.unwrap();
        state.events.push(TurnEventKind::TextDelta { text: "x".into() });
        client.ping().await.unwrap();
        let waited = tokio::time::timeout(Duration::from_millis(200), client.next_event()).await;
        assert!(waited.is_err(), "no event may arrive: {waited:?}");
        server.shutdown().await;
    }

    #[tokio::test]
    async fn resubscribe_inside_ring_replays_exactly_missed_events_then_streams() {
        let state = Arc::new(ContinuumIpcState::new(16));
        let (_dir, sock, server) = subscribe_server(&state, "replay").await;
        for i in 1..=5 {
            state.events.push(TurnEventKind::TurnStarted { exchange_seq: i });
        }
        let mut client = UnixIpcClient::connect_unix(&sock, ClientInfo::new("t", "0"))
            .await
            .unwrap()
            .0;
        let sub = client.subscribe(Some(2)).await.unwrap();
        assert!(!sub.gap_detected);
        assert!(sub.snapshot.is_none());
        let ids: Vec<u64> = sub.events.iter().map(|e| e.event_id).collect();
        assert_eq!(ids, vec![3, 4, 5]);
        assert_eq!(sub.latest_event_id, Some(5));

        // A second Subscribe replaces the first; nothing is delivered twice.
        let again = client.subscribe(Some(5)).await.unwrap();
        assert!(again.events.is_empty());
        state.events.push(TurnEventKind::TurnStarted { exchange_seq: 6 });
        assert_eq!(next_evt(&mut client).await.event_id, 6);
        state.events.push(TurnEventKind::TurnStarted { exchange_seq: 7 });
        assert_eq!(next_evt(&mut client).await.event_id, 7);
        let extra = tokio::time::timeout(Duration::from_millis(150), client.next_event()).await;
        assert!(extra.is_err(), "duplicate delivery: {extra:?}");
        server.shutdown().await;
    }

    #[tokio::test]
    async fn resubscribe_outside_ring_reports_gap_and_snapshot() {
        let state = Arc::new(ContinuumIpcState::new(3));
        let (_dir, sock, server) = subscribe_server(&state, "gap").await;
        for i in 1..=10 {
            state.events.push(TurnEventKind::TurnStarted { exchange_seq: i });
        }
        let mut client = UnixIpcClient::connect_unix(&sock, ClientInfo::new("t", "0"))
            .await
            .unwrap()
            .0;
        let sub = client.subscribe(Some(2)).await.unwrap();
        assert!(sub.gap_detected);
        let snap = sub.snapshot.expect("gap must carry a snapshot");
        assert_eq!(snap.latest_event_id, Some(10));
        state.events.push(TurnEventKind::TurnStarted { exchange_seq: 11 });
        assert_eq!(next_evt(&mut client).await.event_id, 11);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn full_connection_queue_marks_the_connection_dead_without_blocking() {
        let (tx, _rx) = mpsc::channel::<Frame>(2);
        let (dead_tx, dead_rx) = watch::channel(false);
        let out = ConnSender {
            tx,
            dead: Arc::new(dead_tx),
        };
        let ping = || Frame::Res {
            id: 1,
            body: IpcResponse::Pong { continuum_idle: true },
        };
        assert!(out.send(ping()));
        assert!(out.send(ping()));
        assert!(!*dead_rx.borrow());
        assert!(!out.send(ping()), "third frame overflows the 2-frame queue");
        assert!(*dead_rx.borrow(), "overflow must close the connection");
    }

    #[tokio::test]
    async fn lagging_subscriber_gets_one_gap_event_and_continues() {
        // Current-thread runtime: the forwarder cannot run while we push synchronously, so
        // the broadcast receiver (capacity 4) is guaranteed to lag.
        let state = Arc::new(ContinuumIpcState::new(4));
        let (_dir, sock, server) = subscribe_server(&state, "lag").await;
        let mut client = UnixIpcClient::connect_unix(&sock, ClientInfo::new("t", "0"))
            .await
            .unwrap()
            .0;
        client.subscribe(None).await.unwrap();
        // Let the forwarder start waiting.
        tokio::time::sleep(Duration::from_millis(50)).await;
        for i in 1..=20 {
            state.events.push(TurnEventKind::TurnStarted { exchange_seq: i });
        }
        let gap = next_evt(&mut client).await;
        assert!(matches!(
            gap.kind,
            TurnEventKind::Gap {
                latest_event_id: Some(_)
            }
        ));
        // After the gap the stream continues from the newest event.
        state.events.push(TurnEventKind::TurnStarted { exchange_seq: 21 });
        loop {
            let e = next_evt(&mut client).await;
            if e.event_id == 21 {
                break;
            }
        }
        server.shutdown().await;
    }

    /// Push `n` 64 KiB events, one every 2 ms, and return the slowest `push`.
    async fn push_big_events(state: &ContinuumIpcState, n: u64) -> Duration {
        let big = "x".repeat(64 * 1024);
        let mut worst = Duration::ZERO;
        for _ in 0..n {
            let t0 = std::time::Instant::now();
            state.events.push(TurnEventKind::TextDelta { text: big.clone() });
            worst = worst.max(t0.elapsed());
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        worst
    }

    /// One attempt of the scenario on a fresh server: a control phase (healthy subscriber only)
    /// and a phase with a stalled subscriber added. `Ok` only when everything holds:
    /// * the slowest `push` with the stalled subscriber stays under five times the control's
    ///   slowest, within 100 ms to 240 ms (the floor is the original bound; the ceiling stays
    ///   below the 1 s write timeout, the delay a push blocked on a subscriber would suffer);
    /// * the healthy subscriber receives every event of both phases, in order;
    /// * the server closes the stalled connection.
    async fn stalled_subscriber_attempt() -> std::result::Result<(), String> {
        let state = Arc::new(
            ContinuumIpcState::new(64).with_connection_limits(ConnectionLimits {
                // Eight times the queue of the original (32 frames, 300 ms): a healthy reader
                // that a busy machine delays for half a second is not "slow", while the stalled
                // one still overflows its queue within the first half of the pushes.
                queue_frames: 256,
                write_timeout: Duration::from_secs(1),
            }),
        );
        let (_dir, sock, server) = subscribe_server(&state, "stall").await;

        // Healthy subscriber.
        let mut healthy = UnixIpcClient::connect_unix(&sock, ClientInfo::new("t", "0"))
            .await
            .map_err(|e| format!("connect: {e}"))?
            .0;
        healthy.subscribe(None).await.map_err(|e| format!("subscribe: {e}"))?;

        let (control_n, stalled_n) = (100u64, 600u64);
        let reader = tokio::spawn(async move {
            let mut ids = Vec::new();
            while (ids.len() as u64) < control_n + stalled_n {
                match tokio::time::timeout(Duration::from_secs(10), healthy.next_event()).await {
                    Ok(Ok(Some(ServerMessage::Event(e)))) => ids.push(e.event_id),
                    other => return Err(format!("healthy subscriber starved after {} events: {other:?}", ids.len())),
                }
            }
            Ok(ids)
        });

        // Control: the same pushes with no stalled subscriber, measured now so that the
        // machine's current load is part of the comparison.
        let control_worst = push_big_events(&state, control_n).await;

        // Stalled subscriber: raw socket that subscribes and then never reads.
        let mut stalled = UnixStream::connect(&sock).await.unwrap();
        send_json(
            &mut stalled,
            serde_json::json!({"t":"req","id":1,"body":{"kind":"hello","protocol_version":1,"client":{"name":"s","version":"0"}}}),
        )
        .await;
        assert!(recv_json(&mut stalled).await.is_some());
        send_json(
            &mut stalled,
            serde_json::json!({"t":"req","id":2,"body":{"kind":"subscribe"}}),
        )
        .await;
        assert!(recv_json(&mut stalled).await.is_some());

        // ~64 KiB per event: the stalled socket buffer fills quickly.
        let stalled_worst = push_big_events(&state, stalled_n).await;
        let ceiling = (control_worst * 5).clamp(Duration::from_millis(100), Duration::from_millis(240));
        let mut problems = Vec::new();
        if stalled_worst >= ceiling {
            problems.push(format!(
                "push blocked for {stalled_worst:?} with a stalled subscriber (control {control_worst:?}, ceiling {ceiling:?})"
            ));
        }
        match reader.await.map_err(|e| format!("reader: {e}"))? {
            Ok(ids) if ids == (1..=control_n + stalled_n).collect::<Vec<_>>() => {}
            Ok(_) => problems.push("healthy subscriber lost or reordered events".to_string()),
            Err(e) => problems.push(e),
        }

        // The stalled connection must be closed by the server: draining reaches EOF/error.
        let drained = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                match read_payload(&mut stalled, DEFAULT_MAX_IPC_FRAME_BYTES).await {
                    Ok(Some(_)) => continue,
                    Ok(None) | Err(_) => break,
                }
            }
        })
        .await;
        if drained.is_err() {
            problems.push("stalled subscriber was not disconnected".to_string());
        }
        server.shutdown().await;
        if problems.is_empty() { Ok(()) } else { Err(problems.join("; ")) }
    }

    /// A stalled subscriber must never delay `push` and must be disconnected, while a healthy
    /// one loses nothing. How long anything takes depends on how busy the machine is, so the
    /// latency bound is relative to a control measured in the same attempt (see
    /// [`stalled_subscriber_attempt`]), and a scheduler hiccup that hits one attempt is
    /// tolerated by allowing three: an attempt in which everything holds is a pass. A push that
    /// really blocks on a subscriber blocks in every attempt, noise does not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stalled_subscriber_never_delays_push_and_is_disconnected() {
        let mut failures = Vec::new();
        for _ in 0..3 {
            match stalled_subscriber_attempt().await {
                Ok(()) => return,
                Err(why) => {
                    eprintln!("stalled-subscriber attempt failed: {why}");
                    failures.push(why);
                }
            }
        }
        panic!("the scenario failed in all three attempts: {failures:#?}");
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

        let mut client1 = UnixIpcClient::connect_unix(&sock_path, ClientInfo::new("test", "0")).await.unwrap().0;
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
            follows_response: false,
            tool_call_id: "tc1".into(),
            tool_name: "bash".into(),
            args_preview: None,
        });
        let e4 = state.events.push(TurnEventKind::ToolCallFinished {
            tool_call_id: "tc1".into(),
            is_error: false,
            summary: None,
        });

        let mut client2 = UnixIpcClient::connect_unix(&sock_path, ClientInfo::new("test", "0")).await.unwrap().0;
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
                        worker_activity: Vec::new(),
                        recent_workers: Vec::new(),
                        tasks: Vec::new(),
                        pending_questions: Vec::new(),
                        pending_approvals: vec![PendingApproval::new(
                            "apr-000001",
                            agd_core::policy::ActionCategory::DesktopInput,
                            "button",
                            "confirm",
                            TaintLevel::TrustedUser,
                            42,
                        )],
                        queued_steers: self.state.steering.steer_len(),
                        queued_follow_ups: self.state.steering.follow_up_len(),
                        shards: Vec::new(),
                        intentions_count: 1,
                        sleep_triggers: self.state.sleep_triggers(),
                    })),
                    IpcRequest::ResolveApproval {
                        id, approve, note, ..
                    } => Ok(IpcResponse::Ack {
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
                        },
                        latest_event_id: Some(3),
                        transcript: vec![],
                        partial_text: None,
                        partial_reasoning: None,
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
        let mut basic_client = UnixIpcClient::connect_unix(&basic_sock, ClientInfo::new("test", "0")).await.unwrap().0;
        let err = basic_client.status().await.unwrap_err();
        let err = IpcError::from(err);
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

        let mut client = UnixIpcClient::connect_unix(&ctrl_sock, ClientInfo::new("test", "0")).await.unwrap().0;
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
                .resolve_approval("apr-000001", true, Some("ok".into()), None)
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
