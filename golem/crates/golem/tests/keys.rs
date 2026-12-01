//! The key tables of docs/specs/GOLEM-UX.md section 3, per mode, as table-driven tests on the
//! pure update function (no terminal, no clock: the time is an argument).

mod common;

use std::time::Duration;

use agd_proto::TurnEventKind;
use common::*;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use golem::app::{Action, Mode, Overlay, osc52};
use golem::keymap::{self, KEYMAP, Lookup};
use golem::tui::UserAction;

fn user(a: UserAction) -> Vec<Action> {
    vec![Action::User(a)]
}

fn quit() -> Vec<Action> {
    user(UserAction::Quit)
}

fn insert_rig() -> Rig {
    Rig::insert()
}

fn normal_rig() -> Rig {
    let r = Rig::new();
    assert_eq!(r.app.mode, Mode::Normal, "golem starts in NORMAL mode");
    r
}

/// A transcript long enough to scroll, rendered once so the geometry is known.
fn long_rig() -> Rig {
    let mut r = Rig::new();
    for i in 0..60 {
        r.event(i * 4 + 1, user_message(&format!("question number {i}")));
        r.event(i * 4 + 2, text(&format!("answer number {i}")));
        r.event(i * 4 + 3, finished());
    }
    r.screen(80, 24);
    r
}

// ------------------------------------------------------------------------------ INSERT

#[test]
fn insert_enter_alt_enter_and_newline_keys() {
    // (name, running, key, text typed first, expected actions, expected input afterwards)
    type Case = (
        &'static str,
        bool,
        KeyEvent,
        &'static str,
        Vec<Action>,
        &'static str,
    );
    let cases: Vec<Case> = vec![
        (
            "enter starts a turn when idle",
            false,
            key(KeyCode::Enter),
            "hello",
            user(UserAction::StartTurn("hello".into())),
            "",
        ),
        (
            "enter steers a running turn",
            true,
            key(KeyCode::Enter),
            "hello",
            user(UserAction::Steer("hello".into())),
            "",
        ),
        (
            "alt-enter queues a follow-up",
            true,
            alt(KeyCode::Enter),
            "later",
            user(UserAction::FollowUp("later".into())),
            "",
        ),
        (
            "alt-enter queues even when idle",
            false,
            alt(KeyCode::Enter),
            "later",
            user(UserAction::FollowUp("later".into())),
            "",
        ),
        (
            "enter on empty does nothing",
            false,
            key(KeyCode::Enter),
            "",
            vec![],
            "",
        ),
        (
            "enter on blanks does nothing",
            false,
            key(KeyCode::Enter),
            "   ",
            vec![],
            "",
        ),
        (
            "ctrl-j is a newline",
            false,
            ctrl('j'),
            "ab",
            vec![],
            "ab\n",
        ),
        (
            "shift-enter is a newline",
            false,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
            "ab",
            vec![],
            "ab\n",
        ),
    ];
    for (name, running, k, typed, expected, input) in cases {
        let mut r = insert_rig();
        r.app.set_running(running, r.now);
        r.keys(typed);
        let got = r.press(k);
        assert_eq!(got, expected, "{name}");
        assert_eq!(r.app.input.text(), input, "{name}");
    }
}

#[test]
fn insert_line_editing_keys() {
    // (name, text, keys, expected text, expected cursor byte)
    type Case = (
        &'static str,
        &'static str,
        Vec<KeyEvent>,
        &'static str,
        usize,
    );
    let cases: Vec<Case> = vec![
        ("left", "abc", vec![key(KeyCode::Left)], "abc", 2),
        (
            "right at end stays",
            "abc",
            vec![key(KeyCode::Right)],
            "abc",
            3,
        ),
        (
            "left then right",
            "abc",
            vec![key(KeyCode::Left), key(KeyCode::Right)],
            "abc",
            3,
        ),
        ("home", "abc", vec![key(KeyCode::Home)], "abc", 0),
        ("ctrl-a", "abc", vec![ctrl('a')], "abc", 0),
        (
            "end",
            "abc",
            vec![key(KeyCode::Home), key(KeyCode::End)],
            "abc",
            3,
        ),
        ("ctrl-e", "abc", vec![ctrl('a'), ctrl('e')], "abc", 3),
        (
            "alt-b",
            "one two",
            vec![alt(KeyCode::Char('b'))],
            "one two",
            4,
        ),
        (
            "alt-f",
            "one two",
            vec![ctrl('a'), alt(KeyCode::Char('f'))],
            "one two",
            3,
        ),
        ("ctrl-w", "one two", vec![ctrl('w')], "one ", 4),
        ("ctrl-u", "one two", vec![ctrl('u')], "", 0),
        (
            "ctrl-k",
            "one two",
            vec![alt(KeyCode::Char('b')), ctrl('k')],
            "one ",
            4,
        ),
        ("backspace", "abc", vec![key(KeyCode::Backspace)], "ab", 2),
        (
            "delete",
            "abc",
            vec![key(KeyCode::Home), key(KeyCode::Delete)],
            "bc",
            0,
        ),
        (
            "ctrl-u on the second line only",
            "ab\ncd",
            vec![ctrl('u')],
            "ab\n",
            3,
        ),
    ];
    for (name, typed, keys, text, cursor) in cases {
        let mut r = insert_rig();
        r.keys(typed.replace('\n', "").as_str());
        if typed.contains('\n') {
            r.app.input.set(typed);
        }
        for k in keys {
            assert!(r.press(k).is_empty(), "{name}");
        }
        assert_eq!(r.app.input.text(), text, "{name}");
        assert_eq!(r.app.input.cursor(), cursor, "{name}");
    }
}

#[test]
fn insert_up_down_walk_the_prompt_history() {
    let mut r = insert_rig();
    for p in ["one", "two", "three"] {
        r.keys(p);
        r.code(KeyCode::Enter);
    }
    r.keys("draft");
    r.code(KeyCode::Up);
    assert_eq!(r.app.input.text(), "three");
    r.code(KeyCode::Up);
    assert_eq!(r.app.input.text(), "two");
    r.code(KeyCode::Up);
    r.code(KeyCode::Up);
    assert_eq!(r.app.input.text(), "one", "stops at the oldest");
    r.code(KeyCode::Down);
    assert_eq!(r.app.input.text(), "two");
    r.code(KeyCode::Down);
    r.code(KeyCode::Down);
    assert_eq!(r.app.input.text(), "draft", "the draft comes back");
    // With a multi-line input the arrows move the cursor, not the history.
    r.app.input.set("a\nbc");
    r.code(KeyCode::Up);
    assert_eq!(r.app.input.text(), "a\nbc");
    assert_eq!(r.app.input.cursor(), 1);
    r.code(KeyCode::Down);
    assert_eq!(r.app.input.cursor(), 3);
}

