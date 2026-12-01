//! One test per row of the decision table (spec section 6), plus the security properties.

use std::os::unix::fs::symlink;

use agd_proto::effect::{
    EffectRequest, FileContent, HostInfo, SandboxCapabilities, SandboxOpts, SandboxProfile,
    WriteExpectation,
};

use super::*;

struct Fixture {
    _tmp: tempfile::TempDir,
    ws: PathBuf,
    home: PathBuf,
    cfg_dir: PathBuf,
    outside: PathBuf,
    host: HostInfo,
}

fn caps(bwrap: bool) -> SandboxCapabilities {
    SandboxCapabilities {
        bwrap_path: None,
        bwrap_available: bwrap,
        bwrap_error: (!bwrap).then(|| "test".to_string()),
        landlock_lsm_enabled: false,
        landlock_abi: None,
    }
}

fn fixture_with(bwrap: bool) -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(tmp.path()).unwrap();
    let ws = base.join("ws");
    let home = base.join("home");
    let cfg_dir = home.join(".config/golem");
    let outside = base.join("outside");
    for d in [&ws, &home, &outside, &ws.join("src")] {
        std::fs::create_dir_all(d).unwrap();
    }
    let host = HostInfo {
        host_id: "h".into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        home: home.to_string_lossy().into_owned(),
        workspace_root: ws.to_string_lossy().into_owned(),
        temp_dir: "/tmp".into(),
        sandbox: caps(bwrap),
        has_git: true,
        has_rg: false,
    };
    Fixture {
        _tmp: tmp,
        ws,
        home,
        cfg_dir,
        outside,
        host,
    }
}

fn fixture() -> Fixture {
    fixture_with(true)
}

impl Fixture {
    fn decide_with(&self, req: &EffectRequest, cfg: &GuardConfig, ap: &Approvals) -> Decision {
        let env = GuardEnv {
            host: &self.host,
            config: cfg,
            config_dir: &self.cfg_dir,
        };
        decide(req, &env, ap, &FsResolver)
    }

    fn decide(&self, req: &EffectRequest) -> Decision {
        self.decide_with(req, &GuardConfig::default(), &Approvals::default())
    }

    fn ws_str(&self, rel: &str) -> String {
        self.ws.join(rel).to_string_lossy().into_owned()
    }
}

fn stat(path: &str) -> EffectRequest {
    EffectRequest::FsStat { path: path.into() }
}

fn read(path: &str) -> EffectRequest {
    EffectRequest::FsRead {
        path: path.into(),
        max_bytes: 100,
        if_hash_differs: None,
    }
}

fn search(dir: &str) -> EffectRequest {
    EffectRequest::Search {
        dir: dir.into(),
        pattern: "x".into(),
        max_matches: 5,
    }
}

fn write(path: &str, approval: Option<&str>) -> EffectRequest {
    EffectRequest::FsWrite {
        path: path.into(),
        content: FileContent::Utf8("x".into()),
        create_dirs: true,
        expect: WriteExpectation::Any,
        approval: approval.map(str::to_string),
    }
}

fn exec_with(
    fx: &Fixture,
    command: &str,
    profile: SandboxProfile,
    opts: SandboxOpts,
    approval: Option<&str>,
) -> EffectRequest {
    EffectRequest::Exec {
        argv: vec!["/bin/sh".into(), "-c".into(), command.into()],
        cwd: fx.ws_str(""),
        stdin: None,
        env: vec![],
        timeout_ms: 1000,
        max_output_bytes: 1000,
        sandbox: profile,
        sandbox_opts: opts,
        approval: approval.map(str::to_string),
    }
}

fn confined(fx: &Fixture) -> SandboxOpts {
    SandboxOpts {
        worktree_dir: Some(fx.ws_str("")),
        ..SandboxOpts::default()
    }
}

fn is_ask(d: &Decision) -> bool {
    matches!(d, Decision::Ask(_))
}

fn is_deny(d: &Decision) -> bool {
    matches!(d, Decision::Deny(_))
}

// ---- table rows ------------------------------------------------------------

