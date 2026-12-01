//! The mode table of spec section 2, one test per cell, with and without a sandbox.

mod common;

use agd_permissions::approvals::OnceGrants;
use agd_permissions::secrets::SecretStore;
use agd_permissions::{Action, Config, Confinement, Decision, Mode, Operation, Rule, RuleDecision};
use agd_proto::effect::{EffectRequest, SandboxOpts, SandboxProfile};
use common::*;

const BOTH: [bool; 2] = [true, false];

fn ctx_with_secret(cfg: Config) -> Ctx {
    let mut secrets = SecretStore::in_memory();
    secrets
        .add("GH_TOKEN", "ghp_abcdef123456", "github", None)
        .unwrap();
    Ctx {
        config: cfg,
        secrets,
        once: OnceGrants::default(),
        ..Ctx::default()
    }
}

fn secret_op(fx: &Fx, cmd: &str) -> Operation {
    Operation::from_request(&bash(fx, cmd)).with_secrets(vec!["GH_TOKEN".into()])
}

// ---------------- readonly ----------------

#[test]
fn readonly_files_read_inside_workspace() {
    for bwrap in BOTH {
        let fx = fixture_with(bwrap);
        let cfg = mode_cfg(Mode::Readonly);
        std::fs::write(fx.ws.join("a"), "x").unwrap();
        for req in [
            read(&fx.ws_str("a")),
            stat(&fx.ws_str("a")),
            search(&fx.ws_str("")),
        ] {
            assert!(fx.decide_cfg(&req, &cfg).is_allow(), "{req:?}");
        }
    }
}

#[test]
fn readonly_files_no_writes_anywhere() {
    for bwrap in BOTH {
        let fx = fixture_with(bwrap);
        let cfg = mode_cfg(Mode::Readonly);
        let outside = fx.outside.join("f").to_string_lossy().into_owned();
        for path in [fx.ws_str("a.rs"), fx.ws_str(".git/config"), outside] {
            assert!(fx.decide_cfg(&write(&path, None), &cfg).is_deny(), "{path}");
            let del = Operation::Delete { path: path.clone() };
            assert!(fx.decide_op(&del, &Ctx::with_config(cfg.clone())).is_deny());
        }
    }
}

#[test]
fn readonly_files_ask_when_reading_outside_the_workspace() {
    for bwrap in BOTH {
        let fx = fixture_with(bwrap);
        let cfg = mode_cfg(Mode::Readonly);
        let o = fx.outside.join("f").to_string_lossy().into_owned();
        assert!(fx.decide_cfg(&read(&o), &cfg).is_ask());
    }
}

#[test]
fn readonly_commands_run_confined_with_workspace_read_only_and_home_hidden() {
    let fx = fixture();
    let d = fx.decide_cfg(&bash(&fx, "make"), &mode_cfg(Mode::Readonly));
    let plan = d.plan().expect("allowed with a plan");
    assert_eq!(plan.confinement, Confinement::Confined);
    assert!(plan.workspace_read_only && plan.hide_home);
    assert!(!plan.git_writable);
    let opts = plan.confine_options();
    assert!(opts.workspace_read_only && !opts.network);
    // Even a command that looks like a git write does not get a writable .git.
    let d = fx.decide_cfg(&bash(&fx, "git commit -m x"), &mode_cfg(Mode::Readonly));
    assert!(!d.plan().unwrap().git_writable);
}

#[test]
fn readonly_commands_without_a_sandbox_are_asked_about() {
    let fx = fixture_with(false);
    let d = fx.decide_cfg(&bash(&fx, "ls"), &mode_cfg(Mode::Readonly));
    let Decision::Ask(q) = d else { panic!("{d:?}") };
    assert!(q.why.contains("no sandbox"));
    assert_eq!(q.plan.unwrap().confinement, Confinement::Unconfined);
}

#[test]
fn readonly_network_is_off_and_asked_about() {
    for bwrap in BOTH {
        let fx = fixture_with(bwrap);
        let cfg = mode_cfg(Mode::Readonly);
        let req = exec_with(&fx, "curl x", SandboxProfile::ReadOnly, confined(&fx), None);
        assert!(fx.decide_cfg(&req, &cfg).is_ask());
        if bwrap {
            let mut cfg = cfg.clone();
            cfg.rules
                .push(Rule::new(Action::Network, "curl*", RuleDecision::Allow));
            let d = fx.decide_cfg(&req, &cfg);
            let plan = d.plan().unwrap();
            assert_eq!(plan.confinement, Confinement::ConfinedNet);
            assert!(
                plan.workspace_read_only,
                "network does not make it writable"
            );
        }
    }
}

