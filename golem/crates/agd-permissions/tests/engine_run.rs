//! End to end through the engine and the real effector (bwrap where available): the decision's
//! plan is what runs; secrets are injected and scrubbed; writes are journalled; searches are
//! filtered.

mod common;

use agd_effector::{Host, probe_sandbox_capabilities};
use agd_permissions::{Action, Config, Decision, Engine, Mode, Rule, RuleDecision, SandboxKind};
use agd_proto::effect::{EffectRequest, EffectResponse, FileContent};
use common::*;

fn host_for(fx: &Fx) -> Option<Host> {
    let caps = probe_sandbox_capabilities();
    if !caps.bwrap_available {
        eprintln!("skipping: no working bwrap");
        return None;
    }
    Some(Host::with_capabilities(&fx.ws, caps))
}

async fn run(e: &mut Engine, host: &Host, req: &EffectRequest) -> EffectResponse {
    match e.decide(req) {
        Decision::Allow(a) => e.prepare(req, &a).run(host, 1).await,
        other => panic!("expected Allow, got {other:?}"),
    }
}

fn out(resp: &EffectResponse) -> (Option<i32>, String, String) {
    match resp {
        EffectResponse::Exec {
            exit_code,
            stdout,
            stderr,
            ..
        } => {
            let t = |c: &FileContent| String::from_utf8_lossy(&c.to_bytes().unwrap()).into_owned();
            (*exit_code, t(stdout), t(stderr))
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn readonly_mode_command_cannot_write_and_says_why() {
    let fx = fixture();
    let Some(host) = host_for(&fx) else { return };
    std::fs::write(fx.ws.join("a.txt"), "keep").unwrap();
    let mut e = fx.engine(mode_cfg(Mode::Readonly));
    let (code, o, _) = out(&run(&mut e, &host, &bash(&fx, "cat a.txt")).await);
    assert_eq!((code, o.as_str()), (Some(0), "keep"));
    let (code, _, err) = out(&run(&mut e, &host, &bash(&fx, "touch new.txt")).await);
    assert_ne!(code, Some(0));
    assert!(err.contains("readonly mode"), "{err}");
    assert!(!fx.ws.join("new.txt").exists());
}

#[tokio::test]
async fn auto_mode_writes_files_not_git_and_recognised_git_commands_can() {
    let fx = fixture();
    let Some(host) = host_for(&fx) else { return };
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(&fx.ws)
            .output()
    };
    if !git(&["init", "-q"]).is_ok_and(|o| o.status.success()) {
        eprintln!("skipping: no git");
        return;
    }
    git(&["config", "user.email", "t@example.com"]).unwrap();
    git(&["config", "user.name", "T"]).unwrap();
    let mut e = fx.engine(mode_cfg(Mode::Auto));
    let (code, _, _) = out(&run(&mut e, &host, &bash(&fx, "echo hi > f.txt")).await);
    assert_eq!(code, Some(0));
    let (code, _, err) = out(&run(&mut e, &host, &bash(&fx, "echo x > .git/evil")).await);
    assert_ne!(code, Some(0));
    assert!(err.contains(".git is read-only"), "{err}");
    assert!(!fx.ws.join(".git/evil").exists());
    let (code, _, err) = out(&run(
        &mut e,
        &host,
        &bash(&fx, "git add -A && git commit -qm first"),
    )
    .await);
    assert_eq!(code, Some(0), "{err}");
    let log = git(&["log", "--oneline"]).unwrap();
    assert!(String::from_utf8_lossy(&log.stdout).contains("first"));
    // A mixed command is asked about (it used to fail on the read-only .git); yes runs it with
    // .git writable.
    let req = bash(
        &fx,
        "touch g.txt && git add -A && git commit -qm second && sh -c true",
    );
    let Decision::Ask(q) = e.decide(&req) else {
        panic!("a mixed git write must ask")
    };
    assert!(
        q.why
            .contains("writes git history together with other commands")
    );
    assert!(q.plan.as_ref().unwrap().git_writable);
    let (_, d) = e
        .apply_answer(q.id, agd_permissions::Answer::YesOnce)
        .unwrap();
    let Decision::Allow(a) = d else {
        panic!("{d:?}")
    };
    let resp = e.prepare(&req, &a).run(&host, 2).await;
    let (code, _, err) = out(&resp);
    assert_eq!(code, Some(0), "{err}");
    let log = git(&["log", "--oneline"]).unwrap();
    assert!(String::from_utf8_lossy(&log.stdout).contains("second"));
}

#[tokio::test]
async fn confined_commands_do_not_see_the_home_directory() {
    let fx = fixture();
    let Some(host) = host_for(&fx) else { return };
    std::fs::write(fx.home.join("private.txt"), "mine").unwrap();
    let mut e = fx.engine(mode_cfg(Mode::Auto));
    let (code, o, _) = out(&run(
        &mut e,
        &host,
        &bash(
            &fx,
            &format!("cat {}", fx.home.join("private.txt").display()),
        ),
    )
    .await);
    assert_ne!(code, Some(0), "{o}");
    assert!(!o.contains("mine"));
}

#[tokio::test]
async fn secrets_are_injected_and_every_encoding_is_scrubbed_from_output() {
    let fx = fixture();
    let Some(host) = host_for(&fx) else { return };
    let value = "tok_Zq9/Xw+7Lm2pRs4tUv6yBa";
    // Auto + a rule that binds the secret to the command: confined run, scrubbed output.
    let mut e = fx.engine(Config {
        rules: vec![Rule::new(Action::Secret, "API_TOKEN", RuleDecision::Allow).for_command("*")],
        ..Config::default()
    });
    e.add_secret("API_TOKEN", value, "api", None).unwrap();
    let cmd = r#"echo "plain:$API_TOKEN"; printf %s "$API_TOKEN" | base64; printf %s "$API_TOKEN" | od -An -tx1 | tr -d ' \n'; echo; echo "name:API_TOKEN set:${API_TOKEN:+yes}""#;
    let req = bash(&fx, cmd);
    let op = agd_permissions::Operation::from_request(&req).with_secrets(vec!["API_TOKEN".into()]);
    let Decision::Allow(a) = e.decide_op(&op) else {
        panic!()
    };
    let resp = e.prepare(&req, &a).run(&host, 1).await;
    let (code, stdout, stderr) = out(&resp);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains("plain:[REDACTED]"), "{stdout}");
    assert!(
        stdout.contains("set:yes"),
        "the command did receive the variable: {stdout}"
    );
    let b64 = {
        let o = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("printf %s '{value}' | base64"))
            .output()
            .unwrap();
        String::from_utf8(o.stdout).unwrap().trim().to_string()
    };
    assert!(
        !stdout.contains(value) && !stdout.contains(&b64),
        "{stdout}"
    );
    let hex: String = value.bytes().map(|b| format!("{b:02x}")).collect();
    assert!(!stdout.contains(&hex), "{stdout}");
    assert!(stdout.matches("[REDACTED]").count() >= 3, "{stdout}");

    // Without the secret in the request the variable is absent.
    let req = bash(&fx, "echo \"set:${API_TOKEN:-no}\"");
    let (_, stdout, _) = out(&run(&mut e, &host, &req).await);
    assert!(stdout.contains("set:no"), "{stdout}");
}

