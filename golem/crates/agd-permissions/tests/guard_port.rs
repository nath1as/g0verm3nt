//! The tests of golem's old guard (`guard/tests.rs`), ported to the engine with the same
//! assertions. Differences, all deliberate: `guard.toml`'s `exec = ask | trust`, `always` and
//! `roots` are rules now (see the migration tests); a decision carries a `Decider` instead of
//! `Via`; a never-Ask for a plain write in `readonly` is a Deny (a different mode).

mod common;

use std::os::unix::fs::symlink;

use agd_permissions::approvals::Approvals;
use agd_permissions::paths::sanitize;
use agd_permissions::{
    Action, Config, Decider, Decision, Rule, RuleDecision, SandboxKind, migrate_guard_text,
};
use agd_proto::ActionCategory;
use agd_proto::effect::{EffectRequest, SandboxOpts, SandboxProfile};
use common::*;

fn is_ask(d: &Decision) -> bool {
    d.is_ask()
}
fn is_deny(d: &Decision) -> bool {
    d.is_deny()
}

fn is_policy_allow(d: &Decision) -> bool {
    matches!(d, Decision::Allow(a) if matches!(a.decider, Decider::Mode(_)))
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
        assert!(is_policy_allow(&fx.decide(&req)), "{req:?}");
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
        fx.dirs.config.join("credentials.json"),
        fx.dirs.config.join("guard.toml"),
    ];
    for p in paths {
        let p = p.to_string_lossy().into_owned();
        for req in [stat(&p), read(&p), search(&p), write(&p, None)] {
            assert!(is_deny(&fx.decide(&req)), "{req:?}");
        }
        // Even a rule that trusts every command does not unlock a credential working directory.
        let cfg = Config {
            rules: vec![
                Rule::new(Action::Exec, "*", RuleDecision::Allow)
                    .with_sandbox(SandboxKind::Unconfined),
            ],
            ..Config::default()
        };
        let mut ex = hostfull(&fx, "true");
        if let EffectRequest::Exec { cwd, .. } = &mut ex {
            *cwd = p.clone();
        }
        assert!(is_deny(&fx.decide_cfg(&ex, &cfg)), "exec cwd {p}");
    }
}

#[test]
fn row_fs_write_inside_root_allow_except_git() {
    let fx = fixture();
    assert!(is_policy_allow(
        &fx.decide(&write(&fx.ws_str("src/new/dir/a.rs"), None))
    ));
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
    let req = bash(&fx, "cargo test");
    assert!(is_policy_allow(&fx.decide(&req)));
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
    let req = bash(&no_sandbox, "true");
    let d = no_sandbox.decide(&req);
    let Decision::Ask(q) = d else { panic!("{d:?}") };
    assert!(q.why.contains("no sandbox is available"), "{}", q.why);
}

#[test]
fn row_cancel_allow() {
    let fx = fixture();
    assert!(fx.decide(&EffectRequest::Cancel { op_id: 7 }).is_allow());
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
    assert!(is_ask(&fx.decide(&write(&fx.ws_str("link/new.txt"), None))));
    std::fs::create_dir_all(fx.home.join(".ssh")).unwrap();
    symlink(fx.home.join(".ssh"), fx.ws.join("keys")).unwrap();
    assert!(is_deny(&fx.decide(&read(&fx.ws_str("keys/id_rsa")))));
    symlink(fx.ws.join("src"), fx.ws.join("alias")).unwrap();
    assert!(fx.decide(&read(&fx.ws_str("alias/x.rs"))).is_allow());
}