#[test]
fn row_stat_read_search_inside_root_allow() {
    let fx = fixture();
    std::fs::write(fx.ws.join("src/a.rs"), "x").unwrap();
    for req in [
        stat(&fx.ws_str("src/a.rs")),
        stat(&fx.ws_str("missing/new.rs")),
        read(&fx.ws_str("src/a.rs")),
        search(&fx.ws_str("src")),
        EffectRequest::FsRealpath {
            path: fx.ws_str("src"),
        },
    ] {
        assert_eq!(fx.decide(&req), Decision::Allow(Via::Policy), "{req:?}");
    }
}

#[test]
fn row_stat_read_search_outside_root_ask() {
    let fx = fixture();
    let o = fx.outside.join("f").to_string_lossy().into_owned();
    for req in [stat(&o), read(&o), search(&fx.outside.to_string_lossy())] {
        assert!(is_ask(&fx.decide(&req)), "{req:?}");
    }
}

#[test]
fn row_credential_paths_deny_for_every_operation() {
    let fx = fixture();
    let home = &fx.home;
    let paths = [
        home.join(".ssh/id_rsa"),
        home.join(".aws/credentials"),
        home.join(".gnupg"),
        home.join(".kube/config"),
        home.join(".netrc"),
        fx.ws.join(".env"),
        fx.ws.join("src/.env.local"),
        fx.cfg_dir.join("credentials.json"),
        fx.cfg_dir.join("guard.toml"),
    ];
    for p in paths {
        let p = p.to_string_lossy().into_owned();
        for req in [stat(&p), read(&p), search(&p), write(&p, None)] {
            assert!(is_deny(&fx.decide(&req)), "{req:?}");
        }
        let mut cfg = GuardConfig::default();
        cfg.exec = ExecMode::Trust;
        let mut ex = exec_with(
            &fx,
            "true",
            SandboxProfile::HostFull,
            SandboxOpts::default(),
            None,
        );
        if let EffectRequest::Exec { cwd, .. } = &mut ex {
            *cwd = p.clone();
        }
        assert!(
            is_deny(&fx.decide_with(&ex, &cfg, &Approvals::default())),
            "exec cwd {p}"
        );
    }
}

#[test]
fn row_fs_write_inside_root_allow_except_git() {
    let fx = fixture();
    assert_eq!(
        fx.decide(&write(&fx.ws_str("src/new/dir/a.rs"), None)),
        Decision::Allow(Via::Policy)
    );
}

#[test]
fn row_fs_write_under_git_or_outside_root_ask() {
    let fx = fixture();
    std::fs::create_dir_all(fx.ws.join(".git/hooks")).unwrap();
    assert!(is_ask(
        &fx.decide(&write(&fx.ws_str(".git/hooks/pre-commit"), None))
    ));
    assert!(is_ask(&fx.decide(&write(&fx.ws_str(".git"), None))));
    assert!(is_ask(
        &fx.decide(&write(&fx.ws_str("nested/.git/config"), None))
    ));
    let o = fx.outside.join("f").to_string_lossy().into_owned();
    assert!(is_ask(&fx.decide(&write(&o, None))));
}

#[test]
fn row_exec_sandboxed_no_network_workspace_confined_allow() {
    let fx = fixture();
    let req = exec_with(
        &fx,
        "cargo test",
        SandboxProfile::WorktreeRwNetDisabled,
        confined(&fx),
        None,
    );
    assert_eq!(fx.decide(&req), Decision::Allow(Via::Policy));
}

#[test]
fn row_exec_host_full_network_or_unavailable_sandbox_ask() {
    let fx = fixture();
    for profile in [
        SandboxProfile::HostFull,
        SandboxProfile::ReadOnly,
        SandboxProfile::NetDisabled,
    ] {
        let req = exec_with(&fx, "true", profile, confined(&fx), None);
        assert!(is_ask(&fx.decide(&req)), "{profile:?}");
    }
    let no_sandbox = fixture_with(false);
    let req = exec_with(
        &no_sandbox,
        "true",
        SandboxProfile::WorktreeRwNetDisabled,
        confined(&no_sandbox),
        None,
    );
    let d = no_sandbox.decide(&req);
    let Decision::Ask(q) = d else { panic!("{d:?}") };
    assert!(q.why.contains("no sandbox is available"), "{}", q.why);
}

#[test]
fn row_cancel_allow() {
    let fx = fixture();
    assert_eq!(
        fx.decide(&EffectRequest::Cancel { op_id: 7 }),
        Decision::Allow(Via::Policy)
    );
}

