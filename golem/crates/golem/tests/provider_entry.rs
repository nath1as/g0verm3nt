//! Secret entry in golem (docs/specs/PROVIDERS.md section 4): the key is never rendered, never
//! stored, and a key given as a command argument is refused without being echoed.

mod common;

use std::time::Instant;

use agd_proto::{PROVIDER_IDS, Secret};
use common::{ch, key, theme};
use crossterm::event::{KeyCode, KeyEvent};
use golem::app::{Action, App};
use golem::commands::{COMMANDS, help_lines, hint_names};
use golem::tui::UserAction;
use golem::view;

const KEY: &str = "zq81-plainkey-not-a-known-prefix-77aa";

fn with_caps(caps: &[&str]) -> App {
    let mut s = App::new(Instant::now());
    s.set_capabilities(caps.iter().map(|c| (*c).to_string()).collect());
    s
}

fn press(app: &mut App, e: KeyEvent) -> Vec<Action> {
    app.on_key(e, Instant::now())
}

fn type_text(app: &mut App, text: &str) {
    // golem starts in NORMAL mode: `i` goes to the prompt.
    if app.mode == golem::app::Mode::Normal {
        press(app, ch('i'));
    }
    for c in text.chars() {
        press(app, ch(c));
    }
}

fn enter(app: &mut App) -> Vec<Action> {
    press(app, key(KeyCode::Enter))
}

fn screen(app: &mut App, w: u16, h: u16) -> String {
    view::render_plain(app, w, h, &theme())
}

/// Everything a user could see or a dump could reveal about `app` right now.
fn everything_visible(app: &mut App) -> String {
    let mut out = String::new();
    for (w, h) in [(100u16, 30u16), (40, 10), (20, 3), (120, 50)] {
        out.push_str(&screen(app, w, h));
    }
    out.push_str(&format!("{app:?} {app:#?}"));
    out.push_str(&app.local_lines().join("\n"));
    out.push_str(app.message_text().unwrap_or(""));
    out.push_str(app.input.text());
    out.push_str(app.cmdline.text());
    out.push_str(&format!("{:?}", app.history()));
    out
}

/// The row of the screen that holds the masked prompt.
fn prompt_row(app: &mut App) -> String {
    screen(app, 100, 30)
        .lines()
        .find(|l| l.contains("API key for"))
        .expect("a masked prompt row")
        .to_string()
}

fn start_entry(app: &mut App, line: &str) {
    type_text(app, line);
    assert!(enter(app).is_empty());
    assert!(app.secret.is_some(), "{line} should start secret entry");
}

#[test]
fn secret_entry_never_renders_the_key_and_shows_bullets() {
    let mut app = with_caps(&["providers"]);
    start_entry(&mut app, "/provider add synthetic");
    // Entering the mode left nothing of the command in the line.
    assert!(app.input.text().is_empty());
    assert_eq!(app.current_mode(), golem::app::Mode::Secret);

    let row = prompt_row(&mut app);
    assert!(row.contains("API key for synthetic:"), "{row}");
    assert!(
        screen(&mut app, 100, 30).contains("SECRET"),
        "the mode block reads SECRET"
    );

    for c in KEY.chars() {
        assert!(press(&mut app, ch(c)).is_empty());
        let seen = everything_visible(&mut app);
        assert!(!seen.contains(KEY));
        // No fragment of 4+ characters of the key is on screen either.
        let on_screen = screen(&mut app, 100, 30);
        for frag in KEY.as_bytes().windows(4) {
            let frag = std::str::from_utf8(frag).unwrap();
            assert!(
                !on_screen.contains(frag) || "API key for synthetic:".contains(frag),
                "fragment {frag:?}"
            );
        }
    }
    let row = prompt_row(&mut app);
    assert_eq!(row.matches('•').count(), KEY.chars().count(), "{row}");
    // The menu and completion never see it.
    assert!(press(&mut app, key(KeyCode::Tab)).is_empty());
    assert!(press(&mut app, key(KeyCode::Up)).is_empty());
    assert!(app.input.text().is_empty());
    assert!(!app.menu_open());
    assert_eq!(app.secret.as_ref().unwrap().len(), KEY.chars().count());

    // Backspace removes a bullet.
    press(&mut app, key(KeyCode::Backspace));
    let row = prompt_row(&mut app);
    assert_eq!(row.matches('•').count(), KEY.chars().count() - 1);
}

