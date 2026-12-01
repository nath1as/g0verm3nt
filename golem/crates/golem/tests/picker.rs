//! Pickers (docs/specs/GOLEM-UX.md section 4.1): a command run without its argument lists the
//! choices. Pure-core tests on the update function, plus renderings at 100x30.

mod common;

use agd_proto::{Intention, ModelInfo, ProviderStatus};
use common::*;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use golem::app::{Action, Approval, Mode};
use golem::picker::{self, Choice, RemoteList};
use golem::tui::{MountedShardBadge, UserAction};

fn model(spec: &str, provider: &str, aliases: &[&str], available: bool) -> ModelInfo {
    ModelInfo {
        spec: spec.into(),
        provider: provider.into(),
        aliases: aliases.iter().map(|a| (*a).to_string()).collect(),
        available,
        is_default: false,
        note: None,
        context_length: None,
        input_per_mtok_usd: None,
        output_per_mtok_usd: None,
    }
}

fn models() -> Vec<ModelInfo> {
    let mut default = model(
        "synthetic:syn:small:text",
        "synthetic",
        &["flash", "syn-small"],
        true,
    );
    default.is_default = true;
    vec![
        model(
            "anthropic:claude-sonnet-4-5",
            "anthropic",
            &["sonnet"],
            false,
        ),
        model("anthropic:claude-haiku-4-5", "anthropic", &["haiku"], false),
        model("openai:gpt-4o", "openai", &[], false),
        default,
        model("synthetic:hf:zai-org/GLM-5.3", "synthetic", &["glm"], true),
        model(
            "synthetic:hf:moonshotai/Kimi-K3.1-Pro",
            "synthetic",
            &["kimi"],
            true,
        ),
        model("local:default", "local", &["local"], true),
    ]
}

fn providers() -> Vec<ProviderStatus> {
    let p = |id: &str, source: Option<&str>| ProviderStatus {
        id: id.into(),
        configured: source.is_some(),
        source: source.map(String::from),
        default_model: None,
    };
    vec![
        p("anthropic", None),
        p("openai", Some("env")),
        p("gemini", None),
        p("synthetic", Some("vault")),
    ]
}

fn rig_with_models_cap() -> Rig {
    let mut r = Rig::insert();
    let mut caps = r.app.capabilities.clone().unwrap();
    caps.push("models".into());
    r.app.set_capabilities(caps);
    r
}

fn user(a: UserAction) -> Vec<Action> {
    vec![Action::User(a)]
}

/// Run `line` from INSERT mode: type it, press Enter.
fn from_insert(r: &mut Rig, line: &str) -> Vec<Action> {
    if r.app.mode == Mode::Normal {
        r.keys("i");
    }
    r.keys(line);
    r.code(KeyCode::Enter)
}

/// Run `line` (without the slash) from COMMAND mode: Esc, `:`, type it, Enter.
fn from_command(r: &mut Rig, line: &str) -> Vec<Action> {
    r.esc();
    r.keys(":");
    assert_eq!(r.app.mode, Mode::Command);
    r.keys(line);
    r.code(KeyCode::Enter)
}

fn load_models(r: &mut Rig) {
    r.app.picker_loaded(
        RemoteList::Models,
        picker::model_choices("synthetic:syn:small:text", &models()),
    );
}

fn selected(r: &Rig) -> String {
    r.app
        .picker
        .as_ref()
        .and_then(|p| p.selected_choice())
        .map(|c| c.value.clone())
        .unwrap_or_default()
}

fn shard(name: &str) -> MountedShardBadge {
    MountedShardBadge {
        name: name.into(),
        pinned: false,
        stale: false,
        taint: agd_proto::TaintLevel::TrustedUser,
    }
}

// ------------------------------------------------------------------------------ opening