// ---- security properties ----------------------------------------------------

#[test]
fn symlink_inside_root_pointing_outside_is_outside() {
    let fx = fixture();
    symlink(&fx.outside, fx.ws.join("link")).unwrap();
    std::fs::write(fx.outside.join("secret.txt"), "s").unwrap();
    let through = fx.ws_str("link/secret.txt");
    assert!(is_ask(&fx.decide(&read(&through))));
    assert!(is_ask(&fx.decide(&write(&through, None))));
    // A not-yet-existing file under the linked directory resolves through the link too.
    assert!(is_ask(&fx.decide(&write(&fx.ws_str("link/new.txt"), None))));
    // A symlink to a credential path is denied, not merely asked about.
    std::fs::create_dir_all(fx.home.join(".ssh")).unwrap();
    symlink(fx.home.join(".ssh"), fx.ws.join("keys")).unwrap();
    assert!(is_deny(&fx.decide(&read(&fx.ws_str("keys/id_rsa")))));
    // An ancestor symlink to an in-root directory stays inside.
    symlink(fx.ws.join("src"), fx.ws.join("alias")).unwrap();
    assert!(fx.decide(&read(&fx.ws_str("alias/x.rs"))).is_allow());
}

#[test]
fn dotdot_and_relative_paths_are_never_trusted() {
    let fx = fixture();
    // Lexically inside, really outside once the symlink is followed.
    symlink(&fx.outside, fx.ws.join("link")).unwrap();
    let sneaky = format!("{}/link/../ws/src/a.rs", fx.ws.display());
    // `link/..` is the parent of the link target (base), then ws/src: inside after resolution.
    assert!(fx.decide(&read(&sneaky)).is_allow());
    let escape = format!("{}/src/../../outside/f", fx.ws.display());
    assert!(is_ask(&fx.decide(&read(&escape))));
    // `..` after the last existing component cannot be resolved.
    let unresolved = format!("{}/nope/../../outside/f", fx.ws.display());
    assert!(is_deny(&fx.decide(&read(&unresolved))));
    assert!(is_deny(&fx.decide(&read("relative/file"))));
    assert!(is_deny(&fx.decide(&read(""))));
    assert!(is_deny(&fx.decide(&read("/ws/a\0b"))));
}

#[test]
fn approval_id_golem_never_sent_unlocks_nothing() {
    let fx = fixture();
    let o = fx.outside.join("f").to_string_lossy().into_owned();
    let req = write(&o, Some("apr-000042"));
    assert!(is_ask(&fx.decide(&req)));
    let mut ap = Approvals::default();
    ap.remember("apr-000001", ActionCategory::WorktreeEdit, o.clone());
    assert!(is_ask(&fx.decide_with(&req, &GuardConfig::default(), &ap)));
    let exec = exec_with(
        &fx,
        "echo hi",
        SandboxProfile::HostFull,
        SandboxOpts::default(),
        Some("apr-000042"),
    );
    assert!(is_ask(&fx.decide(&exec)));
}

#[test]
fn remembered_approval_unlocks_exactly_its_own_target() {
    let fx = fixture();
    let git = fx.ws_str(".git/config");
    let other = fx.ws_str(".git/HEAD");
    let mut ap = Approvals::default();
    ap.remember("apr-1", ActionCategory::WorktreeEdit, git.clone());
    let cfg = GuardConfig::default();
    assert_eq!(
        fx.decide_with(&write(&git, Some("apr-1")), &cfg, &ap),
        Decision::Allow(Via::Approval("apr-1".into()))
    );
    // Same id, a different path: not unlocked.
    assert!(is_ask(&fx.decide_with(
        &write(&other, Some("apr-1")),
        &cfg,
        &ap
    )));
    // The right target without the id: not unlocked.
    assert!(is_ask(&fx.decide_with(&write(&git, None), &cfg, &ap)));
    // A lexically different spelling of the same path is accepted (normalised) ...
    let dotted = format!("{}/./.git/config", fx.ws.display());
    assert!(
        fx.decide_with(&write(&dotted, Some("apr-1")), &cfg, &ap)
            .is_allow()
    );
    // ... but the wrong category is not.
    let mut shell_only = Approvals::default();
    shell_only.remember("apr-2", ActionCategory::HostShell, git.clone());
    assert!(is_ask(&fx.decide_with(
        &write(&git, Some("apr-2")),
        &cfg,
        &shell_only
    )));

    // Commands: exactly the displayed command.
    let mut ap = Approvals::default();
    ap.remember("apr-3", ActionCategory::HostShell, "make deploy");
    let ok = exec_with(
        &fx,
        "make deploy",
        SandboxProfile::HostFull,
        SandboxOpts::default(),
        Some("apr-3"),
    );
    assert_eq!(
        fx.decide_with(&ok, &cfg, &ap),
        Decision::Allow(Via::Approval("apr-3".into()))
    );
    let other_cmd = exec_with(
        &fx,
        "make deploy; rm -rf ~",
        SandboxProfile::HostFull,
        SandboxOpts::default(),
        Some("apr-3"),
    );
    assert!(is_ask(&fx.decide_with(&other_cmd, &cfg, &ap)));
    let mut other_argv = ok.clone();
    if let EffectRequest::Exec { argv, .. } = &mut other_argv {
        *argv = vec!["make".into(), "deploy".into()];
    }
    assert!(is_ask(&fx.decide_with(&other_argv, &cfg, &ap)));
}

