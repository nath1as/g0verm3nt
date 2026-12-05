//! `/agatho` and `/context` against a real `DaemonHost` and a scripted transport:
//! GOLEM-UX.md 4.3 and AGATHO-METRICS.md section 7.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agd_proto::{AgathoReport, AgathoWindow, FigureKind, Request, Response, SubmitQueueMode};
use agd_providers::MockTransport;
use agd_runtime::config::{AgdConfig, EffectorMode};
use agd_runtime::daemon::{DaemonHost, DaemonHostConfig, RunningDaemon};
use agd_runtime::ipc::{ClientInfo, UnixIpcClient};
use agd_runtime::telemetry::store::{MemoryStore, SCHEMA_SENTINEL};
use serde_json::json;

fn sse_text(text: &str) -> Vec<String> {
    let escaped = serde_json::to_string(text).unwrap();
    vec![
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"model\":\"claude-sonnet-4-5\",\"role\":\"assistant\",\"usage\":{\"input_tokens\":60,\"cache_read_input_tokens\":20,\"cache_creation_input_tokens\":0,\"output_tokens\":0}}}\n\n".to_string(),
        format!("event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":{escaped}}}}}\n\n"),
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n".to_string(),
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":12}}\n\n".to_string(),
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_string(),
    ]
}

fn sse_tool(id: &str, name: &str, args: serde_json::Value) -> Vec<String> {
    let block = json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":id,"name":name,"input":args}});
    vec![
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m_tool\",\"model\":\"claude-sonnet-4-5\",\"role\":\"assistant\",\"usage\":{\"input_tokens\":50,\"cache_read_input_tokens\":10,\"cache_creation_input_tokens\":0,\"output_tokens\":0}}}\n\n".to_string(),
        format!("event: content_block_start\ndata: {block}\n\n"),
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n".to_string(),
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":20}}\n\n".to_string(),
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_string(),
    ]
}

struct Env {
    _dir: tempfile::TempDir,
    sock: PathBuf,
    store: PathBuf,
    ws: PathBuf,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        Self {
            sock: dir.path().join("run/agd.sock"),
            store: dir.path().join("store"),
            ws,
            _dir: dir,
        }
    }

    fn config(&self, mode: EffectorMode, transport: Arc<MockTransport>) -> DaemonHostConfig {
        let mut agd = AgdConfig {
            default_model: "anthropic:claude-sonnet-4-5".to_string(),
            idle_sleep_grace_ms: 60_000,
            effector: mode,
            ..AgdConfig::default()
        };
        agd.providers.anthropic.api_key = Some("sk-ant-test-daemon-secret-123456".to_string());
        DaemonHostConfig::new(&self.sock, &self.store)
            .with_workspace_root(&self.ws)
            .with_agd_config(agd)
            .with_transport_override(transport)
    }

    async fn client(&self) -> (UnixIpcClient, Vec<String>) {
        let (c, w) = UnixIpcClient::connect_unix(&self.sock, ClientInfo::new("test", "0"))
            .await
            .unwrap();
        (c, w.capabilities)
    }
}

async fn wait_done(client: &mut UnixIpcClient, needle: &str) {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let s = client.stream_snapshot().await.unwrap();
            if s.status.continuum_idle && s.committed_lines.iter().any(|l| l.contains(needle)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("turn did not finish with {needle:?}"));
}

async fn run_turn(client: &mut UnixIpcClient, prompt: &str, needle: &str) {
    client
        .submit_prompt("cli", SubmitQueueMode::StartOrSteer, prompt, None)
        .await
        .unwrap();
    wait_done(client, needle).await;
}

async fn report(client: &mut UnixIpcClient, window: AgathoWindow) -> AgathoReport {
    match client.request(Request::AgathoReport { window }).await.unwrap() {
        Response::AgathoReport { report } => *report,
        other => panic!("unexpected {other:?}"),
    }
}

