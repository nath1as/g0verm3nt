//! Executor tests: every route to the host goes through the guard, operations run
//! concurrently, `Cancel` and a dropped link kill running commands.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use agd_proto::effect::{
    EffectRequest, FileContent, SandboxOpts, SandboxProfile, WriteExpectation,
};
use agd_proto::{CresBody, SreqBody};

use super::*;
use crate::guard::AlwaysRule;

/// A backend that counts executions and answers `Cancelled`-like noise.
#[derive(Default)]
struct CountingBackend {
    calls: AtomicUsize,
}

impl Backend for CountingBackend {
    fn execute<'a>(&'a self, _op_id: u64, req: EffectRequest) -> BoxFuture<'a, EffectResponse> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            match req {
                EffectRequest::Search { .. } => EffectResponse::Search {
                    matches: vec![
                        agd_proto::effect::SearchHit {
                            path: "src/a.rs".into(),
                            line_number: 1,
                            line: "x".into(),
                        },
                        agd_proto::effect::SearchHit {
                            path: ".env".into(),
                            line_number: 1,
                            line: "SECRET=1".into(),
                        },
                    ],
                    truncated: false,
                    used_ripgrep: false,
                },
                _ => EffectResponse::Cancelled,
            }
        })
    }

    fn execute_confined<'a>(
        &'a self,
        op_id: u64,
        req: EffectRequest,
        _confinement: LocalConfinement,
    ) -> BoxFuture<'a, EffectResponse> {
        self.execute(op_id, req)
    }
}

/// Answers every question with a fixed answer and counts them.
struct FixedPrompter {
    answer: PromptAnswer,
    asked: AtomicUsize,
}

impl FixedPrompter {
    fn new(answer: PromptAnswer) -> Arc<Self> {
        Arc::new(Self {
            answer,
            asked: AtomicUsize::new(0),
        })
    }
}

impl Prompter for FixedPrompter {
    fn ask<'a>(&'a self, _op_id: u64, _q: Question) -> BoxFuture<'a, PromptAnswer> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { self.answer })
    }
}

struct Fx {
    _tmp: tempfile::TempDir,
    ws: PathBuf,
    cfg_dir: PathBuf,
}

fn fx() -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(tmp.path()).unwrap();
    let ws = base.join("ws");
    let cfg_dir = base.join("cfg/golem");
    std::fs::create_dir_all(&ws).unwrap();
    Fx {
        _tmp: tmp,
        ws,
        cfg_dir,
    }
}

fn info(fx: &Fx, bwrap: bool) -> HostInfo {
    HostInfo {
        host_id: "h".into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        home: fx
            .ws
            .parent()
            .unwrap()
            .join("home")
            .to_string_lossy()
            .into_owned(),
        workspace_root: fx.ws.to_string_lossy().into_owned(),
        temp_dir: "/tmp".into(),
        sandbox: agd_proto::effect::SandboxCapabilities {
            bwrap_path: None,
            bwrap_available: bwrap,
            bwrap_error: None,
            landlock_lsm_enabled: false,
            landlock_abi: None,
        },
        has_git: true,
        has_rg: false,
    }
}

fn counting_executor(
    fx: &Fx,
    prompter: Arc<dyn Prompter>,
) -> (Arc<Executor>, Arc<CountingBackend>) {
    let backend = Arc::new(CountingBackend::default());
    let exec = Executor::new(
        backend.clone(),
        info(fx, true),
        GuardConfig::default(),
        None,
        fx.cfg_dir.clone(),
        prompter,
        Arc::new(FsResolver),
    );
    (Arc::new(exec), backend)
}

fn write_req(path: &str, approval: Option<&str>) -> EffectRequest {
    EffectRequest::FsWrite {
        path: path.into(),
        content: FileContent::Utf8("x".into()),
        create_dirs: true,
        expect: WriteExpectation::Any,
        approval: approval.map(str::to_string),
    }
}