#[test]
fn every_command_without_its_argument_opens_its_picker_from_insert_and_from_command_mode() {
    type Setup = fn(&mut Rig);
    let cases: Vec<(&str, &str, Option<RemoteList>, Setup)> = vec![
        ("model", "/model", Some(RemoteList::Models), |_| {}),
        (
            "provider add",
            "/provider add",
            Some(RemoteList::Providers),
            |_| {},
        ),
        (
            "provider remove",
            "/provider remove",
            Some(RemoteList::Providers),
            |_| {},
        ),
        ("login", "/login", Some(RemoteList::Providers), |_| {}),
        ("logout", "/logout", Some(RemoteList::Providers), |_| {}),
        (
            "intention-cancel",
            "/intention-cancel",
            Some(RemoteList::Intentions),
            |_| {},
        ),
        ("unmount", "/unmount", None, |r| {
            r.app.ambient.mounted_shards = vec![shard("core"), shard("notes")];
        }),
        ("deny", "/deny", None, |r| {
            r.app.push_approval(approval("a1"));
            r.app.push_approval(approval("a2"));
        }),
        ("approve", "/approve", None, |r| {
            r.app.push_approval(approval("a1"));
            r.app.push_approval(approval("a2"));
        }),
    ];
    for (typed, title, remote, setup) in cases {
        for in_command_mode in [false, true] {
            let mut r = rig_with_models_cap();
            setup(&mut r);
            let actions = if in_command_mode {
                from_command(&mut r, typed)
            } else {
                from_insert(&mut r, &format!("/{typed}"))
            };
            let p = r
                .app
                .picker
                .as_ref()
                .unwrap_or_else(|| panic!("{typed}: no picker"));
            assert_eq!(p.command, title, "{typed}");
            match remote {
                Some(list) => {
                    assert_eq!(actions, user(UserAction::LoadChoices(list)), "{typed}");
                    assert!(p.items.is_none(), "{typed}: loading");
                }
                None => {
                    assert!(actions.is_empty(), "{typed}");
                    assert!(p.items.as_ref().is_some_and(|i| !i.is_empty()), "{typed}");
                }
            }
            assert!(r.app.input.is_empty(), "{typed}");
        }
    }
}

fn approval(id: &str) -> Approval {
    Approval {
        id: id.into(),
        operation: "run command".into(),
        subject: format!("cargo publish --{id}"),
        why: "no sandbox".into(),
        taint: agd_proto::TaintLevel::TrustedUser,
        can_always: false,
        guard: false,
    }
}

#[test]
fn a_free_text_argument_without_a_list_shows_usage_and_a_sole_approval_still_auto_picks() {
    let mut r = rig_with_models_cap();
    assert!(from_insert(&mut r, "/mount").is_empty());
    assert!(r.app.picker.is_none());
    assert_eq!(
        r.app.message_text(),
        Some("[mount] usage: /mount <shard> [--pin] [--name <alias>]")
    );
    // Nothing to list: a message, not an empty picker.
    assert!(from_insert(&mut r, "/unmount").is_empty());
    assert_eq!(r.app.message_text(), Some("[unmount] no mounted shards"));
    assert!(from_insert(&mut r, "/deny").is_empty());
    assert_eq!(r.app.message_text(), Some("[deny] no pending approvals"));
    // One pending approval: `/approve` answers it as it always did.
    r.app.push_approval(approval("only"));
    assert_eq!(
        from_insert(&mut r, "/approve"),
        user(UserAction::ApproveNow { id: "only".into() })
    );
    // Optional arguments keep their bare behaviour.
    assert!(r.app.picker.is_none());
}

// ------------------------------------------------------------------------------ states

