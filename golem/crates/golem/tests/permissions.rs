//! `/permissions`, the dangerzone confirmation, the status-line blocks, `/undo` and `/secret`
//! in the interface (spec `GOLEM-PERMISSIONS.md`).

mod common;

use std::time::Instant;

use agd_permissions::{Action as RuleAction, Mode as PMode, Rule, RuleDecision};
use common::*;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use golem::app::{Action, App, Confirm, Mode, Overlay};
use golem::perms::UndoTarget;
use golem::picker::RemoteList;
use golem::tui::UserAction;

const VALUE: &str = "zq81-plainkey-not-a-known-prefix-77aa";

fn user(a: UserAction) -> Vec<Action> {
    vec![Action::User(a)]
}

fn open(rig: &mut Rig, data: golem::permissions::PermData) {
    rig.app.perm_loaded(data);
    assert_eq!(rig.app.overlay, Some(Overlay::Permissions));
}

fn sample(mode: PMode, system: bool) -> golem::permissions::PermData {
    permissions_data(
        mode,
        system,
        vec![
            ("this", "allow exec \"cargo test*\" sandbox=confined"),
            ("this", "ask write \"**/*.lock\""),
            ("system", "deny exec \"cargo publish*\""),
        ],
    )
}

fn type_line(rig: &mut Rig, line: &str) -> Vec<Action> {
    if rig.app.mode == Mode::Normal {
        rig.keys("i");
    }
    rig.keys(line);
    rig.code(KeyCode::Enter)
}

// ---------------------------------------------------------------------- the overlay: words

#[test]
fn the_overlay_names_the_mode_in_the_words_of_ownership() {
    for (mode, system, source_words) in [
        (
            PMode::Auto,
            false,
            "auto · works within this folder · from ~/Code/proj",
        ),
        (
            PMode::Readonly,
            false,
            "readonly · observes · from ~/Code/proj",
        ),
        (PMode::Dangerzone, false, "dangerzone · owns this folder"),
        (PMode::Dangerzone, true, "dangerzone · owns the system"),
        (
            PMode::Auto,
            true,
            "auto · works within this folder · system-wide",
        ),
        (PMode::Readonly, true, "readonly · observes · system-wide"),
    ] {
        let mut r = Rig::new();
        open(&mut r, sample(mode, system));
        let s = r.screen(100, 30);
        assert!(
            s.contains(&format!("mode  {source_words}")),
            "{mode:?} {system}:\n{s}"
        );
    }
}

#[test]
fn the_overlay_groups_rules_by_scope_and_lists_the_last_decisions() {
    let mut r = Rig::new();
    open(&mut r, sample(PMode::Auto, false));
    let s = r.screen(100, 30);
    let at = |needle: &str| s.find(needle).unwrap_or_else(|| panic!("{needle}:\n{s}"));
    assert!(at("this folder (~/Code/proj)") < at("allow exec \"cargo test*\""));
    assert!(at("allow exec \"cargo test*\"") < at("  system"));
    assert!(at("  system") < at("deny exec \"cargo publish*\""));
    assert!(at("deny exec \"cargo publish*\"") < at("Last decisions"));
    for needle in [
        "12:04:11",
        "rule: allow exec \"cargo test*\" (folder)",
        "mode: auto",
        "answered",
        "refusal: golem's own configuration",
        "m mode · a add · e edit · dd delete · u undo · l log",
    ] {
        assert!(s.contains(needle), "{needle}:\n{s}");
    }
    // No rules: says so.
    let mut r = Rig::new();
    open(&mut r, permissions_data(PMode::Auto, true, vec![]));
    assert!(
        r.screen(100, 30)
            .contains("none: the mode decides everything")
    );
}

#[test]
fn no_sandbox_is_said_in_the_overlay() {
    let mut r = Rig::new();
    let mut d = sample(PMode::Auto, false);
    d.status.no_sandbox = true;
    open(&mut r, d);
    assert!(
        r.screen(100, 30)
            .contains("no sandbox on this machine: every command asks")
    );
}

#[test]
fn the_overlay_fits_small_screens() {
    for (w, h) in [(80, 24), (40, 12), (24, 8)] {
        let mut r = Rig::new();
        open(&mut r, sample(PMode::Auto, false));
        let s = r.screen(w, h);
        assert_eq!(s.lines().count(), h as usize, "{w}x{h}");
    }
}

// ---------------------------------------------------------------------- the overlay: keys

#[test]
fn the_command_opens_the_overlay_through_an_action() {
    let mut r = Rig::new();
    assert_eq!(
        type_line(&mut r, "/permissions"),
        user(UserAction::PermOpen)
    );
    // And through the colon line.
    let mut r = Rig::new();
    r.keys(":permissions");
    assert_eq!(r.code(KeyCode::Enter), user(UserAction::PermOpen));
}

#[test]
fn j_and_k_select_rules_and_q_closes() {
    let mut r = Rig::new();
    open(&mut r, sample(PMode::Auto, false));
    assert_eq!(r.app.perm.as_ref().unwrap().selected, 0);
    r.keys("j");
    r.keys("j");
    assert_eq!(r.app.perm.as_ref().unwrap().selected, 2);
    r.keys("j");
    assert_eq!(
        r.app.perm.as_ref().unwrap().selected,
        2,
        "stops at the last"
    );
    r.keys("k");
    assert_eq!(r.app.perm.as_ref().unwrap().selected, 1);
    r.keys("gg");
    assert_eq!(r.app.perm.as_ref().unwrap().selected, 0);
    r.keys("G");
    assert_eq!(r.app.perm.as_ref().unwrap().selected, 2);
    r.code(KeyCode::Up);
    assert_eq!(r.app.perm.as_ref().unwrap().selected, 1);
    r.keys("q");
    assert!(r.app.overlay.is_none() && r.app.perm.is_none());
    open(&mut r, sample(PMode::Auto, false));
    r.esc();
    assert!(r.app.overlay.is_none());
}

