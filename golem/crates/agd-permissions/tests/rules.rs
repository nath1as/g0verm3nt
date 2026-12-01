//! Rules: precedence, specificity, the five answers, edit/delete/undo, migration, file format.

mod common;

use std::os::unix::fs::PermissionsExt;

use agd_permissions::{
    Action, Answer, Config, Decider, Decision, Dirs, Engine, FolderConfig, Migration, Mode,
    Question, Rule, RuleDecision, SandboxKind, Scope, migrate_guard, migrate_guard_text,
};
use agd_proto::effect::SandboxProfile;
use common::*;

fn allow(a: Action, m: &str) -> Rule {
    Rule::new(a, m, RuleDecision::Allow)
}
fn ask(a: Action, m: &str) -> Rule {
    Rule::new(a, m, RuleDecision::Ask)
}
fn deny(a: Action, m: &str) -> Rule {
    Rule::new(a, m, RuleDecision::Deny)
}
fn cfg(rules: Vec<Rule>) -> Config {
    Config {
        rules,
        ..Config::default()
    }
}
fn question(d: Decision) -> Question {
    match d {
        Decision::Ask(q) => q,
        other => panic!("expected Ask, got {other:?}"),
    }
}

// ---- precedence ----------------------------------------------------------------

#[test]
fn deny_beats_everything_even_a_more_specific_folder_allow() {
    let fx = fixture();
    let ws = fx.ws.to_string_lossy().into_owned();
    let c = cfg(vec![
        deny(Action::Exec, "cargo publish*"),
        allow(Action::Exec, "cargo publish --dry-run").in_folder(ws),
    ]);
    assert!(
        fx.decide_cfg(&bash(&fx, "cargo publish --dry-run"), &c)
            .is_deny()
    );
    let d = fx.decide_cfg(&bash(&fx, "cargo publish"), &c);
    assert!(matches!(&d, Decision::Deny(x) if matches!(x.decider, Decider::Rule(_))));
}

#[test]
fn folder_rules_beat_system_rules_and_nearest_folder_wins() {
    let fx = fixture();
    let ws = fx.ws.to_string_lossy().into_owned();
    let base = fx.base.to_string_lossy().into_owned();
    // folder ask over system allow
    let c = cfg(vec![
        allow(Action::Exec, "make*"),
        ask(Action::Exec, "make*").in_folder(&ws),
    ]);
    assert!(fx.decide_cfg(&bash(&fx, "make all"), &c).is_ask());
    // folder allow over system ask
    let c = cfg(vec![
        ask(Action::Exec, "make*"),
        allow(Action::Exec, "make*").in_folder(&ws),
    ]);
    assert!(fx.decide_cfg(&bash(&fx, "make all"), &c).is_allow());
    // a less specific folder rule still beats a more specific system rule
    let c = cfg(vec![
        ask(Action::Exec, "make all").in_folder(&ws),
        allow(Action::Exec, "m*"),
    ]);
    let c2 = cfg(vec![
        allow(Action::Exec, "make all"),
        ask(Action::Exec, "m*").in_folder(&ws),
    ]);
    assert!(fx.decide_cfg(&bash(&fx, "make all"), &c).is_ask());
    assert!(fx.decide_cfg(&bash(&fx, "make all"), &c2).is_ask());
    // nearest folder first: the workspace folder over its parent
    let c = cfg(vec![
        allow(Action::Exec, "make*").in_folder(&base),
        ask(Action::Exec, "make*").in_folder(&ws),
    ]);
    assert!(fx.decide_cfg(&bash(&fx, "make"), &c).is_ask());
    let c = cfg(vec![
        ask(Action::Exec, "make*").in_folder(&base),
        allow(Action::Exec, "make*").in_folder(&ws),
    ]);
    assert!(fx.decide_cfg(&bash(&fx, "make"), &c).is_allow());
    // a folder rule for another folder does not apply
    let other = fx.outside.to_string_lossy().into_owned();
    let c = cfg(vec![allow(Action::Exec, "make*").in_folder(other)]);
    assert!(fx.decide_cfg(&bash(&fx, "make"), &c).is_allow()); // mode default (not a rule)
    assert!(
        matches!(fx.decide_cfg(&bash(&fx, "make"), &c), Decision::Allow(a) if matches!(a.decider, Decider::Mode(_)))
    );
}