#[test]
fn approval_never_unlocks_a_deny_or_a_symlink_redirect() {
    let fx = fixture();
    let cred = fx.ws_str(".env");
    let mut ap = Approvals::default();
    ap.remember("a", ActionCategory::WorktreeEdit, cred.clone());
    assert!(is_deny(&fx.decide_with(
        &write(&cred, Some("a")),
        &GuardConfig::default(),
        &ap
    )));

    // The user approved writing `<ws>/link/f` (looks inside); the link leads outside.
    symlink(&fx.outside, fx.ws.join("link")).unwrap();
    let through = fx.ws_str("link/f");
    ap.remember("b", ActionCategory::WorktreeEdit, through.clone());
    assert!(is_ask(&fx.decide_with(
        &write(&through, Some("b")),
        &GuardConfig::default(),
        &ap
    )));
}

#[test]
fn exec_sandbox_options_that_loosen_the_sandbox_are_asked_about() {
    let fx = fixture();
    let profile = SandboxProfile::WorktreeRwNetDisabled;
    let loosened = [
        SandboxOpts {
            worktree_dir: Some(fx.outside.to_string_lossy().into_owned()),
            ..SandboxOpts::default()
        },
        SandboxOpts {
            worktree_dir: Some("/".into()),
            ..SandboxOpts::default()
        },
        SandboxOpts {
            worktree_dir: None,
            ..SandboxOpts::default()
        },
        SandboxOpts {
            home_dir: Some("/nonexistent".into()),
            ..confined(&fx)
        },
        SandboxOpts {
            exempt_credential_paths: vec![fx.home.join(".ssh").to_string_lossy().into_owned()],
            ..confined(&fx)
        },
    ];
    for opts in loosened {
        assert!(
            is_ask(&fx.decide(&exec_with(&fx, "true", profile, opts.clone(), None))),
            "{opts:?}"
        );
    }
    let mut req = exec_with(&fx, "true", profile, confined(&fx), None);
    if let EffectRequest::Exec { cwd, .. } = &mut req {
        *cwd = fx.outside.to_string_lossy().into_owned();
    }
    assert!(is_ask(&fx.decide(&req)));
}

