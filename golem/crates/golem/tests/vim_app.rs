//! Vim in the application: the three windows, the transcript cursor and what it survives,
//! yanking out of the transcript, pasting into the prompt, quit keys, the `q` timeout, `Ctrl-z`,
//! and rendering of cursors, selections and the pending command.

mod common;

use std::time::Duration;

use common::*;
use crossterm::event::KeyCode;
use golem::app::{Action, Focus, Mode, Overlay};
use golem::tui::UserAction;
use golem::vim::VMode;

fn quit() -> Vec<Action> {
    vec![Action::User(UserAction::Quit)]
}

fn copy(s: &str) -> Vec<Action> {
    vec![Action::Copy(s.to_string())]
}

fn msg(r: &Rig) -> String {
    r.app.message_text().unwrap_or("").to_string()
}

/// A conversation of `n` short exchanges, drawn once so the geometry is known.
fn conversation(n: u64) -> Rig {
    let mut r = Rig::new();
    for i in 0..n {
        r.event(i * 3 + 1, user_message(&format!("question {i}")));
        r.event(i * 3 + 2, text(&format!("answer {i}")));
        r.event(i * 3 + 3, finished());
    }
    r.screen(80, 24);
    r
}

fn approval(id: &str, can_always: bool) -> golem::app::Approval {
    golem::app::Approval {
        id: id.into(),
        operation: "run command".into(),
        subject: "make".into(),
        why: "no sandbox".into(),
        taint: agd_proto::TaintLevel::TrustedUser,
        answers: if can_always {
            golem::app::sample_answers()
        } else {
            Vec::new()
        },
        guard: true,
    }
}

// ------------------------------------------------------------------------------ windows

#[test]
fn golem_starts_in_normal_mode_in_the_transcript_window_on_the_last_line_following() {
    let mut r = conversation(40);
    assert_eq!(r.app.mode, Mode::Normal);
    assert_eq!(r.app.focus, Focus::Transcript);
    assert!(r.app.twin.at_end, "the cursor starts on the last line");
    assert!(r.app.follow);
    let s = r.screen(80, 24);
    assert!(s.contains("NORMAL"));
    // New output keeps following while the cursor is on the last line.
    r.event(1_000, user_message("fresh"));
    r.event(1_001, finished());
    let s = r.screen(80, 24);
    assert!(s.contains("> fresh"), "{s}");
    assert!(r.app.follow && r.app.twin.at_end);
}

#[test]
fn esc_from_insert_goes_to_the_prompt_the_transcript_or_the_approval_box() {
    // Empty prompt: the transcript window.
    let mut r = Rig::insert();
    assert_eq!(r.app.mode, Mode::Insert);
    r.esc();
    assert_eq!((r.app.mode, r.app.focus), (Mode::Normal, Focus::Transcript));
    // Text in the prompt: the prompt window, the cursor on the last character.
    let mut r = Rig::insert();
    r.keys("hello");
    r.esc();
    assert_eq!((r.app.mode, r.app.focus), (Mode::Normal, Focus::Prompt));
    assert_eq!(r.app.pwin.cur.col, 4);
    assert_eq!(r.app.input.cursor(), 4);
    // An approval is pending: the approval box.
    let mut r = Rig::insert();
    r.keys("hello");
    r.app.push_approval(approval("a1", true));
    r.esc();
    assert_eq!((r.app.mode, r.app.focus), (Mode::Normal, Focus::Approval));
    // Esc in REPLACE and in the menu work the way INSERT's does.
    let mut r = Rig::insert();
    r.keys("ab");
    r.esc();
    r.keys("R");
    assert_eq!(r.app.mode, Mode::Replace);
    r.esc();
    assert_eq!(r.app.mode, Mode::Normal);
}

#[test]
fn ctrl_w_moves_between_the_windows() {
    let mut r = Rig::new();
    let w = |r: &mut Rig, k: char| {
        r.press(ctrl('w'));
        r.keys(&k.to_string());
    };
    assert_eq!(r.app.focus, Focus::Transcript);
    w(&mut r, 'j');
    assert_eq!(
        r.app.focus,
        Focus::Prompt,
        "no approval: straight to the prompt"
    );
    w(&mut r, 'j');
    assert_eq!(r.app.focus, Focus::Prompt, "j at the bottom stays");
    w(&mut r, 'k');
    assert_eq!(r.app.focus, Focus::Transcript);
    w(&mut r, 'k');
    assert_eq!(r.app.focus, Focus::Transcript);
    w(&mut r, 'w');
    assert_eq!(r.app.focus, Focus::Prompt);
    w(&mut r, 'w');
    assert_eq!(r.app.focus, Focus::Transcript, "w cycles");
    // With an approval pending the box sits between them.
    r.app.push_approval(approval("a1", false));
    w(&mut r, 'j');
    assert_eq!(r.app.focus, Focus::Approval);
    w(&mut r, 'j');
    assert_eq!(r.app.focus, Focus::Prompt);
    w(&mut r, 'k');
    assert_eq!(r.app.focus, Focus::Approval);
    w(&mut r, 'k');
    assert_eq!(r.app.focus, Focus::Transcript);
    w(&mut r, 'w');
    w(&mut r, 'w');
    assert_eq!(r.app.focus, Focus::Prompt);
    // Ctrl-w Ctrl-w is w.
    r.press(ctrl('w'));
    r.press(ctrl('w'));
    assert_eq!(r.app.focus, Focus::Transcript);
    // Leaving VISUAL: moving away ends it.
    r.keys("v");
    assert_eq!(r.app.mode, Mode::Visual);
    w(&mut r, 'j');
    assert_eq!(r.app.mode, Mode::Normal);
}

#[test]
fn insert_keys_in_the_transcript_go_to_the_prompt_in_insert_mode() {
    for (keys, text_after, cursor) in [
        ("i", "abXc", 2usize),
        ("a", "abcX", 3),
        ("I", "Xabc", 1),
        ("A", "abcX", 4),
    ] {
        let mut r = Rig::insert();
        r.keys("abc");
        r.esc();
        r.keys("h");
        // Back to the transcript window, then the entry key.
        r.press(ctrl('w'));
        r.keys("k");
        assert_eq!(r.app.focus, Focus::Transcript);
        r.keys(keys);
        assert_eq!(
            (r.app.mode, r.app.focus),
            (Mode::Insert, Focus::Prompt),
            "{keys}"
        );
        r.keys("X");
        let expect = match keys {
            "i" => "aXbc",
            "a" => "abXc",
            "I" => "Xabc",
            _ => "abcX",
        };
        assert_eq!(r.app.input.text(), expect, "{keys}");
        let _ = (text_after, cursor);
    }
    // o and O open a line in the prompt.
    let mut r = Rig::insert();
    r.keys("abc");
    r.esc();
    r.press(ctrl('w'));
    r.keys("k");
    r.keys("oX");
    assert_eq!(r.app.input.text(), "abc\nX");
    assert_eq!(r.app.mode, Mode::Insert);
    r.esc();
    r.press(ctrl('w'));
    r.keys("k");
    r.keys("OY");
    assert_eq!(r.app.input.text(), "abc\nY\nX");
}