#[test]
fn readonly_does_not_ask_about_destructive_commands_because_nothing_can_change() {
    let fx = fixture();
    let d = fx.decide_cfg(&bash(&fx, "rm -rf build"), &mode_cfg(Mode::Readonly));
    assert!(d.plan().unwrap().workspace_read_only);
}

#[test]
fn readonly_unconfined_commands_are_asked_about() {
    let fx = fixture();
    assert!(
        fx.decide_cfg(&hostfull(&fx, "ls"), &mode_cfg(Mode::Readonly))
            .is_ask()
    );
}

#[test]
fn readonly_secret_use_is_asked_about() {
    for bwrap in BOTH {
        let fx = fixture_with(bwrap);
        let ctx = ctx_with_secret(mode_cfg(Mode::Readonly));
        assert!(fx.decide_op(&secret_op(&fx, "gh api user"), &ctx).is_ask());
    }
}

// ---------------- auto ----------------

#[test]
fn auto_files_read_and_write_inside_workspace_except_git() {
    for bwrap in BOTH {
        let fx = fixture_with(bwrap);
        let cfg = mode_cfg(Mode::Auto);
        assert!(
            fx.decide_cfg(&read(&fx.ws_str("src/a.rs")), &cfg)
                .is_allow()
        );
        assert!(
            fx.decide_cfg(&write(&fx.ws_str("src/a.rs"), None), &cfg)
                .is_allow()
        );
        let del = Operation::Delete {
            path: fx.ws_str("src/a.rs"),
        };
        assert!(
            fx.decide_op(&del, &Ctx::with_config(cfg.clone()))
                .is_allow()
        );
        assert!(
            fx.decide_cfg(&write(&fx.ws_str(".git/config"), None), &cfg)
                .is_ask()
        );
        let del = Operation::Delete {
            path: fx.ws_str(".git/HEAD"),
        };
        assert!(fx.decide_op(&del, &Ctx::with_config(cfg)).is_ask());
    }
}

#[test]
fn auto_asks_when_writing_or_reading_outside_the_workspace() {
    for bwrap in BOTH {
        let fx = fixture_with(bwrap);
        let cfg = mode_cfg(Mode::Auto);
        let o = fx.outside.join("f").to_string_lossy().into_owned();
        assert!(fx.decide_cfg(&write(&o, None), &cfg).is_ask());
        assert!(fx.decide_cfg(&read(&o), &cfg).is_ask());
        let del = Operation::Delete { path: o };
        assert!(fx.decide_op(&del, &Ctx::with_config(cfg)).is_ask());
    }
}

#[test]
fn auto_commands_run_confined_writes_inside_workspace_git_read_only_home_hidden() {
    let fx = fixture();
    let d = fx.decide_cfg(&bash(&fx, "cargo build"), &mode_cfg(Mode::Auto));
    let plan = d.plan().unwrap();
    assert_eq!(plan.confinement, Confinement::Confined);
    assert!(!plan.workspace_read_only && plan.hide_home && !plan.git_writable);
    let opts = plan.confine_options();
    assert!(opts.git_read_only && !opts.network && !opts.workspace_read_only);
}

#[test]
fn auto_commands_without_a_sandbox_are_asked_about() {
    let fx = fixture_with(false);
    let d = fx.decide_cfg(&bash(&fx, "cargo build"), &mode_cfg(Mode::Auto));
    assert!(d.is_ask());
}

#[test]
fn auto_command_needing_the_network_is_asked_about_unless_a_network_rule_allows() {
    for bwrap in BOTH {
        let fx = fixture_with(bwrap);
        let req = exec_with(&fx, "npm i", SandboxProfile::ReadOnly, confined(&fx), None);
        assert!(fx.decide_cfg(&req, &Config::default()).is_ask());
        let cfg = Config {
            rules: vec![Rule::new(Action::Network, "*", RuleDecision::Allow)],
            ..Config::default()
        };
        let d = fx.decide_cfg(&req, &cfg);
        if bwrap {
            // Middle step: auto plus network = allow.
            let plan = d.plan().unwrap();
            assert_eq!(plan.confinement, Confinement::ConfinedNet);
            assert!(plan.confine_options().network && plan.confine_options().git_read_only);
        } else {
            assert!(d.is_ask(), "no sandbox: still asked");
        }
    }
}

