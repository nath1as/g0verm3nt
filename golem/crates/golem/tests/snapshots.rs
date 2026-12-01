//! Plain-text renderings of the interface at 100x30, from ratatui's test backend. They are the
//! reviewer's visual record: the test fails when a rendering changes, and
//! `GOLEM_UPDATE_SNAPSHOTS=1 cargo test -p golem --test snapshots` regenerates the files in
//! `tests/snapshots/`.

mod common;

use std::path::PathBuf;

use common::*;
use crossterm::event::KeyCode;
use golem::app::Approval;

fn check(name: &str, screen: &str) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/snapshots")
        .join(format!("{name}.txt"));
    if std::env::var_os("GOLEM_UPDATE_SNAPSHOTS").is_some() {
        std::fs::write(&path, screen).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_else(|_| {
        panic!("missing snapshot {name}.txt; run with GOLEM_UPDATE_SNAPSHOTS=1 to create it")
    });
    assert!(
        expected == screen,
        "snapshot {name}.txt changed (GOLEM_UPDATE_SNAPSHOTS=1 regenerates it).\n--- expected\n{expected}\n--- actual\n{screen}"
    );
    assert_eq!(screen.lines().count(), 30, "a snapshot is one 100x30 frame");
}

/// The conversation of the spec's example: a prompt, folded reasoning, two tool calls (one fails),
/// a Markdown answer with a code block and a list, and the turn-end rule.
fn conversation() -> Rig {
    let mut r = Rig::new();
    r.app.apply_status(&status(true), r.now);
    r.event(1, user_message("fix the failing test in parser"));
    r.event(2, agd_proto::TurnEventKind::TurnStarted { exchange_seq: 1 });
    r.event(
        3,
        reasoning("The test name says it drops the last token. I should read the parser first."),
    );
    r.event(
        45,
        reasoning(" Then run the tests to see which assertion fails."),
    );
    r.event(46, text("I'll read the parser, then run the tests."));
    r.event(
        47,
        tool_start("t1", "fs_read", r#"{"path":"src/parser.rs"}"#),
    );
    r.event(48, tool_done("t1", false, "212 lines"));
    r.event(
        49,
        tool_start("t2", "bash", r#"{"command":"cargo test parser"}"#),
    );
    r.event(50, tool_done("t2", true, "exit 101 · 1 passed; 2 failed"));
    r.event(
        51,
        agd_proto::TurnEventKind::Usage {
            model: "syn:small:text".into(),
            usage: usage(700, 1200, 70),
        },
    );
    r.event(52, text(
        "The test fails because `parse_span` drops the last token.\n\n```rust\nlet end = tokens.len() - 1;\nSpan::new(start, tokens[end].pos)\n```\n\nTwo changes fix it:\n\n- use `tokens.len()` as the exclusive bound\n- add a regression test for a one-token input\n",
    ));
    r.event(80, finished());
    r
}

#[test]
fn welcome() {
    let mut r = Rig::new();
    r.app.apply_status(&status(true), r.now);
    check("welcome", &r.screen(100, 30));
}

#[test]
fn conversation_snapshot() {
    let mut r = conversation();
    check("conversation", &r.screen(100, 30));
}

#[test]
fn streaming() {
    let mut r = Rig::new();
    r.event(1, user_message("run the tests and fix what fails"));
    r.event(2, agd_proto::TurnEventKind::TurnStarted { exchange_seq: 1 });
    r.event(3, reasoning("Start with the test suite."));
    r.event(4, tool_start("t1", "fs_read", r#"{"path":"Cargo.toml"}"#));
    r.event(5, tool_done("t1", false, "34 lines"));
    r.event(6, tool_start("t2", "bash", r#"{"command":"cargo test"}"#));
    r.event(
        7,
        agd_proto::TurnEventKind::Usage {
            model: "syn:small:text".into(),
            usage: usage(900, 1000, 70),
        },
    );
    r.app.apply_status(&status(false), r.now);
    r.advance(12_000);
    r.keys("then update the changelog");
    r.press(alt(KeyCode::Enter));
    r.keys("and ");
    check("streaming", &r.screen(100, 30));
}

#[test]
fn command_menu() {
    let mut r = Rig::new();
    r.app.apply_status(&status(true), r.now);
    r.keys("/mo");
    check("command_menu", &r.screen(100, 30));
}

#[test]
fn model_picker() {
    use agd_proto::ModelInfo;
    let info = |spec: &str, provider: &str, aliases: &[&str], available: bool| ModelInfo {
        spec: spec.into(),
        provider: provider.into(),
        aliases: aliases.iter().map(|a| (*a).to_string()).collect(),
        available,
        is_default: false,
        note: None,
    };
    let mut r = Rig::new();
    let mut caps = r.app.capabilities.clone().unwrap();
    caps.push("models".into());
    r.app.set_capabilities(caps);
    r.app.apply_status(&status(true), r.now);
    let mut small = info(
        "synthetic:syn:small:text",
        "synthetic",
        &["flash", "syn-small"],
        true,
    );
    small.is_default = true;
    small.note = Some("live catalogue unavailable; showing built-in models".into());
    let sonnet = info(
        "anthropic:claude-sonnet-4-5",
        "anthropic",
        &["sonnet"],
        false,
    );
    let models = vec![
        sonnet,
        info("anthropic:claude-haiku-4-5", "anthropic", &["haiku"], false),
        info("openai:gpt-4o", "openai", &[], false),
        small,
        info("synthetic:hf:zai-org/GLM-5.3", "synthetic", &["glm"], true),
        info(
            "synthetic:hf:moonshotai/Kimi-K3.1-Pro",
            "synthetic",
            &["kimi"],
            true,
        ),
        info("local:default", "local", &["local"], true),
    ];
    r.keys("/model");
    r.code(KeyCode::Enter);
    r.app.picker_loaded(
        golem::picker::RemoteList::Models,
        golem::picker::model_choices("synthetic:syn:small:text", &models),
    );
    r.keys("e");
    check("model_picker", &r.screen(100, 30));
}

#[test]
fn approval() {
    let mut r = Rig::new();
    r.event(1, user_message("publish the crate"));
    r.event(2, agd_proto::TurnEventKind::TurnStarted { exchange_seq: 1 });
    r.event(3, text("The tests pass, so I will publish now."));
    r.event(
        4,
        tool_start("t1", "bash", r#"{"command":"cargo publish"}"#),
    );
    r.app.apply_status(&status(false), r.now);
    r.app.push_approval(Approval {
        id: "guard-3".into(),
        operation: "run command".into(),
        subject: "cargo publish".into(),
        why: "the command runs without a sandbox".into(),
        taint: agd_proto::TaintLevel::TrustedUser,
        can_always: true,
        guard: true,
    });
    r.esc();
    r.advance(500);
    r.advance(3_000);
    check("approval", &r.screen(100, 30));
}

#[test]
fn secret_entry() {
    let mut r = Rig::new();
    r.app.apply_status(&status(true), r.now);
    r.keys("/provider add synthetic");
    r.code(KeyCode::Enter);
    r.keys("typedsecretvalue");
    check("secret_entry", &r.screen(100, 30));
}

#[test]
fn help() {
    let mut r = Rig::new();
    r.app.apply_status(&status(true), r.now);
    r.keys("?");
    check("help", &r.screen(100, 30));
}

#[test]
fn normal_search() {
    let mut r = conversation();
    r.esc();
    r.keys("/parse");
    r.code(KeyCode::Enter);
    r.keys("n");
    check("normal_search", &r.screen(100, 30));
}
