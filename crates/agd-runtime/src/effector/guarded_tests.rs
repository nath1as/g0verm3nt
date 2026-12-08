//! The local effector behind the permission engine: one test per decision, the five answers, the
//! taint marks and the secrets path. Tests that need a real sandbox skip themselves when the
//! machine has none.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agd_core::schema::TaintLevel;
use agd_effector::Host;
use agd_permissions::{Dirs, Engine};
use agd_proto::ApprovalAnswer;
use agd_proto::effect::{
    EffectErrorCode, EffectRequest, EffectResponse, FileContent, SandboxOpts, SandboxProfile,
    WriteExpectation,
};

use super::{Effector, GuardedEffector, with_taint};
use crate::engine::ApprovalDecision;
use crate::scheduler::{ApprovalBroker, ApprovalNotice};

struct Fx {
    _tmp: tempfile::TempDir,
    ws: PathBuf,
    outside: PathBuf,
    dirs: Dirs,
    broker: Arc<ApprovalBroker>,
    eff: Arc<GuardedEffector>,
    notices: Arc<Mutex<Vec<ApprovalNotice>>>,
}

impl Fx {
    fn sandbox(&self) -> bool {
        self.eff.host().unwrap().sandbox.bwrap_available
    }
    fn permissions_toml(&self) -> String {
        std::fs::read_to_string(self.dirs.permissions_path()).unwrap_or_default()
    }
    fn requested(&self) -> usize {
        self.notices
            .lock()
            .unwrap()
            .iter()
            .filter(|n| matches!(n, ApprovalNotice::Requested(_)))
            .count()
    }
}

fn fx(timeout: Duration, setup: impl FnOnce(&Dirs, &agd_proto::effect::HostInfo)) -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(tmp.path()).unwrap();
    let ws = base.join("ws");
    let outside = base.join("outside");
    std::fs::create_dir_all(ws.join(".git")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let dirs = Dirs::new(
        base.join("cfg/golem"),
        base.join("state/golem"),
        base.join("data/golem"),
    );
    let host = Arc::new(Host::probe(&ws));
    setup(&dirs, host.info());
    let broker = Arc::new(ApprovalBroker::new(timeout));
    let notices: Arc<Mutex<Vec<ApprovalNotice>>> = Arc::default();
    let sink = Arc::clone(&notices);
    broker.set_observer(Arc::new(move |n| sink.lock().unwrap().push(n)));
    let eff = Arc::new(GuardedEffector::open(host, dirs.clone(), Arc::clone(&broker)).unwrap());
    Fx {
        _tmp: tmp,
        ws,
        outside,
        dirs,
        broker,
        eff,
        notices,
    }
}

fn exec(ws: &Path, cmd: &str, profile: SandboxProfile, secrets: &[&str]) -> EffectRequest {
    EffectRequest::Exec {
        argv: vec!["/bin/sh".into(), "-c".into(), cmd.into()],
        cwd: ws.to_string_lossy().into_owned(),
        stdin: None,
        env: vec![],
        timeout_ms: 20_000,
        max_output_bytes: 100_000,
        sandbox: profile,
        sandbox_opts: SandboxOpts {
            worktree_dir: Some(ws.to_string_lossy().into_owned()),
            ..SandboxOpts::default()
        },
        approval: None,
        secrets: secrets.iter().map(|s| (*s).to_string()).collect(),
    }
}

fn confined(ws: &Path, cmd: &str) -> EffectRequest {
    exec(ws, cmd, SandboxProfile::WorktreeRwNetDisabled, &[])
}

fn write(path: &Path, text: &str) -> EffectRequest {
    EffectRequest::FsWrite {
        path: path.to_string_lossy().into_owned(),
        content: FileContent::Utf8(text.into()),
        create_dirs: true,
        expect: WriteExpectation::Any,
        approval: None,
    }
}

fn stdout_of(resp: &EffectResponse) -> String {
    match resp {
        EffectResponse::Exec { stdout, .. } => {
            String::from_utf8_lossy(&stdout.to_bytes().unwrap()).into_owned()
        }
        other => panic!("not an exec response: {other:?}"),
    }
}

fn exit_of(resp: &EffectResponse) -> Option<i32> {
    match resp {
        EffectResponse::Exec { exit_code, .. } => *exit_code,
        other => panic!("not an exec response: {other:?}"),
    }
}

fn error_of(resp: &EffectResponse) -> Option<(EffectErrorCode, String)> {
    match resp {
        EffectResponse::Error { code, message } => Some((code.clone(), message.clone())),
        _ => None,
    }
}

