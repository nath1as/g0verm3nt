//! `/agatho` (AGATHO-METRICS.md section 5), `/context` and the command changes of
//! GOLEM-UX.md 4.3: pure-core tests on the update function and renderings on the test backend.

mod common;

use agd_client::ContextSnapshot;
use agd_proto::{AgathoWindow, ContextPart, ContextRebase};
use common::*;
use crossterm::event::KeyCode;
use golem::agatho::{self, AgathoState};
use golem::app::{Action, Mode, Overlay};
use golem::commands;
use golem::tui::UserAction;

fn user(a: UserAction) -> Vec<Action> {
    vec![Action::User(a)]
}

fn ask(w: AgathoWindow) -> Vec<Action> {
    user(UserAction::AgathoReport { window: w })
}

/// Run `line` from INSERT (`/agatho`) or COMMAND mode (`:agatho`).
fn run(r: &mut Rig, line: &str, command_mode: bool) -> Vec<Action> {
    if command_mode {
        if r.app.mode != Mode::Normal {
            r.esc();
        }
        r.keys(":");
        r.keys(line);
    } else {
        if r.app.mode == Mode::Normal {
            r.keys("i");
        }
        r.keys(&format!("/{line}"));
    }
    r.code(KeyCode::Enter)
}

// ------------------------------------------------------------------------------ opening

#[test]
fn agatho_opens_from_insert_and_command_mode_with_the_day_window_by_default() {
    for command_mode in [false, true] {
        let mut r = Rig::new();
        let acts = run(&mut r, "agatho", command_mode);
        assert_eq!(acts, ask(AgathoWindow::Day), "command_mode={command_mode}");
        assert_eq!(r.app.overlay, Some(Overlay::Agatho));
        let view = r.app.agatho.as_ref().unwrap();
        assert_eq!(view.window, AgathoWindow::Day);
        assert!(matches!(view.state, AgathoState::Loading));
        assert!(r.screen(100, 30).contains("loading"), "loading state");
        assert!(r.app.input.is_empty() && r.app.cmdline.is_empty());
    }
}

#[test]
fn the_window_argument_selects_the_window_and_a_bad_one_is_an_error() {
    for w in AgathoWindow::ALL {
        for command_mode in [false, true] {
            let mut r = Rig::new();
            let acts = run(&mut r, &format!("agatho {}", w.as_str()), command_mode);
            assert_eq!(acts, ask(w), "{w:?}");
            assert_eq!(r.app.agatho.as_ref().unwrap().window, w);
        }
    }
    let mut r = Rig::new();
    let acts = run(&mut r, "agatho session", false);
    assert!(acts.is_empty());
    assert!(r.app.overlay.is_none());
    let m = r.app.message_text().unwrap();
    assert!(m.contains("unknown window 'session'"), "{m}");
    assert!(
        !m.contains("sessions"),
        "there are no sessions in this product"
    );
    let acts = run(&mut r, "agatho day extra", false);
    assert!(acts.is_empty() && r.app.overlay.is_none());
}

#[test]
fn agatho_and_context_are_gated_on_their_capabilities() {
    for (line, cap) in [("agatho", "agatho.v1"), ("context", "context")] {
        for command_mode in [false, true] {
            let mut r = Rig::new();
            r.app.set_capabilities(vec!["subscribe".into()]);
            let acts = run(&mut r, line, command_mode);
            assert!(acts.is_empty(), "{line}");
            assert!(r.app.overlay.is_none());
            if !command_mode {
                let m = r.app.message_text().unwrap();
                assert!(m.contains(&format!("missing capability '{cap}'")), "{m}");
            }
        }
        // Neither is offered in the menu without the capability.
        let mut r = Rig::insert();
        r.app.set_capabilities(vec!["subscribe".into()]);
        r.keys(&format!("/{}", &line[..3]));
        assert!(r.app.menu_entries().is_empty(), "{line}");
    }
}

#[test]
fn the_windows_complete_after_agatho_and_a_space() {
    let mut r = Rig::insert();
    r.keys("/agatho ");
    let names: Vec<String> = r.app.menu_entries().into_iter().map(|e| e.label).collect();
    assert_eq!(names, ["turn", "hour", "day", "week", "all"]);
    let screen = r.screen(100, 30);
    assert!(screen.contains("the last 24 hours"), "{screen}");
}

// ------------------------------------------------------------------------------ keys