#[test]
fn m_changes_the_mode_through_two_pickers() {
    let mut r = Rig::new();
    open(&mut r, sample(PMode::Auto, false));
    assert!(r.keys("m").is_empty());
    assert!(r.app.picker.is_some(), "the mode picker");
    let s = r.screen(100, 30);
    for needle in [
        "readonly",
        "observes",
        "auto",
        "works within this folder",
        "dangerzone",
        "owns it",
    ] {
        assert!(s.contains(needle), "{needle}:\n{s}");
    }
    // readonly, then the scope picker: this folder.
    r.keys("readonly");
    assert!(r.code(KeyCode::Enter).is_empty());
    let s = r.screen(100, 30);
    assert!(s.contains("this folder") && s.contains("the system"), "{s}");
    assert_eq!(
        r.code(KeyCode::Enter),
        user(UserAction::PermSetMode {
            mode: PMode::Readonly,
            system: false,
            typed: vec![]
        })
    );
    // The system.
    open(&mut r, sample(PMode::Auto, false));
    r.keys("m");
    r.keys("auto");
    r.code(KeyCode::Enter);
    r.keys("system");
    assert_eq!(
        r.code(KeyCode::Enter),
        user(UserAction::PermSetMode {
            mode: PMode::Auto,
            system: true,
            typed: vec![]
        })
    );
    // Esc in a picker leaves the mode as it is.
    open(&mut r, sample(PMode::Auto, false));
    r.keys("m");
    r.esc();
    assert!(r.app.picker.is_none());
}

#[test]
fn a_adds_a_rule_through_action_match_decision_and_scope() {
    let mut r = Rig::new();
    open(&mut r, sample(PMode::Auto, false));
    r.keys("a");
    assert!(r.app.picker.is_some(), "the action picker");
    let s = r.screen(100, 30);
    for a in ["exec", "write", "delete", "read", "network", "secret"] {
        assert!(s.contains(a), "{a}");
    }
    r.keys("exec");
    r.code(KeyCode::Enter);
    // The text field: the match.
    assert!(r.app.picker.is_none() && r.app.perm.as_ref().unwrap().field.is_some());
    let s = r.screen(100, 30);
    assert!(s.contains("new exec rule · match:"), "{s}");
    // An empty match is refused.
    assert!(r.code(KeyCode::Enter).is_empty());
    assert!(r.app.perm.as_ref().unwrap().field.is_some());
    r.keys("cargo publish*");
    r.code(KeyCode::Backspace);
    r.keys("*");
    assert!(r.code(KeyCode::Enter).is_empty());
    // The decision picker, then the scope picker.
    assert!(
        r.screen(100, 30)
            .contains("never, and nothing can unlock it")
    );
    r.keys("deny");
    r.code(KeyCode::Enter);
    r.keys("folder");
    let acts = r.code(KeyCode::Enter);
    assert_eq!(
        acts,
        user(UserAction::PermAddRule {
            rule: Rule::new(RuleAction::Exec, "cargo publish*", RuleDecision::Deny),
            system: false
        })
    );
    // The system scope.
    r.keys("a");
    r.keys("network");
    r.code(KeyCode::Enter);
    r.keys("curl*");
    r.code(KeyCode::Enter);
    r.keys("allow");
    r.code(KeyCode::Enter);
    r.keys("system");
    assert_eq!(
        r.code(KeyCode::Enter),
        user(UserAction::PermAddRule {
            rule: Rule::new(RuleAction::Network, "curl*", RuleDecision::Allow),
            system: true
        })
    );
    // Esc in the field cancels the flow.
    r.keys("a");
    r.keys("write");
    r.code(KeyCode::Enter);
    r.keys("abc");
    r.esc();
    assert!(r.app.perm.as_ref().unwrap().field.is_none());
    assert!(r.app.overlay == Some(Overlay::Permissions));
}