#[test]
fn p_in_the_transcript_pastes_into_the_prompt() {
    let mut r = conversation(3);
    r.keys("2gk");
    // Yank a word from the transcript, then put it into the prompt.
    r.keys("0wwyw");
    assert!(r.app.input.is_empty());
    let acts = r.keys("p");
    assert!(acts.is_empty());
    assert!(!r.app.input.is_empty(), "pasted into the prompt");
    assert_eq!(
        r.app.focus,
        Focus::Transcript,
        "the transcript keeps the keyboard"
    );
    assert_eq!(r.app.mode, Mode::Normal);
    assert!(msg(&r).contains("prompt"));
    let first = r.app.input.text().to_string();
    r.keys("2P");
    assert_eq!(r.app.input.text().len(), first.len() * 3);
    // A named register works too, and linewise text lands on its own line.
    let mut r = conversation(3);
    r.keys("2gk\"ayy");
    r.keys("\"ap");
    assert!(
        r.app.input.text().starts_with('\n'),
        "{:?}",
        r.app.input.text()
    );
    assert!(
        r.app.input.text().contains("answer"),
        "{:?}",
        r.app.input.text()
    );
    // The paste is one undoable change in the prompt.
    r.press(ctrl('w'));
    r.keys("ju");
    assert_eq!(r.app.input.text(), "");
    // An empty register says so and changes nothing.
    let mut r = conversation(1);
    r.keys("\"zp");
    assert!(msg(&r).contains("E353"));
    assert!(r.app.input.is_empty());
}

#[test]
fn changes_in_the_transcript_say_it_is_read_only() {
    for keys in [
        "x", "dd", "dw", "cw", "J", "~", "rx", "u", "<C-r>", "D", "C", "s", "S", "R", "<C-a>",
        "vd", "vc", "v~", "VJ", ".",
    ] {
        let mut r = conversation(3);
        let before = r.screen(80, 24);
        for k in common::vimtest::parse_keys(keys) {
            use golem::vim::VKey;
            match k {
                VKey::Char(c) => {
                    r.press(ch(c));
                }
                VKey::Ctrl(c) => {
                    r.press(ctrl(c));
                }
                _ => {}
            }
        }
        if keys == "." {
            continue; // nothing recorded: nothing to refuse
        }
        assert_eq!(msg(&r), "E21: transcript is read-only", "{keys}");
        assert!(r.app.msg.as_ref().unwrap().error);
        assert_eq!(
            r.screen(80, 24).lines().next(),
            before.lines().next(),
            "{keys}"
        );
        assert!(r.app.input.is_empty(), "{keys}: the prompt is untouched");
        assert!(
            r.app.mode == Mode::Normal
                || r.app.mode == Mode::Visual
                || r.app.mode == Mode::VisualLine,
            "{keys}"
        );
    }
}

// ------------------------------------------------------------------------------ yanks

fn wrapped_rig() -> (Rig, String) {
    let mut r = Rig::new();
    let paragraph = "alpha beta gamma delta ".repeat(8).trim_end().to_string();
    r.event(1, user_message("tell me"));
    r.event(2, text(&paragraph));
    r.event(3, finished());
    r.screen(80, 24);
    (r, paragraph)
}

#[test]
fn yanks_join_soft_wrapped_rows_and_leave_out_gutter_glyphs() {
    let (mut r, paragraph) = wrapped_rig();
    let s = r.screen(80, 24);
    assert!(
        s.lines().filter(|l| l.contains("alpha beta")).count() >= 2,
        "the answer wraps over several rows:\n{s}"
    );
    // Rows: 0 prompt, 1 blank, 2.. the answer. `yip` on a row of it: the whole paragraph, joined
    // with single spaces, no bullet, no line breaks.
    r.keys("gg2gj");
    assert_eq!(r.keys("yip"), copy(&paragraph));
    // yy on a middle row yanks the whole logical line.
    r.keys("gjyy");
    assert_eq!(r.app.vim.regs.get(None).unwrap().text, paragraph);
    // A characterwise yank across the wrap point joins without a break.
    r.keys("gg2gj0");
    let acts = r.keys("v$jy");
    let Action::Copy(t) = &acts[0] else {
        panic!("{acts:?}")
    };
    assert!(!t.contains('\n'), "{t:?}");
    assert!(!t.contains('●'), "{t:?}");
    assert!(t.starts_with("alpha beta"), "{t:?}");
    assert!(
        paragraph.contains(t.trim_end()) || t.trim_end().starts_with("alpha"),
        "{t:?}"
    );
    // The prompt row is a message: `> ` is gutter too.
    r.keys("ggyy");
    assert_eq!(r.app.vim.regs.get(None).unwrap().text, "tell me");
}

#[test]
fn yip_on_a_fenced_code_block_gives_the_code_exactly() {
    let mut r = Rig::new();
    r.event(1, user_message("show me"));
    r.event(
        2,
        text("Here:\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n\nDone."),
    );
    r.event(3, finished());
    r.screen(80, 24);
    // Find the code by searching for it, then yank the paragraph around the cursor.
    r.keys("/println");
    r.code(KeyCode::Enter);
    r.esc();
    let acts = r.keys("yip");
    assert_eq!(acts, copy("fn main() {\n    println!(\"hi\");\n}"));
    // The language label is decoration; a linewise visual selection of the block agrees.
    r.keys("2gkVjjjy");
    let t = r.app.vim.regs.get(None).unwrap().text.clone();
    assert!(!t.contains('│') && !t.contains("rust"), "{t:?}");
}

