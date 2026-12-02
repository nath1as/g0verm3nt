//! The daemon over a homed store, on an in-memory home (`MemHome`/`FaultHome`): no network. The
//! library's fake S3 server is private to its crate, so the S3 driver itself is covered only by
//! the opt-in real-bucket test at the bottom (ignored; needs the `CNT_S3_*` variables).
//!
//! Each "machine" has its own state directory and cache directory; only the home is shared.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agd_aex::DynHome;
use agd_client::ServerMessage;
use agd_proto::{Request, Response, Secret, SubmitQueueMode, TurnEventKind};
use agd_providers::MockTransport;
use agd_runtime::config::{AgdConfig, EffectorMode};
use agd_runtime::daemon::{DaemonHost, DaemonHostConfig, RunningDaemon};
use agd_runtime::ipc::{ClientInfo, UnixIpcClient};
use agd_runtime::store_home::FENCED_NOTICE;
use agd_aex::home::{FaultHome, Home, MemHome};

/// 32 bytes, base64.
const VAULT_KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
const KEY: &str = "zq81-plainkey-not-a-known-prefix-77aa";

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

fn base_config(cache: &std::path::Path) -> AgdConfig {
    let mut cfg = AgdConfig {
        default_model: "synthetic:syn:small:text".to_string(),
        idle_sleep_grace_ms: 60_000,
        effector: EffectorMode::Local,
        ..AgdConfig::default()
    };
    cfg.providers.anthropic.api_key_env = "AGD_TEST_UNSET_ANTHROPIC".into();
    cfg.providers.openai.api_key_env = "AGD_TEST_UNSET_OPENAI".into();
    cfg.providers.gemini.api_key_env = "AGD_TEST_UNSET_GEMINI".into();
    cfg.providers.synthetic.api_key_env = "AGD_TEST_UNSET_SYNTHETIC".into();
    cfg.store.cache_dir = Some(cache.to_path_buf());
    cfg.store.durability = agd_aex::StoreDurability::Flush;
    cfg
}

fn anthropic(cfg: &mut AgdConfig) {
    cfg.default_model = "anthropic:claude-sonnet-4-5".to_string();
    cfg.providers.anthropic.api_key = Some("sk-ant-test-daemon-secret-123456".to_string());
}

/// One machine: its own disk (state directory, cache), shared nothing with another.
struct Machine {
    _dir: tempfile::TempDir,
    sock: PathBuf,
    store: PathBuf,
    cache: PathBuf,
    workspace: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        Self {
            sock: dir.path().join("run/agd.sock"),
            store: dir.path().join("store"),
            cache: dir.path().join("cache"),
            workspace,
            _dir: dir,
        }
    }

    fn config(
        &self,
        home: impl Home + Send + Sync + 'static,
        transport: Arc<MockTransport>,
        tweak: impl FnOnce(&mut AgdConfig),
    ) -> DaemonHostConfig {
        let mut agd = base_config(&self.cache);
        tweak(&mut agd);
        DaemonHostConfig::new(&self.sock, &self.store)
            .with_workspace_root(&self.workspace)
            .with_agd_config(agd)
            .with_transport_override(transport)
            .with_vault_key(Secret::new(VAULT_KEY))
            .with_store_home(DynHome::new(home))
            .with_store_retry(Duration::from_millis(40))
    }

    async fn client(&self) -> UnixIpcClient {
        UnixIpcClient::connect_unix(&self.sock, ClientInfo::new("test", "0"))
            .await
            .unwrap()
            .0
    }
}

macro_rules! wait_until {
    ($what:expr, $cond:expr) => {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if $cond {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {}", $what))
    };
}

async fn wait_turn_done(client: &mut UnixIpcClient, needle: &str) {
    wait_until!("the turn", {
        let s = client.stream_snapshot().await.unwrap();
        s.status.continuum_idle && s.committed_lines.iter().any(|l| l.contains(needle))
    });
}

async fn lines(client: &mut UnixIpcClient) -> Vec<String> {
    client.stream_snapshot().await.unwrap().committed_lines
}

async fn home_bytes(home: &MemHome) -> Vec<u8> {
    let mut all = Vec::new();
    for name in home.objects() {
        all.extend(home.get_range(&name, 0, u64::MAX).unwrap());
    }
    if let Some((h, _)) = home.head().unwrap() {
        all.extend(h);
    }
    all
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle.as_bytes())
}