#[test]
fn loading_then_loaded_and_a_failed_fetch_closes_the_picker_with_the_error() {
    let mut r = rig_with_models_cap();
    from_insert(&mut r, "/model");
    let screen = r.screen(100, 30);
    assert!(
        screen.contains("/model") && screen.contains("loading…"),
        "{screen}"
    );
    // Enter on a loading picker does nothing.
    assert!(r.code(KeyCode::Enter).is_empty());
    assert!(r.app.picker.is_some());
    load_models(&mut r);
    assert!(!r.screen(100, 30).contains("loading"));
    assert_eq!(
        selected(&r),
        "synthetic:syn:small:text",
        "starts on the active model"
    );

    // Failure.
    let mut r = rig_with_models_cap();
    from_insert(&mut r, "/model");
    r.app
        .picker_failed(RemoteList::Models, "[model_err] daemon said no");
    assert!(r.app.picker.is_none());
    assert_eq!(r.app.message_text(), Some("[model_err] daemon said no"));
    assert!(r.app.msg.as_ref().unwrap().error);
    assert_eq!(r.app.mode, Mode::Insert);
    // A result for a list nobody waits for changes nothing but the completion cache.
    r.app.picker_failed(RemoteList::Providers, "ignored");
    assert_eq!(r.app.message_text(), Some("[model_err] daemon said no"));
}

#[test]
fn esc_cancels_and_restores_the_mode_it_was_opened_from() {
    let mut r = rig_with_models_cap();
    from_insert(&mut r, "/model");
    load_models(&mut r);
    r.keys("gl");
    r.esc();
    assert!(r.app.picker.is_none());
    assert_eq!(r.app.mode, Mode::Insert);
    assert!(r.app.input.is_empty());
    // Typing goes to the input again.
    r.keys("hi");
    assert_eq!(r.app.input.text(), "hi");

    // From `:`: the command line closed on Enter, so the picker returns to NORMAL.
    let mut r = rig_with_models_cap();
    from_command(&mut r, "model");
    assert_eq!(r.app.mode, Mode::Normal);
    r.esc();
    assert!(r.app.picker.is_none());
    assert_eq!(r.app.mode, Mode::Normal);
    // And NORMAL keys work again (j scrolls, i inserts).
    r.keys("i");
    assert_eq!(r.app.mode, Mode::Insert);
}

// ------------------------------------------------------------------------------ filter + keys

#[test]
fn typing_filters_case_insensitively_over_value_aliases_and_description() {
    let mut r = rig_with_models_cap();
    from_insert(&mut r, "/model");
    load_models(&mut r);
    let visible = |r: &Rig| -> Vec<String> {
        let p = r.app.picker.as_ref().unwrap();
        let items = p.items.as_ref().unwrap();
        p.visible()
            .into_iter()
            .map(|i| items[i].value.clone())
            .collect()
    };
    assert_eq!(visible(&r).len(), 7);
    r.keys("SONNET");
    assert_eq!(visible(&r), vec!["anthropic:claude-sonnet-4-5"]);
    assert_eq!(selected(&r), "", "the only match has no key");
    r.press(ctrl('u'));
    assert_eq!(visible(&r).len(), 7);
    r.keys("GlM");
    assert_eq!(visible(&r), vec!["synthetic:hf:zai-org/GLM-5.3"]);
    assert_eq!(selected(&r), "synthetic:hf:zai-org/GLM-5.3");
    r.code(KeyCode::Backspace);
    r.code(KeyCode::Backspace);
    r.code(KeyCode::Backspace);
    assert_eq!(visible(&r).len(), 7);
    // The description matches too ("default" marks the configured one).
    r.keys("default");
    assert_eq!(
        visible(&r),
        vec!["synthetic:syn:small:text", "local:default"]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
    );
    // Keys that are commands elsewhere are just filter text here.
    r.press(ctrl('u'));
    r.keys("y");
    assert!(r.app.picker.is_some());
    assert_eq!(r.app.picker.as_ref().unwrap().filter, "y");
}