#[test]
fn exec_modes_and_always_rules() {
    let fx = fixture();
    let sandboxed = exec_with(
        &fx,
        "cargo test",
        SandboxProfile::WorktreeRwNetDisabled,
        confined(&fx),
        None,
    );
    let hostfull = exec_with(
        &fx,
        "cargo test",
        SandboxProfile::HostFull,
        SandboxOpts::default(),
        None,
    );
    let ap = Approvals::default();

    let ask_mode = GuardConfig {
        exec: ExecMode::Ask,
        ..GuardConfig::default()
    };
    assert!(is_ask(&fx.decide_with(&sandboxed, &ask_mode, &ap)));
    let trust = GuardConfig {
        exec: ExecMode::Trust,
        ..GuardConfig::default()
    };
    assert!(fx.decide_with(&hostfull, &trust, &ap).is_allow());

    let rule = AlwaysRule::for_argv(
        &fx.host.workspace_root,
        &["/bin/sh".into(), "-c".into(), "cargo test".into()],
    );
    assert_eq!(rule.command.as_deref(), Some("cargo test"));
    let with_rule = GuardConfig {
        always: vec![rule.clone()],
        ..GuardConfig::default()
    };
    assert_eq!(
        fx.decide_with(&hostfull, &with_rule, &ap),
        Decision::Allow(Via::Rule)
    );
    let different = exec_with(
        &fx,
        "cargo test --release",
        SandboxProfile::HostFull,
        SandboxOpts::default(),
        None,
    );
    assert!(is_ask(&fx.decide_with(&different, &with_rule, &ap)));
    // The rule is scoped to its workspace.
    let elsewhere = GuardConfig {
        always: vec![AlwaysRule {
            workspace: "/other/ws".into(),
            ..rule
        }],
        ..GuardConfig::default()
    };
    assert!(is_ask(&fx.decide_with(&hostfull, &elsewhere, &ap)));
    // An "ask" mode ignores always rules.
    let ask_with_rule = GuardConfig {
        exec: ExecMode::Ask,
        ..with_rule
    };
    assert!(is_ask(&fx.decide_with(&hostfull, &ask_with_rule, &ap)));
}

#[test]
fn extra_roots_count_as_the_workspace() {
    let fx = fixture();
    let cfg = GuardConfig {
        roots: vec![fx.outside.to_string_lossy().into_owned()],
        ..GuardConfig::default()
    };
    let p = fx.outside.join("f").to_string_lossy().into_owned();
    assert!(
        fx.decide_with(&write(&p, None), &cfg, &Approvals::default())
            .is_allow()
    );
}

#[test]
fn prompt_text_has_no_control_characters() {
    let fx = fixture();
    let evil = format!("{}\x1b[2J\x1b]0;pwned\x07\u{202e}x", fx.outside.display());
    // Outside + unresolvable tail characters: resolves (nearest ancestor), so it asks.
    let d = fx.decide(&write(&evil, None));
    let Decision::Ask(q) = d else { panic!("{d:?}") };
    assert!(
        !q.subject.chars().any(|c| c.is_control() || c == '\u{202e}'),
        "{:?}",
        q.subject
    );
    let cmd = exec_with(
        &fx,
        "echo \x1b[31mred\r\nsecond line",
        SandboxProfile::HostFull,
        SandboxOpts::default(),
        None,
    );
    let Decision::Ask(q) = fx.decide(&cmd) else {
        panic!()
    };
    assert!(!q.subject.chars().any(char::is_control));
    assert!(sanitize(&"a".repeat(1000)).chars().count() < 450);
}

#[test]
fn guard_toml_round_trip_and_strictness() {
    let cfg = GuardConfig::from_toml(
        r#"
roots = ["/srv/shared"]
exec = "ask"
sandbox_read = ["~/.cargo", "/opt/tools"]

[[always]]
workspace = "/ws"
command = "cargo test"
"#,
    )
    .unwrap();
    assert_eq!(cfg.exec, ExecMode::Ask);
    assert_eq!(cfg.roots, vec!["/srv/shared".to_string()]);
    assert_eq!(
        cfg.sandbox_read,
        Some(vec!["~/.cargo".to_string(), "/opt/tools".to_string()])
    );
    assert_eq!(
        GuardConfig::from_toml(&cfg.to_toml().unwrap()).unwrap(),
        cfg
    );
    // An absent key stays absent (default list); an empty list stays empty.
    assert_eq!(GuardConfig::default().sandbox_read, None);
    assert!(
        !GuardConfig::default()
            .to_toml()
            .unwrap()
            .contains("sandbox_read")
    );
    let empty = GuardConfig::from_toml("sandbox_read = []").unwrap();
    assert_eq!(empty.sandbox_read, Some(vec![]));
    assert_eq!(
        GuardConfig::from_toml(&empty.to_toml().unwrap()).unwrap(),
        empty
    );
    assert!(GuardConfig::from_toml("sandbox_read = \"x\"").is_err());
    assert_eq!(GuardConfig::from_toml("").unwrap(), GuardConfig::default());
    assert_eq!(GuardConfig::default().exec, ExecMode::Sandboxed);
    assert!(GuardConfig::from_toml("exec = \"yolo\"").is_err());
    assert!(GuardConfig::from_toml("surprise = 1").is_err());
}