/// Starts a daemon, runs one turn that answers `reply`, and returns once it reports idle.
async fn start_and_run_turn(m: &Machine, cfg: DaemonHostConfig, prompt: &str) -> (RunningDaemon, UnixIpcClient) {
    let daemon = DaemonHost::start(cfg).await.unwrap();
    let mut client = m.client().await;
    client
        .submit_prompt("cli", SubmitQueueMode::StartOrSteer, prompt, None)
        .await
        .unwrap();
    (daemon, client)
}

// ---------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_then_a_restart_on_a_fresh_disk_brings_everything_back() {
    let home = MemHome::new();
    let m1 = Machine::new();
    let transport = Arc::new(MockTransport::new());
    transport.push_sse_chunks(text_chunks("ok")); // key validation
    transport.push_sse_chunks(text_chunks("Homed reply one."));
    let daemon = DaemonHost::start(m1.config(home.clone(), transport.clone(), |_| {})).await.unwrap();
    let mut client = m1.client().await;
    client.provider_set_credential("synthetic", Secret::new(KEY)).await.unwrap();
    client.set_model("synthetic:syn:small:text").await.unwrap();
    client
        .submit_prompt("cli", SubmitQueueMode::StartOrSteer, "hello homed mind", None)
        .await
        .unwrap();
    wait_turn_done(&mut client, "Homed reply one.").await;
    let before = client.status().await.unwrap();
    assert!(before.llm_calls > 0 && before.total_billed_usd > 0.0);
    let stats_before = match client.request(Request::ApperceptionStats).await.unwrap() {
        Response::ApperceptionStats { kinds, .. } => kinds,
        other => panic!("{other:?}"),
    };
    assert!(!stats_before.is_empty());
    client.shutdown_daemon().await.unwrap();
    drop(client);
    daemon.wait_for_shutdown().await.unwrap();

    // The provider key is in the home only encrypted: the secret and the vault key appear in
    // no object of the home.
    let bytes = home_bytes(&home).await;
    assert!(!contains(&bytes, KEY), "provider key in the home in the clear");
    assert!(!contains(&bytes, VAULT_KEY), "vault key in the home");

    // A different machine: fresh state directory, fresh cache; only the home is the same.
    let m2 = Machine::new();
    let transport2 = Arc::new(MockTransport::new());
    let daemon2 = DaemonHost::start(m2.config(home.clone(), transport2, |_| {})).await.unwrap();
    let mut client2 = m2.client().await;
    let l = lines(&mut client2).await;
    assert!(l.iter().any(|x| x.contains("hello homed mind")), "history: {l:?}");
    assert!(l.iter().any(|x| x.contains("Homed reply one.")), "history: {l:?}");
    let after = client2.status().await.unwrap();
    assert_eq!(after.llm_calls, before.llm_calls, "telemetry totals");
    assert!(after.total_billed_usd > 0.0);
    let stats_after = match client2.request(Request::ApperceptionStats).await.unwrap() {
        Response::ApperceptionStats { kinds, .. } => kinds,
        other => panic!("{other:?}"),
    };
    assert_eq!(stats_after, stats_before, "apperception record");
    let providers = client2.provider_list().await.unwrap();
    let syn = providers.iter().find(|p| p.id == "synthetic").unwrap();
    assert!(syn.configured, "the vault key came back");
    assert_eq!(syn.source.as_deref(), Some("vault"));
    assert_eq!(after.active_model, "synthetic:syn:small:text", "chosen model");
    // Local files were rebuilt from the home on the new disk.
    assert!(m2.store.join("vault.json").exists() && m2.store.join("model.json").exists());
    drop(client2);
    daemon2.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn homed_mode_refuses_to_start_without_the_vault_key() {
    let m = Machine::new();
    let cfg = m
        .config(MemHome::new(), Arc::new(MockTransport::new()), |_| {})
        .with_vault_key(Secret::new(""));
    let err = DaemonHost::start(cfg).await.err().expect("must refuse");
    assert!(err.to_string().contains("AGD_VAULT_KEY"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_instance_fences_the_first_which_tells_clients_once_stops_and_writes_nothing() {
    let home = MemHome::new();
    let a = Machine::new();
    let ta = Arc::new(MockTransport::new());
    ta.push_sse_chunks(text_chunks("First reply."));
    ta.push_sse_chunks(text_chunks("Second reply from the fenced one."));
    let (daemon_a, mut ca) = start_and_run_turn(&a, a.config(home.clone(), ta, anthropic), "first prompt").await;
    wait_turn_done(&mut ca, "First reply.").await;
    let mut sub = a.client().await;
    sub.subscribe(None).await.unwrap();

    // Another machine takes the home.
    let b = Machine::new();
    let daemon_b = DaemonHost::start(b.config(home.clone(), Arc::new(MockTransport::new()), |_| {})).await.unwrap();
    let mut cb = b.client().await;

    // The first learns at its next commit: its next turn.
    ca.submit_prompt("cli", SubmitQueueMode::StartOrSteer, "second prompt", None).await.unwrap();
    wait_until!("the fence", daemon_a.fenced());
    // It stops (the shutdown signal), and refuses new work.
    tokio::time::timeout(Duration::from_secs(10), daemon_a.wait_for_ipc_shutdown())
        .await
        .expect("a fenced daemon stops");
    if let Ok(r) = ca
        .submit_prompt("cli", SubmitQueueMode::StartOrSteer, "third prompt", None)
        .await
    {
        panic!("a fenced daemon accepted work: {r:?}");
    }
    // Clients were told once.
    let mut told = 0;
    while let Ok(Ok(Some(msg))) = tokio::time::timeout(Duration::from_millis(400), sub.next_event()).await {
        if let ServerMessage::Event(ev) = msg
            && let TurnEventKind::AttentionUpdate { summary, .. } = &ev.kind
            && summary == FENCED_NOTICE
        {
            told += 1;
        }
    }
    assert_eq!(told, 1, "the notice is given once");

    // The first wrote nothing more: the head does not move while it shuts down.
    let head_before = home.head().unwrap().unwrap();
    drop(ca);
    drop(sub);
    assert!(daemon_a.fenced());
    daemon_a.shutdown().await.unwrap();
    assert_eq!(home.head().unwrap().unwrap(), head_before);

    // The second has what the first had acknowledged and none of what it did not.
    let l = lines(&mut cb).await;
    assert!(l.iter().any(|x| x.contains("first prompt")), "{l:?}");
    assert!(l.iter().any(|x| x.contains("First reply.")), "{l:?}");
    assert!(!l.iter().any(|x| x.contains("second prompt") || x.contains("fenced one")), "{l:?}");
    drop(cb);
    daemon_b.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_means_saved_a_kill_right_after_it_loses_nothing_and_a_kill_mid_turn_loses_the_unsaved() {
    let mem = MemHome::new();
    let fault = FaultHome::new(mem.clone());
    let m = Machine::new();
    let t = Arc::new(MockTransport::new());
    t.push_sse_chunks(text_chunks("Reply before the kill."));
    t.push_sse_chunks(text_chunks("Reply that is never saved."));
    let (daemon, mut client) =
        start_and_run_turn(&m, m.config(fault.clone(), t, anthropic), "prompt one").await;
    // The daemon reports idle only after the turn's changes are in the home.
    wait_turn_done(&mut client, "Reply before the kill.").await;

    // kill -9 right after idle: nothing reaches the home from here on.
    fault.kill_at(Some(fault.requests()), false);
    // A second turn runs against a home that is gone: the change stays in the cache only.
    client
        .submit_prompt("cli", SubmitQueueMode::StartOrSteer, "prompt two", None)
        .await
        .unwrap();
    wait_until!(
        "the second turn's text",
        lines(&mut client).await.iter().any(|l| l.contains("Reply that is never saved."))
    );
    // It is not reported saved: the store is not idle while it could not be saved.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!client.status().await.unwrap().continuum_idle, "idle must not be reported unsaved");
    std::mem::forget(client);
    drop(daemon); // the process dies

    let m2 = Machine::new();
    let daemon2 = DaemonHost::start(m2.config(mem, Arc::new(MockTransport::new()), |_| {})).await.unwrap();
    let mut c2 = m2.client().await;
    let l = lines(&mut c2).await;
    assert!(l.iter().any(|x| x.contains("prompt one")) && l.iter().any(|x| x.contains("Reply before the kill.")), "{l:?}");
    assert!(!l.iter().any(|x| x.contains("never saved") || x.contains("prompt two")), "{l:?}");
    drop(c2);
    daemon2.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_save_is_shown_and_retried_until_it_works() {
    let mem = MemHome::new();
    let fault = FaultHome::new(mem.clone());
    let m = Machine::new();
    let t = Arc::new(MockTransport::new());
    t.push_sse_chunks(text_chunks("Saved after a retry."));
    let daemon = DaemonHost::start(m.config(fault.clone(), t, anthropic)).await.unwrap();
    let mut sub = m.client().await;
    sub.subscribe(None).await.unwrap();
    let mut client = m.client().await;
    // The next requests to the home fail until we say otherwise.
    let broken = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let breaker = {
        let fault = fault.clone();
        let broken = broken.clone();
        std::thread::spawn(move || {
            while broken.load(std::sync::atomic::Ordering::Relaxed) {
                fault.fail_at(Some(fault.requests()));
                std::thread::sleep(Duration::from_millis(2));
            }
        })
    };
    client
        .submit_prompt("cli", SubmitQueueMode::StartOrSteer, "please save this", None)
        .await
        .unwrap();
    // Visible: an event says it is not saved, and the daemon does not report idle.
    let mut saw_error = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !saw_error && std::time::Instant::now() < deadline {
        if let Ok(Ok(Some(ServerMessage::Event(ev)))) =
            tokio::time::timeout(Duration::from_millis(200), sub.next_event()).await
            && let TurnEventKind::AttentionUpdate { summary, .. } = &ev.kind
            && summary.starts_with("Not saved")
        {
            saw_error = true;
        }
    }
    assert!(saw_error, "a failed save must be visible");
    assert!(!client.status().await.unwrap().continuum_idle);
    // The home comes back: the next attempt saves, and only then is the daemon idle again.
    broken.store(false, std::sync::atomic::Ordering::Relaxed);
    breaker.join().unwrap();
    fault.fail_at(None);
    wait_turn_done(&mut client, "Saved after a retry.").await;
    client.shutdown_daemon().await.unwrap();
    drop(client);
    daemon.wait_for_shutdown().await.unwrap();

    let m2 = Machine::new();
    let daemon2 = DaemonHost::start(m2.config(mem, Arc::new(MockTransport::new()), |_| {})).await.unwrap();
    let mut c2 = m2.client().await;
    assert!(lines(&mut c2).await.iter().any(|l| l.contains("Saved after a retry.")));
    drop(c2);
    daemon2.shutdown().await.unwrap();
}

/// The provider key and the chosen model are acknowledged before the daemon says "accepted".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_is_in_the_home_before_the_answer_says_it_was_accepted() {
    let mem = MemHome::new();
    let m = Machine::new();
    let t = Arc::new(MockTransport::new());
    t.push_sse_chunks(text_chunks("ok"));
    let daemon = DaemonHost::start(m.config(mem.clone(), t, |_| {})).await.unwrap();
    let mut client = m.client().await;
    let detail = client.provider_set_credential("synthetic", Secret::new(KEY)).await.unwrap();
    assert!(!detail.contains("not saved"), "{detail}");
    // Kill the process now (no shutdown): a new machine still has the key.
    std::mem::forget(client);
    drop(daemon);
    let m2 = Machine::new();
    let daemon2 = DaemonHost::start(m2.config(mem, Arc::new(MockTransport::new()), |_| {})).await.unwrap();
    let mut c2 = m2.client().await;
    let providers = c2.provider_list().await.unwrap();
    assert!(providers.iter().find(|p| p.id == "synthetic").unwrap().configured);
    drop(c2);
    daemon2.shutdown().await.unwrap();
}

/// A local mind's state files are carried one way into a homed store: the sealed vault and the
/// chosen model come back on a fresh machine; a vault that keeps keys in the clear is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_state_carries_a_local_minds_files_into_the_home() {
    use agd_runtime::vault::{FileVault, Vault, VaultCipherKey};
    let local = tempfile::tempdir().unwrap();
    let vault_path = local.path().join("vault.json");
    let vault = FileVault::open(&vault_path, Some(VaultCipherKey::from_base64(VAULT_KEY).unwrap())).unwrap();
    vault.put("synthetic", &Secret::new(KEY)).unwrap();
    agd_runtime::model_state::save_model(&local.path().join("model.json"), "synthetic:syn:small:text").unwrap();

    let home = MemHome::new();
    let m = Machine::new();
    let cfg = m.config(home.clone(), Arc::new(MockTransport::new()), |_| {});
    let opened = agd_runtime::store_home::open_backend(
        &m.store,
        cfg.agd_config.as_ref().unwrap(),
        cfg.store_home.clone(),
        true,
    )
    .unwrap();
    let carried = agd_runtime::store_home::import_state_files(local.path(), None, &opened.backend).unwrap();
    assert_eq!(carried, vec!["vault.json", "model.json"]);
    drop(opened);
    assert!(!contains(&home_bytes(&home).await, KEY));

    let m2 = Machine::new();
    let daemon = DaemonHost::start(m2.config(home.clone(), Arc::new(MockTransport::new()), |_| {})).await.unwrap();
    let mut c = m2.client().await;
    let providers = c.provider_list().await.unwrap();
    assert!(providers.iter().find(|p| p.id == "synthetic").unwrap().configured);
    assert_eq!(c.status().await.unwrap().active_model, "synthetic:syn:small:text");
    drop(c);
    daemon.shutdown().await.unwrap();

    // A vault that keeps keys in the clear is refused.
    let plain = tempfile::tempdir().unwrap();
    let plain_vault = FileVault::open(plain.path().join("vault.json"), None).unwrap();
    plain_vault.put("synthetic", &Secret::new(KEY)).unwrap();
    let m3 = Machine::new();
    let cfg3 = m3.config(MemHome::new(), Arc::new(MockTransport::new()), |_| {});
    let opened3 = agd_runtime::store_home::open_backend(
        &m3.store,
        cfg3.agd_config.as_ref().unwrap(),
        cfg3.store_home.clone(),
        true,
    )
    .unwrap();
    let err = agd_runtime::store_home::import_state_files(plain.path(), None, &opened3.backend).unwrap_err();
    assert!(err.to_string().contains("in the clear"), "{err}");
}

// ---------------------------------------------------------------------------------------------
// Opt-in: a real S3-compatible bucket. Not run by default. Needs the same variables the library's
// own tests use: CNT_S3_ENDPOINT, CNT_S3_BUCKET, CNT_S3_ACCESS_KEY, CNT_S3_SECRET_KEY (and
// CNT_S3_REGION, CNT_S3_SESSION_TOKEN). Every run uses a prefix of its own and leaves it in
// the bucket.

fn real_bucket(prefix_tag: &str) -> Option<agd_aex::S3Settings> {
    let get = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    let unique = format!(
        "agd-test/{prefix_tag}-{}-{}/",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    Some(agd_aex::S3Settings {
        endpoint: get("CNT_S3_ENDPOINT")?,
        bucket: get("CNT_S3_BUCKET")?,
        prefix: unique,
        region: get("CNT_S3_REGION").unwrap_or_else(|| "auto".into()),
        access_key: get("CNT_S3_ACCESS_KEY")?,
        secret_key: get("CNT_S3_SECRET_KEY")?,
        session_token: get("CNT_S3_SESSION_TOKEN"),
    })
}

/// Restart on a fresh cache and takeover, against a real bucket.
#[test]
#[ignore = "needs a real S3-compatible bucket: set CNT_S3_ENDPOINT, CNT_S3_BUCKET, CNT_S3_ACCESS_KEY, CNT_S3_SECRET_KEY"]
fn real_bucket_restart_and_takeover() {
    use agd_aex::{AexBackend, AexConfig, HomedOptions, StoreDurability};
    use agd_core::backend::ContinuumBackend;
    use agd_core::schema::{CoreError, Prop, ShardId};

    let s3 = real_bucket("restart").expect("the CNT_S3_* variables must be set for this test");
    let open = |name: &str| {
        let dir = tempfile::tempdir().unwrap();
        let home = agd_aex::s3_home(&s3).unwrap();
        let b = AexBackend::open_homed(
            dir.path().join(format!("{name}-store")),
            home,
            dir.path().join(format!("{name}-cache")),
            HomedOptions { durability: StoreDurability::Flush, cache_budget_bytes: Some(1 << 20) },
            AexConfig::default(),
        )
        .unwrap();
        (dir, b)
    };
    let shard = ShardId::Project("real-bucket".into());

    // Restart on a fresh cache.
    {
        let (_d, mut a) = open("a");
        a.put_in_place(&shard, "k/1", Prop::Text, b"acknowledged").unwrap();
        a.telemetry_put(&[("raw/1".into(), b"t".to_vec())]).unwrap();
        a.state_put("model.json", b"{}").unwrap();
        a.flush().unwrap();
    }
    let (_d2, mut b) = open("b");
    assert_eq!(b.list_prefix(&shard, "k/", 10).unwrap().len(), 1);
    assert_eq!(b.telemetry_scan("", 10, false).unwrap().len(), 1);
    assert!(b.state_all().unwrap().contains_key("model.json"));

    // Takeover: a third opens; the second is fenced at its next commit and writes no more.
    b.put_in_place(&shard, "k/2", Prop::Text, b"unacknowledged").unwrap();
    let (_d3, c) = open("c");
    assert!(matches!(b.flush(), Err(CoreError::Fenced { .. })));
    assert!(b.fenced().is_some());
    assert_eq!(c.list_prefix(&shard, "k/", 10).unwrap().len(), 1, "the unacknowledged change is not in the home");
    assert!(matches!(
        b.put_in_place(&shard, "k/3", Prop::Text, b"late"),
        Err(CoreError::Fenced { .. })
    ));
}
