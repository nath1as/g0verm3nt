//! Provider keys at runtime and the vault (docs/specs/PROVIDERS.md section 5), against a real
//! `DaemonHost` and a scripted transport.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agd_client::{ClientError, ServerMessage};
use agd_proto::{Request, Secret, SubmitQueueMode, TurnEventKind};
use agd_providers::{
    BoxByteStream, HttpRequest, HttpTransport, MockTransport, ProviderError,
    types::ProviderFuture,
};
use agd_runtime::config::{AgdConfig, EffectorMode};
use agd_runtime::daemon::{DaemonHost, DaemonHostConfig, RunningDaemon};
use agd_runtime::ipc::{ClientInfo, UnixIpcClient};
use bytes::Bytes;
use serde_json::json;
use tokio::sync::Notify;

/// No known key prefix, so only the exact-match registration with the redactor can hide it.
const KEY: &str = "zq81-plainkey-not-a-known-prefix-77aa";
const KEY_B: &str = "bk42-second-plainkey-no-prefix-9911";
/// 32 bytes, base64.
const VAULT_KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
const OTHER_VAULT_KEY: &str = "HwECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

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

fn tool_chunks(id: &str, name: &str, args: serde_json::Value) -> Vec<String> {
    let block = json!({"type":"content_block_start","index":0,
        "content_block":{"type":"tool_use","id":id,"name":name,"input":args}});
    vec![
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m_tool\",\"model\":\"m\",\"role\":\"assistant\",\"usage\":{\"input_tokens\":50,\"cache_read_input_tokens\":10,\"cache_creation_input_tokens\":0,\"output_tokens\":0}}}\n\n".to_string(),
        format!("event: content_block_start\ndata: {block}\n\n"),
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n".to_string(),
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":20}}\n\n".to_string(),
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

    fn vault_path(&self) -> PathBuf {
        self.store.join("vault.json")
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

/// Every file under `dir`, with its bytes.
fn all_files(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    for entry in walk(dir) {
        if let Ok(bytes) = std::fs::read(&entry) {
            out.push((entry, bytes));
        }
    }
    out
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle.as_bytes())
}

async fn replayed_events(env: &Env) -> Vec<agd_proto::SequencedTurnEvent> {
    let mut sub = env.client().await;
    sub.subscribe(None).await.unwrap().events
}

// ---------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_credential_then_the_next_turn_succeeds_without_restart() {
    let env = Env::new();
    let transport = Arc::new(MockTransport::new());
    transport.push_sse_chunks(text_chunks("ok")); // validation
    transport.push_sse_chunks(text_chunks("Hello from the new key."));
    let daemon = start(env.config(base_config(), transport.clone())).await;
    let mut client = env.client().await;

    // No key: the daemon fell back from the configured default.
    let before = client.status().await.unwrap();
    assert_ne!(before.active_model, "synthetic:syn:small:text");
    let providers = client.provider_list().await.unwrap();
    let syn = providers.iter().find(|p| p.id == "synthetic").unwrap();
    assert!(!syn.configured && syn.source.is_none());
    assert_eq!(syn.default_model.as_deref(), Some("synthetic:syn:small:text"));
    assert_eq!(providers.len(), 4);

    let mut sub = env.client().await;
    sub.subscribe(None).await.unwrap();

    let detail = client
        .provider_set_credential("synthetic", Secret::new(KEY))
        .await
        .unwrap();
    assert_eq!(detail, "key accepted, using synthetic:syn:small:text");

    // The active model is the configured default, announced as ModelChanged.
    assert_eq!(client.status().await.unwrap().active_model, "synthetic:syn:small:text");
    let mut saw_model_changed = false;
    while let Ok(Ok(Some(ServerMessage::Event(ev)))) =
        tokio::time::timeout(Duration::from_millis(500), sub.next_event()).await
    {
        if matches!(&ev.kind, TurnEventKind::ModelChanged { model } if model == "synthetic:syn:small:text") {
            saw_model_changed = true;
        }
    }
    assert!(saw_model_changed, "ModelChanged must be emitted");

    let providers = client.provider_list().await.unwrap();
    let syn = providers.iter().find(|p| p.id == "synthetic").unwrap();
    assert!(syn.configured);
    assert_eq!(syn.source.as_deref(), Some("vault"));

    client
        .submit_prompt("cli", SubmitQueueMode::StartOrSteer, "say hello", None)
        .await
        .unwrap();
    wait_turn_done(&mut client, "Hello from the new key.").await;

    // Validation was one one-token request; the turn used the new key.
    let recorded = transport.take_recorded();
    assert_eq!(recorded.len(), 2);
    let validation: serde_json::Value = serde_json::from_slice(&recorded[0].body).unwrap();
    assert_eq!(validation["max_tokens"], 1);
    assert_eq!(validation["model"], "syn:small:text");
    for req in &recorded {
        assert_eq!(header(req, "authorization"), Some(&*format!("Bearer {KEY}")));
    }

    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leak_test_the_key_appears_nowhere_it_must_not() {
    let env = Env::new();
    // The tool output the model gets back contains the key text.
    std::fs::write(env.workspace.join("notes.txt"), format!("the secret is {KEY} ok\n")).unwrap();
    let transport = Arc::new(MockTransport::new());
    transport.push_sse_chunks(text_chunks("ok")); // validation
    transport.push_sse_chunks(tool_chunks("tc1", "fs_read", json!({"path": "notes.txt"})));
    transport.push_sse_chunks(text_chunks("all done"));
    let cfg = env
        .config(base_config(), transport.clone())
        .with_vault_key(Secret::new(VAULT_KEY));
    let cfg_debug = format!("{cfg:?}");
    let daemon = start(cfg).await;
    let mut client = env.client().await;

    let request = Request::ProviderSetCredential {
        provider: "synthetic".into(),
        secret: Secret::new(KEY),
    };
    let debug = format!("{request:?} {request:#?}");
    assert!(!debug.contains(KEY) && debug.contains("<redacted>"), "{debug}");

    client.provider_set_credential("synthetic", Secret::new(KEY)).await.unwrap();
    client
        .submit_prompt("cli", SubmitQueueMode::StartOrSteer, "read the notes", None)
        .await
        .unwrap();
    wait_turn_done(&mut client, "all done").await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Redaction really happened on the tool output (the key is not a known prefix).
    let recorded = transport.take_recorded();
    let last_body = String::from_utf8_lossy(&recorded.last().unwrap().body).into_owned();
    assert!(last_body.contains("[REDACTED"), "tool output not redacted: {last_body}");
    for req in recorded.iter().skip(1) {
        assert!(!String::from_utf8_lossy(&req.body).contains(KEY), "key sent back to the model");
    }

    // Status, snapshot, provider list, the event ring.
    let status = serde_json::to_string(&client.status().await.unwrap()).unwrap();
    let snapshot = serde_json::to_string(&client.stream_snapshot().await.unwrap()).unwrap();
    let list = serde_json::to_string(&client.provider_list().await.unwrap()).unwrap();
    let events = serde_json::to_string(&replayed_events(&env).await).unwrap();
    for (what, text) in [
        ("status", &status),
        ("snapshot", &snapshot),
        ("provider list", &list),
        ("event ring", &events),
        ("debug of the daemon config", &cfg_debug),
    ] {
        assert!(!text.contains(KEY), "{what} contains the key: {text}");
    }
    assert!(events.contains("ToolCallFinished") || events.contains("tool_call_finished"));

    drop(client);
    daemon.shutdown().await.unwrap();

    // The store (aeXistence files, JSONL mirror, receipts) and, with AGD_VAULT_KEY set, the
    // vault: nothing under the state directory contains the key.
    let files = all_files(&env.store);
    assert!(files.iter().any(|(p, _)| p.ends_with("vault.json")));
    assert!(files.iter().any(|(p, _)| p.to_string_lossy().contains("mirror")));
    for (path, bytes) in &files {
        assert!(!contains(bytes, KEY), "key found in {}", path.display());
        assert!(!contains(bytes, VAULT_KEY), "vault key found in {}", path.display());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_key_is_rejected_nothing_is_stored_and_previous_state_is_intact() {
    let env = Env::new();
    let transport = Arc::new(MockTransport::new());
    transport.push_sse_chunks(text_chunks("ok")); // key A validates
    transport.push_error(ProviderError::HttpStatus {
        status: 401,
        body: format!("Incorrect API key provided: {KEY_B}"),
    });
    transport.push_sse_chunks(text_chunks("still on key A"));
    let daemon = start(
        env.config(base_config(), transport.clone())
            .with_vault_key(Secret::new(VAULT_KEY)),
    )
    .await;
    let mut client = env.client().await;

    client.provider_set_credential("synthetic", Secret::new(KEY)).await.unwrap();
    let (code, message) = remote_code(
        client
            .provider_set_credential("synthetic", Secret::new(KEY_B))
            .await
            .unwrap_err(),
    );
    assert_eq!(code, "invalid_credential");
    assert!(message.contains("synthetic"));
    assert!(!message.contains(KEY_B) && !message.contains("Incorrect"), "{message}");

    // Previous state intact: still key A, in the vault and in the router.
    let vault = agd_runtime::vault::FileVault::open(
        env.vault_path(),
        Some(agd_runtime::vault::VaultCipherKey::from_base64(VAULT_KEY).unwrap()),
    )
    .unwrap();
    use agd_runtime::vault::Vault;
    assert_eq!(vault.load_all().unwrap()["synthetic"].expose(), KEY);
    client
        .submit_prompt("cli", SubmitQueueMode::StartOrSteer, "go", None)
        .await
        .unwrap();
    wait_turn_done(&mut client, "still on key A").await;
    let recorded = transport.take_recorded();
    assert_eq!(header(recorded.last().unwrap(), "authorization"), Some(&*format!("Bearer {KEY}")));
    // The rejected key is nowhere in the state directory.
    for (path, bytes) in all_files(&env.store) {
        assert!(!contains(&bytes, KEY_B), "rejected key found in {}", path.display());
    }
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_key_on_a_fresh_daemon_stores_nothing_and_unreachable_provider_stores_nothing() {
    let env = Env::new();
    let transport = Arc::new(MockTransport::new());
    transport.push_error(ProviderError::HttpStatus { status: 401, body: "nope".into() });
    transport.push_error(ProviderError::Transport("connection refused".into()));
    transport.push_error(ProviderError::HttpStatus { status: 503, body: "busy".into() });
    let daemon = start(env.config(base_config(), transport.clone())).await;
    let mut client = env.client().await;
    let model_before = client.status().await.unwrap().active_model;

    let (code, _) = remote_code(
        client.provider_set_credential("synthetic", Secret::new(KEY)).await.unwrap_err(),
    );
    assert_eq!(code, "invalid_credential");
    let (code, message) = remote_code(
        client.provider_set_credential("synthetic", Secret::new(KEY)).await.unwrap_err(),
    );
    assert_eq!(code, "provider_unreachable");
    assert!(!message.contains(KEY));
    let (code, _) = remote_code(
        client.provider_set_credential("synthetic", Secret::new(KEY)).await.unwrap_err(),
    );
    assert_eq!(code, "provider_unreachable", "a 5xx is not an authentication failure");

    assert!(!env.vault_path().exists(), "nothing may be stored");
    assert_eq!(client.status().await.unwrap().active_model, model_before);
    let providers = client.provider_list().await.unwrap();
    assert!(providers.iter().all(|p| !p.configured));
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_requests_are_refused_before_any_provider_call() {
    let env = Env::new();
    let transport = Arc::new(MockTransport::new());
    let daemon = start(env.config(base_config(), transport.clone())).await;
    let mut client = env.client().await;
    for (provider, secret) in [
        ("synthetic", ""),
        ("synthetic", "short"),
        ("synthetic", "has a space inside it"),
        ("synthetic", "ctrl\u{7}char-in-the-key-1234"),
        ("nonesuch", KEY),
    ] {
        let (code, message) = remote_code(
            client
                .provider_set_credential(provider, Secret::new(secret))
                .await
                .unwrap_err(),
        );
        assert_eq!(code, "invalid_request", "{provider} {secret:?}");
        assert!(secret.len() < 8 || !message.contains(secret), "{message}");
    }
    assert!(transport.take_recorded().is_empty());
    // Surrounding whitespace is trimmed, not rejected.
    transport.push_sse_chunks(text_chunks("ok"));
    client
        .provider_set_credential("synthetic", Secret::new(format!("  {KEY}\n")))
        .await
        .unwrap();
    let recorded = transport.take_recorded();
    assert_eq!(header(&recorded[0], "authorization"), Some(&*format!("Bearer {KEY}")));
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_loads_the_key_from_the_vault_and_a_wrong_vault_key_refuses_to_start() {
    let env = Env::new();
    let transport = Arc::new(MockTransport::new());
    transport.push_sse_chunks(text_chunks("ok"));
    let daemon = start(
        env.config(base_config(), transport.clone())
            .with_vault_key(Secret::new(VAULT_KEY)),
    )
    .await;
    let mut client = env.client().await;
    client.provider_set_credential("synthetic", Secret::new(KEY)).await.unwrap();
    drop(client);
    daemon.shutdown().await.unwrap();
    assert!(!contains(&std::fs::read(env.vault_path()).unwrap(), KEY));

    // Same state directory, same vault key: the key is loaded, the default model resolves.
    let transport2 = Arc::new(MockTransport::new());
    transport2.push_sse_chunks(text_chunks("after restart"));
    let daemon2 = start(
        env.config(base_config(), transport2.clone())
            .with_vault_key(Secret::new(VAULT_KEY)),
    )
    .await;
    let mut client = env.client().await;
    assert_eq!(client.status().await.unwrap().active_model, "synthetic:syn:small:text");
    let providers = client.provider_list().await.unwrap();
    assert_eq!(
        providers.iter().find(|p| p.id == "synthetic").unwrap().source.as_deref(),
        Some("vault")
    );
    client
        .submit_prompt("cli", SubmitQueueMode::StartOrSteer, "hi", None)
        .await
        .unwrap();
    wait_turn_done(&mut client, "after restart").await;
    assert_eq!(
        header(&transport2.take_recorded()[0], "authorization"),
        Some(&*format!("Bearer {KEY}"))
    );
    drop(client);
    daemon2.shutdown().await.unwrap();

    // Wrong key, no key, and a malformed key: a clear error, never an empty vault.
    for (vault_key, expect) in [
        (Some(OTHER_VAULT_KEY), "could not be decrypted"),
        (None, "AGD_VAULT_KEY is not set"),
        (Some("not-base64"), "32 random bytes"),
    ] {
        let mut cfg = env.config(base_config(), Arc::new(MockTransport::new()));
        if let Some(k) = vault_key {
            cfg = cfg.with_vault_key(Secret::new(k));
        }
        let err = DaemonHost::start(cfg).await.err().expect("must refuse to start");
        let text = err.to_string();
        assert!(text.contains(expect), "{text}");
        assert!(!text.contains(KEY) && !text.contains(VAULT_KEY) && !text.contains(OTHER_VAULT_KEY));
    }
    // And the vault is untouched by the failed starts.
    assert!(env.vault_path().exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_falls_back_to_config_or_env_and_list_reports_each_source() {
    let env = Env::new();
    // synthetic: config api_key under the vault; anthropic: env under the vault; openai: vault only.
    let mut cfg = base_config();
    cfg.providers.synthetic.api_key = Some("config-key-synthetic-1234".into());
    cfg.providers.anthropic.api_key_env = "PATH".into(); // always set; used as an env-provided key
    cfg.default_model = "synthetic:syn:small:text".into();
    let transport = Arc::new(MockTransport::new());
    for _ in 0..3 {
        transport.push_sse_chunks(text_chunks("ok"));
    }
    let daemon = start(env.config(cfg, transport.clone()).with_vault_key(Secret::new(VAULT_KEY))).await;
    let mut client = env.client().await;
    let source = |providers: &[agd_proto::ProviderStatus], id: &str| {
        providers.iter().find(|p| p.id == id).unwrap().source.clone()
    };

    let p = client.provider_list().await.unwrap();
    assert_eq!(source(&p, "synthetic").as_deref(), Some("config"));
    assert_eq!(source(&p, "anthropic").as_deref(), Some("env"));
    assert_eq!(source(&p, "openai"), None);
    assert_eq!(source(&p, "gemini"), None);

    for provider in ["synthetic", "anthropic", "openai"] {
        client.provider_set_credential(provider, Secret::new(KEY)).await.unwrap();
    }
    let p = client.provider_list().await.unwrap();
    for provider in ["synthetic", "anthropic", "openai"] {
        assert_eq!(source(&p, provider).as_deref(), Some("vault"), "{provider}");
    }

    // Clearing removes the vault entry only.
    let detail = client.provider_clear("synthetic").await.unwrap();
    assert!(detail.contains("config"), "{detail}");
    let detail = client.provider_clear("anthropic").await.unwrap();
    assert!(detail.contains("env"), "{detail}");
    let detail = client.provider_clear("openai").await.unwrap();
    assert!(detail.contains("no key remains"), "{detail}");
    let p = client.provider_list().await.unwrap();
    assert_eq!(source(&p, "synthetic").as_deref(), Some("config"));
    assert_eq!(source(&p, "anthropic").as_deref(), Some("env"));
    assert_eq!(source(&p, "openai"), None);
    assert!(!p.iter().find(|x| x.id == "openai").unwrap().configured);

    // The router follows: the synthetic endpoint is back on the config key.
    transport.push_sse_chunks(text_chunks("from the config key"));
    client
        .submit_prompt("cli", SubmitQueueMode::StartOrSteer, "go", None)
        .await
        .unwrap();
    wait_turn_done(&mut client, "from the config key").await;
    let recorded = transport.take_recorded();
    assert_eq!(
        header(recorded.last().unwrap(), "authorization"),
        Some("Bearer config-key-synthetic-1234")
    );
    // Clearing a provider that has nothing is fine too.
    client.provider_clear("gemini").await.unwrap();
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_mode_without_a_vault_key_refuses_set_and_with_one_accepts() {
    let env = Env::new();
    let mut cfg = base_config();
    cfg.effector = EffectorMode::Client;
    let transport = Arc::new(MockTransport::new());
    let daemon = start(env.config(cfg.clone(), transport.clone())).await;
    let mut client = env.client().await;
    let (code, message) = remote_code(
        client.provider_set_credential("synthetic", Secret::new(KEY)).await.unwrap_err(),
    );
    assert_eq!(code, "vault_unavailable");
    assert!(message.contains("AGD_VAULT_KEY") && !message.contains(KEY));
    assert!(transport.take_recorded().is_empty(), "no validation request for a key that cannot be stored");
    assert!(!env.vault_path().exists());
    // Listing and clearing still work.
    assert_eq!(client.provider_list().await.unwrap().len(), 4);
    client.provider_clear("synthetic").await.unwrap();
    drop(client);
    daemon.shutdown().await.unwrap();

    let transport = Arc::new(MockTransport::new());
    transport.push_sse_chunks(text_chunks("ok"));
    let daemon = start(env.config(cfg, transport).with_vault_key(Secret::new(VAULT_KEY))).await;
    let mut client = env.client().await;
    client.provider_set_credential("synthetic", Secret::new(KEY)).await.unwrap();
    assert!(!contains(&std::fs::read(env.vault_path()).unwrap(), KEY));
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_mode_without_a_vault_key_stores_a_0600_plaintext_vault() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    let transport = Arc::new(MockTransport::new());
    transport.push_sse_chunks(text_chunks("ok"));
    let daemon = start(env.config(base_config(), transport)).await;
    let mut client = env.client().await;
    client.provider_set_credential("synthetic", Secret::new(KEY)).await.unwrap();
    let mode = std::fs::metadata(env.vault_path()).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    // The key is in the vault file (like api_key in config.toml) and nowhere else in the state.
    for (path, bytes) in all_files(&env.store) {
        assert_eq!(contains(&bytes, KEY), path.ends_with("vault.json"), "{}", path.display());
    }
    // The vault is beside the aeXistence store, not inside it.
    assert!(env.store.join("aex").is_dir());
    assert!(!env.store.join("aex").join("vault.json").exists());
    drop(client);
    daemon.shutdown().await.unwrap();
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_in_flight_during_a_set_completes_and_the_cost_ledger_is_continuous() {
    let env = Env::new();
    let mut cfg = base_config();
    cfg.default_model = "anthropic:claude-sonnet-4-5".into();
    cfg.providers.anthropic.api_key = Some("config-key-anthropic-1234".into());
    let chunks = |t: &str| text_chunks(t).into_iter().map(Bytes::from).collect::<Vec<_>>();
    let transport = Arc::new(GatedTransport {
        recorded: Mutex::new(Vec::new()),
        // call 0: turn one; call 1: turn two (gated); call 2: validation; call 3: turn three.
        queue: Mutex::new(VecDeque::from([
            chunks("first reply"),
            chunks("second reply, in flight during the set"),
            chunks("ok"),
            chunks("third reply"),
        ])),
        gated: 1,
        started: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    });
    let daemon = start(
        env.config(cfg, transport.clone())
            .with_vault_key(Secret::new(VAULT_KEY)),
    )
    .await;
    let mut client = env.client().await;

    client
        .submit_prompt("cli", SubmitQueueMode::StartOrSteer, "one", None)
        .await
        .unwrap();
    wait_turn_done(&mut client, "first reply").await;
    let before = client.status().await.unwrap();
    assert_eq!(before.llm_calls, 1);
    assert!(before.total_billed_usd > 0.0);

    // Turn two blocks inside the provider call, using the config key.
    client
        .submit_prompt("cli", SubmitQueueMode::StartOrSteer, "two", None)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), transport.started.notified())
        .await
        .expect("turn two should reach the provider");

    // Meanwhile a new key replaces that very provider's endpoint.
    client.provider_set_credential("anthropic", Secret::new(KEY)).await.unwrap();
    let during = client.status().await.unwrap();
    // The key-validation request is a counted call (role `validation`); nothing else moved and
    // the swap kept the ledger's history.
    assert_eq!(during.llm_calls, before.llm_calls + 1, "the swap adds only its validation call");
    assert!(during.total_billed_usd >= before.total_billed_usd);

    transport.release.notify_one();
    wait_turn_done(&mut client, "second reply, in flight during the set").await;
    let after_two = client.status().await.unwrap();
    assert_eq!(after_two.llm_calls, before.llm_calls + 2);
    assert!(after_two.total_billed_usd > before.total_billed_usd);

    // The next LLM call uses the new key.
    client
        .submit_prompt("cli", SubmitQueueMode::StartOrSteer, "three", None)
        .await
        .unwrap();
    wait_turn_done(&mut client, "third reply").await;
    let after_three = client.status().await.unwrap();
    assert_eq!(after_three.llm_calls, before.llm_calls + 3);
    assert!(after_three.total_billed_usd > after_two.total_billed_usd);

    let recorded = transport.recorded.lock().unwrap();
    assert_eq!(header(&recorded[0], "x-api-key"), Some("config-key-anthropic-1234"));
    assert_eq!(header(&recorded[1], "x-api-key"), Some("config-key-anthropic-1234"), "in flight keeps its router");
    assert_eq!(header(&recorded[2], "x-api-key"), Some(KEY), "validation");
    assert_eq!(header(&recorded[3], "x-api-key"), Some(KEY), "next call");
    drop(recorded);
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejected_key_is_still_registered_with_the_redactor_before_validation() {
    let env = Env::new();
    std::fs::write(env.workspace.join("notes.txt"), format!("typed by mistake: {KEY_B}\n")).unwrap();
    let mut cfg = base_config();
    cfg.default_model = "anthropic:claude-sonnet-4-5".into();
    cfg.providers.anthropic.api_key = Some("config-key-anthropic-1234".into());
    let transport = Arc::new(MockTransport::new());
    transport.push_error(ProviderError::HttpStatus { status: 401, body: "no".into() });
    transport.push_sse_chunks(tool_chunks("tc1", "fs_read", json!({"path": "notes.txt"})));
    transport.push_sse_chunks(text_chunks("read it"));
    let daemon = start(env.config(cfg, transport.clone())).await;
    let mut client = env.client().await;
    let (code, _) = remote_code(
        client.provider_set_credential("synthetic", Secret::new(KEY_B)).await.unwrap_err(),
    );
    assert_eq!(code, "invalid_credential");
    client
        .submit_prompt("cli", SubmitQueueMode::StartOrSteer, "read", None)
        .await
        .unwrap();
    wait_turn_done(&mut client, "read it").await;
    let recorded = transport.take_recorded();
    let body = String::from_utf8_lossy(&recorded.last().unwrap().body).into_owned();
    assert!(!body.contains(KEY_B) && body.contains("[REDACTED"), "{body}");
    drop(client);
    daemon.shutdown().await.unwrap();
    for (path, bytes) in all_files(&env.store) {
        assert!(!contains(&bytes, KEY_B), "{}", path.display());
    }
}