#[test]
fn w_cycles_the_window_and_asks_again_and_r_refreshes() {
    let mut r = agatho_rig(full_report(AgathoWindow::Day));
    assert!(matches!(
        r.app.agatho.as_ref().unwrap().state,
        AgathoState::Ready(_)
    ));
    let mut seen = Vec::new();
    for _ in 0..5 {
        let acts = r.keys("w");
        let [Action::User(UserAction::AgathoReport { window })] = acts[..] else {
            panic!("{acts:?}");
        };
        seen.push(window.as_str());
        assert!(
            matches!(r.app.agatho.as_ref().unwrap().state, AgathoState::Loading),
            "asking again shows the loading state"
        );
        r.app.agatho_loaded(full_report(window));
    }
    assert_eq!(seen, ["week", "all", "turn", "hour", "day"]);
    let acts = r.keys("r");
    assert_eq!(
        acts,
        ask(AgathoWindow::Day),
        "refresh asks for the same window"
    );
    assert!(matches!(
        r.app.agatho.as_ref().unwrap().state,
        AgathoState::Loading
    ));
}

#[test]
fn an_answer_for_a_window_the_user_left_is_dropped() {
    let mut r = agatho_rig(full_report(AgathoWindow::Day));
    r.keys("w"); // week, loading
    r.app.agatho_loaded(full_report(AgathoWindow::Day)); // the old answer arrives late
    assert!(matches!(
        r.app.agatho.as_ref().unwrap().state,
        AgathoState::Loading
    ));
    r.app.agatho_loaded(full_report(AgathoWindow::Week));
    assert!(matches!(
        r.app.agatho.as_ref().unwrap().state,
        AgathoState::Ready(_)
    ));
    // An answer after the overlay was closed is dropped too.
    r.keys("q");
    r.app.agatho_loaded(full_report(AgathoWindow::Week));
    assert!(r.app.agatho.is_none());
}

#[test]
fn a_failed_request_shows_the_error_in_the_overlay_and_r_retries() {
    let mut r = Rig::insert();
    run(&mut r, "agatho", false);
    r.app.agatho_failed(AgathoWindow::Day, "telemetry is off");
    let screen = r.screen(100, 30);
    assert!(screen.contains("telemetry is off"), "{screen}");
    assert!(screen.contains("r try again"), "{screen}");
    assert!(r.keys("y").is_empty(), "nothing to copy");
    assert_eq!(r.app.message_text(), Some("nothing to copy yet"));
    assert_eq!(r.keys("r"), ask(AgathoWindow::Day));
    assert!(r.screen(100, 30).contains("loading"));
}

#[test]
fn y_copies_the_report_as_json() {
    let report = full_report(AgathoWindow::Day);
    let mut r = agatho_rig(report.clone());
    let acts = r.keys("y");
    let [Action::Copy(json)] = &acts[..] else {
        panic!("{acts:?}");
    };
    let back: agd_proto::AgathoReport = serde_json::from_str(json).unwrap();
    assert_eq!(back, report);
    assert_eq!(r.app.message_text(), Some("copied the report as JSON"));
    assert!(r.app.overlay.is_some(), "the overlay stays open");
    // It reaches the terminal as one OSC 52 sequence like the other yanks.
    assert!(golem::app::osc52(json).starts_with("\x1b]52;c;"));
}

#[test]
fn q_and_esc_close_and_typed_keys_do_not_leak_into_the_prompt() {
    for close in [KeyCode::Esc, KeyCode::Char('q')] {
        let mut r = agatho_rig(full_report(AgathoWindow::Day));
        assert!(
            r.keys("hello")
                .iter()
                .all(|a| !matches!(a, Action::User(UserAction::StartTurn(_))))
        );
        assert!(r.app.input.is_empty());
        r.code(close);
        assert!(r.app.overlay.is_none() && r.app.agatho.is_none());
        assert!(r.app.next_deadline().is_none(), "idle once closed");
    }
}

