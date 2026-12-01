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