/// The client: waits for the next approval and answers it.
async fn answer_next(
    broker: &ApprovalBroker,
    approve: bool,
    answer: Option<ApprovalAnswer>,
) -> agd_proto::PendingApproval {
    let pending = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Some(p) = broker.pending().first() {
                break p.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("no approval was raised");
    let decision = if approve {
        ApprovalDecision::Approve
    } else {
        ApprovalDecision::Reject { note: None }
    };
    assert!(broker.resolve_with_answer(&pending.id, decision, answer));
    pending
}

const LONG: Duration = Duration::from_secs(30);

// ---- the three decisions ------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn allow_a_plain_command_runs_confined_without_an_approval() {
    let fx = fx(LONG, |_, _| {});
    if !fx.sandbox() {
        return;
    }
    std::fs::write(fx.ws.join("file"), "hello\nhello\nbye\n").unwrap();
    let resp = fx.eff.call(confined(&fx.ws, "grep -c hello file")).await;
    assert_eq!(exit_of(&resp), Some(0), "{resp:?}");
    assert_eq!(stdout_of(&resp).trim(), "2");
    assert_eq!(fx.requested(), 0, "an approval was raised for a plain command");
    // Confined for real: nothing outside the workspace can be written.
    let escape = fx.ws.parent().unwrap().join("escape");
    let resp = fx
        .eff
        .call(confined(&fx.ws, "touch ../escape 2>/dev/null; echo done"))
        .await;
    assert!(stdout_of(&resp).contains("done"), "{resp:?}");
    assert!(!escape.exists(), "a confined command wrote outside the workspace");
    // The audit log has the decision (one log for golem and the daemon).
    let audit = std::fs::read_to_string(fx.dirs.audit_path()).unwrap();
    assert!(audit.contains("exec\tallow\tmode: auto"), "{audit}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn allow_keeps_git_read_only_for_a_command() {
    let fx = fx(LONG, |_, _| {});
    if !fx.sandbox() {
        return;
    }
    let resp = fx
        .eff
        .call(confined(&fx.ws, "echo x > .git/planted; echo y > made"))
        .await;
    assert!(!fx.ws.join(".git/planted").exists(), "{resp:?}");
    assert_eq!(std::fs::read_to_string(fx.ws.join("made")).unwrap(), "y\n");
    assert_eq!(fx.requested(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deny_a_readonly_folder_refuses_a_write_with_the_reason() {
    let fx = fx(LONG, |dirs, info| {
        std::fs::create_dir_all(&dirs.config).unwrap();
        let mut e = Engine::open(dirs.clone(), info.clone()).unwrap();
        e.set_mode(
            &agd_permissions::Scope::Folder(PathBuf::from(&info.workspace_root)),
            agd_permissions::Mode::Readonly,
        )
        .unwrap();
    });
    let resp = fx.eff.call(write(&fx.ws.join("a.txt"), "x")).await;
    let (code, message) = error_of(&resp).expect("a refusal");
    assert_eq!(code, EffectErrorCode::DeniedByGuard);
    assert!(message.contains("readonly"), "{message}");
    assert!(!fx.ws.join("a.txt").exists());
    assert_eq!(fx.requested(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ask_with_nobody_attached_times_out_and_says_nobody_answered() {
    let fx = fx(Duration::from_millis(300), |_, _| {});
    let target = fx.outside.join("x.txt");
    let resp = fx.eff.call(write(&target, "x")).await;
    let (code, message) = error_of(&resp).expect("an error");
    assert_eq!(code, EffectErrorCode::DeniedByUser);
    assert!(message.contains("nobody answered"), "{message}");
    assert!(!target.exists());
    assert_eq!(fx.broker.pending_count(), 0, "the approval was withdrawn");
    assert_eq!(fx.requested(), 1);
}

// ---- approvals carry the engine's question; the five answers --------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_approval_carries_the_question_and_each_answer_creates_the_stated_rule() {
    for (answer, want_run, rule_in_file) in [
        (ApprovalAnswer::Once, true, false),
        (ApprovalAnswer::Here, true, true),
        (ApprovalAnswer::Everywhere, true, true),
        (ApprovalAnswer::No, false, false),
        (ApprovalAnswer::Never, false, true),
    ] {
        let fx = fx(LONG, |_, _| {});
        let target = fx.outside.join("w.txt");
        let eff = Arc::clone(&fx.eff);
        let t = target.clone();
        let call = tokio::spawn(async move { eff.call(write(&t, "data")).await });
        let approve = !matches!(answer, ApprovalAnswer::No | ApprovalAnswer::Never);
        let seen = answer_next(&fx.broker, approve, Some(answer)).await;

        // The question: the engine's words and the five offered answers with their rules.
        assert_eq!(seen.operation.as_deref(), Some("write file"));
        assert_eq!(seen.why.as_deref(), Some("the path is outside the workspace"));
        let offered: Vec<ApprovalAnswer> = seen.offered.iter().map(|o| o.answer).collect();
        assert_eq!(
            offered,
            [
                ApprovalAnswer::Once,
                ApprovalAnswer::Here,
                ApprovalAnswer::Everywhere,
                ApprovalAnswer::No,
                ApprovalAnswer::Never
            ]
        );
        let stated = seen
            .offered
            .iter()
            .find(|o| o.answer == answer)
            .and_then(|o| o.rule.clone());
        assert_eq!(stated.is_some(), rule_in_file, "{answer:?}");

        let resp = call.await.unwrap();
        assert_eq!(!matches!(resp, EffectResponse::Error { .. }), want_run, "{answer:?} {resp:?}");
        assert_eq!(target.exists(), want_run, "{answer:?}");
        if let Some(rule) = stated {
            // The rule the approval stated is in permissions.toml (decision, action, pattern).
            let toml = fx.permissions_toml();
            let decision = match answer {
                ApprovalAnswer::Never => "deny",
                _ => "allow",
            };
            assert!(toml.contains(&format!("decision = \"{decision}\"")), "{toml}");
            assert!(toml.contains("action = \"write\""), "{toml}");
            assert!(rule.starts_with(&format!("{decision} write")), "{rule}");
            let here = matches!(answer, ApprovalAnswer::Here);
            assert_eq!(toml.contains("folder = "), here, "{answer:?}\n{toml}");
            // The same rule now decides without a question.
            if decision == "allow" {
                let again = fx.eff.call(write(&target, "again")).await;
                assert!(!matches!(again, EffectResponse::Error { .. }), "{again:?}");
                assert_eq!(fx.requested(), 1, "{answer:?}: asked again despite the rule");
            }
        } else {
            assert!(!fx.permissions_toml().contains("[[rules]]"), "{answer:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_old_client_that_only_approves_or_denies_maps_to_once_and_no() {
    let fx = fx(LONG, |_, _| {});
    let target = fx.outside.join("old.txt");
    let eff = Arc::clone(&fx.eff);
    let t = target.clone();
    let call = tokio::spawn(async move { eff.call(write(&t, "x")).await });
    answer_next(&fx.broker, true, None).await;
    assert!(!matches!(call.await.unwrap(), EffectResponse::Error { .. }));
    assert!(target.exists());
    assert!(!fx.permissions_toml().contains("[[rules]]"), "once creates no rule");

    // Asked again (once is not a rule); denied the old way.
    let eff = Arc::clone(&fx.eff);
    let t = target.clone();
    let call = tokio::spawn(async move { eff.call(write(&t, "y")).await });
    answer_next(&fx.broker, false, None).await;
    let (code, _) = error_of(&call.await.unwrap()).expect("denied");
    assert_eq!(code, EffectErrorCode::DeniedByUser);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "x");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_yes_answer_with_a_rejection_reads_as_no_and_makes_no_rule() {
    let fx = fx(LONG, |_, _| {});
    let target = fx.outside.join("n.txt");
    let eff = Arc::clone(&fx.eff);
    let t = target.clone();
    let call = tokio::spawn(async move { eff.call(write(&t, "z")).await });
    // A yes answer with a rejection contradicts itself: the safer reading wins.
    answer_next(&fx.broker, false, Some(ApprovalAnswer::Here)).await;
    let (code, _) = error_of(&call.await.unwrap()).expect("denied");
    assert_eq!(code, EffectErrorCode::DeniedByUser);
    assert!(!target.exists());
    assert!(!fx.permissions_toml().contains("[[rules]]"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_destructive_command_asks_and_the_question_names_why() {
    let fx = fx(LONG, |_, _| {});
    if !fx.sandbox() {
        return;
    }
    std::fs::create_dir_all(fx.ws.join("build")).unwrap();
    let eff = Arc::clone(&fx.eff);
    let ws = fx.ws.clone();
    let call = tokio::spawn(async move { eff.call(confined(&ws, "rm -rf build")).await });
    let seen = answer_next(&fx.broker, true, Some(ApprovalAnswer::Once)).await;
    assert_eq!(seen.operation.as_deref(), Some("run command"));
    assert!(seen.why.as_deref().unwrap().contains("destructive"), "{seen:?}");
    assert_eq!(seen.target, "rm -rf build");
    let resp = call.await.unwrap();
    assert_eq!(exit_of(&resp), Some(0), "{resp:?}");
    assert!(!fx.ws.join("build").exists());
}

// ---- needs: network / unconfined ask unless a rule allows them --------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn needs_network_and_needs_unconfined_ask_and_a_rule_allows_them() {
    let fx = fx(Duration::from_millis(300), |_, _| {});
    if !fx.sandbox() {
        return;
    }
    // needs=network is sent as the read_only profile (confined, network on).
    let net = exec(&fx.ws, "echo n", SandboxProfile::ReadOnly, &[]);
    let resp = fx.eff.call(net.clone()).await;
    assert!(error_of(&resp).unwrap().1.contains("nobody answered"), "{resp:?}");
    let unconf = exec(&fx.ws, "echo u", SandboxProfile::HostFull, &[]);
    let resp = fx.eff.call(unconf.clone()).await;
    assert!(error_of(&resp).unwrap().1.contains("nobody answered"), "{resp:?}");
    assert_eq!(fx.requested(), 2);

    // The question says what is wanted; answering "always here" makes a rule that allows it.
    let fx2 = self::fx(LONG, |_, _| {});
    let eff = Arc::clone(&fx2.eff);
    let net2 = exec(&fx2.ws, "echo n", SandboxProfile::ReadOnly, &[]);
    let call = tokio::spawn(async move { eff.call(net2).await });
    let seen = answer_next(&fx2.broker, true, Some(ApprovalAnswer::Here)).await;
    assert!(seen.why.unwrap().contains("network"), "{:?}", seen.offered);
    let rule = seen.offered.iter().find_map(|o| o.rule.clone().filter(|_| o.answer == ApprovalAnswer::Here));
    assert!(rule.unwrap().contains("sandbox=confined-net"));
    let resp = call.await.unwrap();
    assert_eq!(exit_of(&resp), Some(0), "{resp:?}");
}

// ---- taint: untrusted content asks where the mode or a rule would have allowed ------------------

fn dangerzone_setup(dirs: &Dirs, info: &agd_proto::effect::HostInfo) {
    std::fs::create_dir_all(&dirs.config).unwrap();
    let mut e = Engine::open(dirs.clone(), info.clone()).unwrap();
    e.set_mode(&agd_permissions::Scope::System, agd_permissions::Mode::Dangerzone)
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn untrusted_content_makes_dangerzone_ask_for_unconfined_network_and_outside_writes() {
    let fx = fx(Duration::from_millis(300), dangerzone_setup);
    // Trusted: dangerzone allows everything without a question.
    let r = fx.eff.call(exec(&fx.ws, "echo ok", SandboxProfile::HostFull, &[])).await;
    assert_eq!(exit_of(&r), Some(0), "{r:?}");
    let r = fx.eff.call(write(&fx.outside.join("t.txt"), "x")).await;
    assert!(!matches!(r, EffectResponse::Error { .. }), "{r:?}");
    assert_eq!(fx.requested(), 0);
    // Untrusted: each asks (and nobody answers here).
    let tainted = |req: EffectRequest| {
        let eff = Arc::clone(&fx.eff);
        async move { with_taint(TaintLevel::UntrustedExternal, eff.call(req)).await }
    };
    let r = tainted(exec(&fx.ws, "curl http://example.org", SandboxProfile::HostFull, &[])).await;
    assert!(error_of(&r).unwrap().1.contains("nobody answered"), "{r:?}");
    if fx.sandbox() {
        let r = tainted(exec(&fx.ws, "curl http://example.org", SandboxProfile::ReadOnly, &[])).await;
        assert!(error_of(&r).unwrap().1.contains("nobody answered"), "{r:?}");
        // A plain confined command still runs.
        let r = tainted(confined(&fx.ws, "echo fine")).await;
        assert_eq!(exit_of(&r), Some(0), "{r:?}");
    }
    let r = tainted(write(&fx.outside.join("u.txt"), "x")).await;
    assert!(error_of(&r).unwrap().1.contains("nobody answered"), "{r:?}");
    assert!(!fx.outside.join("u.txt").exists());
}

// ---- secrets: injected, scrubbed, never in the audit log -----------------------------------------

const SECRET: &str = "ghp_Ab3dEf9hIjKlMnOpQrStUvWxYz0123456789";

fn b64(s: &str) -> String {
    agd_proto::effect::base64_encode(s.as_bytes())
}

fn secret_setup(dirs: &Dirs, info: &agd_proto::effect::HostInfo) {
    std::fs::create_dir_all(&dirs.config).unwrap();
    let mut e = Engine::open(dirs.clone(), info.clone()).unwrap();
    e.add_secret("TEST_TOKEN", SECRET, "a test token", None).unwrap();
    e.add_secret("SYN_KEY", "syn-key-0123456789abcdef", "synthetic", Some("synthetic"))
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_secret_is_asked_injected_and_scrubbed_with_its_base64_form() {
    let fx = fx(LONG, secret_setup);
    if !fx.sandbox() {
        return;
    }
    // The index has names and descriptions only.
    let index = fx.eff.secret_index();
    assert_eq!(index.len(), 2);
    assert_eq!(index[1].name, "TEST_TOKEN");
    assert!(!format!("{index:?}").contains(SECRET));
    let cmd = "echo \"raw=$TEST_TOKEN\"; printf %s \"$TEST_TOKEN\" | base64 -w0; echo";
    let eff = Arc::clone(&fx.eff);
    let ws = fx.ws.clone();
    let call = tokio::spawn(async move {
        eff.call(exec(&ws, cmd, SandboxProfile::WorktreeRwNetDisabled, &["TEST_TOKEN"])).await
    });
    let seen = answer_next(&fx.broker, true, Some(ApprovalAnswer::Once)).await;
    assert_eq!(seen.operation.as_deref(), Some("use secret"));
    assert!(seen.target.contains("TEST_TOKEN"));
    let resp = call.await.unwrap();
    let out = stdout_of(&resp);
    assert_eq!(exit_of(&resp), Some(0), "{resp:?}");
    assert!(out.contains("[REDACTED]"), "{out}");
    assert!(!out.contains(SECRET) && !out.contains(&b64(SECRET)), "{out}");
    // Not in the audit log either, nor in what the broker showed.
    let audit = std::fs::read_to_string(fx.dirs.audit_path()).unwrap();
    assert!(!audit.contains(SECRET) && !audit.contains(&b64(SECRET)));
    let shown = format!("{:?}", fx.notices.lock().unwrap());
    assert!(!shown.contains(SECRET) && !shown.contains(&b64(SECRET)));
    // Without naming it, the variable is absent.
    let resp = fx
        .eff
        .call(confined(&fx.ws, "echo \"set:${TEST_TOKEN:-no}\""))
        .await;
    assert!(stdout_of(&resp).contains("set:no"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unknown_secret_is_refused_and_provider_keys_come_from_the_file() {
    let fx = fx(LONG, secret_setup);
    let resp = fx
        .eff
        .call(exec(&fx.ws, "echo hi", SandboxProfile::WorktreeRwNetDisabled, &["NOPE"]))
        .await;
    let (code, message) = error_of(&resp).expect("refused");
    assert_eq!(code, EffectErrorCode::DeniedByGuard);
    assert!(message.contains("unknown secret"), "{message}");
    let keys = fx.eff.provider_keys(&["anthropic", "synthetic"]);
    assert_eq!(keys, vec![("synthetic".to_string(), "syn-key-0123456789abcdef".to_string())]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_policy_approval_the_user_gave_unlocks_the_engine_question_once() {
    // Untrusted content: the daemon's policy asked, the user approved; the engine (marked
    // untrusted) would ask about the unconfined command too, but the approval id travels with
    // the command, so it is one prompt, not two.
    let fx = fx(Duration::from_millis(500), dangerzone_setup);
    let cmd = "echo approved-once";
    let broker = Arc::clone(&fx.broker);
    let asker = std::thread::spawn(move || {
        let req = agd_core::policy::PolicyRequest {
            principal: agd_core::policy::Principal::Continuum,
            taint: TaintLevel::UntrustedExternal,
            tool: "bash".into(),
            category: agd_core::policy::ActionCategory::HostShell,
            target: cmd.into(),
        };
        use crate::engine::ApprovalHandler;
        broker.decide_with_id(
            &req,
            &agd_core::policy::PolicyVerdict::Ask {
                lane: agd_core::schema::AttentionLane::Now,
                reason: "untrusted".into(),
            },
        )
    });
    let seen = answer_next(&fx.broker, true, None).await;
    let (_, id) = asker.join().unwrap();
    let id = id.unwrap();
    assert_eq!(id, seen.id);
    let mut req = exec(&fx.ws, cmd, SandboxProfile::HostFull, &[]);
    if let EffectRequest::Exec { approval, .. } = &mut req {
        *approval = Some(id.clone());
    }
    let r = with_taint(TaintLevel::UntrustedExternal, fx.eff.call(req.clone())).await;
    assert_eq!(exit_of(&r), Some(0), "{r:?}");
    assert!(stdout_of(&r).contains("approved-once"));
    // Single use: the same id does not unlock a second run.
    let r = with_taint(TaintLevel::UntrustedExternal, fx.eff.call(req)).await;
    assert!(error_of(&r).unwrap().1.contains("nobody answered"), "{r:?}");
    // An id that was never approved unlocks nothing.
    let mut forged = exec(&fx.ws, cmd, SandboxProfile::HostFull, &[]);
    if let EffectRequest::Exec { approval, .. } = &mut forged {
        *approval = Some("apr-999999".into());
    }
    let r = with_taint(TaintLevel::UntrustedExternal, fx.eff.call(forged)).await;
    assert!(error_of(&r).unwrap().1.contains("nobody answered"), "{r:?}");
}

// ============================================================================
// Other folders: the agent follows the user to another project (local daemon, real sandbox)
// ============================================================================

mod other_folders {
    use agd_core::backend::InMemoryBackend;
    use agd_core::policy::Principal;
    use serde_json::json;

    use super::*;
    use crate::engine::{SharedBackend, ToolExecutionContext, ToolExecutor};
    use crate::tools::{BuiltInToolSuite, HIDDEN_PATHS_NOTE, TOOL_BASH, TOOL_FOLDER_OPEN, TOOL_FS_READ, TOOL_FS_WRITE};

    fn tool_ctx() -> ToolExecutionContext {
        ToolExecutionContext {
            principal: Principal::Continuum,
            taint: TaintLevel::TrustedUser,
            sandbox: None,
            tool_call_id: "tc".into(),
            approval: None,
        }
    }

    async fn call(
        suite: &BuiltInToolSuite<InMemoryBackend>,
        tool: &str,
        args: serde_json::Value,
    ) -> crate::engine::RawToolOutput {
        suite.execute(tool, args, &tool_ctx()).await.unwrap()
    }

    /// The failure that started this: the daemon runs in project A, the user asks about the
    /// sibling project B, and `ls ~/Code` showed only A.
    #[tokio::test]
    async fn the_mind_follows_the_user_to_a_sibling_folder() {
        let fx = fx(Duration::from_millis(300), |_, _| {});
        if !fx.sandbox() {
            eprintln!("skipping: no working bwrap");
            return;
        }
        let parent = fx.ws.parent().unwrap().to_path_buf();
        let b = parent.join("nathiasID");
        std::fs::create_dir_all(b.join(".git")).unwrap();
        std::fs::write(b.join("README.md"), "project B\n").unwrap();
        let secret_note = parent.join("elsewhere");
        std::fs::create_dir_all(&secret_note).unwrap();
        std::fs::write(fx.ws.join("notes.txt"), format!("see {}", secret_note.display())).unwrap();

        let backend = SharedBackend::new(InMemoryBackend::new());
        let suite = BuiltInToolSuite::new(&fx.ws, backend)
            .with_effector(fx.eff.clone())
            .with_project_id("p");

        // Before: the confined `ls <parent>` lists only the workspace, and the result says why.
        let out = call(&suite, TOOL_BASH, json!({"command": format!("ls {}/", parent.display())})).await;
        assert!(out.content.contains("ws") && !out.content.contains("nathiasID"), "{}", out.content);
        assert!(out.content.contains(HIDDEN_PATHS_NOTE), "{}", out.content);
        // The instructions say the same, in tier 1's list.
        let list = crate::folder_index::FolderIndexSource::new(fx.eff.clone()).render().unwrap_or_default();
        assert!(!list.contains("nathiasID"), "{list}");

        // The user types B's path; the mind opens it: no question.
        suite.note_user_text(&format!("what is in {}?", b.display()));
        let out = call(&suite, TOOL_FOLDER_OPEN, json!({"path": b.to_string_lossy()})).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("README.md"), "{}", out.content);
        assert_eq!(fx.requested(), 0, "the user named it: nothing was asked");
        let list = crate::folder_index::FolderIndexSource::new(fx.eff.clone()).render().unwrap();
        assert!(list.contains("nathiasID"), "{list}");

        // Now the listing shows B, a command in B works, a file tool reads there.
        let out = call(&suite, TOOL_BASH, json!({"command": format!("ls {}/", parent.display())})).await;
        assert!(out.content.contains("nathiasID"), "{}", out.content);
        let out = call(&suite, TOOL_BASH, json!({"command": "ls && cat README.md", "cwd": b.to_string_lossy()})).await;
        assert!(out.content.contains("project B"), "{}", out.content);
        assert!(!out.content.contains(HIDDEN_PATHS_NOTE), "{}", out.content);
        let out = call(&suite, TOOL_FS_READ, json!({"path": b.join("README.md").to_string_lossy()})).await;
        assert!(!out.is_error && out.content.contains("project B"), "{}", out.content);

        // A write in B is allowed in auto and lands; so does one made by a command in B; .git
        // is protected for commands.
        let out = call(
            &suite,
            TOOL_FS_WRITE,
            json!({"path": b.join("new.txt").to_string_lossy(), "content": "written\n"}),
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(std::fs::read_to_string(b.join("new.txt")).unwrap(), "written\n");
        let out = call(&suite, TOOL_BASH, json!({"command": "echo hi > made.txt", "cwd": b.to_string_lossy()})).await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(std::fs::read_to_string(b.join("made.txt")).unwrap(), "hi\n");
        let out = call(&suite, TOOL_BASH, json!({"command": "echo x > .git/evil", "cwd": b.to_string_lossy()})).await;
        assert!(out.is_error && !b.join(".git/evil").exists(), "{}", out.content);
        assert_eq!(fx.requested(), 0);

        // A path that only a file mentioned is not user-named: the user is asked (nobody is
        // there to answer, so it fails), and nothing opens.
        let out = call(&suite, TOOL_FOLDER_OPEN, json!({"path": secret_note.to_string_lossy()})).await;
        assert!(out.is_error && out.content.contains("nobody answered"), "{}", out.content);
        assert_eq!(fx.requested(), 1);
        // The credential places are refused outright.
        let out = call(&suite, TOOL_FOLDER_OPEN, json!({"path": "~/.ssh"})).await;
        assert!(out.is_error, "{}", out.content);
        let out = call(&suite, TOOL_FOLDER_OPEN, json!({"path": "/"})).await;
        assert!(out.is_error && out.content.contains("root directory"), "{}", out.content);
        assert_eq!(fx.requested(), 1);
    }
}

// ============================================================================
// Implicit opening: the user named a folder, the mind did not call folder_open
// ============================================================================

mod implicit_opening {
    use agd_core::backend::InMemoryBackend;
    use agd_core::policy::Principal;
    use serde_json::json;

    use super::*;
    use crate::engine::{RawToolOutput, SharedBackend, ToolExecutionContext, ToolExecutor};
    use crate::tools::{BuiltInToolSuite, TOOL_BASH, TOOL_FS_READ, TOOL_SEARCH_CODE};

    const RAN_CONFINED: &str = "so needs: unconfined was not required";

    struct World {
        fx: Fx,
        suite: BuiltInToolSuite<InMemoryBackend>,
        b: PathBuf,
        notices: Arc<Mutex<Vec<String>>>,
    }

    impl World {
        fn new(timeout: Duration, setup: impl FnOnce(&Dirs, &agd_proto::effect::HostInfo)) -> Option<Self> {
            let fx = fx(timeout, setup);
            if !fx.sandbox() {
                eprintln!("skipping: no working bwrap");
                return None;
            }
            let parent = fx.ws.parent().unwrap().to_path_buf();
            let b = parent.join("projB");
            std::fs::create_dir_all(b.join("my proj")).unwrap();
            std::fs::create_dir_all(b.join(".git")).unwrap();
            std::fs::write(b.join("README.md"), "project B\n").unwrap();
            std::fs::write(b.join("file"), "a plain file\n").unwrap();
            std::fs::write(b.join("my proj/inner.txt"), "inner\n").unwrap();
            let notices: Arc<Mutex<Vec<String>>> = Arc::default();
            let sink = Arc::clone(&notices);
            let suite = BuiltInToolSuite::new(&fx.ws, SharedBackend::new(InMemoryBackend::new()))
                .with_effector(fx.eff.clone())
                .with_project_id("p")
                .with_notice_sink(Arc::new(move |t: &str| sink.lock().unwrap().push(t.to_string())));
            Some(Self { fx, suite, b, notices })
        }

        async fn call(&self, tool: &str, args: serde_json::Value) -> RawToolOutput {
            self.call_as(tool, args, TaintLevel::TrustedUser).await
        }

        async fn call_as(&self, tool: &str, args: serde_json::Value, taint: TaintLevel) -> RawToolOutput {
            let ctx = ToolExecutionContext {
                principal: Principal::Continuum,
                taint,
                sandbox: None,
                tool_call_id: "tc".into(),
                approval: None,
            };
            self.suite.execute(tool, args, &ctx).await.unwrap()
        }

        fn type_text(&self, text: &str) {
            self.suite.note_user_text(text);
        }

        fn opened(&self) -> Vec<String> {
            self.fx.eff.opened_folders().into_iter().map(|f| f.path).collect()
        }

        fn b_is_open(&self) -> bool {
            self.opened().iter().any(|p| Path::new(p) == self.b)
        }

        fn notices(&self) -> Vec<String> {
            self.notices.lock().unwrap().clone()
        }
    }

    /// The transcript that started this: the daemon is in project A, the user typed the path of
    /// sibling B, and the cheap model ran `bash ls -la B` with `needs: unconfined` without ever
    /// calling folder_open. Nothing is asked, nothing runs unconfined, B is listed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn bash_ls_with_needs_unconfined_on_a_named_sibling_runs_confined_without_a_question() {
        let Some(w) = World::new(Duration::from_millis(300), |_, _| {}) else {
            return;
        };
        let b = w.b.display().to_string();
        w.type_text(&format!("Look at the project in {b} and tell me which files it has."));
        let out = w
            .call(TOOL_BASH, json!({"command": format!("ls -la {b}"), "needs": "unconfined"}))
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(w.fx.requested(), 0, "nothing was asked: {}", out.content);
        assert!(out.content.contains("README.md") && out.content.contains("my proj"), "{}", out.content);
        assert!(
            out.content.contains(&format!(
                "ran confined: {b} is open, so needs: unconfined was not required"
            )),
            "{}",
            out.content
        );
        assert_eq!(
            w.notices(),
            [format!("opened {b} for this work (you named it); /folder close {b} to undo")]
        );
        assert!(w.b_is_open(), "{:?}", w.opened());
        // Tier 1 lists it on the next call.
        let list = crate::folder_index::FolderIndexSource::new(w.fx.eff.clone()).render().unwrap();
        assert!(list.contains(&format!("- {b}")), "{list}");
        // Asked again for the same command, the normal question is raised (nobody answers).
        let again = w
            .call(TOOL_BASH, json!({"command": format!("ls -la {b}"), "needs": "unconfined"}))
            .await;
        assert!(again.is_error && again.content.contains("nobody answered"), "{}", again.content);
        assert_eq!(w.fx.requested(), 1);
        // Opening it once is announced once.
        assert_eq!(w.notices().len(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn fs_read_and_search_code_in_a_named_folder_need_no_folder_open() {
        let Some(w) = World::new(Duration::from_millis(300), |_, _| {}) else {
            return;
        };
        let b = w.b.display().to_string();
        w.type_text(&format!("what is in {b}?"));
        let out = w.call(TOOL_FS_READ, json!({"path": format!("{b}/README.md")})).await;
        assert!(!out.is_error && out.content.contains("project B"), "{}", out.content);
        assert_eq!(w.fx.requested(), 0);
        assert!(w.b_is_open());
        assert_eq!(w.notices().len(), 1);
        // A second tool in the same folder: no second notice.
        let out = w.call(TOOL_SEARCH_CODE, json!({"pattern": "inner", "path": b.clone()})).await;
        assert!(out.content.contains("inner"), "{}", out.content);
        assert_eq!(w.notices().len(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn bash_with_cwd_in_a_named_folder_and_cd_into_it_work_and_can_write_there() {
        let Some(w) = World::new(Duration::from_millis(300), |_, _| {}) else {
            return;
        };
        let b = w.b.display().to_string();
        w.type_text(&format!("work in {b}"));
        let out = w.call(TOOL_BASH, json!({"command": "ls", "cwd": b.clone()})).await;
        assert!(!out.is_error && out.content.contains("README.md"), "{}", out.content);
        assert_eq!(w.fx.requested(), 0);
        assert!(w.b_is_open());

        // `cd B && ls` from the workspace, asking for unconfined: confined, in B (writable).
        let out = w
            .call(
                TOOL_BASH,
                json!({"command": format!("cd {b} && echo hi > made.txt && ls"), "needs": "unconfined"}),
            )
            .await;
        assert!(!out.is_error && out.content.contains("made.txt"), "{}", out.content);
        assert!(out.content.contains(RAN_CONFINED), "{}", out.content);
        assert_eq!(std::fs::read_to_string(w.b.join("made.txt")).unwrap(), "hi\n");
        assert_eq!(w.fx.requested(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_quoted_path_with_spaces_inside_a_named_folder_is_read_as_one_path() {
        let Some(w) = World::new(Duration::from_millis(300), |_, _| {}) else {
            return;
        };
        let b = w.b.display().to_string();
        w.type_text(&format!("look at {b}"));
        let out = w
            .call(
                TOOL_BASH,
                json!({"command": format!("cat \"{b}/my proj/inner.txt\""), "needs": "unconfined"}),
            )
            .await;
        assert!(!out.is_error && out.content.contains("inner"), "{}", out.content);
        assert!(out.content.contains(RAN_CONFINED), "{}", out.content);
        assert_eq!(w.fx.requested(), 0);
    }

    /// Only the user's own typed text opens anything: a path that only a file or a command's
    /// output mentioned still asks, and `needs: unconfined` outside what the user named asks.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn what_the_user_did_not_type_still_asks() {
        let Some(w) = World::new(Duration::from_millis(300), |_, _| {}) else {
            return;
        };
        let b = w.b.display().to_string();
        let elsewhere = w.fx.ws.parent().unwrap().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(w.fx.ws.join("notes.txt"), format!("see {b}")).unwrap();
        // A tool result mentions B (nobody typed it).
        let out = w.call(TOOL_BASH, json!({"command": "cat notes.txt"})).await;
        assert!(out.content.contains(&b), "{}", out.content);
        let out = w.call(TOOL_FS_READ, json!({"path": format!("{b}/README.md")})).await;
        assert!(out.is_error, "{}", out.content);
        assert!(!w.b_is_open());
        assert!(w.notices().is_empty());
        let out = w
            .call(TOOL_BASH, json!({"command": format!("ls {b}"), "needs": "unconfined"}))
            .await;
        assert!(out.is_error && out.content.contains("nobody answered"), "{}", out.content);
        assert!(w.fx.requested() >= 2);
        // The user types B; a path outside it, with needs unconfined, still asks and is not run
        // confined instead.
        w.type_text(&format!("look at {b}"));
        let before = w.fx.requested();
        let out = w
            .call(
                TOOL_BASH,
                json!({"command": format!("ls {b} {}", elsewhere.display()), "needs": "unconfined"}),
            )
            .await;
        assert!(out.is_error && out.content.contains("nobody answered"), "{}", out.content);
        assert!(!out.content.contains(RAN_CONFINED));
        assert_eq!(w.fx.requested(), before + 1);
        // A sibling of B that shares a name prefix is not below it.
        let out = w.call(TOOL_FS_READ, json!({"path": format!("{b}-other/x")})).await;
        assert!(out.is_error);
        assert!(!w.opened().iter().any(|p| p.ends_with("projB-other")));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_typed_file_path_opens_no_folder_and_the_read_asks_as_before() {
        let Some(w) = World::new(Duration::from_millis(300), |_, _| {}) else {
            return;
        };
        let file = w.b.join("file");
        w.type_text(&format!("read {}", file.display()));
        let out = w.call(TOOL_FS_READ, json!({"path": file.to_string_lossy()})).await;
        assert!(out.is_error && out.content.contains("nobody answered"), "{}", out.content);
        assert_eq!(w.fx.requested(), 1, "the read asked");
        assert!(!w.b_is_open() && w.opened().is_empty());
        assert!(w.notices().is_empty());
        // The folder around it is not covered either.
        let out = w
            .call(TOOL_FS_READ, json!({"path": w.b.join("README.md").to_string_lossy()}))
            .await;
        assert!(out.is_error);
        assert!(w.opened().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn typing_the_home_directory_or_a_system_directory_opens_nothing() {
        let Some(w) = World::new(Duration::from_millis(300), |_, _| {}) else {
            return;
        };
        let home = w.fx.eff.host().unwrap().home;
        w.type_text(&format!("look at ~ and {home} and /etc and /usr/share and /"));
        let out = w.call(TOOL_FS_READ, json!({"path": "/etc/hostname"})).await;
        let _ = out;
        let out = w.call(TOOL_BASH, json!({"command": "ls /etc ~ /usr/share /", "needs": "unconfined"})).await;
        assert!(out.is_error && out.content.contains("nobody answered"), "{}", out.content);
        assert!(w.opened().is_empty(), "{:?}", w.opened());
        assert!(w.notices().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn in_dangerzone_the_command_runs_as_asked() {
        let Some(w) = World::new(Duration::from_millis(300), dangerzone_setup) else {
            return;
        };
        let b = w.b.display().to_string();
        w.type_text(&format!("look at {b}"));
        let out = w
            .call(TOOL_BASH, json!({"command": format!("ls {b}"), "needs": "unconfined"}))
            .await;
        assert!(!out.is_error && out.content.contains("README.md"), "{}", out.content);
        assert!(!out.content.contains("ran confined"), "{}", out.content);
        assert_eq!(w.fx.requested(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn in_readonly_the_implicitly_opened_folder_is_readonly() {
        let Some(w) = World::new(Duration::from_millis(300), |dirs, info| {
            std::fs::create_dir_all(&dirs.config).unwrap();
            let mut e = Engine::open(dirs.clone(), info.clone()).unwrap();
            e.set_mode(&agd_permissions::Scope::System, agd_permissions::Mode::Readonly).unwrap();
        }) else {
            return;
        };
        let b = w.b.display().to_string();
        w.type_text(&format!("look at {b}"));
        let out = w.call(TOOL_BASH, json!({"command": format!("ls {b}")})).await;
        assert!(!out.is_error && out.content.contains("README.md"), "{}", out.content);
        let entry = w.fx.eff.opened_folders().into_iter().find(|f| Path::new(&f.path) == w.b).unwrap();
        assert_eq!(entry.mode, "readonly");
        let out = w.call(TOOL_BASH, json!({"command": format!("echo x > {b}/new.txt")})).await;
        assert!(out.is_error && !w.b.join("new.txt").exists(), "{}", out.content);
    }

    /// Under an untrusted context the existing `folder_open` rule applies unchanged: a path the
    /// user typed opens (the typed path is the user's own say-so, whatever the context holds).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn under_untrusted_content_a_typed_folder_still_opens_as_folder_open_would() {
        let Some(w) = World::new(Duration::from_millis(300), |_, _| {}) else {
            return;
        };
        let b = w.b.display().to_string();
        w.type_text(&format!("look at {b}"));
        let out = w
            .call_as(TOOL_BASH, json!({"command": format!("ls {b}")}), TaintLevel::UntrustedExternal)
            .await;
        assert!(!out.is_error && out.content.contains("README.md"), "{}", out.content);
        assert!(w.b_is_open());
        assert_eq!(w.fx.requested(), 0);
    }

    /// `/folder close` undoes it for good: what the user typed earlier does not reopen it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_folder_the_user_closed_is_not_opened_again_by_what_they_typed_before() {
        let Some(w) = World::new(Duration::from_millis(300), |_, _| {}) else {
            return;
        };
        let b = w.b.display().to_string();
        w.type_text(&format!("look at {b}"));
        w.call(TOOL_BASH, json!({"command": format!("ls {b}")})).await;
        assert!(w.b_is_open());
        assert!(lock_engine(&w.fx).close_folder(&w.b).unwrap());
        assert!(!w.b_is_open());
        let out = w.call(TOOL_FS_READ, json!({"path": format!("{b}/README.md")})).await;
        assert!(out.is_error, "{}", out.content);
        assert!(!w.b_is_open());
        // Typing it again is a new say-so.
        w.type_text(&format!("again {b}"));
        let out = w.call(TOOL_FS_READ, json!({"path": format!("{b}/README.md")})).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(w.b_is_open());
    }

    fn lock_engine(fx: &Fx) -> std::sync::MutexGuard<'_, Engine> {
        fx.eff.engine().lock().unwrap()
    }
}