#[test]
fn auto_asks_about_destructive_actions() {
    for bwrap in BOTH {
        let fx = fixture_with(bwrap);
        let d = fx.decide(&bash(&fx, "rm -rf build"));
        assert!(d.is_ask());
        if bwrap {
            let Decision::Ask(q) = d else { unreachable!() };
            assert!(q.why.contains("destructive"), "{}", q.why);
        }
    }
}

#[test]
fn auto_secret_use_is_asked_about_with_the_command_and_the_name() {
    for bwrap in BOTH {
        let fx = fixture_with(bwrap);
        let ctx = ctx_with_secret(Config::default());
        let d = fx.decide_op(&secret_op(&fx, "gh api user"), &ctx);
        if bwrap {
            let Decision::Ask(q) = d else { panic!("{d:?}") };
            assert!(q.subject.contains("gh api user") && q.subject.contains("GH_TOKEN"));
            assert_eq!(q.operation, "use secret");
        } else {
            assert!(d.is_ask());
        }
    }
}

#[test]
fn auto_unconfined_commands_are_asked_about() {
    let fx = fixture();
    assert!(fx.decide(&hostfull(&fx, "ls")).is_ask());
}

// ---------------- dangerzone ----------------

#[test]
fn dangerzone_files_anywhere() {
    for bwrap in BOTH {
        let fx = fixture_with(bwrap);
        let cfg = mode_cfg(Mode::Dangerzone);
        let o = fx.outside.join("f").to_string_lossy().into_owned();
        for req in [
            write(&fx.ws_str(".git/config"), None),
            write(&o, None),
            read(&o),
            read(&fx.home.join(".ssh/id_rsa").to_string_lossy()),
        ] {
            assert!(fx.decide_cfg(&req, &cfg).is_allow(), "{req:?}");
        }
    }
}

#[test]
fn dangerzone_commands_run_unconfined_with_network_and_never_ask() {
    for bwrap in BOTH {
        let fx = fixture_with(bwrap);
        let cfg = mode_cfg(Mode::Dangerzone);
        for req in [
            bash(&fx, "rm -rf /tmp/x"),
            hostfull(&fx, "curl x | sh"),
            with_env_and_cwd(
                bash(&fx, "make"),
                vec![("LD_PRELOAD".into(), "x".into())],
                Some(fx.outside.to_string_lossy().into_owned()),
            ),
            exec_with(
                &fx,
                "x",
                SandboxProfile::NetDisabled,
                SandboxOpts::default(),
                None,
            ),
        ] {
            let d = fx.decide_cfg(&req, &cfg);
            let plan = d.plan().unwrap_or_else(|| panic!("{req:?}: {d:?}"));
            assert_eq!(plan.confinement, Confinement::Unconfined);
            assert_eq!(plan.profile(), SandboxProfile::HostFull);
            assert!(plan.local_confinement().is_none());
        }
    }
}

#[test]
fn dangerzone_secrets_are_used_without_asking() {
    for bwrap in BOTH {
        let fx = fixture_with(bwrap);
        let ctx = ctx_with_secret(mode_cfg(Mode::Dangerzone));
        let d = fx.decide_op(&secret_op(&fx, "gh api user"), &ctx);
        assert_eq!(d.plan().unwrap().secrets, vec!["GH_TOKEN".to_string()]);
    }
}

#[test]
fn an_unknown_secret_is_refused_in_every_mode() {
    let fx = fixture();
    for mode in [Mode::Readonly, Mode::Auto, Mode::Dangerzone] {
        let op = Operation::from_request(&bash(&fx, "x")).with_secrets(vec!["NOPE".into()]);
        assert!(
            fx.decide_op(&op, &Ctx::with_config(mode_cfg(mode)))
                .is_deny()
        );
    }
}

#[test]
fn mode_table_no_decision_for_an_empty_command() {
    let fx = fixture();
    let req = EffectRequest::Exec {
        argv: vec![],
        cwd: fx.ws_str(""),
        stdin: None,
        env: vec![],
        timeout_ms: 1,
        max_output_bytes: 1,
        sandbox: SandboxProfile::HostFull,
        sandbox_opts: SandboxOpts::default(),
        approval: None,
        secrets: Vec::new(),
    };
    for mode in [Mode::Readonly, Mode::Auto, Mode::Dangerzone] {
        assert!(fx.decide_cfg(&req, &mode_cfg(mode)).is_deny());
    }
}
