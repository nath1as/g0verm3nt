//! Executor tests: every route to the hands goes through the engine's decision, operations run
//! concurrently, `Cancel` and a dropped link kill running commands, and the answers of the user
//! become the rules they state.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use agd_effector::{ConfineOptions, Host, LocalConfinement};
use agd_permissions::audit::AuditLog;
use agd_permissions::journal::Journal;
use agd_permissions::{Action, Config, Dirs, FolderConfig, Mode, Rule, RuleDecision, SandboxKind};
use agd_proto::effect::{
    EffectRequest, FileContent, SandboxOpts, SandboxProfile, WriteExpectation,
};
use agd_proto::{CresBody, SreqBody};

use super::*;

/// Hands that count executions and answer without touching anything.
#[derive(Default)]
struct CountingBackend {
    calls: AtomicUsize,
    planned: Mutex<Vec<(LocalConfinement, ConfineOptions)>>,
}

impl CountingBackend {
    fn answer(req: &EffectRequest) -> EffectResponse {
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
    }
}

impl Backend for CountingBackend {
    fn execute<'a>(&'a self, _op_id: u64, req: EffectRequest) -> BoxFuture<'a, EffectResponse> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { Self::answer(&req) })
    }

    fn execute_planned<'a>(
        &'a self,
        _op_id: u64,
        req: EffectRequest,
        confinement: LocalConfinement,
        options: ConfineOptions,
    ) -> BoxFuture<'a, EffectResponse> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        lock(&self.planned).push((confinement, options));
        Box::pin(async move { Self::answer(&req) })
    }
}

/// Answers every question with a fixed answer and counts them.
struct FixedPrompter {
    answer: PromptAnswer,
    asked: AtomicUsize,
    questions: Mutex<Vec<Question>>,
}

impl FixedPrompter {
    fn new(answer: PromptAnswer) -> Arc<Self> {
        Arc::new(Self {
            answer,
            asked: AtomicUsize::new(0),
            questions: Mutex::new(Vec::new()),
        })
    }

    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }
}

impl Prompter for FixedPrompter {
    fn ask<'a>(&'a self, _op_id: u64, q: Question) -> BoxFuture<'a, PromptAnswer> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        lock(&self.questions).push(q);
        Box::pin(async move { self.answer })
    }
}

struct Fx {
    _tmp: tempfile::TempDir,
    base: PathBuf,
    ws: PathBuf,
    home: PathBuf,
    dirs: Dirs,
}

fn fx() -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(tmp.path()).unwrap();
    let ws = base.join("ws");
    let home = base.join("home");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    // Golem's own directories are outside the temporary home (a listed `~/.config` must stay
    // bindable: it is only refused when it would contain them).
    let dirs = Dirs::new(
        base.join("cfg/golem"),
        base.join("state/golem"),
        base.join("data/golem"),
    );
    Fx {
        _tmp: tmp,
        base,
        ws,
        home,
        dirs,
    }
}

impl Fx {
    fn ws_str(&self, rel: &str) -> String {
        self.ws.join(rel).to_string_lossy().into_owned()
    }