#[test]
fn e_edits_the_selected_rule_dd_deletes_u_undoes_l_shows_the_log() {
    let mut data = sample(PMode::Auto, false);
    data.rules[1].index = 7;
    data.rules[1].rule = Rule::new(RuleAction::Write, "**/*.lock", RuleDecision::Ask);
    let mut r = Rig::new();
    open(&mut r, data);
    r.keys("j");
    // e: the field holds the current match; edit it and choose the decision.
    r.keys("e");
    assert_eq!(
        r.app.perm.as_ref().unwrap().field.as_ref().unwrap().text(),
        "**/*.lock"
    );
    r.keys("x");
    r.code(KeyCode::Enter);
    r.keys("allow");
    assert_eq!(
        r.code(KeyCode::Enter),
        user(UserAction::PermEditRule {
            index: 7,
            rule: Rule::new(RuleAction::Write, "**/*.lockx", RuleDecision::Allow)
        })
    );
    // dd deletes the selected rule; a lone d does nothing and another key cancels it.
    assert!(r.keys("d").is_empty());
    assert!(r.keys("j").is_empty());
    // (the j moved the selection to the last rule, index 2)
    assert_eq!(r.keys("dd"), user(UserAction::PermDeleteRule { index: 2 }));
    // u undoes the last change; l asks for the log.
    assert_eq!(r.keys("u"), user(UserAction::PermUndoConfig));
    assert_eq!(r.keys("l"), user(UserAction::PermAuditLog));
    r.app.perm_log_loaded(vec![golem::permissions::DecisionRow {
        time: "12:00:00".into(),
        kind: "exec".into(),
        decision: "allow".into(),
        decided_by: "mode: auto".into(),
        target: "ls".into(),
    }]);
    let s = r.screen(100, 30);
    assert!(
        s.contains("audit log") && s.contains("12:00:00") && s.contains("l or q back"),
        "{s}"
    );
    // j/k scroll the log, q goes back to the rules, a second q closes.
    r.keys("j");
    r.keys("q");
    assert!(r.app.perm.as_ref().unwrap().log.is_none());
    assert!(r.app.overlay == Some(Overlay::Permissions));
    r.keys("q");
    assert!(r.app.overlay.is_none());
    // Nothing selected: e and dd say so.
    let mut r = Rig::new();
    open(&mut r, permissions_data(PMode::Auto, true, vec![]));
    assert!(r.keys("dd").is_empty());
    assert!(r.keys("e").is_empty());
    assert_eq!(r.app.message_text(), Some("no rule selected"));
}

#[test]
fn the_selected_rule_stays_in_view_in_a_long_list() {
    let rules: Vec<(&str, String)> = (0..40)
        .map(|i| ("this", format!("allow exec \"cmd{i}*\"")))
        .collect();
    let mut r = Rig::new();
    open(
        &mut r,
        permissions_data(
            PMode::Auto,
            false,
            rules.iter().map(|(a, b)| (*a, b.as_str())).collect(),
        ),
    );
    r.keys("G");
    let s = r.screen(100, 30);
    assert!(s.contains("cmd39*"), "{s}");
    r.keys("gg");
    assert!(r.screen(100, 30).contains("cmd0*"));
}

#[test]
fn the_overlay_keys_are_in_the_help() {
    let mut r = Rig::new();
    r.keys("g?");
    let s: String = (0..6)
        .map(|_| {
            r.keys("\u{6}");
            String::new()
        })
        .collect();
    let _ = s;
    let help: String = golem::keymap::help_text()
        .into_iter()
        .map(|l| format!("{l:?}"))
        .collect();
    for needle in [
        "/permissions overlay",
        "delete the selected rule",
        "the audit log",
        "Confirmation prompts",
    ] {
        assert!(help.contains(needle), "{needle}");
    }
}

// ---------------------------------------------------------------------- commands

#[test]
fn permissions_command_forms() {
    let mut r = Rig::new();
    assert_eq!(
        type_line(&mut r, "/permissions mode auto --system"),
        user(UserAction::PermSetMode {
            mode: PMode::Auto,
            system: true,
            typed: vec![]
        })
    );
    assert_eq!(
        type_line(&mut r, "/permissions mode readonly"),
        user(UserAction::PermSetMode {
            mode: PMode::Readonly,
            system: false,
            typed: vec![]
        })
    );
    for (line, rule, system) in [
        (
            "/permissions allow exec cargo test*",
            Rule::new(RuleAction::Exec, "cargo test*", RuleDecision::Allow),
            false,
        ),
        (
            "/permissions deny exec cargo publish* --system",
            Rule::new(RuleAction::Exec, "cargo publish*", RuleDecision::Deny),
            true,
        ),
        (
            "/permissions ask write **/*.lock",
            Rule::new(RuleAction::Write, "**/*.lock", RuleDecision::Ask),
            false,
        ),
        (
            "/permissions allow network",
            Rule {
                pattern: None,
                ..Rule::new(RuleAction::Network, "", RuleDecision::Allow)
            },
            false,
        ),
    ] {
        assert_eq!(
            type_line(&mut r, line),
            user(UserAction::PermAddRule { rule, system }),
            "{line}"
        );
    }
    for bad in [
        "/permissions mode",
        "/permissions mode sleepy",
        "/permissions allow",
        "/permissions allow exec",
        "/permissions allow teleport x",
        "/permissions nonsense",
    ] {
        let mut r = Rig::new();
        let acts = type_line(&mut r, bad);
        // `mode` and `allow` without an argument open a picker (the list of the choices).
        assert!(
            acts.is_empty() && (r.app.picker.is_some() || r.app.message_text().is_some()),
            "{bad}: {acts:?}"
        );
    }
    // No session wording anywhere.
    let help = golem::commands::help_lines(golem::commands::COMMANDS, None).join("\n");
    assert!(!help.to_lowercase().contains("session"), "{help}");
}

// ---------------------------------------------------------------------- dangerzone

fn confirm_rig(line: &str) -> Rig {
    let mut r = Rig::new();
    r.keys("i");
    r.keys(line);
    assert!(r.code(KeyCode::Enter).is_empty());
    assert!(
        r.app.confirm.is_some(),
        "{line} opens the confirmation prompt"
    );
    r
}

