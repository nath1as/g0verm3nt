//! Client side of the agathodaemon IPC protocol (v1): a raw-frame [`Transport`], the
//! Unix-socket implementation, [`Client`] (handshake, request/response, pushed messages)
//! and the async frame helpers shared with the daemon.

use std::path::Path;

use std::collections::VecDeque;

use agd_proto::effect::HostInfo;
use agd_proto::{
    AgathoReport, AgathoWindow, CleanReport, ClientInfo, ContextPart, ContextRebase,
    DEFAULT_MAX_IPC_FRAME_BYTES, DaemonStatusSnapshot, Frame, InferRequest, InferResponse,
    Intention, IpcShardSummary, ModelInfo, PROTOCOL_VERSION, ProviderStatus, Request, Response,
    Secret, SequencedTurnEvent, ShardId, StreamSnapshotData, SubmitQueueMode, TurnEventKind,
};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

#[cfg(any(test, feature = "test-util"))]
mod mock;
#[cfg(any(test, feature = "test-util"))]
pub use mock::MockTransport;

#[cfg(feature = "hosted")]
pub mod hosted;

/// Errors surfaced by IPC clients and frame helpers.
#[derive(Debug, Error)]
pub enum ClientError {
    #[error("IPC frame size {size} bytes exceeds maximum {max} bytes")]
    FrameTooLarge { size: usize, max: usize },
    #[error("IPC connection closed unexpectedly")]
    ConnectionClosed,
    #[error("inference error: {0}")]
    InferFailed(String),
    #[error("daemon error ({code}): {message}")]
    Remote { code: String, message: String },
    #[error("protocol violation: {0}")]
    Protocol(String),
    #[error("invalid IPC state/configuration: {0}")]
    InvalidConfig(String),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// The fields of [`Response::ContextReport`], as returned by [`Client::context_report`].
#[derive(Debug, Clone, PartialEq)]
pub struct ContextSnapshot {
    pub budget_tokens: u64,
    pub used_tokens: u64,
    pub parts: Vec<ContextPart>,
    pub last_rebase: Option<ContextRebase>,
    pub last_cache_hit_pct: Option<f64>,
    pub untrusted_sources: u32,
    /// The total is the daemon's estimate rather than provider-reported.
    pub estimated: bool,
    /// The split into parts is an estimate.
    pub split_estimated: bool,
}

impl From<agd_proto::ProtoError> for ClientError {
    fn from(err: agd_proto::ProtoError) -> Self {
        match err {
            agd_proto::ProtoError::FrameTooLarge { size, max } => Self::FrameTooLarge { size, max },
            agd_proto::ProtoError::Json(err) => Self::Json(err),
        }
    }
}

pub type Result<T> = std::result::Result<T, ClientError>;

/// Replay slice returned by `client_attach`.
#[derive(Debug, Clone, PartialEq)]
pub struct EventReplay {
    pub events: Vec<SequencedTurnEvent>,
    pub latest_event_id: Option<u64>,
    pub gap_detected: bool,
}

/// Outcome of [`Client::subscribe`].
#[derive(Debug, Clone, PartialEq)]
pub struct Subscription {
    /// Events missed since `since_event_id` (or all buffered events when it was `None`).
    /// When `snapshot` is present the snapshot already reflects them: do not re-apply.
    pub events: Vec<SequencedTurnEvent>,
    pub latest_event_id: Option<u64>,
    pub gap_detected: bool,
    pub snapshot: Option<StreamSnapshotData>,
}

/// Maximum number of server messages [`Client`] buffers before dropping the oldest events.
pub const MAX_PENDING_SERVER_MESSAGES: usize = 4096;

/// The server's answer to the handshake (the body of a `welcome` response).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Welcome {
    pub protocol_version: u32,
    pub server_version: String,
    /// Unknown capability strings must be ignored.
    pub capabilities: Vec<String>,
    pub continuum_id: String,
    pub latest_event_id: Option<u64>,
}

/// A raw frame channel to a daemon. Framing (length prefix, WebSocket message, ...) is the
/// transport's business; everything above works on [`Frame`]s.
///
/// `recv` must be cancel-safe (dropping the future must not lose or corrupt a partially
/// received frame) so that [`Client::next_event`] can be used inside `select!`.
pub trait Transport {
    fn send(&mut self, frame: Frame) -> impl Future<Output = Result<()>> + Send;
    /// Next frame; `Ok(None)` on clean end of stream.
    fn recv(&mut self) -> impl Future<Output = Result<Option<Frame>>> + Send;
}