    fn info(&self, bwrap: bool) -> HostInfo {
        HostInfo {
            host_id: "h".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            home: self.home.to_string_lossy().into_owned(),
            workspace_root: self.ws.to_string_lossy().into_owned(),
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

    /// The engine golem runs: persisted audit log and journal, `host_full` read as a default.
    fn engine(&self, info: HostInfo, config: Config) -> Arc<Mutex<Engine>> {
        let e = Engine::in_memory(self.dirs.clone(), info, config)
            .with_audit(AuditLog::new(self.dirs.audit_path()))
            .with_journal(Journal::new(self.dirs.journal_dir()))
            .with_hostfull_as_default(true);
        Arc::new(Mutex::new(e))
    }

    fn audit(&self) -> String {
        std::fs::read_to_string(self.dirs.audit_path()).unwrap_or_default()
    }
}

fn mode_config(mode: Mode) -> Config {
    Config {
        mode,
        ..Config::default()
    }
}

fn counting_executor(
    fx: &Fx,
    config: Config,
    prompter: Arc<dyn Prompter>,
) -> (Arc<Executor>, Arc<CountingBackend>) {
    let backend = Arc::new(CountingBackend::default());
    let info = fx.info(true);
    let exec = Executor::new(
        backend.clone(),
        info.clone(),
        fx.engine(info, config),
        prompter,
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
        secrets: Vec::new(),
    }
}

/// What the daemon's `bash` tool sends today: the `host_full` profile.
fn bash_req(fx: &Fx, command: &str) -> EffectRequest {
    exec_req(
        &fx.ws.to_string_lossy(),
        command,
        SandboxProfile::HostFull,
        SandboxOpts::default(),
    )
}

/// A command with the confined profile.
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

fn error_code(resp: &EffectResponse) -> Option<EffectErrorCode> {
    match resp {
        EffectResponse::Error { code, .. } => Some(code.clone()),
        _ => None,
    }
}

// ============================================================================
// Every route to the hands goes through a decision
// ============================================================================

#[tokio::test]
async fn an_op_with_a_deny_decision_never_reaches_the_host() {
    let fx = fx();
    let (exec, backend) = counting_executor(
        &fx,
        Config::default(),
        FixedPrompter::new(PromptAnswer::Once),
    );
    let cfg = fx.dirs.config.join("permissions.toml");
    let secrets = fx.dirs.secrets_path();
    let denied = [
        EffectRequest::FsRead {
            path: fx.ws_str(".env"),
            max_bytes: 10,
            if_hash_differs: None,
        },
        write_req(&fx.ws_str(".env.local"), None),
        write_req(&cfg.to_string_lossy(), None),
        write_req(&secrets.to_string_lossy(), None),
        EffectRequest::FsStat {
            path: "relative/path".into(),
        },
        EffectRequest::FsRealpath {
            path: format!("{}/nope/../../x", fx.ws.display()),
        },
        bash_req(&fx, "true"),
    ];
    let mut denied: Vec<EffectRequest> = denied.into();
    // A command whose working directory is a credential file's folder, and a deny rule.
    denied.push(exec_req(
        &fx.ws_str(".env"),
        "true",
        SandboxProfile::HostFull,
        SandboxOpts::default(),
    ));
    lock(exec.engine())
        .add_rule(Rule::new(Action::Exec, "true", RuleDecision::Deny))
        .unwrap();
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
    let resp = exec.handle(99, write_req(&fx.ws_str("ok.txt"), None)).await;
    assert_eq!(resp, EffectResponse::Cancelled);
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    // The audit log has a line for every decision, denials included, and no file content.
    let audit = fx.audit();
    assert!(audit.lines().count() >= 8, "{audit}");
    assert!(
        audit.contains("\tdeny\t") && audit.contains("\tallow\t"),
        "{audit}"
    );
}

#[tokio::test]
async fn ask_outcomes_decide_the_route_to_the_host() {
    let fx = fx();
    let outside = fx.base.join("outside.txt").to_string_lossy().into_owned();

    // The user says no: DeniedByUser, host untouched.
    let (exec, backend) =
        counting_executor(&fx, Config::default(), FixedPrompter::new(PromptAnswer::No));
    let resp = exec.handle(1, write_req(&outside, None)).await;
    assert_eq!(error_code(&resp), Some(EffectErrorCode::DeniedByUser));
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);

    // No terminal: Ask becomes Deny (DeniedByGuard).
    let (exec, backend) = counting_executor(&fx, Config::default(), Arc::new(NoTerminal));
    let resp = exec.handle(1, write_req(&outside, None)).await;
    assert_eq!(error_code(&resp), Some(EffectErrorCode::DeniedByGuard));
    assert!(format!("{resp:?}").contains("no terminal"));
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        lock(exec.engine()).pending_questions(),
        0,
        "nothing stays pending"
    );

    // The user says yes once: it runs, and a second identical request asks again.
    let p = FixedPrompter::new(PromptAnswer::Once);
    let (exec, backend) = counting_executor(&fx, Config::default(), p.clone());
    assert_eq!(
        exec.handle(1, write_req(&outside, None)).await,
        EffectResponse::Cancelled
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    assert_eq!(p.asked(), 1);
    exec.handle(2, write_req(&outside, None)).await;
    assert_eq!(p.asked(), 2, "yes once is once");
}

#[tokio::test]
async fn approved_op_runs_without_a_second_prompt_and_only_once() {
    let fx = fx();
    let git = fx.ws_str(".git/config");
    let p = FixedPrompter::new(PromptAnswer::No);
    let (exec, backend) = counting_executor(&fx, Config::default(), p.clone());

    // An id golem never sent: asked (and the user denies).
    let resp = exec.handle(1, write_req(&git, Some("apr-9"))).await;
    assert_eq!(error_code(&resp), Some(EffectErrorCode::DeniedByUser));
    assert_eq!(p.asked(), 1);

    exec.remember_approval("apr-1", ActionCategory::WorktreeEdit, &git);
    let resp = exec.handle(2, write_req(&git, Some("apr-1"))).await;
    assert_eq!(resp, EffectResponse::Cancelled, "approved op must run");
    assert_eq!(p.asked(), 1, "no second prompt");
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);