#[test]
fn scrolling_keys_move_the_view_and_gg_and_g_jump() {
    let mut r = agatho_rig(full_report(AgathoWindow::Day));
    r.screen(80, 14); // short: the report does not fit
    r.app.on_resize(80, 14);
    r.keys("j");
    r.keys("j");
    assert_eq!(r.app.overlay_scroll, 2);
    r.keys("k");
    assert_eq!(r.app.overlay_scroll, 1);
    r.press(ctrl('d'));
    assert!(r.app.overlay_scroll > 1);
    let after_d = r.app.overlay_scroll;
    r.press(ctrl('u'));
    assert!(r.app.overlay_scroll < after_d);
    r.keys("G");
    r.screen(80, 14);
    let bottom = r.app.overlay_scroll;
    assert!(bottom > 0);
    r.keys("g");
    assert_eq!(
        r.app.overlay_scroll, bottom,
        "a lone g waits for the second"
    );
    r.keys("g");
    assert_eq!(r.app.overlay_scroll, 0);
    // g followed by another key does not jump; the other key still acts.
    r.keys("G");
    r.keys("gj");
    assert!(r.app.overlay_scroll > 0);
    // Scrolling is not reset by w/r unless the content changes: it is.
    r.keys("w");
    assert_eq!(r.app.overlay_scroll, 0);
}

#[test]
fn an_open_overlay_cannot_answer_an_approval() {
    let mut r = Rig::new();
    r.app.push_approval(golem::app::Approval {
        id: "a1".into(),
        operation: "run command".into(),
        subject: "cargo publish".into(),
        why: "no sandbox".into(),
        taint: agd_proto::TaintLevel::TrustedUser,
        answers: golem::app::sample_answers(),
        guard: false,
    });
    r.keys("i/agatho");
    r.code(KeyCode::Enter);
    assert_eq!(r.app.overlay, Some(Overlay::Agatho));
    r.advance(1_000);
    for c in "ynAYN]o".chars() {
        let acts = r.keys(&c.to_string());
        assert!(
            acts.iter().all(|a| !matches!(
                a,
                Action::User(
                    UserAction::ApproveNow { .. }
                        | UserAction::ApproveAlways { .. }
                        | UserAction::DenyNow { .. }
                )
            )),
            "{c}: {acts:?}"
        );
    }
    assert_eq!(r.app.approvals.len(), 1);
}

#[test]
fn an_open_overlay_arms_no_timer() {
    let mut r = agatho_rig(full_report(AgathoWindow::Day));
    assert!(r.app.next_deadline().is_none());
    r.screen(100, 30);
    assert!(r.app.next_deadline().is_none());
    assert!(!r.app.spinner_active());
}

// ------------------------------------------------------------------------------ rendering

fn assert_fits(screen: &str, w: usize) {
    for l in screen.lines() {
        assert!(l.chars().count() <= w, "line wider than {w}: {l:?}");
    }
}

fn row_with<'a>(screen: &'a str, needle: &str) -> &'a str {
    screen
        .lines()
        .find(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("no row with {needle:?}:\n{screen}"))
}

#[test]
fn full_report_renders_every_section_at_100x30_in_two_columns() {
    let mut r = agatho_rig(full_report(AgathoWindow::Day));
    let s = r.screen(100, 30);
    assert_fits(&s, 100);
    for needle in [
        "agatho · day · 120 calls · 9 turns",
        "COST",
        "CACHE",
        "SAVINGS",
        "CONTEXT",
        "QUALITY SIGNALS",
        "LATENCY",
        "VERIFIED",
        "billed",
        "$0.0412",
        "prices",
        "live catalogue 2026-12-01",
        "hit rate",
        "71%",
        "cache expired 1",
        "est. 68% less than an append-only harness ($0.0056 vs $0.0179)",
        "est. 58% less than an append-only harness",
        "assumptions: same steps and outputs",
        "312k → 41k chars",
        "1 of 23",
        "9 of 9",
        "3 of 57",
        "0 of 6",
        "4 of 5",
        "0.9s median · 2.4s p95",
        "14s median · 51s p95",
        "none yet: run agd eval",
        "w window · r refresh · y copy json",
    ] {
        assert!(s.contains(needle), "missing {needle:?}:\n{s}");
    }
    // Two columns: COST and CACHE share a row, as do CONTEXT and QUALITY SIGNALS.
    assert!(row_with(&s, "COST").contains("CACHE"));
    assert!(row_with(&s, "CONTEXT").contains("QUALITY SIGNALS"));
    assert!(row_with(&s, "LATENCY").contains("VERIFIED"));
    assert!(!s.contains("sessions") && !s.contains("session"));
    assert!(
        !s.contains("-68%") && !s.contains("−") && !s.contains("+68"),
        "no signed numbers"
    );
    assert!(
        !s.contains("fewer than 50"),
        "no small-sample warning for 120 calls:\n{s}"
    );
}