#[test]
fn navigation_keys_move_and_skip_rows_that_cannot_be_selected() {
    let mut r = rig_with_models_cap();
    from_insert(&mut r, "/model");
    load_models(&mut r);
    // Selectable, in order: small (active), glm, kimi, local; the first three rows have no key.
    let order = [
        "synthetic:syn:small:text",
        "synthetic:hf:zai-org/GLM-5.3",
        "synthetic:hf:moonshotai/Kimi-K3.1-Pro",
        "local:default",
    ];
    assert_eq!(selected(&r), order[0]);
    assert!(r.code(KeyCode::Down).is_empty());
    assert_eq!(selected(&r), order[1]);
    assert!(r.press(key_ctrl_n()).is_empty());
    assert_eq!(selected(&r), order[2]);
    assert!(r.code(KeyCode::Tab).is_empty());
    assert_eq!(selected(&r), order[3]);
    r.code(KeyCode::Down);
    assert_eq!(
        selected(&r),
        order[0],
        "wraps past the end, skipping the keyless rows"
    );
    r.code(KeyCode::Up);
    assert_eq!(selected(&r), order[3], "wraps to the last");
    r.press(ctrl('p'));
    assert_eq!(selected(&r), order[2]);
    r.code(KeyCode::BackTab);
    assert_eq!(selected(&r), order[1]);
    r.code(KeyCode::PageDown);
    assert_eq!(selected(&r), order[3], "a page clamps at the end");
    r.code(KeyCode::PageUp);
    assert_eq!(selected(&r), order[0], "and at the start");
}

fn key_ctrl_n() -> KeyEvent {
    KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL)
}

#[test]
fn enter_on_nothing_selectable_does_nothing() {
    let mut r = rig_with_models_cap();
    from_insert(&mut r, "/model");
    load_models(&mut r);
    r.keys("gpt");
    assert_eq!(selected(&r), "");
    assert!(r.code(KeyCode::Enter).is_empty());
    assert!(r.app.picker.is_some(), "still open");
    r.keys("zzz");
    assert!(r.code(KeyCode::Enter).is_empty());
    assert!(r.screen(100, 30).contains("(no match)"));
}

// ------------------------------------------------------------------------------ Enter

#[test]
fn enter_runs_the_command_with_the_selected_value() {
    // /model -> SetModel with the full spec, in both modes.
    for in_command_mode in [false, true] {
        let mut r = rig_with_models_cap();
        if in_command_mode {
            from_command(&mut r, "model");
        } else {
            from_insert(&mut r, "/model");
        }
        load_models(&mut r);
        r.keys("glm");
        assert_eq!(
            r.code(KeyCode::Enter),
            user(UserAction::SetModel {
                model: "synthetic:hf:zai-org/GLM-5.3".into()
            })
        );
        assert!(r.app.picker.is_none());
        // The status line still shows what the daemon reported: nothing is set locally.
        assert_eq!(r.app.ambient.model.as_deref(), Some("syn:small:text"));
    }

    // /provider add and /login continue into the masked entry for the chosen provider.
    for line in ["/provider add", "/login"] {
        let mut r = rig_with_models_cap();
        from_insert(&mut r, line);
        r.app.picker_loaded(
            RemoteList::Providers,
            picker::provider_choices(&providers()),
        );
        r.keys("synth");
        assert!(r.code(KeyCode::Enter).is_empty());
        assert!(r.app.picker.is_none());
        assert_eq!(r.app.current_mode(), Mode::Secret, "{line}");
        assert_eq!(r.app.secret.as_ref().unwrap().provider(), "synthetic");
    }

    // /provider remove and /logout remove the key.
    for line in ["/provider remove", "/logout"] {
        let mut r = rig_with_models_cap();
        from_insert(&mut r, line);
        r.app.picker_loaded(
            RemoteList::Providers,
            picker::provider_choices(&providers()),
        );
        r.keys("openai");
        assert_eq!(
            r.code(KeyCode::Enter),
            user(UserAction::ProviderRemove {
                name: "openai".into()
            }),
            "{line}"
        );
    }

    // /unmount
    let mut r = rig_with_models_cap();
    r.app.ambient.mounted_shards = vec![shard("core"), shard("notes")];
    from_insert(&mut r, "/unmount");
    r.code(KeyCode::Down);
    assert_eq!(
        r.code(KeyCode::Enter),
        user(UserAction::UnmountShard {
            target: "notes".into()
        })
    );

    // /intention-cancel
    let mut r = rig_with_models_cap();
    from_insert(&mut r, "/intention-cancel");
    let intentions = vec![
        Intention::once("i-1", "nightly report", 1_000_000, 0),
        Intention::interval("i-2", "check the build", 60_000, 90_000, 0),
    ];
    r.app.picker_loaded(
        RemoteList::Intentions,
        picker::intention_choices(&intentions, 30_000),
    );
    let screen = r.screen(100, 30);
    assert!(
        screen.contains("next in 1m") && screen.contains("check the build"),
        "{screen}"
    );
    r.code(KeyCode::Down);
    assert_eq!(
        r.code(KeyCode::Enter),
        user(UserAction::CancelIntention { id: "i-2".into() })
    );
}