#[test]
fn history_is_in_memory_only_and_skips_secret_lines() {
    let mut r = insert_rig();
    r.keys("a prompt");
    r.code(KeyCode::Enter);
    r.keys("/status");
    r.code(KeyCode::Enter);
    for line in [
        "/provider add synthetic",
        "/login synthetic",
        "/logout openai",
        "/provider",
    ] {
        r.keys(line);
        r.code(KeyCode::Enter);
        if r.app.secret.is_some() {
            r.esc();
        }
        r.app.input.clear();
    }
    r.keys("//literal slash");
    r.code(KeyCode::Enter);
    assert_eq!(r.app.history(), ["a prompt", "/status", "//literal slash"]);
    // Secret entry text is never recorded.
    r.keys("/login synthetic");
    r.code(KeyCode::Enter);
    r.keys("hunter2hunter2");
    r.code(KeyCode::Enter);
    assert!(r.app.history().iter().all(|h| !h.contains("hunter2")));
}

#[test]
fn paste_is_inserted_with_newlines_and_never_submitted() {
    let mut r = insert_rig();
    let acts = r.app.on_paste("line one\nline two\r\nline three", r.now);
    assert!(acts.is_empty());
    assert_eq!(r.app.input.text(), "line one\nline two\nline three");
    r.esc();
    // In NORMAL mode a paste goes nowhere.
    r.app.on_paste("ignored", r.now);
    assert_eq!(r.app.input.text(), "line one\nline two\nline three");
}

#[test]
fn slash_opens_the_menu_and_question_mark_opens_help_only_on_an_empty_input() {
    let mut r = insert_rig();
    assert!(!r.app.menu_open());
    r.keys("/");
    assert!(r.app.menu_open());
    r.esc();
    assert!(!r.app.menu_open(), "esc closes the menu");
    assert_eq!(r.app.mode, Mode::Insert, "and stays in INSERT");
    r.esc();
    assert_eq!(r.app.mode, Mode::Normal);

    let mut r = insert_rig();
    r.keys("?");
    assert_eq!(r.app.overlay, Some(Overlay::Help));
    assert_eq!(r.app.input.text(), "");
    r.keys("q");
    assert_eq!(r.app.overlay, None);
    r.keys("why?");
    assert_eq!(r.app.input.text(), "why?");
    assert_eq!(r.app.overlay, None);
}

#[test]
fn ctrl_c_clears_then_needs_two_presses_within_a_second() {
    let mut r = insert_rig();
    r.keys("some text");
    assert!(r.press(ctrl('c')).is_empty());
    assert_eq!(r.app.input.text(), "", "clears a non-empty input");
    assert!(r.app.message_text().is_none());
    // First press on an empty input: the hint.
    assert!(r.press(ctrl('c')).is_empty());
    assert_eq!(r.app.message_text(), Some("press ctrl-c again to quit"));
    // The second within a second quits.
    r.advance(900);
    assert_eq!(r.press(ctrl('c')), quit());

    // Too late: it is a first press again.
    let mut r = insert_rig();
    r.press(ctrl('c'));
    r.advance(1_100);
    assert!(r.press(ctrl('c')).is_empty());
    assert_eq!(r.app.message_text(), Some("press ctrl-c again to quit"));

    // Any other key in between disarms it.
    let mut r = insert_rig();
    r.press(ctrl('c'));
    r.keys("x");
    r.code(KeyCode::Backspace);
    assert!(r.press(ctrl('c')).is_empty());

    // The hint expires on its own.
    let mut r = insert_rig();
    r.press(ctrl('c'));
    assert_eq!(r.app.next_deadline(), Some(r.now + Duration::from_secs(1)));
    assert!(r.app.tick(r.now + Duration::from_millis(1_001)));
    assert!(r.app.message_text().is_none());
}

#[test]
fn ctrl_d_quits_only_on_an_empty_input() {
    let mut r = insert_rig();
    r.keys("abc");
    r.code(KeyCode::Home);
    assert!(r.press(ctrl('d')).is_empty());
    assert_eq!(
        r.app.input.text(),
        "bc",
        "deletes forward when there is text"
    );
    r.app.input.clear();
    assert_eq!(r.press(ctrl('d')), quit());
}

#[test]
fn key_releases_are_ignored() {
    let mut r = insert_rig();
    r.press(release('x'));
    assert_eq!(r.app.input.text(), "");
}

// ------------------------------------------------------------------------------ NORMAL

#[test]
fn esc_enters_normal_and_the_entry_keys_return_to_insert() {
    // (key, expected cursor byte after returning to INSERT with "abc" in the input)
    for (k, cursor) in [('i', 2usize), ('a', 3), ('A', 3), ('I', 0)] {
        let mut r = insert_rig();
        r.keys("abc");
        r.esc();
        assert_eq!(r.app.current_mode(), Mode::Normal);
        r.press(ch(k));
        assert_eq!(r.app.current_mode(), Mode::Insert, "{k}");
        assert_eq!(r.app.input.cursor(), cursor, "{k}");
    }
}

#[test]
fn normal_mode_does_not_type_into_the_input() {
    let mut r = normal_rig();
    r.keys("xyz");
    assert_eq!(r.app.input.text(), "");
}