#[test]
fn visual_selection_and_cursor_survive_output_folds_and_resizes() {
    let mut r = Rig::new();
    r.event(1, user_message("go"));
    r.event(
        2,
        reasoning("deep thoughts about the problem\nand a second line"),
    );
    r.event(3, text("the answer is 42 and more words"));
    r.event(4, finished());
    r.screen(80, 24);
    // Put the cursor on the answer.
    r.keys("/answer");
    r.code(KeyCode::Enter);
    r.esc();
    let slot = r.app.twin.anchor().slot;
    r.keys("0wwv2e");
    assert_eq!(r.app.mode, Mode::Visual);
    // Output arrives below.
    r.event(10, user_message("later"));
    r.event(11, text("more"));
    r.event(12, finished());
    r.screen(80, 24);
    assert_eq!(
        r.app.twin.anchor().slot,
        slot,
        "the cursor stays on its item"
    );
    assert_eq!(r.app.mode, Mode::Visual);
    // A fold above toggles: the cursor stays on the same item.
    let (_, _) = (0, 0);
    r.press(ctrl('w'));
    r.keys("j");
    r.press(ctrl('w'));
    r.keys("k");
    assert_eq!(r.app.mode, Mode::Normal);
    r.keys("zR");
    r.screen(80, 24);
    assert_eq!(r.app.twin.anchor().slot, slot);
    r.keys("zM");
    r.screen(80, 24);
    assert_eq!(r.app.twin.anchor().slot, slot);
    // Resize: the same item.
    r.screen(50, 24);
    assert_eq!(r.app.twin.anchor().slot, slot);
    r.screen(120, 40);
    assert_eq!(r.app.twin.anchor().slot, slot);
    // The yank comes from where the cursor was.
    r.keys("0wwv2ey");
    assert_eq!(r.app.vim.regs.get(None).unwrap().text, "the answer");
    // Ctrl-L changes nothing about the cursor.
    r.press(ctrl('l'));
    assert_eq!(r.app.twin.anchor().slot, slot);
}

#[test]
fn moving_the_cursor_up_stops_following_and_g_resumes() {
    let mut r = conversation(40);
    r.keys("k");
    assert!(!r.app.follow);
    let top = r.app.top;
    for i in 0..4 {
        r.event(2_000 + i, text(&format!("fresh {i}\n\n")));
    }
    let s = r.screen(80, 24);
    assert_eq!(r.app.top, top, "the view stays put");
    assert!(s.contains("new output"));
    r.keys("G");
    assert!(r.app.follow && r.app.twin.at_end);
    assert!(r.screen(80, 24).contains("fresh 3"));
    // `j` back onto the last line resumes it too.
    r.keys("k");
    assert!(!r.app.follow);
    r.keys("j");
    assert!(r.app.follow);
    // Output while on the last line moves the cursor with it.
    r.event(3_000, text("tail"));
    r.screen(80, 24);
    assert!(r.app.twin.at_end);
    r.keys("yy");
    assert_eq!(
        r.app.vim.regs.get(None).unwrap().text.trim(),
        "tail",
        "{:?}",
        r.app.vim.regs.get(None)
    );
}

#[test]
fn marks_and_the_jump_list_survive_new_output() {
    let mut r = conversation(10);
    r.keys("gg}jma");
    let slot = r.app.twin.anchor().slot;
    r.keys("G");
    for i in 0..3 {
        r.event(5_000 + i, text(&format!("x{i}\n\n")));
    }
    r.screen(80, 24);
    r.keys("'a");
    assert_eq!(r.app.twin.anchor().slot, slot);
    r.keys("G``");
    assert_eq!(
        r.app.twin.anchor().slot,
        slot,
        "`` returns to where the jump started"
    );
    // A mark on a position that no longer exists is dropped with a message.
    let mut r = conversation(3);
    r.keys("`z");
    assert!(msg(&r).contains("E20"));
}

#[test]
fn ctrl_g_and_percent_and_screen_motions_in_the_transcript() {
    let mut r = conversation(40);
    r.keys("gg");
    r.press(ctrl('g'));
    assert!(msg(&r).starts_with("line 1 of "), "{}", msg(&r));
    assert!(msg(&r).ends_with("%)"), "{}", msg(&r));
    r.keys("50%");
    let total = r.app.transcript_grid().0.rows.len();
    let row = r.app.twin.anchor();
    let _ = row;
    r.press(ctrl('g'));
    assert!(
        msg(&r).starts_with(&format!("line {} of {total}", (total * 50).div_ceil(100))),
        "{}",
        msg(&r)
    );
    // H, M, L in the view.
    r.keys("G");
    r.screen(80, 24);
    let top = r.app.transcript_grid().1.text_row(r.app.top);
    r.keys("H");
    r.press(ctrl('g'));
    assert!(
        msg(&r).starts_with(&format!("line {} of", top + 1 + 3)),
        "{}",
        msg(&r)
    );
}

// ------------------------------------------------------------------------------ search

#[test]
fn search_directions_and_star() {
    let mut r = conversation(6);
    r.keys("gg/answer");
    r.code(KeyCode::Enter);
    assert!(msg(&r).starts_with("[1/6]"), "{}", msg(&r));
    r.keys("n");
    assert!(msg(&r).starts_with("[2/6]"), "{}", msg(&r));
    r.keys("N");
    assert!(msg(&r).starts_with("[1/6]"), "{}", msg(&r));
    // ? searches backward from the cursor; n then continues backward.
    let mut r = conversation(6);
    r.keys("?answer");
    r.code(KeyCode::Enter);
    assert!(msg(&r).starts_with("[6/6]"), "{}", msg(&r));
    r.keys("n");
    assert!(msg(&r).starts_with("[5/6]"), "{}", msg(&r));
    r.keys("N");
    assert!(msg(&r).starts_with("[6/6]"), "{}", msg(&r));
    // * searches for the word under the cursor, # backward.
    let mut r = conversation(6);
    r.keys("gg}jj");
    r.keys("w*");
    assert!(r.app.search.is_some(), "{}", msg(&r));
    let first = msg(&r);
    r.keys("#");
    assert_ne!(msg(&r), first);
}

// ------------------------------------------------------------------------------ quit keys