// ------------------------------------------------------------------------------ approvals

#[test]
fn choosing_a_row_answers_that_approval_like_typing_its_id_after_the_guard_window() {
    let mut r = rig_with_models_cap();
    r.app.push_approval(approval("a1"));
    r.app.push_approval(approval("a2"));
    r.advance(1_000);
    from_insert(&mut r, "/approve");
    let screen = r.screen(100, 30);
    assert!(
        screen.contains("a1") && screen.contains("run command: cargo publish --a1"),
        "{screen}"
    );
    // A held-down Enter right after the picker opened cannot answer anything.
    assert!(r.code(KeyCode::Enter).is_empty());
    assert_eq!(r.app.approvals.len(), 2);
    r.advance(500);
    r.code(KeyCode::Down);
    assert_eq!(
        r.code(KeyCode::Enter),
        user(UserAction::ApproveNow { id: "a2".into() })
    );
    assert_eq!(r.app.approvals.len(), 1);
    // `y` and `n` in the picker are filter text; they never answer.
    let mut r = rig_with_models_cap();
    r.app.push_approval(approval("a1"));
    r.app.push_approval(approval("a2"));
    r.advance(1_000);
    from_command(&mut r, "deny");
    r.advance(500);
    assert!(r.keys("y").is_empty());
    assert!(r.keys("n").is_empty());
    assert_eq!(r.app.approvals.len(), 2);
    r.press(ctrl('u'));
    assert_eq!(
        r.code(KeyCode::Enter),
        user(UserAction::DenyNow {
            id: "a1".into(),
            note: "denied by user".into()
        })
    );
}

#[test]
fn an_approval_arriving_under_an_open_picker_resets_the_selection_and_locks_enter() {
    let mut r = rig_with_models_cap();
    r.app.push_approval(approval("a1"));
    r.app.push_approval(approval("a2"));
    r.advance(1_000);
    from_insert(&mut r, "/approve");
    r.advance(500);
    r.code(KeyCode::Down);
    assert_eq!(selected(&r), "a2");
    // A third approval appears while the user is about to press Enter.
    r.app.push_approval(approval("a3"));
    assert_eq!(selected(&r), "a1", "selection restarts");
    assert!(
        r.code(KeyCode::Enter).is_empty(),
        "locked for the guard window"
    );
    assert_eq!(r.app.approvals.len(), 3);
    r.advance(500);
    assert_eq!(
        r.code(KeyCode::Enter),
        user(UserAction::ApproveNow { id: "a1".into() })
    );
    // When the last one is answered elsewhere, the picker goes away.
    let mut r = rig_with_models_cap();
    r.app.push_approval(approval("a1"));
    r.app.push_approval(approval("a2"));
    from_insert(&mut r, "/approve");
    r.app.remove_approval("a1");
    r.app.remove_approval("a2");
    assert!(r.app.picker.is_none());
    assert_eq!(r.app.message_text(), Some("[picker] no pending approvals"));
}

