//! Golden JSON fixtures pinning the IPC wire format. Run with `UPDATE_GOLDEN=1` to regenerate.

use std::fmt::Debug;
use std::path::PathBuf;

use agd_core::policy::ActionCategory;
use agd_core::pricing::UsageReport;
use agd_core::schema::{AttentionLane, ShardId, TaintLevel, TurnOutcome};
use agd_runtime::ipc::{
    CleanReport, ClientInfo, DaemonStatusSnapshot, Frame, InferRequest, InferResponse, IpcRequest, IpcResponse,
    IpcShardSummary, SequencedTurnEvent, StreamSnapshotData, SubmitQueueMode, TurnEventKind,
};
use agd_runtime::scheduler::{Intention, PendingApproval};
use serde::Serialize;
use serde::de::DeserializeOwned;

fn golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

fn check<T: Serialize + DeserializeOwned + PartialEq + Debug>(name: &str, value: &T) {
    let path = golden_dir().join(format!("{name}.json"));
    let mut json = serde_json::to_string_pretty(value).expect("serialize");
    json.push('\n');
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, &json).expect("write golden");
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("missing golden {}: {e} (run with UPDATE_GOLDEN=1)", path.display()));
    assert_eq!(json, expected, "golden mismatch for {name}");
    let back: T = serde_json::from_str(&expected).expect("deserialize golden");
    assert_eq!(&back, value, "golden roundtrip mismatch for {name}");
}

fn usage() -> UsageReport {
    UsageReport {
        input_tokens: 100,
        cached_input_tokens: 200,
        cache_write_tokens: 30,
        output_tokens: 40,
        reasoning_tokens: 5,
        latency_ms: 1234,
    }
}

fn approval() -> PendingApproval {
    PendingApproval {
        id: "appr-1".into(),
        category: ActionCategory::HostShell,
        target: "rm -rf /tmp/x".into(),
        reason: "needs human".into(),
        taint: TaintLevel::UntrustedExternal,
        requested_ms: 1_700_000_000_000,
    }
}

fn shard_summary() -> IpcShardSummary {
    IpcShardSummary {
        mount_name: "proj".into(),
        shard: ShardId::Project("abc123".into()),
        pinned_time: 42,
        pinned: true,
        stale: false,
        taint: TaintLevel::LocalRepo,
    }
}

fn status() -> DaemonStatusSnapshot {
    DaemonStatusSnapshot {
        continuum_idle: false,
        active_model: "claude-sonnet".into(),
        effective_taint: TaintLevel::LocalRepo,
        kv_cache_hit_pct: 87.5,
        total_billed_usd: 1.25,
        total_usage: usage(),
        llm_calls: 7,
        active_workers: 2,
        pending_approvals: vec![approval()],
        queued_steers: 1,
        queued_follow_ups: 3,
        shards: vec![shard_summary()],
        intentions_count: 4,
        sleep_triggers: 9,
    }
}

fn event(kind: TurnEventKind) -> SequencedTurnEvent {
    SequencedTurnEvent {
        event_id: 11,
        timestamp_ms: 1_700_000_000_123,
        kind,
    }
}