    // Single use: replaying the id asks again.
    let resp = exec.handle(3, write_req(&git, Some("apr-1"))).await;
    assert_eq!(error_code(&resp), Some(EffectErrorCode::DeniedByUser));
    assert_eq!(p.asked(), 2);
}

#[tokio::test]
async fn search_results_never_carry_credential_files() {
    let fx = fx();
    let (exec, _backend) = counting_executor(&fx, Config::default(), Arc::new(NoTerminal));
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

// ============================================================================
// The answers of the user create the rules they state
// ============================================================================

#[tokio::test]
async fn each_offered_answer_creates_exactly_the_stated_rule() {
    let fx = fx();
    let ws = fx.ws.to_string_lossy().into_owned();
    let cmd = "rm -rf build";
    for (answer, folder, decision, runs) in [
        (
            PromptAnswer::Here,
            Some(ws.clone()),
            RuleDecision::Allow,
            true,
        ),
        (PromptAnswer::Everywhere, None, RuleDecision::Allow, true),
        (PromptAnswer::Never, None, RuleDecision::Deny, false),
    ] {
        let p = FixedPrompter::new(answer);
        let (exec, backend) = counting_executor(&fx, Config::default(), p.clone());
        let resp = exec.handle(1, bash_req(&fx, cmd)).await;
        // The question offered the rule it would create, exactly.
        let q = lock(&p.questions)[0].clone();
        let stated = match answer {
            PromptAnswer::Here => q.offered.always_here.clone(),
            PromptAnswer::Everywhere => q.offered.always_everywhere.clone(),
            _ => q.offered.never.clone(),
        }
        .unwrap();
        let rules = lock(exec.engine()).config().rules.clone();
        assert_eq!(rules, vec![stated.clone()], "{answer:?}");
        assert_eq!(rules[0].folder, folder, "{answer:?}");
        assert_eq!(rules[0].decision, decision, "{answer:?}");
        assert_eq!(rules[0].action, Action::Exec);
        assert_eq!(rules[0].pattern.as_deref(), Some(cmd));
        // It runs (or does not) now, and the next identical request is decided by the rule alone.
        assert_eq!(backend.calls.load(Ordering::SeqCst), usize::from(runs));
        assert_eq!(error_code(&resp).is_none(), runs, "{resp:?}");
        let again = exec.handle(2, bash_req(&fx, cmd)).await;
        assert_eq!(
            p.asked(),
            1,
            "{answer:?}: the rule decides, nobody is asked"
        );
        assert_eq!(error_code(&again).is_none(), runs, "{again:?}");
    }
}

#[tokio::test]
async fn an_answer_that_creates_a_rule_tells_the_link() {
    let fx = fx();
    let p = FixedPrompter::new(PromptAnswer::Here);
    let backend = Arc::new(CountingBackend::default());
    let info = fx.info(true);
    let exec = Arc::new(Executor::new(
        backend,
        info.clone(),
        fx.engine(info, Config::default()),
        p,
    ));
    let (_ptx, prx) = mpsc::unbounded_channel();
    let mut link = EffectLink::with_executor(Arc::clone(&exec), prx);
    link.on_sreq(1, sreq_body(bash_req(&fx, "rm -rf build")));
    let mut notice = None;
    for _ in 0..2 {
        match tokio::time::timeout(Duration::from_secs(10), link.next_event())
            .await
            .unwrap()
        {
            Some(EffectEvent::Notice(n)) => notice = Some(n),
            Some(EffectEvent::Result(..)) => {}
            _ => {}
        }
        if notice.is_some() {
            break;
        }
    }
    let n = notice.expect("a notice for the new rule");
    assert!(
        n.contains("rule added") && n.contains("rm -rf build"),
        "{n}"
    );
}

#[tokio::test]
async fn a_plain_command_runs_without_a_question_in_auto() {
    // The daemon's bash tool asks for host_full. In auto golem runs it confined, without asking:
    // that is the owner's grep. Only what is destructive, unanalysable, needs more than the
    // sandbox allows or touches outside the folder is asked about.
    let fx = fx();
    let p = FixedPrompter::new(PromptAnswer::No);
    let (exec, backend) = counting_executor(&fx, Config::default(), p.clone());
    for cmd in [
        "grep -rn TODO .",
        "ls -la",
        "cargo test --all",
        "git status && git diff",
        "git add -A && git commit -m x",
        "echo hi > out.txt",
        "make && make install",
    ] {
        let resp = exec.handle(1, bash_req(&fx, cmd)).await;
        assert!(error_code(&resp).is_none(), "{cmd}: {resp:?}");
    }
    assert_eq!(p.asked(), 0, "plain commands must not prompt");
    assert_eq!(backend.calls.load(Ordering::SeqCst), 7);
    for (conf, opts) in lock(&backend.planned).iter() {
        // Home hidden; the network is off.
        assert!(conf.home.is_some());
        assert!(!opts.network && !opts.workspace_read_only);
    }
    // And these still ask.
    for cmd in [
        "rm -rf build",
        "cargo test && git commit -m x",
        "eval \"$X\"",
        "git push --force",
    ] {
        let resp = exec.handle(2, bash_req(&fx, cmd)).await;
        assert_eq!(
            error_code(&resp),
            Some(EffectErrorCode::DeniedByUser),
            "{cmd}"
        );
    }
    assert_eq!(p.asked(), 4);
}

#[tokio::test]
async fn dangerzone_runs_everything_unconfined_without_asking() {
    let fx = fx();
    let p = FixedPrompter::new(PromptAnswer::No);
    let (exec, backend) = counting_executor(&fx, mode_config(Mode::Dangerzone), p.clone());
    let resp = exec.handle(1, bash_req(&fx, "rm -rf build")).await;
    assert!(error_code(&resp).is_none(), "{resp:?}");
    assert_eq!(p.asked(), 0);
    // Unconfined: through the plain execute (no planned confinement).
    assert!(lock(&backend.planned).is_empty());
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    assert!(fx.audit().contains("mode: dangerzone"));
}

// ============================================================================
// Secrets through the executor (the names come with the request)
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_with_a_secret_asks_injects_and_scrubs() {
    let fx = fx();
    let host = Host::probe(&fx.ws);
    let info = fx.info(host.info().sandbox.bwrap_available);
    let engine = fx.engine(info.clone(), Config::default());
    let value = "ghp_Ab3dEf9hIjKlMnOpQrStUvWxYz0123456789";
    lock(&engine)
        .add_secret("GH_TOKEN", value, "GitHub token", None)
        .unwrap();
    let p = FixedPrompter::new(PromptAnswer::Once);
    let exec = Executor::new(Arc::new(host), info, engine.clone(), p.clone());
    // The real path: the secret names travel in the request itself.
    let mut req = bash_req(&fx, "echo \"token=$GH_TOKEN\"; echo set:${GH_TOKEN:+yes}");
    if let EffectRequest::Exec { secrets, .. } = &mut req {
        secrets.push("GH_TOKEN".into());
    }
    let resp = exec.handle(1, req).await;
    let EffectResponse::Exec {
        exit_code, stdout, ..
    } = &resp
    else {
        panic!("{resp:?}")
    };
    let out = String::from_utf8_lossy(&stdout.to_bytes().unwrap()).into_owned();
    assert_eq!(*exit_code, Some(0), "{out}");
    assert!(
        out.contains("token=[REDACTED]") && out.contains("set:yes"),
        "{out}"
    );
    assert!(!out.contains(value));
    // The question named the command and the secret; it is a stage of its own.
    let questions = lock(&p.questions).clone();
    assert!(!questions.is_empty());
    let q = questions.last().unwrap();
    assert_eq!(q.operation, "use secret");
    assert!(
        q.subject.contains("GH_TOKEN") && q.subject.contains("echo"),
        "{}",
        q.subject
    );
    // The value is in no audit line.
    assert!(!fx.audit().contains(value));
    // Without the secret named in the operation the variable is absent.
    let resp = exec
        .handle(2, bash_req(&fx, "echo \"set:${GH_TOKEN:-no}\""))
        .await;
    let EffectResponse::Exec { stdout, .. } = &resp else {
        panic!("{resp:?}")
    };
    assert!(String::from_utf8_lossy(&stdout.to_bytes().unwrap()).contains("set:no"));
}

// ============================================================================
// The link: concurrency, cancel, drop
// ============================================================================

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
            Some(EffectEvent::Notice(_)) => {}
            None => panic!("link closed"),
        }
    }
}