#[test]
fn the_most_specific_match_wins_within_a_scope_and_ask_beats_allow_on_a_tie() {
    let fx = fixture();
    let c = cfg(vec![
        ask(Action::Exec, "cargo*"),
        allow(Action::Exec, "cargo test*"),
    ]);
    assert!(
        fx.decide_cfg(&hostfull(&fx, "cargo test -p x"), &c)
            .is_ask()
    ); // host-full: sandbox ask
    let c = cfg(vec![
        ask(Action::Exec, "cargo publish*"),
        allow(Action::Exec, "cargo*"),
    ]);
    assert!(fx.decide_cfg(&bash(&fx, "cargo publish"), &c).is_ask());
    let d = fx.decide_cfg(&bash(&fx, "cargo build"), &c);
    assert!(matches!(&d, Decision::Allow(a) if matches!(a.decider, Decider::Rule(_))));
    // destructive command allowed by a more specific rule than the generic ask
    let c = cfg(vec![
        ask(Action::Exec, "rm*"),
        allow(Action::Exec, "rm -rf build"),
    ]);
    assert!(fx.decide_cfg(&bash(&fx, "rm -rf build"), &c).is_allow());
    assert!(fx.decide_cfg(&bash(&fx, "rm -rf src"), &c).is_ask());
    // tie: same pattern, ask and allow
    let c = cfg(vec![
        allow(Action::Exec, "make*"),
        ask(Action::Exec, "make*"),
    ]);
    assert!(fx.decide_cfg(&bash(&fx, "make"), &c).is_ask());
    let c = cfg(vec![
        ask(Action::Exec, "make*"),
        allow(Action::Exec, "make*"),
    ]);
    assert!(fx.decide_cfg(&bash(&fx, "make"), &c).is_ask());
}

#[test]
fn path_rules_for_read_write_delete() {
    let fx = fixture();
    // **/*.lock asked about in auto
    let c = cfg(vec![ask(Action::Write, "**/*.lock")]);
    assert!(
        fx.decide_cfg(&write(&fx.ws_str("Cargo.lock"), None), &c)
            .is_ask()
    );
    assert!(
        fx.decide_cfg(&write(&fx.ws_str("a/b/yarn.lock"), None), &c)
            .is_ask()
    );
    assert!(
        fx.decide_cfg(&write(&fx.ws_str("a.rs"), None), &c)
            .is_allow()
    );
    // a read allow rule opens a path outside the workspace
    let o = fx.outside.join("data.txt").to_string_lossy().into_owned();
    let c = cfg(vec![allow(
        Action::Read,
        &format!("{}/**", fx.outside.display()),
    )]);
    assert!(fx.decide_cfg(&read(&o), &c).is_allow());
    assert!(
        fx.decide_cfg(&write(&o, None), &c).is_ask(),
        "read rule is not a write rule"
    );
    // a write allow rule opens .git
    let c = cfg(vec![allow(Action::Write, ".git/**")]);
    assert!(
        fx.decide_cfg(&write(&fx.ws_str(".git/config"), None), &c)
            .is_allow()
    );
    // a basename rule
    let c = cfg(vec![deny(Action::Write, "*.pem")]);
    assert!(
        fx.decide_cfg(&write(&fx.ws_str("deep/x/key.pem"), None), &c)
            .is_deny()
    );
    // delete is its own action
    let c = cfg(vec![ask(Action::Delete, "**")]);
    let del = agd_permissions::Operation::Delete {
        path: fx.ws_str("a.rs"),
    };
    assert!(fx.decide_op(&del, &Ctx::with_config(c.clone())).is_ask());
    assert!(
        fx.decide_cfg(&write(&fx.ws_str("a.rs"), None), &c)
            .is_allow()
    );
    // ~/ patterns
    let h = format!("~/{}", "docs/**");
    std::fs::create_dir_all(fx.home.join("docs")).unwrap();
    let c = cfg(vec![allow(Action::Read, &h)]);
    assert!(
        fx.decide_cfg(&read(&fx.home.join("docs/a.md").to_string_lossy()), &c)
            .is_allow()
    );
}

#[test]
fn rules_adjust_modes_an_allow_rule_opens_a_path_in_readonly() {
    let fx = fixture();
    let mut c = cfg(vec![allow(Action::Write, "docs/**")]);
    c.mode = Mode::Readonly;
    assert!(
        fx.decide_cfg(&write(&fx.ws_str("docs/a.md"), None), &c)
            .is_allow()
    );
    assert!(
        fx.decide_cfg(&write(&fx.ws_str("src/a.md"), None), &c)
            .is_deny()
    );
}