// ------------------------------------------------------------------------------ gating

#[test]
fn model_is_gated_on_the_models_capability_and_an_old_daemon_keeps_the_local_override() {
    // An old daemon: no picker, usage for the bare command, the local override for a name.
    let mut r = Rig::new();
    assert!(from_insert(&mut r, "/model").is_empty());
    assert!(r.app.picker.is_none());
    assert_eq!(r.app.message_text(), Some("[model] usage: /model <name>"));
    assert_eq!(
        from_insert(&mut r, "/model opus"),
        user(UserAction::SwitchModel {
            model: "opus".into()
        })
    );
    assert_eq!(r.app.ambient.model.as_deref(), Some("opus"));

    // A daemon with the capability: the daemon owns the model.
    let mut r = rig_with_models_cap();
    r.app.apply_status(&status(true), r.now);
    assert_eq!(
        from_insert(&mut r, "/model opus"),
        user(UserAction::SetModel {
            model: "opus".into()
        })
    );
    assert_eq!(
        r.app.ambient.model.as_deref(),
        Some("syn:small:text"),
        "status line unchanged until ModelChanged"
    );
    r.event(
        1,
        agd_proto::TurnEventKind::ModelChanged {
            model: "anthropic:claude-opus-4-1".into(),
        },
    );
    assert!(r.screen(100, 30).contains("anthropic:claude-opus-4-1"));
}

// ------------------------------------------------------------------------------ completion

#[test]
fn the_same_choices_complete_after_the_command_and_a_space() {
    let mut r = rig_with_models_cap();
    r.app.ambient.mounted_shards = vec![shard("core"), shard("notes")];
    r.keys("/unmount ");
    let screen = r.screen(100, 30);
    assert!(
        screen.contains("core") && screen.contains("notes"),
        "{screen}"
    );
    r.keys("no");
    assert_eq!(r.app.menu_entries().len(), 1);

    // A daemon list completes from the last one fetched; an unfetched one offers nothing.
    let mut r = rig_with_models_cap();
    r.keys("/model ");
    assert!(r.app.menu_entries().is_empty());
    r.press(ctrl('u'));
    load_models(&mut r);
    r.keys("/model gl");
    let entries = r.app.menu_entries();
    assert_eq!(
        entries.len(),
        0,
        "completion matches values by prefix: `gl` is an alias"
    );
    r.press(ctrl('u'));
    r.keys("/model synthetic:hf:z");
    let entries = r.app.menu_entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].fill, "/model synthetic:hf:zai-org/GLM-5.3");
    assert_eq!(entries[0].summary, "glm");
    // Models without a key are not offered.
    r.press(ctrl('u'));
    r.keys("/model anthropic");
    assert!(r.app.menu_entries().is_empty());

    // /provider add <name>
    let mut r = rig_with_models_cap();
    r.keys("/provider add s");
    let entries = r.app.menu_entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].fill, "/provider add synthetic");
}

// ------------------------------------------------------------------------------ rendering

fn loaded_model_picker() -> Rig {
    let mut r = rig_with_models_cap();
    r.app.apply_status(&status(true), r.now);
    let mut list = models();
    list[0].note = Some("live catalogue unavailable; showing built-in models".into());
    from_insert(&mut r, "/model");
    r.app.picker_loaded(
        RemoteList::Models,
        picker::model_choices("synthetic:syn:small:text", &list),
    );
    r
}

