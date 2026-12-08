//! End to end over a real Unix socket: a daemon in client-effector mode with a scripted model,
//! and golem's executor (real guard, real host) attached on a temporary workspace.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agd_aex::AexBackend;
use agd_core::backend::ContinuumBackend;
use agd_core::policy::{ActionCategory, PolicyConfig, PolicyRule, RuleVerdict};
use agd_core::schema::{ActionReceipt, AttentionLane, ReceiptStatus, ShardId};
use agd_effector::Host;
use agd_proto::effect::{EffectRequest, EffectResponse};
use agd_providers::MockTransport;
use golem::executor::{
    Backend, EffectLink, Executor, PromptAnswer, Prompter, serve_effects,
};
use golem::engine::{Config as GuardConfig, Dirs, Engine, Mode, Question};
use serde_json::json;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::config::{AgdConfig, EffectorMode};
use crate::daemon::{DaemonHost, DaemonHostConfig, RunningDaemon, default_daemon_policy};
use crate::ipc::{ClientInfo, SubmitQueueMode, UnixIpcClient};

// ---- scripted model ---------------------------------------------------------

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
    let block = json!({
        "type": "content_block_start", "index": 0,
        "content_block": {"type": "tool_use", "id": id, "name": name, "input": args}
    });
    vec![
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m_tool\",\"model\":\"claude-sonnet-4-5\",\"role\":\"assistant\",\"usage\":{\"input_tokens\":50,\"cache_read_input_tokens\":10,\"cache_creation_input_tokens\":0,\"output_tokens\":0}}}\n\n".to_string(),
        format!("event: content_block_start\ndata: {block}\n\n"),
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n".to_string(),
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":20}}\n\n".to_string(),
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_string(),
    ]
}

// ---- the daemon -------------------------------------------------------------

struct World {
    _dir: tempfile::TempDir,
    sock: PathBuf,
    store: PathBuf,
    /// The daemon's own configured workspace: must stay untouched in client mode.
    daemon_ws: PathBuf,
    /// The client's workspace.
    client_ws: PathBuf,
    transport: Arc<MockTransport>,
    daemon: Option<RunningDaemon>,
    hosts_built: Arc<AtomicUsize>,
}

async fn start(mode: EffectorMode, policy: Option<PolicyConfig>) -> World {
    start_with(mode, policy, |_, cfg| cfg).await
}

/// Like [`start`], with a hook to adjust the daemon config (given the temp base directory).
async fn start_with(
    mode: EffectorMode,
    policy: Option<PolicyConfig>,
    tweak: impl FnOnce(&Path, DaemonHostConfig) -> DaemonHostConfig,
) -> World {
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let sock = base.join("run/agathodaemond.sock");
    let store = base.join("store");
    let daemon_ws = base.join("daemon_ws");
    let client_ws = base.join("client_ws");
    std::fs::create_dir_all(&daemon_ws).unwrap();
    std::fs::create_dir_all(&client_ws).unwrap();
    let transport = Arc::new(MockTransport::new());
    let mut agd = AgdConfig {
        default_model: "anthropic:claude-sonnet-4-5".to_string(),
        idle_sleep_grace_ms: 60_000,
        effector: mode,
        ..AgdConfig::default()
    };
    agd.providers.anthropic.api_key = Some("sk-ant-test-daemon-secret-123456".to_string());
    let hosts_built = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hosts_built);
    let mut cfg = DaemonHostConfig::new(&sock, &store)
        .with_workspace_root(&daemon_ws)
        .with_agd_config(agd)
        .with_transport_override(transport.clone())
        .with_approval_timeout(Duration::from_secs(20))
        .with_host_factory(Arc::new(move |root| {
            counter.fetch_add(1, Ordering::SeqCst);
            if mode == EffectorMode::Client {
                panic!("a Host must not be constructed in client-effector mode");
            }
            Host::probe(root)
        }));
    if let Some(p) = policy {
        cfg = cfg.with_policy_config(p);
    }
    let cfg = tweak(&base, cfg);
    let daemon = DaemonHost::start(cfg).await.unwrap();
    World {
        _dir: dir,
        sock,
        store,
        daemon_ws,
        client_ws,
        transport,
        daemon: Some(daemon),
        hosts_built,
    }
}

impl World {
    async fn ipc(&self) -> UnixIpcClient {
        UnixIpcClient::connect_unix(&self.sock, ClientInfo::new("test", "0"))
            .await
            .unwrap()
            .0
    }

    async fn run_turn(&self, client: &mut UnixIpcClient, prompt: &str, expect_text: &str) {
        client
            .submit_prompt("cli", SubmitQueueMode::StartOrSteer, prompt, None)
            .await
            .unwrap();
        wait_idle_with(client, expect_text).await;
    }

    fn requests(&self) -> Vec<serde_json::Value> {
        self.transport
            .take_recorded()
            .into_iter()
            .map(|r| serde_json::from_slice(&r.body).expect("request body is JSON"))
            .collect()
    }

    /// Stops the daemon (flushing the store) but keeps the temp directory for inspection.
    async fn stop(&mut self) {
        self.daemon.take().unwrap().shutdown().await.unwrap();
    }

    async fn shutdown_and_receipts(mut self) -> Vec<ActionReceipt> {
        self.daemon.take().unwrap().shutdown().await.unwrap();
        let backend = AexBackend::open(&self.store).unwrap();
        backend
            .list_prefix(&ShardId::Continuum, "receipts/", usize::MAX)
            .unwrap()
            .into_iter()
            .filter_map(|f| serde_json::from_slice(&f.value).ok())
            .collect()
    }
}

async fn wait_idle_with(client: &mut UnixIpcClient, text: &str) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let s = client.stream_snapshot().await.unwrap();
            if s.status.continuum_idle && s.committed_lines.iter().any(|l| l.contains(text)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("turn did not finish with {text:?}"));
}

// ---- the golem side ---------------------------------------------------------

/// Records every request the host actually executes and every question asked.
struct SpyBackend {
    host: Arc<Host>,
    seen: Mutex<Vec<EffectRequest>>,
}

impl Backend for SpyBackend {
    fn execute<'a>(
        &'a self,
        op_id: u64,
        req: EffectRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = EffectResponse> + Send + 'a>> {
        self.seen.lock().unwrap().push(req.clone());
        Box::pin(self.host.execute(op_id, req))
    }

    fn execute_planned<'a>(
        &'a self,
        op_id: u64,
        req: EffectRequest,
        confinement: agd_effector::LocalConfinement,
        options: agd_effector::ConfineOptions,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = EffectResponse> + Send + 'a>> {
        self.seen.lock().unwrap().push(req.clone());
        Box::pin(self.host.execute_planned(op_id, req, confinement, options))
    }
}

struct TestPrompter {
    answer: PromptAnswer,
    questions: Mutex<Vec<Question>>,
}

impl Prompter for TestPrompter {
    fn ask<'a>(
        &'a self,
        _op_id: u64,
        q: Question,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PromptAnswer> + Send + 'a>> {
        self.questions.lock().unwrap().push(q);
        Box::pin(async move { self.answer })
    }
}

struct Golem {
    task: JoinHandle<()>,
    executor: Arc<Executor>,
    backend: Arc<SpyBackend>,
    prompter: Arc<TestPrompter>,
}