/// Unix-socket transport: 4-byte big-endian length prefix, then the JSON frame.
pub struct UnixTransport {
    stream: UnixStream,
    max_frame_bytes: usize,
    /// Bytes read from the socket that do not yet form a complete frame.
    buf: Vec<u8>,
}

impl UnixTransport {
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
            buf: Vec::new(),
        })
    }

    fn take_buffered_frame(&mut self) -> Result<Option<Frame>> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let header = [self.buf[0], self.buf[1], self.buf[2], self.buf[3]];
        let len = agd_proto::decode_frame_len(header, self.max_frame_bytes)?;
        if self.buf.len() < 4 + len {
            return Ok(None);
        }
        let frame = agd_proto::decode_frame_payload(&self.buf[4..4 + len])?;
        self.buf.drain(..4 + len);
        Ok(Some(frame))
    }
}

impl Transport for UnixTransport {
    async fn send(&mut self, frame: Frame) -> Result<()> {
        write_frame(&mut self.stream, &frame, self.max_frame_bytes).await
    }

    async fn recv(&mut self) -> Result<Option<Frame>> {
        loop {
            if let Some(frame) = self.take_buffered_frame()? {
                return Ok(Some(frame));
            }
            // `read_buf` is cancel-safe: bytes are appended to `self.buf` or not read at all.
            if self.stream.read_buf(&mut self.buf).await? == 0 {
                return if self.buf.is_empty() {
                    Ok(None)
                } else {
                    Err(ClientError::Io(std::io::ErrorKind::UnexpectedEof.into()))
                };
            }
        }
    }
}

/// A message the server initiated, surfaced by [`Client::next_event`].
#[derive(Debug, Clone, PartialEq)]
pub enum ServerMessage {
    Event(SequencedTurnEvent),
    /// Server-to-client request; answer with [`Client::respond`].
    Request {
        id: u64,
        body: serde_json::Value,
    },
}

/// Protocol v1 client over any [`Transport`]. Single-task: `request` and `next_event` both
/// read from the one transport and queue whatever the other one wants.
pub struct Client<T: Transport> {
    transport: T,
    next_id: u64,
    pending: VecDeque<ServerMessage>,
    pending_cap: usize,
    /// Highest event id seen, used for the synthetic gap marker.
    newest_event_id: Option<u64>,
    subscribed: bool,
    handle_server_requests: bool,
    /// Conversation-local operations use this channel. Host settings and reports stay global.
    thread_id: Option<String>,
}

/// Client over a Unix socket.
pub type UnixClient = Client<UnixTransport>;

impl UnixClient {
    /// Connect to `socket_path` and perform the handshake.
    pub async fn connect_unix(
        socket_path: impl AsRef<Path>,
        info: ClientInfo,
    ) -> Result<(Self, Welcome)> {
        Client::connect(UnixTransport::connect(socket_path).await?, info).await
    }

    /// Like [`Self::connect_unix`], offering `capabilities` in the `hello`.
    pub async fn connect_unix_with_capabilities(
        socket_path: impl AsRef<Path>,
        info: ClientInfo,
        capabilities: Vec<String>,
    ) -> Result<(Self, Welcome)> {
        Client::connect_with_capabilities(
            UnixTransport::connect(socket_path).await?,
            info,
            capabilities,
        )
        .await
    }
}

