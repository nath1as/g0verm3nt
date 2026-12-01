//! Client side of the agathodaemon IPC protocol: a [`Transport`] abstraction, the
//! Unix-socket implementation, and the async frame helpers shared with the daemon.

use std::path::Path;

use agd_proto::{
    CleanReport, DEFAULT_MAX_IPC_FRAME_BYTES, DaemonStatusSnapshot, InferRequest, InferResponse,
    Intention, IpcRequest, IpcResponse, IpcShardSummary, SequencedTurnEvent, ShardId,
    StreamSnapshotData, SubmitQueueMode,
};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;

#[cfg(any(test, feature = "test-util"))]
mod mock;
#[cfg(any(test, feature = "test-util"))]
pub use mock::MockTransport;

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
    #[error("invalid IPC state/configuration: {0}")]
    InvalidConfig(String),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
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

/// A request/response channel to a daemon.
pub trait Transport {
    fn request(&mut self, req: IpcRequest) -> impl Future<Output = Result<IpcResponse>> + Send;
}

impl Transport for UnixIpcClient {
    async fn request(&mut self, req: IpcRequest) -> Result<IpcResponse> {
        UnixIpcClient::request(self, &req).await
    }
}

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
        write_request(&mut self.stream, req, self.max_frame_bytes).await?;
        read_response(&mut self.stream, self.max_frame_bytes)
            .await?
            .ok_or(ClientError::ConnectionClosed)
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
            } => Err(ClientError::Remote {
                code: "rejected".into(),
                message: detail.unwrap_or_else(|| format!("{op} rejected")),
            }),
            IpcResponse::Error { code, message } => Err(ClientError::Remote { code, message }),
            other => Err(ClientError::InvalidConfig(format!(
                "unexpected response to {op}: {other:?}"
            ))),
        }
    }

    pub async fn ping(&mut self) -> Result<bool> {
        match self.request(&IpcRequest::Ping).await? {
            IpcResponse::Pong { continuum_idle } => Ok(continuum_idle),
            IpcResponse::Error { code, message } => Err(ClientError::Remote { code, message }),
            other => Err(ClientError::InvalidConfig(format!(
                "unexpected response to Ping: {other:?}"
            ))),
        }
    }

    pub async fn infer(&mut self, mut req: InferRequest) -> Result<InferResponse> {
        req.no_hooks = true;
        match self.request(&IpcRequest::Infer(req)).await? {
            IpcResponse::Infer(resp) => Ok(resp),
            IpcResponse::Error { code, message } => {
                Err(ClientError::InferFailed(format!("{code}: {message}")))
            }
            other => Err(ClientError::InvalidConfig(format!(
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
            IpcResponse::Error { code, message } => Err(ClientError::Remote { code, message }),
            other => Err(ClientError::InvalidConfig(format!(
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
            IpcResponse::Error { code, message } => Err(ClientError::Remote { code, message }),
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
            IpcResponse::Error { code, message } => Err(ClientError::Remote { code, message }),
            other => Err(ClientError::InvalidConfig(format!(
                "unexpected response to ShardList: {other:?}"
            ))),
        }
    }

    pub async fn status(&mut self) -> Result<DaemonStatusSnapshot> {
        match self.request(&IpcRequest::Status).await? {
            IpcResponse::Status(status) => Ok(status),
            IpcResponse::Error { code, message } => Err(ClientError::Remote { code, message }),
            other => Err(ClientError::InvalidConfig(format!(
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
            IpcResponse::Error { code, message } => Err(ClientError::Remote { code, message }),
            other => Err(ClientError::InvalidConfig(format!(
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
            IpcResponse::Error { code, message } => Err(ClientError::Remote { code, message }),
            other => Err(ClientError::InvalidConfig(format!(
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

async fn write_frame_bytes<W: AsyncWrite + Unpin>(writer: &mut W, frame: &[u8]) -> Result<()> {
    writer.write_all(frame).await?;
    writer.flush().await?;
    Ok(())
}

async fn read_frame_bytes<R: AsyncRead + Unpin>(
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

/// Write one length-prefixed request frame.
pub async fn write_request<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &IpcRequest,
    max_frame_bytes: usize,
) -> Result<()> {
    write_frame_bytes(writer, &agd_proto::encode_frame(msg, max_frame_bytes)?).await
}

/// Write one length-prefixed response frame.
pub async fn write_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &IpcResponse,
    max_frame_bytes: usize,
) -> Result<()> {
    write_frame_bytes(writer, &agd_proto::encode_frame(msg, max_frame_bytes)?).await
}

/// Read one request frame; `Ok(None)` on clean EOF before a header.
pub async fn read_request<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_frame_bytes: usize,
) -> Result<Option<IpcRequest>> {
    match read_frame_bytes(reader, max_frame_bytes).await? {
        Some(p) => Ok(Some(agd_proto::decode_frame_payload(&p)?)),
        None => Ok(None),
    }
}

/// Read one response frame; `Ok(None)` on clean EOF before a header.
pub async fn read_response<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_frame_bytes: usize,
) -> Result<Option<IpcResponse>> {
    match read_frame_bytes(reader, max_frame_bytes).await? {
        Some(p) => Ok(Some(agd_proto::decode_frame_payload(&p)?)),
        None => Ok(None),
    }
}
