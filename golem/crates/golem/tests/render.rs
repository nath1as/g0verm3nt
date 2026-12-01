//! Rendering on ratatui's test backend at 80x24 and 120x40: every transcript item kind, the
//! welcome block, streaming (following and scrolled up), the command menu, the approval box,
//! secret entry, the status line in each mode, narrow widths, colour and glyph fallbacks, and
//! the speed of a 2,000-item transcript.

mod common;

use std::time::Instant;

use agd_proto::{
    NoticeKind, SubmitQueueMode, ToolStatus, TranscriptItem as T, TurnEventKind as K, TurnOutcome,
};
use common::*;
use crossterm::event::KeyCode;
use golem::app::Approval;
use golem::theme::Theme;
use golem::view;
use ratatui::Terminal;
use ratatui::backend::{Backend, TestBackend};
use ratatui::style::Color;

const SIZES: [(u16, u16); 2] = [(80, 24), (120, 40)];

fn full_conversation(r: &mut Rig) {
    r.app.apply_status(&status(true), r.now);
    r.event(1, user_message("fix the failing test"));
    r.event(2, reasoning("I should look at the parser."));
    r.event(30, reasoning(" And then run it."));
    r.event(31, text("Looking at it now.\n\n# A heading\n\nSome *emphasis* and `code`.\n\n- one\n- two\n\n```rust\nfn main() {}\n```\n\n> a quote\n\nA [link](https://example.com)."));
    r.event(32, tool_start("t1", "fs_read", r#"{"path":"src/lib.rs"}"#));
    r.event(33, tool_done("t1", false, "212 lines"));
    r.event(34, tool_start("t2", "bash", r#"{"command":"cargo test"}"#));
    r.event(35, tool_done("t2", true, "exit 101"));
    r.event(
        36,
        K::StopBlocked {
            reason: "tests are red".into(),
            retry_count: 1,
        },
    );
    r.event(
        37,
        K::SteerInjected {
            message: "also check the docs".into(),
        },
    );
    r.event(
        38,
        K::RebasePerformed {
            trigger: "ttl_expired".into(),
        },
    );
    r.event(
        39,
        K::ModelChanged {
            model: "smart".into(),
        },
    );
    r.event(
        40,
        K::AttentionUpdate {
            lane: agd_proto::AttentionLane::Next,
            summary: "a note".into(),
        },
    );
    r.event(
        41,
        K::Usage {
            model: "m".into(),
            usage: usage(1500, 400, 70),
        },
    );
    r.event(42, text("all done"));
    r.event(
        50,
        K::TurnFinished {
            outcome: TurnOutcome::Completed,
        },
    );
    r.app
        .note(NoticeKind::Error, "connection lost; reconnecting");
    r.app
        .local_output(vec!["[status] idle".into(), "  workers=0".into()]);
}

#[test]
fn every_transcript_item_kind_renders_at_both_sizes() {
    for (w, h) in SIZES {
        let mut r = Rig::new();
        full_conversation(&mut r);
        // Tall enough to hold it all: unfold nothing, just look at the whole transcript.
        let s = r.screen(w, 200.min(h * 5));
        for needle in [
            "> fix the failing test",
            "✻ Thought for",
            "● Looking at it now.",
            "A heading",
            "• one",
            "│ rust",
            "│ fn main() {}",
            "▎ a quote",
            "https://example.com",
            "● fs_read(src/lib.rs)",
            "⎿ 212 lines",
            "● bash(cargo test)",
            "⎿ exit 101",
            "⚠ stop blocked: tests are red",
            "↳ steer: also check the docs",
            "↻ context rebased (ttl_expired)",
            "⇄ model changed to smart",
            "a note",
            "● all done",
            "─ 1.9k in · 70 out · 21% cached",
            "connection lost; reconnecting",
            "│ [status] idle",
        ] {
            assert!(s.contains(needle), "{w}x{h}: missing {needle:?}:\n{s}");
        }
    }
}

#[test]
fn rows_are_never_wider_than_the_screen_and_every_line_has_the_left_margin() {
    for (w, h) in SIZES {
        let mut r = Rig::new();
        full_conversation(&mut r);
        let s = r.screen(w, h);
        for line in s.lines() {
            assert!(
                unicode_width::UnicodeWidthStr::width(line) <= w as usize,
                "{line:?}"
            );
        }
        // Transcript text starts in column 1 (one-column margin).
        for line in s.lines().take(h as usize - 6) {
            if let Some(c) = line.chars().next() {
                assert!(
                    c == ' ' || c == '▌',
                    "transcript line without margin: {line:?}"
                );
            }
        }
    }
}

#[test]
fn welcome_block_on_an_empty_transcript_at_both_sizes() {
    for (w, h) in SIZES {
        let mut r = Rig::new();
        let s = r.screen(w, h);
        for needle in [
            "golem",
            "minds for hire",
            "v0.1.0",
            "local socket",
            "syn:small:text",
            "~/Code/proj",
            "g? for shortcuts",
        ] {
            assert!(s.contains(needle), "{w}x{h}: {needle}\n{s}");
        }
        assert_eq!(s.lines().count(), h as usize);
        // Once anything is said the welcome block goes away.
        r.event(1, user_message("hi"));
        assert!(!r.screen(w, h).contains("minds for hire"));
    }
}

#[test]
fn streaming_follows_new_output_and_shows_the_activity_line() {
    for (w, h) in SIZES {
        let mut r = Rig::new();
        r.event(1, user_message("write a long story"));
        r.event(2, K::TurnStarted { exchange_seq: 1 });
        r.app.apply_status(&status(false), r.now);
        let s = r.screen(w, h);
        assert!(s.contains("Thinking…"), "{s}");
        for i in 0..60 {
            r.event(10 + i, text(&format!("line {i} of the story\n\n")));
        }
        r.advance(5_000);
        let s = r.screen(w, h);
        assert!(
            s.contains("line 59 of the story"),
            "following the tail:\n{s}"
        );
        assert!(!s.contains("new line"));
        assert!(s.contains("Writing…") && s.contains("5s"), "{s}");
        // Scroll up: the view stays and the box says how much is new.
        r.app.on_key(key(KeyCode::Esc), r.now);
        for _ in 0..30 {
            r.app.on_key(ch('k'), r.now);
        }
        let seen = r.screen(w, h);
        for i in 0..10 {
            r.event(200 + i, text(&format!("late line {i}\n\n")));
        }
        let s = r.screen(w, h);
        assert!(s.contains("↓") && s.contains("new line"), "{w}x{h}:\n{s}");
        assert!(!s.contains("late line 9"));
        assert_eq!(
            seen.lines().next(),
            s.lines().next(),
            "the first visible line did not move"
        );
    }
}

#[test]
fn activity_line_says_what_is_happening() {
    let mut r = Rig::new();
    r.event(1, user_message("q"));
    r.app.apply_status(&status(false), r.now);
    assert!(r.screen(100, 30).contains("Thinking…"));
    r.event(2, tool_start("t", "bash", "{}"));
    assert!(r.screen(100, 30).contains("Running bash…"));
    r.event(3, tool_done("t", false, "ok"));
    r.event(4, text("typing"));
    assert!(r.screen(100, 30).contains("Writing…"));
    r.app.push_approval(Approval {
        id: "a".into(),
        operation: "run command".into(),
        subject: "x".into(),
        why: "y".into(),
        taint: agd_proto::TaintLevel::TrustedUser,
        answers: Vec::new(),
        guard: false,
    });
    assert!(r.screen(100, 30).contains("Waiting for approval…"));
    // Hidden when idle, and `esc to interrupt` only with the capability.
    assert!(!r.screen(100, 30).contains("esc to interrupt"));
    r.app.set_capabilities(vec!["interrupt".into()]);
    assert!(r.screen(100, 30).contains("esc to interrupt"));
    r.event(
        5,
        K::TurnFinished {
            outcome: TurnOutcome::Completed,
        },
    );
    r.app.apply_status(&status(true), r.now);
    let s = r.screen(100, 30);
    assert!(
        !s.contains("Waiting for approval…")
            && !s.contains("Writing…")
            && !s.contains("esc to interrupt")
    );
}

#[test]
fn command_menu_lists_commands_with_summaries_and_marks_the_selection() {
    for (w, h) in SIZES {
        let mut r = Rig::insert();
        r.keys("/");
        let s = r.screen(w, h);
        for needle in ["/approve", "/deny", "/model", "Set active model for turns"] {
            assert!(s.contains(needle), "{needle}:\n{s}");
        }
        assert!(s.contains("▸ /approve"), "best match selected:\n{s}");
        r.code(KeyCode::Tab);
        assert!(r.screen(w, h).contains("▸ /deny"));
        r.keys("zzz");
        assert!(!r.screen(w, h).contains("/approve"), "no match, no menu");
    }
}

#[test]
fn the_menu_hides_commands_the_daemon_lacks() {
    let mut r = Rig::insert();
    r.app.set_capabilities(vec!["subscribe".into()]);
    r.keys("/");
    let s = r.screen(100, 30);
    assert!(
        s.contains("/model") && !s.contains("/mount") && !s.contains("/provider"),
        "{s}"
    );
}

#[test]
fn approval_box_at_both_sizes() {
    for (w, h) in SIZES {
        let mut r = Rig::new();
        r.app.apply_status(&status(false), r.now);
        r.app.push_approval(Approval {
            id: "guard-1".into(),
            operation: "run command".into(),
            subject: "cargo publish".into(),
            why: "the command runs without a sandbox".into(),
            taint: agd_proto::TaintLevel::UntrustedExternal,
            answers: golem::app::sample_answers(),
            guard: true,
        });
        r.keys("ga");
        r.advance(500);
        let s = r.screen(w, h);
        for needle in [
            "╭ Approval needed",
            "run command",
            "cargo publish",
            "why: the command runs without a sandbox",
            "y yes once",
            "a always here",
            "A always everywhere",
            "n no",
            "N never",
            "untrusted external",
        ] {
            assert!(s.contains(needle), "{w}x{h} {needle}:\n{s}");
        }
        assert!(s.contains("1 approval"), "status line count");
    }
}

#[test]
fn secret_entry_shows_only_bullets_and_the_secret_mode_block() {
    for (w, h) in SIZES {
        let mut r = Rig::insert();
        r.keys("/login synthetic");
        r.code(KeyCode::Enter);
        r.keys("hunter2-very-secret");
        let s = r.screen(w, h);
        assert!(s.contains("API key for synthetic:"), "{s}");
        assert_eq!(s.matches('•').count(), 19, "{s}");
        assert!(!s.contains("hunter") && !s.contains("secret"));
        assert!(s.contains("SECRET"));
        assert!(s.contains("enter store the key · esc cancel"));
    }
}

#[test]
fn status_line_in_each_mode_and_its_segments() {
    let mut r = Rig::new();
    r.app.apply_status(&status(true), r.now);
    let last = |s: &str| s.lines().rev().nth(1).unwrap().to_string();
    let line = last(&r.screen(100, 30));
    for needle in [
        "NORMAL",
        "syn:small:text",
        "~/Code/proj",
        "63% cached",
        "$0.0011",
        "● local",
    ] {
        assert!(line.contains(needle), "{needle}: {line}");
    }
    // A taint badge only when the mind is not trusted.
    assert!(!line.contains("[local]") && !line.contains("[untrusted]"));
    let mut st = status(true);
    st.effective_taint = agd_proto::TaintLevel::UntrustedExternal;
    r.app.apply_status(&st, r.now);
    assert!(last(&r.screen(100, 30)).contains("[untrusted]"));
    // The approval count only when above zero.
    assert!(!last(&r.screen(100, 30)).contains("approval"));
    // Connection states.
    r.app.reconnecting = true;
    assert!(last(&r.screen(100, 30)).contains("reconnecting"));
    r.app.reconnecting = false;
    r.app.notice = Some("hosting is not live yet".into());
    assert!(last(&r.screen(100, 30)).contains("offline: hosting is not live yet"));
    // Narrow: the least important segments go first, the mode and connection stay.
    r.app.notice = None;
    let narrow = last(&r.screen(40, 24));
    assert!(
        narrow.contains("NORMAL") && narrow.contains("● local"),
        "{narrow}"
    );
    assert!(unicode_width::UnicodeWidthStr::width(narrow.as_str()) <= 40);
}

#[test]
fn message_line_hints_follow_the_mode_and_errors_are_red_and_expire() {
    let mut r = Rig::new();
    let last = |s: &str| s.lines().last().unwrap().to_string();
    assert_eq!(
        last(&r.screen(100, 30)).trim(),
        "j/k move · w/b words · v visual · y yank · / search · : command · i insert · g? help",
        "golem starts in NORMAL mode"
    );
    r.keys("i");
    assert_eq!(
        last(&r.screen(100, 30)).trim(),
        "? shortcuts · / commands · esc normal mode"
    );
    r.esc();
    assert!(last(&r.screen(100, 30)).contains("j/k move"));
    r.keys("v");
    assert!(
        last(&r.screen(100, 30)).contains("y yank"),
        "VISUAL has its own hint"
    );
    r.esc();
    r.keys("R");
    r.keys(":nope");
    r.code(KeyCode::Enter);
    let s = r.screen(100, 30);
    assert!(
        last(&s).contains("E492: not an editor command: nope"),
        "{}",
        last(&s)
    );
    // The error is drawn in red.
    r.app.now = r.now;
    let theme = Theme::new(true, true);
    let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
    term.draw(|f| view::draw(f, &mut r.app, &theme)).unwrap();
    let cell = &term.backend().buffer()[(2, 29)];
    assert_eq!(cell.fg, Color::Red);
    // Cleared by the next key.
    r.keys("j");
    assert!(!last(&r.screen(100, 30)).contains("E492"));
    // Or after five seconds.
    r.keys(":nope");
    r.code(KeyCode::Enter);
    r.advance(5_001);
    r.app.tick(r.now);
    assert!(!last(&r.screen(100, 30)).contains("E492"));
}

#[test]
fn input_box_grows_to_eight_lines_then_scrolls_and_pastes_keep_newlines() {
    let mut r = Rig::insert();
    r.app.on_paste("l1\nl2\nl3", r.now);
    let s = r.screen(80, 24);
    let boxed: Vec<&str> = s.lines().filter(|l| l.starts_with('│')).collect();
    assert_eq!(boxed.len(), 3, "{s}");
    r.app.on_paste("\nl4\nl5\nl6\nl7\nl8\nl9\nl10\nl11", r.now);
    let s = r.screen(80, 24);
    let boxed: Vec<&str> = s.lines().filter(|l| l.starts_with('│')).collect();
    assert_eq!(boxed.len(), 8, "capped at 8 lines:\n{s}");
    assert!(
        s.contains("l11") && !s.contains("l1 "),
        "scrolled to the cursor:\n{s}"
    );
    // A long line wraps instead of growing sideways.
    let mut r = Rig::insert();
    r.keys(&"word ".repeat(40));
    let s = r.screen(60, 24);
    assert!(s.lines().filter(|l| l.starts_with('│')).count() >= 3, "{s}");
}

#[test]
fn the_cursor_sits_in_the_prompt_and_on_the_command_line() {
    let mut r = Rig::insert();
    r.keys("abc");
    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    r.app.now = r.now;
    term.draw(|f| view::draw(f, &mut r.app, &theme())).unwrap();
    let pos = term.backend_mut().get_cursor_position().unwrap();
    assert_eq!(
        (pos.x, pos.y),
        (1 + 3 + 3, 24 - 4),
        "after the prompt and the text"
    );
    r.esc();
    r.keys(":q");
    term.draw(|f| view::draw(f, &mut r.app, &theme())).unwrap();
    let pos = term.backend_mut().get_cursor_position().unwrap();
    assert_eq!((pos.x, pos.y), (2, 23), "on the message line after ':q'");
}

#[test]
fn narrow_and_tiny_terminals_never_panic() {
    let widths = [0u16, 1, 2, 3, 5, 10, 20, 39, 40, 41, 60];
    let heights = [0u16, 1, 2, 3, 4, 6, 8, 12, 24];
    for &w in &widths {
        for &h in &heights {
            let mut r = Rig::new();
            let _ = r.screen(w, h);
            full_conversation(&mut r);
            let _ = r.screen(w, h);
            r.keys("i/mo");
            let _ = r.screen(w, h);
            r.esc();
            r.app.push_approval(Approval {
                id: "a".into(),
                operation: "run command".into(),
                subject: "x".repeat(300),
                why: "y".into(),
                taint: agd_proto::TaintLevel::LocalRepo,
                answers: golem::app::sample_answers(),
                guard: true,
            });
            r.keys("g?");
            let _ = r.screen(w, h);
            r.keys("q");
            r.keys("i/login synthetic");
            r.code(KeyCode::Enter);
            r.keys("zzzzzzzzzzzzzzzzzzzzzzzzzzzz");
            let _ = r.screen(w, h);
        }
    }
    // Down to 40 columns the full conversation still reads.
    let mut r = Rig::new();
    full_conversation(&mut r);
    let s = r.screen(40, 24);
    assert!(s.contains("INSERT") || s.contains("NORMAL"));
}

#[test]
fn no_color_removes_every_colour_and_ascii_removes_every_fancy_glyph() {
    let draw = |theme: Theme| {
        let mut r = Rig::new();
        full_conversation(&mut r);
        r.app.push_approval(Approval {
            id: "a".into(),
            operation: "run command".into(),
            subject: "ls".into(),
            why: "y".into(),
            taint: agd_proto::TaintLevel::LocalRepo,
            answers: golem::app::sample_answers(),
            guard: true,
        });
        r.app.now = r.now;
        let mut term = Terminal::new(TestBackend::new(100, 40)).unwrap();
        term.draw(|f| view::draw(f, &mut r.app, &theme)).unwrap();
        term.backend().buffer().clone()
    };
    let plain = draw(Theme::new(false, true));
    assert!(
        plain
            .content
            .iter()
            .all(|c| c.fg == Color::Reset && c.bg == Color::Reset),
        "NO_COLOR"
    );
    let colourful = draw(Theme::new(true, true));
    let colours: std::collections::BTreeSet<String> = colourful
        .content
        .iter()
        .filter(|c| c.fg != Color::Reset)
        .map(|c| format!("{:?}", c.fg))
        .collect();
    assert!(colours.len() >= 3, "{colours:?}");
    // Only the 16 named colours: no indexed or RGB values.
    assert!(
        colourful
            .content
            .iter()
            .all(|c| !matches!(c.fg, Color::Rgb(..) | Color::Indexed(_)))
    );
    let ascii = draw(Theme::new(true, false));
    let text: String = ascii.content.iter().map(|c| c.symbol()).collect();
    // The conversation text itself has `·` and `…`; the decoration glyphs are what falls back.
    for glyph in ["●", "╭", "│", "─", "⎿", "✻", "⠋", "▌", "⧗", "⚠"] {
        assert!(!text.contains(glyph), "{glyph} in ASCII mode");
    }
}

#[test]
fn theme_honours_no_color_and_locale() {
    let env = |pairs: &'static [(&'static str, &'static str)]| {
        Theme::from_lookup(move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        })
    };
    assert!(env(&[]).color);
    assert!(!env(&[("NO_COLOR", "1")]).color);
    assert!(
        env(&[("NO_COLOR", "")]).color,
        "an empty NO_COLOR does not count"
    );
    assert_eq!(env(&[("LANG", "en_US.UTF-8")]).glyphs.bullet, "●");
    assert_eq!(env(&[("LANG", "C")]).glyphs.bullet, "*");
    assert_eq!(env(&[("TERM", "linux")]).glyphs.bullet, "*");
    assert_eq!(env(&[("GOLEM_ASCII", "1")]).glyphs.bullet, "*");
}

#[test]
fn a_2000_item_transcript_renders_responsively_at_120x40() {
    let items: Vec<T> = (0..2_000)
        .map(|i| match i % 5 {
            0 => T::User { text: format!("question {i} about the parser and its tokens"), source: "user".into(), queue_mode: SubmitQueueMode::StartOrSteer, ts_ms: 0 },
            1 => T::Assistant { text: format!("Answer {i}: the **parser** drops the last token.\n\n- point one\n- point two\n\n```rust\nlet x = {i};\n```\n\nA closing paragraph that is long enough to need wrapping at the width of the terminal.") },
            2 => T::Tool { tool_call_id: format!("t{i}"), name: "bash".into(), args_preview: Some("{\"command\":\"cargo test\"}".into()), status: ToolStatus::Ok, summary: Some("exit 0".into()) },
            3 => T::Reasoning { text: "thinking about it for a while".into(), duration_ms: 3000 },
            _ => T::TurnEnd { outcome: TurnOutcome::Completed, usage: usage(10, 90, 5), model: "m".into(), duration_ms: 1200 },
        })
        .collect();
    let mut r = Rig::new();
    let snap = agd_proto::StreamSnapshotData {
        committed_lines: vec![],
        provisional_buffer: String::new(),
        status: status(true),
        latest_event_id: Some(1),
        transcript: items,
        partial_text: None,
        partial_reasoning: None,
    };
    r.app.load_snapshot(&snap, r.now);
    let t0 = Instant::now();
    let first = r.screen(120, 40);
    let cold = t0.elapsed();
    assert!(first.contains("question 1995"), "the tail is shown");
    // Later frames come from the wrap cache: scrolling and streaming do not re-wrap everything.
    let t1 = Instant::now();
    for i in 0..30 {
        r.app.on_key(ch('k'), r.now);
        r.event(10_000 + i, text("x"));
        let _ = r.screen(120, 40);
    }
    let warm = t1.elapsed() / 30;
    eprintln!("2000 items: cold frame {cold:?}, warm frame {warm:?}");
    assert!(cold.as_secs_f64() < 10.0, "cold render took {cold:?}");
    assert!(warm.as_secs_f64() < 1.0, "a warm frame took {warm:?}");
    assert!(
        warm < cold,
        "the cache must make later frames cheaper ({warm:?} vs {cold:?})"
    );
    // A resize re-wraps once, still within bounds.
    let t2 = Instant::now();
    let _ = r.screen(100, 30);
    assert!(t2.elapsed().as_secs_f64() < 10.0);
}

// ------------------------------------------------------------------------------ Ctrl-L

/// Rows of the rendered screen above the input box's top border: the transcript area.
fn transcript_rows(screen: &str) -> Vec<String> {
    let rows: Vec<&str> = screen.lines().collect();
    let top = rows
        .iter()
        .position(|l| l.trim_start().starts_with('┌') || l.trim_start().starts_with('╭'))
        .expect("input box border");
    rows[..top]
        .iter()
        .map(|l| l.trim_end().to_string())
        .collect()
}

fn blank_area(screen: &str) -> bool {
    // The activity line (spinner) sits below the transcript and is not part of it.
    transcript_rows(screen)
        .iter()
        .all(|l| l.is_empty() || l.contains('…'))
}

fn cleared_rig() -> Rig {
    let mut r = Rig::new();
    r.app.apply_status(&status(true), r.now);
    for i in 0..4 {
        r.event(i * 4 + 1, user_message(&format!("old question {i}")));
        r.event(i * 4 + 2, text(&format!("old answer {i}")));
        r.event(i * 4 + 3, finished());
    }
    r.screen(100, 30);
    r
}

#[test]
fn ctrl_l_clears_the_view_new_output_starts_at_the_top_and_history_is_still_there() {
    let mut r = cleared_rig();
    let before = r.screen(100, 30);
    assert!(before.contains("old answer 3"));
    r.keys("idraft");
    let items_before = r.app.transcript.entries.len();
    let acts = r.press(ctrl('l'));
    assert!(acts.is_empty(), "no request for the daemon");
    assert_eq!(r.app.transcript.entries.len(), items_before);
    let s = r.screen(100, 30);
    assert!(blank_area(&s), "area is blank:\n{s}");
    assert!(s.contains("draft"), "input box intact:\n{s}");
    assert!(s.contains("INSERT"), "status line intact:\n{s}");
    assert!(!s.contains("new line"), "no unseen indicator:\n{s}");
    assert!(!s.contains("Welcome") && !s.contains("welcome"));

    // New output starts at the top and grows downward.
    r.event(100, user_message("fresh question"));
    r.event(101, text("fresh answer"));
    let s = r.screen(100, 30);
    let rows = transcript_rows(&s);
    assert!(rows[0].contains("> fresh question"), "{s}");
    assert!(rows.iter().any(|l| l.contains("fresh answer")), "{s}");
    assert!(!s.contains("old answer"), "{s}");
    assert!(!s.contains("new line"), "{s}");

    // k reveals what was there before; G returns to the cleared view. (Esc with text in the
    // prompt stays in the prompt window: Ctrl-w k goes to the transcript.)
    r.esc();
    r.press(ctrl('w'));
    r.keys("k");
    r.press(ctrl('u'));
    let s = r.screen(100, 30);
    assert!(s.contains("old answer 3"), "{s}");
    assert!(
        !s.contains("new line"),
        "nothing new arrived while scrolled up:\n{s}"
    );
    r.keys("G");
    let s = r.screen(100, 30);
    assert!(!s.contains("old answer"), "{s}");
    assert!(transcript_rows(&s)[0].contains("> fresh question"), "{s}");
    assert!(!s.contains("new line"));
    // gg and then scrolling back down past the clear point also return to it.
    r.keys("gg");
    assert!(r.screen(100, 30).contains("old question 0"));
    r.press(ctrl('d'));
    r.keys("G");

    // Output past the area resumes bottom-following.
    r.event(102, finished());
    for i in 0..40 {
        r.event(200 + i, user_message(&format!("filler {i}")));
        r.event(300 + i, finished());
    }
    let s = r.screen(100, 30);
    assert!(s.contains("filler 39"), "{s}");
    assert!(!s.contains("old answer"), "{s}");
    assert!(r.app.follow);
}

#[test]
fn ctrl_l_again_clears_at_the_new_end_and_works_in_normal_mode() {
    let mut r = cleared_rig();
    r.press(ctrl('l'));
    r.event(100, user_message("second batch"));
    r.event(101, finished());
    let s = r.screen(100, 30);
    assert!(s.contains("second batch"), "{s}");
    r.esc();
    r.press(ctrl('l'));
    let s = r.screen(100, 30);
    assert!(blank_area(&s), "{s}");
    assert!(s.contains("NORMAL"));
    r.press(ctrl('u'));
    let s = r.screen(100, 30);
    assert!(s.contains("second batch"), "{s}");
}

#[test]
fn a_resize_keeps_the_clear_point_on_the_same_boundary() {
    let mut r = Rig::new();
    r.app.apply_status(&status(true), r.now);
    for i in 0..6 {
        r.event(
            i * 4 + 1,
            user_message(&format!("question {i} {}", "long words here ".repeat(8))),
        );
        r.event(
            i * 4 + 2,
            text(&format!("old answer {i} {}", "more words ".repeat(20))),
        );
        r.event(i * 4 + 3, finished());
    }
    r.screen(100, 30);
    r.press(ctrl('l'));
    assert!(blank_area(&r.screen(100, 30)));
    let s = r.screen(60, 30);
    assert!(blank_area(&s), "a resize reveals nothing old:\n{s}");
    r.event(100, user_message("after the resize"));
    let s = r.screen(60, 30);
    assert!(transcript_rows(&s)[0].contains("> after the resize"), "{s}");
    let s = r.screen(100, 30);
    assert!(transcript_rows(&s)[0].contains("> after the resize"), "{s}");
    assert!(!s.contains("old answer"));
}

#[test]
fn a_clear_with_a_reply_streaming_survives_a_resize() {
    let mut r = cleared_rig();
    r.event(100, user_message("q"));
    r.event(101, text(&format!("streaming {}", "words ".repeat(40))));
    r.screen(100, 30);
    r.press(ctrl('l'));
    assert!(blank_area(&r.screen(100, 30)));
    let s = r.screen(60, 30);
    assert!(blank_area(&s), "{s}");
    r.event(102, text(" tail"));
    r.event(103, finished());
    let s = r.screen(60, 30);
    assert!(!s.contains("old answer"), "{s}");
    assert!(!s.contains("streaming"), "{s}");
}

#[test]
fn a_snapshot_reload_keeps_the_clear_point_while_its_item_exists() {
    let mut r = cleared_rig();
    let items = r.app.transcript.daemon_items();
    let snap = |items: Vec<T>| agd_proto::StreamSnapshotData {
        committed_lines: vec![],
        provisional_buffer: String::new(),
        status: status(true),
        latest_event_id: Some(1),
        transcript: items,
        partial_text: None,
        partial_reasoning: None,
    };
    r.press(ctrl('l'));
    r.app.load_snapshot(&snap(items.clone()), r.now);
    let s = r.screen(100, 30);
    assert!(blank_area(&s), "reload keeps the clear point:\n{s}");
    r.esc();
    r.press(ctrl('u'));
    assert!(r.screen(100, 30).contains("old answer 3"));
    // With more items after the point, they show from the top.
    let mut more = items.clone();
    more.push(T::Assistant {
        text: "later reply".into(),
    });
    r.app.load_snapshot(&snap(more), r.now);
    let s = r.screen(100, 30);
    assert!(transcript_rows(&s)[0].contains("later reply"), "{s}");
    // The point's item is gone: the ordinary bottom-following view.
    r.app.load_snapshot(&snap(items[..2].to_vec()), r.now);
    let s = r.screen(100, 30);
    assert!(s.contains("old answer 0"), "{s}");
}