#[test]
fn full_report_renders_in_one_column_at_80x24() {
    let mut r = agatho_rig(full_report(AgathoWindow::Week));
    let s = r.screen(80, 24);
    assert_fits(&s, 80);
    for needle in ["agatho · week", "COST", "CACHE", "est. 68% less"] {
        assert!(s.contains(needle), "missing {needle:?}:\n{s}");
    }
    assert!(
        !row_with(&s, "COST").contains("CACHE"),
        "one column below 100:\n{s}"
    );
    // The rest is reachable by scrolling.
    r.keys("G");
    let end = r.screen(80, 24);
    assert!(end.contains("none yet: run agd eval"), "{end}");
    assert!(
        end.contains("LATENCY") && end.contains("QUALITY SIGNALS"),
        "{end}"
    );
    assert_fits(&end, 80);
}

#[test]
fn an_empty_report_renders_without_dividing_by_zero() {
    for (w, h) in [(100u16, 30u16), (80, 24)] {
        let mut r = agatho_rig(empty_report(AgathoWindow::Hour));
        let s = r.screen(w, h);
        assert_fits(&s, w as usize);
        for needle in [
            "agatho · hour · 0 calls · 0 turns",
            "nothing recorded in this window",
            "COST",
            "$0.0000",
            "no estimate for this window",
        ] {
            assert!(s.contains(needle), "{w}x{h} missing {needle:?}:\n{s}");
        }
        r.keys("jjj");
        assert!(r.screen(w, h).contains("0 of 0"));
        assert!(!s.contains("NaN") && !s.contains("inf"), "{s}");
    }
}

#[test]
fn a_small_sample_with_a_more_figure_is_worded_and_warned() {
    for (w, h) in [(100u16, 30u16), (80, 24)] {
        let mut r = agatho_rig(small_sample_report(AgathoWindow::Day));
        let s = r.screen(w, h);
        assert_fits(&s, w as usize);
        for needle in [
            "est. 28% more than an append-only harness",
            "$0.0230",
            "$0.0180)",
            "est. the same",
            "based on 12 calls; fewer than 50 replayed parent calls",
        ] {
            assert!(s.contains(needle), "{w}x{h} missing {needle:?}:\n{s}");
        }
        assert!(
            !s.contains("-28%") && !s.contains("+28%"),
            "words, not signs:\n{s}"
        );
        assert!(!s.contains("the same than"), "{s}");
        // Notes sit under the sections (scroll to see them in the small frame).
        r.keys("G");
        let end = r.screen(w, h);
        assert!(
            end.contains("note: price unknown for syn:small:text, cost uses the default rate")
                || end.contains("note: price unknown for syn:small:text, cost uses the"),
            "{end}"
        );
    }
}

#[test]
fn a_verified_block_shows_date_model_tasks_rates_interval_and_the_claim() {
    for (w, h) in [(100u16, 30u16), (80, 24)] {
        let mut r = agatho_rig(verified_report(AgathoWindow::Day));
        r.keys("G");
        let s = r.screen(w, h);
        assert_fits(&s, w as usize);
        for needle in [
            "VERIFIED",
            "2026-12-01 · syn:small:text",
            "12 tasks × 3 repeats",
            "83% vs 80%",
            "41% less [32% less, 50% less]",
            "supported (no worse than 3 pts)",
        ] {
            assert!(s.contains(needle), "{w}x{h} missing {needle:?}:\n{s}");
        }
        assert!(!s.contains("none yet"), "{s}");
    }
    let mut v = verified_report(AgathoWindow::Day);
    v.verified.as_mut().unwrap().claim_supported = false;
    let mut r = agatho_rig(v);
    r.keys("G");
    assert!(r.screen(100, 30).contains("not supported"));
}

// ------------------------------------------------------------------------------ /context

fn snapshot(estimated: bool, split_estimated: bool) -> ContextSnapshot {
    let part = |label: &str, tokens: u64| ContextPart {
        label: label.into(),
        tokens,
    };
    ContextSnapshot {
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
        estimated,
        split_estimated,
    }
}

