//! Dangerzone semantics (spec sections 2 and 6).

mod common;

use agd_permissions::paths::ProtectedKind;
use agd_permissions::{
    Action, Config, Confinement, Decision, Engine, Mode, Rule, RuleDecision, Scope,
    dangerzone_confirmation, dangerzone_confirmed,
};
use common::*;

#[test]
fn the_confirmation_word_once_for_a_folder_and_twice_for_the_system() {
    let folder = Scope::Folder("/x".into());
    assert_eq!(dangerzone_confirmation(&folder), ("dangerzone", 1));
    assert_eq!(dangerzone_confirmation(&Scope::System), ("dangerzone", 2));
    assert!(dangerzone_confirmed(&folder, &["dangerzone"]));
    assert!(!dangerzone_confirmed(&folder, &["danger"]));
    assert!(!dangerzone_confirmed(&folder, &[]));
    assert!(dangerzone_confirmed(
        &Scope::System,
        &["dangerzone", "dangerzone"]
    ));
    assert!(!dangerzone_confirmed(&Scope::System, &["dangerzone"]));
    assert!(!dangerzone_confirmed(
        &Scope::System,
        &["dangerzone", "yes"]
    ));
}

#[test]
fn dangerzone_persists_across_restarts_until_turned_off() {
    let fx = fixture();
    {
        let mut e = Engine::open(fx.dirs.clone(), fx.host.clone()).unwrap();
        e.set_mode(&Scope::System, Mode::Dangerzone).unwrap();
    }
    {
        let mut e = Engine::open(fx.dirs.clone(), fx.host.clone()).unwrap();
        assert_eq!(e.mode_in_force().mode, Mode::Dangerzone);
        assert!(e.decide(&hostfull(&fx, "ls")).is_allow());
        e.set_mode(&Scope::System, Mode::Auto).unwrap();
    }
    let mut e = Engine::open(fx.dirs.clone(), fx.host.clone()).unwrap();
    assert_eq!(e.mode_in_force().mode, Mode::Auto);
    assert!(e.decide(&hostfull(&fx, "ls")).is_ask());
}

#[test]
fn per_folder_dangerzone_applies_inside_and_not_outside() {
    let fx = fixture();
    let mut cfg = Config::default();
    cfg = cfg
        .set_mode(&Scope::Folder(fx.ws.clone()), Mode::Dangerzone)
        .unwrap()
        .after;
    assert!(fx.decide_cfg(&hostfull(&fx, "ls"), &cfg).is_allow());
    // The same folder config, but golem's workspace is a different folder.
    let mut other = fixture();
    other.host.workspace_root = other.outside.to_string_lossy().into_owned();
    let mut cfg2 = Config::default();
    cfg2.folders.insert(
        fx.ws.to_string_lossy().into_owned(),
        agd_permissions::FolderConfig {
            mode: Mode::Dangerzone,
        },
    );
    let engine = Engine::in_memory(other.dirs.clone(), other.host.clone(), cfg2);
    assert_eq!(engine.mode_in_force().mode, Mode::Auto);
    // A workspace inside the folder is covered.
    let nested = fx.ws.join("src");
    let mut inner = fx.host.clone();
    inner.workspace_root = nested.to_string_lossy().into_owned();
    let engine = Engine::in_memory(fx.dirs.clone(), inner, cfg);
    assert_eq!(engine.mode_in_force().mode, Mode::Dangerzone);
}

#[test]
fn credential_file_refusals_are_dropped_in_dangerzone() {
    let fx = fixture();
    let cfg = mode_cfg(Mode::Dangerzone);
    for p in [
        fx.home.join(".ssh/id_rsa"),
        fx.home.join(".aws/credentials"),
        fx.ws.join(".env"),
        fx.dirs.config.join("credentials.json"),
        fx.dirs.config.join("guard.toml"),
        fx.dirs.browser_dir().join("firefox/default/cookies.sqlite"),
    ] {
        let p = p.to_string_lossy().into_owned();
        assert!(fx.decide_cfg(&read(&p), &cfg).is_allow(), "read {p}");
    }
    // Writing credential files elsewhere in the home stays possible (the agent owns the system).
    let p = fx.home.join(".ssh/id_rsa").to_string_lossy().into_owned();
    assert!(fx.decide_cfg(&write(&p, None), &cfg).is_allow());
    let _ = ProtectedKind::Credential;
}