#[test]
fn golden_ipc_request() {
    let infer = InferRequest {
        model_alias: "fast".into(),
        system_prompt: Some("be brief".into()),
        prompt: "hello".into(),
        json_mode: true,
        no_hooks: true,
        max_output_tokens: Some(256),
        temperature: Some(0.5),
    };
    let cases: Vec<(&str, IpcRequest)> = vec![
        ("infer", IpcRequest::Infer(infer)),
        ("steer", IpcRequest::Steer { message: "go left".into() }),
        ("follow_up", IpcRequest::FollowUp { message: "then test".into() }),
        ("client_attach", IpcRequest::ClientAttach { last_seen_event_id: Some(5) }),
        ("client_detach", IpcRequest::ClientDetach),
        ("ping", IpcRequest::Ping),
        (
            "submit_prompt",
            IpcRequest::SubmitPrompt {
                source: "tui".into(),
                mode: SubmitQueueMode::StartOrSteer,
                message: "do it".into(),
                model_alias: Some("smart".into()),
            },
        ),
        (
            "submit_prompt_follow_up",
            IpcRequest::SubmitPrompt {
                source: "cli".into(),
                mode: SubmitQueueMode::FollowUp,
                message: "later".into(),
                model_alias: None,
            },
        ),
        (
            "submit_prompt_steer",
            IpcRequest::SubmitPrompt {
                source: "cli".into(),
                mode: SubmitQueueMode::Steer,
                message: "now".into(),
                model_alias: None,
            },
        ),
        ("clean", IpcRequest::Clean),
        (
            "shard_mount",
            IpcRequest::ShardMount {
                shard: ShardId::External("web".into()),
                mount_name: Some("w".into()),
                pinned: true,
            },
        ),
        ("shard_unmount", IpcRequest::ShardUnmount { target: "w".into() }),
        ("shard_refresh", IpcRequest::ShardRefresh { target: Some("w".into()) }),
        ("shard_list", IpcRequest::ShardList),
        ("status", IpcRequest::Status),
        (
            "resolve_approval",
            IpcRequest::ResolveApproval {
                id: "appr-1".into(),
                approve: true,
                note: Some("ok".into()),
            },
        ),
        (
            "intention_add",
            IpcRequest::IntentionAdd {
                intention: Intention::interval("i1", "check mail", 60_000, 1_700_000_060_000, 1_700_000_000_000),
            },
        ),
        ("intention_list", IpcRequest::IntentionList),
        ("intention_cancel", IpcRequest::IntentionCancel { id: "i1".into() }),
        ("stream_snapshot", IpcRequest::StreamSnapshot),
        ("shutdown", IpcRequest::Shutdown),
        ("subscribe", IpcRequest::Subscribe { since_event_id: Some(5) }),
        ("subscribe_fresh", IpcRequest::Subscribe { since_event_id: None }),
        ("unsubscribe", IpcRequest::Unsubscribe),
        (
            "hello",
            IpcRequest::Hello {
                protocol_version: 1,
                client: ClientInfo::new("golem", "0.1.0"),
            },
        ),
    ];
    for (name, value) in &cases {
        check(&format!("ipc_request.{name}"), value);
    }
}

#[test]
fn golden_ipc_response() {
    let cases: Vec<(&str, IpcResponse)> = vec![
        (
            "infer",
            IpcResponse::Infer(InferResponse {
                model: "claude-sonnet".into(),
                output_text: "{\"a\":1}".into(),
                json_output: Some(serde_json::json!({"a": 1})),
                usage: usage(),
                no_hooks_enforced: true,
            }),
        ),
        (
            "ack",
            IpcResponse::Ack { accepted: true, detail: Some("queued".into()) },
        ),
        (
            "attach_replay",
            IpcResponse::AttachReplay {
                events: vec![event(TurnEventKind::TurnStarted { exchange_seq: 3 })],
                latest_event_id: Some(11),
                gap_detected: true,
            },
        ),
        ("pong", IpcResponse::Pong { continuum_idle: true }),
        (
            "clean",
            IpcResponse::Clean(CleanReport {
                unmounted_external: vec!["web".into()],
                effective_taint: TaintLevel::TrustedUser,
                rebased: true,
            }),
        ),
        ("shard_list", IpcResponse::ShardList { shards: vec![shard_summary()] }),
        ("status", IpcResponse::Status(status())),
        (
            "intention_list",
            IpcResponse::IntentionList {
                intentions: vec![
                    Intention::once("i2", "once", 1_700_000_000_500, 1_700_000_000_000),
                    Intention::interval("i1", "check mail", 60_000, 1_700_000_060_000, 1_700_000_000_000),
                ],
            },
        ),
        (
            "stream_snapshot",
            IpcResponse::StreamSnapshot(StreamSnapshotData {
                committed_lines: vec!["line one".into(), "line two".into()],
                provisional_buffer: "partial".into(),
                status: status(),
                latest_event_id: Some(11),
            }),
        ),
        (
            "error",
            IpcResponse::Error { code: "bad_request".into(), message: "nope".into() },
        ),
        (
            "subscribed",
            IpcResponse::Subscribed {
                events: vec![event(TurnEventKind::TurnStarted { exchange_seq: 3 })],
                latest_event_id: Some(11),
                gap_detected: false,
                snapshot: None,
            },
        ),
        (
            "subscribed_snapshot",
            IpcResponse::Subscribed {
                events: vec![],
                latest_event_id: Some(11),
                gap_detected: true,
                snapshot: Some(StreamSnapshotData {
                    committed_lines: vec!["line one".into()],
                    provisional_buffer: String::new(),
                    status: status(),
                    latest_event_id: Some(11),
                }),
            },
        ),
        (
            "welcome",
            IpcResponse::Welcome {
                protocol_version: 1,
                server_version: "0.1.0".into(),
                capabilities: vec!["infer".into(), "shards".into()],
                continuum_id: "00ff".into(),
                latest_event_id: Some(41),
            },
        ),
    ];
    for (name, value) in &cases {
        check(&format!("ipc_response.{name}"), value);
    }
}

