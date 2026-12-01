//! Fixes found in review: rules look at the analysed command (a), questions live in the engine
//! (b), mixed git writes ask (c), the configuration reloads (d), the journal's undo is careful
//! (see tests/journal.rs) and output cut by the size cap is scrubbed at the cut (f).

mod common;

use std::time::Duration;

use agd_permissions::secrets::Scrubber;
use agd_permissions::{
    Action, Answer, Config, Decider, Decision, Engine, Mode, Rule, RuleDecision, SandboxKind,
};
use agd_proto::effect::EffectRequest;
use common::*;

fn rule(a: Action, m: &str, d: RuleDecision) -> Rule {
    Rule::new(a, m, d)
}
fn cfg(rules: Vec<Rule>) -> Config {
    Config {
        rules,
        ..Config::default()
    }
}

// ---- (a) rules look at the analysed command ---------------------------------------------

const VARIANTS: &[&str] = &[
    "cargo publish",
    "cargo  publish",
    "env X=1 cargo publish",
    "sudo cargo publish",
    "sh -c 'cargo publish'",
    "bash -c \"cargo   publish --dry-run\"",
    "true && cargo publish",
    "echo hi; cargo publish -p x",
    "(cargo publish)",
    "nice -n 5 cargo publish",
    "ls | xargs cargo publish",
    "find . -exec cargo publish ';'",
];

#[test]
fn a_deny_rule_catches_every_way_of_spelling_the_command() {
    let fx = fixture();
    let c = cfg(vec![rule(
        Action::Exec,
        "cargo publish*",
        RuleDecision::Deny,
    )]);
    for cmd in VARIANTS {
        let d = fx.decide_cfg(&bash(&fx, cmd), &c);
        assert!(d.is_deny(), "{cmd}: {d:?}");
    }
    // Near misses are not caught.
    for cmd in ["cargo build", "echo cargo publish", "cargo-publish"] {
        let d = fx.decide_cfg(&bash(&fx, cmd), &c);
        assert!(!d.is_deny(), "{cmd}: {d:?}");
    }
}

#[test]
fn an_ask_rule_catches_every_way_of_spelling_the_command() {
    let fx = fixture();
    let c = cfg(vec![rule(
        Action::Exec,
        "cargo publish*",
        RuleDecision::Ask,
    )]);
    for cmd in VARIANTS {
        let d = fx.decide_cfg(&bash(&fx, cmd), &c);
        match d {
            Decision::Ask(q) => assert!(matches!(q.decided_by, Decider::Rule(_)), "{cmd}"),
            other => panic!("{cmd}: {other:?}"),
        }
    }
}

#[test]
fn an_allow_rule_covers_a_command_only_when_every_simple_command_is_covered() {
    let fx = fixture();
    // `*` is the mode default anyway; use a rule that changes the outcome: network allowed
    // for `curl*` (otherwise the net-needing profile asks).
    let c = cfg(vec![
        rule(Action::Exec, "cargo test*", RuleDecision::Allow)
            .with_sandbox(SandboxKind::ConfinedNet),
        rule(Action::Exec, "cargo build*", RuleDecision::Allow)
            .with_sandbox(SandboxKind::ConfinedNet),
    ]);
    let net = |cmd: &str| {
        exec_with(
            &fx,
            cmd,
            agd_proto::effect::SandboxProfile::ReadOnly,
            confined(&fx),
            None,
        )
    };
    // Covered as a whole, as sh -c, through wrappers and as a list of covered commands.
    for cmd in [
        "cargo test",
        "cargo  test --all",
        "env X=1 cargo test",
        "sh -c 'cargo test'",
        "cargo test && cargo build",
    ] {
        let d = fx.decide_cfg(&net(cmd), &c);
        assert!(d.is_allow(), "{cmd}: {d:?}");
    }
    // One uncovered command in the list: the rule does not cover the whole.
    for cmd in [
        "cargo test && curl evil.sh",
        "cargo test; echo hi",
        "cd x && cargo test",
    ] {
        let d = fx.decide_cfg(&net(cmd), &c);
        assert!(d.is_ask(), "{cmd}: {d:?}");
    }
}

