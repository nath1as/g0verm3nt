//! The apperception record against a real `DaemonHost` and a scripted transport:
//! ARCHITECTURE 11.2, APPERCEPTION-MODEL.md stage 0.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agd_proto::{AgathoReport, AgathoWindow, Request, Response, SubmitQueueMode};
use agd_providers::MockTransport;
use agd_runtime::apperception::SCHEMA_SENTINEL as APPERCEPTION_SENTINEL;
use agd_runtime::config::{AgdConfig, EffectorMode};
use agd_runtime::daemon::{DaemonHost, DaemonHostConfig};
use agd_runtime::ipc::{ClientInfo, UnixIpcClient};
use agd_runtime::telemetry::store::SCHEMA_SENTINEL as TELEMETRY_SENTINEL;
use serde_json::{Value, json};

const MARKER: &str = "MARKER-7731-qx";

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
        self.config_with(mode, transport, |_| {})
    }

    fn config_with(
        &self,
        mode: EffectorMode,
        transport: Arc<MockTransport>,
        tweak: impl FnOnce(&mut AgdConfig),
    ) -> DaemonHostConfig {
        let mut agd = AgdConfig {
            default_model: "anthropic:claude-sonnet-4-5".to_string(),
            idle_sleep_grace_ms: 60_000,
            effector: mode,
            ..AgdConfig::default()
        };
        agd.providers.anthropic.api_key = Some("sk-ant-test-daemon-secret-123456".to_string());
        tweak(&mut agd);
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


async fn export(client: &mut UnixIpcClient, question: Option<&str>) -> Vec<Value> {
    match client
        .request(Request::ApperceptionExport { question: question.map(str::to_string), since_days: None })
        .await
        .unwrap()
    {
        Response::ApperceptionExport { lines, truncated } => {
            assert!(!truncated);
            lines.iter().map(|l| serde_json::from_str(l).unwrap()).collect()
        }
        other => panic!("unexpected {other:?}"),
    }
}

async fn report(client: &mut UnixIpcClient, window: AgathoWindow) -> AgathoReport {
    match client.request(Request::AgathoReport { window }).await.unwrap() {
        Response::AgathoReport { report } => *report,
        other => panic!("unexpected {other:?}"),
    }
}

fn ambiguous_prompt() -> String {
    format!(
        "Please look at how the session handling and the cache layer interact, {MARKER}, and tell me \
         whether the retry logic in the client is still needed now that the server deduplicates requests."
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_records_its_decision_and_fills_in_the_outcome() {
    let env = Env::new();
    let transport = Arc::new(MockTransport::new());
    transport.push_sse_chunks(sse_text("hello there"));
    let daemon = DaemonHost::start(env.config(EffectorMode::Local, transport)).await.unwrap();
    let (mut client, _) = env.client().await;
    run_turn(&mut client, "hello", "hello there").await;

    let records = export(&mut client, None).await;
    assert_eq!(records.len(), 1, "{records:?}");
    let r = &records[0];
    assert_eq!(r["kind"], "route");
    assert_eq!(r["inputs"]["request"], "hello");
    assert_eq!(r["by"], "rules");
    assert!(r["confidence_bps"].as_u64().unwrap() >= 5_500);
    assert_eq!(r["turn_id"], 1);
    assert_eq!(r["outcome"]["turn_outcome"], "completed");
    assert_eq!(r["outcome"]["tool_errors"], 0);
    assert_eq!(r["outcome"]["rerun"], false);
    assert!(r["options"]["tier"].is_array());

    match client.request(Request::ApperceptionStats).await.unwrap() {
        Response::ApperceptionStats { kinds, recording } => {
            assert!(recording);
            assert_eq!(kinds, vec![("route".to_string(), 1, 1)]);
        }
        other => panic!("{other:?}"),
    }
    // Numbers in the report: one question, answered by rules, with its outcome.
    let rep = report(&mut client, AgathoWindow::Day).await;
    let d = rep.apperception.iter().find(|d| d.kind == "route").expect("route section");
    assert_eq!((d.asked, d.by_rules, d.by_model, d.by_fallback), (1, 1, 0, 0));
    assert_eq!((d.outcomes, d.completed), (1, 1));
    assert_eq!(report(&mut client, AgathoWindow::Turn).await.apperception[0].asked, 1);
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unsure_prompt_asks_the_router_model_under_the_decider_role() {
    let env = Env::new();
    let transport = Arc::new(MockTransport::new());
    // The classifier call comes first, then the turn itself.
    transport.push_sse_chunks(sse_text(r#"{"tier":"standard","strategy":"batch","conf":9000}"#));
    transport.push_sse_chunks(sse_text("the answer"));
    let cfg = env.config_with(EffectorMode::Local, transport, |agd| {
        agd.decider.router_model = Some("anthropic:claude-sonnet-4-5".to_string());
    });
    let daemon = DaemonHost::start(cfg).await.unwrap();
    let (mut client, _) = env.client().await;
    run_turn(&mut client, &ambiguous_prompt(), "the answer").await;

    let records = export(&mut client, Some("route")).await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["by"], json!({ "model": "anthropic:claude-sonnet-4-5" }));
    assert_eq!(records[0]["confidence_bps"], 9_000);
    let rep = report(&mut client, AgathoWindow::Day).await;
    let roles: Vec<&str> = rep.cost.by_role.iter().map(|r| r.role.as_str()).collect();
    assert!(roles.contains(&"decider") && roles.contains(&"mind"), "{roles:?}");
    let d = &rep.apperception[0];
    assert_eq!((d.asked, d.by_model, d.by_rules, d.by_fallback), (1, 1, 0, 0));
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unsure_prompt_without_a_router_model_takes_the_cautious_fallback() {
    let env = Env::new();
    let transport = Arc::new(MockTransport::new());
    transport.push_sse_chunks(sse_text("the answer"));
    let daemon = DaemonHost::start(env.config(EffectorMode::Local, transport)).await.unwrap();
    let (mut client, _) = env.client().await;
    run_turn(&mut client, &ambiguous_prompt(), "the answer").await;
    let records = export(&mut client, None).await;
    assert_eq!(records[0]["by"], json!({ "fallback": "no_responder" }));
    assert_eq!(records[0]["answer"]["strategy"], "batch_edit_verify");
    assert_eq!(records[0]["answer"]["tier"], "standard");
    let rep = report(&mut client, AgathoWindow::Day).await;
    assert_eq!(rep.apperception[0].by_fallback, 1);
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_record_history_is_its_own_never_in_telemetry_and_never_in_the_prompt() {
    let env = Env::new();
    let transport = Arc::new(MockTransport::new());
    transport.push_sse_chunks(sse_text("first reply"));
    transport.push_sse_chunks(sse_text("second reply"));
    let daemon = DaemonHost::start(env.config(EffectorMode::Local, transport.clone())).await.unwrap();
    let (mut client, _) = env.client().await;
    run_turn(&mut client, &format!("hello {MARKER}"), "first reply").await;
    transport.take_recorded();
    run_turn(&mut client, "hello again", "second reply").await;

    // What the model was sent for the second turn is the materialised context.
    let bodies: Vec<String> = transport
        .take_recorded()
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .collect();
    assert_eq!(bodies.len(), 1);
    let body = &bodies[0];
    for needle in [APPERCEPTION_SENTINEL, "confidence_bps", "decided_by", "latency_ms", "\"rec/", "route"] {
        assert!(!body.contains(needle), "{needle:?} in the prompt");
    }
    // The first turn's words are in it exactly once: as the conversation, not as a second copy
    // from the record.
    assert_eq!(body.matches(MARKER).count(), 1, "{body}");

    // Every report window, as text: numbers only.
    for w in AgathoWindow::ALL {
        let text = serde_json::to_string(&report(&mut client, w).await).unwrap();
        assert!(!text.contains(MARKER) && !text.contains("hello"), "{text}");
    }
    drop(client);
    daemon.shutdown().await.unwrap();

    let mut files = Vec::new();
    files_under(&env.store.join("aex"), &mut files);
    let dirs_with = |needle: &str| -> std::collections::BTreeSet<PathBuf> {
        files
            .iter()
            .filter(|f| contains(&std::fs::read(f).unwrap_or_default(), needle))
            .map(|f| f.parent().unwrap().to_path_buf())
            .collect()
    };
    let record_dirs = dirs_with(APPERCEPTION_SENTINEL);
    let telemetry_dirs = dirs_with(TELEMETRY_SENTINEL);
    assert_eq!(record_dirs.len(), 1, "{record_dirs:?}");
    assert_eq!(telemetry_dirs.len(), 1, "{telemetry_dirs:?}");
    assert_ne!(record_dirs, telemetry_dirs, "two different Histories");
    let record_dir = record_dirs.iter().next().unwrap();
    let telemetry_dir = telemetry_dirs.iter().next().unwrap();
    let in_dir = |dir: &Path, needle: &str| {
        files
            .iter()
            .filter(|f| f.starts_with(dir))
            .any(|f| contains(&std::fs::read(f).unwrap(), needle))
    };
    assert!(in_dir(record_dir, MARKER), "the record keeps the user's words");
    assert!(!in_dir(telemetry_dir, MARKER), "telemetry never does");
    // No shard directory holds the record either.
    let others = files.iter().filter(|f| !f.starts_with(record_dir)).filter(|f| contains(&std::fs::read(f).unwrap_or_default(), MARKER));
    for f in others {
        // Only the conversation (the Continuum shard) holds the words.
        assert!(!contains(&std::fs::read(f).unwrap(), APPERCEPTION_SENTINEL), "{}", f.display());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_off_switch_writes_no_record_and_the_prompt_is_unchanged() {
    let mut prompts = Vec::new();
    for record in [true, false] {
        let env = Env::new();
        let transport = Arc::new(MockTransport::new());
        transport.push_sse_chunks(sse_text("only reply"));
        let cfg = env.config_with(EffectorMode::Local, transport.clone(), |agd| {
            agd.apperception.record = record;
        });
        let daemon = DaemonHost::start(cfg).await.unwrap();
        let (mut client, _) = env.client().await;
        run_turn(&mut client, &format!("hello {MARKER}"), "only reply").await;
        let n = export(&mut client, None).await.len();
        assert_eq!(n, usize::from(record));
        match client.request(Request::ApperceptionStats).await.unwrap() {
            Response::ApperceptionStats { recording, .. } => assert_eq!(recording, record),
            other => panic!("{other:?}"),
        }
        // Telemetry still counts the decision.
        assert_eq!(report(&mut client, AgathoWindow::Day).await.apperception[0].asked, 1);
        let bodies: Vec<String> =
            transport.take_recorded().iter().map(|r| String::from_utf8_lossy(&r.body).into_owned()).collect();
        prompts.push(bodies);
        drop(client);
        daemon.shutdown().await.unwrap();
    }
    // Nothing sent for the turn depends on the record: same request count and the same
    // tools and system text up to the volatile parts (timestamps, ids).
    assert_eq!(prompts[0].len(), prompts[1].len());
    let strip = |s: &str| -> usize { s.matches(MARKER).count() };
    assert_eq!(strip(&prompts[0][0]), strip(&prompts[1][0]));
    assert_eq!(prompts[0][0].len(), prompts[1][0].len(), "the same bytes go to the model");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn is_command_is_recorded_only_when_switched_on() {
    for on in [false, true] {
        let env = Env::new();
        let transport = Arc::new(MockTransport::new());
        transport.push_sse_chunks(sse_text("shown"));
        let cfg = env.config_with(EffectorMode::Local, transport, |agd| agd.apperception.is_command = on);
        let daemon = DaemonHost::start(cfg).await.unwrap();
        let (mut client, _) = env.client().await;
        run_turn(&mut client, "show the agatho report", "shown").await;
        let found = export(&mut client, Some("is_command")).await;
        if on {
            assert_eq!(found.len(), 1);
            assert_eq!(found[0]["answer"]["name"], "/agatho");
            assert_eq!(found[0]["by"], "rules");
            assert!(found[0].get("outcome").is_none(), "nothing acts on it, so there is no outcome");
            let rep = report(&mut client, AgathoWindow::Day).await;
            assert!(rep.apperception.iter().any(|d| d.kind == "is_command" && d.asked == 1));
        } else {
            assert!(found.is_empty());
        }
        // The route decision is recorded either way.
        assert_eq!(export(&mut client, Some("route")).await.len(), 1);
        drop(client);
        daemon.shutdown().await.unwrap();
    }
}