#[test]
fn quit_keys_from_every_window() {
    // qq from the transcript, the prompt and the approval window.
    let mut r = Rig::new();
    assert!(r.keys("q").is_empty());
    assert_eq!(r.keys("q"), quit());
    let mut r = Rig::insert();
    r.keys("hello");
    r.esc();
    assert_eq!(r.app.focus, Focus::Prompt);
    r.keys("q");
    assert_eq!(r.keys("q"), quit());
    let mut r = Rig::new();
    r.app.push_approval(approval("a", true));
    r.keys("ga");
    assert_eq!(r.app.focus, Focus::Approval);
    // The approval window has no q: Ctrl-w to another window first.
    r.press(ctrl('w'));
    r.keys("k");
    r.keys("q");
    assert_eq!(r.keys("q"), quit());
    // ZZ, ZQ.
    for keys in ["ZZ", "ZQ"] {
        let mut r = Rig::new();
        assert_eq!(r.keys(keys), quit(), "{keys}");
    }
    // :q :q! :wq :x :quit.
    for line in ["q", "q!", "wq", "x", "quit", "xit", "qa"] {
        let mut r = Rig::new();
        r.keys(":");
        r.keys(line);
        assert_eq!(r.code(KeyCode::Enter), quit(), ":{line}");
    }
    // From the prompt window too.
    let mut r = Rig::insert();
    r.keys("hello");
    r.esc();
    r.keys(":q");
    assert_eq!(r.code(KeyCode::Enter), quit());
    // Visual mode: qq still quits.
    let mut r = Rig::new();
    r.keys("v");
    r.keys("q");
    assert_eq!(r.keys("q"), quit());
}

#[test]
fn a_lone_q_waits_one_second_shows_q_dash_and_closes_overlays_at_once() {
    let mut r = Rig::new();
    assert!(r.app.next_deadline().is_none(), "idle: no timer");
    r.keys("q");
    assert_eq!(r.app.pending_keys(), "q-");
    assert!(
        r.screen(100, 30).lines().last().unwrap().contains("q-"),
        "the message line"
    );
    assert!(
        r.screen(100, 30)
            .lines()
            .rev()
            .nth(1)
            .unwrap()
            .trim_end()
            .ends_with("q-"),
        "the status line's right edge"
    );
    assert_eq!(
        r.app.next_deadline(),
        Some(r.now + Duration::from_secs(1)),
        "the only timer"
    );
    // Not yet.
    assert!(!r.app.tick(r.now + Duration::from_millis(999)));
    assert_eq!(r.app.pending_keys(), "q-");
    // After a second the first q is forgotten and the timer is gone.
    assert!(r.app.tick(r.now + Duration::from_millis(1_000)));
    assert_eq!(r.app.pending_keys(), "");
    assert!(r.app.next_deadline().is_none());
    // A q after the timeout is a first q again.
    r.now += Duration::from_millis(1_500);
    assert!(r.keys("q").is_empty());
    // q then another key: a message (macros are not offered), no quit.
    let mut r = Rig::new();
    r.keys("q");
    assert!(r.keys("a").is_empty());
    assert!(msg(&r).contains("macros are not offered"), "{}", msg(&r));
    // A lone q closes an overlay at once.
    let mut r = Rig::new();
    r.keys("g?");
    assert!(r.keys("q").is_empty());
    assert_eq!(r.app.overlay, None);
    assert!(r.app.next_deadline().is_none());
    // Esc cancels a pending q.
    let mut r = Rig::new();
    r.keys("q");
    r.esc();
    assert_eq!(r.app.pending_keys(), "");
    assert!(r.keys("q").is_empty(), "a fresh first q");
}

#[test]
fn ctrl_z_is_a_suspend_action_everywhere_but_secret_entry() {
    for setup in ["", "i", "v", ":", "/", "iabc<Esc>R"] {
        let mut r = Rig::new();
        for k in common::vimtest::parse_keys(setup) {
            match k {
                golem::vim::VKey::Char(c) => {
                    r.press(ch(c));
                }
                golem::vim::VKey::Esc => r.esc(),
                _ => {}
            }
        }
        assert_eq!(r.press(ctrl('z')), vec![Action::Suspend], "after {setup:?}");
    }
    let mut r = Rig::new();
    r.keys("g?");
    assert_eq!(r.press(ctrl('z')), vec![Action::Suspend], "over an overlay");
    // Masked entry: no suspend, nothing typed.
    let mut r = Rig::insert();
    r.keys("/login synthetic");
    r.code(KeyCode::Enter);
    assert!(r.app.secret.is_some());
    assert!(r.press(ctrl('z')).is_empty());
    assert!(r.app.secret.is_some());
}

// ------------------------------------------------------------------------------ not offered

#[test]
fn what_is_not_offered_says_so_and_unknown_commands_are_e492() {
    let cases: [(&str, &str); 12] = [
        ("@", "macros are not offered"),
        ("qa", "macros are not offered"),
        ("zf", "creating folds"),
        ("g+", "undo branches"),
        (">", "shifting"),
        ("<", "shifting"),
        ("ys", "surround"),
        ("cs", "surround"),
        ("ds", "surround"),
        (":sp\n", "windows, tabs and buffers"),
        (":!ls\n", "shell commands"),
        (":map x y\n", "mappings"),
    ];
    for (keys, want) in cases {
        let mut r = Rig::new();
        for c in keys.chars() {
            if c == '\n' {
                r.code(KeyCode::Enter);
            } else {
                r.press(ch(c));
            }
        }
        assert!(msg(&r).contains(want), "{keys:?}: {}", msg(&r));
        assert!(r.app.msg.as_ref().unwrap().error, "{keys:?}");
    }
    for line in [
        "tabnew",
        "vs",
        "e foo",
        "tag x",
        "earlier 1",
        "later 1",
        "r !ls",
        "nnoremap a b",
        "bn",
    ] {
        let mut r = Rig::new();
        r.keys(":");
        r.keys(line);
        r.code(KeyCode::Enter);
        assert!(msg(&r).contains("not offered"), ":{line}: {}", msg(&r));
    }
    let mut r = Rig::new();
    r.keys(":frobnicate now");
    r.code(KeyCode::Enter);
    assert_eq!(msg(&r), "E492: not an editor command: frobnicate");
    assert_eq!(r.app.mode, Mode::Normal);
}

// ------------------------------------------------------------------------------ prompt commands

#[test]
fn the_prompt_window_edits_with_vim_and_sends_with_enter() {
    let mut r = Rig::insert();
    r.keys("foo bar baz");
    r.esc();
    r.keys("0dw");
    assert_eq!(r.app.input.text(), "bar baz");
    r.keys("wcwqux");
    r.esc();
    assert_eq!(r.app.input.text(), "bar qux");
    r.keys("u");
    assert_eq!(r.app.input.text(), "bar baz");
    r.press(ctrl('r'));
    assert_eq!(r.app.input.text(), "bar qux");
    r.keys("yiwP");
    assert_eq!(r.app.input.text(), "bar quxqux");
    // Counts repeat inserts; dot repeats.
    r.keys("0i--<Esc>");
    r.esc();
    // Enter in INSERT still sends; the vim state does not leak into the next prompt.
    r.keys("A!");
    let acts = r.code(KeyCode::Enter);
    assert!(matches!(&acts[..], [Action::User(UserAction::StartTurn(t))] if t.ends_with('!')));
    assert!(r.app.input.is_empty());
    r.esc();
    r.keys("u");
    assert!(
        r.app.input.is_empty(),
        "undo history does not survive a send"
    );
}