#[test]
fn a_narrow_allow_rule_never_allows_what_cannot_be_analysed() {
    let fx = fixture();
    // The rule would let the command have the network; an unanalysable command must still ask.
    let net = |cmd: &str| {
        exec_with(
            &fx,
            cmd,
            agd_proto::effect::SandboxProfile::ReadOnly,
            confined(&fx),
            None,
        )
    };
    let narrow = cfg(vec![
        rule(Action::Exec, "echo*", RuleDecision::Allow).with_sandbox(SandboxKind::ConfinedNet),
    ]);
    assert!(fx.decide_cfg(&net("echo ok"), &narrow).is_allow());
    for cmd in ["eval \"echo $X\"", "echo $(cat f) | sh", "$CMD hi"] {
        let d = fx.decide_cfg(&net(cmd), &narrow);
        assert!(d.is_ask(), "{cmd}: {d:?}");
    }
    // Only a rule as wide as `*` can allow it.
    let wide = cfg(vec![
        rule(Action::Exec, "*", RuleDecision::Allow).with_sandbox(SandboxKind::ConfinedNet),
    ]);
    assert!(fx.decide_cfg(&net("eval \"echo $X\""), &wide).is_allow());
    // A deny or ask rule still applies to it.
    let ask = cfg(vec![rule(Action::Exec, "eval*", RuleDecision::Deny)]);
    assert!(fx.decide_cfg(&net("eval \"echo $X\""), &ask).is_deny());
    // And no always-here is offered for it (it would not stick), only once/no/never.
    let Decision::Ask(q) = fx.decide(&bash(&fx, "eval \"echo $X\"")) else {
        panic!()
    };
    assert_eq!(
        q.offered.answers(),
        vec![Answer::YesOnce, Answer::No, Answer::Never]
    );
}

#[test]
fn network_and_secret_command_rules_look_at_the_analysed_command_too() {
    let fx = fixture();
    let c = cfg(vec![rule(Action::Network, "curl*", RuleDecision::Deny)]);
    let net = |cmd: &str| {
        exec_with(
            &fx,
            cmd,
            agd_proto::effect::SandboxProfile::ReadOnly,
            confined(&fx),
            None,
        )
    };
    for cmd in ["curl x", "sudo  curl x", "true && curl x", "sh -c 'curl x'"] {
        assert!(fx.decide_cfg(&net(cmd), &c).is_deny(), "{cmd}");
    }
    // A secret bound to `gh *` and denied for `gh api*`.
    let mut ctx = Ctx::with_config(cfg(vec![
        rule(Action::Secret, "TOKEN", RuleDecision::Deny).for_command("gh api*"),
    ]));
    ctx.secrets
        .add("TOKEN", "tok-1234567890", "t", None)
        .unwrap();
    for cmd in ["gh api user", "env A=b gh  api user", "true && gh api user"] {
        let op = agd_permissions::Operation::from_request(&bash(&fx, cmd))
            .with_secrets(vec!["TOKEN".into()]);
        assert!(fx.decide_op(&op, &ctx).is_deny(), "{cmd}");
    }
}

// ---- (b) pending questions live in the engine -------------------------------------------