#[test]
fn normal_scrolling_keys() {
    let mut r = long_rig();
    let view = r.app.geom.view_h;
    let total = r.app.geom.total;
    assert!(total > view * 3, "need something to scroll: {total} {view}");
    let max_top = total - view;
    assert!(r.app.follow && r.app.top == max_top);
    assert_eq!(r.app.twin.win.mode, golem::vim::VMode::Normal);

    // The cursor starts on the last line. Moving it up stops following but the view only
    // scrolls when the cursor would leave it (scrolloff 3).
    r.keys("k");
    assert!(!r.app.follow, "moving the cursor up stops following");
    assert_eq!(r.app.top, max_top, "the cursor is still in view: no scroll");
    r.keys("j");
    assert!(r.app.follow, "back on the last line: following again");
    r.keys("5k");
    assert_eq!(r.app.top, max_top, "inside the view");
    r.keys("20k");
    assert!(r.app.top < max_top, "the view follows the cursor up");
    r.keys("G");
    assert!(r.app.follow, "G resumes following");
    assert_eq!(r.app.top, max_top);
    r.code(KeyCode::Up);
    assert!(!r.app.follow);
    r.code(KeyCode::Down);
    assert!(r.app.follow);

    r.press(ctrl('u'));
    assert_eq!(r.app.top, max_top - view / 2, "ctrl-u: half a screen");
    assert!(!r.app.follow);
    r.press(ctrl('d'));
    assert_eq!(r.app.top, max_top, "ctrl-d: half a screen down");
    r.keys("G");
    assert!(r.app.follow);
    r.press(ctrl('b'));
    assert_eq!(r.app.top, max_top - (view - 2), "ctrl-b: a screen up");
    r.press(ctrl('f'));
    assert_eq!(r.app.top, max_top, "ctrl-f: a screen down");
    r.code(KeyCode::PageUp);
    assert_eq!(r.app.top, max_top - (view - 2), "pageup");
    r.code(KeyCode::PageDown);
    assert_eq!(r.app.top, max_top, "pagedown");
    r.press(ctrl('y'));
    assert_eq!(r.app.top, max_top - 1, "ctrl-y scrolls the view a line");
    r.press(ctrl('e'));
    assert_eq!(r.app.top, max_top, "ctrl-e scrolls it back");

    r.keys("gg");
    assert_eq!(r.app.top, 0);
    assert!(!r.app.follow);
    r.keys("G");
    assert!(r.app.follow);
    // A lone `g` waits for its partner; Esc drops it.
    r.keys("g");
    r.esc();
    r.keys("g");
    r.keys("g");
    assert_eq!(r.app.top, 0);
    // zt, zz, zb put the cursor line at the top, in the middle, at the bottom.
    r.keys("10Gzt");
    assert_eq!(r.app.top, 9 - 3, "zt keeps the scrolloff above");
    r.keys("zz");
    assert_eq!(r.app.top, 9usize.saturating_sub(view / 2));
    r.keys("zb");
    assert_eq!(r.app.top, (9usize + 3 + 1).saturating_sub(view));
}
#[test]
fn new_output_does_not_move_a_scrolled_up_view_and_counts_new_lines() {
    let mut r = long_rig();
    r.keys("kkkkk");
    let top = r.app.top;
    r.screen(80, 24);
    assert!(!r.screen(80, 24).contains("new line"));
    for i in 0..4 {
        r.event(1_000 + i, text(&format!("fresh output {i}\n\n")));
    }
    r.event(1_010, finished());
    let s = r.screen(80, 24);
    assert_eq!(r.app.top, top, "the view stays put");
    assert!(s.contains("↓") && s.contains("new line"), "{s}");
    r.keys("G");
    let s = r.screen(80, 24);
    assert!(!s.contains("new line"));
    assert!(s.contains("fresh output 3"));
}