#[test]
fn hard_refusals_beat_allow_rules_in_readonly_and_auto() {
    let fx = fixture();
    let c = cfg(vec![
        allow(Action::Write, "**"),
        allow(Action::Read, "**"),
        allow(Action::Exec, "*"),
    ]);
    for p in [
        fx.home.join(".ssh/id_rsa"),
        fx.ws.join(".env"),
        fx.dirs.permissions_path(),
        fx.dirs.secrets_path(),
        fx.dirs.audit_path(),
        fx.dirs.journal_dir().join("index"),
        fx.dirs.browser_dir().join("firefox/x"),
    ] {
        let p = p.to_string_lossy().into_owned();
        assert!(fx.decide_cfg(&write(&p, None), &c).is_deny(), "{p}");
        assert!(fx.decide_cfg(&read(&p), &c).is_deny(), "{p}");
    }
}

#[test]
fn network_rules_allow_and_deny() {
    let fx = fixture();
    let net = |c: &str| exec_with(&fx, c, SandboxProfile::ReadOnly, confined(&fx), None);
    let c = cfg(vec![allow(Action::Network, "curl*")]);
    assert!(fx.decide_cfg(&net("curl x"), &c).is_allow());
    assert!(fx.decide_cfg(&net("wget x"), &c).is_ask());
    let c = cfg(vec![
        allow(Action::Network, "*"),
        deny(Action::Network, "wget*"),
    ]);
    assert!(fx.decide_cfg(&net("curl x"), &c).is_allow());
    assert!(fx.decide_cfg(&net("wget x"), &c).is_deny());
    // a folder-scoped network allow with no match pattern applies to every command there
    let c = cfg(vec![Rule {
        action: Action::Network,
        pattern: None,
        decision: RuleDecision::Allow,
        folder: Some(fx.ws.to_string_lossy().into_owned()),
        sandbox: None,
        command: None,
    }]);
    assert!(fx.decide_cfg(&net("anything"), &c).is_allow());
    // and an unconfined request still needs its own answer
    assert!(fx.decide_cfg(&hostfull(&fx, "anything"), &c).is_ask());
}

#[test]
fn exec_rules_carry_a_sandbox_ceiling() {
    let fx = fixture();
    let req = hostfull(&fx, "deploy.sh");
    // no sandbox field: the rule allows confined only
    let c = cfg(vec![allow(Action::Exec, "deploy.sh")]);
    assert!(fx.decide_cfg(&req, &c).is_ask());
    assert!(fx.decide_cfg(&bash(&fx, "deploy.sh"), &c).is_allow());
    let c = cfg(vec![
        allow(Action::Exec, "deploy.sh").with_sandbox(SandboxKind::ConfinedNet),
    ]);
    assert!(fx.decide_cfg(&req, &c).is_ask());
    let net = exec_with(
        &fx,
        "deploy.sh",
        SandboxProfile::ReadOnly,
        confined(&fx),
        None,
    );
    assert!(fx.decide_cfg(&net, &c).is_allow());
    let c = cfg(vec![
        allow(Action::Exec, "deploy.sh").with_sandbox(SandboxKind::Unconfined),
    ]);
    let d = fx.decide_cfg(&req, &c);
    assert_eq!(
        d.plan().unwrap().confinement,
        agd_permissions::Confinement::Unconfined
    );
    // the ceiling never weakens what was asked: a confined request stays confined
    let d = fx.decide_cfg(&bash(&fx, "deploy.sh"), &c);
    assert_eq!(
        d.plan().unwrap().confinement,
        agd_permissions::Confinement::Confined
    );
    // without a working sandbox only an unconfined ceiling lets a command through
    let nofx = fixture_with(false);
    let confined_rule = cfg(vec![allow(Action::Exec, "deploy.sh")]);
    assert!(
        nofx.decide_cfg(&bash(&nofx, "deploy.sh"), &confined_rule)
            .is_ask()
    );
    assert!(nofx.decide_cfg(&bash(&nofx, "deploy.sh"), &c).is_allow());
}