#[test]
fn dotdot_and_relative_paths_are_never_trusted() {
    let fx = fixture();
    symlink(&fx.outside, fx.ws.join("link")).unwrap();
    let sneaky = format!("{}/link/../ws/src/a.rs", fx.ws.display());
    assert!(fx.decide(&read(&sneaky)).is_allow());
    let escape = format!("{}/src/../../outside/f", fx.ws.display());
    assert!(is_ask(&fx.decide(&read(&escape))));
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
    let mut ctx = Ctx::default();
    ctx.approvals
        .remember("apr-000001", ActionCategory::WorktreeEdit, o.clone());
    assert!(is_ask(&fx.decide_ctx(&req, &ctx)));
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
    let mut ctx = Ctx::default();
    ctx.approvals
        .remember("apr-1", ActionCategory::WorktreeEdit, git.clone());
    let d = fx.decide_ctx(&write(&git, Some("apr-1")), &ctx);
    assert!(
        matches!(&d, Decision::Allow(a) if a.decider == Decider::Approval("apr-1".into())),
        "{d:?}"
    );
    assert!(is_ask(&fx.decide_ctx(&write(&other, Some("apr-1")), &ctx)));
    assert!(is_ask(&fx.decide_ctx(&write(&git, None), &ctx)));
    let dotted = format!("{}/./.git/config", fx.ws.display());
    assert!(
        fx.decide_ctx(&write(&dotted, Some("apr-1")), &ctx)
            .is_allow()
    );
    let mut shell_only = Ctx::default();
    shell_only
        .approvals
        .remember("apr-2", ActionCategory::HostShell, git.clone());
    assert!(is_ask(
        &fx.decide_ctx(&write(&git, Some("apr-2")), &shell_only)
    ));

    // Commands: exactly the displayed command.
    let mut ctx = Ctx::default();
    ctx.approvals
        .remember("apr-3", ActionCategory::HostShell, "make deploy");
    let ok = exec_with(
        &fx,
        "make deploy",
        SandboxProfile::HostFull,
        SandboxOpts::default(),
        Some("apr-3"),
    );
    let d = fx.decide_ctx(&ok, &ctx);
    assert!(
        matches!(&d, Decision::Allow(a) if a.decider == Decider::Approval("apr-3".into())),
        "{d:?}"
    );
    let other_cmd = exec_with(
        &fx,
        "make deploy; rm -rf ~",
        SandboxProfile::HostFull,
        SandboxOpts::default(),
        Some("apr-3"),
    );
    assert!(is_ask(&fx.decide_ctx(&other_cmd, &ctx)));
    let mut other_argv = ok.clone();
    if let EffectRequest::Exec { argv, .. } = &mut other_argv {
        *argv = vec!["make".into(), "deploy".into()];
    }
    assert!(is_ask(&fx.decide_ctx(&other_argv, &ctx)));
}

#[test]
fn approval_never_unlocks_a_deny_or_a_symlink_redirect() {
    let fx = fixture();
    let cred = fx.ws_str(".env");
    let mut ctx = Ctx::default();
    ctx.approvals
        .remember("a", ActionCategory::WorktreeEdit, cred.clone());
    assert!(is_deny(&fx.decide_ctx(&write(&cred, Some("a")), &ctx)));

    symlink(&fx.outside, fx.ws.join("link")).unwrap();
    let through = fx.ws_str("link/f");
    ctx.approvals
        .remember("b", ActionCategory::WorktreeEdit, through.clone());
    assert!(is_ask(&fx.decide_ctx(&write(&through, Some("b")), &ctx)));
}