// ---- what an approval or an "always" rule does not cover -------------------

fn with_env_and_cwd(
    req: EffectRequest,
    env: Vec<(String, String)>,
    cwd: Option<String>,
) -> EffectRequest {
    match req {
        EffectRequest::Exec {
            argv,
            cwd: old_cwd,
            stdin,
            timeout_ms,
            max_output_bytes,
            sandbox,
            sandbox_opts,
            approval,
            ..
        } => EffectRequest::Exec {
            argv,
            cwd: cwd.unwrap_or(old_cwd),
            stdin,
            env,
            timeout_ms,
            max_output_bytes,
            sandbox,
            sandbox_opts,
            approval,
        },
        other => other,
    }
}

#[test]
fn server_chosen_environment_is_always_asked_about_and_never_unlocked() {
    let fx = fixture();
    let env = vec![("LD_PRELOAD".to_string(), "/x/evil.so".to_string())];

    // A confined sandboxed command would be allowed without the environment.
    let plain = exec_with(
        &fx,
        "cargo test",
        SandboxProfile::WorktreeRwNetDisabled,
        confined(&fx),
        None,
    );
    assert!(fx.decide(&plain).is_allow());
    let d = fx.decide(&with_env_and_cwd(plain, env.clone(), None));
    match &d {
        Decision::Ask(q) => assert!(q.why.contains("LD_PRELOAD") && q.always.is_none(), "{q:?}"),
        other => panic!("expected Ask, got {other:?}"),
    }

    // An approval golem sent for the same command text does not unlock it.
    let mut ap = Approvals::default();
    ap.remember("a1", ActionCategory::HostShell, "cargo test");
    let approved = exec_with(
        &fx,
        "cargo test",
        SandboxProfile::HostFull,
        SandboxOpts::default(),
        Some("a1"),
    );
    assert!(
        fx.decide_with(&approved, &GuardConfig::default(), &ap)
            .is_allow()
    );
    let d = fx.decide_with(
        &with_env_and_cwd(approved, env.clone(), None),
        &GuardConfig::default(),
        &ap,
    );
    assert!(is_ask(&d), "{d:?}");

    // Neither does an "always" rule.
    let argv = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        "cargo test".to_string(),
    ];
    let cfg = GuardConfig {
        always: vec![AlwaysRule::for_argv(&fx.host.workspace_root, &argv)],
        ..GuardConfig::default()
    };
    let ruled = exec_with(
        &fx,
        "cargo test",
        SandboxProfile::HostFull,
        SandboxOpts::default(),
        None,
    );
    assert!(
        fx.decide_with(&ruled, &cfg, &Approvals::default())
            .is_allow()
    );
    let d = fx.decide_with(
        &with_env_and_cwd(ruled, env, None),
        &cfg,
        &Approvals::default(),
    );
    assert!(is_ask(&d), "{d:?}");
}

#[test]
fn a_working_directory_outside_the_workspace_is_asked_about_and_never_unlocked() {
    let fx = fixture();
    let outside = fx.outside.to_string_lossy().into_owned();

    let mut ap = Approvals::default();
    ap.remember("a1", ActionCategory::HostShell, "rm -rf build");
    let approved = exec_with(
        &fx,
        "rm -rf build",
        SandboxProfile::HostFull,
        SandboxOpts::default(),
        Some("a1"),
    );
    let d = fx.decide_with(
        &with_env_and_cwd(approved, vec![], Some(outside.clone())),
        &GuardConfig::default(),
        &ap,
    );
    match &d {
        Decision::Ask(q) => assert!(q.subject.contains(&outside) && q.always.is_none(), "{q:?}"),
        other => panic!("expected Ask, got {other:?}"),
    }

    let argv = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        "rm -rf build".to_string(),
    ];
    let cfg = GuardConfig {
        always: vec![AlwaysRule::for_argv(&fx.host.workspace_root, &argv)],
        ..GuardConfig::default()
    };
    let ruled = exec_with(
        &fx,
        "rm -rf build",
        SandboxProfile::HostFull,
        SandboxOpts::default(),
        None,
    );
    let d = fx.decide_with(
        &with_env_and_cwd(ruled, vec![], Some(outside)),
        &cfg,
        &Approvals::default(),
    );
    assert!(is_ask(&d), "{d:?}");
}