async fn context(client: &mut UnixIpcClient) -> Response {
    client.request(Request::ContextReport).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_daemon_reports_context_and_agatho_and_totals_survive_a_restart() {
    let env = Env::new();
    // The mock provider reports only 80 input tokens for the entire second prompt.
    // Use enough file content for its proportional share to exceed one token.
    std::fs::write(env.ws.join("notes.txt"), "alpha beta gamma delta\n".repeat(32)).unwrap();
    let transport = Arc::new(MockTransport::new());
    transport.push_sse_chunks(sse_tool("t1", "fs_read", json!({"path": "notes.txt"})));
    transport.push_sse_chunks(sse_text("read it, all good"));
    let daemon = DaemonHost::start(env.config(EffectorMode::Local, transport)).await.unwrap();
    let (mut client, caps) = env.client().await;
    for cap in ["shards", "context", "agatho.v1"] {
        assert!(caps.iter().any(|c| c == cap), "{cap} in {caps:?}");
    }
    run_turn(&mut client, "read notes.txt please", "read it, all good").await;

    // /context: the five fixed labels, in order, never shard or tier names.
    let Response::ContextReport { budget_tokens, used_tokens, parts, untrusted_sources, estimated, last_cache_hit_pct, .. } =
        context(&mut client).await
    else {
        panic!("context report")
    };
    let labels: Vec<&str> = parts.iter().map(|p| p.label.as_str()).collect();
    assert_eq!(labels, ["instructions", "tools", "memory", "conversation", "files and tool results"]);
    assert_eq!(budget_tokens, 128_000);
    assert!(used_tokens > 0);
    assert_eq!(parts.iter().map(|p| p.tokens).sum::<u64>(), used_tokens);
    assert!(parts[1].tokens > 0, "the tools are counted");
    assert!(parts[4].tokens > 0, "the file read is counted as a tool result");
    assert_eq!(untrusted_sources, 0);
    assert!(!estimated, "the provider reported usage, so the total is provider-reported");
    assert!(last_cache_hit_pct.is_some());

    // /agatho over the last day.
    let rep = report(&mut client, AgathoWindow::Day).await;
    assert_eq!(rep.calls, 2);
    assert_eq!(rep.turns, 1);
    assert_eq!(rep.quality.turns_completed, 1);
    assert_eq!(rep.quality.tool_calls, 1);
    assert_eq!(rep.quality.tools[0].tool, "fs_read");
    assert!(rep.cost.billed_usd > 0.0);
    assert_eq!(rep.cost.by_role[0].role, "mind");
    assert!(rep.cost.pricing_known);
    assert!(rep.savings.figures.iter().any(|f| f.kind == FigureKind::Estimated));
    assert!(rep.savings.small_sample);
    assert!(rep.latency.turn_median_ms.is_some());
    assert!(rep.savings.baseline.is_some());
    // The turn window is the same single turn.
    let turn = report(&mut client, AgathoWindow::Turn).await;
    assert_eq!((turn.calls, turn.turns), (2, 1));
    let status = client.status().await.unwrap();
    assert_eq!(status.llm_calls, 2);
    let billed = status.total_billed_usd;
    assert!((billed - rep.cost.billed_usd).abs() < 1e-12);
    drop(client);
    daemon.shutdown().await.unwrap();

    // Restart on the same store: lifetime totals are seeded from the roll-ups.
    let daemon2 = DaemonHost::start(env.config(EffectorMode::Local, Arc::new(MockTransport::new())))
        .await
        .unwrap();
    let (mut client2, _) = env.client().await;
    let status2 = client2.status().await.unwrap();
    assert_eq!(status2.llm_calls, 2);
    assert!((status2.total_billed_usd - billed).abs() < 1e-12);
    assert_eq!(status2.total_usage.cached_input_tokens, status.total_usage.cached_input_tokens);
    let all = report(&mut client2, AgathoWindow::All).await;
    assert_eq!(all.calls, 2);
    assert_eq!(report(&mut client2, AgathoWindow::Day).await.calls, 2);
    // A fresh process has no context in memory yet: the report still has its five labels.
    let Response::ContextReport { parts, estimated, .. } = context(&mut client2).await else {
        panic!("context report")
    };
    assert_eq!(parts.len(), 5);
    assert!(estimated);
    drop(client2);
    daemon2.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hosted_mind_refuses_shard_requests_hides_the_capability_and_still_reports() {
    let env = Env::new();
    let transport = Arc::new(MockTransport::new());
    transport.push_sse_chunks(sse_text("hosted hello"));
    let daemon = DaemonHost::start(env.config(EffectorMode::Client, transport)).await.unwrap();
    let (mut client, caps) = env.client().await;
    assert!(!caps.iter().any(|c| c == "shards"), "{caps:?}");
    assert!(caps.iter().any(|c| c == "context") && caps.iter().any(|c| c == "agatho.v1"));
    for req in [
        Request::ShardMount { shard: agd_proto::ShardId::Topic("t".into()), mount_name: None, pinned: false },
        Request::ShardUnmount { target: "t".into() },
        Request::ShardRefresh { target: None },
        Request::ShardList,
    ] {
        match client.request(req.clone()).await.unwrap() {
            Response::Error { code, message } => {
                assert_eq!(code, "unavailable", "{req:?}");
                assert_eq!(message, "not available for a hosted mind");
            }
            other => panic!("{req:?} -> {other:?}"),
        }
    }
    // The status snapshot keeps its shard list.
    assert!(client.status().await.unwrap().shards.is_empty());
    run_turn(&mut client, "say hi", "hosted hello").await;
    let rep = report(&mut client, AgathoWindow::Day).await;
    assert_eq!((rep.calls, rep.turns), (1, 1));
    assert!(matches!(context(&mut client).await, Response::ContextReport { .. }));
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_daemon_still_manages_shards() {
    let env = Env::new();
    let daemon = DaemonHost::start(env.config(EffectorMode::Local, Arc::new(MockTransport::new())))
        .await
        .unwrap();
    let (mut client, _) = env.client().await;
    assert!(client.shard_list().await.unwrap().is_empty());
    client.shard_mount(agd_proto::ShardId::External("feed".into()), Some("feed".into()), false).await.unwrap();
    assert_eq!(client.shard_list().await.unwrap().len(), 1);
    // An untrusted source shows up in the context report as a count, never by name.
    let Response::ContextReport { untrusted_sources, .. } = context(&mut client).await else {
        panic!("context report")
    };
    assert_eq!(untrusted_sources, 1);
    drop(client);
    daemon.shutdown().await.unwrap();
}

fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            files_under(&p, out);
        } else {
            out.push(p);
        }
    }
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle.as_bytes())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_content_reaches_the_telemetry_history_or_any_report() {
    const MARKER: &str = "MARKER-5521-zq";
    let env = Env::new();
    std::fs::write(env.ws.join(format!("{MARKER}.txt")), format!("file body with {MARKER}\nsecond line\n")).unwrap();
    let transport = Arc::new(MockTransport::new());
    transport.push_sse_chunks(sse_tool("t1", "fs_read", json!({"path": format!("{MARKER}.txt")})));
    transport.push_sse_chunks(sse_text(&format!("the reply mentions {MARKER}")));
    let daemon = DaemonHost::start(env.config(EffectorMode::Local, transport)).await.unwrap();
    let (mut client, _) = env.client().await;
    run_turn(&mut client, &format!("please read {MARKER}.txt, {MARKER}"), &format!("the reply mentions {MARKER}")).await;

    let mut reports = Vec::new();
    for w in AgathoWindow::ALL {
        reports.push(serde_json::to_string(&report(&mut client, w).await).unwrap());
    }
    reports.push(format!("{:?}", context(&mut client).await));
    for r in &reports {
        assert!(!r.contains(MARKER), "{r}");
    }
    // The turn really did carry the marker through the prompt, the tool and the reply.
    let snap = client.stream_snapshot().await.unwrap();
    let transcript = serde_json::to_string(&snap.transcript).unwrap();
    assert!(transcript.matches(MARKER).count() >= 4, "{transcript}");
    drop(client);
    daemon.shutdown().await.unwrap();

    // The telemetry History is the one whose files hold the schema sentinel.
    let mut files = Vec::new();
    files_under(&env.store.join("aex"), &mut files);
    let telemetry_dirs: std::collections::BTreeSet<PathBuf> = files
        .iter()
        .filter(|f| contains(&std::fs::read(f).unwrap_or_default(), SCHEMA_SENTINEL))
        .map(|f| f.parent().unwrap().to_path_buf())
        .collect();
    assert_eq!(telemetry_dirs.len(), 1, "exactly one telemetry History: {telemetry_dirs:?}");
    let dir = telemetry_dirs.iter().next().unwrap();
    let mut checked = 0;
    for f in files.iter().filter(|f| f.starts_with(dir)) {
        let bytes = std::fs::read(f).unwrap();
        assert!(!contains(&bytes, MARKER), "marker in telemetry file {}", f.display());
        checked += 1;
    }
    assert!(checked >= 3, "the telemetry History has files");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_telemetry_store_does_not_fail_the_turn_and_notes_say_so() {
    let env = Env::new();
    let store = MemoryStore::new();
    store.set_failing(true);
    let transport = Arc::new(MockTransport::new());
    transport.push_sse_chunks(sse_text("the turn completes anyway"));
    let daemon = DaemonHost::start(env.config(EffectorMode::Local, transport).with_telemetry_store(store.clone()))
        .await
        .unwrap();
    let (mut client, _) = env.client().await;
    run_turn(&mut client, "hello", "the turn completes anyway").await;
    let rep = report(&mut client, AgathoWindow::Day).await;
    let note = rep.notes.iter().find(|n| n.starts_with("telemetry errors")).expect("a telemetry note");
    assert!(note.contains("the turns were not affected"), "{note}");
    assert_eq!(client.status().await.unwrap().llm_calls, 1);
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[allow(dead_code)]
fn _assert_send(_: &RunningDaemon) {}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_list_prices_price_the_first_turn_and_the_report_names_their_source() {
    let env = Env::new();
    // The last known prices, as an earlier run saved them beside the vault.
    std::fs::create_dir_all(&env.store).unwrap();
    std::fs::write(
        env.store.join("pricing.json"),
        r#"{"version":1,"providers":{"anthropic":{"fetched_ms":1790000000000,"models":[
            {"id":"claude-sonnet-4-5","price":{"input":1.0,"output":2.0,"cache_read":0.5,"cache_write":0.0},"context_length":200000}]}}}"#,
    )
    .unwrap();
    let transport = Arc::new(MockTransport::new());
    transport.push_sse_chunks(sse_text("priced reply"));
    let daemon = DaemonHost::start(env.config(EffectorMode::Local, transport)).await.unwrap();
    let (mut client, _) = env.client().await;
    run_turn(&mut client, "hello", "priced reply").await;

    let rep = report(&mut client, AgathoWindow::Hour).await;
    let expected = (rep.cost.input_tokens as f64 * 1.0
        + rep.cost.cached_read_tokens as f64 * 0.5
        + rep.cost.output_tokens as f64 * 2.0)
        / 1e6;
    assert!(expected > 0.0 && (rep.cost.billed_usd - expected).abs() < 1e-12, "{} vs {expected}", rep.cost.billed_usd);
    assert!(rep.cost.pricing_known);
    assert_eq!(rep.cost.price_source.as_deref(), Some("live catalogue 2026-09-21"));
    let model = rep.per_model.iter().find(|m| m.model == "anthropic:claude-sonnet-4-5").unwrap();
    assert_eq!(model.price_source.as_deref(), Some("live catalogue 2026-09-21"));
    assert!(rep.notes.iter().any(|n| n.contains("list prices; a subscription may bill differently")), "{:?}", rep.notes);
    // The baseline of the same call is priced with those prices too (the estimate exists and is finite).
    let cost = rep.savings.figures.iter().find(|f| f.name == "cost").unwrap();
    assert!(cost.baseline > 0.0 && cost.percent.is_finite());

    // /context: the total is provider-reported, the split is always an estimate.
    let Response::ContextReport { estimated, split_estimated, .. } = context(&mut client).await else {
        panic!("context report expected");
    };
    assert!(!estimated && split_estimated);
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_note_written_from_a_file_that_changed_is_counted_in_the_context_report() {
    use agd_aex::AexBackend;
    use agd_core::backend::ContinuumBackend;
    use agd_core::schema::{Prop, ShardId};

    let env = Env::new();
    std::fs::write(env.ws.join("notes.txt"), "alpha\nbeta\n").unwrap();
    let transport = Arc::new(MockTransport::new());
    transport.push_sse_chunks(sse_tool("t1", "fs_read", json!({"path": "notes.txt"})));
    transport.push_sse_chunks(sse_text("read it"));
    let daemon = DaemonHost::start(env.config(EffectorMode::Local, transport)).await.unwrap();
    let (mut client, _) = env.client().await;
    run_turn(&mut client, "read notes.txt please", "read it").await;
    let Response::ContextReport { stale_notes, .. } = context(&mut client).await else {
        panic!("context report")
    };
    assert_eq!(stale_notes, 0);
    drop(client);
    daemon.shutdown().await.unwrap();

    // Between two runs: a note written from the file the mind read (as `shard_write` with
    // `from` does), in the memory that is mounted.
    {
        let mut b = AexBackend::open(&env.store).unwrap();
        let project = b
            .known_shards()
            .unwrap()
            .into_iter()
            .find(|s| matches!(s, ShardId::Project(_)))
            .expect("the read observed the file in a project shard");
        b.put_derived(&project, "notes/n", Prop::Text, b"notes.txt holds two words", &["notes.txt".to_string()])
            .unwrap();
        if b.mounts(&ShardId::Continuum).unwrap().iter().all(|m| m.target != project) {
            let head = b.head_time(&project).unwrap();
            b.mount(&ShardId::Continuum, "project", &project, head, true).unwrap();
        }
        assert!(b.stale_notes(&project).unwrap().is_empty());
        b.flush().unwrap();
    }
    // A touch changes nothing; a change of content does. The daemon's refresh at the start of a
    // turn (the disk is outside the store) is what lets the store see it.
    std::fs::write(env.ws.join("notes.txt"), "alpha\nbeta\n").unwrap();
    let transport = Arc::new(MockTransport::new());
    transport.push_sse_chunks(sse_text("touched"));
    transport.push_sse_chunks(sse_text("changed"));
    let daemon = DaemonHost::start(env.config(EffectorMode::Local, transport)).await.unwrap();
    let (mut client, _) = env.client().await;
    run_turn(&mut client, "anything", "touched").await;
    let Response::ContextReport { stale_notes, .. } = context(&mut client).await else {
        panic!("context report")
    };
    assert_eq!(stale_notes, 0, "an mtime-only change leaves the note current");
    std::fs::write(env.ws.join("notes.txt"), "alpha\ngamma\n").unwrap();
    run_turn(&mut client, "and again", "changed").await;
    let Response::ContextReport { stale_notes, .. } = context(&mut client).await else {
        panic!("context report")
    };
    assert_eq!(stale_notes, 1);
    drop(client);
    daemon.shutdown().await.unwrap();
}