#[test]
fn dangerzone_asks_for_the_word_once_for_a_folder() {
    let mut r = confirm_rig("/permissions mode dangerzone");
    assert_eq!(r.app.current_mode(), Mode::Confirm);
    let s = r.screen(120, 30);
    assert!(
        s.contains("CONFIRM") && s.contains("Type dangerzone (1 of 1)"),
        "{s}"
    );
    assert!(s.contains("this folder"), "{s}");
    r.keys("dangerzone");
    assert!(
        r.screen(120, 30)
            .contains("dangerzone: the agent will own this folder")
    );
    assert_eq!(
        r.code(KeyCode::Enter),
        user(UserAction::PermSetMode {
            mode: PMode::Dangerzone,
            system: false,
            typed: vec!["dangerzone".into()]
        })
    );
    assert!(r.app.confirm.is_none());
}

#[test]
fn dangerzone_for_the_system_asks_twice() {
    for line in ["/permissions mode dangerzone --system"] {
        let mut r = confirm_rig(line);
        assert!(r.screen(120, 30).contains("(1 of 2)"));
        r.keys("dangerzone");
        assert!(r.code(KeyCode::Enter).is_empty(), "one word is not enough");
        assert!(r.app.confirm.is_some());
        assert!(r.screen(120, 30).contains("(2 of 2)"));
        r.keys("dangerzone");
        assert_eq!(
            r.code(KeyCode::Enter),
            user(UserAction::PermSetMode {
                mode: PMode::Dangerzone,
                system: true,
                typed: vec!["dangerzone".into(), "dangerzone".into()]
            })
        );
    }
    // Through the picker flow too: mode, then the system.
    let mut r = Rig::new();
    open(&mut r, sample(PMode::Auto, false));
    r.keys("m");
    r.keys("dangerzone");
    r.code(KeyCode::Enter);
    r.keys("system");
    assert!(r.code(KeyCode::Enter).is_empty());
    assert!(matches!(
        r.app.confirm,
        Some(Confirm::Danger { system: true, .. })
    ));
}

#[test]
fn a_wrong_word_a_paste_an_argument_or_esc_never_turn_dangerzone_on() {
    // Wrong words (including near misses and the wrong case) cancel it.
    for wrong in [
        "",
        "danger",
        "dangerzon",
        "dangerzonee",
        "Dangerzone",
        "yes",
        " dangerzone",
    ] {
        let mut r = confirm_rig("/permissions mode dangerzone");
        r.keys(wrong);
        let acts = r.code(KeyCode::Enter);
        assert!(acts.is_empty(), "{wrong:?}: {acts:?}");
        assert!(
            r.app.confirm.is_none(),
            "{wrong:?}: a wrong word ends the prompt"
        );
        assert!(
            r.app.message_text().unwrap().contains("not the word"),
            "{wrong:?}"
        );
    }
    // A paste, of any length, never confirms: the word still has to be typed.
    for pasted in ["dangerzone", "d", "dangerzone\n", "dangerzonedangerzone"] {
        let mut r = confirm_rig("/permissions mode dangerzone");
        assert!(r.app.on_paste(pasted, Instant::now()).is_empty());
        assert!(r.app.confirm.is_some());
        assert_eq!(
            r.app.message_text(),
            Some("a paste cannot confirm: type it")
        );
        assert!(r.code(KeyCode::Enter).is_empty(), "{pasted:?}");
        assert!(r.app.confirm.is_none(), "an empty buffer is a wrong word");
    }
    // A paste followed by typing the rest cannot complete it either.
    let mut r = confirm_rig("/permissions mode dangerzone");
    r.app.on_paste("danger", Instant::now());
    r.keys("zone");
    assert!(r.code(KeyCode::Enter).is_empty());
    assert!(r.app.confirm.is_none());
    // The word as an argument (or any trailing word) is refused, and opens nothing.
    for line in [
        "/permissions mode dangerzone dangerzone",
        "/permissions mode dangerzone confirm",
        "/permissions mode dangerzone --system dangerzone",
        "/permissions mode dangerzone yes",
    ] {
        let mut r = Rig::new();
        let acts = type_line(&mut r, line);
        assert!(acts.is_empty(), "{line}");
        assert!(r.app.confirm.is_none(), "{line}");
        let msg = r.app.message_text().unwrap();
        assert!(
            msg.contains("cannot be confirmed by an argument"),
            "{line}: {msg}"
        );
    }
    // Esc cancels, also half-way through the system's two words.
    let mut r = confirm_rig("/permissions mode dangerzone --system");
    r.keys("dangerzone");
    r.code(KeyCode::Enter);
    assert_eq!(r.app.current_mode(), Mode::Confirm);
    assert!(r.code(KeyCode::Esc).is_empty());
    assert!(r.app.confirm.is_none());
    assert_eq!(
        r.app.message_text(),
        Some("dangerzone cancelled: nothing changed")
    );
    // Ctrl-C cancels it too (it does not quit).
    let mut r = confirm_rig("/permissions mode dangerzone");
    assert!(r.press(ctrl('c')).is_empty());
    assert!(r.app.confirm.is_none());
    // The system flow needs two words, never one, whatever is sent.
    let mut r = confirm_rig("/permissions mode dangerzone --system");
    r.keys("dangerzone");
    r.code(KeyCode::Enter);
    r.keys("danger");
    assert!(r.code(KeyCode::Enter).is_empty());
    assert!(r.app.confirm.is_none());
}

