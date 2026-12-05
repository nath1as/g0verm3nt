//! IPC request/response/event wire types and the length-prefixed JSON frame codec.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::agatho::{AgathoReport, AgathoWindow, ContextPart, ContextRebase};
use crate::effect::{EffectRequest, EffectResponse, HostInfo};
use crate::error::ProtoError;
use crate::provider::{ModelInfo, ProviderStatus, Secret};
use crate::scheduler::{ApprovalAnswer, Intention, PendingApproval};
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

/// A finished worker operation, ordered by observation within a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerProgress {
    pub step: u64,
    pub detail: String,
}

/// One execution of an individual worker, including a member of a swarm.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerActivity {
    /// Redacted command preview for the shell call currently dispatched by this worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_command: Option<String>,
    /// Distinguishes executions that reuse the same logical worker id.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub run_id: String,
    /// The subagent_spawn or swarm_run tool call in the parent conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub progress: Vec<WorkerProgress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_result: Option<String>,
    /// Paths reported by this worker's file-editing tools.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<UsageReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    pub task: String,
    pub id: String,
    pub role: String,
    pub step: u64,
    pub tools: Vec<String>,
}

/// A stable address in one conversation. Response indices count visible assistant chunks
/// belonging to the prompt, starting at zero.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConversationNodeRef {
    Prompt { id: String },
    Response { prompt_id: String, index: u32 },
    Task { id: String },
    Worker { run_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptNode {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_mode: Option<SubmitQueueMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<ConversationNodeRef>,
}

/// Latest state of a named task in one conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskActivity {
    pub id: String,
    /// Stable task ID in the same conversation. Older records are root tasks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub title: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    pub origin_tool_call_id: String,
}

/// A task decision that can be answered independently of the active turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingQuestion {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<ConversationNodeRef>,
    pub id: String,
    pub question: String,
}

pub const CAPABILITY_LOCAL_WORKSPACE: &str = "local_workspace.v1";

pub const CAPABILITY_QUESTIONS: &str = "questions.v1";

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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worker_activity: Vec<WorkerActivity>,
    /// Recent completed runs in completion order, restored from the private daemon state.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_workers: Vec<WorkerActivity>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<TaskActivity>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_questions: Vec<PendingQuestion>,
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
    /// Structured transcript, most recent [`MAX_TRANSCRIPT_ITEMS`] items (needs `transcript.v1`).
    /// Absent on the wire when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transcript: Vec<TranscriptItem>,
    /// Assistant text of the turn in progress, not yet committed as an `Assistant` item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_text: Option<String>,
    /// Reasoning text of the turn in progress, not yet committed as a `Reasoning` item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_reasoning: Option<String>,
}

/// Capability string for the structured transcript (`TranscriptItem`, `UserMessage`).
pub const CAPABILITY_TRANSCRIPT_V1: &str = "transcript.v1";

/// Number of transcript items the daemon keeps and sends in a snapshot.
pub const MAX_TRANSCRIPT_ITEMS: usize = 2_000;

/// State of a [`TranscriptItem::Tool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Running,
    Ok,
    Error,
}

/// Kind of a [`TranscriptItem::Notice`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeKind {
    StopBlocked,
    Steer,
    Rebase,
    ModelChanged,
    Attention,
    Info,
    Error,
}

/// One structured entry of the conversation transcript (see `docs/specs/GOLEM-UX.md` section 5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TranscriptItem {
    User {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to: Option<ConversationNodeRef>,
        text: String,
        /// `user` for the interactive user, else the source tag (for example `cron`).
        source: String,
        queue_mode: SubmitQueueMode,
        ts_ms: u64,
    },
    Assistant {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<ConversationNodeRef>,
        text: String,
    },
    Reasoning {
        text: String,
        duration_ms: u64,
    },
    /// Created `running`, updated in place (same position) when the call finishes.
    Tool {
        tool_call_id: String,
        /// This model response emitted visible text before this call.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        follows_response: bool,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        args_preview: Option<String>,
        status: ToolStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
    },
    Notice {
        kind: NoticeKind,
        text: String,
    },
    TurnEnd {
        outcome: TurnOutcome,
        /// Usage accumulated over all LLM calls of the turn.
        usage: UsageReport,
        /// Model of the turn's last LLM call (empty when none was reported).
        model: String,
        duration_ms: u64,
    },
}