#[test]
fn normal_item_selection_and_folds() {
    let mut r = Rig::new();
    r.event(1, user_message("go"));
    r.event(2, reasoning("deep thoughts about the problem"));
    r.event(3, text("answer"));
    r.event(4, tool_start("t", "bash", r#"{"command":"ls"}"#));
    r.event(5, tool_done("t", false, "line one\nline two is here"));
    r.event(6, finished());
    let s = r.screen(80, 24);
    assert!(
        !s.contains("deep thoughts"),
        "reasoning is folded by default:\n{s}"
    );
    assert!(
        !s.contains("line two"),
        "a tool shows one summary line:\n{s}"
    );

    // The item under the cursor is the selected one; the cursor starts on the last row.
    let n = r.app.transcript.entries.len();
    r.keys("k");
    assert_eq!(
        r.app.transcript.selected,
        Some(n - 2),
        "the blank row above the turn-end rule belongs to the tool call before it"
    );
    r.keys("gg");
    assert_eq!(r.app.transcript.selected, Some(0), "the prompt");
    // `}` and `{` move by paragraph: a transcript item (items are separated by blank rows).
    r.keys("}");
    assert_eq!(
        r.app.transcript.selected,
        Some(0),
        "the blank row after item 0"
    );
    r.keys("j");
    assert_eq!(r.app.transcript.selected, Some(1), "the reasoning");
    r.keys("}j");
    assert_eq!(r.app.transcript.selected, Some(2), "the answer");
    r.keys("{{");
    assert_eq!(
        r.app.transcript.selected,
        Some(0),
        "back to the prompt's blank row"
    );
    assert!(
        r.screen(80, 24).contains("▌"),
        "the selected item has a bar in the gutter"
    );

    // Move onto the reasoning item and unfold with za.
    r.keys("j");
    let sel = r.app.transcript.selected.unwrap();
    assert!(
        matches!(
            &r.app.transcript.entries[sel].item,
            golem::transcript::Item::Daemon(agd_proto::TranscriptItem::Reasoning { .. })
        ),
        "{sel}"
    );
    r.keys("za");
    assert!(r.screen(80, 24).contains("deep thoughts"));
    assert_eq!(
        r.app.transcript.selected,
        Some(1),
        "the cursor stays on the same item when it unfolds"
    );
    r.code(KeyCode::Tab);
    assert!(
        !r.screen(80, 24).contains("deep thoughts"),
        "Tab folds it again"
    );
    r.keys("zo");
    assert!(r.screen(80, 24).contains("deep thoughts"), "zo opens");
    r.keys("zc");
    assert!(!r.screen(80, 24).contains("deep thoughts"), "zc closes");

    r.keys("zR");
    let s = r.screen(80, 24);
    assert!(
        s.contains("deep thoughts") && s.contains("line two is here"),
        "{s}"
    );
    r.keys("zM");
    let s = r.screen(80, 24);
    assert!(
        !s.contains("deep thoughts") && !s.contains("line two"),
        "{s}"
    );
}
#[test]
fn yy_copies_the_line_under_the_cursor_as_osc_52() {
    let mut r = Rig::new();
    r.event(1, user_message("hello"));
    r.event(2, text("the answer is 42"));
    r.event(3, finished());
    r.screen(80, 24);
    // Rows: the prompt, a blank, the answer, a blank, the turn-end rule. `kk` from the last.
    r.keys("kk");
    let acts = r.keys("yy");
    assert_eq!(
        acts,
        vec![Action::Copy("the answer is 42".into())],
        "the gutter glyph is left out"
    );
    assert!(
        r.app
            .message_text()
            .unwrap()
            .starts_with("copied 16 characters")
    );
    assert_eq!(
        osc52("the answer is 42"),
        "\x1b]52;c;dGhlIGFuc3dlciBpcyA0Mg==\x07"
    );
    assert_eq!(osc52("hello"), "\x1b]52;c;aGVsbG8=\x07");
    assert_eq!(osc52(""), "\x1b]52;c;\x07");
    // A single `y` waits for the second.
    let mut r2 = Rig::new();
    r2.event(1, text("x"));
    r2.event(2, finished());
    r2.screen(80, 24);
    assert!(r2.keys("y").is_empty());
    assert!(r2.keys("n").is_empty(), "y n is no binding");
}
#[test]
fn normal_colon_slash_question_and_zz() {
    let mut r = normal_rig();
    r.keys(":");
    assert_eq!(r.app.current_mode(), Mode::Command);
    r.esc();
    assert_eq!(r.app.current_mode(), Mode::Normal);
    r.keys("/");
    assert_eq!(r.app.current_mode(), Mode::Search);
    r.esc();
    assert_eq!(r.app.current_mode(), Mode::Normal);
    r.keys("?");
    assert_eq!(
        r.app.current_mode(),
        Mode::Search,
        "? is a backward search in NORMAL mode"
    );
    assert!(!r.app.search_forward());
    r.esc();
    assert_eq!(r.app.overlay, None);
    r.keys("g?");
    assert_eq!(r.app.overlay, Some(Overlay::Help), "help is g?");
    r.esc();
    assert_eq!(r.app.overlay, None);
    r.code(KeyCode::F(1));
    assert_eq!(r.app.overlay, Some(Overlay::Help), "and F1");
    r.esc();
    assert!(r.keys("Z").is_empty());
    assert_eq!(r.keys("Z"), quit());
    // Z then something else is no quit.
    let mut r = normal_rig();
    r.keys("Z");
    assert!(r.keys("x").is_empty());
    assert!(r.keys("Z").is_empty());
    // ZQ quits too.
    let mut r = normal_rig();
    r.keys("Z");
    assert_eq!(r.keys("Q"), quit());
}
#[test]
fn ctrl_c_in_normal_mode_needs_two_presses_too() {
    let mut r = normal_rig();
    assert!(r.press(ctrl('c')).is_empty());
    assert_eq!(r.press(ctrl('c')), quit());
}

// ------------------------------------------------------------------------------ COMMAND

#[test]
fn command_mode_runs_the_same_commands_without_the_slash() {
    let cases: Vec<(&str, Vec<Action>)> = vec![
        ("q", quit()),
        ("quit", quit()),
        ("wq", quit()),
        (
            "model flash",
            user(UserAction::SwitchModel {
                model: "flash".into(),
            }),
        ),
        ("status", user(UserAction::Status)),
        ("provider", user(UserAction::ProviderList)),
        ("forget-untrusted", user(UserAction::Clean)),
        ("clean", user(UserAction::Clean)),
    ];
    for (line, expected) in cases {
        let mut r = normal_rig();
        r.keys(":");
        r.keys(line);
        let got = r.code(KeyCode::Enter);
        assert_eq!(got, expected, ":{line}");
        assert_eq!(r.app.mode, Mode::Normal, ":{line} returns to NORMAL");
        assert!(r.app.cmdline.is_empty());
    }
    // :help and :h open the help overlay, :nope is E492.
    for line in ["help", "h"] {
        let mut r = normal_rig();
        r.keys(":");
        r.keys(line);
        assert!(r.code(KeyCode::Enter).is_empty());
        assert_eq!(r.app.overlay, Some(Overlay::Help), ":{line}");
    }
    let mut r = normal_rig();
    r.keys(":nope");
    assert!(r.code(KeyCode::Enter).is_empty());
    assert!(
        r.app
            .message_text()
            .unwrap()
            .starts_with("E492: not an editor command"),
        "{:?}",
        r.app.message_text()
    );
    assert!(r.app.msg.as_ref().unwrap().error);
}

#[test]
fn command_mode_tab_completes_esc_cancels_backspace_on_empty_cancels() {
    let mut r = normal_rig();
    r.keys(":mod");
    assert!(r.app.menu_open());
    r.code(KeyCode::Tab);
    assert_eq!(
        r.app.cmdline.text(),
        "model ",
        "a single candidate: Tab completes"
    );
    r.esc();
    assert_eq!(r.app.mode, Mode::Normal);
    assert!(r.app.cmdline.is_empty());

    // With several candidates Tab moves down the menu.
    let mut r = normal_rig();
    r.keys(":in");
    assert_eq!(r.app.menu_entries().len(), 3);
    r.code(KeyCode::Tab);
    assert_eq!(r.app.menu_selected, 1);
    r.code(KeyCode::Enter);
    assert_eq!(
        r.app.cmdline.text(),
        "intention-cancel ",
        "Enter accepts the selected entry"
    );
    assert_eq!(r.app.mode, Mode::Command);

    let mut r = normal_rig();
    r.keys(":");
    r.code(KeyCode::Backspace);
    assert_eq!(r.app.mode, Mode::Normal);
}

#[test]
fn message_line_shows_the_command_line_being_typed() {
    let mut r = normal_rig();
    r.keys(":stat");
    let s = r.screen(80, 24);
    assert!(s.lines().any(|l| l == ":stat"), "{s}");
}

// ------------------------------------------------------------------------------ menu

#[test]
fn menu_navigation_and_accept() {
    let mut r = insert_rig();
    r.keys("/");
    let all = r.app.menu_entries();
    assert!(all.len() >= 10);
    assert_eq!(r.app.menu_selected, 0);
    // (key, expected selection)
    let mut expect = 0usize;
    let n = all.len();
    for (k, delta) in [
        (key(KeyCode::Tab), 1isize),
        (key(KeyCode::Down), 1),
        (ctrl('n'), 1),
        (key(KeyCode::BackTab), -1),
        (key(KeyCode::Up), -1),
        (ctrl('p'), -1),
        (key(KeyCode::Up), -1),
    ] {
        r.press(k);
        expect = ((expect as isize + delta).rem_euclid(n as isize)) as usize;
        assert_eq!(r.app.menu_selected, expect, "{k:?}");
    }
    assert_eq!(expect, n - 1, "wraps around upwards");

    // Enter on a command without arguments runs it.
    let mut r = insert_rig();
    r.keys("/forg");
    assert_eq!(r.code(KeyCode::Enter), user(UserAction::Clean));
    assert!(r.app.input.is_empty());
    // On a command with an argument it only fills the line.
    let mut r = insert_rig();
    r.keys("/mod");
    assert!(r.code(KeyCode::Enter).is_empty());
    assert_eq!(r.app.input.text(), "/model ");
    // A complete command with optional arguments runs as typed.
    let mut r = insert_rig();
    r.keys("/provider");
    assert_eq!(r.code(KeyCode::Enter), user(UserAction::ProviderList));
    // Argument completion.
    let mut r = insert_rig();
    r.app.push_approval(golem::app::Approval {
        id: "apr-7".into(),
        operation: "run command".into(),
        subject: "x".into(),
        why: "y".into(),
        taint: agd_proto::TaintLevel::TrustedUser,
        answers: Vec::new(),
        guard: false,
    });
    r.keys("/deny a");
    assert_eq!(r.app.menu_entries().len(), 1);
    assert!(r.code(KeyCode::Enter).is_empty());
    assert_eq!(r.app.input.text(), "/deny apr-7");
    assert_eq!(
        r.code(KeyCode::Enter),
        user(UserAction::DenyNow {
            id: "apr-7".into(),
            note: "denied by user".into()
        })
    );
}

#[test]
fn menu_is_gated_by_capabilities_and_closed_after_a_space_with_no_completer() {
    let mut r = insert_rig();
    r.app.set_capabilities(vec!["subscribe".into()]);
    r.keys("/agat");
    assert!(
        r.app.menu_entries().is_empty(),
        "commands the daemon lacks are not listed"
    );
    let mut r = insert_rig();
    r.keys("/model fl");
    assert!(!r.app.menu_open());
    // `//text` is a literal prompt: no menu.
    let mut r = insert_rig();
    r.keys("//etc");
    assert!(!r.app.menu_open());
}

// ------------------------------------------------------------------------------ approvals

/// NORMAL mode with one approval pending, the keyboard in the approval window (`ga`).
fn approval_rig(command: &str) -> Rig {
    let mut r = approval_rig_unfocused(command);
    r.keys("ga");
    assert_eq!(r.app.focus, golem::app::Focus::Approval);
    r
}

/// NORMAL mode, the approval arrived while the user was in the transcript window.
fn approval_rig_unfocused(command: &str) -> Rig {
    let mut r = Rig::new();
    r.app.apply_status(&status(false), r.now);
    r.event(
        1,
        TurnEventKind::ApprovalRequested {
            approval: pending_approval("apr-1", command),
        },
    );
    assert_eq!(r.app.approvals.len(), 1);
    r
}

/// INSERT mode with one approval pending.
fn approval_rig_typing(command: &str) -> Rig {
    let mut r = approval_rig_unfocused(command);
    r.keys("i");
    assert_eq!(r.app.mode, Mode::Insert);
    r
}

#[test]
fn approval_keys_are_ignored_for_400_ms_after_the_box_appears() {
    let mut r = approval_rig("cargo publish");
    r.advance(399);
    assert!(r.keys("y").is_empty(), "inside the window");
    assert!(r.keys("n").is_empty());
    assert_eq!(r.app.approvals.len(), 1);
    r.advance(1);
    assert_eq!(
        r.keys("y"),
        user(UserAction::ApproveNow { id: "apr-1".into() })
    );
    assert!(r.app.approvals.is_empty());
    // The window is exactly 400 ms: not before, yes at it.
    let mut r = approval_rig("x");
    r.advance(400);
    assert_eq!(
        r.keys("n"),
        user(UserAction::DenyNow {
            id: "apr-1".into(),
            note: "denied by user".into()
        })
    );
}

#[test]
fn nothing_typed_in_insert_mode_can_answer_an_approval() {
    let mut r = approval_rig_typing("cargo publish");
    r.advance(10_000);
    for c in "yYnNAoy ]".chars() {
        let acts = r.press(ch(c));
        assert!(acts.is_empty(), "{c}");
    }
    r.code(KeyCode::Enter);
    assert_eq!(r.app.approvals.len(), 1, "still pending");
    // The typed text became a prompt, not an answer.
    assert!(r.app.history().iter().any(|h| h.contains("yYnN")));
    let s = r.screen(100, 30);
    assert!(s.contains("Approval needed"));
    assert!(s.contains("press esc, then y / n"));
    // The message line says so too.
    let mut r = approval_rig_typing("x");
    assert!(
        r.screen(100, 30)
            .contains("approval needed · esc then y / n")
    );
    // Even in COMMAND and SEARCH mode the keys are text.
    let mut r = approval_rig_typing("x");
    r.advance(1_000);
    r.esc();
    assert_eq!(
        r.app.focus,
        golem::app::Focus::Approval,
        "Esc goes to the approval box"
    );
    r.keys(":yn");
    assert_eq!(r.app.cmdline.text(), "yn");
    r.esc();
    r.press(ctrl('w'));
    r.keys("k");
    assert_eq!(r.app.focus, golem::app::Focus::Transcript);
    r.keys("/yn");
    assert_eq!(r.app.cmdline.text(), "yn");
    assert_eq!(r.app.approvals.len(), 1);
}

#[test]
fn approval_answers_y_n_capital_a_only_in_the_approval_window() {
    // A guard question about a command offers "always".
    let mut r = Rig::new();
    r.app.push_approval(golem::app::Approval {
        id: "guard-9".into(),
        operation: "run command".into(),
        subject: "make".into(),
        why: "no sandbox".into(),
        taint: agd_proto::TaintLevel::TrustedUser,
        answers: golem::app::sample_answers(),
        guard: true,
    });
    r.keys("ga");
    r.advance(500);
    // y and n answer at once; a, A and N show their rule first and apply on the second press.
    let again = |keys: &str, id: &str| {
        let mut r = Rig::new();
        r.app.push_approval(golem::app::Approval {
            id: id.into(),
            operation: "run command".into(),
            subject: "make".into(),
            why: "no sandbox".into(),
            taint: agd_proto::TaintLevel::TrustedUser,
            answers: golem::app::sample_answers(),
            guard: true,
        });
        r.keys("ga");
        r.advance(500);
        let first = r.keys(keys);
        let shown = r.screen(100, 30);
        (r, first, shown)
    };
    let (r1, first, _) = again("y", "g1");
    assert_eq!(first, user(UserAction::ApproveNow { id: "g1".into() }));
    assert!(r1.app.approvals.is_empty());
    let (_, first, _) = again("n", "g1");
    assert_eq!(
        first,
        user(UserAction::DenyNow {
            id: "g1".into(),
            note: "denied by user".into()
        })
    );
    for (key, rule, expected) in [
        (
            "a",
            "allow exec \"make\" sandbox=confined · in ~/proj",
            UserAction::ApproveAlways { id: "g1".into() },
        ),
        (
            "A",
            "allow exec \"make\" sandbox=confined · everywhere",
            UserAction::ApproveEverywhere { id: "g1".into() },
        ),
        (
            "N",
            "deny exec \"make\" · everywhere",
            UserAction::DenyNever { id: "g1".into() },
        ),
    ] {
        let (mut r, first, shown) = again(key, "g1");
        assert!(
            first.is_empty(),
            "{key}: the first press only shows the rule"
        );
        assert_eq!(r.app.approvals.len(), 1);
        assert!(
            shown.contains(&format!("will add: {rule}")) && shown.contains("again applies"),
            "{key}: the box shows the exact rule before it is applied:\n{shown}"
        );
        assert_eq!(
            r.keys(key),
            user(expected),
            "{key}: the second press applies it"
        );
        assert!(r.app.approvals.is_empty());
        // Another key in between disarms: a, then y answers once; a, ], a arms again.
        let (mut r, _, _) = again(key, "g1");
        assert!(r.keys("o").is_empty());
        assert!(r.keys(key).is_empty(), "{key}: disarmed by another key");
        assert!(r.screen(100, 30).contains("will add:"));
    }
    // Pressing a different arming key re-arms (it never applies the first one).
    let (mut r, _, _) = again("a", "g1");
    assert!(r.keys("A").is_empty());
    assert_eq!(
        r.keys("A"),
        user(UserAction::ApproveEverywhere { id: "g1".into() })
    );
    // An answer the engine did not offer is not accepted and not shown.
    let mut r = Rig::new();
    let mut answers = golem::app::sample_answers();
    answers.retain(|c| {
        !matches!(
            c.answer,
            golem::app::GuardAnswer::Here
                | golem::app::GuardAnswer::Everywhere
                | golem::app::GuardAnswer::Never
        )
    });
    r.app.push_approval(golem::app::Approval {
        id: "g2".into(),
        operation: "run command".into(),
        subject: "make".into(),
        why: "an env variable".into(),
        taint: agd_proto::TaintLevel::TrustedUser,
        answers,
        guard: true,
    });
    r.keys("ga");
    r.advance(500);
    let s = r.screen(100, 30);
    assert!(s.contains("y yes once") && s.contains("n no"), "{s}");
    assert!(!s.contains("always") && !s.contains("never"), "{s}");
    for k in ["a", "A", "N", "a", "A", "N"] {
        assert!(r.keys(k).is_empty(), "{k} is not offered");
    }
    assert_eq!(r.app.approvals.len(), 1);
    assert!(r.app.armed.is_none(), "nothing was armed");

    // A daemon approval has only y and n: a, A and N do nothing in the approval window.
    let mut r = approval_rig("x");
    r.advance(500);
    for k in ["a", "A", "N", "a", "A", "N"] {
        assert!(r.keys(k).is_empty());
    }
    assert_eq!(r.app.approvals.len(), 1);
    assert_eq!(r.app.mode, Mode::Normal);
    let s = approval_rig("x").screen(100, 30);
    assert!(
        !s.contains("always") && !s.contains("never"),
        "only yes and no for a daemon approval:\n{s}"
    );
}

#[test]
fn an_armed_answer_never_survives_a_new_box_or_the_guard_window() {
    let mut r = Rig::new();
    for id in ["g1", "g2"] {
        r.app.push_approval(golem::app::Approval {
            id: id.into(),
            operation: "run command".into(),
            subject: "make".into(),
            why: "w".into(),
            taint: agd_proto::TaintLevel::TrustedUser,
            answers: golem::app::sample_answers(),
            guard: true,
        });
    }
    r.keys("ga");
    // During the guard window nothing arms.
    assert!(r.keys("a").is_empty());
    assert!(r.app.armed.is_none());
    r.advance(500);
    r.keys("a");
    assert!(r.app.armed.is_some());
    // Moving to the next box disarms and restarts the guard window.
    r.keys("]");
    assert!(r.app.armed.is_none());
    r.advance(450);
    assert!(r.keys("a").is_empty());
    assert!(r.app.armed.is_some());
    // Leaving the window disarms.
    r.esc();
    assert!(r.app.armed.is_none());
}

#[test]
fn several_approvals_show_a_counter_and_bracket_keys_move_between_them() {
    let mut r = approval_rig("first");
    r.event(
        2,
        TurnEventKind::ApprovalRequested {
            approval: pending_approval("apr-2", "second"),
        },
    );
    r.event(
        3,
        TurnEventKind::ApprovalRequested {
            approval: pending_approval("apr-3", "third"),
        },
    );
    r.advance(500);
    assert!(r.screen(100, 30).contains("1 of 3"));
    r.keys("]");
    assert_eq!(r.app.current_approval().unwrap().id, "apr-2");
    assert!(r.screen(100, 30).contains("2 of 3"));
    // Moving resets the guard window: an immediate answer is ignored.
    assert!(r.keys("y").is_empty());
    r.advance(450);
    r.keys("[");
    assert_eq!(r.app.current_approval().unwrap().id, "apr-1");
    r.advance(450);
    r.keys("[");
    assert_eq!(r.app.current_approval().unwrap().id, "apr-3", "wraps");
    r.advance(450);
    assert_eq!(
        r.keys("y"),
        user(UserAction::ApproveNow { id: "apr-3".into() })
    );
    // The next box in line restarts the window.
    assert!(r.keys("n").is_empty());
    assert_eq!(r.app.approvals.len(), 2);
    assert!(r.screen(100, 30).contains(" of 2"));
    // The status line counts them.
    assert!(r.screen(100, 30).contains("2 approvals"));
}

#[test]
fn a_new_box_after_one_is_resolved_gets_its_own_guard_window() {
    let mut r = approval_rig("first");
    r.event(
        2,
        TurnEventKind::ApprovalRequested {
            approval: pending_approval("apr-2", "second"),
        },
    );
    r.advance(1_000);
    // The daemon resolves the one on screen; the user's `y` meant for it must not answer the next.
    r.event(
        3,
        TurnEventKind::ApprovalResolved {
            id: "apr-1".into(),
            approved: true,
        },
    );
    assert_eq!(r.app.current_approval().unwrap().id, "apr-2");
    assert!(r.keys("y").is_empty());
    r.advance(401);
    assert_eq!(
        r.keys("y"),
        user(UserAction::ApproveNow { id: "apr-2".into() })
    );
}

#[test]
fn typed_approve_and_deny_commands_still_work() {
    for (line, expected) in [
        (
            "/approve apr-1",
            UserAction::ApproveNow { id: "apr-1".into() },
        ),
        ("/approve", UserAction::ApproveNow { id: "apr-1".into() }),
        (
            "/approve apr-1 once",
            UserAction::ApproveNow { id: "apr-1".into() },
        ),
        (
            "/deny apr-1",
            UserAction::DenyNow {
                id: "apr-1".into(),
                note: "denied by user".into(),
            },
        ),
        (
            "/deny apr-1 too risky",
            UserAction::DenyNow {
                id: "apr-1".into(),
                note: "too risky".into(),
            },
        ),
    ] {
        let mut r = approval_rig_typing("x");
        r.keys(line);
        assert_eq!(r.code(KeyCode::Enter), user(expected), "{line}");
        assert!(r.app.approvals.is_empty());
        // No guard window applies to a deliberate typed command.
    }
    // From NORMAL mode through the colon line as well.
    let mut r = approval_rig("x");
    r.keys(":approve apr-1");
    assert_eq!(
        r.code(KeyCode::Enter),
        user(UserAction::ApproveNow { id: "apr-1".into() })
    );
}

#[test]
fn a_truncated_command_says_so_and_o_opens_it_in_full() {
    let long = format!("echo {}END-OF-COMMAND", "x".repeat(300));
    let mut r = approval_rig(&long);
    r.advance(500);
    let s = r.screen(100, 30);
    assert!(s.contains("truncated, o opens it in full"), "{s}");
    assert!(
        !s.contains("END-OF-COMMAND"),
        "the box shows only the start"
    );
    assert!(r.app.approval_truncated());
    r.keys("o");
    assert!(matches!(r.app.overlay, Some(Overlay::Approval(_))));
    let s = r.screen(100, 30);
    assert!(
        s.contains("END-OF-COMMAND"),
        "the overlay shows it in full:\n{s}"
    );
    r.keys("q");
    assert_eq!(r.app.overlay, None);
    // A short command offers no `o`.
    let mut r = approval_rig("ls");
    r.advance(500);
    assert!(!r.app.approval_truncated());
    r.keys("o");
    assert_eq!(r.app.overlay, None);
    assert!(!r.screen(100, 30).contains("open"));
}

#[test]
fn server_text_in_an_approval_is_sanitised() {
    let hostile = "rm -rf /\x1b[2J\x1b]52;c;ZXZpbA==\x07 \u{202e}reversed\nsecond line";
    let mut r = approval_rig(hostile);
    r.advance(500);
    let s = r.screen(100, 30);
    assert!(
        !s.contains('\x1b') && !s.contains('\u{7}') && !s.contains('\u{202e}'),
        "{s:?}"
    );
    assert!(
        r.app
            .current_approval()
            .unwrap()
            .subject
            .contains("rm -rf /?")
    );
    // And the overlay.
    r.app.approvals[0].subject = format!("{}\x1b[31m", "y".repeat(500));
    r.keys("o");
    assert!(!r.screen(100, 30).contains('\x1b'));
}

#[test]
fn guard_and_daemon_approvals_use_the_same_box() {
    let mut daemon = approval_rig("cargo publish");
    daemon.advance(500);
    let d = daemon.screen(100, 30);
    let mut guard = Rig::new();
    guard.app.push_approval(golem::app::Approval {
        id: "guard-1".into(),
        operation: "run command".into(),
        subject: "cargo publish".into(),
        why: "the command runs without a sandbox".into(),
        taint: agd_proto::TaintLevel::TrustedUser,
        answers: golem::app::sample_answers(),
        guard: true,
    });
    guard.keys("ga");
    guard.advance(500);
    let g = guard.screen(100, 30);
    for needle in [
        "Approval needed",
        "run command",
        "cargo publish",
        "why: the command runs without a sandbox",
        "y yes",
        "n no",
    ] {
        assert!(d.contains(needle) && g.contains(needle), "{needle}");
    }
}

// ------------------------------------------------------------------------------ search

fn search_rig() -> Rig {
    let mut r = Rig::new();
    for (i, t) in [
        "alpha one",
        "beta two",
        "alpha three and ALPHA four",
        "gamma",
    ]
    .iter()
    .enumerate()
    {
        r.event(i as u64 * 3 + 1, user_message(t));
        r.event(i as u64 * 3 + 2, finished());
    }
    r.screen(80, 24);
    r
}

fn highlighted(r: &mut Rig, w: u16, h: u16) -> String {
    use ratatui::backend::TestBackend;
    use ratatui::style::Modifier;
    r.app.now = r.now;
    let mut term = ratatui::Terminal::new(TestBackend::new(w, h)).unwrap();
    for _ in 0..2 {
        term.draw(|f| golem::view::draw(f, &mut r.app, &theme()))
            .unwrap();
    }
    let buf = term.backend().buffer();
    let mut out = String::new();
    for y in 0..h {
        for x in 0..w {
            let c = &buf[(x, y)];
            if c.modifier.contains(Modifier::REVERSED) && y < h - 6 {
                out.push_str(c.symbol());
            }
        }
    }
    out
}

#[test]
fn search_finds_highlights_and_cycles() {
    let mut r = search_rig();
    r.keys("/alpha");
    assert_eq!(r.app.mode, Mode::Search);
    let st = r.app.search.clone().unwrap();
    assert_eq!(st.matches.len(), 3, "incremental: found while typing");
    assert_eq!(st.cur, Some(0));
    assert_eq!(
        highlighted(&mut r, 80, 24),
        "alphaalphaALPHA",
        "case-insensitive highlight on every hit"
    );
    r.code(KeyCode::Enter);
    assert_eq!(r.app.mode, Mode::Normal);
    assert_eq!(r.app.message_text(), Some("[1/3] alpha"));
    assert_eq!(r.app.transcript.selected, Some(0));
    r.keys("n");
    assert_eq!(r.app.search.as_ref().unwrap().cur, Some(1));
    assert_eq!(r.app.message_text(), Some("[2/3] alpha"));
    r.keys("n");
    r.keys("n");
    assert_eq!(r.app.search.as_ref().unwrap().cur, Some(0), "wraps around");
    r.keys("N");
    assert_eq!(r.app.search.as_ref().unwrap().cur, Some(2), "N goes back");
    // Esc clears the highlight.
    r.esc();
    assert!(r.app.search.is_none());
    assert_eq!(highlighted(&mut r, 80, 24), "");
    // A pattern that is not there is an error and leaves no highlight state.
    r.keys("/zzz");
    r.code(KeyCode::Enter);
    assert!(r.app.msg.as_ref().unwrap().error);
    assert!(
        r.app
            .message_text()
            .unwrap()
            .contains("pattern not found: zzz")
    );
    assert!(r.app.search.is_none());
    // Esc while typing the pattern cancels.
    r.keys("/be");
    assert_eq!(r.app.search.as_ref().unwrap().matches.len(), 1);
    r.esc();
    assert!(r.app.search.is_none());
    assert_eq!(r.app.mode, Mode::Normal);
    // n without any search says so.
    let mut r = search_rig();
    r.keys("n");
    assert!(
        r.app.message_text().unwrap().contains("E35"),
        "{:?}",
        r.app.message_text()
    );
}

#[test]
fn search_scrolls_to_the_match_and_opens_a_fold() {
    let mut r = Rig::new();
    r.event(1, user_message("start"));
    r.event(2, reasoning("the needle hides inside folded reasoning"));
    r.event(3, text("done"));
    for i in 0..40 {
        r.event(10 + i, text(&format!("\n\nfiller paragraph {i}")));
    }
    r.event(80, finished());
    r.screen(80, 24);
    assert!(!r.screen(80, 24).contains("needle"));
    r.keys("/needle");
    r.code(KeyCode::Enter);
    let s = r.screen(80, 24);
    assert!(
        s.contains("needle hides inside"),
        "scrolled to the hit and unfolded it:\n{s}"
    );
}

// ------------------------------------------------------------------------------ mode names

#[test]
fn the_status_line_shows_the_mode_in_each_mode() {
    let mut r = Rig::new();
    r.app.apply_status(&status(true), r.now);
    let row =
        |r: &mut Rig| -> String { r.screen(100, 30).lines().rev().nth(1).unwrap().to_string() };
    let shows = |r: &mut Rig, mode: &str| {
        let line = row(r);
        assert!(line.trim_start().starts_with(mode), "{mode}: {line}");
    };
    shows(&mut r, "NORMAL");
    r.keys("i");
    shows(&mut r, "INSERT");
    r.keys("abc");
    r.esc();
    shows(&mut r, "NORMAL");
    r.keys("v");
    shows(&mut r, "VISUAL");
    r.esc();
    r.keys("V");
    shows(&mut r, "V-LINE");
    r.esc();
    r.press(ctrl('v'));
    shows(&mut r, "V-BLOCK");
    r.esc();
    r.keys("R");
    shows(&mut r, "REPLACE");
    r.esc();
    r.app.input.clear();
    r.keys(":");
    shows(&mut r, "COMMAND");
    r.esc();
    r.keys("/");
    shows(&mut r, "SEARCH");
    r.esc();
    r.keys("i/login synthetic");
    r.code(KeyCode::Enter);
    shows(&mut r, "SECRET");
}

// ------------------------------------------------------------------------------ the table itself

#[test]
fn every_row_of_the_key_table_resolves_to_its_own_action() {
    for b in KEYMAP {
        if b.keys.is_empty() {
            continue;
        }
        if b.seq {
            assert_eq!(
                keymap::lookup(b.scope, b.keys),
                Lookup::Act(b.act),
                "{}",
                b.label
            );
            assert_eq!(
                keymap::lookup(b.scope, &b.keys[..1]),
                Lookup::Pending,
                "{}",
                b.label
            );
        } else {
            for k in b.keys {
                assert_eq!(
                    keymap::lookup(b.scope, &[*k]),
                    Lookup::Act(b.act),
                    "{} {k:?}",
                    b.label
                );
            }
        }
    }
}

#[test]
fn the_help_overlay_is_generated_from_the_key_table() {
    let mut r = Rig::new();
    r.keys("g?");
    let mut seen = String::new();
    // Page through the overlay with PageDown.
    for _ in 0..12 {
        seen.push_str(&r.screen(120, 40));
        r.code(KeyCode::PageDown);
    }
    for scope in keymap::HELP_SCOPES {
        assert!(seen.contains(scope.title()), "{}", scope.title());
        for row in keymap::help_rows(*scope) {
            assert!(
                seen.contains(row.label),
                "help is missing the keys {:?}",
                row.label
            );
            let first_words: String = row
                .desc
                .split_whitespace()
                .take(3)
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                seen.contains(&first_words),
                "help is missing {first_words:?}"
            );
        }
    }
    // The commands come from the registry.
    assert!(seen.contains("/intention-cancel"));
    // A capability the daemon lacks hides its commands from the overlay too.
    let mut r = Rig::new();
    r.app.set_capabilities(vec!["subscribe".into()]);
    r.keys("g?");
    let mut seen = String::new();
    for _ in 0..12 {
        seen.push_str(&r.screen(120, 40));
        r.code(KeyCode::PageDown);
    }
    assert!(!seen.contains("/intention-cancel"));
    // `q` and Esc close it.
    r.keys("q");
    assert_eq!(r.app.overlay, None);
}

#[test]
fn overlay_keys_scroll_and_close_and_do_not_leak_to_the_input() {
    let mut r = Rig::new();
    r.keys("g?");
    assert!(r.keys("hello").is_empty());
    assert!(r.app.input.is_empty(), "keys go to the overlay");
    r.keys("j");
    assert_eq!(r.app.overlay_scroll, 1);
    r.keys("k");
    assert_eq!(r.app.overlay_scroll, 0);
    r.esc();
    assert_eq!(r.app.overlay, None);
    // The inspector opens with /inspect and closes with /inspect off.
    r.keys("i/inspect");
    r.code(KeyCode::Enter);
    assert_eq!(r.app.overlay, Some(Overlay::Inspector(None)));
    assert!(r.screen(100, 30).contains("Inspector"));
    r.keys("q");
    r.keys("/inspect req-1");
    r.code(KeyCode::Enter);
    assert_eq!(
        r.app.overlay,
        Some(Overlay::Inspector(Some("req-1".into())))
    );
    r.keys("q");
}

// ------------------------------------------------------------------------------ Ctrl-L

#[test]
fn ctrl_l_clears_the_view_in_insert_and_normal_and_is_ignored_elsewhere() {
    // (name, setup, whether the view is cleared, input text afterwards)
    type Setup = fn(&mut Rig);
    let cases: Vec<(&str, Setup, bool)> = vec![
        ("insert", |r| drop(r.keys("i")), true),
        ("normal", |_| {}, true),
        (
            "insert with the command menu open",
            |r| {
                r.keys("i");
                r.keys("/");
                assert!(r.app.menu_open());
            },
            true,
        ),
        (
            "help overlay",
            |r| r.app.overlay = Some(Overlay::Help),
            false,
        ),
        ("command line", |r| drop(r.keys(":")), false),
        ("search line", |r| drop(r.keys("/")), false),
        (
            "masked secret entry",
            |r| {
                r.app
                    .apply_effect(golem::commands::UiEffect::BeginSecretEntry("p".into()))
            },
            false,
        ),
    ];
    for (name, setup, cleared) in cases {
        let mut r = long_rig();
        setup(&mut r);
        let mode = r.app.current_mode();
        let input = r.app.input.text().to_string();
        let cmd = r.app.cmdline.text().to_string();
        let items = r.app.transcript.entries.len();
        let acts = r.press(ctrl('l'));
        assert!(acts.is_empty(), "{name}: no daemon request");
        assert_eq!(r.app.transcript.clear.is_some(), cleared, "{name}");
        assert_eq!(r.app.current_mode(), mode, "{name}");
        assert_eq!(r.app.input.text(), input, "{name}: input untouched");
        assert_eq!(r.app.cmdline.text(), cmd, "{name}: line untouched");
        assert_eq!(r.app.transcript.entries.len(), items, "{name}");
        if name.contains("menu") {
            assert!(!r.app.menu_open(), "{name}: the menu is closed first");
        }
        if cleared {
            let anchor = r.app.transcript.clear.unwrap();
            assert_eq!(anchor.item, items, "{name}: at the end");
        }
    }
}

#[test]
fn ctrl_l_leaves_selection_search_and_history_alone() {
    let mut r = long_rig();
    r.keys("{");
    r.keys("/answer number 3");
    r.code(KeyCode::Enter);
    let selected = r.app.transcript.selected;
    let search = r.app.search.as_ref().map(|s| (s.query.clone(), s.cur));
    assert!(selected.is_some() && search.is_some());
    r.press(ctrl('l'));
    assert_eq!(r.app.transcript.selected, selected);
    assert_eq!(
        r.app.search.as_ref().map(|s| (s.query.clone(), s.cur)),
        search
    );
    assert!(r.app.history().is_empty());
}