impl<T: Transport> Client<T> {
    /// Wrap a transport without handshaking (for tests and custom handshakes).
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            next_id: 1,
            pending: VecDeque::new(),
            pending_cap: MAX_PENDING_SERVER_MESSAGES,
            newest_event_id: None,
            subscribed: false,
            handle_server_requests: false,
            thread_id: None,
        }
    }

    /// Number of requests sent so far, handshake included.
    pub fn requests_sent(&self) -> u64 {
        self.next_id - 1
    }

    /// Override the pending-message bound (tests).
    pub fn set_pending_capacity(&mut self, cap: usize) {
        self.pending_cap = cap.max(1);
    }

    /// Whether the last `Subscribe` succeeded and no `Unsubscribe` followed.
    pub fn is_subscribed(&self) -> bool {
        self.subscribed
    }

    /// Perform the handshake (`hello` as request id 1) and return the client and the
    /// server's [`Welcome`].
    pub async fn connect(transport: T, info: ClientInfo) -> Result<(Self, Welcome)> {
        Self::connect_with_capabilities(transport, info, Vec::new()).await
    }

    /// Like [`Self::connect`], offering `capabilities` (such as `effector.v1`) in the `hello`.
    pub async fn connect_with_capabilities(
        transport: T,
        info: ClientInfo,
        capabilities: Vec<String>,
    ) -> Result<(Self, Welcome)> {
        let mut client = Self::new(transport);
        let welcome = client
            .request(Request::Hello {
                protocol_version: PROTOCOL_VERSION,
                client: info,
                capabilities,
            })
            .await?;
        match welcome {
            Response::Welcome {
                protocol_version,
                server_version,
                capabilities,
                continuum_id,
                latest_event_id,
            } => Ok((
                client,
                Welcome {
                    protocol_version,
                    server_version,
                    capabilities,
                    continuum_id,
                    latest_event_id,
                },
            )),
            Response::Error { code, message } => Err(ClientError::Remote { code, message }),
            other => Err(ClientError::Protocol(format!(
                "unexpected response to hello: {other:?}"
            ))),
        }
    }

    /// Borrow the underlying transport (tests inspect `MockTransport` through this).
    pub fn transport(&self) -> &T {
        &self.transport
    }

    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    /// By default the client answers every `sreq` with an `unsupported` `cres` itself.
    /// Set this to `true` to have them surfaced as [`ServerMessage::Request`] instead
    /// (the caller must then answer each with [`Client::respond`]).
    pub fn set_handle_server_requests(&mut self, on: bool) {
        self.handle_server_requests = on;
    }

    pub fn target_thread(&mut self, id: Option<&str>) {
        self.thread_id = id.filter(|id| *id != "main").map(str::to_owned);
    }

    pub async fn thread_list(&mut self) -> Result<Vec<agd_proto::ConversationThread>> {
        match self.request(Request::ThreadList).await? {
            Response::ThreadList { threads } => Ok(threads),
            Response::Error { code, message } => Err(ClientError::Remote { code, message }),
            other => Err(ClientError::Protocol(format!(
                "unexpected ThreadList response: {other:?}"
            ))),
        }
    }

    /// Send `req` and wait for its response, buffering any `evt`/`sreq` frames read meanwhile.
    pub async fn request(&mut self, req: Request) -> Result<Response> {
        let id = self.next_id;
        self.next_id += 1;
        let req = match (&self.thread_id, req) {
            (Some(id), Request::Subscribe { since_event_id }) => Request::SubscribeThread {
                thread_id: id.clone(), since_event_id,
            },
            (Some(id), request @ (Request::Status | Request::StreamSnapshot | Request::AgathoReport { .. }
                | Request::Steer { .. } | Request::FollowUp { .. } | Request::SetModel { .. }
                | Request::ShardList | Request::ShardMount { .. } | Request::ShardUnmount { .. }
                | Request::ShardRefresh { .. }
                | Request::SubmitPrompt { .. } | Request::AnswerQuestion { .. }
                | Request::ResolveApproval { .. } | Request::ContextReport | Request::Clean)) =>
                Request::ThreadRequest { thread_id: id.clone(), request: Box::new(request) },
            (_, req) => req,
        };
        let is_subscribe = matches!(req, Request::Subscribe { .. } | Request::SubscribeThread { .. });
        let is_unsubscribe = matches!(req, Request::Unsubscribe);
        self.transport.send(Frame::Req { id, body: req }).await?;
        loop {
            match self.transport.recv().await? {
                None => return Err(ClientError::ConnectionClosed),
                Some(Frame::Res { id: rid, body }) if rid == id => {
                    if is_subscribe && matches!(body, Response::Subscribed { .. }) {
                        self.subscribed = true;
                    } else if is_unsubscribe && matches!(body, Response::Ack { accepted: true, .. })
                    {
                        self.subscribed = false;
                    }
                    return Ok(body);
                }
                Some(Frame::Res { id: rid, .. }) => {
                    return Err(ClientError::Protocol(format!(
                        "response id {rid} does not match request id {id}"
                    )));
                }
                Some(other) => self.absorb(other).await?,
            }
        }
    }

    /// Next server-initiated message: a buffered one if any, else wait on the transport.
    /// `Ok(None)` when the connection closed. Cancel-safe given a cancel-safe transport.
    pub async fn next_event(&mut self) -> Result<Option<ServerMessage>> {
        loop {
            if let Some(msg) = self.pending.pop_front() {
                return Ok(Some(msg));
            }
            match self.transport.recv().await? {
                None => return Ok(None),
                Some(Frame::Res { id, .. }) => {
                    return Err(ClientError::Protocol(format!(
                        "unsolicited response id {id}"
                    )));
                }
                Some(other) => self.absorb(other).await?,
            }
        }
    }

    /// Answer a server request with a `cres`.
    pub async fn respond(&mut self, id: u64, body: serde_json::Value) -> Result<()> {
        self.transport.send(Frame::Cres { id, body }).await
    }

    /// Answer a server request with the `unsupported` error.
    pub async fn respond_unsupported(&mut self, id: u64, message: &str) -> Result<()> {
        self.respond(id, agd_proto::unsupported_cres_body(message))
            .await
    }

    /// Handle a non-`res` frame read from the transport.
    async fn absorb(&mut self, frame: Frame) -> Result<()> {
        match frame {
            Frame::Evt { body, .. } => {
                // Events are only ever sent to subscribed connections; drop strays.
                if self.subscribed {
                    self.push_event(body);
                }
            }
            Frame::Sreq { id, body } => {
                if self.handle_server_requests {
                    self.pending.push_back(ServerMessage::Request { id, body });
                } else {
                    self.respond_unsupported(id, "client does not handle server requests")
                        .await?;
                }
            }
            // `req`/`cres` are client-to-server kinds and `res` is handled by callers.
            other => {
                return Err(ClientError::Protocol(format!(
                    "unexpected frame from server: {other:?}"
                )));
            }
        }
        Ok(())
    }

    /// Queue an event, enforcing the pending bound: when full, drop the oldest queued event
    /// and make sure exactly one synthetic [`TurnEventKind::Gap`] sits at the front so the
    /// caller resubscribes.
    fn push_event(&mut self, ev: SequencedTurnEvent) {
        if !matches!(ev.kind, TurnEventKind::Gap { .. }) {
            self.newest_event_id = Some(ev.event_id.max(self.newest_event_id.unwrap_or(0)));
        }
        if self.pending.len() >= self.pending_cap {
            let is_gap = |m: &ServerMessage| matches!(m, ServerMessage::Event(e) if matches!(e.kind, TurnEventKind::Gap { .. }));
            if let Some(pos) = self
                .pending
                .iter()
                .position(|m| matches!(m, ServerMessage::Event(_)) && !is_gap(m))
            {
                self.pending.remove(pos);
            }
            if self.pending.front().is_some_and(is_gap) {
                self.pending.pop_front();
            }
            {
                self.pending
                    .push_front(ServerMessage::Event(SequencedTurnEvent {
                        event_id: self.newest_event_id.unwrap_or(0),
                        timestamp_ms: 0,
                        kind: TurnEventKind::Gap {
                            latest_event_id: self.newest_event_id,
                        },
                    }));
            }
        }
        self.pending.push_back(ServerMessage::Event(ev));
    }

    /// Subscribe (or replace the subscription) from `since_event_id`. Events already
    /// buffered from an earlier subscription are discarded: the answer covers them.
    pub async fn subscribe(&mut self, since_event_id: Option<u64>) -> Result<Subscription> {
        match self.request(Request::Subscribe { since_event_id }).await? {
            Response::Subscribed {
                events,
                latest_event_id,
                gap_detected,
                snapshot,
            } => {
                self.pending
                    .retain(|m| !matches!(m, ServerMessage::Event(_)));
                self.newest_event_id = latest_event_id;
                Ok(Subscription {
                    events,
                    latest_event_id,
                    gap_detected,
                    snapshot,
                })
            }
            Response::Error { code, message } => Err(ClientError::Remote { code, message }),
            other => Err(ClientError::InvalidConfig(format!(
                "unexpected response to Subscribe: {other:?}"
            ))),
        }
    }

    pub async fn unsubscribe(&mut self) -> Result<()> {
        self.request_ack(Request::Unsubscribe, "Unsubscribe")
            .await
            .map(|_| ())
    }

    async fn request_ack(&mut self, req: Request, op: &str) -> Result<String> {
        match self.request(req).await? {
            Response::Ack {
                accepted: true,
                detail,
            } => Ok(detail.unwrap_or_else(|| "ok".to_string())),
            Response::Ack {
                accepted: false,
                detail,
            } => Err(ClientError::Remote {
                code: "rejected".into(),
                message: detail.unwrap_or_else(|| format!("{op} rejected")),
            }),
            Response::Error { code, message } => Err(ClientError::Remote { code, message }),
            other => Err(ClientError::InvalidConfig(format!(
                "unexpected response to {op}: {other:?}"
            ))),
        }
    }

    pub async fn ping(&mut self) -> Result<bool> {
        match self.request(Request::Ping).await? {
            Response::Pong { continuum_idle } => Ok(continuum_idle),
            Response::Error { code, message } => Err(ClientError::Remote { code, message }),
            other => Err(ClientError::InvalidConfig(format!(
                "unexpected response to Ping: {other:?}"
            ))),
        }
    }

    pub async fn infer(&mut self, mut req: InferRequest) -> Result<InferResponse> {
        req.no_hooks = true;
        match self.request(Request::Infer(req)).await? {
            Response::Infer(resp) => Ok(resp),
            Response::Error { code, message } => {
                Err(ClientError::InferFailed(format!("{code}: {message}")))
            }
            other => Err(ClientError::InvalidConfig(format!(
                "unexpected response to Infer: {other:?}"
            ))),
        }
    }

    pub async fn steer(&mut self, message: impl Into<String>) -> Result<()> {
        self.request_ack(
            Request::Steer {
                message: message.into(),
            },
            "Steer",
        )
        .await
        .map(|_| ())
    }

    pub async fn follow_up(&mut self, message: impl Into<String>) -> Result<()> {
        self.request_ack(
            Request::FollowUp {
                message: message.into(),
            },
            "FollowUp",
        )
        .await
        .map(|_| ())
    }

    pub async fn client_attach(&mut self, last_seen_event_id: Option<u64>) -> Result<EventReplay> {
        match self
            .request(Request::ClientAttach { last_seen_event_id })
            .await?
        {
            Response::AttachReplay {
                events,
                latest_event_id,
                gap_detected,
            } => Ok(EventReplay {
                events,
                latest_event_id,
                gap_detected,
            }),
            Response::Error { code, message } => Err(ClientError::Remote { code, message }),
            other => Err(ClientError::InvalidConfig(format!(
                "unexpected response to ClientAttach: {other:?}"
            ))),
        }
    }

    pub async fn client_detach(&mut self) -> Result<()> {
        self.request_ack(Request::ClientDetach, "ClientDetach")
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
        self.submit_prompt_in(source, mode, message, model_alias, None)
            .await
    }

    pub async fn submit_prompt_in(
        &mut self,
        source: impl Into<String>,
        mode: SubmitQueueMode,
        message: impl Into<String>,
        model_alias: Option<String>,
        workspace: Option<String>,
    ) -> Result<String> {
        self.submit_prompt_to(source, mode, message, model_alias, workspace, None).await
    }

    pub async fn submit_prompt_to(
        &mut self,
        source: impl Into<String>,
        mode: SubmitQueueMode,
        message: impl Into<String>,
        model_alias: Option<String>,
        workspace: Option<String>,
        reply_to: Option<agd_proto::ConversationNodeRef>,
    ) -> Result<String> {
        self.request_ack(
            Request::SubmitPrompt {
                reply_to,
                source: source.into(),
                mode,
                message: message.into(),
                model_alias,
                workspace,
            },
            "SubmitPrompt",
        )
        .await
    }

    pub async fn clean(&mut self) -> Result<CleanReport> {
        match self.request(Request::Clean).await? {
            Response::Clean(report) => Ok(report),
            Response::Error { code, message } => Err(ClientError::Remote { code, message }),
            other => Err(ClientError::InvalidConfig(format!(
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
            Request::ShardMount {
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
            Request::ShardUnmount {
                target: target.into(),
            },
            "ShardUnmount",
        )
        .await
    }

    pub async fn shard_refresh(&mut self, target: Option<String>) -> Result<String> {
        self.request_ack(Request::ShardRefresh { target }, "ShardRefresh")
            .await
    }

    pub async fn shard_list(&mut self) -> Result<Vec<IpcShardSummary>> {
        match self.request(Request::ShardList).await? {
            Response::ShardList { shards } => Ok(shards),
            Response::Error { code, message } => Err(ClientError::Remote { code, message }),
            other => Err(ClientError::InvalidConfig(format!(
                "unexpected response to ShardList: {other:?}"
            ))),
        }
    }

    pub async fn status(&mut self) -> Result<DaemonStatusSnapshot> {
        match self.request(Request::Status).await? {
            Response::Status(status) => Ok(status),
            Response::Error { code, message } => Err(ClientError::Remote { code, message }),
            other => Err(ClientError::InvalidConfig(format!(
                "unexpected response to Status: {other:?}"
            ))),
        }
    }

    pub async fn answer_question(&mut self, id: String, answer: String) -> Result<String> {
        self.answer_question_in(id, answer, None).await
    }

    pub async fn answer_question_in(
        &mut self,
        id: String,
        answer: String,
        workspace: Option<String>,
    ) -> Result<String> {
        self.request_ack(
            Request::AnswerQuestion {
                id,
                answer,
                workspace,
            },
            "AnswerQuestion",
        )
        .await
    }

    pub async fn resolve_approval(
        &mut self,
        id: impl Into<String>,
        approve: bool,
        note: Option<String>,
        answer: Option<agd_proto::ApprovalAnswer>,
    ) -> Result<String> {
        self.request_ack(
            Request::ResolveApproval {
                id: id.into(),
                approve,
                note,
                answer,
            },
            "ResolveApproval",
        )
        .await
    }

    pub async fn intention_add(&mut self, intention: Intention) -> Result<String> {
        self.request_ack(Request::IntentionAdd { intention }, "IntentionAdd")
            .await
    }

    pub async fn intention_list(&mut self) -> Result<Vec<Intention>> {
        match self.request(Request::IntentionList).await? {
            Response::IntentionList { intentions } => Ok(intentions),
            Response::Error { code, message } => Err(ClientError::Remote { code, message }),
            other => Err(ClientError::InvalidConfig(format!(
                "unexpected response to IntentionList: {other:?}"
            ))),
        }
    }

    pub async fn intention_cancel(&mut self, id: impl Into<String>) -> Result<String> {
        self.request_ack(
            Request::IntentionCancel { id: id.into() },
            "IntentionCancel",
        )
        .await
    }

    pub async fn stream_snapshot(&mut self) -> Result<StreamSnapshotData> {
        match self.request(Request::StreamSnapshot).await? {
            Response::StreamSnapshot(data) => Ok(data),
            Response::Error { code, message } => Err(ClientError::Remote { code, message }),
            other => Err(ClientError::InvalidConfig(format!(
                "unexpected response to StreamSnapshot: {other:?}"
            ))),
        }
    }

    /// Tells the daemon which secrets (names and descriptions only) a command may use. Only
    /// meaningful with a client effector; an older daemon answers with an error that callers
    /// ignore.
    pub async fn secret_index(&mut self, secrets: Vec<agd_proto::SecretEntry>) -> Result<()> {
        self.request_ack(Request::SecretIndex { secrets }, "SecretIndex")
            .await
            .map(|_| ())
    }

    /// Tells the daemon which folders are open on this machine besides the workspace (only
    /// meaningful with a client effector; an older daemon answers with an error that callers
    /// ignore).
    pub async fn opened_folders(
        &mut self,
        folders: Vec<agd_proto::effect::FolderEntry>,
    ) -> Result<()> {
        self.request_ack(Request::OpenedFolders { folders }, "OpenedFolders")
            .await
            .map(|_| ())
    }

    /// Become the Continuum's effector client (the daemon must offer `effector.v1`). Set
    /// [`Client::set_handle_server_requests`] first so the `sreq`s are surfaced.
    pub async fn effector_attach(&mut self, host: HostInfo) -> Result<()> {
        self.request_ack(Request::EffectorAttach { host }, "EffectorAttach")
            .await
            .map(|_| ())
    }

    /// List the model providers (the daemon must offer the `providers` capability).
    pub async fn provider_list(&mut self) -> Result<Vec<ProviderStatus>> {
        match self.request(Request::ProviderList).await? {
            Response::ProviderList { providers } => Ok(providers),
            Response::Error { code, message } => Err(ClientError::Remote { code, message }),
            other => Err(ClientError::InvalidConfig(format!(
                "unexpected response to ProviderList: {other:?}"
            ))),
        }
    }

    /// List the models the daemon can route to, and the active one (needs the `models`
    /// capability). Returns `(active, models)`.
    pub async fn list_models(&mut self) -> Result<(String, Vec<ModelInfo>)> {
        match self.request(Request::ListModels).await? {
            Response::ModelList { active, models } => Ok((active, models)),
            Response::Error { code, message } => Err(ClientError::Remote { code, message }),
            other => Err(ClientError::InvalidConfig(format!(
                "unexpected response to ListModels: {other:?}"
            ))),
        }
    }

    /// Measured and estimated figures for `window` (needs the `agatho.v1` capability).
    pub async fn agatho_report(&mut self, window: AgathoWindow) -> Result<AgathoReport> {
        match self.request(Request::AgathoReport { window }).await? {
            Response::AgathoReport { report } => Ok(*report),
            Response::Error { code, message } => Err(ClientError::Remote { code, message }),
            other => Err(ClientError::InvalidConfig(format!(
                "unexpected response to AgathoReport: {other:?}"
            ))),
        }
    }

    /// What the mind is holding and how full it is (needs the `context` capability).
    pub async fn context_report(&mut self) -> Result<ContextSnapshot> {
        match self.request(Request::ContextReport).await? {
            Response::ContextReport {
                budget_tokens,
                used_tokens,
                parts,
                last_rebase,
                last_cache_hit_pct,
                untrusted_sources,
                estimated,
                split_estimated,
                ..
            } => Ok(ContextSnapshot {
                budget_tokens,
                used_tokens,
                parts,
                last_rebase,
                last_cache_hit_pct,
                untrusted_sources,
                estimated,
                split_estimated,
            }),
            Response::Error { code, message } => Err(ClientError::Remote { code, message }),
            other => Err(ClientError::InvalidConfig(format!(
                "unexpected response to ContextReport: {other:?}"
            ))),
        }
    }

    /// Switch the daemon's active model (needs the `models` capability). Returns the daemon's
    /// one-line result.
    pub async fn set_model(&mut self, model: impl Into<String>) -> Result<String> {
        self.request_ack(
            Request::SetModel {
                model: model.into(),
            },
            "SetModel",
        )
        .await
    }

    /// Hand `provider`'s API key to the daemon, which validates and stores it. Returns the
    /// daemon's one-line result. The key is not part of any error this returns.
    pub async fn provider_set_credential(
        &mut self,
        provider: impl Into<String>,
        secret: Secret,
    ) -> Result<String> {
        self.request_ack(
            Request::ProviderSetCredential {
                provider: provider.into(),
                secret,
            },
            "ProviderSetCredential",
        )
        .await
    }

    /// Remove `provider`'s key from the daemon's vault.
    pub async fn provider_clear(&mut self, provider: impl Into<String>) -> Result<String> {
        self.request_ack(
            Request::ProviderClear {
                provider: provider.into(),
            },
            "ProviderClear",
        )
        .await
    }

    pub async fn shutdown_daemon(&mut self) -> Result<()> {
        self.request_ack(Request::Shutdown, "Shutdown")
            .await
            .map(|_| ())
    }
}

/// Write one length-prefixed frame.
pub async fn write_frame<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &Frame,
    max_frame_bytes: usize,
) -> Result<()> {
    write_encoded(writer, agd_proto::encode_frame(frame, max_frame_bytes)?).await
}

/// Write a bare (un-enveloped) response as one length-prefixed JSON frame. Only used by the
/// server to refuse pre-v1 clients.
pub async fn write_bare_response<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    resp: &Response,
    max_frame_bytes: usize,
) -> Result<()> {
    write_encoded(writer, agd_proto::encode_frame(resp, max_frame_bytes)?).await
}

async fn write_encoded<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    bytes: Vec<u8>,
) -> Result<()> {
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

/// Read one raw length-prefixed payload; `Ok(None)` on clean EOF before a header.
/// Not cancel-safe.
pub async fn read_payload<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    max_frame_bytes: usize,
) -> Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(ClientError::Io(err)),
    }
    let len = agd_proto::decode_frame_len(len_buf, max_frame_bytes)?;
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    Ok(Some(payload))
}