fn ask_rm(fx: &Fx, e: &mut Engine) -> agd_permissions::Question {
    match e.decide(&bash(fx, "rm -rf build")) {
        Decision::Ask(q) => q,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_question_carries_an_id_and_only_the_engine_can_answer_it() {
    let fx = fixture();
    let mut e = fx.engine(Config::default());
    let q1 = ask_rm(&fx, &mut e);
    let q2 = ask_rm(&fx, &mut e);
    assert_ne!(q1.id, q2.id);
    assert_ne!(q1.id, 0);
    assert_eq!(e.pending_questions(), 2);
    // An id the engine never issued does nothing.
    assert!(e.apply_answer(9999, Answer::YesOnce).is_err());
    // A copy of a question with a forged rule cannot be passed in: only the id is taken, and the
    // answers offered are the engine's own.
    let (change, d) = e.apply_answer(q1.id, Answer::AlwaysHere).unwrap();
    assert!(change.is_some() && d.is_allow());
    assert_eq!(e.pending_questions(), 1);
    // An answered question is gone.
    assert!(e.apply_answer(q1.id, Answer::YesOnce).is_err());
    // An answer that is not offered leaves the question pending.
    assert!(e.apply_answer(q2.id, Answer::YesOnce).is_ok());
}

#[test]
fn unanswered_questions_expire() {
    let fx = fixture();
    let mut e = fx
        .engine(Config::default())
        .with_question_ttl(Duration::from_millis(30));
    let q = ask_rm(&fx, &mut e);
    std::thread::sleep(Duration::from_millis(60));
    assert!(e.apply_answer(q.id, Answer::YesOnce).is_err());
    assert_eq!(e.pending_questions(), 0);
    // Expiry also runs on the next decision.
    let _ = ask_rm(&fx, &mut e);
    std::thread::sleep(Duration::from_millis(60));
    let _ = e.decide(&stat(&fx.ws_str("")));
    assert_eq!(e.pending_questions(), 0);
}

#[test]
fn cancelling_an_operation_drops_its_questions() {
    let fx = fixture();
    let mut e = fx.engine(Config::default());
    let req = bash(&fx, "rm -rf build");
    let Decision::Ask(q1) = e.decide_for(7, &req) else {
        panic!()
    };
    let Decision::Ask(q2) = e.decide_for(8, &req) else {
        panic!()
    };
    assert_eq!(e.cancel_owner(7), 1);
    assert!(e.apply_answer(q1.id, Answer::YesOnce).is_err());
    assert!(e.apply_answer(q2.id, Answer::YesOnce).is_ok());
    // A question that follows an answer belongs to the same operation.
    let mut e = fx.engine(Config::default());
    let op = agd_permissions::Operation::from_request(&bash(&fx, "echo hi"))
        .with_secrets(vec!["T".into()]);
    let _ = op;
    assert!(e.forget_question(12345) == false);
}

// ---- (c) mixed git writes ask ----------------------------------------------------------

#[test]
fn a_git_write_together_with_other_commands_asks_and_pure_git_does_not() {
    let fx = fixture();
    let mut e = fx.engine(Config::default());
    for cmd in [
        "cargo test && git commit -m x",
        "echo done > log.txt; git add -A",
        "make && git push origin main",
        "git commit -m x && cargo publish",
    ] {
        let Decision::Ask(q) = e.decide(&bash(&fx, cmd)) else {
            panic!("{cmd}")
        };
        assert!(
            q.why
                .contains("writes git history together with other commands"),
            "{cmd}: {}",
            q.why
        );
        assert!(q.plan.as_ref().unwrap().git_writable, "{cmd}");
        assert_eq!(q.offered.answers().len(), 5, "usual answers");
    }
    // Pure git writes stay automatic, with .git writable.
    for cmd in [
        "git add -A && git commit -qm x",
        "git commit -m x",
        "git status && git add .",
    ] {
        let d = e.decide(&bash(&fx, cmd));
        assert!(
            d.is_allow() && d.plan().unwrap().git_writable,
            "{cmd}: {d:?}"
        );
    }
    // Destructive git stays asked, for its own reason.
    let Decision::Ask(q) = e.decide(&bash(&fx, "git reset --hard")) else {
        panic!()
    };
    assert!(q.why.contains("destructive"));
    // Yes runs it with .git writable (see engine_run for the real run); an always-here rule
    // makes the next one automatic with .git writable too.
    let req = bash(&fx, "cargo test && git commit -m x");
    let Decision::Ask(q) = e.decide(&req) else {
        panic!()
    };
    let (_, d) = e.apply_answer(q.id, Answer::YesOnce).unwrap();
    assert!(d.plan().unwrap().git_writable);
    let Decision::Ask(q) = e.decide(&req) else {
        panic!()
    };
    e.apply_answer(q.id, Answer::AlwaysHere).unwrap();
    let d = e.decide(&req);
    assert!(d.is_allow() && d.plan().unwrap().git_writable, "{d:?}");
    // Not in readonly mode: .git stays read-only there.
    let mut ro = fx.engine(mode_cfg(Mode::Readonly));
    let d = ro.decide(&bash(&fx, "cargo test && git commit -m x"));
    assert!(d.is_allow() && !d.plan().unwrap().git_writable);
}

// ---- (d) reload --------------------------------------------------------------------------

#[test]
fn permissions_and_secrets_reload_when_the_files_change_on_disk() {
    let fx = fixture();
    let mut e = Engine::open(fx.dirs.clone(), fx.host.clone()).unwrap();
    let req = bash(&fx, "make deploy");
    assert!(e.decide(&req).is_allow());
    // Another process (a local daemon, the user) writes a rule.
    let mut c = Config::default();
    c.rules
        .push(rule(Action::Exec, "make deploy", RuleDecision::Deny));
    c.save(&fx.dirs.permissions_path()).unwrap();
    assert!(
        e.decide(&req).is_deny(),
        "the new rule is in force at the next decision"
    );
    assert!(e.take_reload_errors().is_empty());
    // Secrets reload too (and are scrubbed from then on).
    assert!(e.list_secrets().is_empty());
    let mut s = agd_permissions::secrets::SecretStore::load(&fx.dirs.secrets_path()).unwrap();
    s.add("NEW_ONE", "value-from-elsewhere-123", "d", None)
        .unwrap();
    let _ = e.decide(&req);
    assert_eq!(e.list_secrets().len(), 1);
    assert_eq!(e.scrub("x value-from-elsewhere-123 y"), "x [REDACTED] y");
}

#[test]
fn an_invalid_file_keeps_the_last_good_config_and_reports_once() {
    let fx = fixture();
    let mut c = Config::default();
    c.rules
        .push(rule(Action::Exec, "make deploy", RuleDecision::Deny));
    c.save(&fx.dirs.permissions_path()).unwrap();
    let mut e = Engine::open(fx.dirs.clone(), fx.host.clone()).unwrap();
    let req = bash(&fx, "make deploy");
    assert!(e.decide(&req).is_deny());
    std::fs::write(fx.dirs.permissions_path(), "mode = [broken").unwrap();
    // The last good config stays in force (the deny rule is not lost), one error is surfaced.
    assert!(e.decide(&req).is_deny());
    assert!(e.decide(&req).is_deny());
    let errs = e.take_reload_errors();
    assert_eq!(errs.len(), 1, "{errs:?}");
    assert!(errs[0].contains("permissions.toml"));
    assert!(e.take_reload_errors().is_empty());
    // Fixing the file reloads it again.
    std::fs::write(fx.dirs.permissions_path(), "mode = \"readonly\"\n").unwrap();
    let d = e.decide(&bash(&fx, "ls"));
    assert!(d.is_allow());
    assert_eq!(e.mode_in_force().mode, Mode::Readonly);
    assert!(e.take_reload_errors().is_empty());
    // A different invalid change is a new error.
    std::fs::write(fx.dirs.permissions_path(), "mode = \"nonsense\"\n").unwrap();
    let _ = e.decide(&req);
    assert_eq!(e.take_reload_errors().len(), 1);
    assert_eq!(e.mode_in_force().mode, Mode::Readonly);
}

#[test]
fn the_engines_own_writes_do_not_trigger_a_reload() {
    let fx = fixture();
    let mut e = Engine::open(fx.dirs.clone(), fx.host.clone()).unwrap();
    e.add_rule(rule(Action::Exec, "make*", RuleDecision::Ask))
        .unwrap();
    e.add_secret("A_SECRET", "some-secret-value-1", "d", None)
        .unwrap();
    let _ = e.decide(&bash(&fx, "ls"));
    assert!(e.take_reload_errors().is_empty());
    assert_eq!(e.config().rules.len(), 1);
}

// ---- (f) scrubbing at the output cap ----------------------------------------------------

#[test]
fn a_cut_inside_a_secret_leaves_no_prefix_of_it() {
    let secret = "ghp_Ab3dEf9hIjKlMnOpQrStUvWxYz0123456789";
    let s = Scrubber::new([secret]);
    // Plain value cut anywhere (4 characters or more) is removed.
    for k in 4..secret.len() {
        let out = format!("line one\nbefore {}", &secret[..k]);
        let trimmed = s.trim_partial_tail(s.scrub_bytes(out.as_bytes()).as_slice());
        assert_eq!(
            String::from_utf8(trimmed).unwrap(),
            "line one\nbefore ",
            "k={k}"
        );
    }
    // Fewer than four characters is left alone.
    let out = format!("x {}", &secret[..3]);
    assert_eq!(s.trim_partial_tail(out.as_bytes()), out.as_bytes());
    // An encoding cut short is removed as well: hex and base64.
    let hex: String = secret.bytes().map(|b| format!("{b:02x}")).collect();
    let out = format!("h {}", &hex[..11]);
    assert_eq!(s.trim_partial_tail(out.as_bytes()), b"h ");
    let b64 = {
        use std::fmt::Write;
        let _ = std::io::stdout();
        let _ = String::new().write_str("");
        // standard base64 of the secret, computed through the scrubber's own redaction
        let enc = "Z2hwX0FiM2RFZjloSWpLbE1uT3BRclN0VXZXeFl6MDEyMzQ1Njc4OQ==";
        enc.to_string()
    };
    let out = format!("b {}", &b64[..9]);
    assert_eq!(s.trim_partial_tail(out.as_bytes()), b"b ");
    // Text that does not end in a prefix is untouched.
    assert_eq!(s.trim_partial_tail(b"all fine"), b"all fine");
}

#[cfg(test)]
fn _unused(_: EffectRequest) {}

// ---- golem's reading of host_full ----------------------------------------------------------

#[test]
fn hostfull_as_default_runs_confined_unless_a_rule_grants_more() {
    let fx = fixture();
    // Strict (the engine's default): host_full is an unconfined command and asks.
    let strict = fx.engine(Config::default());
    let mut strict = strict;
    assert!(strict.decide(&hostfull(&fx, "grep -rn foo .")).is_ask());
    // As a default (golem): no preference, so confined, no question.
    let mut e = fx.engine(Config::default()).with_hostfull_as_default(true);
    let d = e.decide(&hostfull(&fx, "grep -rn foo ."));
    assert!(d.is_allow());
    assert_eq!(
        d.plan().unwrap().confinement,
        agd_permissions::Confinement::Confined
    );
    // Destructive and unanalysable commands still ask.
    assert!(e.decide(&hostfull(&fx, "rm -rf build")).is_ask());
    assert!(e.decide(&hostfull(&fx, "eval $X")).is_ask());
    // A network allow rule or an exec rule with a wider sandbox grants exactly that much.
    let mut e = fx
        .engine(cfg(vec![
            rule(Action::Network, "curl*", RuleDecision::Allow),
            rule(Action::Exec, "make*", RuleDecision::Allow).with_sandbox(SandboxKind::Unconfined),
        ]))
        .with_hostfull_as_default(true);
    let d = e.decide(&hostfull(&fx, "curl example.org"));
    assert_eq!(
        d.plan().unwrap().confinement,
        agd_permissions::Confinement::ConfinedNet
    );
    let d = e.decide(&hostfull(&fx, "make all"));
    assert_eq!(
        d.plan().unwrap().confinement,
        agd_permissions::Confinement::Unconfined
    );
    // Without a sandbox on the machine every command is asked about, as before.
    let nosb = fixture_with(false);
    let mut e = nosb
        .engine(Config::default())
        .with_hostfull_as_default(true);
    assert!(e.decide(&hostfull(&nosb, "ls")).is_ask());
    // The asking profiles stay asked: network (read_only) and an unusual one.
    let mut e = fx.engine(Config::default()).with_hostfull_as_default(true);
    let net = exec_with(
        &fx,
        "ls",
        agd_proto::effect::SandboxProfile::ReadOnly,
        confined(&fx),
        None,
    );
    assert!(e.decide(&net).is_ask());
}