#[test]
fn nothing_but_the_prompt_can_advance_the_confirmation() {
    // Random keys, pastes and commands while the prompt is open (and while it is not): a
    // dangerzone action comes out only when the word was typed key by key in the prompt.
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    };
    let word: Vec<char> = "dangerzone".chars().collect();
    for round in 0..3000 {
        let mut r = Rig::new();
        let opened = round % 2 == 0;
        if opened {
            r = confirm_rig("/permissions mode dangerzone");
        }
        let mut typed_right = false;
        for _ in 0..30 {
            let acts = match next() % 6 {
                0 => r.app.on_paste("dangerzone", Instant::now()),
                1 => r.press(ch(word[(next() % 10) as usize])),
                2 => r.code(KeyCode::Enter),
                3 => r.press(ch(char::from(b'a' + (next() % 26) as u8))),
                4 => r.keys("/permissions mode dangerzone dangerzone"),
                _ => r.code(KeyCode::Backspace),
            };
            let answered = acts.iter().any(|a| {
                matches!(
                    a,
                    Action::User(UserAction::PermSetMode {
                        mode: PMode::Dangerzone,
                        ..
                    })
                )
            });
            if answered {
                // Only possible when the confirmation was open the whole time and its buffer
                // held exactly the word (keys only): the action carries the typed word.
                assert!(opened, "round {round}: no prompt was open");
                typed_right = true;
                let Action::User(UserAction::PermSetMode { typed, .. }) = &acts[0] else {
                    unreachable!()
                };
                assert_eq!(typed, &vec!["dangerzone".to_string()]);
                break;
            }
        }
        let _ = typed_right;
    }
}

// ---------------------------------------------------------------------- the status line

fn status_row(r: &mut Rig) -> String {
    r.screen(100, 30).lines().rev().nth(1).unwrap().to_string()
}

#[test]
fn the_status_line_shows_dangerzone_readonly_and_no_sandbox() {
    use golem::permissions::PermStatus;
    let status = |mode, system, no_sandbox| PermStatus {
        mode,
        system,
        no_sandbox,
    };
    let mut r = Rig::new();
    // Nothing extra in auto (and nothing before the engine reported).
    let plain = status_row(&mut r);
    assert!(
        !plain.contains("DANGERZONE") && !plain.contains("READONLY"),
        "{plain}"
    );
    r.app.set_perms_status(status(PMode::Auto, true, false));
    assert_eq!(status_row(&mut r), plain, "auto adds nothing");
    r.app
        .set_perms_status(status(PMode::Dangerzone, false, false));
    let row = status_row(&mut r);
    assert!(
        row.contains(" DANGERZONE ") && !row.contains("DANGERZONE ·"),
        "{row}"
    );
    r.app
        .set_perms_status(status(PMode::Dangerzone, true, false));
    assert!(status_row(&mut r).contains("DANGERZONE · system"));
    r.app
        .set_perms_status(status(PMode::Readonly, false, false));
    let row = status_row(&mut r);
    assert!(
        row.contains(" READONLY ") && !row.contains("DANGERZONE"),
        "{row}"
    );
    // No sandbox: shown unless dangerzone.
    r.app.set_perms_status(status(PMode::Auto, true, true));
    assert!(status_row(&mut r).contains("no sandbox"));
    r.app
        .set_perms_status(status(PMode::Dangerzone, true, true));
    assert!(!status_row(&mut r).contains("no sandbox"));
    // The red block is bold and reversed, in colour.
    use ratatui::backend::TestBackend;
    let mut r = Rig::new();
    r.app
        .set_perms_status(status(PMode::Dangerzone, false, false));
    r.app.now = r.now;
    let mut term = ratatui::Terminal::new(TestBackend::new(100, 30)).unwrap();
    let theme = golem::theme::Theme::new(true, true);
    term.draw(|f| golem::view::draw(f, &mut r.app, &theme))
        .unwrap();
    let buf = term.backend().buffer();
    let row = 28u16;
    let text: String = (0..100u16)
        .map(|x| buf[(x, row)].symbol().to_string())
        .collect();
    let x = text.find("DANGERZONE").unwrap();
    let cell = &buf[(x as u16, row)];
    assert_eq!(cell.fg, ratatui::style::Color::Red, "{text}");
    assert!(cell.modifier.contains(ratatui::style::Modifier::REVERSED));
}

#[test]
fn the_block_survives_a_narrow_status_line() {
    let mut r = Rig::new();
    r.app.set_perms_status(golem::permissions::PermStatus {
        mode: PMode::Dangerzone,
        system: true,
        no_sandbox: false,
    });
    r.app.ambient.billed_usd = 1.0;
    r.app.ambient.kv_pct = 50.0;
    let s = r.screen(40, 12);
    assert!(s.contains("DANGERZONE"), "{s}");
}

// ---------------------------------------------------------------------- /undo

#[test]
fn undo_forms() {
    for (line, target) in [
        ("/undo", UndoTarget::Last),
        ("/undo 1", UndoTarget::Last),
        ("/undo 3", UndoTarget::Nth(3)),
        ("/undo #12", UndoTarget::Id(12)),
        ("/undo list #12", UndoTarget::Id(12)),
    ] {
        let mut r = Rig::new();
        let acts = type_line(&mut r, line);
        let expected = if line == "/undo 1" {
            UndoTarget::Nth(1)
        } else {
            target
        };
        assert_eq!(
            acts,
            user(UserAction::Undo {
                target: expected,
                force: false
            }),
            "{line}"
        );
    }
    for bad in ["/undo 0", "/undo -1", "/undo x", "/undo #x"] {
        let mut r = Rig::new();
        assert!(type_line(&mut r, bad).is_empty());
        assert!(r.app.message_text().unwrap().starts_with("[undo]"), "{bad}");
    }
}