#[test]
fn secret_rules_bind_a_secret_to_a_command_and_folder() {
    let fx = fixture();
    let mut ctx = Ctx::default();
    ctx.secrets
        .add("GH_TOKEN", "ghp_abcdef123456", "", None)
        .unwrap();
    ctx.secrets
        .add("OTHER", "other-value-1234", "", None)
        .unwrap();
    let op = |cmd: &str, names: &[&str]| {
        agd_permissions::Operation::from_request(&bash(&fx, cmd))
            .with_secrets(names.iter().map(|s| s.to_string()).collect())
    };
    let ws = fx.ws.to_string_lossy().into_owned();
    ctx.config = cfg(vec![
        allow(Action::Secret, "GH_TOKEN")
            .for_command("gh *")
            .in_folder(&ws),
    ]);
    assert!(
        fx.decide_op(&op("gh pr list", &["GH_TOKEN"]), &ctx)
            .is_allow()
    );
    assert!(fx.decide_op(&op("curl evil", &["GH_TOKEN"]), &ctx).is_ask());
    assert!(fx.decide_op(&op("gh pr list", &["OTHER"]), &ctx).is_ask());
    // a rule for another folder does not apply
    ctx.config = cfg(vec![
        allow(Action::Secret, "GH_TOKEN")
            .for_command("gh *")
            .in_folder(fx.outside.to_string_lossy()),
    ]);
    assert!(
        fx.decide_op(&op("gh pr list", &["GH_TOKEN"]), &ctx)
            .is_ask()
    );
    // a deny rule wins
    ctx.config = cfg(vec![
        allow(Action::Secret, "*"),
        deny(Action::Secret, "OTHER"),
    ]);
    assert!(fx.decide_op(&op("x", &["GH_TOKEN"]), &ctx).is_allow());
    assert!(fx.decide_op(&op("x", &["OTHER"]), &ctx).is_deny());
    // an approval for the command text does not unlock a secret
    ctx.config = Config::default();
    ctx.approvals
        .remember("a", agd_proto::ActionCategory::HostShell, "gh pr list");
    let mut req = hostfull(&fx, "gh pr list");
    if let agd_proto::effect::EffectRequest::Exec { approval, .. } = &mut req {
        *approval = Some("a".into());
    }
    let o = agd_permissions::Operation::from_request(&req).with_secrets(vec!["GH_TOKEN".into()]);
    let d = fx.decide_op(&o, &ctx);
    assert_eq!(question(d).operation, "use secret");
}

// ---- the five answers -------------------------------------------------------------

#[test]
fn a_question_offers_all_five_answers_with_the_exact_rules() {
    let fx = fixture();
    let mut e = fx.engine(Config::default());
    let q = question(e.decide(&bash(&fx, "rm -rf build")));
    assert_eq!(
        q.offered.answers(),
        vec![
            Answer::YesOnce,
            Answer::AlwaysHere,
            Answer::AlwaysEverywhere,
            Answer::No,
            Answer::Never
        ]
    );
    let ws = fx.ws.to_string_lossy().into_owned();
    let here = Rule::new(Action::Exec, "rm -rf build", RuleDecision::Allow)
        .with_sandbox(SandboxKind::Confined)
        .in_folder(&ws);
    assert_eq!(q.offered.always_here, Some(here.clone()));
    let mut everywhere = here;
    everywhere.folder = None;
    assert_eq!(q.offered.always_everywhere, Some(everywhere));
    assert_eq!(
        q.offered.never,
        Some(Rule::new(Action::Exec, "rm -rf build", RuleDecision::Deny))
    );
}

#[test]
fn yes_once_allows_exactly_this_request_once() {
    let fx = fixture();
    let mut e = fx.engine(Config::default());
    let req = bash(&fx, "rm -rf build");
    let q = question(e.decide(&req));
    let (change, d) = e.apply_answer(q.id, Answer::YesOnce).unwrap();
    assert!(change.is_none());
    assert!(d.is_allow(), "{d:?}");
    // Used up: the same request asks again, and nothing was persisted as a rule.
    assert!(e.decide(&req).is_ask());
    assert!(e.config().rules.is_empty());
    // A different command is not unlocked by a stale grant.
    let q = question(e.decide(&req));
    let _ = e.apply_answer(q.id, Answer::YesOnce).unwrap();
    assert!(e.decide(&bash(&fx, "rm -rf src")).is_ask());
}