#[tokio::test]
async fn dangerzone_runs_unconfined_with_secrets_scrubbing_and_audit_still_active() {
    let fx = fixture();
    let Some(host) = host_for(&fx) else { return };
    let value = "dz-secret-value-0123456789";
    let log = fx.base.join("audit.log");
    let mut e = fx
        .engine(mode_cfg(Mode::Dangerzone))
        .with_audit(agd_permissions::audit::AuditLog::new(log.clone()));
    e.add_secret("DZ_KEY", value, "", None).unwrap();
    std::fs::write(fx.home.join("outside-note"), "visible").unwrap();
    let req = bash(
        &fx,
        &format!(
            "echo $DZ_KEY; cat {}",
            fx.home.join("outside-note").display()
        ),
    );
    let op = agd_permissions::Operation::from_request(&req).with_secrets(vec!["DZ_KEY".into()]);
    let Decision::Allow(a) = e.decide_op(&op) else {
        panic!()
    };
    assert_eq!(
        a.plan.as_ref().unwrap().confinement,
        agd_permissions::Confinement::Unconfined
    );
    let (code, stdout, _) = out(&e.prepare(&req, &a).run(&host, 1).await);
    assert_eq!(code, Some(0));
    assert!(
        stdout.contains("visible"),
        "unconfined: the home is visible: {stdout}"
    );
    assert!(
        stdout.contains("[REDACTED]") && !stdout.contains(value),
        "{stdout}"
    );
    let audit = std::fs::read_to_string(&log).unwrap();
    assert!(audit.contains("exec\tallow\tmode: dangerzone"), "{audit}");
    assert!(audit.contains("[secrets: DZ_KEY]") && !audit.contains(value));
}

#[tokio::test]
async fn confined_net_plan_runs_with_network_interfaces() {
    let fx = fixture();
    let Some(host) = host_for(&fx) else { return };
    let mut e = fx.engine(Config {
        rules: vec![
            Rule::new(Action::Exec, "tail*", RuleDecision::Allow)
                .with_sandbox(SandboxKind::ConfinedNet),
            Rule::new(Action::Exec, "wc*", RuleDecision::Allow)
                .with_sandbox(SandboxKind::ConfinedNet),
        ],
        ..Config::default()
    });
    let req = exec_with(
        &fx,
        "tail -n +3 /proc/net/dev | wc -l",
        agd_proto::effect::SandboxProfile::ReadOnly,
        confined(&fx),
        None,
    );
    let (code, stdout, stderr) = out(&run(&mut e, &host, &req).await);
    assert_eq!(code, Some(0), "{stderr}");
    let host_ifaces = std::fs::read_to_string("/proc/net/dev")
        .unwrap()
        .lines()
        .count()
        - 2;
    assert_eq!(stdout.trim().parse::<usize>().unwrap(), host_ifaces);
    // And the same command with the network off sees only loopback.
    let req = bash(&fx, "tail -n +3 /proc/net/dev | wc -l");
    let (_, stdout, _) = out(&run(&mut e, &host, &req).await);
    assert_eq!(stdout.trim(), "1");
}