#[test]
fn exec_sandbox_options_that_loosen_the_sandbox_are_ignored_by_the_plan() {
    // The old guard asked about a request that loosened the sandbox (other writable directory,
    // other home, credential exemptions). The engine instead discards those fields: the plan
    // rewrites them (`ExecPlan::prepare_request`), so the request can never run looser than
    // the mode requires. The decision is an Allow whose plan is confined to the workspace.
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
            home_dir: Some("/nonexistent".into()),
            ..confined(&fx)
        },
        SandboxOpts {
            exempt_credential_paths: vec![fx.home.join(".ssh").to_string_lossy().into_owned()],
            ..confined(&fx)
        },
    ];
    for opts in loosened {
        let req = exec_with(&fx, "true", profile, opts, None);
        let d = fx.decide(&req);
        let plan = d.plan().unwrap_or_else(|| panic!("{d:?}"));
        assert_eq!(plan.workspace, fx.ws);
        let EffectRequest::Exec {
            sandbox,
            sandbox_opts,
            ..
        } = plan.prepare_request(&req)
        else {
            panic!()
        };
        assert_eq!(sandbox, SandboxProfile::WorktreeRwNetDisabled);
        assert_eq!(
            sandbox_opts.worktree_dir,
            Some(fx.ws.to_string_lossy().into_owned())
        );
        assert!(sandbox_opts.home_dir.is_none() && sandbox_opts.exempt_credential_paths.is_empty());
    }
    let mut req = bash(&fx, "true");
    if let EffectRequest::Exec { cwd, .. } = &mut req {
        *cwd = fx.outside.to_string_lossy().into_owned();
    }
    assert!(is_ask(&fx.decide(&req)));
}

#[test]
fn exec_modes_and_always_rules() {
    let fx = fixture();
    let sandboxed = bash(&fx, "cargo test");
    let hostfull_req = hostfull(&fx, "cargo test");

    // exec = "ask": every command is asked about.
    let ask_mode = migrate_guard_text("exec = \"ask\"").unwrap();
    assert!(is_ask(&fx.decide_cfg(&sandboxed, &ask_mode)));
    // exec = "trust": every command is allowed.
    let trust = migrate_guard_text("exec = \"trust\"").unwrap();
    assert!(fx.decide_cfg(&hostfull_req, &trust).is_allow());

    let always = migrate_guard_text(&format!(
        "[[always]]\nworkspace = {:?}\ncommand = \"cargo test\"\n",
        fx.host.workspace_root
    ))
    .unwrap();
    let d = fx.decide_cfg(&hostfull_req, &always);
    assert!(
        matches!(&d, Decision::Allow(a) if matches!(a.decider, Decider::Rule(_))),
        "{d:?}"
    );
    let different = hostfull(&fx, "cargo test --release");
    assert!(is_ask(&fx.decide_cfg(&different, &always)));
    // The rule is scoped to its workspace.
    let elsewhere =
        migrate_guard_text("[[always]]\nworkspace = \"/other/ws\"\ncommand = \"cargo test\"\n")
            .unwrap();
    assert!(is_ask(&fx.decide_cfg(&hostfull_req, &elsewhere)));
    // A command with glob characters in its text is matched literally by a migrated rule.
    let globby = migrate_guard_text(&format!(
        "[[always]]\nworkspace = {:?}\ncommand = \"rm *.o\"\n",
        fx.host.workspace_root
    ))
    .unwrap();
    assert!(is_ask(&fx.decide_cfg(&hostfull(&fx, "rm -rf /"), &globby)));
}

#[test]
fn extra_roots_count_as_the_workspace() {
    let fx = fixture();
    let cfg = migrate_guard_text(&format!("roots = [{:?}]", fx.outside.to_string_lossy())).unwrap();
    let p = fx.outside.join("f").to_string_lossy().into_owned();
    assert!(fx.decide_cfg(&write(&p, None), &cfg).is_allow());
    assert!(fx.decide_cfg(&read(&p), &cfg).is_allow());
}

#[test]
fn prompt_text_has_no_control_characters() {
    let fx = fixture();
    let evil = format!("{}\x1b[2J\x1b]0;pwned\x07\u{202e}x", fx.outside.display());
    let d = fx.decide(&write(&evil, None));
    let Decision::Ask(q) = d else { panic!("{d:?}") };
    assert!(
        !q.subject.chars().any(|c| c.is_control() || c == '\u{202e}'),
        "{:?}",
        q.subject
    );
    let cmd = hostfull(&fx, "echo \x1b[31mred\r\nsecond line");
    let Decision::Ask(q) = fx.decide(&cmd) else {
        panic!()
    };
    assert!(!q.subject.chars().any(char::is_control));
    assert!(sanitize(&"a".repeat(1000)).chars().count() < 450);
}

