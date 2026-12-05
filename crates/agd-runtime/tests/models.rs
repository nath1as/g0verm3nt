//! `ListModels` / `SetModel` (docs/specs/GOLEM-UX.md section 4.2) against a real `DaemonHost` and
//! a scripted transport.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agd_client::{ClientError, ServerMessage};
use agd_proto::{SubmitQueueMode, TurnEventKind};
use agd_providers::{
    BoxByteStream, HttpRequest, HttpTransport, MockTransport, ProviderError,
    types::ProviderFuture,
};
use agd_runtime::config::AgdConfig;
use agd_runtime::daemon::{DaemonHost, DaemonHostConfig, RunningDaemon};
use agd_runtime::ipc::{ClientInfo, UnixIpcClient};
use bytes::Bytes;
use tokio::sync::Notify;

fn text_chunks(text: &str) -> Vec<String> {
    let escaped = serde_json::to_string(text).unwrap();
    vec![
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"model\":\"m\",\"role\":\"assistant\",\"usage\":{\"input_tokens\":60,\"cache_read_input_tokens\":20,\"cache_creation_input_tokens\":0,\"output_tokens\":0}}}\n\n".to_string(),
        format!("event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":{escaped}}}}}\n\n"),
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n".to_string(),
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":12}}\n\n".to_string(),
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_string(),
    ]
}

/// Default model synthetic, and every provider's key environment variable pointed at a name
/// that is not set, so the developer's own environment cannot leak into a test.
fn base_config() -> AgdConfig {
    let mut cfg = AgdConfig {
        default_model: "synthetic:syn:small:text".to_string(),
        idle_sleep_grace_ms: 60_000,
        ..AgdConfig::default()
    };
    cfg.providers.anthropic.api_key_env = "AGD_TEST_UNSET_ANTHROPIC".into();
    cfg.providers.openai.api_key_env = "AGD_TEST_UNSET_OPENAI".into();
    cfg.providers.gemini.api_key_env = "AGD_TEST_UNSET_GEMINI".into();
    cfg.providers.synthetic.api_key_env = "AGD_TEST_UNSET_SYNTHETIC".into();
    cfg
}

struct Env {
    _dir: tempfile::TempDir,
    sock: PathBuf,
    store: PathBuf,
    workspace: PathBuf,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        Self {
            sock: dir.path().join("run/agd.sock"),
            store: dir.path().join("store"),
            workspace,
            _dir: dir,
        }
    }

    fn config(&self, agd: AgdConfig, transport: Arc<dyn HttpTransport>) -> DaemonHostConfig {
        DaemonHostConfig::new(&self.sock, &self.store)
            .with_workspace_root(&self.workspace)
            .with_agd_config(agd)
            .with_transport_override(transport)
    }

    async fn client(&self) -> UnixIpcClient {
        UnixIpcClient::connect_unix(&self.sock, ClientInfo::new("test", "0"))
            .await
            .unwrap()
            .0
    }
}

async fn start(cfg: DaemonHostConfig) -> RunningDaemon {
    DaemonHost::start(cfg).await.unwrap()
}

fn remote_code(err: ClientError) -> (String, String) {
    match err {
        ClientError::Remote { code, message } => (code, message),
        other => panic!("expected a remote error, got {other:?}"),
    }
}

async fn wait_turn_done(client: &mut UnixIpcClient, needle: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let s = client.stream_snapshot().await.unwrap();
            if s.status.continuum_idle && s.committed_lines.iter().any(|l| l.contains(needle)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("turn should complete");
}

fn header<'a>(req: &'a HttpRequest, name: &str) -> Option<&'a str> {
    req.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle.as_bytes())
}


/// Answers every call with the same text; the call numbered `gated` waits for `release`.
struct GatedTransport {
    recorded: Mutex<Vec<HttpRequest>>,
    queue: Mutex<VecDeque<Vec<Bytes>>>,
    gated: usize,
    started: Arc<Notify>,
    release: Arc<Notify>,
}

impl HttpTransport for GatedTransport {
    fn post_stream<'a>(&'a self, req: HttpRequest) -> ProviderFuture<'a, Result<BoxByteStream, ProviderError>> {
        let index = {
            let mut rec = self.recorded.lock().unwrap();
            rec.push(req);
            rec.len() - 1
        };
        let chunks = self.queue.lock().unwrap().pop_front().unwrap_or_default();
        Box::pin(async move {
            if index == self.gated {
                self.started.notify_one();
                self.release.notified().await;
            }
            Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))) as BoxByteStream)
        })
    }
}


const SYN_KEY: &str = "syn-config-key-1234567";
const ANT_KEY: &str = "ant-config-key-1234567";

fn keyed_config() -> AgdConfig {
    let mut cfg = base_config();
    cfg.providers.synthetic.api_key = Some(SYN_KEY.into());
    cfg.providers.anthropic.api_key = Some(ANT_KEY.into());
    cfg
}