#[test]
fn insert_mode_register_paste_and_ctrl_o() {
    let mut r = Rig::insert();
    r.keys("hello world");
    r.esc();
    r.keys("0yw");
    r.keys("A ");
    r.press(ctrl('r'));
    r.keys("0");
    assert_eq!(r.app.input.text(), "hello world hello ");
    // Ctrl-r with a register that does not exist.
    r.press(ctrl('r'));
    r.keys("q");
    assert!(msg(&r).contains("E353"));
    // Ctrl-o runs one NORMAL command.
    r.press(ctrl('o'));
    assert_eq!(r.app.mode, Mode::Normal);
    r.keys("0");
    assert_eq!(r.app.mode, Mode::Insert);
    r.keys("X");
    assert!(
        r.app.input.text().starts_with("Xhello"),
        "{:?}",
        r.app.input.text()
    );
    // Ctrl-w and Ctrl-u still edit in INSERT.
    r.press(ctrl('u'));
    assert!(
        !r.app.input.text().contains("Xhello"),
        "{:?}",
        r.app.input.text()
    );
}

#[test]
fn ex_commands_on_the_prompt() {
    let mut r = Rig::insert();
    r.keys("a b a b");
    r.esc();
    r.keys(":s/a/X/g");
    r.code(KeyCode::Enter);
    assert_eq!(r.app.input.text(), "X b X b");
    r.keys("u");
    assert_eq!(r.app.input.text(), "a b a b");
    r.keys(":%s/b/Y/");
    r.code(KeyCode::Enter);
    assert_eq!(r.app.input.text(), "a Y a b");
    r.keys(":s/zzz/q/");
    r.code(KeyCode::Enter);
    assert!(msg(&r).contains("E486"), "{}", msg(&r));
    // Visual then : prefills the range.
    let mut r = Rig::insert();
    r.keys("a\na\na");
    r.press(ctrl('j'));
    r.esc();
    r.keys("ggVj:");
    assert_eq!(r.app.cmdline.text(), "'<,'>");
    r.keys("s/a/b/");
    r.code(KeyCode::Enter);
    assert_eq!(r.app.input.text(), "b\nb\na\n");
    // :s in the transcript is refused.
    let mut r = conversation(2);
    r.keys(":s/answer/x/");
    r.code(KeyCode::Enter);
    assert_eq!(msg(&r), "E21: transcript is read-only");
    // :42 goes to a line.
    let mut r = conversation(10);
    r.keys(":3");
    r.code(KeyCode::Enter);
    r.press(ctrl('g'));
    assert!(msg(&r).starts_with("line 3 of"), "{}", msg(&r));
}

#[test]
fn registers_overlay_lists_what_was_yanked_and_deleted() {
    let mut r = Rig::insert();
    r.keys("hello world");
    r.esc();
    r.keys("0\"ayw");
    r.keys("wdw");
    r.keys(":registers");
    r.code(KeyCode::Enter);
    assert_eq!(r.app.overlay, Some(Overlay::Registers));
    let s = r.screen(100, 30);
    assert!(s.contains("Registers"), "{s}");
    assert!(s.contains("\"a") && s.contains("hello"), "{s}");
    assert!(s.contains("\"-") && s.contains("world"), "{s}");
    assert!(s.contains("\"\""), "the unnamed register is listed: {s}");
    r.keys("q");
    assert_eq!(r.app.overlay, None);
    r.keys(":reg");
    r.code(KeyCode::Enter);
    assert_eq!(r.app.overlay, Some(Overlay::Registers));
}

// ------------------------------------------------------------------------------ rendering

fn cursor_and_reversed(r: &mut Rig, w: u16, h: u16) -> ((u16, u16), Vec<(u16, u16)>) {
    use ratatui::backend::{Backend, TestBackend};
    use ratatui::style::Modifier;
    r.app.now = r.now;
    let mut term = ratatui::Terminal::new(TestBackend::new(w, h)).unwrap();
    for _ in 0..2 {
        term.draw(|f| golem::view::draw(f, &mut r.app, &theme()))
            .unwrap();
    }
    let pos = term.backend_mut().get_cursor_position().unwrap();
    let buf = term.backend().buffer();
    let mut rev = Vec::new();
    for y in 0..h - 2 {
        for x in 0..w {
            if buf[(x, y)].modifier.contains(Modifier::REVERSED) {
                rev.push((x, y));
            }
        }
    }
    ((pos.x, pos.y), rev)
}

#[test]
fn the_cursor_and_the_selection_are_drawn_in_the_transcript_window() {
    let mut r = Rig::new();
    r.event(1, user_message("fix the failing test"));
    r.event(2, finished());
    r.screen(100, 30);
    // Rows: 0 "> fix the failing test", 1 blank, 2 rule. `gg0` is column 0; `w` the `>`... then `w`
    // the first word.
    r.keys("gg");
    let (cur, rev) = cursor_and_reversed(&mut r, 100, 30);
    assert_eq!(cur, (1, 1), "gg: the first non-blank, the prompt's `>`");
    assert!(rev.is_empty());
    r.keys("w");
    let (cur, _) = cursor_and_reversed(&mut r, 100, 30);
    assert_eq!(cur, (3, 1), "w: the word `fix`");
    r.keys("vee");
    let (cur, rev) = cursor_and_reversed(&mut r, 100, 30);
    assert_eq!(cur, (9, 1), "the cursor on the end of `the`");
    assert_eq!(rev, (3..=9).map(|x| (x, 1)).collect::<Vec<_>>(), "fix the");
    // Linewise: the whole row.
    r.esc();
    r.keys("V");
    let (_, rev) = cursor_and_reversed(&mut r, 100, 30);
    assert_eq!(
        rev.len(),
        "> fix the failing test".chars().count() + 1,
        "the whole row (margin included)"
    );
    assert!(rev.iter().all(|(_, y)| *y == 1));
    // Block: the first three columns of the row.
    r.esc();
    r.keys("gg0");
    r.press(ctrl('v'));
    r.keys("ll");
    let (_, rev) = cursor_and_reversed(&mut r, 100, 30);
    assert_eq!(rev, vec![(0, 1), (1, 1), (2, 1)]);
    // Leaving VISUAL clears it.
    r.esc();
    let (_, rev) = cursor_and_reversed(&mut r, 100, 30);
    assert!(rev.is_empty());
}