#[test]
fn the_context_block_matches_the_spec_with_reported_totals() {
    let lines = agatho::context_lines(&snapshot(false, false), false);
    assert_eq!(
        lines.join("\n"),
        [
            " context · 41% of 128k tokens",
            "   ████████████░░░░░░░░░░░░░░░░░░",
            "   instructions             6.2k",
            "   tools                    4.1k",
            "   memory                  11.8k",
            "   conversation            18.3k",
            "   files and tool results  12.4k",
            " last rebuilt 14 min ago (cache expired) · cache hit 71% on the last call",
            " untrusted content: none",
        ]
        .join("\n")
    );
}

#[test]
fn estimated_totals_and_parts_are_marked_with_a_tilde() {
    let s = agatho::context_lines(&snapshot(true, true), false).join("\n");
    assert!(s.contains("context · ~41% of 128k tokens"), "{s}");
    assert!(s.contains("instructions            ~6.2k"), "{s}");
    // Reported total, estimated split: only the parts carry the tilde.
    let s = agatho::context_lines(&snapshot(false, true), false).join("\n");
    assert!(s.contains("context · 41% of") && s.contains("~6.2k"), "{s}");
    // Estimated total, reported split: only the total.
    let s = agatho::context_lines(&snapshot(true, false), false).join("\n");
    assert!(s.contains("context · ~41%") && !s.contains("~6.2k"), "{s}");
}

#[test]
fn context_reasons_are_plain_words_and_other_lines_cover_the_edges() {
    let mut c = snapshot(false, false);
    c.last_rebase = Some(ContextRebase {
        age_ms: 5_000,
        reason: "some_new_reason".into(),
    });
    c.last_cache_hit_pct = None;
    c.untrusted_sources = 2;
    let s = agatho::context_lines(&c, true).join("\n");
    assert!(
        s.contains("last rebuilt just now (some new reason) · no call yet"),
        "{s}"
    );
    assert!(s.contains("untrusted content: 2 sources"), "{s}");
    assert!(
        s.contains("###########") && !s.contains('█'),
        "ascii bar:\n{s}"
    );
    c.untrusted_sources = 1;
    c.last_rebase = None;
    let s = agatho::context_lines(&c, false).join("\n");
    assert!(s.contains("untrusted content: 1 source") && !s.contains("1 sources"));
    assert!(s.contains("not rebuilt since start"));
    c.budget_tokens = 0;
    assert!(
        agatho::context_lines(&c, false)[0].contains("0%"),
        "no division by zero"
    );
    for (kind, words) in [
        ("hard_context_margin", "context margin"),
        ("hard_file_diff_drift", "files changed"),
        ("hysteresis_waste", "memory churn"),
        ("free_clean", "untrusted content dropped"),
    ] {
        assert_eq!(agatho::reason_words(kind), words);
    }
}

#[test]
fn context_runs_from_insert_and_command_mode_and_shows_as_a_transcript_block() {
    for command_mode in [false, true] {
        let mut r = Rig::new();
        let acts = run(&mut r, "context", command_mode);
        assert_eq!(acts, user(UserAction::ContextReport));
        assert!(r.app.overlay.is_none());
        r.app
            .local_output(agatho::context_lines(&snapshot(true, true), false));
        let s = r.screen(100, 30);
        for needle in [
            "context · ~41% of 128k tokens",
            "instructions",
            "untrusted content: none",
        ] {
            assert!(s.contains(needle), "{needle}:\n{s}");
        }
    }
}

// ------------------------------------------------------------------------------ commands

#[test]
fn removed_shard_commands_are_unknown_everywhere() {
    for name in ["mount", "unmount", "shards"] {
        let mut r = Rig::insert();
        let acts = run(&mut r, &format!("{name} x"), false);
        assert!(acts.is_empty(), "{name}");
        let m = r.app.message_text().unwrap();
        assert!(m.contains(&format!("unknown command: /{name}")), "{m}");
        // Not in the menu, not completed.
        let mut r = Rig::insert();
        r.keys(&format!("/{name}"));
        assert!(r.app.menu_entries().is_empty(), "{name}");
        assert_eq!(commands::complete(&r.app, &format!("/{name}")), None);
        // In COMMAND mode it is not an editor command either.
        let mut r = Rig::new();
        assert!(run(&mut r, name, true).is_empty());
        assert!(r.app.message_text().unwrap().starts_with("E492"), "{name}");
    }
    let help = commands::help_lines(commands::COMMANDS, None).join("\n");
    let mut r = Rig::new();
    r.keys("g?");
    let overlay = r.screen(100, 60);
    let mut r = Rig::insert();
    r.keys("/");
    let menu: Vec<String> = r.app.menu_entries().into_iter().map(|e| e.label).collect();
    for name in ["/mount", "/unmount", "/shards"] {
        assert!(!help.contains(name), "{name} in help");
        assert!(!overlay.contains(name), "{name} in the help overlay");
        assert!(!menu.contains(&name.to_string()), "{name} in the menu");
    }
    assert!(!help.contains("shard"), "no shard talk in help");
}