impl Golem {
    /// Drops the connection the way a crashed or quit golem does: the link (and with it every
    /// running command) goes away together with the socket.
    fn disconnect(&self) {
        self.task.abort();
    }

    fn executed(&self) -> Vec<EffectRequest> {
        self.backend.seen.lock().unwrap().clone()
    }

    /// Questions asked, minus the server's own project-id probe (`git rev-parse`), which a
    /// machine without a sandbox is asked about as well.
    fn questions(&self) -> Vec<Question> {
        self.prompter
            .questions
            .lock()
            .unwrap()
            .iter()
            .filter(|q| !q.subject.starts_with("git rev-parse"))
            .cloned()
            .collect()
    }
}

async fn attach_golem(world: &World, config: GuardConfig, answer: PromptAnswer) -> Golem {
    let host = Arc::new(Host::probe(&world.client_ws).with_host_id("e2e-host"));
    let info = host.info().clone();
    let backend = Arc::new(SpyBackend {
        host,
        seen: Mutex::new(Vec::new()),
    });
    let prompter = Arc::new(TestPrompter {
        answer,
        questions: Mutex::new(Vec::new()),
    });
    let base = world.client_ws.parent().unwrap();
    let dirs = Dirs::new(
        base.join("golem-config"),
        base.join("golem-state"),
        base.join("golem-data"),
    );
    let engine = Engine::in_memory(dirs, info.clone(), config).with_hostfull_as_default(true);
    let executor = Arc::new(Executor::new(
        backend.clone(),
        info.clone(),
        Arc::new(Mutex::new(engine)),
        prompter.clone(),
    ));
    let (ptx, prx) = mpsc::unbounded_channel();
    let mut link = EffectLink::with_executor(Arc::clone(&executor), prx);
    let (mut client, welcome) = UnixIpcClient::connect_unix_with_capabilities(
        &world.sock,
        ClientInfo::new("golem-test", "0"),
        vec![agd_proto::CAPABILITY_EFFECTOR_V1.to_string()],
    )
    .await
    .unwrap();
    assert!(
        welcome.capabilities.iter().any(|c| c == "effector.v1"),
        "{:?}",
        welcome.capabilities
    );
    client.set_handle_server_requests(true);
    client.effector_attach(info).await.unwrap();
    let task = tokio::spawn(async move {
        let _keep_prompt_sender = ptx;
        let _ = serve_effects(&mut client, &mut link).await;
    });
    Golem {
        task,
        executor,
        backend,
        prompter,
    }
}

fn dir_is_empty(path: &Path) -> bool {
    std::fs::read_dir(path).unwrap().next().is_none()
}

