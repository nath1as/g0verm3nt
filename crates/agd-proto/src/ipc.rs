//! IPC request/response/event wire types and the length-prefixed JSON frame codec.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::ProtoError;
use crate::scheduler::{Intention, PendingApproval};
use crate::schema::{AttentionLane, ShardId, TaintLevel, TurnOutcome};
use crate::usage::UsageReport;

/// Default maximum length-prefixed JSON IPC frame size (16 MiB).
pub const DEFAULT_MAX_IPC_FRAME_BYTES: usize = 16 * 1024 * 1024;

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

/// Encode `msg` as a length-prefixed frame: 4-byte big-endian length, then JSON payload.
///
/// Fails with [`ProtoError::FrameTooLarge`] if the payload exceeds `max_frame_bytes`
/// (or does not fit in a `u32`).
pub fn encode_frame<T: Serialize>(msg: &T, max_frame_bytes: usize) -> Result<Vec<u8>, ProtoError> {
    let payload = serde_json::to_vec(msg)?;
    if payload.len() > max_frame_bytes {
        return Err(ProtoError::FrameTooLarge {
            size: payload.len(),
            max: max_frame_bytes,
        });
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| ProtoError::FrameTooLarge {
        size: payload.len(),
        max: max_frame_bytes,
    })?;
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&len_u32.to_be_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Validate a frame header (4-byte big-endian length) against `max_frame_bytes`,
/// returning the payload length.
pub fn decode_frame_len(header: [u8; 4], max_frame_bytes: usize) -> Result<usize, ProtoError> {
    let len = u32::from_be_bytes(header) as usize;
    if len > max_frame_bytes {
        return Err(ProtoError::FrameTooLarge {
            size: len,
            max: max_frame_bytes,
        });
    }
    Ok(len)
}

/// Deserialize a frame payload (the bytes after the length header).
pub fn decode_frame_payload<T: DeserializeOwned>(payload: &[u8]) -> Result<T, ProtoError> {
    Ok(serde_json::from_slice(payload)?)
}