#[test]
fn forget_untrusted_is_listed_and_clean_is_an_unlisted_alias() {
    let help = commands::help_lines(commands::COMMANDS, None).join("\n");
    assert!(help.contains("/forget-untrusted"));
    assert!(help.contains("drop untrusted outside content from the mind's context"));
    assert!(help.contains("/agatho [window]") && help.contains("/context"));
    assert!(!help.contains("/clean"));
    let mut r = Rig::insert();
    r.keys("/");
    let menu: Vec<String> = r.app.menu_entries().into_iter().map(|e| e.label).collect();
    assert!(menu.contains(&"/forget-untrusted".to_string()));
    assert!(menu.contains(&"/agatho".to_string()) && menu.contains(&"/context".to_string()));
    assert!(!menu.contains(&"/clean".to_string()));
    assert_eq!(commands::complete(&r.app, "/cl"), None);
    for command_mode in [false, true] {
        for name in ["forget-untrusted", "clean"] {
            let mut r = Rig::new();
            assert_eq!(
                run(&mut r, name, command_mode),
                user(UserAction::Clean),
                "{name}"
            );
        }
    }
    // Hints on the input line do not mention the alias either.
    assert!(!commands::hint_names(commands::COMMANDS, None, "/cl").contains(&"/clean"));
}

#[test]
fn help_and_g_question_list_the_new_commands_and_overlay_keys() {
    let mut r = Rig::new();
    r.keys("g?");
    r.keys("G");
    let s = r.screen(100, 70);
    for needle in [
        "/agatho",
        "/context",
        "/forget-untrusted",
        "copy the report as JSON",
    ] {
        assert!(s.contains(needle), "{needle}:\n{s}");
    }
}

// ------------------------------------------------------------------------------ model picker

fn priced(
    spec: &str,
    provider: &str,
    ctx: Option<u64>,
    prices: Option<(f64, f64)>,
) -> agd_proto::ModelInfo {
    agd_proto::ModelInfo {
        spec: spec.into(),
        provider: provider.into(),
        aliases: vec![],
        available: true,
        is_default: false,
        note: None,
        context_length: ctx,
        input_per_mtok_usd: prices.map(|p| p.0),
        output_per_mtok_usd: prices.map(|p| p.1),
    }
}

fn picker_screen(models: &[agd_proto::ModelInfo], w: u16) -> String {
    let mut r = Rig::insert();
    let mut caps = r.app.capabilities.clone().unwrap();
    caps.push("models".into());
    r.app.set_capabilities(caps);
    r.keys("/model");
    r.code(KeyCode::Enter);
    r.app.picker_loaded(
        golem::picker::RemoteList::Models,
        golem::picker::model_choices("synthetic:syn:small:text", models),
    );
    r.screen(w, 30)
}

fn model_set() -> Vec<agd_proto::ModelInfo> {
    vec![
        priced(
            "synthetic:syn:small:text",
            "synthetic",
            Some(196_000),
            Some((0.10, 0.50)),
        ),
        priced(
            "synthetic:hf:zai-org/GLM-5.3",
            "synthetic",
            Some(128_000),
            Some((1.0, 4.0)),
        ),
        priced("synthetic:ctx-only", "synthetic", Some(1_000_000), None),
        priced("local:default", "local", None, None),
    ]
}

#[test]
fn the_model_picker_shows_price_and_context_size_when_known() {
    let s = picker_screen(&model_set(), 100);
    assert!(s.contains("$0.10 / $0.50 per Mtok · 196k"), "{s}");
    assert!(s.contains("$1.00 / $4.00 per Mtok · 128k"), "{s}");
    assert!(
        row_with(&s, "synthetic:ctx-only")
            .trim_end()
            .ends_with("1M"),
        "{s}"
    );
    // Rows aligned: every right-hand column ends at the same column.
    let ends: Vec<usize> = s
        .lines()
        .filter(|l| l.contains("per Mtok") || l.contains("ctx-only"))
        .map(|l| l.trim_end().chars().count())
        .collect();
    assert!(
        ends.len() == 3 && ends.windows(2).all(|w| w[0] == w[1]),
        "{ends:?}\n{s}"
    );
    // A model with neither shows no column.
    assert!(!row_with(&s, "local:default").contains('$'));
}