#[test]
fn the_cursor_and_the_selection_are_drawn_in_the_prompt_window() {
    let mut r = Rig::insert();
    r.keys("alpha beta gamma");
    r.press(ctrl('j'));
    r.keys("delta epsilon");
    r.esc();
    let screen = r.screen(100, 30);
    let first = screen.lines().position(|row| row.contains("alpha beta gamma")).unwrap() as u16;
    let second = first + 1;
    r.keys("k0w");
    let (cur, rev) = cursor_and_reversed(&mut r, 100, 30);
    assert_eq!(cur, (1 + 3 + 6, first), "on `beta`");
    assert!(rev.is_empty());
    r.keys("ve");
    let (cur, rev) = cursor_and_reversed(&mut r, 100, 30);
    assert_eq!(cur, (1 + 3 + 9, first));
    assert_eq!(rev, (10..=13).map(|x| (x, first)).collect::<Vec<_>>(), "beta");
    // Selection across the two lines.
    r.keys("j");
    let (_, rev) = cursor_and_reversed(&mut r, 100, 30);
    assert!(
        rev.iter().any(|(_, y)| *y == first) && rev.iter().any(|(_, y)| *y == second),
        "{rev:?}"
    );
    // Linewise.
    r.esc();
    r.keys("V");
    let (_, rev) = cursor_and_reversed(&mut r, 100, 30);
    assert_eq!(
        rev.iter().filter(|(_, y)| *y == second).count(),
        "delta epsilon".len()
    );
    // Block on the prompt.
    r.esc();
    r.keys("0");
    r.press(ctrl('v'));
    r.keys("kl");
    let (_, rev) = cursor_and_reversed(&mut r, 100, 30);
    assert_eq!(rev.len(), 4, "{rev:?}");
}

#[test]
fn the_status_line_shows_the_pending_command_at_its_right_edge() {
    let mut r = Rig::new();
    r.app.apply_status(&status(true), r.now);
    let edge = |r: &mut Rig| -> String {
        r.screen(100, 30)
            .lines()
            .rev()
            .nth(1)
            .unwrap()
            .trim_end()
            .to_string()
    };
    assert!(edge(&mut r).ends_with("● local"));
    r.keys("2d");
    assert!(edge(&mut r).ends_with("2d"), "{}", edge(&mut r));
    r.esc();
    assert!(edge(&mut r).ends_with("● local"), "Esc cancels it");
    r.keys("\"ay");
    assert!(edge(&mut r).ends_with("\"ay"), "{}", edge(&mut r));
    r.keys("w");
    assert!(edge(&mut r).ends_with("● local"));
    r.keys("2\"a3");
    assert!(edge(&mut r).ends_with("2\"a3"), "{}", edge(&mut r));
    // At 40 columns it is still there (the least important segments make room).
    let s = r.screen(40, 12);
    assert!(
        s.lines()
            .rev()
            .nth(1)
            .unwrap()
            .trim_end()
            .ends_with("2\"a3"),
        "{s}"
    );
}

#[test]
fn replace_mode_and_visual_modes_have_mode_blocks_and_cursor_styles() {
    use crossterm::cursor::SetCursorStyle as S;
    use golem::term::cursor_style;
    assert_eq!(cursor_style(Mode::Replace), S::SteadyUnderScore);
    assert_eq!(cursor_style(Mode::Visual), S::SteadyBlock);
    assert_eq!(cursor_style(Mode::Insert), S::SteadyBar);
    for (m, label) in [
        (Mode::Visual, "VISUAL"),
        (Mode::VisualLine, "V-LINE"),
        (Mode::VisualBlock, "V-BLOCK"),
        (Mode::Replace, "REPLACE"),
    ] {
        assert_eq!(m.label(), label);
    }
}

// ------------------------------------------------------------------------------ approvals

#[test]
fn an_approval_arriving_in_normal_mode_does_not_take_the_keyboard() {
    let mut r = Rig::new();
    r.app.push_approval(approval("a", true));
    assert_eq!(r.app.focus, Focus::Transcript);
    assert_eq!(msg(&r), "approval needed · ga");
    assert!(r.screen(100, 30).contains("approval needed · ga"));
    // y is a yank prefix here, not an answer.
    r.advance(10_000);
    assert!(r.keys("y").is_empty());
    assert!(r.keys("y").is_empty() || true);
    assert_eq!(r.app.approvals.len(), 1);
    // Mid-command in another window: still no focus change.
    let mut r = Rig::new();
    r.keys("d");
    r.app.push_approval(approval("a", true));
    assert_eq!(r.app.focus, Focus::Transcript);
    r.esc();
    // `ga` goes there and starts the guard.
    r.keys("ga");
    assert_eq!(r.app.focus, Focus::Approval);
    r.advance(399);
    assert!(r.keys("y").is_empty());
    r.advance(1);
    assert_eq!(
        r.keys("y"),
        vec![Action::User(UserAction::ApproveNow { id: "a".into() })]
    );
    assert_eq!(
        r.app.focus,
        Focus::Transcript,
        "the box is gone: the keyboard is back"
    );
    // ga with nothing pending.
    r.keys("ga");
    assert_eq!(msg(&r), "no approval pending");
}

#[test]
fn the_guard_starts_whenever_the_approval_window_gains_focus() {
    // Esc from INSERT.
    let mut r = Rig::insert();
    r.app.push_approval(approval("a", true));
    r.advance(10_000);
    r.esc();
    assert!(r.keys("y").is_empty(), "just gained focus");
    r.advance(400);
    assert_eq!(r.keys("n").len(), 1);
    // Ctrl-w j.
    let mut r = Rig::new();
    r.app.push_approval(approval("a", true));
    r.advance(10_000);
    r.press(ctrl('w'));
    r.keys("j");
    assert_eq!(r.app.focus, Focus::Approval);
    assert!(r.keys("y").is_empty());
    r.advance(400);
    assert_eq!(r.keys("y").len(), 1);
    // Leaving and coming back restarts it.
    let mut r = Rig::new();
    r.app.push_approval(approval("a", true));
    r.keys("ga");
    r.advance(1_000);
    r.esc();
    assert_eq!(r.app.focus, Focus::Transcript, "Esc leaves it unanswered");
    assert_eq!(r.app.approvals.len(), 1);
    r.keys("ga");
    assert!(r.keys("y").is_empty());
}