#[test]
fn enter_submits_the_key_once_clears_the_buffer_and_leaves_nothing_behind() {
    let mut app = with_caps(&["providers"]);
    start_entry(&mut app, "/login synthetic");
    type_text(&mut app, KEY);
    let actions = enter(&mut app);
    let [Action::User(UserAction::SetProviderKey { provider, secret })] = &actions[..] else {
        panic!("expected SetProviderKey, got {actions:?}");
    };
    assert_eq!(provider, "synthetic");
    assert_eq!(secret.expose(), KEY);
    // Debug of the action is redacted.
    let debug = format!(
        "{:?}",
        UserAction::SetProviderKey {
            provider: provider.clone(),
            secret: secret.clone()
        }
    );
    assert!(
        !debug.contains(KEY) && debug.contains("<redacted>"),
        "{debug}"
    );

    assert!(app.secret.is_none(), "entry mode ends on submit");
    assert!(app.input.text().is_empty());
    assert!(!everything_visible(&mut app).contains(KEY));
    // The action cannot be serialised (it would carry the key as a plain string).
    assert!(
        serde_json::to_string(&UserAction::SetProviderKey {
            provider: "synthetic".into(),
            secret: Secret::new(KEY)
        })
        .is_err()
    );
    // Back to normal input: typing shows text again.
    type_text(&mut app, "hello");
    assert_eq!(app.input.text(), "hello");
    // And the key is in no history.
    assert!(app.history().iter().all(|h| !h.contains("synthetic")));
}

#[test]
fn esc_cancels_and_clears_the_buffer() {
    let mut app = with_caps(&["providers"]);
    start_entry(&mut app, "/provider add openai");
    type_text(&mut app, KEY);
    assert!(press(&mut app, key(KeyCode::Esc)).is_empty());
    assert!(app.secret.is_none());
    assert!(app.input.text().is_empty());
    assert_eq!(app.message_text(), Some("openai: cancelled"));
    assert!(!everything_visible(&mut app).contains(KEY));
    // A second entry starts empty (nothing survived the cancel).
    start_entry(&mut app, "/login openai");
    assert_eq!(app.secret.as_ref().unwrap().len(), 0);
}

#[test]
fn ctrl_c_in_secret_entry_cancels_it_and_keeps_nothing() {
    let mut app = with_caps(&["providers"]);
    start_entry(&mut app, "/login openai");
    type_text(&mut app, KEY);
    let acts = press(&mut app, common::ctrl('c'));
    assert!(
        acts.is_empty(),
        "ctrl-c cancels the entry, it does not quit"
    );
    assert!(app.secret.is_none());
    assert!(!everything_visible(&mut app).contains(KEY));
}

#[test]
fn a_paste_into_the_masked_prompt_is_masked_too() {
    let mut app = with_caps(&["providers"]);
    start_entry(&mut app, "/login openai");
    app.on_paste(KEY, Instant::now());
    assert_eq!(app.secret.as_ref().unwrap().len(), KEY.chars().count());
    assert!(!everything_visible(&mut app).contains(KEY));
    assert_eq!(
        prompt_row(&mut app).matches('•').count(),
        KEY.chars().count()
    );
}

#[test]
fn empty_submit_is_cancelled_not_sent() {
    let mut app = with_caps(&["providers"]);
    start_entry(&mut app, "/login gemini");
    assert!(enter(&mut app).is_empty());
    assert!(app.secret.is_none());
    assert_eq!(
        app.message_text(),
        Some("gemini: no key entered, cancelled")
    );
}

#[test]
fn a_key_as_command_argument_is_refused_without_echo_and_leaves_no_trace() {
    for line in [
        format!("/provider add synthetic {KEY}"),
        format!("/login synthetic {KEY}"),
        format!("/login synthetic   {KEY}  "),
        format!("/provider remove synthetic {KEY}"),
        format!("/logout synthetic {KEY}"),
        format!("/login {KEY}"),
        format!("/provider add {KEY}"),
        format!("/provider {KEY}"),
        format!("/provider list {KEY}"),
    ] {
        let mut app = with_caps(&["providers"]);
        type_text(&mut app, &line);
        let actions = enter(&mut app);
        assert!(actions.is_empty(), "{line}");
        assert!(
            app.secret.is_none(),
            "{line}: no entry mode for a refused line"
        );
        assert!(app.input.text().is_empty(), "{line}: the line is cleared");
        let seen = everything_visible(&mut app);
        assert!(!seen.contains(KEY), "{line}: key echoed: {seen}");
        let msg = app.message_text().expect("an explanation");
        assert!(msg.starts_with("[provider]"), "{msg}");
        assert!(
            app.history().is_empty(),
            "{line}: never recorded in the history"
        );
    }
    // The explanation for the two-word form says why.
    let mut app = with_caps(&["providers"]);
    type_text(&mut app, &format!("/provider add synthetic {KEY}"));
    enter(&mut app);
    let msg = app.message_text().unwrap();
    assert!(
        msg.contains("cannot be given as a command argument") && msg.contains("masked prompt"),
        "{msg}"
    );
}