/// Wire protocol version spoken by this build.
pub const PROTOCOL_VERSION: u32 = 1;

/// Request type (formerly `IpcRequest`).
pub type IpcRequest = Request;
/// Response type (formerly `IpcResponse`).
pub type IpcResponse = Response;

/// Identity a client announces in [`Request::Hello`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientInfo {
    pub name: String,
    pub version: String,
}

impl ClientInfo {
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
        }
    }
}

/// One protocol frame (see `docs/specs/PROTOCOL-V1.md` section 2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Frame {
    /// Client request; `id` chosen by the client, strictly increasing from 1.
    Req { id: u64, body: Request },
    /// Server response; `id` of the request it answers.
    Res { id: u64, body: Response },
    /// Server-pushed event; `id` is the event's `event_id`.
    Evt { id: u64, body: SequencedTurnEvent },
    /// Server-to-client request; `id` chosen by the server, strictly increasing from 1.
    Sreq { id: u64, body: serde_json::Value },
    /// Client answer to an `sreq`; `id` of the `sreq` it answers.
    Cres { id: u64, body: serde_json::Value },
}

impl Frame {
    /// The frame's `id` field, whatever its kind.
    pub fn id(&self) -> u64 {
        match self {
            Frame::Req { id, .. }
            | Frame::Res { id, .. }
            | Frame::Evt { id, .. }
            | Frame::Sreq { id, .. }
            | Frame::Cres { id, .. } => *id,
        }
    }
}

/// Capability string for host effects executed by the client (see `docs/specs/EFFECTOR.md`).
pub const CAPABILITY_EFFECTOR_V1: &str = "effector.v1";

/// Capability string in `Welcome` (client-effector mode): the daemon accepts
/// [`Request::SecretIndex`].
pub const CAPABILITY_SECRET_INDEX: &str = "secrets.index";

/// Typed body of an `sreq` (server-to-client request).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SreqBody {
    /// Run one host operation; answer with [`CresBody::Effect`].
    Effect { op: EffectRequest },
}

/// Typed body of a `cres` answering an [`SreqBody`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CresBody {
    Effect { result: EffectResponse },
}

