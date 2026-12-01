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

/// Like [`check`] for a frame whose cursor and selection matter: the plain text cannot show
/// them, so the file carries them after the 30 rows of the frame.
fn check_with_cursor(name: &str, r: &mut Rig) {
    use ratatui::backend::{Backend, TestBackend};
    use ratatui::style::Modifier;
    r.app.now = r.now;
    let mut term = ratatui::Terminal::new(TestBackend::new(100, 30)).unwrap();
    for _ in 0..2 {
        term.draw(|f| golem::view::draw(f, &mut r.app, &theme()))
            .unwrap();
    }
    let screen = golem::view::buffer_lines(term.backend().buffer()).join("\n") + "\n";
    let cursor = term.backend_mut().get_cursor_position().unwrap();
    let buf = term.backend().buffer();
    let mut meta = format!("--- cursor: column {}, row {}\n", cursor.x, cursor.y);
    for y in 0..30u16 {
        let mut runs: Vec<(u16, u16)> = Vec::new();
        for x in 0..100u16 {
            if buf[(x, y)].modifier.contains(Modifier::REVERSED) {
                match runs.last_mut() {
                    Some(last) if last.1 + 1 == x => last.1 = x,
                    _ => runs.push((x, x)),
                }
            }
        }
        // The mode block is reversed too: leave the status line out.
        if y == 28 {
            continue;
        }
        for (a, b) in runs {
            meta.push_str(&format!("--- selected: row {y}, columns {a}..={b}\n"));
        }
    }
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/snapshots")
        .join(format!("{name}.txt"));
    let whole = format!("{screen}{meta}");
    if std::env::var_os("GOLEM_UPDATE_SNAPSHOTS").is_some() {
        std::fs::write(&path, whole).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_else(|_| {
        panic!("missing snapshot {name}.txt; run with GOLEM_UPDATE_SNAPSHOTS=1")
    });
    assert!(
        expected == whole,
        "snapshot {name}.txt changed.\n--- expected\n{expected}\n--- actual\n{whole}"
    );
    assert_eq!(screen.lines().count(), 30);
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
    r.keys("ithen update the changelog");
    r.press(alt(KeyCode::Enter));
    r.keys("and ");
    check("streaming", &r.screen(100, 30));
}

#[test]
fn command_menu() {
    let mut r = Rig::new();
    r.app.apply_status(&status(true), r.now);
    r.keys("i/mo");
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
        context_length: None,
        input_per_mtok_usd: None,
        output_per_mtok_usd: None,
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
    r.keys("i/model");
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
        answers: golem::app::sample_answers(),
        guard: true,
    });
    r.keys("ga");
    r.advance(500);
    r.advance(3_000);
    // `a` was pressed once: the box shows the exact rule it would create.
    r.keys("a");
    check("approval", &r.screen(100, 30));
}

#[test]
fn secret_entry() {
    let mut r = Rig::new();
    r.app.apply_status(&status(true), r.now);
    r.keys("i/provider add synthetic");
    r.code(KeyCode::Enter);
    r.keys("typedsecretvalue");
    check("secret_entry", &r.screen(100, 30));
}

#[test]
fn help() {
    let mut r = Rig::new();
    r.app.apply_status(&status(true), r.now);
    r.keys("g?");
    check("help", &r.screen(100, 30));
}

#[test]
fn agatho() {
    let mut r = agatho_rig(small_sample_report(agd_proto::AgathoWindow::Day));
    r.app.apply_status(&status(true), r.now);
    check("agatho", &r.screen(100, 30));
}

#[test]
fn context() {
    use agd_client::ContextSnapshot;
    use agd_proto::{ContextPart, ContextRebase};
    let part = |label: &str, tokens: u64| ContextPart {
        label: label.into(),
        tokens,
    };
    let mut r = Rig::new();
    r.app.apply_status(&status(true), r.now);
    r.event(1, user_message("what are you holding right now?"));
    r.event(2, finished());
    r.app.local_output(golem::agatho::context_lines(
        &ContextSnapshot {
            budget_tokens: 128_000,
            used_tokens: 52_800,
            parts: vec![
                part("instructions", 6_200),
                part("tools", 4_100),
                part("memory", 11_800),
                part("conversation", 18_300),
                part("files and tool results", 12_400),
            ],
            last_rebase: Some(ContextRebase {
                age_ms: 14 * 60_000,
                reason: "free_ttl_expired".into(),
            }),
            last_cache_hit_pct: Some(71.0),
            untrusted_sources: 0,
            estimated: true,
            split_estimated: true,
        },
        false,
    ));
    check("context", &r.screen(100, 30));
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

#[test]
fn vim_transcript_visual() {
    let mut r = conversation();
    r.screen(100, 30);
    // Search for the answer, then select two words from the hit in VISUAL mode.
    r.keys("/parse_span");
    r.code(KeyCode::Enter);
    r.esc();
    r.keys("0wwv2e");
    check_with_cursor("vim_transcript_visual", &mut r);
}

#[test]
fn vim_prompt_normal() {
    let mut r = conversation();
    r.keys("ialpha beta gamma");
    r.press(ctrl('j'));
    r.keys("delta epsilon zeta");
    r.esc();
    r.keys("k0w\"a2y");
    check_with_cursor("vim_prompt_normal", &mut r);
}

#[test]
fn permissions() {
    let mut r = Rig::new();
    r.app.apply_status(&status(true), r.now);
    r.app.perm_loaded(permissions_data(
        agd_permissions::Mode::Auto,
        false,
        vec![
            ("this", "allow exec \"cargo test*\" sandbox=confined"),
            ("this", "ask write \"**/*.lock\""),
            ("system", "deny exec \"cargo publish*\""),
            ("system", "allow network \"curl*\""),
        ],
    ));
    check("permissions", &r.screen(100, 30));
}