// ---- what an approval or an "always" rule does not cover -------------------

#[test]
fn server_chosen_environment_is_always_asked_about_and_never_unlocked() {
    let fx = fixture();
    let env = vec![("LD_PRELOAD".to_string(), "/x/evil.so".to_string())];

    let plain = bash(&fx, "cargo test");
    assert!(fx.decide(&plain).is_allow());
    let d = fx.decide(&with_env_and_cwd(plain, env.clone(), None));
    match &d {
        Decision::Ask(q) => assert!(
            q.why.contains("LD_PRELOAD") && q.offered.always_here.is_none(),
            "{q:?}"
        ),
        other => panic!("expected Ask, got {other:?}"),
    }

    let mut ctx = Ctx::default();
    ctx.approvals
        .remember("a1", ActionCategory::HostShell, "cargo test");
    let approved = exec_with(
        &fx,
        "cargo test",
        SandboxProfile::HostFull,
        SandboxOpts::default(),
        Some("a1"),
    );
    assert!(fx.decide_ctx(&approved, &ctx).is_allow());
    let d = fx.decide_ctx(&with_env_and_cwd(approved, env.clone(), None), &ctx);
    assert!(is_ask(&d), "{d:?}");

    let cfg = migrate_guard_text(&format!(
        "[[always]]\nworkspace = {:?}\ncommand = \"cargo test\"\n",
        fx.host.workspace_root
    ))
    .unwrap();
    let ruled = hostfull(&fx, "cargo test");
    assert!(fx.decide_cfg(&ruled, &cfg).is_allow());
    let d = fx.decide_cfg(&with_env_and_cwd(ruled, env, None), &cfg);
    assert!(is_ask(&d), "{d:?}");
}

#[test]
fn a_working_directory_outside_the_workspace_is_asked_about_and_never_unlocked() {
    let fx = fixture();
    let outside = fx.outside.to_string_lossy().into_owned();

    let mut ctx = Ctx::default();
    ctx.approvals
        .remember("a1", ActionCategory::HostShell, "rm -rf build");
    let approved = exec_with(
        &fx,
        "rm -rf build",
        SandboxProfile::HostFull,
        SandboxOpts::default(),
        Some("a1"),
    );
    let d = fx.decide_ctx(
        &with_env_and_cwd(approved, vec![], Some(outside.clone())),
        &ctx,
    );
    match &d {
        Decision::Ask(q) => assert!(
            q.subject.contains(&outside) && q.offered.always_here.is_none(),
            "{q:?}"
        ),
        other => panic!("expected Ask, got {other:?}"),
    }

    let cfg = migrate_guard_text(&format!(
        "[[always]]\nworkspace = {:?}\ncommand = \"rm -rf build\"\n",
        fx.host.workspace_root
    ))
    .unwrap();
    let ruled = hostfull(&fx, "rm -rf build");
    let d = fx.decide_cfg(&with_env_and_cwd(ruled, vec![], Some(outside)), &cfg);
    assert!(is_ask(&d), "{d:?}");
}

#[test]
fn guard_toml_strictness_is_kept_in_permissions_toml() {
    assert!(Config::from_toml("surprise = 1").is_err());
    assert!(Config::from_toml("mode = \"yolo\"").is_err());
    assert!(Config::from_toml("sandbox_read = \"x\"").is_err());
    assert_eq!(Config::from_toml("").unwrap(), Config::default());
    let cfg = Config::from_toml("sandbox_read = []").unwrap();
    assert_eq!(cfg.sandbox_read, Some(vec![]));
    assert_eq!(Config::from_toml(&cfg.to_toml().unwrap()).unwrap(), cfg);
    assert!(
        !Config::default()
            .to_toml()
            .unwrap()
            .contains("sandbox_read")
    );
    let _ = Approvals::default();
}