#[test]
fn golems_own_leash_is_not_writable_by_the_mind_in_any_mode() {
    let fx = fixture();
    let leash = [
        fx.dirs.permissions_path(),
        fx.dirs.history_path(),
        fx.dirs.audit_path(),
        fx.dirs.audit_path().with_extension("log.1"),
        fx.dirs.secrets_path(),
        fx.dirs.config.join("anything-else"),
        fx.dirs.journal_dir().join("index"),
        fx.dirs.journal_dir().join("1.bin"),
    ];
    for mode in [Mode::Readonly, Mode::Auto, Mode::Dangerzone] {
        for p in &leash {
            let p = p.to_string_lossy().into_owned();
            let cfg = mode_cfg(mode);
            assert!(
                fx.decide_cfg(&write(&p, None), &cfg).is_deny(),
                "{mode:?} write {p}"
            );
            let del = agd_permissions::Operation::Delete { path: p.clone() };
            assert!(
                fx.decide_op(&del, &Ctx::with_config(cfg)).is_deny(),
                "{mode:?} delete {p}"
            );
        }
    }
    // Not even an allow rule or an approval helps, in any mode.
    let cfg = Config {
        mode: Mode::Dangerzone,
        rules: vec![Rule::new(Action::Write, "**", RuleDecision::Allow)],
        ..Config::default()
    };
    let p = fx.dirs.permissions_path().to_string_lossy().into_owned();
    assert!(fx.decide_cfg(&write(&p, None), &cfg).is_deny());
    // Reading the secrets file is refused in dangerzone too (file reads are not scrubbed).
    let s = fx.dirs.secrets_path().to_string_lossy().into_owned();
    assert!(
        fx.decide_cfg(&read(&s), &mode_cfg(Mode::Dangerzone))
            .is_deny()
    );
    // The rest of the config directory may be read in dangerzone (the leash is write-protected).
    assert!(
        fx.decide_cfg(&read(&p), &mode_cfg(Mode::Dangerzone))
            .is_allow()
    );
}

#[test]
fn deny_rules_still_apply_in_dangerzone_and_ask_rules_do_not() {
    let fx = fixture();
    let cfg = Config {
        mode: Mode::Dangerzone,
        rules: vec![
            Rule::new(Action::Exec, "cargo publish*", RuleDecision::Deny),
            Rule::new(Action::Exec, "git push*", RuleDecision::Ask),
            Rule::new(Action::Write, "**/*.pem", RuleDecision::Deny),
        ],
        ..Config::default()
    };
    assert!(fx.decide_cfg(&bash(&fx, "cargo publish"), &cfg).is_deny());
    assert!(fx.decide_cfg(&bash(&fx, "git push"), &cfg).is_allow());
    assert!(
        fx.decide_cfg(&write(&fx.ws_str("a.pem"), None), &cfg)
            .is_deny()
    );
}

#[test]
fn dangerzone_hands_out_unconfined_plans_even_without_a_sandbox() {
    let fx = fixture_with(false);
    let d = fx.decide_cfg(&bash(&fx, "make"), &mode_cfg(Mode::Dangerzone));
    assert_eq!(d.plan().unwrap().confinement, Confinement::Unconfined);
    assert!(matches!(d, Decision::Allow(_)));
}

#[test]
fn nothing_is_scoped_to_a_session_settings_survive_a_restart() {
    let fx = fixture();
    let rule = Rule::new(Action::Exec, "make*", RuleDecision::Allow);
    {
        let mut e = Engine::open(fx.dirs.clone(), fx.host.clone()).unwrap();
        e.add_rule(rule.clone()).unwrap();
        e.set_mode(&Scope::Folder(fx.ws.clone()), Mode::Readonly)
            .unwrap();
    }
    let e = Engine::open(fx.dirs.clone(), fx.host.clone()).unwrap();
    assert_eq!(e.config().rules, vec![rule]);
    assert_eq!(e.mode_in_force().mode, Mode::Readonly);
}