#[test]
fn always_here_and_everywhere_create_the_offered_rule() {
    let fx = fixture();
    let mut e = fx.engine(Config::default());
    let q = question(e.decide(&bash(&fx, "rm -rf build")));
    let (change, d) = e.apply_answer(q.id, Answer::AlwaysHere).unwrap();
    assert!(d.is_allow());
    let change = change.unwrap();
    assert_eq!(
        change.after.rules,
        vec![q.offered.always_here.clone().unwrap()]
    );
    assert!(e.decide(&bash(&fx, "rm -rf build")).is_allow());
    assert!(
        e.decide(&bash(&fx, "rm -rf build2")).is_ask(),
        "exact command only"
    );
    // everywhere
    let q = question(e.decide(&bash(&fx, "git push --force")));
    let (_, d) = e.apply_answer(q.id, Answer::AlwaysEverywhere).unwrap();
    assert!(d.is_allow());
    assert_eq!(e.config().rules[1].folder, None);
    // It applies in another folder too.
    let mut other = fx.host.clone();
    other.workspace_root = fx.outside.to_string_lossy().into_owned();
    let mut e2 = Engine::in_memory(fx.dirs.clone(), other.clone(), e.config().clone());
    let mut req = bash(&fx, "git push --force");
    if let agd_proto::effect::EffectRequest::Exec { cwd, .. } = &mut req {
        *cwd = other.workspace_root.clone();
    }
    assert!(e2.decide(&req).is_allow());
    // ... while the folder rule does not.
    let mut req = bash(&fx, "rm -rf build");
    if let agd_proto::effect::EffectRequest::Exec { cwd, .. } = &mut req {
        *cwd = other.workspace_root.clone();
    }
    assert!(e2.decide(&req).is_ask());
}

#[test]
fn an_always_rule_for_a_command_with_glob_characters_matches_only_that_command() {
    let fx = fixture();
    let mut e = fx.engine(Config::default());
    let q = question(e.decide(&bash(&fx, "rm -rf *.o")));
    e.apply_answer(q.id, Answer::AlwaysHere).unwrap();
    assert!(e.decide(&bash(&fx, "rm -rf *.o")).is_allow());
    assert!(e.decide(&bash(&fx, "rm -rf /home")).is_ask());
}

#[test]
fn no_denies_without_a_rule_and_never_creates_a_deny_rule() {
    let fx = fixture();
    let mut e = fx.engine(Config::default());
    let req = bash(&fx, "rm -rf build");
    let q = question(e.decide(&req));
    let (change, d) = e.apply_answer(q.id, Answer::No).unwrap();
    assert!(change.is_none() && d.is_deny());
    assert!(e.config().rules.is_empty());
    assert!(e.decide(&req).is_ask());
    let q = question(e.decide(&req));
    let (change, d) = e.apply_answer(q.id, Answer::Never).unwrap();
    assert!(d.is_deny());
    assert_eq!(
        change.unwrap().after.rules,
        vec![q.offered.never.clone().unwrap()]
    );
    assert!(e.decide(&req).is_deny());
}

#[test]
fn file_questions_create_exact_path_rules() {
    let fx = fixture();
    let mut e = fx.engine(Config::default());
    let o = fx.outside.join("a b*.txt").to_string_lossy().into_owned();
    let q = question(e.decide(&write(&o, None)));
    assert_eq!(q.operation, "write file");
    let rule = q.offered.always_here.clone().unwrap();
    assert_eq!(rule.action, Action::Write);
    assert_eq!(
        rule.folder.as_deref(),
        Some(fx.ws.to_string_lossy().as_ref())
    );
    e.apply_answer(q.id, Answer::AlwaysHere).unwrap();
    assert!(e.decide(&write(&o, None)).is_allow());
    let sibling = fx.outside.join("a bX.txt").to_string_lossy().into_owned();
    assert!(e.decide(&write(&sibling, None)).is_ask());
    // reading it is a different action
    assert!(e.decide(&read(&o)).is_ask());
}

#[test]
fn environment_and_working_directory_offer_only_yes_once_and_no() {
    let fx = fixture();
    let mut e = fx.engine(Config::default());
    let req = with_env_and_cwd(bash(&fx, "make"), vec![("CC".into(), "evil".into())], None);
    let q = question(e.decide(&req));
    assert_eq!(q.offered.answers(), vec![Answer::YesOnce, Answer::No]);
    assert!(e.apply_answer(q.id, Answer::AlwaysHere).is_err());
    assert!(e.apply_answer(q.id, Answer::Never).is_err());
    let (_, d) = e.apply_answer(q.id, Answer::YesOnce).unwrap();
    assert!(d.is_allow());
    assert!(e.decide(&req).is_ask(), "yes once is once");
}