#[test]
fn the_model_picker_shows_groups_the_active_marker_no_key_rows_and_the_filter() {
    let mut r = loaded_model_picker();
    let screen = r.screen(100, 30);
    for needle in [
        "/model",
        "anthropic",
        "synthetic",
        "local",
        "claude-sonnet-4-5",
        "no key",
        "●",
        "flash, syn-small · default",
        "type to filter",
    ] {
        assert!(screen.contains(needle), "missing {needle:?}:\n{screen}");
    }
    let lines: Vec<&str> = screen.lines().collect();
    // The active row carries the marker and the selection arrow.
    assert!(
        lines
            .iter()
            .any(|l| l.contains("▸ ●") && l.contains("synthetic:syn:small:text")),
        "{screen}"
    );
    // A row of a provider without a key is dim with its reason in place of the description.
    let row = lines
        .iter()
        .find(|l| l.contains("claude-haiku-4-5"))
        .unwrap();
    assert!(row.contains("no key") && !row.contains("haiku,"), "{row}");
    // The filter shows on the bottom edge, and the cursor sits after it.
    r.keys("gl");
    let screen = r.screen(100, 30);
    let edge = screen
        .lines()
        .find(|l| l.contains("filter: gl"))
        .expect("filter text");
    assert!(edge.contains('─'), "on the bottom edge: {edge}");
    assert!(!screen.contains("claude-haiku"));
    assert!(screen.contains("GLM-5.3") && !screen.contains("Kimi"));
    // At most half the screen.
    let mut r = loaded_model_picker();
    let full = r.screen(100, 30);
    let picker_rows = full
        .lines()
        .filter(|l| {
            l.contains('─')
                || l.contains("claude")
                || l.contains("synthetic")
                || l.contains("local")
        })
        .count();
    assert!(picker_rows <= 15 + 2, "{full}");
}

#[test]
fn a_long_list_scrolls_to_keep_the_selection_in_view() {
    let mut r = rig_with_models_cap();
    from_insert(&mut r, "/model");
    let many: Vec<ModelInfo> = (0..60)
        .map(|i| model(&format!("synthetic:model-{i:02}"), "synthetic", &[], true))
        .collect();
    r.app
        .picker_loaded(RemoteList::Models, picker::model_choices("", &many));
    assert!(r.screen(100, 30).contains("model-00"));
    r.code(KeyCode::PageDown);
    r.code(KeyCode::PageDown);
    r.code(KeyCode::PageDown);
    let screen = r.screen(100, 30);
    let sel = selected(&r);
    assert!(
        screen.contains(&sel),
        "the selected row is drawn: {sel}\n{screen}"
    );
    assert!(!screen.contains("model-00"));
    r.code(KeyCode::Up);
    assert!(r.screen(100, 30).contains(&selected(&r)));
}

#[test]
fn the_provider_picker_shows_each_providers_key_state() {
    let mut r = rig_with_models_cap();
    r.app.apply_status(&status(true), r.now);
    from_insert(&mut r, "/login");
    r.app.picker_loaded(
        RemoteList::Providers,
        picker::provider_choices(&providers()),
    );
    let screen = r.screen(100, 30);
    for needle in [
        "/login",
        "anthropic",
        "key from env",
        "key from vault",
        "no key",
        "gemini",
    ] {
        assert!(screen.contains(needle), "missing {needle:?}:\n{screen}");
    }
    assert!(!screen.contains("loading"));
}

#[test]
fn a_picker_fits_tiny_screens_without_panicking() {
    for (w, h) in [(40u16, 8u16), (20, 4), (10, 3), (100, 5)] {
        let mut r = loaded_model_picker();
        let _ = r.screen(w, h);
        r.keys("x");
        let _ = r.screen(w, h);
    }
}

#[test]
fn choices_helpers_build_the_rows_the_spec_describes() {
    let rows: Vec<Choice> = picker::model_choices("openai:gpt-4o", &models());
    let gpt = rows.iter().find(|c| c.value == "openai:gpt-4o").unwrap();
    assert!(gpt.current && gpt.disabled.as_deref() == Some("no key"));
    assert_eq!(gpt.group.as_deref(), Some("openai"));
    let glm = rows.iter().find(|c| c.value.ends_with("GLM-5.3")).unwrap();
    assert!(glm.selectable() && glm.aliases == vec!["glm".to_string()]);
}