#[test]
fn the_model_picker_without_prices_is_unchanged() {
    let models = vec![
        priced("synthetic:syn:small:text", "synthetic", None, None),
        priced("local:default", "local", None, None),
    ];
    let s = picker_screen(&models, 100);
    assert!(!s.contains("Mtok") && !s.contains('$'), "{s}");
    assert!(s.contains("synthetic:syn:small:text") && s.contains("local:default"));
}

#[test]
fn a_narrow_terminal_drops_the_column_before_it_cuts_a_name() {
    let s = picker_screen(&model_set(), 60);
    assert!(!s.contains("per Mtok") && !s.contains("196k"), "{s}");
    assert!(s.contains("synthetic:syn:small:text"), "names whole:\n{s}");
    assert!(s.contains("synthetic:hf:zai-org/GLM-5.3"), "{s}");
    assert_fits(&s, 60);
}

#[test]
fn model_facts_format_prices_and_context() {
    let f = |ctx, prices| golem::picker::model_facts(&priced("x", "p", ctx, prices));
    assert_eq!(
        f(Some(196_000), Some((0.10, 0.50))),
        "$0.10 / $0.50 per Mtok · 196k"
    );
    assert_eq!(f(None, Some((3.0, 15.0))), "$3.00 / $15.00 per Mtok");
    assert_eq!(f(Some(32_000), None), "32k");
    assert_eq!(f(None, None), "");
    assert_eq!(f(None, Some((0.005, 0.02))), "$0.005 / $0.02 per Mtok");
}

#[test]
fn quality_signals_show_malformed_calls_and_context_shows_delta_answers_only_when_non_zero() {
    let plain = agatho_rig(full_report(AgathoWindow::Day)).screen(110, 60);
    assert!(!plain.contains("malformed tool calls"), "{plain}");
    assert!(!plain.contains("repeats as deltas"), "{plain}");

    let mut report = full_report(AgathoWindow::Day);
    report.quality.malformed_tool_calls = 3;
    report.quality.repaired_tool_calls = 1;
    report.context.delta_answers = 7;
    let screen = agatho_rig(report.clone()).screen(110, 60);
    assert!(
        screen.contains("malformed tool calls 3 (1 repaired)"),
        "{screen}"
    );
    assert!(screen.contains("repeats as deltas"), "{screen}");
    assert!(screen.contains(" 7"), "{screen}");

    report.quality.repaired_tool_calls = 0;
    let screen = agatho_rig(report).screen(110, 60);
    assert!(
        screen.contains("malformed tool calls 3\n") || screen.contains("malformed tool calls 3 "),
        "{screen}"
    );
    assert!(!screen.contains("repaired"), "{screen}");
}

#[test]
fn the_apperception_block_is_shown_only_when_questions_were_asked() {
    let mut r = agatho_rig(full_report(AgathoWindow::Day));
    let s = r.screen(100, 40);
    assert!(!s.contains("APPERCEPTION"), "nothing asked, nothing shown:\n{s}");

    let mut report = full_report(AgathoWindow::Day);
    report.apperception = vec![agd_proto::DecisionKindSection {
        kind: "route".into(),
        asked: 12,
        by_rules: 10,
        by_model: 1,
        by_fallback: 1,
        deadline_misses: 1,
        latency_median_ms: Some(3),
        latency_p95_ms: Some(900),
        outcomes: 11,
        completed: 10,
        with_tool_errors: 2,
        ..agd_proto::DecisionKindSection::default()
    }];
    let mut r = agatho_rig(report);
    let s = r.screen(100, 40);
    for needle in [
        "APPERCEPTION",
        "12 asked",
        "rules 10",
        "model 1",
        "fallback 1 (1 deadline misses)",
        "3ms median",
        "outcomes 11: completed 10",
        "tool errors 2",
    ] {
        assert!(s.contains(needle), "missing {needle:?}:\n{s}");
    }
    assert_fits(&s, 100);
}