/// Only the inference requests (model-list GETs are recorded too).
fn posts(recorded: Vec<HttpRequest>) -> Vec<HttpRequest> {
    recorded.into_iter().filter(|r| r.method == agd_providers::HttpMethod::Post).collect()
}

fn body_model(req: &HttpRequest) -> String {
    let v: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
    v["model"].as_str().unwrap().to_string()
}

/// Events that arrive on `sub` within `wait`.
async fn drain_events(sub: &mut UnixIpcClient, wait: Duration) -> Vec<TurnEventKind> {
    let mut out = Vec::new();
    while let Ok(Ok(Some(ServerMessage::Event(ev)))) = tokio::time::timeout(wait, sub.next_event()).await {
        out.push(ev.kind);
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_models_capability_is_advertised_and_list_models_answers_over_the_wire() {
    let env = Env::new();
    let transport = Arc::new(MockTransport::new());
    transport.push_get_body("api.anthropic.com", br#"{"data":[{"id":"claude-live-9"}]}"#.to_vec());
    let daemon = start(env.config(keyed_config(), transport.clone())).await;
    let (mut client, welcome) =
        UnixIpcClient::connect_unix(&env.sock, ClientInfo::new("test", "0")).await.unwrap();
    assert!(welcome.capabilities.iter().any(|c| c == "models"));

    let (active, models) = client.list_models().await.unwrap();
    assert_eq!(active, "synthetic:syn:small:text");
    assert!(models.iter().any(|m| m.spec == "anthropic:claude-live-9" && m.available));
    assert!(models.iter().any(|m| m.spec == "openai:gpt-4o" && !m.available));
    assert!(models.iter().any(|m| m.spec == "synthetic:syn:small:text" && m.is_default && m.available));
    let wire = serde_json::to_string(&models).unwrap();
    assert!(!wire.contains(ANT_KEY) && !wire.contains(SYN_KEY));

    // The failing providers' notes carry no body or key either.
    let (_, again) = client.list_models().await.unwrap();
    let note = again.iter().find(|m| m.provider == "synthetic").unwrap().note.clone();
    assert_eq!(note.as_deref(), Some("live catalogue unavailable; showing built-in models"));
    let wire = serde_json::to_string(&again).unwrap();
    assert!(!wire.contains(ANT_KEY) && !wire.contains(SYN_KEY));
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_model_while_idle_takes_effect_at_once_and_is_announced() {
    let env = Env::new();
    let transport = Arc::new(MockTransport::new());
    transport.push_sse_chunks(text_chunks("from haiku"));
    let mut cfg = keyed_config();
    cfg.decider.enabled = true;
    cfg.decider.fast_model = Some("synthetic:syn:small:text".into());
    cfg.decider.deep_model = Some("synthetic:syn:small:text".into());
    let daemon = start(env.config(cfg, transport.clone())).await;
    let mut client = env.client().await;
    let mut sub = env.client().await;
    sub.subscribe(None).await.unwrap();

    let detail = client.set_model("haiku").await.unwrap();
    assert_eq!(detail, "model set to anthropic:claude-haiku-4-5");
    assert_eq!(client.status().await.unwrap().active_model, "anthropic:claude-haiku-4-5");
    let events = drain_events(&mut sub, Duration::from_millis(400)).await;
    assert!(events.iter().any(|k| matches!(k, TurnEventKind::ModelChanged { model } if model == "anthropic:claude-haiku-4-5")));
    assert!(events.iter().any(|k| matches!(k, TurnEventKind::StatusChanged { status } if status.active_model == "anthropic:claude-haiku-4-5")));
    let (active, _) = client.list_models().await.unwrap();
    assert_eq!(active, "anthropic:claude-haiku-4-5");

    // The same choice again changes nothing and emits no ModelChanged.
    client.set_model("anthropic:claude-haiku-4-5").await.unwrap();
    let events = drain_events(&mut sub, Duration::from_millis(300)).await;
    assert!(!events.iter().any(|k| matches!(k, TurnEventKind::ModelChanged { .. })));

    // Configured tier models must not override a concrete model chosen with SetModel.
    client
        .submit_prompt(
            "cli",
            SubmitQueueMode::StartOrSteer,
            "deep security audit across all crates",
            None,
        )
        .await
        .unwrap();
    wait_turn_done(&mut client, "from haiku").await;
    let recorded = posts(transport.take_recorded());
    assert_eq!(body_model(&recorded[0]), "claude-haiku-4-5");
    assert_eq!(header(&recorded[0], "x-api-key"), Some(ANT_KEY));

    // A per-prompt model_alias still works for other clients.
    transport.push_sse_chunks(text_chunks("from sonnet"));
    client
        .submit_prompt("cli", SubmitQueueMode::StartOrSteer, "again", Some("sonnet".into()))
        .await
        .unwrap();
    wait_turn_done(&mut client, "from sonnet").await;
    assert_eq!(body_model(&posts(transport.take_recorded())[0]), "claude-sonnet-4-5");
    drop((client, sub));
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_model_during_a_turn_waits_for_the_next_turn_boundary() {
    let env = Env::new();
    let chunks = |t: &str| text_chunks(t).into_iter().map(Bytes::from).collect::<Vec<_>>();
    let transport = Arc::new(GatedTransport {
        recorded: Mutex::new(Vec::new()),
        queue: Mutex::new(VecDeque::from([chunks("first reply"), chunks("second reply")])),
        gated: 0,
        started: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    });
    let daemon = start(env.config(keyed_config(), transport.clone())).await;
    let mut client = env.client().await;
    let mut sub = env.client().await;
    sub.subscribe(None).await.unwrap();

    client.submit_prompt("cli", SubmitQueueMode::StartOrSteer, "one", None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), transport.started.notified())
        .await
        .expect("turn one should reach the provider");

    let detail = client.set_model("anthropic:claude-haiku-4-5").await.unwrap();
    assert!(detail.contains("after the current turn"), "{detail}");
    // Not yet: the status still shows the model the turn runs on, and no ModelChanged.
    assert_eq!(client.status().await.unwrap().active_model, "synthetic:syn:small:text");
    let early = drain_events(&mut sub, Duration::from_millis(300)).await;
    assert!(!early.iter().any(|k| matches!(k, TurnEventKind::ModelChanged { .. })));

    transport.release.notify_one();
    wait_turn_done(&mut client, "first reply").await;
    let events = drain_events(&mut sub, Duration::from_millis(400)).await;
    assert!(events.iter().any(|k| matches!(k, TurnEventKind::ModelChanged { model } if model == "anthropic:claude-haiku-4-5")));
    assert_eq!(client.status().await.unwrap().active_model, "anthropic:claude-haiku-4-5");

    client.submit_prompt("cli", SubmitQueueMode::StartOrSteer, "two", None).await.unwrap();
    wait_turn_done(&mut client, "second reply").await;
    let recorded = transport.recorded.lock().unwrap();
    assert_eq!(body_model(&recorded[0]), "syn:small:text", "the turn in flight kept its model");
    assert_eq!(header(&recorded[0], "authorization"), Some(&*format!("Bearer {SYN_KEY}")));
    assert_eq!(body_model(&recorded[1]), "claude-haiku-4-5");
    assert_eq!(header(&recorded[1], "x-api-key"), Some(ANT_KEY));
    drop(recorded);
    drop((client, sub));
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_model_refuses_unknown_models_and_providers_without_a_key() {
    let env = Env::new();
    let daemon = start(env.config(keyed_config(), Arc::new(MockTransport::new()))).await;
    let mut client = env.client().await;
    let before = client.status().await.unwrap().active_model;
    for (input, code) in [
        ("nonsense", "unknown_model"),
        ("", "unknown_model"),
        ("gpt-4o", "provider_not_configured"),
        ("gemini:gemini-2.5-pro", "provider_not_configured"),
    ] {
        let (c, message) = remote_code(client.set_model(input).await.unwrap_err());
        assert_eq!(c, code, "{input:?}: {message}");
    }
    assert_eq!(client.status().await.unwrap().active_model, before);
    assert!(!env.store.join("model.json").exists(), "a refused request saves nothing");
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_chosen_model_survives_a_restart_while_it_still_resolves() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    let daemon = start(env.config(keyed_config(), Arc::new(MockTransport::new()))).await;
    let mut client = env.client().await;
    client.set_model("opus").await.unwrap();
    let file = env.store.join("model.json");
    assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(contains(&std::fs::read(&file).unwrap(), "anthropic:claude-opus-4-1"));
    drop(client);
    daemon.shutdown().await.unwrap();

    // Restart with the key still there: the choice is restored.
    let daemon = start(env.config(keyed_config(), Arc::new(MockTransport::new()))).await;
    let mut client = env.client().await;
    assert_eq!(client.status().await.unwrap().active_model, "anthropic:claude-opus-4-1");
    drop(client);
    daemon.shutdown().await.unwrap();

    // Restart without the anthropic key: the choice no longer resolves, so the daemon falls
    // back like before and keeps working.
    let mut cfg = keyed_config();
    cfg.providers.anthropic.api_key = None;
    let daemon = start(env.config(cfg, Arc::new(MockTransport::new()))).await;
    let mut client = env.client().await;
    assert_eq!(client.status().await.unwrap().active_model, "synthetic:syn:small:text");
    drop(client);
    daemon.shutdown().await.unwrap();
}