fn exec_req(cwd: &str, command: &str, profile: SandboxProfile, opts: SandboxOpts) -> EffectRequest {
    EffectRequest::Exec {
        argv: vec!["/bin/sh".into(), "-c".into(), command.into()],
        cwd: cwd.into(),
        stdin: None,
        env: vec![],
        timeout_ms: 30_000,
        max_output_bytes: 100_000,
        sandbox: profile,
        sandbox_opts: opts,
        approval: None,
    }
}

fn error_code(resp: &EffectResponse) -> Option<EffectErrorCode> {
    match resp {
        EffectResponse::Error { code, .. } => Some(code.clone()),
        _ => None,
    }
}

#[tokio::test]
async fn an_op_with_a_deny_decision_never_reaches_the_host() {
    let fx = fx();
    let (exec, backend) = counting_executor(&fx, FixedPrompter::new(PromptAnswer::Allow));
    let ws = |rel: &str| fx.ws.join(rel).to_string_lossy().into_owned();
    let denied = [
        EffectRequest::FsRead {
            path: ws(".env"),
            max_bytes: 10,
            if_hash_differs: None,
        },
        write_req(&ws(".env.local"), None),
        write_req(&fx.cfg_dir.join("guard.toml").to_string_lossy(), None),
        EffectRequest::FsStat {
            path: "relative/path".into(),
        },
        EffectRequest::FsRealpath {
            path: format!("{}/nope/../../x", fx.ws.display()),
        },
        exec_req(
            &ws(".env"),
            "true",
            SandboxProfile::HostFull,
            SandboxOpts::default(),
        ),
    ];
    for (i, req) in denied.into_iter().enumerate() {
        let resp = exec.handle(i as u64 + 1, req.clone()).await;
        assert_eq!(
            error_code(&resp),
            Some(EffectErrorCode::DeniedByGuard),
            "{req:?} -> {resp:?}"
        );
    }
    assert_eq!(
        backend.calls.load(Ordering::SeqCst),
        0,
        "a denied op reached the host"
    );

    // An allowed op does reach it (the counter works).
    let resp = exec.handle(99, write_req(&ws("ok.txt"), None)).await;
    assert_eq!(resp, EffectResponse::Cancelled);
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn ask_outcomes_decide_the_route_to_the_host() {
    let fx = fx();
    let outside = fx
        .ws
        .parent()
        .unwrap()
        .join("outside.txt")
        .to_string_lossy()
        .into_owned();

    // The user says no: DeniedByUser, host untouched.
    let (exec, backend) = counting_executor(&fx, FixedPrompter::new(PromptAnswer::Deny));
    let resp = exec.handle(1, write_req(&outside, None)).await;
    assert_eq!(error_code(&resp), Some(EffectErrorCode::DeniedByUser));
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);

    // No terminal: Ask becomes Deny (DeniedByGuard).
    let (exec, backend) = counting_executor(&fx, Arc::new(NoTerminal));
    let resp = exec.handle(1, write_req(&outside, None)).await;
    assert_eq!(error_code(&resp), Some(EffectErrorCode::DeniedByGuard));
    assert!(format!("{resp:?}").contains("no terminal"));
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);

    // The user says yes: it runs.
    let p = FixedPrompter::new(PromptAnswer::Allow);
    let (exec, backend) = counting_executor(&fx, p.clone());
    let resp = exec.handle(1, write_req(&outside, None)).await;
    assert_eq!(resp, EffectResponse::Cancelled);
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    assert_eq!(p.asked.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn approved_op_runs_without_a_second_prompt_and_only_once() {
    let fx = fx();
    let git = fx.ws.join(".git/config").to_string_lossy().into_owned();
    let p = FixedPrompter::new(PromptAnswer::Deny);
    let (exec, backend) = counting_executor(&fx, p.clone());

    // An id golem never sent: asked (and the user denies).
    let resp = exec.handle(1, write_req(&git, Some("apr-9"))).await;
    assert_eq!(error_code(&resp), Some(EffectErrorCode::DeniedByUser));
    assert_eq!(p.asked.load(Ordering::SeqCst), 1);

    exec.remember_approval("apr-1", ActionCategory::WorktreeEdit, &git);
    let resp = exec.handle(2, write_req(&git, Some("apr-1"))).await;
    assert_eq!(resp, EffectResponse::Cancelled, "approved op must run");
    assert_eq!(p.asked.load(Ordering::SeqCst), 1, "no second prompt");
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);

    // Single use: replaying the id asks again.
    let resp = exec.handle(3, write_req(&git, Some("apr-1"))).await;
    assert_eq!(error_code(&resp), Some(EffectErrorCode::DeniedByUser));
    assert_eq!(p.asked.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn search_results_never_carry_credential_files() {
    let fx = fx();
    let (exec, _backend) = counting_executor(&fx, Arc::new(NoTerminal));
    let resp = exec
        .handle(
            1,
            EffectRequest::Search {
                dir: fx.ws.to_string_lossy().into_owned(),
                pattern: "x".into(),
                max_matches: 10,
            },
        )
        .await;
    let EffectResponse::Search { matches, .. } = resp else {
        panic!("{resp:?}")
    };
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].path, "src/a.rs");
}