impl SreqBody {
    pub fn to_value(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
}

impl CresBody {
    pub fn to_value(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
}

/// Body of a `cres` answering an `sreq` the client does not understand.
pub fn unsupported_cres_body(message: &str) -> serde_json::Value {
    serde_json::json!({ "error": { "code": "unsupported", "message": message } })
}

/// A secret the mind may use by name: the name and its description, never the value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretEntry {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

pub const CAPABILITY_THREADS: &str = "threads.v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationThread {
    /// Most recent live event, used to refresh expanded previews even between short turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_event_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_summary: Option<String>,
    pub id: String,
    pub title: String,
    pub running: bool,
    #[serde(default)]
    pub pending_question_count: usize,
}

/// IPC requests framed over the local Unix domain socket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Request {
    ThreadList,
    ThreadRequest { thread_id: String, request: Box<Request> },
    SubscribeThread { thread_id: String, since_event_id: Option<u64> },
    Infer(InferRequest),
    Steer {
        message: String,
    },
    FollowUp {
        message: String,
    },
    ClientAttach {
        #[serde(default)]
        last_seen_event_id: Option<u64>,
    },
    ClientDetach,
    Ping,
    SubmitPrompt {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to: Option<ConversationNodeRef>,
        #[serde(default = "default_submit_source")]
        source: String,
        mode: SubmitQueueMode,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
        #[serde(default)]
        model_alias: Option<String>,
    },
    AnswerQuestion {
        id: String,
        answer: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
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
        /// The answer chosen among the ones the approval offered (`offered`); absent from an
        /// old client, which means `once` when `approve` and `no` otherwise.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answer: Option<ApprovalAnswer>,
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
    /// Handshake: must be the first request on a connection.
    Hello {
        protocol_version: u32,
        client: ClientInfo,
        /// Capabilities the client offers (for example `effector.v1`); absent when empty.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        capabilities: Vec<String>,
    },
    /// Start (or replace) the event subscription on this connection.
    Subscribe {
        #[serde(default)]
        since_event_id: Option<u64>,
    },
    /// Stop forwarding events on this connection.
    Unsubscribe,
    /// Make this connection the Continuum's effector client: the server sends `effect` `sreq`s
    /// to it from now on. Replaces a previously attached effector. Needs the `effector.v1`
    /// capability in the server's `Welcome`.
    EffectorAttach {
        host: HostInfo,
    },
    /// Client-effector mode: the names and descriptions (never values) of the secrets in the
    /// client's secrets file, so the mind knows which ones a command may use. Sent after
    /// `EffectorAttach` and whenever the list changes; the newest list replaces the previous
    /// one. Answered with `Ack`.
    SecretIndex {
        secrets: Vec<SecretEntry>,
    },
    /// Client-effector mode: the folders open on the client besides the workspace (canonical
    /// path and mode), so the mind is told which folders commands can see. Sent after
    /// `EffectorAttach` and whenever the list changes (the user opened or closed one); the newest
    /// list replaces the previous one. Answered with `Ack`; an older daemon answers with an
    /// error that callers ignore.
    OpenedFolders {
        folders: Vec<crate::effect::FolderEntry>,
    },
    /// List the model providers and where each one's key comes from. Needs the `providers`
    /// capability in the server's `Welcome`.
    ProviderList,
    /// Validate `secret` with the provider, store it in the daemon's vault and start using it
    /// without a restart. Answered with `Ack` or `Error` (`invalid_credential`,
    /// `provider_unreachable`, `vault_unavailable`, `invalid_request`). The `Debug` output of this
    /// request never contains the secret.
    ProviderSetCredential {
        provider: String,
        secret: Secret,
    },
    /// Remove the provider's key from the vault. The provider may stay configured from
    /// `config.toml` or the environment.
    ProviderClear {
        provider: String,
    },
    /// List the models the daemon can route to. Needs the `models` capability.
    ListModels,
    /// Switch the active model (spec or alias). Answered with `Ack` or `Error`
    /// (`unknown_model`, `provider_not_configured`). Takes effect at the next turn boundary.
    SetModel {
        model: String,
    },
    /// What the mind is holding and how full it is, without internals. Needs the `context`
    /// capability.
    ContextReport,
    /// Measured and estimated cost, cache, quality and latency figures for `window`. Needs the
    /// `agatho.v1` capability.
    AgathoReport {
        #[serde(default)]
        window: AgathoWindow,
    },
    /// The decision record of the small decider as JSON lines (hidden `agd apperception
    /// export`). The record holds the user's words; it is read only on request.
    ApperceptionExport {
        /// Only this question kind.
        #[serde(default)]
        question: Option<String>,
        /// Only records of the last this many days.
        #[serde(default)]
        since_days: Option<u64>,
    },
    /// How many decisions are recorded, by question kind (hidden `agd apperception stats`).
    ApperceptionStats,
}

/// IPC responses returned over the local Unix domain socket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Response {
    ThreadList { threads: Vec<ConversationThread> },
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
    /// Handshake answer to [`Request::Hello`].
    Welcome {
        protocol_version: u32,
        server_version: String,
        capabilities: Vec<String>,
        continuum_id: String,
        #[serde(default)]
        latest_event_id: Option<u64>,
    },
    /// Answer to [`Request::Subscribe`]. Events pushed after this response have ids greater
    /// than `latest_event_id` (and than the snapshot's, when present).
    Subscribed {
        events: Vec<SequencedTurnEvent>,
        #[serde(default)]
        latest_event_id: Option<u64>,
        #[serde(default)]
        gap_detected: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snapshot: Option<StreamSnapshotData>,
    },
    /// Answer to [`Request::ProviderList`].
    ProviderList {
        providers: Vec<ProviderStatus>,
    },
    /// Answer to [`Request::ListModels`].
    ModelList {
        active: String,
        models: Vec<ModelInfo>,
    },
    /// Answer to [`Request::ContextReport`]. The labels are the five of [`crate::CONTEXT_LABELS`];
    /// no shard name, key or tier name is ever sent.
    ContextReport {
        budget_tokens: u64,
        used_tokens: u64,
        parts: Vec<ContextPart>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_rebase: Option<ContextRebase>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_cache_hit_pct: Option<f64>,
        untrusted_sources: u32,
        /// True when the total is the daemon's estimate rather than provider-reported.
        estimated: bool,
        /// True when the split into the five parts is the daemon's estimate. Always true today:
        /// even with a provider-reported total, the parts are estimates scaled to it. Absent on
        /// the wire when true (an old daemon's answer reads as true).
        #[serde(default = "split_estimated_default", skip_serializing_if = "is_true")]
        split_estimated: bool,
        /// Notes in the mounted memory that were written from files and whose files have
        /// changed since, by the store's own staleness (they carry a "may be out of date" mark
        /// in the context). Absent on the wire when 0 (and from an old daemon).
        #[serde(default, skip_serializing_if = "is_zero_u32")]
        stale_notes: u32,
    },
    /// Answer to [`Request::AgathoReport`].
    AgathoReport {
        report: Box<AgathoReport>,
    },
    /// Answer to [`Request::ApperceptionExport`]: one JSON object per line, oldest first,
    /// cut at about 8 MiB (`truncated`; the newest are the ones left out).
    ApperceptionExport {
        lines: Vec<String>,
        #[serde(default)]
        truncated: bool,
    },
    /// Answer to [`Request::ApperceptionStats`].
    ApperceptionStats {
        /// `(kind, count, with an outcome)` per question kind.
        kinds: Vec<(String, u64, u64)>,
        /// Whether recording is switched on.
        recording: bool,
    },
    Error {
        code: String,
        message: String,
    },
}