/// Without a name these open the provider picker (the choices come from the daemon); choosing
/// a row for `add` / `login` then continues into the same masked entry as typing the name.
#[test]
fn without_a_name_add_and_login_open_the_provider_picker_not_an_entry() {
    for line in ["/provider add", "/login"] {
        let mut app = with_caps(&["providers"]);
        type_text(&mut app, line);
        let actions = enter(&mut app);
        assert_eq!(
            actions,
            vec![Action::User(UserAction::LoadChoices(
                golem::picker::RemoteList::Providers
            ))],
            "{line}"
        );
        assert!(app.picker.is_some() && app.secret.is_none(), "{line}");
        assert!(app.input.text().is_empty());
        assert!(
            app.history().is_empty(),
            "{line}: provider commands are never remembered"
        );
    }
}

#[test]
fn the_colon_command_line_refuses_a_key_argument_too() {
    let mut app = with_caps(&["providers"]);
    press(&mut app, key(KeyCode::Esc));
    press(&mut app, ch(':'));
    type_text(&mut app, &format!("login synthetic {KEY}"));
    assert!(enter(&mut app).is_empty());
    assert!(app.secret.is_none());
    assert!(app.cmdline.text().is_empty());
    assert!(!everything_visible(&mut app).contains(KEY));
    assert!(app.message_text().unwrap().starts_with("[provider]"));
    // The masked prompt can be started from COMMAND mode as well.
    press(&mut app, ch(':'));
    type_text(&mut app, "login synthetic");
    enter(&mut app);
    assert!(app.secret.is_some());
}

#[test]
fn follow_up_submission_of_a_provider_line_does_not_run_it_or_keep_it() {
    let mut app = with_caps(&["providers"]);
    type_text(&mut app, &format!("/login synthetic {KEY}"));
    assert!(press(&mut app, common::alt(KeyCode::Enter)).is_empty());
    assert!(app.input.text().is_empty());
    assert!(app.secret.is_none());
    assert!(!everything_visible(&mut app).contains(KEY));
}

#[test]
fn provider_commands_parse_to_the_right_actions() {
    let mut app = with_caps(&["providers"]);
    type_text(&mut app, "/provider");
    assert_eq!(
        enter(&mut app),
        vec![Action::User(UserAction::ProviderList)]
    );
    type_text(&mut app, "/provider list");
    assert_eq!(
        enter(&mut app),
        vec![Action::User(UserAction::ProviderList)]
    );
    for line in ["/provider remove synthetic", "/logout synthetic"] {
        type_text(&mut app, line);
        assert_eq!(
            enter(&mut app),
            vec![Action::User(UserAction::ProviderRemove {
                name: "synthetic".into()
            })]
        );
    }
    type_text(&mut app, "/login nonesuch");
    enter(&mut app);
    let msg = app.message_text().unwrap();
    assert!(
        msg.contains("unknown provider") && !msg.contains("nonesuch"),
        "{msg}"
    );
    for id in PROVIDER_IDS {
        assert!(msg.contains(id));
    }
    // None of those lines is in the prompt history.
    assert!(app.history().is_empty(), "{:?}", app.history());
}

#[test]
fn the_three_commands_are_hidden_and_rejected_without_the_capability() {
    let caps_without: Option<Vec<String>> = Some(vec!["approvals".into(), "shards".into()]);
    let caps = caps_without.as_deref();
    let help = help_lines(COMMANDS, caps).join("\n");
    for name in ["/provider", "/login", "/logout"] {
        assert!(!help.contains(name), "{name} must be hidden: {help}");
        assert!(
            !hint_names(COMMANDS, caps, name).contains(&name),
            "{name} in the hint line"
        );
    }
    let with: Option<Vec<String>> = Some(vec!["providers".into()]);
    let help = help_lines(COMMANDS, with.as_deref()).join("\n");
    for name in ["/provider", "/login", "/logout"] {
        assert!(help.contains(name), "{name} must be listed");
    }

    // Rejected locally when typed anyway; nothing starts entry mode, and the menu does not list
    // them.
    let mut app = with_caps(&["approvals"]);
    type_text(&mut app, "/log");
    assert!(app.menu_entries().is_empty());
    for _ in 0..4 {
        press(&mut app, key(KeyCode::Backspace));
    }
    for line in [
        "/provider",
        "/login synthetic",
        "/logout synthetic",
        "/provider add synthetic",
    ] {
        type_text(&mut app, line);
        assert!(enter(&mut app).is_empty(), "{line}");
        assert!(app.secret.is_none());
        let msg = app.message_text().unwrap();
        assert!(msg.contains("missing capability 'providers'"), "{msg}");
    }
}