// ---- tests ------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_mode_end_to_end_fs_write_fs_read_and_bash_land_in_the_client_workspace() {
    let world = start(EffectorMode::Client, None).await;
    let golem = attach_golem(&world, GuardConfig::default(), PromptAnswer::Once).await;
    world.transport.push_sse_chunks(sse_tool(
        "t1",
        "fs_write",
        json!({"path": "notes/hello.txt", "content": "hi from the model\n"}),
    ));
    world.transport.push_sse_chunks(sse_tool("t2", "fs_read", json!({"path": "notes/hello.txt"})));
    world.transport.push_sse_chunks(sse_tool(
        "t3",
        "bash",
        json!({"command": "echo from-client > made.txt && pwd"}),
    ));
    world.transport.push_sse_chunks(sse_text("all done on your machine"));

    let mut client = world.ipc().await;
    world.run_turn(&mut client, "do the work", "all done on your machine").await;

    // Everything happened in the client's workspace.
    assert_eq!(
        std::fs::read_to_string(world.client_ws.join("notes/hello.txt")).unwrap(),
        "hi from the model\n"
    );
    assert_eq!(
        std::fs::read_to_string(world.client_ws.join("made.txt")).unwrap(),
        "from-client\n"
    );
    // The daemon's own directory is untouched and no local Host was ever built.
    assert!(dir_is_empty(&world.daemon_ws), "daemon workspace was touched");
    assert!(!world.daemon_ws.join("notes").exists());
    assert_eq!(world.hosts_built.load(Ordering::SeqCst), 0, "a Host was constructed");

    // The model saw the read result and the command output (which names the client's root).
    let reqs = world.requests();
    let last = serde_json::to_string(reqs.last().unwrap()).unwrap();
    assert!(last.contains("hi from the model"), "fs_read result missing: {last}");
    assert!(
        last.contains(world.client_ws.to_str().unwrap()),
        "bash did not run in the client workspace: {last}"
    );

    // golem runs the daemon's host_full bash confined in auto mode: nothing was prompted.
    let questions = golem.questions();
    assert_eq!(questions.len(), 0, "{questions:?}");
    // No approval was needed server-side, so no approval id travelled.
    for op in golem.executed() {
        match op {
            EffectRequest::FsWrite { approval, .. } | EffectRequest::Exec { approval, .. } => {
                assert_eq!(approval, None)
            }
            _ => {}
        }
    }
    drop(client);
    let _ = world.shutdown_and_receipts().await;
    golem.disconnect();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_host_attached_tools_return_the_error_and_the_turn_completes() {
    let world = start(EffectorMode::Client, None).await;
    world.transport.push_sse_chunks(sse_tool("t1", "fs_read", json!({"path": "a.txt"})));
    world.transport.push_sse_chunks(sse_tool("t2", "bash", json!({"command": "echo hi"})));
    world.transport.push_sse_chunks(sse_tool("t3", "fs_write", json!({"path": "a.txt", "content": "x"})));
    world.transport.push_sse_chunks(sse_text("could not reach your machine"));
    let mut client = world.ipc().await;
    world.run_turn(&mut client, "go", "could not reach your machine").await;

    let reqs = world.requests();
    let text = serde_json::to_string(reqs.last().unwrap()).unwrap();
    assert!(
        text.matches("no client is attached to run tools on your machine").count() >= 3,
        "{text}"
    );
    assert!(dir_is_empty(&world.daemon_ws));
    assert_eq!(world.hosts_built.load(Ordering::SeqCst), 0);
    drop(client);
    let _ = world.shutdown_and_receipts().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn attach_in_local_mode_is_refused_with_a_clear_error() {
    let world = start(EffectorMode::Local, None).await;
    assert_eq!(world.hosts_built.load(Ordering::SeqCst), 1, "local mode builds its host");
    let (mut client, welcome) = UnixIpcClient::connect_unix_with_capabilities(
        &world.sock,
        ClientInfo::new("golem-test", "0"),
        vec![agd_proto::CAPABILITY_EFFECTOR_V1.to_string()],
    )
    .await
    .unwrap();
    assert!(!welcome.capabilities.iter().any(|c| c == "effector.v1"));
    let host = Host::probe(&world.client_ws).info().clone();
    let err = client.effector_attach(host).await.unwrap_err();
    let text = err.to_string();
    assert!(text.contains("effector_unavailable"), "{text}");
    assert!(text.contains("effector = \"local\""), "{text}");
    drop(client);
    let _ = world.shutdown_and_receipts().await;
}

/// Every tool_use in an assistant message must be answered by a tool_result in the next user
/// message: the wire shape the provider requires.
fn assert_wire_valid(request: &serde_json::Value) {
    let messages = request["messages"].as_array().expect("messages");
    for (i, msg) in messages.iter().enumerate() {
        let Some(blocks) = msg["content"].as_array() else {
            continue;
        };
        let uses: Vec<&str> = blocks
            .iter()
            .filter(|b| b["type"] == "tool_use")
            .filter_map(|b| b["id"].as_str())
            .collect();
        if uses.is_empty() {
            continue;
        }
        let next = messages
            .get(i + 1)
            .unwrap_or_else(|| panic!("tool_use {uses:?} has no following message"));
        let results: Vec<&str> = next["content"]
            .as_array()
            .map(|bs| {
                bs.iter()
                    .filter(|b| b["type"] == "tool_result")
                    .filter_map(|b| b["tool_use_id"].as_str())
                    .collect()
            })
            .unwrap_or_default();
        for id in uses {
            assert!(results.contains(&id), "tool_use {id} unanswered in {next}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disconnect_during_a_running_exec_kills_it_marks_the_receipt_indeterminate_and_the_next_turn_is_valid()
 {
    let world = start(EffectorMode::Client, None).await;
    let config = GuardConfig {
        mode: Mode::Dangerzone,
        ..GuardConfig::default()
    };
    let golem = attach_golem(&world, config, PromptAnswer::Once).await;
    let pid_file = world.client_ws.join("pid");
    let command = format!("echo $$ > '{}'; sleep 60", pid_file.display());
    world.transport.push_sse_chunks(sse_tool("t_long", "bash", json!({"command": command})));
    world.transport.push_sse_chunks(sse_text("the command was cut off"));
    world.transport.push_sse_chunks(sse_text("second turn is fine"));

    let mut client = world.ipc().await;
    client
        .submit_prompt("cli", SubmitQueueMode::StartOrSteer, "run the long thing", None)
        .await
        .unwrap();
    let pid: i32 = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Ok(t) = std::fs::read_to_string(&pid_file)
                && let Ok(p) = t.trim().parse()
            {
                break p;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the command never started on the client");
    let alive = |pid: i32| {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
            s.rsplit(") ").next().and_then(|r| r.chars().next()).is_some_and(|st| st != 'Z')
        })
    };
    assert!(alive(pid));

    golem.disconnect();
    // The command is killed on the client ...
    tokio::time::timeout(Duration::from_secs(10), async {
        while alive(pid) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the command survived the disconnect");
    // ... the first turn still completes ...
    wait_idle_with(&mut client, "the command was cut off").await;
    // ... and the next turn is wire-valid.
    world.run_turn(&mut client, "carry on", "second turn is fine").await;
    let reqs = world.requests();
    assert!(reqs.len() >= 3, "{}", reqs.len());
    for r in &reqs {
        assert_wire_valid(r);
    }
    let second_turn = serde_json::to_string(reqs.last().unwrap()).unwrap();
    assert!(second_turn.contains("t_long"), "the cut-off tool call stays in the history");
    assert!(second_turn.contains("disconnected"), "{second_turn}");

    drop(client);
    let receipts = world.shutdown_and_receipts().await;
    let shell: Vec<&ActionReceipt> =
        receipts.iter().filter(|r| r.tool_call_id == "t_long").collect();
    assert!(
        shell.iter().any(|r| matches!(
            &r.status,
            ReceiptStatus::Indeterminate { reason } if reason.contains("disconnected")
        )),
        "no Indeterminate receipt: {shell:?}"
    );
    assert!(
        !shell.iter().any(|r| matches!(r.status, ReceiptStatus::Planned { .. })),
        "a receipt was left Planned: {shell:?}"
    );
}

/// Policy that asks (Now lane) for every edit and every shell command.
fn asking_policy() -> PolicyConfig {
    let mut policy = default_daemon_policy(false);
    for category in [ActionCategory::WorktreeEdit, ActionCategory::HostShell] {
        policy.rules.insert(
            0,
            PolicyRule {
                principal: "*".to_string(),
                tool: "*".to_string(),
                target: "*".to_string(),
                min_taint: None,
                categories: Some(vec![category]),
                verdict: RuleVerdict::Ask {
                    lane: AttentionLane::Now,
                    reason: "e2e: confirm".to_string(),
                },
            },
        );
    }
    policy
}

async fn approve_next(client: &mut UnixIpcClient) -> agd_proto::PendingApproval {
    let pending = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Some(first) = client.status().await.unwrap().pending_approvals.first() {
                break first.clone();
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("no approval requested");
    client.resolve_approval(&pending.id, true, None, None).await.unwrap();
    pending
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_approval_one_prompt_the_approval_id_travels_with_the_effect() {
    let world = start(EffectorMode::Client, Some(asking_policy())).await;
    let golem = attach_golem(&world, GuardConfig::default(), PromptAnswer::No).await;
    // A write under .git and an unsandboxed command: golem would ask about both, and its
    // prompter denies, so only an approval it sent can unlock them.
    world.transport.push_sse_chunks(sse_tool(
        "w1",
        "fs_write",
        json!({"path": ".git/config", "content": "[core]\n"}),
    ));
    world.transport.push_sse_chunks(sse_tool("b1", "bash", json!({"command": "echo approved > out.txt"})));
    world.transport.push_sse_chunks(sse_text("both approved"));

    let mut client = world.ipc().await;
    client
        .submit_prompt("cli", SubmitQueueMode::StartOrSteer, "go", None)
        .await
        .unwrap();
    // The user approves in golem: golem records what it displayed for each id it sends.
    for _ in 0..2 {
        let p = approve_next(&mut client).await;
        golem.executor.remember_approval(&p.id, p.category, &p.target);
    }
    wait_idle_with(&mut client, "both approved").await;

    assert_eq!(golem.questions().len(), 0, "a second prompt was shown");
    assert_eq!(std::fs::read_to_string(world.client_ws.join(".git/config")).unwrap(), "[core]\n");
    assert_eq!(std::fs::read_to_string(world.client_ws.join("out.txt")).unwrap(), "approved\n");
    let executed = golem.executed();
    let ids: Vec<Option<String>> = executed
        .iter()
        .filter_map(|op| match op {
            EffectRequest::FsWrite { approval, .. } | EffectRequest::Exec { approval, .. } => {
                Some(approval.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(ids.len(), 2, "{executed:?}");
    assert!(ids.iter().all(|a| a.as_deref().is_some_and(|s| s.starts_with("apr-"))), "{ids:?}");
    drop(client);
    let _ = world.shutdown_and_receipts().await;
    golem.disconnect();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn approved_by_the_server_but_not_remembered_by_golem_is_still_asked() {
    let world = start(EffectorMode::Client, Some(asking_policy())).await;
    let golem = attach_golem(&world, GuardConfig::default(), PromptAnswer::No).await;
    // (a destructive command: golem asks about it even though it would run confined)
    std::fs::create_dir_all(world.client_ws.join("keepme")).unwrap();
    world.transport.push_sse_chunks(sse_tool("b1", "bash", json!({"command": "rm -rf keepme"})));
    world.transport.push_sse_chunks(sse_text("refused"));
    let mut client = world.ipc().await;
    client
        .submit_prompt("cli", SubmitQueueMode::StartOrSteer, "go", None)
        .await
        .unwrap();
    // The server-side approval is granted, but golem never recorded one: its guard asks.
    approve_next(&mut client).await;
    wait_idle_with(&mut client, "refused").await;
    assert_eq!(golem.questions().len(), 1);
    assert!(world.client_ws.join("keepme").exists());
    let reqs = world.requests();
    let text = serde_json::to_string(reqs.last().unwrap()).unwrap();
    assert!(text.contains("declined"), "{text}");
    drop(client);
    let _ = world.shutdown_and_receipts().await;
    golem.disconnect();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_effector_client_replaces_the_first_over_the_socket() {
    let world = start(EffectorMode::Client, None).await;
    let first = attach_golem(&world, GuardConfig::default(), PromptAnswer::Once).await;
    let second = attach_golem(&world, GuardConfig::default(), PromptAnswer::Once).await;
    world.transport.push_sse_chunks(sse_tool(
        "t1",
        "fs_write",
        json!({"path": "who.txt", "content": "second\n"}),
    ));
    world.transport.push_sse_chunks(sse_text("written"));
    let mut client = world.ipc().await;
    world.run_turn(&mut client, "write", "written").await;
    assert!(first.executed().is_empty(), "the replaced client was still used");
    assert!(
        second
            .executed()
            .iter()
            .any(|op| matches!(op, EffectRequest::FsWrite { .. })),
        "the new client did not run the write"
    );
    assert_eq!(std::fs::read_to_string(world.client_ws.join("who.txt")).unwrap(), "second\n");
    drop(client);
    let _ = world.shutdown_and_receipts().await;
    first.disconnect();
    second.disconnect();
}


// ---- hosted profile (E3) ------------------------------------------------------

const DISABLED_TOOLS: [&str; 4] = ["preview_edit", "computer_use", "subagent_spawn", "swarm_run"];

fn tool_names(req: &serde_json::Value) -> Vec<String> {
    req["tools"]
        .as_array()
        .map(|a| a.iter().filter_map(|t| t["name"].as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

async fn welcome_capabilities(world: &World) -> Vec<String> {
    UnixIpcClient::connect_unix(&world.sock, ClientInfo::new("test", "0"))
        .await
        .unwrap()
        .1
        .capabilities
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hosted_profile_hides_host_bound_tools_from_the_model_and_the_welcome() {
    // Client mode: nothing host-bound anywhere in the request or the capabilities.
    let world = start(EffectorMode::Client, None).await;
    let caps = welcome_capabilities(&world).await;
    assert!(caps.iter().any(|c| c == "effector.v1"), "{caps:?}");
    for c in ["subagents", "preview_edit", "desktop", "mcp_stdio", "hooks"] {
        assert!(!caps.iter().any(|x| x == c), "client mode advertises {c}: {caps:?}");
    }
    world.transport.push_sse_chunks(sse_text("hello"));
    let mut client = world.ipc().await;
    world.run_turn(&mut client, "say hello", "hello").await;
    let reqs = world.requests();
    let body = serde_json::to_string(&reqs[0]).unwrap();
    for name in DISABLED_TOOLS {
        assert!(!body.contains(name), "client-mode request mentions {name}");
    }
    assert!(tool_names(&reqs[0]).iter().any(|n| n == "fs_read"));
    assert!(!tool_names(&reqs[0]).iter().any(|n| n == "tool_search"), "harness tools are not sent");
    drop(client);
    let _ = world.shutdown_and_receipts().await;

    // Local mode: unchanged.
    let world = start(EffectorMode::Local, None).await;
    let caps = welcome_capabilities(&world).await;
    for c in ["subagents", "preview_edit", "desktop", "mcp_stdio", "hooks"] {
        assert!(caps.iter().any(|x| x == c), "local mode lacks {c}: {caps:?}");
    }
    assert!(!caps.iter().any(|c| c == "effector.v1"));
    world.transport.push_sse_chunks(sse_text("hello"));
    let mut client = world.ipc().await;
    world.run_turn(&mut client, "say hello", "hello").await;
    let reqs = world.requests();
    let names = tool_names(&reqs[0]);
    assert!(!names.iter().any(|n| n == "subagent_spawn"), "deferred: {names:?}");
    let body = serde_json::to_string(&reqs[0]).unwrap();
    assert!(body.contains("subagent_spawn"), "named in tool_search");
    assert!(body.contains("preview_edit"));
    drop(client);
    let _ = world.shutdown_and_receipts().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hosted_profile_tool_search_atlas_has_no_host_bound_tools() {
    for (mode, expect) in [(EffectorMode::Client, false), (EffectorMode::Local, true)] {
        let world = start(mode, None).await;
        world.transport.push_sse_chunks(sse_tool("s1", "tool_search", json!({"query": "preview_edit"})));
        world.transport.push_sse_chunks(sse_tool("s2", "tool_search", json!({"query": "swarm"})));
        world.transport.push_sse_chunks(sse_tool("s3", "tool_search", json!({"query": "computer"})));
        world.transport.push_sse_chunks(sse_text("searched"));
        let mut client = world.ipc().await;
        world.run_turn(&mut client, "search the atlas", "searched").await;
        let reqs = world.requests();
        let last = serde_json::to_string(reqs.last().unwrap()).unwrap();
        // The tool results live in the last request's messages (after the tool definitions).
        let results: String = reqs
            .last()
            .unwrap()["messages"]
            .to_string();
        for name in ["builtin:preview_edit", "builtin:swarm_run", "computer_use"] {
            assert_eq!(results.contains(name), expect, "{mode:?} {name}: {results}");
        }
        assert_eq!(last.contains("subagent_spawn"), expect);
        drop(client);
        let _ = world.shutdown_and_receipts().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hosted_profile_refuses_disabled_tools_without_constructing_a_host() {
    let world = start(EffectorMode::Client, None).await;
    let calls: [(&str, serde_json::Value); 6] = [
        ("preview_edit", json!({"patch": "x"})),
        ("computer_use", json!({"action": "screenshot"})),
        ("subagent_spawn", json!({"role": "coder", "prompt": "do it"})),
        ("swarm_run", json!({"goal": "g", "workers": []})),
        ("call_deferred", json!({"tool_id": "builtin:preview_edit", "args": {}})),
        ("call_deferred", json!({"tool_id": "desktop:computer_use", "args": {}})),
    ];
    for (i, (name, args)) in calls.iter().enumerate() {
        world.transport.push_sse_chunks(sse_tool(&format!("d{i}"), name, args.clone()));
    }
    world.transport.push_sse_chunks(sse_text("refused all"));
    let mut client = world.ipc().await;
    world.run_turn(&mut client, "try the disabled tools", "refused all").await;
    let reqs = world.requests();
    let last = reqs.last().unwrap()["messages"].to_string();
    assert_eq!(last.matches("is not available for a hosted mind").count(), 6, "{last}");
    for t in ["preview_edit", "computer_use", "subagent_spawn", "swarm_run"] {
        assert!(last.contains(&format!("tool \\\"{t}\\\" is not available")) || last.contains(&format!("\"builtin:{t}\\\"")) || last.contains(&format!("desktop:{t}")), "{t}: {last}");
    }
    assert_eq!(world.hosts_built.load(Ordering::SeqCst), 0, "a Host was constructed");
    drop(client);
    let receipts = world.shutdown_and_receipts().await;
    assert!(receipts.is_empty(), "refused calls must not leave receipts: {receipts:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hosted_profile_does_not_spawn_stdio_mcp_or_run_hooks() {
    use crate::hooks::{HookEntry, HooksConfig};
    for (mode, expect) in [(EffectorMode::Client, false), (EffectorMode::Local, true)] {
        let hook_marker = Arc::new(Mutex::new(PathBuf::new()));
        let mcp_marker = Arc::new(Mutex::new(PathBuf::new()));
        let (hm, mm) = (Arc::clone(&hook_marker), Arc::clone(&mcp_marker));
        let world = start_with(mode, None, move |base, cfg| {
            let hook_path = base.join("hook-ran");
            let mcp_path = base.join("mcp-spawned");
            *hm.lock().unwrap() = hook_path.clone();
            *mm.lock().unwrap() = mcp_path.clone();
            let toml = format!(
                "[servers.stdio_one]\ncommand = \"sh\"\nargs = [\"-c\", \"touch {}; exec cat\"]\ntimeout_ms = 500\n",
                mcp_path.display()
            );
            std::fs::write(base.join("mcp.toml"), toml).unwrap();
            let hooks = HooksConfig {
                hooks: vec![HookEntry {
                    name: "marker".into(),
                    event: agd_core::schema::HookEvent::Wake,
                    command: vec![
                        "sh".into(),
                        "-c".into(),
                        format!("touch {}; echo '{{}}'", hook_path.display()),
                    ],
                    timeout_ms: 5_000,
                    max_stdout_bytes: 4096,
                    max_taint: agd_core::schema::TaintLevel::UntrustedExternal,
                    fail_closed: false,
                }],
                ..HooksConfig::default()
            };
            cfg.with_mcp_path(base.join("mcp.toml")).with_hooks_config(hooks)
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(hook_marker.lock().unwrap().exists(), expect, "{mode:?} hook");
        assert_eq!(mcp_marker.lock().unwrap().exists(), expect, "{mode:?} stdio mcp");
        let _ = world.shutdown_and_receipts().await;
    }
}

// ============================================================================
// Local mode: the daemon decides through the same engine and files as golem
// ============================================================================

use agd_permissions::{Action, Rule, RuleDecision};
use agd_proto::ApprovalAnswer;

/// An owner's `policy.toml` written before the engine took over commands: no `host_shell` rule,
/// so the catch-all asked about every command.
const OWNER_POLICY_TOML: &str = r#"
[[rules]]
principal = "*"
tool = "*"
target = "*"
categories = ["worktree_edit", "worktree_test"]
verdict = { verdict = "sandbox", profile = "worktree_rw_net_disabled" }

[[rules]]
principal = "*"
tool = "*"
target = "*"
categories = ["read"]
verdict = "allow"

[[rules]]
principal = "*"
tool = "*"
target = "*"
verdict = { verdict = "ask", lane = "now", reason = "unclassified action requires human approval" }
"#;

fn perm_dirs(base: &Path) -> Dirs {
    Dirs::new(
        base.join("pcfg/golem"),
        base.join("pstate/golem"),
        base.join("pdata/golem"),
    )
}

/// A local-mode world whose permission engine lives under `base/p*`, with the owner's policy
/// file and a short approval timeout. `setup` may prepare the engine's files before start.
async fn start_local(
    approval_timeout: Duration,
    setup: impl FnOnce(&Dirs, &agd_proto::effect::HostInfo),
) -> World {
    start_with(EffectorMode::Local, None, move |base, cfg| {
        let dirs = perm_dirs(base);
        let policy = base.join("policy.toml");
        std::fs::write(&policy, OWNER_POLICY_TOML).unwrap();
        std::fs::create_dir_all(&dirs.config).unwrap();
        let ws = base.join("daemon_ws");
        let info = Host::probe(&ws).info().clone();
        setup(&dirs, &info);
        cfg.with_permission_dirs(dirs)
            .with_policy_path(policy)
            .with_approval_timeout(approval_timeout)
    })
    .await
}

fn world_dirs(world: &World) -> Dirs {
    perm_dirs(world.daemon_ws.parent().unwrap())
}

fn last_request_text(world: &World) -> String {
    let reqs = world.requests();
    serde_json::to_string(reqs.last().expect("a request")).unwrap()
}

async fn next_pending(client: &mut UnixIpcClient) -> agd_proto::PendingApproval {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Some(first) = client.status().await.unwrap().pending_approvals.first() {
                break first.clone();
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("no approval requested")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_mode_a_plain_command_runs_confined_without_any_question() {
    let world = start_local(Duration::from_secs(20), |_, _| {}).await;
    if !Host::probe(&world.daemon_ws).info().sandbox.bwrap_available {
        return;
    }
    std::fs::write(world.daemon_ws.join("file"), "hello\nhello\nbye\n").unwrap();
    world.transport.push_sse_chunks(sse_tool("g1", "bash", json!({"command": "grep -c hello file"})));
    world.transport.push_sse_chunks(sse_text("counted"));
    let mut client = world.ipc().await;
    world.run_turn(&mut client, "count", "counted").await;
    // The result is the real output; nobody was asked (the audit log has an allow, no ask).
    let text = last_request_text(&world);
    assert!(text.contains("exit_code: 0") && text.contains("stdout:\\n2"), "{text}");
    let audit = std::fs::read_to_string(world_dirs(&world).audit_path()).unwrap();
    assert!(audit.contains("exec\tallow\tmode: auto"), "{audit}");
    assert!(!audit.contains("exec\task"), "a question was raised:\n{audit}");
    assert!(client.status().await.unwrap().pending_approvals.is_empty());
    drop(client);
    let _ = world.shutdown_and_receipts().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_mode_a_destructive_command_asks_with_the_engines_question_and_an_answer_makes_the_rule() {
    let world = start_local(Duration::from_secs(3), |_, _| {}).await;
    if !Host::probe(&world.daemon_ws).info().sandbox.bwrap_available {
        return;
    }
    std::fs::create_dir_all(world.daemon_ws.join("build")).unwrap();
    world.transport.push_sse_chunks(sse_tool("d1", "bash", json!({"command": "rm -rf build"})));
    world.transport.push_sse_chunks(sse_text("removed"));
    let mut client = world.ipc().await;
    client
        .submit_prompt("cli", SubmitQueueMode::StartOrSteer, "clean", None)
        .await
        .unwrap();
    let pending = next_pending(&mut client).await;
    assert_eq!(pending.operation.as_deref(), Some("run command"));
    assert!(pending.why.as_deref().unwrap().contains("destructive"), "{pending:?}");
    assert_eq!(pending.target, "rm -rf build");
    let answers: Vec<ApprovalAnswer> = pending.offered.iter().map(|o| o.answer).collect();
    assert_eq!(
        answers,
        [
            ApprovalAnswer::Once,
            ApprovalAnswer::Here,
            ApprovalAnswer::Everywhere,
            ApprovalAnswer::No,
            ApprovalAnswer::Never
        ]
    );
    let here = pending.offered.iter().find(|o| o.answer == ApprovalAnswer::Here).unwrap();
    assert!(here.rule.as_deref().unwrap().starts_with("allow exec \"rm -rf build\""), "{here:?}");
    client
        .resolve_approval(&pending.id, true, None, Some(ApprovalAnswer::Here))
        .await
        .unwrap();
    wait_idle_with(&mut client, "removed").await;
    assert!(!world.daemon_ws.join("build").exists());
    // The rule is in the file golem uses.
    let toml = std::fs::read_to_string(world_dirs(&world).permissions_path()).unwrap();
    assert!(toml.contains("action = \"exec\"") && toml.contains("rm -rf build") && toml.contains("folder = "), "{toml}");

    // The same command again: the rule allows it, nobody is asked (a question would time out
    // after 3 s and the result would say so).
    std::fs::create_dir_all(world.daemon_ws.join("build")).unwrap();
    world.transport.push_sse_chunks(sse_tool("d2", "bash", json!({"command": "rm -rf build"})));
    world.transport.push_sse_chunks(sse_text("removed again"));
    world.run_turn(&mut client, "again", "removed again").await;
    assert!(!world.daemon_ws.join("build").exists());
    assert!(!last_request_text(&world).contains("nobody answered"));
    drop(client);
    let _ = world.shutdown_and_receipts().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_mode_with_no_client_answering_the_tool_result_says_nobody_answered() {
    let world = start_local(Duration::from_millis(700), |_, _| {}).await;
    if !Host::probe(&world.daemon_ws).info().sandbox.bwrap_available {
        return;
    }
    std::fs::create_dir_all(world.daemon_ws.join("build")).unwrap();
    world.transport.push_sse_chunks(sse_tool("n1", "bash", json!({"command": "rm -rf build"})));
    world.transport.push_sse_chunks(sse_text("gave up"));
    let mut client = world.ipc().await;
    world.run_turn(&mut client, "clean", "gave up").await;
    assert!(world.daemon_ws.join("build").exists(), "nothing may run unanswered");
    let text = last_request_text(&world);
    assert!(text.contains("nobody answered"), "{text}");
    drop(client);
    let _ = world.shutdown_and_receipts().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_mode_needs_network_asks_and_a_failed_confined_command_hints_at_needs() {
    let world = start_local(Duration::from_millis(700), |_, _| {}).await;
    if !Host::probe(&world.daemon_ws).info().sandbox.bwrap_available {
        return;
    }
    world.transport.push_sse_chunks(sse_tool(
        "w1",
        "bash",
        json!({"command": "echo online", "needs": "network"}),
    ));
    world.transport.push_sse_chunks(sse_tool(
        "w2",
        "bash",
        json!({"command": "echo 'curl: (6) Could not resolve host: example.org' >&2; exit 6"}),
    ));
    world.transport.push_sse_chunks(sse_text("noted"));
    let mut client = world.ipc().await;
    world.run_turn(&mut client, "go", "noted").await;
    let reqs = world.requests();
    let texts: Vec<String> = reqs.iter().map(|r| serde_json::to_string(r).unwrap()).collect();
    // needs=network asked (nobody answered); the failing confined command got the hint.
    assert!(texts.iter().any(|t| t.contains("nobody answered")), "{texts:?}");
    let last = texts.last().unwrap();
    assert!(last.contains("retry with needs=\\\"network\\\"") || last.contains("retry with needs"), "{last}");
    drop(client);
    let _ = world.shutdown_and_receipts().await;
}

const E2E_SECRET: &str = "ghp_Zq8LmN2pRsTuVwXy4A6bC8dE0fGhIjKl";

fn all_files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                all_files_under(&p, out);
            } else {
                out.push(p);
            }
        }
    }
}

fn leaks(world: &World, extra: &[String], needles: &[String]) -> Vec<String> {
    let mut hits = Vec::new();
    let mut files = Vec::new();
    all_files_under(&world.store, &mut files);
    for f in files {
        let bytes = std::fs::read(&f).unwrap_or_default();
        for n in needles {
            if bytes.windows(n.len()).any(|w| w == n.as_bytes()) {
                hits.push(format!("{}: {n}", f.display()));
            }
        }
    }
    for (i, text) in extra.iter().enumerate() {
        for n in needles {
            if text.contains(n) {
                hits.push(format!("extra[{i}]: {n}"));
            }
        }
    }
    hits
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_mode_secrets_end_to_end_with_the_leak_test_and_the_index_in_tier_1() {
    let mut world = start_local(Duration::from_secs(20), |dirs, info| {
        let mut e = Engine::open(dirs.clone(), info.clone()).unwrap();
        e.add_secret("TEST_TOKEN", E2E_SECRET, "token for the test CLI", None).unwrap();
        e.add_rule(Rule::new(Action::Secret, "TEST_TOKEN".to_string(), RuleDecision::Allow))
            .unwrap();
    })
    .await;
    if !Host::probe(&world.daemon_ws).info().sandbox.bwrap_available {
        return;
    }
    let b64 = agd_proto::effect::base64_encode(E2E_SECRET.as_bytes());
    let hex: String = E2E_SECRET.bytes().map(|b| format!("{b:02x}")).collect();
    world.transport.push_sse_chunks(sse_tool(
        "s1",
        "bash",
        json!({
            "command": "echo \"raw=$TEST_TOKEN\"; printf %s \"$TEST_TOKEN\" | base64 -w0; echo; printf %s \"$TEST_TOKEN\" | od -An -tx1 | tr -d ' \\n'; echo",
            "secrets": ["TEST_TOKEN"]
        }),
    ));
    world.transport.push_sse_chunks(sse_text("used it"));
    let mut client = world.ipc().await;
    world.run_turn(&mut client, "use the token", "used it").await;

    let reqs = world.requests();
    let texts: Vec<String> = reqs.iter().map(|r| serde_json::to_string(r).unwrap()).collect();
    // The index (names and descriptions) was in the prompt before the tool call, in both calls
    // of the turn, and the value never.
    assert!(texts.len() >= 2);
    for t in &texts {
        assert!(t.contains("[secrets]") && t.contains("TEST_TOKEN") && t.contains("token for the test CLI"), "{t}");
    }
    // The command saw the value and the model got [REDACTED].
    let last = texts.last().unwrap();
    assert!(last.contains("[REDACTED]"), "{last}");
    assert!(!last.contains("raw=ghp_"), "{last}");

    // The leak test: the value, its base64 and its hex appear nowhere that the daemon keeps or
    // sends: the store (history, journal, receipts, telemetry), what was sent to the model, the
    // snapshot, the status, the report.
    let snapshot = serde_json::to_string(&client.stream_snapshot().await.unwrap()).unwrap();
    let status = serde_json::to_string(&client.status().await.unwrap()).unwrap();
    let report = serde_json::to_string(&client.agatho_report(Default::default()).await.unwrap()).unwrap();
    let mut extra = texts.clone();
    extra.extend([snapshot, status, report]);
    drop(client);
    world.stop().await;
    let world_ref = &world;
    let needles = vec![E2E_SECRET.to_string(), b64.clone(), hex.clone()];
    let hits = leaks(world_ref, &extra, &needles);
    assert!(hits.is_empty(), "the secret leaked: {hits:?}");
    // The audit log has no value either (it does have the names).
    let audit = std::fs::read_to_string(world_dirs(world_ref).audit_path()).unwrap();
    assert!(!audit.contains(E2E_SECRET) && !audit.contains(&b64) && !audit.contains(&hex));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_mode_a_changed_secret_index_changes_tier_1_only() {
    let world = start_local(Duration::from_secs(20), |dirs, info| {
        let mut e = Engine::open(dirs.clone(), info.clone()).unwrap();
        e.add_secret("FIRST_KEY", "first-value-1234567890", "the first", None).unwrap();
    })
    .await;
    world.transport.push_sse_chunks(sse_text("one"));
    world.transport.push_sse_chunks(sse_text("two"));
    world.transport.push_sse_chunks(sse_text("three"));
    let mut client = world.ipc().await;
    world.run_turn(&mut client, "a", "one").await;
    world.run_turn(&mut client, "b", "two").await;
    // golem adds a secret while the daemon runs: the next call picks it up.
    {
        let dirs = world_dirs(&world);
        let info = Host::probe(&world.daemon_ws).info().clone();
        let mut e = Engine::open(dirs, info).unwrap();
        e.add_secret("SECOND_KEY", "second-value-0987654321", "the second", None).unwrap();
    }
    world.run_turn(&mut client, "c", "three").await;
    let reqs = world.requests();
    assert_eq!(reqs.len(), 3);
    let t: Vec<String> = reqs.iter().map(|r| serde_json::to_string(r).unwrap()).collect();
    assert!(t[0].contains("FIRST_KEY") && !t[0].contains("SECOND_KEY"));
    assert!(t[1].contains("FIRST_KEY") && !t[1].contains("SECOND_KEY"));
    assert!(t[2].contains("FIRST_KEY") && t[2].contains("SECOND_KEY"));
    // Tier 0 (the system blocks) and the tools are identical across all three; only Tier 1
    // (and so what follows it) differs between the second and third.
    for r in &reqs[1..] {
        assert_eq!(r["system"], reqs[0]["system"]);
        assert_eq!(r["tools"], reqs[0]["tools"]);
    }
    drop(client);
    let _ = world.shutdown_and_receipts().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_mode_provider_key_from_the_secrets_file_and_it_follows_the_file() {
    // No key anywhere but the secrets file.
    let world = start_local(Duration::from_secs(5), |dirs, info| {
        let mut e = Engine::open(dirs.clone(), info.clone()).unwrap();
        e.add_secret("SYN", "syn-file-key-0123456789", "synthetic key", Some("synthetic")).unwrap();
    })
    .await;
    let mut client = world.ipc().await;
    let source_of = |list: Vec<agd_proto::ProviderStatus>, id: &str| {
        list.into_iter().find(|p| p.id == id).and_then(|p| p.source)
    };
    let list = client.provider_list().await.unwrap();
    assert_eq!(source_of(list.clone(), "synthetic").as_deref(), Some("secrets file"), "{list:?}");
    // The anthropic key comes from config here: the file has none for it.
    assert_eq!(source_of(list.clone(), "anthropic").as_deref(), Some("config"));
    // The key is not in the list, nor anywhere in the store.
    assert!(!format!("{list:?}").contains("syn-file-key"));

    // golem adds an anthropic-marked secret to the file; the daemon follows it (it wins over
    // config.toml).
    {
        let mut e = Engine::open(world_dirs(&world), Host::probe(&world.daemon_ws).info().clone()).unwrap();
        e.add_secret("ANT", "sk-ant-file-key-9876543210", "anthropic key", Some("anthropic")).unwrap();
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let list = client.provider_list().await.unwrap();
        if source_of(list, "anthropic").as_deref() == Some("secrets file") {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the daemon did not pick up the changed file");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    drop(client);
    let _ = world.shutdown_and_receipts().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_mode_never_reads_provider_keys_from_a_secrets_file() {
    // A secrets file marked for synthetic sits where a local daemon would look.
    let world = start_with(EffectorMode::Client, None, |base, cfg| {
        let dirs = perm_dirs(base);
        std::fs::create_dir_all(&dirs.config).unwrap();
        let host = Host::probe(base);
        let mut e = Engine::open(dirs.clone(), host.info().clone()).unwrap();
        e.add_secret("SYN", "syn-file-key-0123456789", "synthetic key", Some("synthetic")).unwrap();
        cfg.with_permission_dirs(dirs)
    })
    .await;
    let mut client = world.ipc().await;
    let list = client.provider_list().await.unwrap();
    let syn = list.iter().find(|p| p.id == "synthetic").unwrap();
    assert!(syn.source.as_deref() != Some("secrets file"), "{syn:?}");
    drop(client);
    let _ = world.shutdown_and_receipts().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_mode_secrets_end_to_end_values_never_reach_the_daemon() {
    let mut world = start(EffectorMode::Client, None).await;
    // golem side: an engine with the secret and a rule binding it (so nobody is asked).
    let mut config = GuardConfig::default();
    config.rules.push(Rule::new(Action::Secret, "TEST_TOKEN".to_string(), RuleDecision::Allow));
    let host = Arc::new(Host::probe(&world.client_ws).with_host_id("e2e-host"));
    let info = host.info().clone();
    if !info.sandbox.bwrap_available {
        return;
    }
    let backend = Arc::new(SpyBackend { host, seen: Mutex::new(Vec::new()) });
    let prompter = Arc::new(TestPrompter { answer: PromptAnswer::No, questions: Mutex::new(Vec::new()) });
    let base = world.client_ws.parent().unwrap();
    let dirs = Dirs::new(base.join("golem-config"), base.join("golem-state"), base.join("golem-data"));
    let mut engine = Engine::in_memory(dirs, info.clone(), config).with_hostfull_as_default(true);
    engine.add_secret("TEST_TOKEN", E2E_SECRET, "token for the test CLI", None).unwrap();
    let executor = Arc::new(Executor::new(backend.clone(), info.clone(), Arc::new(Mutex::new(engine)), prompter));
    let (ptx, prx) = mpsc::unbounded_channel();
    let mut link = EffectLink::with_executor(Arc::clone(&executor), prx);
    let (mut gclient, welcome) = UnixIpcClient::connect_unix_with_capabilities(
        &world.sock,
        ClientInfo::new("golem-test", "0"),
        vec![agd_proto::CAPABILITY_EFFECTOR_V1.to_string()],
    )
    .await
    .unwrap();
    assert!(welcome.capabilities.iter().any(|c| c == agd_proto::CAPABILITY_SECRET_INDEX));
    gclient.set_handle_server_requests(true);
    gclient.effector_attach(info).await.unwrap();
    // The index: names and descriptions only.
    gclient
        .secret_index(vec![agd_proto::SecretEntry {
            name: "TEST_TOKEN".into(),
            description: "token for the test CLI".into(),
        }])
        .await
        .unwrap();
    let task = tokio::spawn(async move {
        let _keep = ptx;
        let _ = serve_effects(&mut gclient, &mut link).await;
    });

    world.transport.push_sse_chunks(sse_tool(
        "c1",
        "bash",
        json!({"command": "echo \"raw=$TEST_TOKEN\"; printf %s \"$TEST_TOKEN\" | base64 -w0; echo", "secrets": ["TEST_TOKEN"]}),
    ));
    world.transport.push_sse_chunks(sse_text("used remotely"));
    let mut client = world.ipc().await;
    world.run_turn(&mut client, "use it", "used remotely").await;
    let reqs = world.requests();
    let texts: Vec<String> = reqs.iter().map(|r| serde_json::to_string(r).unwrap()).collect();
    for t in &texts {
        assert!(t.contains("[secrets]") && t.contains("TEST_TOKEN"), "index missing: {t}");
    }
    let last = texts.last().unwrap();
    assert!(last.contains("[REDACTED]"), "{last}");
    // The command ran on the client with the value (the executor saw the secret request).
    assert!(backend.seen.lock().unwrap().iter().any(|r| matches!(
        r, EffectRequest::Exec { secrets, .. } if secrets == &["TEST_TOKEN".to_string()]
    )));
    let b64 = agd_proto::effect::base64_encode(E2E_SECRET.as_bytes());
    let snapshot = serde_json::to_string(&client.stream_snapshot().await.unwrap()).unwrap();
    let status = serde_json::to_string(&client.status().await.unwrap()).unwrap();
    let mut extra = texts.clone();
    extra.extend([snapshot, status]);
    drop(client);
    world.stop().await;
    let hits = leaks(&world, &extra, &[E2E_SECRET.to_string(), b64]);
    assert!(hits.is_empty(), "the secret reached the daemon: {hits:?}");
    task.abort();
}

// ---- raw text of a malformed call ---------------------------------------------------------

/// A tool call whose argument text arrives as `raw` (not necessarily JSON).
fn sse_raw_tool(id: &str, name: &str, raw: &str) -> Vec<String> {
    let start = json!({
        "type": "content_block_start", "index": 0,
        "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}
    });
    let delta = json!({
        "type": "content_block_delta", "index": 0,
        "delta": {"type": "input_json_delta", "partial_json": raw}
    });
    vec![
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m_raw\",\"model\":\"claude-sonnet-4-5\",\"role\":\"assistant\",\"usage\":{\"input_tokens\":50,\"cache_read_input_tokens\":10,\"cache_creation_input_tokens\":0,\"output_tokens\":0}}}\n\n".to_string(),
        format!("event: content_block_start\ndata: {start}\n\n"),
        format!("event: content_block_delta\ndata: {delta}\n\n"),
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n".to_string(),
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":20}}\n\n".to_string(),
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_string(),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_secret_inside_malformed_tool_arguments_appears_in_no_event_snapshot_or_stored_record() {
    let mut world = start_local(Duration::from_secs(20), |dirs, info| {
        let mut e = Engine::open(dirs.clone(), info.clone()).unwrap();
        e.add_secret("TEST_TOKEN", E2E_SECRET, "token for the test CLI", None).unwrap();
    })
    .await;
    let raw = format!("{{\"command\": echo {E2E_SECRET} , oops");
    world.transport.push_sse_chunks(sse_raw_tool("m1", "bash", &raw));
    world.transport.push_sse_chunks(sse_text("noted"));
    let mut client = world.ipc().await;
    world.run_turn(&mut client, "run it", "noted").await;

    let reqs = world.requests();
    let texts: Vec<String> = reqs.iter().map(|r| serde_json::to_string(r).unwrap()).collect();
    // The model got its own text back with the secret redacted.
    let last = texts.last().unwrap();
    assert!(last.contains("were not valid JSON") && last.contains("[REDACTED"), "{last}");
    // The event ring (what every client is replayed), the snapshot, the status, the report.
    let replay = client.client_attach(None).await.unwrap();
    let events = serde_json::to_string(&replay.events).unwrap();
    assert!(events.contains("\"bash\""), "the call was announced: {events}");
    let snapshot = serde_json::to_string(&client.stream_snapshot().await.unwrap()).unwrap();
    let status = serde_json::to_string(&client.status().await.unwrap()).unwrap();
    let report = serde_json::to_string(&client.agatho_report(Default::default()).await.unwrap()).unwrap();
    // The report counts it (numbers only).
    assert!(report.contains("\"malformed_tool_calls\":1"), "{report}");
    let mut extra = texts.clone();
    extra.extend([events, snapshot, status, report]);
    drop(client);
    world.stop().await;
    let b64 = agd_proto::effect::base64_encode(E2E_SECRET.as_bytes());
    let hits = leaks(&world, &extra, &[E2E_SECRET.to_string(), b64]);
    assert!(hits.is_empty(), "the secret leaked: {hits:?}");
    // The oops part never reached a client either: only the capped, redacted preview did.
    let audit = std::fs::read_to_string(world_dirs(&world).audit_path()).unwrap_or_default();
    assert!(!audit.contains(E2E_SECRET));
}

// ---- delta output for a repeated command ----------------------------------------------------

/// A command that prints 60 lines, fails on line 30 the third time it runs, and ends with a
/// timing line that changes on every run.
const REPEATING_COMMAND: &str = "n=$(ls run_* 2>/dev/null | wc -l); touch run_$n; \
for i in $(seq 1 60); do if [ \"$i\" = 30 ] && [ \"$n\" = 2 ]; then echo \"test case_$i ... FAILED\"; else echo \"test case_$i ... ok\"; fi; done; \
echo \"finished in 0.${n}1s\"";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_mode_a_repeated_command_is_answered_as_a_delta_and_the_report_counts_it() {
    let mut world = start_local(Duration::from_secs(20), |_, _| {}).await;
    if !Host::probe(&world.daemon_ws).info().sandbox.bwrap_available {
        return;
    }
    for id in ["r1", "r2", "r3"] {
        world.transport.push_sse_chunks(sse_tool(id, "bash", json!({"command": REPEATING_COMMAND})));
    }
    world.transport.push_sse_chunks(sse_text("all ran"));
    let mut client = world.ipc().await;
    world.run_turn(&mut client, "run the tests three times", "all ran").await;

    let reqs = world.requests();
    assert_eq!(reqs.len(), 4);
    for r in &reqs {
        assert_wire_valid(r);
    }
    let tool_results = |req: &serde_json::Value| -> Vec<String> {
        req["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["content"].as_array())
            .flatten()
            .filter(|b| b["type"] == "tool_result")
            .map(|b| b["content"].to_string())
            .collect()
    };
    let results = tool_results(&reqs[3]);
    assert_eq!(results.len(), 3, "{results:?}");
    // First run in full; the second differs only in its timing line; the third has one line.
    assert!(results[0].contains("test case_1 ... ok") && results[0].contains("test case_60 ... ok"), "{}", results[0]);
    assert!(results[1].contains("same output as the previous run of this command (exit 0, 61 lines)"), "{}", results[1]);
    assert!(!results[1].contains("test case_1 "), "{}", results[1]);
    assert!(
        results[2].contains("2 lines changed of 61 since the previous run")
            && results[2].contains("+test case_30 ... FAILED")
            && results[2].contains("-test case_30 ... ok")
            && results[2].contains("full\\\": true"),
        "{}",
        results[2]
    );
    assert!(results[2].len() < results[0].len() / 3, "{} vs {}", results[2].len(), results[0].len());

    // The report counts the answers, numbers only.
    let report = client.agatho_report(Default::default()).await.unwrap();
    assert_eq!(report.context.delta_answers, 2);
    assert!(report.context.tool_output_kept_chars < report.context.tool_output_raw_chars);
    drop(client);
    world.stop().await;
}