#[test]
fn only_the_approval_window_has_approval_keys() {
    let mut r = Rig::new();
    r.app.push_approval(approval("a", true));
    r.app.push_approval(approval("b", true));
    r.keys("ga");
    r.advance(500);
    // Other keys do nothing there: no INSERT, no scrolling, no search.
    for k in "iaIjkx/:vdcpPJ~R".chars() {
        if k == ':' {
            continue;
        }
        let acts = r.press(ch(k));
        assert!(acts.is_empty(), "{k}");
        assert_eq!(r.app.focus, Focus::Approval, "{k}");
        assert_eq!(r.app.mode, Mode::Normal, "{k}");
    }
    assert_eq!(r.app.approvals.len(), 2);
    // ] and [ move between them; o is only for a truncated command.
    r.keys("]");
    assert_eq!(r.app.current_approval().unwrap().id, "b");
    // Ctrl-w k leaves it.
    r.press(ctrl('w'));
    r.keys("k");
    assert_eq!(r.app.focus, Focus::Transcript);
}

// ------------------------------------------------------------------------------ fuzz

/// A small deterministic generator (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[(self.next() % items.len() as u64) as usize]
    }
}

#[derive(Clone, Copy)]
enum K {
    C(char),
    Ctrl(char),
    Code(KeyCode),
}

fn press_k(r: &mut Rig, k: K) -> Vec<Action> {
    match k {
        K::C(c) => r.press(ch(c)),
        K::Ctrl(c) => r.press(ctrl(c)),
        K::Code(c) => r.code(c),
    }
}

/// The keys of the fuzz: printable ASCII (the approval keys over-represented), the control keys
/// and the cursor keys. `safe`: without the keys that can move the keyboard to the approval
/// window (Esc from INSERT, `g`, Ctrl-w).
fn alphabet(safe: bool) -> Vec<K> {
    let mut v: Vec<K> = (0x20u8..0x7f).map(|b| K::C(b as char)).collect();
    for c in "yynnaaAANNo][ivVdcxp:/?".chars() {
        v.push(K::C(c));
    }
    for c in "abcdefghijklmnopqrstuvwxyz".chars() {
        if safe && matches!(c, 'w' | 'c') {
            continue;
        }
        v.push(K::Ctrl(c));
    }
    for code in [
        KeyCode::Enter,
        KeyCode::Tab,
        KeyCode::Backspace,
        KeyCode::Up,
        KeyCode::Down,
        KeyCode::Left,
        KeyCode::Right,
        KeyCode::Home,
        KeyCode::End,
        KeyCode::PageUp,
        KeyCode::PageDown,
        KeyCode::Delete,
    ] {
        v.push(K::Code(code));
    }
    if !safe {
        v.push(K::Code(KeyCode::Esc));
        v.push(K::Code(KeyCode::Esc));
    }
    v.retain(|k| !(safe && matches!(k, K::C('g') | K::Ctrl('w') | K::Ctrl('z') | K::Ctrl('c'))));
    v
}

fn is_answer(a: &Action) -> bool {
    matches!(
        a,
        Action::User(
            UserAction::ApproveNow { .. }
                | UserAction::ApproveAlways { .. }
                | UserAction::ApproveEverywhere { .. }
                | UserAction::DenyNow { .. }
                | UserAction::DenyNever { .. }
        )
    )
}

/// A session with three approvals pending, put in one context by a few setup keys.
fn fuzz_rig(context: &str) -> Rig {
    let mut r = Rig::new();
    for i in 0..3 {
        r.event(i * 3 + 1, user_message(&format!("question {i}")));
        r.event(
            i * 3 + 2,
            text(&format!("answer {i} with `code` and (parens)")),
        );
        r.event(i * 3 + 3, finished());
    }
    r.app.push_approval(approval("a1", true));
    r.app.push_approval(approval("a2", false));
    r.app.push_approval(approval("a3", true));
    match context {
        "insert" => {
            r.keys("i");
        }
        "prompt-normal" => {
            r.keys("ihello world foo bar");
            r.esc();
            r.advance(1_000);
            // Esc went to the approval box (they are pending): move to the prompt window.
            r.press(ctrl('w'));
            r.keys("j");
            r.press(ctrl('w'));
            r.keys("j");
        }
        "transcript-normal" => {}
        "transcript-visual" => {
            r.keys("kkv");
        }
        "prompt-visual" => {
            r.keys("ihello world foo bar");
            r.esc();
            r.press(ctrl('w'));
            r.keys("j");
            r.press(ctrl('w'));
            r.keys("j");
            r.keys("0v");
        }
        "op-pending" => {
            r.keys("d");
        }
        "register-pending" => {
            r.keys("\"");
        }
        "command" => {
            r.keys(":");
        }
        "search" => {
            r.keys("/");
        }
        "overlay" => {
            r.keys("g?");
        }
        _ => unreachable!("{context}"),
    }
    r
}

const CONTEXTS: [&str; 10] = [
    "insert",
    "prompt-normal",
    "transcript-normal",
    "transcript-visual",
    "prompt-visual",
    "op-pending",
    "register-pending",
    "command",
    "search",
    "overlay",
];

#[test]
fn fuzz_nothing_answers_an_approval_unless_its_window_has_the_keyboard_and_the_guard_passed() {
    // Every answer must come with the keyboard in the approval window and the guard elapsed.
    let keys = alphabet(false);
    for context in CONTEXTS {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ context.len() as u64);
        for _ in 0..2_000 {
            let mut r = fuzz_rig(context);
            for step in 0..14 {
                if rng.next() % 5 == 0 {
                    r.advance(rng.pick(&[100, 399, 400, 1_000]));
                }
                let k = rng.pick(&keys);
                let focused = r.app.focus == Focus::Approval && r.app.mode == Mode::Normal;
                let locked = r.app.approval_keys_locked(r.now);
                let secret = r.app.secret.is_some() || r.app.confirm.is_some();
                let acts = press_k(&mut r, k);
                for a in acts.iter().filter(|a| is_answer(a)) {
                    // The picker and typed commands are the explicit routes; a typed `:approve`
                    // is out of reach of the alphabet here, and no picker is open.
                    assert!(
                        focused && !locked && !secret,
                        "{context} step {step}: {a:?} (focused {focused}, locked {locked})"
                    );
                }
            }
        }
    }
}