#[tokio::test]
async fn writes_are_journalled_before_they_happen_and_undo_restores_them() {
    let fx = fixture();
    let Some(host) = host_for(&fx) else { return };
    let jdir = fx.base.join("state/undo");
    let mut e = fx
        .engine(Config::default())
        .with_journal(agd_permissions::journal::Journal::new(jdir));
    let path = fx.ws.join("doc.txt");
    let w = |text: &str| EffectRequest::FsWrite {
        path: path.to_string_lossy().into_owned(),
        content: FileContent::Utf8(text.into()),
        create_dirs: false,
        expect: agd_proto::effect::WriteExpectation::Any,
        approval: None,
    };
    for text in ["one", "two"] {
        let resp = run(&mut e, &host, &w(text)).await;
        assert!(matches!(resp, EffectResponse::Written { .. }), "{resp:?}");
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
    let list = e.journal().list().unwrap();
    assert_eq!(list.len(), 2);
    assert!(!list[1].existed && list[0].existed);
    e.journal().restore_last().unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "one");
    // Undo is undoable: the next restore puts "two" back, and the one after goes to "one" again.
    e.journal().restore_last().unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
    e.journal().restore_last().unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "one");
    let first = e.journal().list().unwrap().pop().unwrap();
    assert!(!first.existed);
    e.journal().restore(first.id).unwrap();
    assert!(!path.exists());
}

#[tokio::test]
async fn a_write_that_cannot_be_journalled_is_refused() {
    let fx = fixture();
    let Some(host) = host_for(&fx) else { return };
    // The journal directory is a regular file: nothing can be recorded.
    let blocker = fx.base.join("blocker");
    std::fs::write(&blocker, "x").unwrap();
    let mut e = fx
        .engine(Config::default())
        .with_journal(agd_permissions::journal::Journal::new(blocker.join("undo")));
    let req = write(&fx.ws_str("new.txt"), None);
    let resp = run(&mut e, &host, &req).await;
    assert!(matches!(resp, EffectResponse::Error { .. }), "{resp:?}");
    assert!(!fx.ws.join("new.txt").exists());
}

#[tokio::test]
async fn search_hits_in_protected_files_are_dropped() {
    let mut fx = fixture();
    fx.host.workspace_root = fx.home.to_string_lossy().into_owned();
    let Some(host) = host_for(&fx) else { return };
    std::fs::create_dir_all(fx.home.join(".ssh")).unwrap();
    std::fs::write(fx.home.join(".ssh/id_rsa"), "needle private key").unwrap();
    std::fs::write(fx.home.join(".env"), "needle=1").unwrap();
    std::fs::write(fx.home.join("notes.txt"), "needle in notes").unwrap();
    std::fs::create_dir_all(&fx.dirs.config).unwrap();
    std::fs::write(fx.dirs.secrets_path(), "needle = secret").unwrap();
    let mut e = fx.engine(Config::default());
    let req = EffectRequest::Search {
        dir: fx.home.to_string_lossy().into_owned(),
        pattern: "needle".into(),
        max_matches: 50,
    };
    let resp = run(&mut e, &host, &req).await;
    let EffectResponse::Search { matches, .. } = resp else {
        panic!("{resp:?}")
    };
    let files: Vec<_> = matches.iter().map(|m| m.path.clone()).collect();
    assert!(files.iter().any(|p| p.ends_with("notes.txt")), "{files:?}");
    assert!(
        !files
            .iter()
            .any(|p| p.contains(".ssh") || p.ends_with(".env") || p.contains("secrets.toml")),
        "{files:?}"
    );
}

#[tokio::test]
async fn output_cut_by_the_size_cap_loses_a_trailing_secret_fragment() {
    let fx = fixture();
    let Some(host) = host_for(&fx) else { return };
    let value = "capcut-secret-value-0123456789";
    let mut e = fx.engine(mode_cfg(Mode::Dangerzone));
    e.add_secret("CAP_KEY", value, "", None).unwrap();
    // 12 bytes of padding, then the secret; the cap falls 9 bytes into the secret.
    let mut req = bash(&fx, &format!("printf 'xxxxxxxxxxx '; printf %s '{value}'"));
    if let EffectRequest::Exec {
        max_output_bytes, ..
    } = &mut req
    {
        *max_output_bytes = 12 + 9;
    }
    let resp = run(&mut e, &host, &req).await;
    let EffectResponse::Exec { truncated, .. } = &resp else {
        panic!("{resp:?}")
    };
    assert!(*truncated, "the cap must have cut the output");
    let (_, stdout, _) = out(&resp);
    assert_eq!(
        stdout, "xxxxxxxxxxx ",
        "no prefix of the secret is left: {stdout:?}"
    );
}