#[test]
fn undo_list_and_undo_plus_space_open_a_picker_of_recent_changes() {
    for line in ["/undo list", "/undo "] {
        let mut r = Rig::new();
        let acts = type_line(&mut r, line);
        assert_eq!(
            acts,
            user(UserAction::LoadChoices(RemoteList::Undo)),
            "{line:?}"
        );
        assert!(r.app.picker.is_some());
    }
    let mut r = Rig::new();
    type_line(&mut r, "/undo list");
    r.app.picker_loaded(
        RemoteList::Undo,
        golem::picker::undo_choices(&[
            golem::permissions::UndoRow {
                id: 12,
                time: 1_800_000_000,
                path: "~/Code/proj/src/main.rs".into(),
                kind: "write".into(),
                size: 2048,
            },
            golem::permissions::UndoRow {
                id: 11,
                time: 1_799_999_000,
                path: "~/Code/proj/new.txt".into(),
                kind: "create".into(),
                size: 0,
            },
        ]),
    );
    let s = r.screen(100, 30);
    for needle in [
        "~/Code/proj/src/main.rs",
        "write",
        "2.0 kB",
        "create",
        "0 B",
        "01-15",
    ] {
        assert!(s.contains(needle), "{needle}:\n{s}");
    }
    assert_eq!(
        r.code(KeyCode::Enter),
        user(UserAction::Undo {
            target: UndoTarget::Id(12),
            force: false
        })
    );
    // An empty journal closes the picker with a plain message.
    let mut r = Rig::new();
    type_line(&mut r, "/undo list");
    r.app.picker_failed(
        RemoteList::Undo,
        "[undo] nothing to undo: no journalled file changes yet",
    );
    assert!(r.app.picker.is_none());
    assert!(r.app.message_text().unwrap().contains("nothing to undo"));
}

#[test]
fn a_file_that_changed_since_is_confirmed_before_it_is_restored() {
    let mut r = Rig::new();
    r.app
        .confirm_undo(12, "main.rs changed since golem wrote it. Restore?".into());
    assert_eq!(r.app.current_mode(), Mode::Confirm);
    let s = r.screen(100, 30);
    assert!(s.contains("main.rs changed since golem wrote it"), "{s}");
    // Anything but y cancels.
    for k in [ch('n'), key(KeyCode::Esc), key(KeyCode::Enter), ch('Y')] {
        let mut r = Rig::new();
        r.app.confirm_undo(12, "x".into());
        assert!(r.press(k).is_empty());
        assert!(r.app.confirm.is_none());
        assert!(r.app.message_text().unwrap().contains("undo cancelled"));
    }
    assert_eq!(
        r.press(ch('y')),
        user(UserAction::Undo {
            target: UndoTarget::Id(12),
            force: true
        })
    );
    // A paste does not confirm it.
    let mut r = Rig::new();
    r.app.confirm_undo(12, "x".into());
    assert!(r.app.on_paste("y", Instant::now()).is_empty());
    assert!(r.app.confirm.is_some());
}

// ---------------------------------------------------------------------- /secret

fn visible(app: &mut App) -> String {
    let mut out = String::new();
    for (w, h) in [(100u16, 30u16), (40, 10), (20, 3), (120, 50)] {
        out.push_str(&golem::view::render_plain(app, w, h, &theme()));
    }
    out.push_str(&format!("{app:?} {app:#?}"));
    out.push_str(&app.local_lines().join("\n"));
    out.push_str(app.message_text().unwrap_or(""));
    out.push_str(app.input.text());
    out.push_str(app.cmdline.text());
    out.push_str(&format!("{:?}", app.history()));
    out.push_str(&format!("{:?}", app.vim.regs.list()));
    out
}

#[test]
fn secret_add_is_masked_then_asks_for_a_description() {
    let mut r = Rig::new();
    assert!(type_line(&mut r, "/secret add GITHUB_TOKEN").is_empty());
    assert_eq!(r.app.current_mode(), Mode::Secret);
    assert!(r.screen(100, 30).contains("value of GITHUB_TOKEN:"));
    for c in VALUE.chars() {
        r.keys(&c.to_string());
        let seen = visible(&mut r.app);
        assert!(!seen.contains(VALUE));
        for frag in VALUE.as_bytes().windows(5) {
            let frag = std::str::from_utf8(frag).unwrap();
            let on_screen = r.screen(100, 30);
            assert!(!on_screen.contains(frag), "fragment {frag:?}");
        }
    }
    let row = r
        .screen(100, 30)
        .lines()
        .find(|l| l.contains("value of GITHUB_TOKEN"))
        .unwrap()
        .to_string();
    assert_eq!(row.matches('•').count(), VALUE.chars().count(), "{row}");
    // Enter moves on to the description: the value is held, not shown, not yet sent.
    assert!(r.code(KeyCode::Enter).is_empty());
    assert!(r.app.secret.is_some());
    let s = r.screen(100, 30);
    assert!(
        s.contains("description for GITHUB_TOKEN (optional):"),
        "{s}"
    );
    assert_eq!(s.matches('•').count(), 0, "no bullets for the description");
    assert!(!visible(&mut r.app).contains(VALUE));
    r.keys("GitHub token for gh");
    assert!(
        r.screen(100, 30).contains("GitHub token for gh"),
        "the description is plain text"
    );
    let acts = r.code(KeyCode::Enter);
    let [
        Action::User(UserAction::SecretStore {
            name,
            secret,
            description,
        }),
    ] = &acts[..]
    else {
        panic!("{acts:?}")
    };
    assert_eq!(
        (name.as_str(), secret.expose(), description.as_str()),
        ("GITHUB_TOKEN", VALUE, "GitHub token for gh")
    );
    // Debug is redacted, the action cannot be serialised.
    let debug = format!("{:?}", acts[0]);
    assert!(
        !debug.contains(VALUE) && debug.contains("<redacted>"),
        "{debug}"
    );
    assert!(
        serde_json::to_string(&match &acts[0] {
            Action::User(a) => a.clone(),
            _ => unreachable!(),
        })
        .is_err()
    );
    // Nothing is left behind.
    assert!(r.app.secret.is_none());
    assert!(!visible(&mut r.app).contains(VALUE));
    assert!(r.app.history().is_empty(), "{:?}", r.app.history());
}