#[tokio::test]
async fn always_answer_saves_a_rule_that_skips_the_next_prompt() {
    let fx = fx();
    let cfg_path = fx.cfg_dir.join("guard.toml");
    let p = FixedPrompter::new(PromptAnswer::AllowAlways);
    let backend = Arc::new(CountingBackend::default());
    let exec = Executor::new(
        backend.clone(),
        info(&fx, true),
        GuardConfig::default(),
        Some(cfg_path.clone()),
        fx.cfg_dir.clone(),
        p.clone(),
        Arc::new(FsResolver),
    );
    let ws = fx.ws.to_string_lossy().into_owned();
    let req = exec_req(
        &ws,
        "make deploy",
        SandboxProfile::HostFull,
        SandboxOpts::default(),
    );
    exec.handle(1, req.clone()).await;
    exec.handle(2, req).await;
    assert_eq!(p.asked.load(Ordering::SeqCst), 1);
    assert_eq!(backend.calls.load(Ordering::SeqCst), 2);
    let saved = GuardConfig::load(&cfg_path).unwrap();
    assert_eq!(saved.always.len(), 1);
    assert_eq!(saved.always[0].command.as_deref(), Some("make deploy"));
}

fn sreq_body(op: EffectRequest) -> serde_json::Value {
    SreqBody::Effect { op }.to_value()
}

async fn next_result(link: &mut EffectLink) -> (u64, EffectResponse) {
    loop {
        match tokio::time::timeout(Duration::from_secs(20), link.next_event())
            .await
            .expect("no result")
        {
            Some(EffectEvent::Result(id, body)) => {
                let CresBody::Effect { result } = serde_json::from_value(body).unwrap();
                return (id, result);
            }
            Some(EffectEvent::Prompt(_)) => panic!("unexpected prompt"),
            None => panic!("link closed"),
        }
    }
}

fn real_link(fx: &Fx, config: GuardConfig) -> EffectLink {
    let (_ptx, prx) = mpsc::unbounded_channel();
    // Keep the sender alive for the duration of the test link.
    std::mem::forget(_ptx);
    let exec = Executor::new(
        Arc::new(Host::probe(&fx.ws)),
        Host::probe(&fx.ws).info().clone(),
        config,
        None,
        fx.cfg_dir.clone(),
        Arc::new(NoTerminal),
        Arc::new(FsResolver),
    );
    EffectLink::with_executor(Arc::new(exec), prx)
}

fn trust() -> GuardConfig {
    GuardConfig {
        exec: crate::guard::ExecMode::Trust,
        ..GuardConfig::default()
    }
}

fn pid_alive(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
        s.rsplit(") ")
            .next()
            .and_then(|r| r.chars().next())
            .is_some_and(|state| state != 'Z')
    })
}