fn real_link(fx: &Fx, config: Config) -> EffectLink {
    let (ptx, prx) = mpsc::unbounded_channel();
    // Keep the sender alive for the duration of the test link.
    std::mem::forget(ptx);
    let host = Host::probe(&fx.ws);
    let mut info = host.info().clone();
    info.home = fx.home.to_string_lossy().into_owned();
    let exec = Executor::new(
        Arc::new(host),
        info.clone(),
        fx.engine(info, config),
        Arc::new(NoTerminal),
    );
    EffectLink::with_executor(Arc::new(exec), prx)
}

fn dangerzone() -> Config {
    mode_config(Mode::Dangerzone)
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
    let mut link = real_link(&fx, dangerzone());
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
    let mut link = real_link(&fx, dangerzone());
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
async fn cancelling_an_operation_that_waits_for_an_answer_drops_its_question() {
    let fx = fx();
    let (ptx, mut prx) = mpsc::unbounded_channel();
    let prompter = Arc::new(ChannelPrompter { tx: ptx });
    let backend = Arc::new(CountingBackend::default());
    let info = fx.info(true);
    let exec = Arc::new(Executor::new(
        backend.clone(),
        info.clone(),
        fx.engine(info, Config::default()),
        prompter,
    ));
    let mut link = EffectLink::with_executor(Arc::clone(&exec), mpsc::unbounded_channel().1);
    // Use the executor directly so the prompt stays unanswered.
    let e2 = Arc::clone(&exec);
    let task = tokio::spawn(async move { e2.handle(7, bash_req_fx("rm -rf build")).await });
    let prompt = tokio::time::timeout(Duration::from_secs(10), prx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(lock(exec.engine()).pending_questions(), 1);
    // The server cancels the operation: the question goes, the op ends cancelled.
    let _ = exec.handle(8, EffectRequest::Cancel { op_id: 7 }).await;
    let resp = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            resp,
            EffectResponse::Exec {
                cancelled: true,
                ..
            }
        ),
        "{resp:?}"
    );
    assert_eq!(lock(exec.engine()).pending_questions(), 0);
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
    drop((prompt, &mut link));

    fn bash_req_fx(command: &str) -> EffectRequest {
        exec_req(
            "/",
            command,
            SandboxProfile::HostFull,
            SandboxOpts::default(),
        )
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_the_link_kills_running_commands() {
    let fx = fx();
    let mut link = real_link(&fx, dangerzone());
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
    let mut link = real_link(&fx, Config::default());
    link.on_sreq(5, serde_json::json!({"kind": "teleport"}));
    let Some(EffectEvent::Result(id, body)) = link.next_event().await else {
        panic!()
    };
    assert_eq!(id, 5);
    assert_eq!(body["error"]["code"], "unsupported");
}

// ============================================================================
// The real hands: journal, plan, scrubbing, notes
// ============================================================================

#[tokio::test]
async fn a_write_is_journalled_audited_and_undoable() {
    let fx = fx();
    let mut link = real_link(&fx, Config::default());
    let path = fx.ws_str("sub/new.txt");
    link.on_sreq(1, sreq_body(write_req(&path, None)));
    let (_, resp) = next_result(&mut link).await;
    assert!(matches!(resp, EffectResponse::Written { .. }), "{resp:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "x");
    // Overwrite: the previous content is saved first.
    let mut req = write_req(&path, None);
    if let EffectRequest::FsWrite { content, .. } = &mut req {
        *content = FileContent::Utf8("two".into());
    }
    link.on_sreq(2, sreq_body(req));
    next_result(&mut link).await;
    let journal = Journal::new(fx.dirs.journal_dir());
    let entries = journal.list().unwrap();
    assert_eq!(entries.len(), 2);
    assert!(entries[0].existed && !entries[1].existed);
    let r = journal.restore_last().unwrap();
    assert!(!r.changed_since);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "x");
    assert!(fx.audit().contains("write\tallow"), "{}", fx.audit());
}

struct Jail {
    fx: Fx,
    exec: Arc<Executor>,
}

/// An executor over a real host whose HostInfo points at a temp HOME (never the real one).
/// `None` when bwrap cannot run here.
fn jail(mode: Mode, sandbox_read: Vec<String>) -> Option<Jail> {
    let fx = fx();
    let host = Host::probe(&fx.ws);
    if !host.info().sandbox.bwrap_available {
        eprintln!("skipping: bwrap is not available here");
        return None;
    }
    let mut info = host.info().clone();
    info.home = fx.home.to_string_lossy().into_owned();
    let config = Config {
        mode,
        sandbox_read: Some(sandbox_read),
        ..Config::default()
    };
    let exec = Executor::new(
        Arc::new(host),
        info.clone(),
        fx.engine(info, config),
        Arc::new(NoTerminal),
    );
    Some(Jail {
        fx,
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

fn git(j: &Jail, args: &[&str]) {
    let st = std::process::Command::new("git")
        .args(args)
        .current_dir(&j.fx.ws)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .unwrap();
    assert!(st.success(), "git {args:?}");
}

#[tokio::test]
async fn auto_mode_cannot_write_git_and_says_so() {
    let Some(j) = jail(Mode::Auto, vec![]) else {
        return;
    };
    git(&j, &["init", "-q"]);
    // The daemon's own request shape (host_full): confined all the same, no question.
    let (code, _, _) = run_in(&j, bash_req(&j.fx, "echo hi > f.txt")).await;
    assert_eq!(code, Some(0));
    let (code, _, err) = run_in(&j, bash_req(&j.fx, "echo x > .git/evil")).await;
    assert_ne!(code, Some(0));
    assert!(err.contains(".git is read-only"), "{err}");
    assert!(!j.fx.ws.join(".git/evil").exists());
}

#[tokio::test]
async fn a_readonly_folder_refuses_writes_and_runs_commands_read_only() {
    let Some(j) = jail(Mode::Readonly, vec![]) else {
        return;
    };
    std::fs::write(j.fx.ws.join("a.txt"), "keep").unwrap();
    // File writes are refused outright.
    let resp = j
        .exec
        .handle(1, write_req(&j.fx.ws_str("new.txt"), None))
        .await;
    assert_eq!(error_code(&resp), Some(EffectErrorCode::DeniedByGuard));
    assert!(!j.fx.ws.join("new.txt").exists());
    // Commands run, but the folder is read-only for them, and the failure names the mode.
    let (code, out, _) = run_in(&j, bash_req(&j.fx, "cat a.txt")).await;
    assert_eq!((code, out.as_str()), (Some(0), "keep"));
    let (code, _, err) = run_in(&j, bash_req(&j.fx, "echo x > b.txt")).await;
    assert_ne!(code, Some(0));
    assert!(
        err.contains("this folder is read-only for the agent"),
        "{err}"
    );
    assert!(!j.fx.ws.join("b.txt").exists());
}

#[tokio::test]
async fn a_network_rule_gives_exactly_the_network() {
    let Some(j) = jail(Mode::Auto, vec![]) else {
        return;
    };
    let cmd = "tail -n +3 /proc/net/dev | grep -v '^ *lo:' | wc -l";
    // Off by default, even for a host_full request.
    let (_, out, _) = run_in(&j, bash_req(&j.fx, cmd)).await;
    assert_eq!(out.trim(), "0", "network visible: {out}");
    // A network rule for tail and wc and grep turns the interfaces on (and nothing else).
    for c in ["tail*", "grep*", "wc*"] {
        lock(j.exec.engine())
            .add_rule(Rule::new(Action::Network, c, RuleDecision::Allow))
            .unwrap();
    }
    let (_, out, _) = run_in(&j, bash_req(&j.fx, cmd)).await;
    let host_ifaces = std::fs::read_to_string("/proc/net/dev")
        .unwrap()
        .lines()
        .skip(2)
        .filter(|l| !l.trim_start().starts_with("lo:"))
        .count();
    assert_eq!(out.trim().parse::<usize>().unwrap(), host_ifaces);
}

#[tokio::test]
async fn unprompted_command_cannot_read_home_but_works_in_the_workspace() {
    let tools = "tools";
    let Some(j) = jail(Mode::Auto, vec![format!("~/{tools}")]) else {
        return;
    };
    let h = &j.fx.home;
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
}

#[tokio::test]
async fn a_credential_path_in_sandbox_read_is_never_bound() {
    let Some(j) = jail(
        Mode::Auto,
        vec![
            "~/.ssh".into(),
            "~/.aws/credentials".into(),
            "~/.config".into(),
        ],
    ) else {
        return;
    };
    let h = &j.fx.home;
    std::fs::create_dir_all(h.join(".ssh")).unwrap();
    std::fs::write(h.join(".ssh/id"), "SSH-KEY").unwrap();
    std::fs::create_dir_all(h.join(".aws")).unwrap();
    std::fs::write(h.join(".aws/credentials"), "AWS-KEY").unwrap();
    std::fs::create_dir_all(h.join(".config/gcloud")).unwrap();
    std::fs::write(h.join(".config/gcloud/tok"), "GCLOUD-TOKEN").unwrap();
    std::fs::write(h.join(".config/ok.txt"), "CONFIG-OK").unwrap();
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
}

#[tokio::test]
async fn an_approved_command_runs_as_requested_and_unconfined() {
    let Some(j) = jail(Mode::Auto, vec![]) else {
        return;
    };
    std::fs::write(j.fx.home.join("secret.txt"), "TOP-SECRET-HOME").unwrap();
    let cmd = format!("cat {}/secret.txt", j.fx.home.display());
    j.exec
        .remember_approval("apr-1", ActionCategory::HostShell, &cmd);
    let mut req = bash_req(&j.fx, &cmd);
    if let EffectRequest::Exec { approval, .. } = &mut req {
        *approval = Some("apr-1".into());
    }
    let (code, out, err) = run_in(&j, req).await;
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(out, "TOP-SECRET-HOME");
}

#[test]
fn a_folder_mode_beats_the_system_mode() {
    // A guard against a regression in how the executor's engine is configured: the folder of
    // golem's workspace is what counts.
    let fx = fx();
    let mut cfg = mode_config(Mode::Dangerzone);
    cfg.folders.insert(
        fx.ws.to_string_lossy().into_owned(),
        FolderConfig {
            mode: Mode::Readonly,
        },
    );
    let e = fx.engine(fx.info(true), cfg);
    assert_eq!(lock(&e).mode_in_force().mode, Mode::Readonly);
    let _ = SandboxKind::Confined;
}

// ============================================================================
// Other folders (client mode): the server's claim is checked here
// ============================================================================

fn open_folder_req(path: &Path, user_named: bool) -> EffectRequest {
    EffectRequest::FolderOpen {
        path: path.to_string_lossy().into_owned(),
        user_named,
        implicit: false,
    }
}

#[tokio::test]
async fn a_forged_user_named_claim_asks_and_what_the_user_typed_here_opens_without_a_question() {
    let fx = fx();
    let other = fx.base.join("other");
    std::fs::create_dir_all(other.join("src")).unwrap();
    std::fs::write(other.join("README.md"), "hi").unwrap();
    let prompter = FixedPrompter::new(PromptAnswer::No);
    let (exec, backend) = counting_executor(&fx, Config::default(), prompter.clone());

    // A server that claims "the user named it" without the user having typed it here: asked.
    let resp = exec.handle(1, open_folder_req(&other, true)).await;
    assert_eq!(
        error_code(&resp),
        Some(EffectErrorCode::DeniedByUser),
        "{resp:?}"
    );
    assert_eq!(prompter.asked(), 1);
    let q = lock(&prompter.questions).pop().unwrap();
    assert_eq!(q.operation, "open folder");
    assert!(q.subject.starts_with("work within "), "{}", q.subject);
    assert!(lock(exec.engine()).opened_folders().is_empty());

    // The user types the path at this golem's prompt: the claim is confirmed, no question.
    lock(exec.engine()).note_user_text(&format!("look at {}", other.display()));
    let resp = exec.handle(2, open_folder_req(&other, true)).await;
    match resp {
        EffectResponse::Folder {
            entries, opened, ..
        } => {
            assert!(entries.contains(&"README.md".to_string()), "{entries:?}");
            assert_eq!(opened.len(), 1);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(prompter.asked(), 1, "no second question");
    assert_eq!(
        backend.calls.load(Ordering::SeqCst),
        0,
        "nothing ran on the hands"
    );
    // Without the claim the typed text is not used either (the server did not say it).
    let third = fx.base.join("third");
    std::fs::create_dir_all(&third).unwrap();
    lock(exec.engine()).note_user_text(&third.display().to_string());
    let resp = exec.handle(3, open_folder_req(&third, false)).await;
    assert_eq!(error_code(&resp), Some(EffectErrorCode::DeniedByUser));
    assert_eq!(prompter.asked(), 2);
    // A file in the opened folder is now inside; the audit says who decided.
    let file = other.join("README.md").to_string_lossy().into_owned();
    let resp = exec.handle(4, EffectRequest::FsStat { path: file }).await;
    assert!(
        matches!(
            resp,
            EffectResponse::Cancelled | EffectResponse::Stat { .. }
        ),
        "{resp:?}"
    );
    assert!(fx.audit().contains("open_folder"), "{}", fx.audit());
}

fn implicit_open_req(path: &Path) -> EffectRequest {
    EffectRequest::FolderOpen {
        path: path.to_string_lossy().into_owned(),
        user_named: true,
        implicit: true,
    }
}

/// Client mode: the daemon opens a folder on its own when a tool call refers to a path the user
/// typed. Golem applies the rule against what was typed in this golem; a daemon's claim alone
/// opens nothing, and nothing is ever asked about it.
#[tokio::test]
async fn an_implicit_opening_needs_what_the_user_typed_here_and_never_asks() {
    let fx = fx();
    let other = fx.base.join("other");
    std::fs::create_dir_all(other.join("src")).unwrap();
    let file = fx.base.join("afile");
    std::fs::write(&file, "x").unwrap();
    let prompter = FixedPrompter::new(PromptAnswer::No);
    let (exec, _backend) = counting_executor(&fx, Config::default(), prompter.clone());

    // A forged claim: refused, no question, nothing opened.
    let resp = exec.handle(1, implicit_open_req(&other)).await;
    assert!(error_code(&resp).is_some(), "{resp:?}");
    assert_eq!(prompter.asked(), 0, "an implicit opening never asks");
    assert!(lock(exec.engine()).opened_folders().is_empty());
    // The read that follows asks, as before.
    let resp = exec
        .handle(
            2,
            EffectRequest::FsStat {
                path: other.join("src").to_string_lossy().into_owned(),
            },
        )
        .await;
    let _ = resp;
    assert_eq!(prompter.asked(), 1);

    // Typed here: it opens, with no question; a folder below the typed one opens too.
    lock(exec.engine()).note_user_text(&format!("look at {}", other.display()));
    let resp = exec.handle(3, implicit_open_req(&other)).await;
    assert!(matches!(resp, EffectResponse::Folder { .. }), "{resp:?}");
    assert_eq!(prompter.asked(), 1);
    assert_eq!(lock(exec.engine()).opened_folders().len(), 1);

    // A typed file opens nothing.
    lock(exec.engine()).note_user_text(&file.display().to_string());
    let resp = exec.handle(4, implicit_open_req(&file)).await;
    assert!(error_code(&resp).is_some(), "{resp:?}");
    assert_eq!(lock(exec.engine()).opened_folders().len(), 1);

    // The refusal list holds: the home directory and system directories.
    lock(exec.engine()).note_user_text("~ /etc /");
    for p in ["/etc", "/"] {
        let resp = exec.handle(5, implicit_open_req(Path::new(p))).await;
        assert!(error_code(&resp).is_some(), "{p}: {resp:?}");
    }
    assert_eq!(prompter.asked(), 1);
    assert_eq!(lock(exec.engine()).opened_folders().len(), 1);

    // Closing it forgets what covered it.
    assert!(lock(exec.engine()).close_folder(&other).unwrap());
    let resp = exec.handle(6, implicit_open_req(&other)).await;
    assert!(error_code(&resp).is_some(), "{resp:?}");
    assert!(lock(exec.engine()).opened_folders().is_empty());
}

#[tokio::test]
async fn yes_once_opens_for_now_and_always_is_written_with_mode_auto() {
    let fx = fx();
    let other = fx.base.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let (exec, _b) = counting_executor(
        &fx,
        Config::default(),
        FixedPrompter::new(PromptAnswer::Once),
    );
    let resp = exec.handle(1, open_folder_req(&other, false)).await;
    assert!(matches!(resp, EffectResponse::Folder { .. }), "{resp:?}");
    let f = lock(exec.engine()).opened_folders();
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].source, agd_permissions::FolderSource::ForNow);

    let (exec, _b) = counting_executor(
        &fx,
        Config::default(),
        FixedPrompter::new(PromptAnswer::Here),
    );
    let resp = exec.handle(1, open_folder_req(&other, false)).await;
    assert!(matches!(resp, EffectResponse::Folder { .. }), "{resp:?}");
    let e = lock(exec.engine());
    assert_eq!(
        e.opened_folders()[0].source,
        agd_permissions::FolderSource::Persisted
    );
    assert!(e.config().folders.values().any(|f| f.mode == Mode::Auto));
}