#[test]
fn golden_turn_event_kind() {
    let cases: Vec<(&str, TurnEventKind)> = vec![
        ("turn_started", TurnEventKind::TurnStarted { exchange_seq: 3 }),
        ("text_delta", TurnEventKind::TextDelta { text: "hi".into() }),
        ("reasoning_delta", TurnEventKind::ReasoningDelta { text: "hmm".into() }),
        (
            "tool_call_started",
            TurnEventKind::ToolCallStarted { tool_call_id: "tc1".into(), tool_name: "bash".into(), args_preview: None },
        ),
        (
            "tool_call_finished",
            TurnEventKind::ToolCallFinished { tool_call_id: "tc1".into(), is_error: false, summary: None },
        ),
        (
            "tool_call_started_preview",
            TurnEventKind::ToolCallStarted {
                tool_call_id: "tc1".into(),
                tool_name: "bash".into(),
                args_preview: Some("{\"command\":\"ls\"}".into()),
            },
        ),
        (
            "tool_call_finished_summary",
            TurnEventKind::ToolCallFinished {
                tool_call_id: "tc1".into(),
                is_error: true,
                summary: Some("exit 1".into()),
            },
        ),
        ("usage", TurnEventKind::Usage { model: "anthropic:claude-sonnet".into(), usage: usage() }),
        ("status_changed", TurnEventKind::StatusChanged { status: status() }),
        ("approval_requested", TurnEventKind::ApprovalRequested { approval: approval() }),
        ("approval_resolved", TurnEventKind::ApprovalResolved { id: "appr-1".into(), approved: false }),
        ("model_changed", TurnEventKind::ModelChanged { model: "smart".into() }),
        ("rebase_performed", TurnEventKind::RebasePerformed { trigger: "free_ttl_expired".into() }),
        ("gap", TurnEventKind::Gap { latest_event_id: Some(99) }),
        (
            "stop_blocked",
            TurnEventKind::StopBlocked { reason: "tests fail".into(), retry_count: 2 },
        ),
        ("steer_injected", TurnEventKind::SteerInjected { message: "left".into() }),
        (
            "attention_update",
            TurnEventKind::AttentionUpdate { lane: AttentionLane::Now, summary: "approve?".into() },
        ),
        (
            "turn_finished",
            TurnEventKind::TurnFinished { outcome: TurnOutcome::BlockedByStop { reason: "r".into() } },
        ),
        (
            "turn_finished_completed",
            TurnEventKind::TurnFinished { outcome: TurnOutcome::Completed },
        ),
    ];
    for (name, value) in &cases {
        check(&format!("turn_event_kind.{name}"), value);
        check(&format!("sequenced_turn_event.{name}"), &event(value.clone()));
    }
}

#[test]
fn golden_frame() {
    let cases: Vec<(&str, Frame)> = vec![
        ("req", Frame::Req { id: 7, body: IpcRequest::Status }),
        (
            "res",
            Frame::Res { id: 7, body: IpcResponse::Pong { continuum_idle: true } },
        ),
        (
            "evt",
            Frame::Evt { id: 11, body: event(TurnEventKind::TextDelta { text: "hi".into() }) },
        ),
        (
            "sreq",
            Frame::Sreq { id: 1, body: serde_json::json!({"op": "example", "args": [1, 2]}) },
        ),
        (
            "cres",
            Frame::Cres {
                id: 1,
                body: serde_json::json!({"error": {"code": "unsupported", "message": "no"}}),
            },
        ),
    ];
    for (name, value) in &cases {
        check(&format!("frame.{name}"), value);
    }
}