async fn wait_for_pid_file(path: &Path) -> i32 {
    for _ in 0..200 {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse()
        {
            return pid;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("command never started");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ops_run_concurrently_and_on_sreq_never_blocks() {
    let fx = fx();
    let mut link = real_link(&fx, trust());
    let ws = fx.ws.to_string_lossy().into_owned();
    let slow = exec_req(
        &ws,
        "sleep 1",
        SandboxProfile::HostFull,
        SandboxOpts::default(),
    );
    let started = Instant::now();
    link.on_sreq(1, sreq_body(slow.clone()));
    link.on_sreq(2, sreq_body(slow));
    // A quick op submitted behind two slow ones answers first.
    link.on_sreq(3, sreq_body(EffectRequest::FsStat { path: ws.clone() }));
    assert!(
        started.elapsed() < Duration::from_millis(300),
        "on_sreq blocked"
    );
    let (first, _) = next_result(&mut link).await;
    assert_eq!(first, 3, "the stat must not wait behind the commands");
    let (_, _) = next_result(&mut link).await;
    let (_, _) = next_result(&mut link).await;
    assert!(
        started.elapsed() < Duration::from_millis(1900),
        "two 1s commands should overlap, took {:?}",
        started.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_reaches_a_running_command_and_kills_it() {
    let fx = fx();
    let mut link = real_link(&fx, trust());
    let ws = fx.ws.to_string_lossy().into_owned();
    let pid_file = fx.ws.join("pid");
    let cmd = format!("echo $$ > '{}'; sleep 60", pid_file.display());
    link.on_sreq(
        1,
        sreq_body(exec_req(
            &ws,
            &cmd,
            SandboxProfile::HostFull,
            SandboxOpts::default(),
        )),
    );
    let pid = wait_for_pid_file(&pid_file).await;
    assert!(pid_alive(pid));
    link.on_sreq(2, sreq_body(EffectRequest::Cancel { op_id: 1 }));
    let mut seen = Vec::new();
    for _ in 0..2 {
        seen.push(next_result(&mut link).await);
    }
    assert!(seen.contains(&(2, EffectResponse::Cancelled)));
    assert!(
        seen.iter().any(|(id, r)| *id == 1
            && matches!(
                r,
                EffectResponse::Exec {
                    cancelled: true,
                    ..
                }
            )),
        "{seen:?}"
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!pid_alive(pid), "cancelled command still running");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_the_link_kills_running_commands() {
    let fx = fx();
    let mut link = real_link(&fx, trust());
    let ws = fx.ws.to_string_lossy().into_owned();
    let pid_file = fx.ws.join("pid");
    let cmd = format!("echo $$ > '{}'; sleep 60", pid_file.display());
    link.on_sreq(
        1,
        sreq_body(exec_req(
            &ws,
            &cmd,
            SandboxProfile::HostFull,
            SandboxOpts::default(),
        )),
    );
    let pid = wait_for_pid_file(&pid_file).await;
    drop(link);
    for _ in 0..40 {
        if !pid_alive(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("command {pid} survived the link");
}

#[tokio::test]
async fn unknown_server_requests_are_answered_unsupported() {
    let fx = fx();
    let mut link = real_link(&fx, GuardConfig::default());
    link.on_sreq(5, serde_json::json!({"kind": "teleport"}));
    let Some(EffectEvent::Result(id, body)) = link.next_event().await else {
        panic!()
    };
    assert_eq!(id, 5);
    assert_eq!(body["error"]["code"], "unsupported");
}

#[tokio::test]
async fn real_host_round_trip_through_the_guard() {
    let fx = fx();
    let mut link = real_link(&fx, GuardConfig::default());
    let path = fx.ws.join("sub/new.txt").to_string_lossy().into_owned();
    link.on_sreq(1, sreq_body(write_req(&path, None)));
    let (_, resp) = next_result(&mut link).await;
    assert!(matches!(resp, EffectResponse::Written { .. }), "{resp:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "x");
}

// ============================================================================
// Home hiding for unprompted commands (E2b)
// ============================================================================

/// Records whether each op arrived confined, and answers every `Exec` with `exit`.
struct RecordingBackend {
    log: Mutex<Vec<Option<LocalConfinement>>>,
    exit: i32,
}

impl Backend for RecordingBackend {
    fn execute<'a>(&'a self, _op_id: u64, req: EffectRequest) -> BoxFuture<'a, EffectResponse> {
        lock(&self.log).push(None);
        Box::pin(async move { exec_answer(&req, self.exit) })
    }

    fn execute_confined<'a>(
        &'a self,
        _op_id: u64,
        req: EffectRequest,
        confinement: LocalConfinement,
    ) -> BoxFuture<'a, EffectResponse> {
        lock(&self.log).push(Some(confinement));
        Box::pin(async move { exec_answer(&req, self.exit) })
    }
}

fn exec_answer(req: &EffectRequest, exit: i32) -> EffectResponse {
    match req {
        EffectRequest::Exec { .. } => EffectResponse::Exec {
            exit_code: Some(exit),
            stdout: FileContent::Utf8(String::new()),
            stderr: FileContent::Utf8("boom".into()),
            truncated: false,
            timed_out: false,
            cancelled: false,
            pgid: None,
        },
        _ => EffectResponse::Cancelled,
    }
}

fn recording_executor(
    fx: &Fx,
    config: GuardConfig,
    prompter: Arc<dyn Prompter>,
    exit: i32,
) -> (Arc<Executor>, Arc<RecordingBackend>) {
    let backend = Arc::new(RecordingBackend {
        log: Mutex::new(Vec::new()),
        exit,
    });
    let exec = Executor::new(
        backend.clone(),
        info(fx, true),
        config,
        None,
        fx.cfg_dir.clone(),
        prompter,
        Arc::new(FsResolver),
    );
    (Arc::new(exec), backend)
}

fn sandboxed_exec(fx: &Fx, command: &str) -> EffectRequest {
    exec_req(
        &fx.ws.to_string_lossy(),
        command,
        SandboxProfile::WorktreeRwNetDisabled,
        SandboxOpts {
            worktree_dir: Some(fx.ws.to_string_lossy().into_owned()),
            ..SandboxOpts::default()
        },
    )
}

fn stderr_of(resp: &EffectResponse) -> String {
    match resp {
        EffectResponse::Exec { stderr, .. } => {
            String::from_utf8_lossy(&stderr.to_bytes().unwrap()).into_owned()
        }
        other => panic!("not an exec response: {other:?}"),
    }
}

#[tokio::test]
async fn unprompted_commands_always_carry_the_home_hiding_confinement() {
    let fx = fx();
    let home = PathBuf::from(&info(&fx, true).home);
    let extra_root = fx.ws.parent().unwrap().join("other-root");
    std::fs::create_dir_all(&extra_root).unwrap();
    let config = GuardConfig {
        roots: vec![
            extra_root.to_string_lossy().into_owned(),
            fx.ws.to_string_lossy().into_owned(),
        ],
        sandbox_read: Some(vec!["~/mytools".into(), "/opt/x".into(), "relative".into()]),
        ..GuardConfig::default()
    };
    let (exec, backend) =
        recording_executor(&fx, config, FixedPrompter::new(PromptAnswer::Deny), 0);
    let resp = exec.handle(1, sandboxed_exec(&fx, "true")).await;
    assert_eq!(
        stderr_of(&resp),
        "boom",
        "no note when the command succeeded"
    );
    let log = lock(&backend.log);
    let conf = log[0]
        .as_ref()
        .expect("allow-without-prompt must be confined");
    assert_eq!(conf.home.as_deref(), Some(home.as_path()));
    // `~/` expanded, relative dropped, an extra root that is the worktree is not read-only,
    // any other extra root is.
    assert_eq!(
        conf.read_only,
        vec![home.join("mytools"), PathBuf::from("/opt/x"), extra_root]
    );
}

#[tokio::test]
async fn default_sandbox_read_list_applies_when_the_key_is_absent() {
    let fx = fx();
    let home = PathBuf::from(&info(&fx, true).home);
    let (exec, backend) = recording_executor(
        &fx,
        GuardConfig::default(),
        FixedPrompter::new(PromptAnswer::Deny),
        0,
    );
    exec.handle(1, sandboxed_exec(&fx, "true")).await;
    let log = lock(&backend.log);
    let conf = log[0].as_ref().unwrap();
    assert_eq!(
        conf.read_only.len(),
        crate::guard::DEFAULT_SANDBOX_READ.len()
    );
    assert!(conf.read_only.contains(&home.join(".cargo")));
    assert!(conf.read_only.contains(&home.join(".cache/uv")));

    // An explicit empty list means nothing extra.
    let (exec, backend) = recording_executor(
        &fx,
        GuardConfig {
            sandbox_read: Some(vec![]),
            ..GuardConfig::default()
        },
        FixedPrompter::new(PromptAnswer::Deny),
        0,
    );
    exec.handle(1, sandboxed_exec(&fx, "true")).await;
    assert!(lock(&backend.log)[0].as_ref().unwrap().read_only.is_empty());
}

#[tokio::test]
async fn a_failed_confined_command_gets_one_explanatory_stderr_line() {
    let fx = fx();
    let (exec, _) = recording_executor(
        &fx,
        GuardConfig::default(),
        FixedPrompter::new(PromptAnswer::Deny),
        3,
    );
    let resp = exec.handle(1, sandboxed_exec(&fx, "false")).await;
    let err = stderr_of(&resp);
    assert!(err.starts_with("boom\n[golem] this command ran with your home directory hidden"));
    assert!(err.contains("sandbox_read in guard.toml"));
    assert_eq!(err.lines().count(), 2);
    assert!(err.len() < 300);
}

#[tokio::test]
async fn commands_the_user_accepted_run_as_requested_and_unconfined() {
    let fx = fx();
    let host_full = |fx: &Fx, cmd: &str, approval: Option<&str>| {
        let mut req = exec_req(
            &fx.ws.to_string_lossy(),
            cmd,
            SandboxProfile::HostFull,
            SandboxOpts::default(),
        );
        if let EffectRequest::Exec { approval: a, .. } = &mut req {
            *a = approval.map(str::to_string);
        }
        req
    };

    // Approval match.
    let (exec, backend) = recording_executor(
        &fx,
        GuardConfig::default(),
        FixedPrompter::new(PromptAnswer::Deny),
        1,
    );
    exec.remember_approval("apr-1", ActionCategory::HostShell, "make deploy");
    let resp = exec
        .handle(1, host_full(&fx, "make deploy", Some("apr-1")))
        .await;
    assert_eq!(stderr_of(&resp), "boom", "no note for unconfined commands");
    assert_eq!(*lock(&backend.log), vec![None]);

    // Answered Ask.
    let (exec, backend) = recording_executor(
        &fx,
        GuardConfig::default(),
        FixedPrompter::new(PromptAnswer::Allow),
        1,
    );
    exec.handle(1, host_full(&fx, "make deploy", None)).await;
    assert_eq!(*lock(&backend.log), vec![None]);

    // Always rule.
    let argv = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        "make deploy".to_string(),
    ];
    let (exec, backend) = recording_executor(
        &fx,
        GuardConfig {
            always: vec![AlwaysRule::for_argv(&fx.ws.to_string_lossy(), &argv)],
            ..GuardConfig::default()
        },
        FixedPrompter::new(PromptAnswer::Deny),
        1,
    );
    exec.handle(1, host_full(&fx, "make deploy", None)).await;
    // Trust mode.
    let (exec2, backend2) =
        recording_executor(&fx, trust(), FixedPrompter::new(PromptAnswer::Deny), 1);
    exec2.handle(1, sandboxed_exec(&fx, "make deploy")).await;
    assert_eq!(*lock(&backend.log), vec![None]);
    assert_eq!(*lock(&backend2.log), vec![None]);
}

// ---- real bwrap ------------------------------------------------------------

struct Jail {
    fx: Fx,
    home: PathBuf,
    exec: Arc<Executor>,
}

/// An executor over a real host whose HostInfo points at a temp HOME (never the real one).
/// `None` when bwrap cannot run here.
fn jail(sandbox_read: Vec<String>) -> Option<Jail> {
    let fx = fx();
    let host = Host::probe(&fx.ws);
    if !host.info().sandbox.bwrap_available {
        eprintln!("skipping: bwrap is not available here");
        return None;
    }
    let mut hi = host.info().clone();
    let home = fx.ws.parent().unwrap().join("home");
    std::fs::create_dir_all(&home).unwrap();
    hi.home = home.to_string_lossy().into_owned();
    let exec = Executor::new(
        Arc::new(host),
        hi,
        GuardConfig {
            sandbox_read: Some(sandbox_read),
            ..GuardConfig::default()
        },
        None,
        fx.cfg_dir.clone(),
        Arc::new(NoTerminal),
        Arc::new(FsResolver),
    );
    Some(Jail {
        fx,
        home,
        exec: Arc::new(exec),
    })
}

async fn run_in(j: &Jail, req: EffectRequest) -> (Option<i32>, String, String) {
    match j.exec.handle(1, req).await {
        EffectResponse::Exec {
            exit_code,
            stdout,
            stderr,
            ..
        } => (
            exit_code,
            String::from_utf8_lossy(&stdout.to_bytes().unwrap()).into_owned(),
            String::from_utf8_lossy(&stderr.to_bytes().unwrap()).into_owned(),
        ),
        other => panic!("unexpected response {other:?}"),
    }
}

#[tokio::test]
async fn unprompted_command_cannot_read_home_but_works_in_the_workspace() {
    let tools = "tools";
    let Some(j) = jail(vec![format!("~/{tools}")]) else {
        return;
    };
    let h = &j.home;
    std::fs::write(h.join("secret.txt"), "TOP-SECRET-HOME").unwrap();
    std::fs::create_dir_all(h.join(tools)).unwrap();
    std::fs::write(h.join(tools).join("tool.txt"), "TOOL-DATA").unwrap();
    std::fs::create_dir_all(h.join(".ssh")).unwrap();
    std::fs::write(h.join(".ssh/id"), "SSH-KEY").unwrap();
    std::fs::write(j.fx.ws.join("in.txt"), "WS-DATA").unwrap();
    let hs = h.to_string_lossy();

    // The secret in home is invisible, and says so on stderr.
    let cmd = format!("ls {hs}; cat {hs}/secret.txt; cat {hs}/.ssh/id");
    let (code, out, err) = run_in(&j, sandboxed_exec(&j.fx, &cmd)).await;
    assert!(
        !out.contains("TOP-SECRET-HOME") && !err.contains("TOP-SECRET-HOME"),
        "{out}{err}"
    );
    assert!(!out.contains("SSH-KEY") && !err.contains("SSH-KEY"));
    assert!(!out.contains("secret.txt"), "home must look empty: {out}");
    assert_ne!(code, Some(0));
    assert!(err.contains("home directory hidden"), "{err}");

    // The workspace is readable and writable; writes land on the real disk.
    let cmd = "cat in.txt && echo NEW > out.txt";
    let (code, out, err) = run_in(&j, sandboxed_exec(&j.fx, cmd)).await;
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(out, "WS-DATA");
    assert!(!err.contains("[golem]"), "no note on success: {err}");
    assert_eq!(
        std::fs::read_to_string(j.fx.ws.join("out.txt")).unwrap(),
        "NEW\n"
    );

    // A sandbox_read path is readable but not writable.
    let cmd = format!("cat {hs}/{tools}/tool.txt; echo x > {hs}/{tools}/new.txt");
    let (code, out, _) = run_in(&j, sandboxed_exec(&j.fx, &cmd)).await;
    assert!(out.contains("TOOL-DATA"), "{out}");
    assert_ne!(code, Some(0), "write to a read-only path must fail");
    assert!(!h.join(tools).join("new.txt").exists());

    // Other users' homes are gone: /home is empty inside (the temp HOME is not under /home).
    let (_, out, _) = run_in(&j, sandboxed_exec(&j.fx, "ls -A /home | wc -l")).await;
    assert_eq!(out.trim(), "0", "/home must be an empty tmpfs");

    // Still no network.
    // (/proc/net/dev reflects the sandbox's own network namespace.)
    let cmd = "tail -n +3 /proc/net/dev | grep -v '^ *lo:' | wc -l";
    let (_, out, _) = run_in(&j, sandboxed_exec(&j.fx, cmd)).await;
    assert_eq!(out.trim(), "0", "network interfaces visible: {out}");
}

#[tokio::test]
async fn a_credential_path_in_sandbox_read_is_never_bound() {
    let Some(j) = jail(vec![
        "~/.ssh".into(),
        "~/.aws/credentials".into(),
        "~/.config".into(),
    ]) else {
        return;
    };
    let h = &j.home;
    std::fs::create_dir_all(h.join(".ssh")).unwrap();
    std::fs::write(h.join(".ssh/id"), "SSH-KEY").unwrap();
    std::fs::create_dir_all(h.join(".aws")).unwrap();
    std::fs::write(h.join(".aws/credentials"), "AWS-KEY").unwrap();
    // A listed ancestor of a credential directory is bound, but the credential below it is not.
    std::fs::create_dir_all(h.join(".config/gcloud")).unwrap();
    std::fs::write(h.join(".config/gcloud/tok"), "GCLOUD-TOKEN").unwrap();
    std::fs::write(h.join(".config/ok.txt"), "CONFIG-OK").unwrap();
    // A symlink that leads into a credential path is resolved first and skipped as well.
    std::os::unix::fs::symlink(h.join(".ssh"), h.join("sneaky")).unwrap();
    let hs = h.to_string_lossy();
    let cmd = format!(
        "cat {hs}/.ssh/id {hs}/.aws/credentials {hs}/.config/gcloud/tok {hs}/sneaky/id; cat {hs}/.config/ok.txt"
    );
    let (_, out, err) = run_in(&j, sandboxed_exec(&j.fx, &cmd)).await;
    for secret in ["SSH-KEY", "AWS-KEY", "GCLOUD-TOKEN"] {
        assert!(
            !out.contains(secret) && !err.contains(secret),
            "{secret} leaked: {out}{err}"
        );
    }
    assert!(
        out.contains("CONFIG-OK"),
        "the non-credential part is readable: {out}"
    );

    let mut spec_list = vec!["~/sneaky".to_string()];
    spec_list.push("~/missing".into());
    let j2 = jail(spec_list).unwrap();
    std::fs::create_dir_all(j2.home.join(".ssh")).unwrap();
    std::fs::write(j2.home.join(".ssh/id"), "SSH-KEY").unwrap();
    std::os::unix::fs::symlink(j2.home.join(".ssh"), j2.home.join("sneaky")).unwrap();
    let cmd = format!("cat {0}/sneaky/id {0}/.ssh/id", j2.home.display());
    let (_, out, err) = run_in(&j2, sandboxed_exec(&j2.fx, &cmd)).await;
    assert!(
        !out.contains("SSH-KEY") && !err.contains("SSH-KEY"),
        "{out}{err}"
    );
}

#[tokio::test]
async fn an_approved_command_is_not_confined() {
    let Some(j) = jail(vec![]) else { return };
    std::fs::write(j.home.join("secret.txt"), "TOP-SECRET-HOME").unwrap();
    let cmd = format!("cat {}/secret.txt", j.home.display());
    j.exec
        .remember_approval("apr-1", ActionCategory::HostShell, &cmd);
    let mut req = exec_req(
        &j.fx.ws.to_string_lossy(),
        &cmd,
        SandboxProfile::HostFull,
        SandboxOpts::default(),
    );
    if let EffectRequest::Exec { approval, .. } = &mut req {
        *approval = Some("apr-1".into());
    }
    let (code, out, err) = run_in(&j, req).await;
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(out, "TOP-SECRET-HOME");
}