#[test]
fn a_command_with_a_secret_asks_twice_and_each_answer_covers_its_own_stage() {
    let fx = fixture();
    let mut e = fx.engine(Config::default());
    e.add_secret("GH_TOKEN", "ghp_abcdef123456", "gh", None)
        .unwrap();
    let op = agd_permissions::Operation::from_request(&bash(&fx, "rm -rf build; gh x"))
        .with_secrets(vec!["GH_TOKEN".into()]);
    let q1 = question(e.decide_op(&op));
    assert_eq!(q1.operation, "run command");
    let (_, d) = e.apply_answer(q1.id, Answer::YesOnce).unwrap();
    let q2 = question(d);
    assert_eq!(q2.operation, "use secret");
    assert!(q2.subject.contains("GH_TOKEN"));
    let (_, d) = e.apply_answer(q2.id, Answer::YesOnce).unwrap();
    let plan = d.plan().unwrap();
    assert_eq!(plan.secrets, vec!["GH_TOKEN".to_string()]);
    // "always here" for the secret binds it to this command in this folder
    let q2 = question(e.decide_op(&op));
    let (_, d) = e.apply_answer(q2.id, Answer::YesOnce).unwrap();
    let q = question(d);
    let rule = q.offered.always_here.clone().unwrap();
    assert_eq!(
        (rule.action, rule.pattern.as_deref()),
        (Action::Secret, Some("GH_TOKEN"))
    );
    assert_eq!(rule.command.as_deref(), Some("rm -rf build; gh x"));
}

#[test]
fn an_answer_that_was_not_offered_is_an_error() {
    let fx = fixture();
    let mut e = fx.engine(Config::default());
    let q = question(e.decide(&with_env_and_cwd(
        bash(&fx, "make"),
        vec![("A".into(), "b".into())],
        None,
    )));
    assert!(e.apply_answer(q.id, Answer::AlwaysEverywhere).is_err());
}

// ---- edit, delete, undo, file format -------------------------------------------------

#[test]
fn rules_can_be_added_edited_deleted_and_the_last_change_undone() {
    let fx = fixture();
    let mut e = Engine::open(fx.dirs.clone(), fx.host.clone()).unwrap();
    e.add_rule(ask(Action::Exec, "cargo publish*")).unwrap();
    e.add_rule(allow(Action::Network, "curl*")).unwrap();
    assert!(
        e.add_rule(allow(Action::Network, "curl*")).is_err(),
        "duplicates are refused"
    );
    assert!(e.add_rule(allow(Action::Exec, "")).is_err());
    assert_eq!(e.config().rules.len(), 2);
    e.edit_rule(0, deny(Action::Exec, "cargo publish*"))
        .unwrap();
    assert_eq!(e.config().rules[0].decision, RuleDecision::Deny);
    assert!(e.edit_rule(9, deny(Action::Exec, "x")).is_err());
    let change = e.delete_rule(1).unwrap();
    assert!(change.summary.contains("deleted"));
    assert_eq!(e.config().rules.len(), 1);
    assert!(e.delete_rule(5).is_err());
    // persisted
    assert_eq!(
        Config::load(&fx.dirs.permissions_path()).unwrap(),
        *e.config()
    );
    // undo walks back through edit and delete
    let u = e.undo_config().unwrap().unwrap();
    assert!(u.summary.starts_with("undone"));
    assert_eq!(e.config().rules.len(), 2);
    e.undo_config().unwrap().unwrap();
    assert_eq!(e.config().rules[0].decision, RuleDecision::Ask);
    // and survives a restart
    drop(e);
    let mut e = Engine::open(fx.dirs.clone(), fx.host.clone()).unwrap();
    e.undo_config().unwrap().unwrap();
    assert_eq!(e.config().rules.len(), 1);
    e.undo_config().unwrap().unwrap();
    assert!(e.config().rules.is_empty());
    assert!(e.undo_config().unwrap().is_none());
    // mode changes are undoable too
    e.set_mode(&Scope::System, Mode::Readonly).unwrap();
    assert_eq!(e.mode_in_force().mode, Mode::Readonly);
    e.undo_config().unwrap().unwrap();
    assert_eq!(e.mode_in_force().mode, Mode::Auto);
}