#[test]
fn an_empty_description_is_fine_and_esc_cancels_at_either_step() {
    let mut r = Rig::new();
    type_line(&mut r, "/secret add TOKEN");
    r.app.on_paste(VALUE, Instant::now());
    assert!(!visible(&mut r.app).contains(VALUE));
    assert!(r.code(KeyCode::Enter).is_empty());
    let acts = r.code(KeyCode::Enter);
    let [Action::User(UserAction::SecretStore { description, .. })] = &acts[..] else {
        panic!("{acts:?}")
    };
    assert_eq!(description, "");
    // Esc at the value.
    let mut r = Rig::new();
    type_line(&mut r, "/secret add TOKEN");
    r.keys(VALUE);
    assert!(r.code(KeyCode::Esc).is_empty());
    assert!(r.app.secret.is_none());
    assert_eq!(r.app.message_text(), Some("TOKEN: cancelled"));
    assert!(!visible(&mut r.app).contains(VALUE));
    // Esc at the description: the value goes with it.
    let mut r = Rig::new();
    type_line(&mut r, "/secret add TOKEN");
    r.keys(VALUE);
    r.code(KeyCode::Enter);
    r.keys("desc");
    assert!(r.code(KeyCode::Esc).is_empty());
    assert!(r.app.secret.is_none());
    assert!(!visible(&mut r.app).contains(VALUE));
    // Ctrl-C cancels as well; an empty value cancels without sending.
    let mut r = Rig::new();
    type_line(&mut r, "/secret add TOKEN");
    r.keys(VALUE);
    assert!(r.press(ctrl('c')).is_empty());
    assert!(r.app.secret.is_none());
    let mut r = Rig::new();
    type_line(&mut r, "/secret add TOKEN");
    assert!(r.code(KeyCode::Enter).is_empty());
    assert!(r.app.secret.is_none());
    assert_eq!(
        r.app.message_text(),
        Some("TOKEN: no value entered, cancelled")
    );
}

#[test]
fn a_value_given_as_an_argument_is_refused_without_echo() {
    for line in [
        format!("/secret add TOKEN {VALUE}"),
        format!("/secret add TOKEN   {VALUE}  "),
        format!("/secret add {VALUE}"),
        format!("/secret add TOKEN=\"{VALUE}\""),
        format!("/secret remove TOKEN {VALUE}"),
        format!("/secret list {VALUE}"),
        format!("/secret {VALUE}"),
    ] {
        let mut r = Rig::new();
        let acts = type_line(&mut r, &line);
        assert!(acts.is_empty(), "{line}");
        assert!(r.app.secret.is_none(), "{line}");
        assert!(r.app.input.text().is_empty());
        let seen = visible(&mut r.app);
        assert!(!seen.contains(VALUE), "{line}: echoed: {seen}");
        assert!(
            r.app.message_text().unwrap().starts_with("[secret]"),
            "{line}"
        );
        assert!(r.app.history().is_empty(), "{line}: never in the history");
    }
    // The explanation says why.
    let mut r = Rig::new();
    type_line(&mut r, &format!("/secret add TOKEN {VALUE}"));
    let msg = r.app.message_text().unwrap();
    assert!(
        msg.contains("cannot be given as a command argument") && msg.contains("masked prompt"),
        "{msg}"
    );
    // The colon line refuses it too.
    let mut r = Rig::new();
    r.keys(&format!(":secret add TOKEN {VALUE}"));
    assert!(r.code(KeyCode::Enter).is_empty());
    assert!(r.app.secret.is_none());
    assert!(!visible(&mut r.app).contains(VALUE));
}

#[test]
fn secret_commands_parse_and_open_pickers() {
    let mut r = Rig::new();
    assert_eq!(type_line(&mut r, "/secret"), user(UserAction::SecretList));
    assert_eq!(
        type_line(&mut r, "/secret list"),
        user(UserAction::SecretList)
    );
    assert_eq!(
        type_line(&mut r, "/secret remove GH_TOKEN"),
        user(UserAction::SecretRemove {
            name: "GH_TOKEN".into()
        })
    );
    // Without a name, remove opens a picker of the stored names.
    let mut r = Rig::new();
    assert_eq!(
        type_line(&mut r, "/secret remove"),
        user(UserAction::LoadChoices(RemoteList::Secrets))
    );
    r.app.picker_loaded(
        RemoteList::Secrets,
        golem::picker::secret_choices(&[
            ("GH_TOKEN".into(), "GitHub".into(), None),
            ("SYN".into(), String::new(), Some("synthetic".into())),
        ]),
    );
    let s = r.screen(100, 30);
    assert!(
        s.contains("GH_TOKEN") && s.contains("GitHub") && s.contains("key for synthetic"),
        "{s}"
    );
    assert_eq!(
        r.code(KeyCode::Enter),
        user(UserAction::SecretRemove {
            name: "GH_TOKEN".into()
        })
    );
    // `add` without a name explains, it cannot pick one.
    let mut r = Rig::new();
    assert!(type_line(&mut r, "/secret add").is_empty());
    assert!(
        r.app
            .message_text()
            .unwrap()
            .contains("usage: /secret add <NAME>")
    );
    // Bad names are explained without echoing them.
    let mut r = Rig::new();
    assert!(type_line(&mut r, "/secret add 9bad-name").is_empty());
    let msg = r.app.message_text().unwrap();
    assert!(
        msg.contains("letters, digits and _") && !msg.contains("9bad-name"),
        "{msg}"
    );
}

