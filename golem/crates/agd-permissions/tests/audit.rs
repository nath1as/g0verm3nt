//! The audit log (spec sections 1 and 6).

mod common;

use std::os::unix::fs::PermissionsExt;

use agd_permissions::audit::{AuditLog, Outcome};
use agd_permissions::{Answer, Config, Decision, Engine, Mode};
use common::*;

fn engine_with_log(fx: &Fx, cfg: Config) -> (Engine, std::path::PathBuf) {
    let log = fx.base.join("audit.log");
    (fx.engine(cfg).with_audit(AuditLog::new(log.clone())), log)
}

#[test]
fn one_line_per_decision_kind_with_time_kind_target_decision_and_decider() {
    let fx = fixture();
    let (mut e, log) = engine_with_log(&fx, Config::default());
    let o = fx.outside.join("f").to_string_lossy().into_owned();
    e.decide(&read(&fx.ws_str("a.rs"))); // allow by mode
    e.decide(&write(&o, None)); // ask
    e.decide(&read(&fx.home.join(".ssh/id_rsa").to_string_lossy())); // deny: refusal
    e.decide(&bash(&fx, "cargo build")); // allow exec
    e.add_rule(agd_permissions::Rule::new(
        agd_permissions::Action::Exec,
        "make",
        agd_permissions::RuleDecision::Deny,
    ))
    .unwrap();
    e.decide(&bash(&fx, "make")); // deny by rule
    let lines = e.recent_decisions(20);
    let want = [
        ("read", "allow", "mode: auto · system", fx.ws_str("a.rs")),
        ("write", "ask", "mode: auto · system", o.clone()),
        (
            "read",
            "deny",
            "refusal: access to credential path ~/.ssh is denied",
            fx.home.join(".ssh/id_rsa").to_string_lossy().into_owned(),
        ),
        ("exec", "allow", "mode: auto · system", "cargo build".into()),
        (
            "exec",
            "deny",
            "rule: deny exec \"make\" (system)",
            "make".into(),
        ),
    ];
    assert_eq!(lines.len(), want.len());
    for (l, (kind, decision, by, target)) in lines.iter().zip(want) {
        assert_eq!(l.kind, kind);
        assert_eq!(l.decision, decision);
        assert!(l.decided_by.starts_with(by), "{} vs {by}", l.decided_by);
        assert_eq!(l.target, target);
        assert!(l.time.len() == 20 && l.time.ends_with('Z'), "{}", l.time);
    }
    // The raw file: five tab-separated columns per line, mode 0600.
    let text = std::fs::read_to_string(&log).unwrap();
    assert_eq!(text.lines().count(), 5);
    for line in text.lines() {
        assert_eq!(line.split('\t').count(), 5, "{line}");
    }
    assert_eq!(
        std::fs::metadata(&log).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn answers_are_audited_too() {
    let fx = fixture();
    let (mut e, _log) = engine_with_log(&fx, Config::default());
    let Decision::Ask(q) = e.decide(&bash(&fx, "rm -rf x")) else {
        panic!()
    };
    e.apply_answer(q.id, Answer::YesOnce).unwrap();
    let lines = e.recent_decisions(10);
    let kinds: Vec<_> = lines.iter().map(|l| l.decision.as_str()).collect();
    assert_eq!(kinds, vec!["ask", "answered", "allow"]);
    assert!(lines[1].decided_by.contains("YesOnce"));
}

#[test]
fn no_file_content_and_no_secret_values_reach_the_log() {
    let fx = fixture();
    let (mut e, log) = engine_with_log(&fx, mode_cfg(Mode::Auto));
    e.add_secret("TOK", "sup3r-s3cret-value", "", None).unwrap();
    // A command that carries the value literally, in base64 and in hex.
    let b64 = "c3VwM3ItczNjcmV0LXZhbHVl";
    e.decide(&bash(&fx, "curl -H 'Authorization: sup3r-s3cret-value' x"));
    e.decide(&bash(&fx, &format!("echo {b64}")));
    // A write: only the path is logged, never the content.
    let mut req = write(&fx.ws_str("a.txt"), None);
    if let agd_proto::effect::EffectRequest::FsWrite { content, .. } = &mut req {
        *content = agd_proto::effect::FileContent::Utf8("FILE-CONTENT-MARKER".into());
    }
    e.decide(&req);
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(
        !text.contains("sup3r-s3cret-value") && !text.contains(b64),
        "{text}"
    );
    assert!(text.contains("[REDACTED]"));
    assert!(!text.contains("FILE-CONTENT-MARKER"));
}

#[test]
fn control_characters_in_targets_cannot_forge_lines() {
    let fx = fixture();
    let (mut e, log) = engine_with_log(&fx, Config::default());
    e.decide(&bash(
        &fx,
        "echo hi\n2026-01-01T00:00:00Z\texec\tallow\tforged\tx",
    ));
    let text = std::fs::read_to_string(&log).unwrap();
    assert_eq!(text.lines().count(), 1, "{text:?}");
    assert_eq!(text.lines().next().unwrap().split('\t').count(), 5);
}

#[test]
fn rotation_at_the_size_limit_keeps_one_previous_file() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("audit.log");
    let log = AuditLog::new(path.clone()).with_max_bytes(300);
    for i in 0..40 {
        log.record_at(
            1_000_000 + i,
            "read",
            Outcome::Allow,
            "mode: auto",
            &format!("/path/{i}"),
        );
    }
    let rotated = tmp.path().join("audit.log.1");
    assert!(rotated.exists());
    assert!(std::fs::metadata(&path).unwrap().len() < 400);
    assert!(std::fs::metadata(&rotated).unwrap().len() >= 300);
    assert_eq!(
        std::fs::metadata(&rotated).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::read_dir(tmp.path()).unwrap().count(),
        2,
        "only one previous file"
    );
    // recent() spans the rotation.
    let recent = log.recent(1000);
    assert_eq!(recent.last().unwrap().target, "/path/39");
    assert!(recent.len() >= 5);
    assert_eq!(log.errors(), 0);
}

#[test]
fn an_unwritable_log_never_fails_the_operation_it_counts_errors() {
    let tmp = tempfile::tempdir().unwrap();
    // The log path is a directory: every append fails.
    let path = tmp.path().join("audit.log");
    std::fs::create_dir(&path).unwrap();
    let fx = fixture();
    let mut e = fx.engine(Config::default()).with_audit(AuditLog::new(path));
    let d = e.decide(&read(&fx.ws_str("a")));
    assert!(d.is_allow(), "the decision is unaffected");
    e.decide(&read(&fx.ws_str("b")));
    assert_eq!(e.audit().errors(), 2);
    // A log under a non-directory parent likewise.
    std::fs::write(tmp.path().join("plain-file"), "x").unwrap();
    let log = AuditLog::new(tmp.path().join("plain-file/x/audit.log"));
    log.record_at(1, "read", Outcome::Allow, "x", "y");
    assert_eq!(log.errors(), 1);
    // A disabled log counts nothing and writes nothing.
    let off = AuditLog::disabled();
    off.record_at(1, "read", Outcome::Allow, "x", "y");
    assert_eq!(off.errors(), 0);
}
