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
        operation: None,
        why: None,
        offered: Vec::new(),
    }
}

/// An approval carrying an engine question: the additive `operation`, `why` and `offered`.
fn engine_approval() -> PendingApproval {
    use agd_proto::{ApprovalAnswer, OfferedAnswer};
    let offer = |answer, rule: Option<&str>| OfferedAnswer {
        answer,
        rule: rule.map(str::to_string),
    };
    PendingApproval {
        operation: Some("run command".into()),
        why: Some("destructive action: recursive or forced removal".into()),
        offered: vec![
            offer(ApprovalAnswer::Once, None),
            offer(ApprovalAnswer::Here, Some("allow exec \"rm -rf build\" sandbox=confined \u{b7} in ~/proj")),
            offer(ApprovalAnswer::Everywhere, Some("allow exec \"rm -rf build\" sandbox=confined \u{b7} everywhere")),
            offer(ApprovalAnswer::No, None),
            offer(ApprovalAnswer::Never, Some("deny exec \"rm -rf build\" \u{b7} everywhere")),
        ],
        ..approval()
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
        worker_activity: Vec::new(),
        recent_workers: Vec::new(),
        tasks: Vec::new(),
        pending_questions: Vec::new(),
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
            IpcRequest::SubmitPrompt { reply_to: None,
                workspace: None,
                source: "tui".into(),
                mode: SubmitQueueMode::StartOrSteer,
                message: "do it".into(),
                model_alias: Some("smart".into()),
            },
        ),
        (
            "submit_prompt_follow_up",
            IpcRequest::SubmitPrompt { reply_to: None,
                workspace: None,
                source: "cli".into(),
                mode: SubmitQueueMode::FollowUp,
                message: "later".into(),
                model_alias: None,
            },
        ),
        (
            "submit_prompt_steer",
            IpcRequest::SubmitPrompt { reply_to: None,
                workspace: None,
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
                answer: None,
            },
        ),
        (
            "resolve_approval_answer",
            IpcRequest::ResolveApproval {
                id: "appr-1".into(),
                approve: true,
                note: None,
                answer: Some(agd_proto::ApprovalAnswer::Here),
            },
        ),
        (
            "secret_index",
            IpcRequest::SecretIndex {
                secrets: vec![agd_proto::SecretEntry {
                    name: "GITHUB_TOKEN".into(),
                    description: "GitHub token for the gh CLI".into(),
                }],
            },
        ),
        (
            "opened_folders",
            IpcRequest::OpenedFolders {
                folders: vec![agd_proto::effect::FolderEntry {
                    path: "/home/me/Code/other".into(),
                    mode: "auto".into(),
                }],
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
                capabilities: vec![],
            },
        ),
        (
            "hello_capabilities",
            IpcRequest::Hello {
                protocol_version: 1,
                client: ClientInfo::new("golem", "0.1.0"),
                capabilities: vec!["effector.v1".into()],
            },
        ),
        ("effector_attach", IpcRequest::EffectorAttach { host: host_info() }),
        ("provider_list", IpcRequest::ProviderList),
        (
            "provider_set_credential",
            IpcRequest::ProviderSetCredential {
                provider: "synthetic".into(),
                secret: agd_proto::Secret::new("sk-FAKE-not-a-real-key-0000"),
            },
        ),
        ("provider_clear", IpcRequest::ProviderClear { provider: "synthetic".into() }),
        ("list_models", IpcRequest::ListModels),
        ("context_report", IpcRequest::ContextReport),
        ("agatho_report_turn", IpcRequest::AgathoReport { window: agd_proto::AgathoWindow::Turn }),
        ("agatho_report_day", IpcRequest::AgathoReport { window: agd_proto::AgathoWindow::Day }),
        ("set_model", IpcRequest::SetModel { model: "synthetic:hf:zai-org/GLM-5.3".into() }),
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
                transcript: vec![],
                partial_text: None,
                partial_reasoning: None,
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
                    transcript: vec![],
                    partial_text: None,
                    partial_reasoning: None,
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
        (
            "provider_list",
            IpcResponse::ProviderList {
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
            },
        ),
        (
            "model_list",
            IpcResponse::ModelList {
                active: "synthetic:syn:small:text".into(),
                models: vec![
                    agd_proto::ModelInfo {
                        spec: "synthetic:syn:small:text".into(),
                        provider: "synthetic".into(),
                        aliases: vec!["small".into()],
                        available: true,
                        is_default: true,
                        note: Some("live catalogue unavailable; showing built-in models".into()),
                        context_length: None,
                        input_per_mtok_usd: None,
                        output_per_mtok_usd: None,
                    },
                    agd_proto::ModelInfo {
                        spec: "openai:gpt-x".into(),
                        provider: "openai".into(),
                        aliases: vec![],
                        available: false,
                        is_default: false,
                        note: None,
                        context_length: None,
                        input_per_mtok_usd: None,
                        output_per_mtok_usd: None,
                    },
                ],
            },
        ),
        (
            "model_list_priced",
            IpcResponse::ModelList {
                active: "synthetic:syn:small:text".into(),
                models: vec![agd_proto::ModelInfo {
                    spec: "synthetic:syn:small:text".into(),
                    provider: "synthetic".into(),
                    aliases: vec!["flash".into()],
                    available: true,
                    is_default: true,
                    note: None,
                    context_length: Some(196_608),
                    input_per_mtok_usd: Some(0.1),
                    output_per_mtok_usd: Some(0.5),
                }],
            },
        ),
        (
            "context_report",
            IpcResponse::ContextReport {
                budget_tokens: 128_000,
                used_tokens: 52_800,
                parts: ["instructions", "tools", "memory", "conversation", "files and tool results"]
                    .iter()
                    .zip([6_200u64, 4_100, 11_800, 18_300, 12_400])
                    .map(|(label, tokens)| agd_proto::ContextPart { label: (*label).into(), tokens })
                    .collect(),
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
        (
            "context_report_estimated",
            IpcResponse::ContextReport {
                budget_tokens: 128_000,
                used_tokens: 0,
                parts: ["instructions", "tools", "memory", "conversation", "files and tool results"]
                    .iter()
                    .map(|label| agd_proto::ContextPart { label: (*label).into(), tokens: 0 })
                    .collect(),
                last_rebase: None,
                last_cache_hit_pct: None,
                untrusted_sources: 2,
                estimated: true,
                split_estimated: true,
                stale_notes: 0,
            },
        ),
        (
            "context_report_split_exact",
            IpcResponse::ContextReport {
                budget_tokens: 128_000,
                used_tokens: 52_800,
                parts: vec![agd_proto::ContextPart { label: "instructions".into(), tokens: 52_800 }],
                last_rebase: None,
                last_cache_hit_pct: Some(71.0),
                untrusted_sources: 0,
                estimated: false,
                split_estimated: false,
                stale_notes: 0,
            },
        ),
        (
            "agatho_report_priced",
            IpcResponse::AgathoReport {
                report: Box::new({
                    let mut r = agatho_report();
                    r.cost.pricing_known = true;
                    r.cost.price_source = Some("live catalogue 2026-12-01".into());
                    r.per_model[0].pricing_known = true;
                    r.per_model[0].price_source = Some("live catalogue 2026-12-01".into());
                    r.notes =
                        vec!["prices are the provider's list prices; a subscription may bill differently".into()];
                    r
                }),
            },
        ),
        ("agatho_report", IpcResponse::AgathoReport { report: Box::new(agatho_report()) }),
        (
            "agatho_report_empty",
            IpcResponse::AgathoReport {
                report: Box::new(agd_proto::AgathoReport {
                    window: agd_proto::AgathoWindow::Hour,
                    generated_ms: 1_700_000_000_000,
                    first_ms: None,
                    last_ms: None,
                    calls: 0,
                    turns: 0,
                    cost: agd_proto::CostSection { pricing_known: true, ..Default::default() },
                    cache: Default::default(),
                    context: Default::default(),
                    savings: agd_proto::SavingsSection { small_sample: true, ..Default::default() },
                    quality: Default::default(),
                    latency: Default::default(),
                    per_model: vec![],
                    apperception: vec![],
                    verified: None,
                    notes: vec!["no calls of the mind in this window; no baseline estimate".into()],
                }),
            },
        ),
        (
            "error_unavailable",
            IpcResponse::Error {
                code: "unavailable".into(),
                message: "not available for a hosted mind".into(),
            },
        ),
    ];
    for (name, value) in &cases {
        check(&format!("ipc_response.{name}"), value);
    }
}

fn agatho_report() -> agd_proto::AgathoReport {
    use agd_proto::*;
    AgathoReport {
        window: AgathoWindow::Day,
        generated_ms: 1_700_000_000_000,
        first_ms: Some(1_699_990_000_000),
        last_ms: Some(1_699_999_900_000),
        calls: 41,
        turns: 9,
        cost: CostSection {
            billed_usd: 0.0412,
            input_tokens: 182_000,
            cached_read_tokens: 448_000,
            cache_write_tokens: 21_000,
            output_tokens: 9_100,
            reasoning_tokens: 1_200,
            pricing_known: false,
            price_source: None,
            by_role: vec![
                RoleCost { role: "mind".into(), calls: 39, billed_usd: 0.04 },
                RoleCost { role: "subagent".into(), calls: 2, billed_usd: 0.0012 },
            ],
        },
        cache: CacheSection {
            hit_rate_pct: Some(71.0),
            after_rebase_hit_pct: Some(38.0),
            rebases: 2,
            rebases_by_trigger: vec![
                TriggerCount { trigger: "free_ttl_expired".into(), count: 1 },
                TriggerCount { trigger: "hysteresis".into(), count: 1 },
            ],
        },
        context: ContextSection {
            tool_output_raw_chars: 312_000,
            tool_output_kept_chars: 41_000,
            elided_outputs: 23,
            rereads_after_elision: 1,
            overflow_recoveries: 0,
            avg_prompt_tokens: 31_000,
            delta_answers: 0,
        },
        savings: SavingsSection {
            figures: vec![
                SavingFigure {
                    name: "cost".into(),
                    kind: FigureKind::Estimated,
                    percent: 64.0,
                    actual: 0.0412,
                    baseline: 0.114,
                    unit: "usd".into(),
                },
                SavingFigure {
                    name: "input_tokens".into(),
                    kind: FigureKind::Estimated,
                    percent: 58.0,
                    actual: 630_000.0,
                    baseline: 1_500_000.0,
                    unit: "tokens".into(),
                },
            ],
            baseline: Some(BaselineSection {
                linear_cached_usd: 0.114,
                linear_uncached_usd: 0.31,
                linear_cached_prompt_tokens: 1_500_000,
                linear_uncached_prompt_tokens: 1_500_000,
                compactions: 1,
                overflows: 0,
            }),
            actual_mind_usd: 0.04,
            excluded_calls: 2,
            excluded_usd: 0.0012,
            calls: 39,
            turns: 9,
            small_sample: true,
            assumptions: vec!["same steps and outputs".into(), "raw tool output capped at 30k chars".into()],
        },
        quality: QualitySection {
            turns: 9,
            turns_completed: 9,
            tool_calls: 57,
            tool_errors: 3,
            tools: vec![ToolCount { tool: "fs_read".into(), calls: 30, errors: 1, malformed: 0, repaired: 0, deltas: 0 }],
            edits_attempted: 6,
            edits_applied: 6,
            verify_runs: 5,
            verify_passed: 4,
            steers: 1,
            interventions: 1,
            ..Default::default()
        },
        latency: LatencySection {
            first_token_median_ms: Some(900),
            first_token_p95_ms: Some(2_400),
            turn_median_ms: Some(14_000),
            turn_p95_ms: Some(51_000),
        },
        per_model: vec![ModelSection {
            model: "synthetic:syn:small:text".into(),
            calls: 41,
            billed_usd: 0.0412,
            pricing_known: false,
            price_source: None,
            input_tokens: 182_000,
            cached_read_tokens: 448_000,
            cache_write_tokens: 21_000,
            output_tokens: 9_100,
            chars_per_token: Some(3.8),
        }],
        apperception: vec![],
        verified: Some(VerifiedResult {
            date: "2026-12-01".into(),
            model: "synthetic:syn:small:text".into(),
            tasks: 24,
            repeats: 3,
            solve_rate_a: 0.83,
            solve_rate_b: 0.85,
            cost_saving_pct: 61.5,
            cost_saving_ci: [52.0, 70.1],
            solve_diff_pts: -2.0,
            solve_diff_ci: [-6.5, 2.1],
            margin_pts: 3.0,
            claim_supported: false,
            detail: None,
        }),
        notes: vec!["price unknown for synthetic:syn:small:text, cost uses the default rate".into()],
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
            TurnEventKind::ToolCallStarted { follows_response: false, tool_call_id: "tc1".into(), tool_name: "bash".into(), args_preview: None },
        ),
        (
            "tool_call_finished",
            TurnEventKind::ToolCallFinished { tool_call_id: "tc1".into(), is_error: false, summary: None },
        ),
        (
            "tool_call_started_preview",
            TurnEventKind::ToolCallStarted {
                follows_response: false,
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
        (
            "approval_requested_engine",
            TurnEventKind::ApprovalRequested { approval: engine_approval() },
        ),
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
        (
            "user_message",
            TurnEventKind::UserMessage { node_id: None, reply_to: None,
                text: "hello".into(),
                source: "cron".into(),
                queue_mode: SubmitQueueMode::FollowUp,
            },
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

fn host_info() -> agd_proto::effect::HostInfo {
    agd_proto::effect::HostInfo {
        host_id: "0123456789abcdef0123456789abcdef".into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        home: "/home/u".into(),
        workspace_root: "/home/u/proj".into(),
        temp_dir: "/tmp".into(),
        sandbox: agd_proto::effect::SandboxCapabilities {
            bwrap_path: Some("/usr/bin/bwrap".into()),
            bwrap_available: true,
            bwrap_error: None,
            landlock_lsm_enabled: false,
            landlock_abi: None,
        },
        has_git: true,
        has_rg: false,
    }
}

#[test]
fn hello_without_capabilities_serializes_exactly_as_before() {
    let hello = IpcRequest::Hello {
        protocol_version: 1,
        client: ClientInfo::new("golem", "0.1.0"),
        capabilities: vec![],
    };
    let value = serde_json::to_value(&hello).unwrap();
    assert!(value.get("capabilities").is_none(), "{value}");
    // An old client's hello (no field) still parses.
    let old: IpcRequest = serde_json::from_value(serde_json::json!({
        "kind": "hello", "protocol_version": 1, "client": {"name": "x", "version": "1"}
    }))
    .unwrap();
    assert_eq!(old, hello.clone().tap_name("x", "1"));
}

trait TapName {
    fn tap_name(self, name: &str, version: &str) -> Self;
}

impl TapName for IpcRequest {
    fn tap_name(self, name: &str, version: &str) -> Self {
        match self {
            IpcRequest::Hello { protocol_version, capabilities, .. } => IpcRequest::Hello {
                protocol_version,
                client: ClientInfo::new(name, version),
                capabilities,
            },
            other => other,
        }
    }
}

#[test]
fn golden_effect_bodies_and_frames() {
    use agd_proto::effect::{
        EffectErrorCode, EffectRequest, EffectResponse, FileContent, SandboxOpts, SandboxProfile,
        WriteExpectation,
    };
    use agd_proto::{CresBody, SreqBody};

    let ops: Vec<(&str, EffectRequest)> = vec![
        ("fs_realpath", EffectRequest::FsRealpath { path: "/home/u/proj/link/x".into() }),
        (
            "folder_open",
            EffectRequest::FolderOpen { path: "/home/u/other".into(), user_named: true, implicit: false },
        ),
        (
            "fs_write_approved",
            EffectRequest::FsWrite {
                path: "/home/u/proj/a.txt".into(),
                content: FileContent::Utf8("hi\n".into()),
                create_dirs: true,
                expect: WriteExpectation::Absent,
                approval: Some("apr-000001".into()),
            },
        ),
        (
            "exec_approved",
            EffectRequest::Exec {
                argv: vec!["/bin/sh".into(), "-c".into(), "cargo test".into()],
                cwd: "/home/u/proj".into(),
                stdin: None,
                env: vec![],
                timeout_ms: 60_000,
                max_output_bytes: 1_048_576,
                sandbox: SandboxProfile::WorktreeRwNetDisabled,
                sandbox_opts: SandboxOpts {
                    worktree_dir: Some("/home/u/proj".into()),
                    ..SandboxOpts::default()
                },
                approval: Some("apr-000002".into()),
                secrets: vec![],
            },
        ),
        (
            "exec_secrets",
            EffectRequest::Exec {
                argv: vec!["/bin/sh".into(), "-c".into(), "gh pr list".into()],
                cwd: "/home/u/proj".into(),
                stdin: None,
                env: vec![],
                timeout_ms: 30_000,
                max_output_bytes: 1_048_576,
                sandbox: SandboxProfile::WorktreeRwNetDisabled,
                sandbox_opts: SandboxOpts {
                    worktree_dir: Some("/home/u/proj".into()),
                    ..SandboxOpts::default()
                },
                approval: None,
                secrets: vec!["GITHUB_TOKEN".into()],
            },
        ),
        ("cancel", EffectRequest::Cancel { op_id: 4 }),
    ];
    for (name, op) in &ops {
        check(&format!("effect_request.{name}"), op);
        check(&format!("sreq_body.effect_{name}"), &SreqBody::Effect { op: op.clone() });
    }
    let results: Vec<(&str, EffectResponse)> = vec![
        ("realpath", EffectResponse::Realpath { path: Some("/home/u/proj/x".into()) }),
        ("realpath_none", EffectResponse::Realpath { path: None }),
        (
            "folder",
            EffectResponse::Folder {
                path: "/home/u/other".into(),
                entries: vec!["src/".into(), "README.md".into()],
                entries_truncated: false,
                opened: vec![agd_proto::effect::FolderEntry {
                    path: "/home/u/other".into(),
                    mode: "auto".into(),
                }],
            },
        ),
        ("cancelled", EffectResponse::Cancelled),
        (
            "denied_by_guard",
            EffectResponse::Error {
                code: EffectErrorCode::DeniedByGuard,
                message: "access to .env files is denied".into(),
            },
        ),
    ];
    for (name, result) in &results {
        check(&format!("effect_response.{name}"), result);
        check(&format!("cres_body.effect_{name}"), &CresBody::Effect { result: result.clone() });
    }
    // Whole frames as they travel.
    check(
        "frame.sreq_effect",
        &Frame::Sreq {
            id: 3,
            body: SreqBody::Effect { op: ops[0].1.clone() }.to_value(),
        },
    );
    check(
        "frame.cres_effect",
        &Frame::Cres {
            id: 3,
            body: CresBody::Effect { result: results[0].1.clone() }.to_value(),
        },
    );
    // The literal wire shape named in the spec.
    assert_eq!(
        serde_json::to_value(SreqBody::Effect { op: EffectRequest::Cancel { op_id: 4 } }).unwrap(),
        serde_json::json!({"kind": "effect", "op": {"op": "cancel", "op_id": 4}})
    );
    assert_eq!(
        serde_json::to_value(CresBody::Effect { result: EffectResponse::Cancelled }).unwrap(),
        serde_json::json!({"kind": "effect", "result": {"res": "cancelled"}})
    );
}

#[test]
fn provider_request_debug_and_golden_never_reveal_more_than_the_wire_carries() {
    let req = IpcRequest::ProviderSetCredential {
        provider: "synthetic".into(),
        secret: agd_proto::Secret::new("sk-FAKE-not-a-real-key-0000"),
    };
    let debug = format!("{req:?}");
    assert!(!debug.contains("sk-FAKE"), "{debug}");
    assert!(debug.contains("<redacted>"), "{debug}");
    let pretty = format!("{req:#?}");
    assert!(!pretty.contains("sk-FAKE"), "{pretty}");
}

#[test]
fn golden_transcript_items() {
    use agd_proto::{NoticeKind, ToolStatus, TranscriptItem};
    let notice = |name: &str, kind| (format!("notice_{name}"), TranscriptItem::Notice { kind, text: "text".into() });
    let mut cases: Vec<(String, TranscriptItem)> = vec![
        (
            "user".into(),
            TranscriptItem::User { node_id: None, reply_to: None,
                text: "hello".into(),
                source: "cron".into(),
                queue_mode: SubmitQueueMode::StartOrSteer,
                ts_ms: 1_700_000_000_000,
            },
        ),
        ("assistant".into(), TranscriptItem::Assistant { node: None, text: "hi there".into() }),
        ("reasoning".into(), TranscriptItem::Reasoning { text: "hmm".into(), duration_ms: 4000 }),
        (
            "tool_running".into(),
            TranscriptItem::Tool {
                follows_response: false,
                tool_call_id: "tc1".into(),
                name: "bash".into(),
                args_preview: Some("{\"command\":\"ls\"}".into()),
                status: ToolStatus::Running,
                summary: None,
            },
        ),
        (
            "tool_ok".into(),
            TranscriptItem::Tool {
                follows_response: false,
                tool_call_id: "tc1".into(),
                name: "bash".into(),
                args_preview: None,
                status: ToolStatus::Ok,
                summary: Some("3 files".into()),
            },
        ),
        (
            "tool_error".into(),
            TranscriptItem::Tool {
                follows_response: false,
                tool_call_id: "tc2".into(),
                name: "bash".into(),
                args_preview: None,
                status: ToolStatus::Error,
                summary: Some("not run".into()),
            },
        ),
        (
            "turn_end".into(),
            TranscriptItem::TurnEnd {
                outcome: TurnOutcome::Completed,
                usage: usage(),
                model: "anthropic:claude-sonnet".into(),
                duration_ms: 3200,
            },
        ),
    ];
    cases.push(notice("stop_blocked", NoticeKind::StopBlocked));
    cases.push(notice("steer", NoticeKind::Steer));
    cases.push(notice("rebase", NoticeKind::Rebase));
    cases.push(notice("model_changed", NoticeKind::ModelChanged));
    cases.push(notice("attention", NoticeKind::Attention));
    cases.push(notice("info", NoticeKind::Info));
    cases.push(notice("error", NoticeKind::Error));
    for (name, value) in &cases {
        check(&format!("transcript_item.{name}"), value);
    }
}

#[test]
fn golden_stream_snapshot_with_transcript() {
    use agd_proto::TranscriptItem;
    let snap = IpcResponse::StreamSnapshot(StreamSnapshotData {
        committed_lines: vec!["User: hi".into()],
        provisional_buffer: "part".into(),
        status: status(),
        latest_event_id: Some(12),
        transcript: vec![
            TranscriptItem::User { node_id: None, reply_to: None,
                text: "hi".into(),
                source: "user".into(),
                queue_mode: SubmitQueueMode::StartOrSteer,
                ts_ms: 1,
            },
            TranscriptItem::Assistant { node: None, text: "yo".into() },
        ],
        partial_text: Some("part".into()),
        partial_reasoning: Some("thinking".into()),
    });
    check("ipc_response.stream_snapshot_transcript", &snap);
}