/// Active-turn telemetry events captured in [`TurnEventRingBuffer`] for TUI reconnect replay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TurnEventKind {
    TurnStarted {
        exchange_seq: u64,
    },
    TextDelta {
        text: String,
    },
    ReasoningDelta {
        text: String,
    },
    ToolCallStarted {
        tool_call_id: String,
        /// This model response emitted visible text before this call.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        follows_response: bool,
        tool_name: String,
        /// At most 200 characters of the call arguments, redacted by the daemon.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        args_preview: Option<String>,
    },
    ToolCallFinished {
        tool_call_id: String,
        is_error: bool,
        /// At most 200 characters of the tool output, redacted by the daemon.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
    },
    StopBlocked {
        reason: String,
        retry_count: usize,
    },
    SteerInjected {
        message: String,
    },
    AttentionUpdate {
        lane: AttentionLane,
        summary: String,
    },
    TurnFinished {
        outcome: TurnOutcome,
    },
    /// After each LLM call.
    Usage {
        model: String,
        usage: UsageReport,
    },
    /// Full status, published when any status field changes (see PROTOCOL-V1 section 6).
    StatusChanged {
        status: DaemonStatusSnapshot,
    },
    ApprovalRequested {
        approval: PendingApproval,
    },
    ApprovalResolved {
        id: String,
        approved: bool,
    },
    /// The active model changed.
    ModelChanged {
        model: String,
    },
    /// A context rebase happened at the start of a turn; `trigger` is the trigger's name.
    RebasePerformed {
        trigger: String,
    },
    /// The daemon took a prompt into a turn (also one submitted by another connection or a
    /// schedule). `source` is `user` for the interactive user, else the source tag.
    UserMessage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to: Option<ConversationNodeRef>,
        text: String,
        source: String,
        queue_mode: SubmitQueueMode,
    },
    /// Pushed only to a subscriber that fell behind; never stored in the ring.
    Gap {
        latest_event_id: Option<u64>,
    },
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

fn split_estimated_default() -> bool {
    true
}

fn is_true(b: &bool) -> bool {
    *b
}

fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}