#[test]
fn the_secret_prompt_shows_the_right_hints() {
    let mut r = Rig::new();
    type_line(&mut r, "/secret add TOKEN");
    let s = r.screen(100, 30);
    assert!(s.contains("enter next: a description"), "{s}");
    r.keys("abcdef");
    r.code(KeyCode::Enter);
    let s = r.screen(100, 30);
    assert!(s.contains("enter store (empty: no description)"), "{s}");
}

#[test]
fn modifier_keys_are_not_typed_into_the_secret_or_confirmation() {
    let mut r = Rig::new();
    type_line(&mut r, "/secret add TOKEN");
    r.press(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
    r.press(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT));
    assert_eq!(r.app.secret.as_ref().unwrap().len(), 0);
}

// ---------------------------------------------------------------------- opened folders

fn with_folders(mut d: golem::permissions::PermData) -> golem::permissions::PermData {
    d.folders = vec![
        golem::permissions::FolderRow {
            path: "/home/me/Code/other".into(),
            shown: "~/Code/other".into(),
            mode: PMode::Auto,
            persisted: true,
        },
        golem::permissions::FolderRow {
            path: "/home/me/Code/scratch".into(),
            shown: "~/Code/scratch".into(),
            mode: PMode::Readonly,
            persisted: false,
        },
    ];
    d
}

#[test]
fn the_overlay_lists_opened_folders_with_their_modes_and_whether_they_are_kept() {
    let mut r = Rig::new();
    open(&mut r, with_folders(sample(PMode::Auto, false)));
    let s = r.screen(100, 34);
    assert!(s.contains("Opened folders"), "{s}");
    assert!(
        s.contains("~/Code/other") && s.contains("auto · kept"),
        "{s}"
    );
    assert!(
        s.contains("~/Code/scratch") && s.contains("readonly · for now"),
        "{s}"
    );
    // Without any, the section is not there.
    let mut r = Rig::new();
    open(&mut r, sample(PMode::Auto, false));
    assert!(!r.screen(100, 30).contains("Opened folders"));
}

#[test]
fn x_closes_the_selected_folder_and_m_changes_its_mode() {
    let mut r = Rig::new();
    open(&mut r, with_folders(sample(PMode::Auto, false)));
    // The folders come first in the selection; the rules after them.
    assert_eq!(r.app.perm.as_ref().unwrap().selected, 0);
    r.keys("j");
    assert_eq!(
        r.keys("x"),
        user(UserAction::FolderClose {
            path: "/home/me/Code/scratch".into()
        })
    );
    // `m` on a folder row opens the folder's mode picker, not the system/folder one.
    let acts = r.keys("m");
    assert!(acts.is_empty(), "{acts:?}");
    assert!(r.app.picker.is_some());
    assert_eq!(
        type_line_in_picker(&mut r, "readonly"),
        user(UserAction::PermFolderMode {
            path: "/home/me/Code/scratch".into(),
            mode: PMode::Readonly
        })
    );
    // On a rule row, x says what it closes, dd still deletes the rule.
    r.keys("jj");
    assert!(r.keys("x").is_empty());
    assert_eq!(r.keys("dd"), user(UserAction::PermDeleteRule { index: 1 }));
    // G goes to the last row of the combined list.
    r.keys("gg");
    r.keys("G");
    assert_eq!(r.app.perm.as_ref().unwrap().selected, 4);
}

fn type_line_in_picker(r: &mut Rig, choice: &str) -> Vec<Action> {
    r.keys(choice);
    r.code(KeyCode::Enter)
}

#[test]
fn the_folder_command_forms() {
    let mut r = Rig::new();
    assert_eq!(
        type_line(&mut r, "/folder open ~/Code/other"),
        user(UserAction::FolderOpen {
            path: "~/Code/other".into(),
            always: false
        })
    );
    assert_eq!(
        type_line(&mut r, "/folder open --always ~/Code/other"),
        user(UserAction::FolderOpen {
            path: "~/Code/other".into(),
            always: true
        })
    );
    assert_eq!(
        type_line(&mut r, "/folder close ~/Code/other"),
        user(UserAction::FolderClose {
            path: "~/Code/other".into()
        })
    );
    assert_eq!(type_line(&mut r, "/folder"), user(UserAction::PermOpen));
    for bad in ["/folder open", "/folder open --always", "/folder nonsense"] {
        let mut r = Rig::new();
        let acts = type_line(&mut r, bad);
        assert!(
            acts.iter().all(|a| !matches!(a, Action::User(_))),
            "{bad}: {acts:?}"
        );
    }
}