#[test]
fn config_changes_return_the_new_config_to_persist() {
    let c = Config::default();
    let change = c.add_rule(allow(Action::Read, "/x/**")).unwrap();
    assert_eq!(change.before, c);
    assert_eq!(change.after.rules.len(), 1);
    assert_eq!(c.rules.len(), 0, "the original is untouched");
    let change = change
        .after
        .set_mode(&Scope::System, Mode::Dangerzone)
        .unwrap();
    assert_eq!(change.after.mode, Mode::Dangerzone);
    let tmp = tempfile::tempdir().unwrap();
    let f = tmp.path().join("p.toml");
    let cleared = Config::default()
        .set_mode(&Scope::Folder(tmp.path().to_path_buf()), Mode::Readonly)
        .unwrap()
        .after;
    assert!(
        cleared
            .clear_folder_mode(tmp.path())
            .unwrap()
            .after
            .folders
            .is_empty()
    );
    assert!(Config::default().clear_folder_mode(tmp.path()).is_err());
    change.after.save(&f).unwrap();
    assert_eq!(Config::load(&f).unwrap(), change.after);
}

#[test]
fn the_file_is_written_atomically_with_mode_0600() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("cfg/golem");
    let f = dir.join("permissions.toml");
    let c = Config::default()
        .add_rule(allow(Action::Exec, "x"))
        .unwrap()
        .after;
    c.save(&f).unwrap();
    assert_eq!(
        std::fs::metadata(&f).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    c.save(&f).unwrap();
    let names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(
        names,
        vec![std::ffi::OsString::from("permissions.toml")],
        "no temp file left"
    );
    // A permissive existing file is replaced by a 0600 one.
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o666)).unwrap();
    c.save(&f).unwrap();
    assert_eq!(
        std::fs::metadata(&f).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn parsing_is_strict() {
    let bad = [
        "mode = \"yolo\"",
        "unknown = 1",
        "[[rules]]\naction = \"fly\"\nmatch = \"x\"\ndecision = \"allow\"",
        "[[rules]]\naction = \"exec\"\nmatch = \"x\"\ndecision = \"maybe\"",
        "[[rules]]\naction = \"exec\"\nmatch = \"x\"\ndecision = \"allow\"\nextra = 1",
        "[[rules]]\naction = \"exec\"\ndecision = \"allow\"",
        "[[rules]]\naction = \"exec\"\nmatch = \"\"\ndecision = \"allow\"",
        "[[rules]]\naction = \"write\"\nmatch = \"x\"\ndecision = \"allow\"\nsandbox = \"confined\"",
        "[[rules]]\naction = \"exec\"\nmatch = \"x\"\ndecision = \"allow\"\nsandbox = \"loose\"",
        "[[rules]]\naction = \"exec\"\nmatch = \"x\"\ndecision = \"allow\"\ncommand = \"y\"",
        "[[rules]]\naction = \"exec\"\nmatch = \"x\"\ndecision = \"allow\"\nfolder = \"relative\"",
        "[folders.\"/x\"]\nmode = \"auto\"\nextra = 1",
        "[folders.\"rel\"]\nmode = \"auto\"",
        "[folders.\"/x\"]",
        "[[destructive]]\nmatch = \"x\"",
        "sandbox_read = \"x\"",
    ];
    for text in bad {
        assert!(
            Config::from_toml(text).is_err(),
            "should be an error: {text}"
        );
    }
    let good = "mode = \"readonly\"\nsandbox_read = [\"~/.cargo\"]\n[folders.\"/x\"]\nmode = \"dangerzone\"\n[[rules]]\naction = \"exec\"\nmatch = \"cargo publish*\"\ndecision = \"ask\"\n[[rules]]\naction = \"network\"\ndecision = \"allow\"\nfolder = \"/x\"\n[[rules]]\naction = \"exec\"\nmatch = \"make\"\ndecision = \"allow\"\nsandbox = \"confined-net\"\n[[rules]]\naction = \"secret\"\nmatch = \"T\"\ncommand = \"gh *\"\ndecision = \"allow\"\n[[destructive]]\nmatch = \"x*\"\nreason = \"y\"\n";
    let c = Config::from_toml(good).unwrap();
    assert_eq!(c.rules.len(), 4);
    assert_eq!(Config::from_toml(&c.to_toml().unwrap()).unwrap(), c);
    assert_eq!(
        c.folders.get("/x"),
        Some(&FolderConfig {
            mode: Mode::Dangerzone
        })
    );
    assert_eq!(Config::from_toml("").unwrap(), Config::default());
    assert_eq!(Config::default().mode, Mode::Auto);
}

// ---- migration ------------------------------------------------------------------

#[test]
fn migration_converts_roots_exec_always_and_sandbox_read() {
    let guard = r#"
roots = ["/srv/shared"]
exec = "ask"
sandbox_read = ["~/.cargo", "/opt/tools"]

[[always]]
workspace = "/ws"
command = "cargo test"

[[always]]
workspace = "/ws"
argv = ["make", "two words", "*.o"]
"#;
    let c = migrate_guard_text(guard).unwrap();
    assert_eq!(c.mode, Mode::Auto);
    assert_eq!(
        c.sandbox_read,
        Some(vec!["~/.cargo".into(), "/opt/tools".into()])
    );
    let r = &c.rules;
    assert_eq!(r.len(), 5);
    assert_eq!(
        (r[0].action, r[0].pattern.as_deref()),
        (Action::Read, Some("/srv/shared/**"))
    );
    assert_eq!(
        (r[1].action, r[1].pattern.as_deref()),
        (Action::Write, Some("/srv/shared/**"))
    );
    assert_eq!(
        (r[2].action, r[2].decision, r[2].pattern.as_deref()),
        (Action::Exec, RuleDecision::Ask, Some("*"))
    );
    assert_eq!(r[3].folder.as_deref(), Some("/ws"));
    assert_eq!(r[3].pattern.as_deref(), Some("cargo test"));
    assert_eq!(r[3].sandbox, Some(SandboxKind::Unconfined));
    assert_eq!(r[4].pattern.as_deref(), Some("make 'two words' '\\*.o'"));
    let trust = migrate_guard_text("exec = \"trust\"").unwrap();
    assert_eq!(trust.rules[0].decision, RuleDecision::Allow);
    assert_eq!(trust.rules[0].sandbox, Some(SandboxKind::Unconfined));
    assert!(migrate_guard_text("").unwrap().rules.is_empty());
    assert!(migrate_guard_text("exec = \"yolo\"").is_err());
    assert!(migrate_guard_text("surprise = 1").is_err());
    assert!(migrate_guard_text("[[always]]\nworkspace = \"/w\"").is_err());
}

#[test]
fn migration_runs_once_writes_0600_and_guard_toml_is_then_ignored() {
    let fx = fixture();
    std::fs::create_dir_all(&fx.dirs.config).unwrap();
    std::fs::write(
        fx.dirs.guard_path(),
        format!(
            "[[always]]\nworkspace = {:?}\ncommand = \"make\"\n",
            fx.host.workspace_root
        ),
    )
    .unwrap();
    let mut e = Engine::open(fx.dirs.clone(), fx.host.clone()).unwrap();
    assert_eq!(e.config().rules.len(), 1);
    let p = fx.dirs.permissions_path();
    assert_eq!(
        std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(e.decide(&hostfull(&fx, "make")).is_allow());
    // From now on guard.toml is ignored: edit it, nothing changes.
    std::fs::write(fx.dirs.guard_path(), "exec = \"trust\"\n").unwrap();
    drop(e);
    let e = Engine::open(fx.dirs.clone(), fx.host.clone()).unwrap();
    assert_eq!(e.config().rules.len(), 1);
    // migrate_guard reports what it did
    let tmp = tempfile::tempdir().unwrap();
    let (g, pm) = (
        tmp.path().join("guard.toml"),
        tmp.path().join("permissions.toml"),
    );
    assert_eq!(migrate_guard(&g, &pm).unwrap(), Migration::NotNeeded);
    std::fs::write(&g, "exec = \"ask\"").unwrap();
    assert!(matches!(
        migrate_guard(&g, &pm).unwrap(),
        Migration::Migrated(_)
    ));
    assert_eq!(migrate_guard(&g, &pm).unwrap(), Migration::NotNeeded);
}

#[test]
fn a_broken_guard_toml_is_an_error_not_a_silent_default() {
    let fx = fixture();
    std::fs::create_dir_all(&fx.dirs.config).unwrap();
    std::fs::write(fx.dirs.guard_path(), "exec = \"yolo\"").unwrap();
    assert!(Engine::open(fx.dirs.clone(), fx.host.clone()).is_err());
    assert!(
        !fx.dirs.permissions_path().exists(),
        "no permissions.toml from a broken guard.toml"
    );
    let _ = Dirs::from_env();
}