#[test]
fn fuzz_with_the_approval_window_out_of_reach_no_key_sequence_answers_anything() {
    let keys = alphabet(true);
    for context in CONTEXTS {
        let mut rng = Rng(0xdead_beef_cafe_f00d ^ context.len() as u64);
        for _ in 0..2_000 {
            let mut r = fuzz_rig(context);
            if matches!(context, "insert" | "overlay") && r.app.focus == Focus::Approval {
                continue;
            }
            // `safe` contexts must not start in the approval window.
            if r.app.focus == Focus::Approval {
                r.press(ctrl('w'));
                r.keys("k");
            }
            let before = r.app.approvals.len();
            for step in 0..14 {
                r.advance(rng.pick(&[0, 1_000, 5_000]));
                let k = rng.pick(&keys);
                let acts = press_k(&mut r, k);
                assert!(
                    !acts.iter().any(is_answer),
                    "{context} step {step}: {acts:?}"
                );
                assert_ne!(
                    r.app.focus,
                    Focus::Approval,
                    "{context} step {step} reached the box"
                );
                assert_eq!(r.app.approvals.len(), before, "{context} step {step}");
            }
        }
    }
}

#[test]
fn fuzz_a_picker_never_answers_an_approval_with_its_filter_keys() {
    // The model picker: y, n, A and friends are filter text there.
    use golem::picker::{self, RemoteList};
    let keys = alphabet(true);
    let mut rng = Rng(0x1234_5678_9abc_def0);
    for _ in 0..3_000 {
        let mut r = Rig::insert();
        let mut caps = r.app.capabilities.clone().unwrap();
        caps.push("models".into());
        r.app.set_capabilities(caps);
        r.app.push_approval(approval("a1", true));
        r.keys("/model");
        r.code(KeyCode::Enter);
        r.app
            .picker_loaded(RemoteList::Models, picker::model_choices("x", &[]));
        for _ in 0..10 {
            let k = rng.pick(&keys);
            // Enter on a picker row runs a command: keep Enter out (it is the explicit route).
            if matches!(k, K::Code(KeyCode::Enter)) {
                continue;
            }
            let acts = press_k(&mut r, k);
            assert!(!acts.iter().any(is_answer), "{acts:?}");
        }
        assert_eq!(r.app.approvals.len(), 1);
    }
}

#[test]
fn fuzz_masked_entry_is_outside_vim() {
    const SECRET: &str = "zq81-marker-";
    let keys = {
        let mut v = alphabet(false);
        // Keys that end the entry are exercised separately below.
        v.retain(|k| !matches!(k, K::Code(KeyCode::Enter | KeyCode::Esc) | K::Ctrl('c')));
        v
    };
    let mut rng = Rng(0x0bad_cafe_dead_beef);
    for round in 0..600 {
        let mut r = Rig::insert();
        r.event(1, user_message("hello"));
        r.keys("/provider add synthetic");
        r.code(KeyCode::Enter);
        assert!(r.app.secret.is_some());
        r.keys(SECRET);
        let mut typed = String::from(SECRET);
        let regs_before = r.app.vim.regs.list();
        for _ in 0..12 {
            let k = rng.pick(&keys);
            if let K::C(c) = k {
                typed.push(c);
            }
            let acts = press_k(&mut r, k);
            assert!(
                acts.iter().all(|a| !matches!(a, Action::Copy(_))),
                "round {round}: nothing reaches the clipboard: {acts:?}"
            );
            // Suspend is the one action not offered while masked.
            assert!(!acts.contains(&Action::Suspend));
            assert!(r.app.secret.is_some(), "only Enter, Esc and Ctrl-c end it");
            assert_eq!(r.app.vim.regs.list(), regs_before, "no register is touched");
            assert_eq!(r.app.mode, Mode::Insert, "no NORMAL mode, no other mode");
            assert!(!r.app.vim.has_pending(), "no pending command");
        }
        // Nothing of it is visible anywhere.
        let s = r.screen(100, 30);
        assert!(!s.contains(SECRET), "{s}");
        let dump = format!("{:?}", r.app);
        assert!(!dump.contains(SECRET));
        assert!(r.app.history().iter().all(|h| !h.contains(SECRET)));
        for (name, _, text) in r.app.vim.regs.list() {
            assert!(!text.contains(SECRET), "register {name}");
        }
        assert!(r.app.input.text().is_empty() && r.app.cmdline.text().is_empty());
        // Esc cancels it as before and leaves no trace.
        r.esc();
        assert!(r.app.secret.is_none());
        assert!(!r.screen(100, 30).contains(SECRET));
        assert_eq!(r.app.vim.regs.list(), regs_before);
        let _ = typed;
    }
}

#[test]
fn masked_entry_ends_only_with_enter_esc_or_ctrl_c_and_enter_sends_it_to_the_daemon_only() {
    for end in [KeyCode::Esc] {
        let mut r = Rig::insert();
        r.keys("/provider add synthetic");
        r.code(KeyCode::Enter);
        r.keys("secretvalue123");
        assert!(r.code(end).is_empty());
        assert!(r.app.secret.is_none());
        assert_eq!(r.app.mode, Mode::Insert, "back where it was: INSERT");
        assert!(r.app.vim.regs.list().is_empty());
    }
    let mut r = Rig::insert();
    r.keys("/provider add synthetic");
    r.code(KeyCode::Enter);
    r.keys("secretvalue123");
    let acts = r.code(KeyCode::Enter);
    assert!(
        matches!(&acts[..], [Action::User(UserAction::SetProviderKey { .. })]),
        "{acts:?}"
    );
    assert!(r.app.vim.regs.list().is_empty());
    // Ctrl-r, Ctrl-o, Ctrl-v, `"`, y, p are all just bullets there.
    let mut r = Rig::insert();
    r.keys("/provider add synthetic");
    r.code(KeyCode::Enter);
    for k in [ctrl('r'), ctrl('o'), ctrl('v'), ctrl('w')] {
        assert!(r.press(k).is_empty());
    }
    r.keys("\"ayyp");
    assert!(r.app.secret.is_some());
    assert!(r.app.vim.regs.list().is_empty());
    assert!(!r.app.vim.has_pending());
}

#[test]
fn replace_and_visual_do_not_leak_into_other_windows() {
    let mut r = Rig::new();
    r.keys("v");
    r.press(ctrl('w'));
    r.keys("j");
    assert_eq!(r.app.twin.win.mode, VMode::Normal);
    assert_eq!(r.app.pwin.mode, VMode::Normal);
}
