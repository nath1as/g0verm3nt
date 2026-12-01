//! Secret entry in golem (docs/specs/PROVIDERS.md section 4): the key is never rendered, never
//! stored, and a key given as a command argument is refused without being echoed.

use agd_proto::{PROVIDER_IDS, Secret};
use golem::commands::{COMMANDS, help_lines, hint_names};
use golem::tui::{DiffRenderer, InputAction, KeyEvent, TuiState, UserAction};

const KEY: &str = "zq81-plainkey-not-a-known-prefix-77aa";

fn with_caps(caps: &[&str]) -> TuiState {
    let mut s = TuiState::new();
    s.set_capabilities(caps.iter().map(|c| (*c).to_string()).collect());
    s
}

fn type_text(state: &mut TuiState, text: &str) {
    for ch in text.chars() {
        state.handle_key(KeyEvent::Char(ch));
    }
}

/// Everything a user could see or a dump could reveal about `state` right now.
fn everything_visible(state: &TuiState) -> String {
    let mut out = String::new();
    let mut renderer = DiffRenderer::new();
    for (w, h) in [(100u16, 30u16), (40, 10), (20, 3), (120, 50)] {
        out.push_str(&renderer.render_lines(state, w, h).join("\n"));
        out.push_str(&renderer.render(state, w, h));
    }
    out.push_str(&format!("{state:?} {state:#?}"));
    out.push_str(&serde_json::to_string(state).unwrap());
    out.push_str(&state.stream_lines.join("\n"));
    out.push_str(&state.input_buffer);
    out
}

fn start_entry(state: &mut TuiState, line: &str) {
    type_text(state, line);
    assert_eq!(state.handle_key(KeyEvent::Enter), InputAction::Redraw);
    assert!(
        state.secret_entry.is_some(),
        "{line} should start secret entry"
    );
}

#[test]
fn secret_entry_never_renders_the_key_and_shows_bullets() {
    let mut state = with_caps(&["providers"]);
    start_entry(&mut state, "/provider add synthetic");
    // Entering the mode left nothing of the command in the line.
    assert!(state.input_buffer.is_empty());

    let prompt = DiffRenderer::new().render_lines(&state, 100, 30);
    assert!(
        prompt.last().unwrap().contains("API key for synthetic:"),
        "{prompt:?}"
    );

    for ch in KEY.chars() {
        assert_eq!(state.handle_key(KeyEvent::Char(ch)), InputAction::Redraw);
        let seen = everything_visible(&state);
        assert!(!seen.contains(KEY));
        // No fragment of 4+ characters of the key is on screen either.
        for frag in KEY.as_bytes().windows(4) {
            let frag = std::str::from_utf8(frag).unwrap();
            let on_screen = DiffRenderer::new().render_lines(&state, 100, 30).join("\n");
            assert!(
                !on_screen.contains(frag) || "API key for synthetic:".contains(frag),
                "fragment {frag:?}"
            );
        }
    }
    let line = DiffRenderer::new()
        .render_lines(&state, 100, 30)
        .pop()
        .unwrap();
    assert_eq!(line.matches('•').count(), KEY.chars().count(), "{line}");
    // The hint line and completion never see it.
    assert_eq!(state.handle_key(KeyEvent::Tab), InputAction::Noop);
    assert_eq!(state.handle_key(KeyEvent::Up), InputAction::Noop);
    assert!(state.input_buffer.is_empty());

    // Backspace removes a bullet.
    state.handle_key(KeyEvent::Backspace);
    let line = DiffRenderer::new()
        .render_lines(&state, 100, 30)
        .pop()
        .unwrap();
    assert_eq!(line.matches('•').count(), KEY.chars().count() - 1);
}

#[test]
fn enter_submits_the_key_once_clears_the_buffer_and_leaves_nothing_behind() {
    let mut state = with_caps(&["providers"]);
    start_entry(&mut state, "/login synthetic");
    type_text(&mut state, KEY);
    let action = state.handle_key(KeyEvent::Enter);
    let InputAction::Dispatch(UserAction::SetProviderKey { provider, secret }) = action else {
        panic!("expected SetProviderKey, got {action:?}");
    };
    assert_eq!(provider, "synthetic");
    assert_eq!(secret.expose(), KEY);
    // Debug of the action is redacted.
    let debug = format!("{:?}", UserAction::SetProviderKey { provider, secret });
    assert!(
        !debug.contains(KEY) && debug.contains("<redacted>"),
        "{debug}"
    );

    assert!(state.secret_entry.is_none(), "entry mode ends on submit");
    assert!(state.input_buffer.is_empty());
    assert!(!everything_visible(&state).contains(KEY));
    // The action cannot be serialised (it would carry the key as a plain string).
    assert!(
        serde_json::to_string(&UserAction::SetProviderKey {
            provider: "synthetic".into(),
            secret: Secret::new(KEY)
        })
        .is_err()
    );
    // Back to normal input: typing shows text again.
    type_text(&mut state, "hello");
    assert_eq!(state.input_buffer, "hello");
}

#[test]
fn esc_cancels_and_clears_the_buffer() {
    let mut state = with_caps(&["providers"]);
    start_entry(&mut state, "/provider add openai");
    type_text(&mut state, KEY);
    assert_eq!(state.handle_key(KeyEvent::Esc), InputAction::Redraw);
    assert!(state.secret_entry.is_none());
    assert!(state.input_buffer.is_empty());
    assert_eq!(
        state.stream_lines.last().map(String::as_str),
        Some("openai: cancelled")
    );
    assert!(!everything_visible(&state).contains(KEY));
    // A second entry starts empty (nothing survived the cancel).
    start_entry(&mut state, "/login openai");
    assert_eq!(state.secret_entry.as_ref().unwrap().len(), 0);
}

#[test]
fn empty_submit_is_cancelled_not_sent() {
    let mut state = with_caps(&["providers"]);
    start_entry(&mut state, "/login gemini");
    assert_eq!(state.handle_key(KeyEvent::Enter), InputAction::Redraw);
    assert!(state.secret_entry.is_none());
    assert_eq!(
        state.stream_lines.last().map(String::as_str),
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
        format!("/provider add"),
        format!("/login"),
    ] {
        let mut state = with_caps(&["providers"]);
        type_text(&mut state, &line);
        let action = state.handle_key(KeyEvent::Enter);
        assert_eq!(action, InputAction::Redraw, "{line}");
        assert!(
            state.secret_entry.is_none(),
            "{line}: no entry mode for a refused line"
        );
        assert!(state.input_buffer.is_empty(), "{line}: the line is cleared");
        let seen = everything_visible(&state);
        assert!(!seen.contains(KEY), "{line}: key echoed: {seen}");
        let msg = state.stream_lines.last().expect("an explanation");
        assert!(msg.starts_with("[provider]"), "{msg}");
    }
    // The explanation for the two-word form says why.
    let mut state = with_caps(&["providers"]);
    type_text(&mut state, &format!("/provider add synthetic {KEY}"));
    state.handle_key(KeyEvent::Enter);
    let msg = state.stream_lines.last().unwrap();
    assert!(
        msg.contains("cannot be given as a command argument") && msg.contains("masked prompt"),
        "{msg}"
    );
}

#[test]
fn follow_up_submission_of_a_provider_line_does_not_run_it_or_keep_it() {
    let mut state = with_caps(&["providers"]);
    type_text(&mut state, &format!("/login synthetic {KEY}"));
    assert_eq!(state.handle_key(KeyEvent::AltEnter), InputAction::Redraw);
    assert!(state.input_buffer.is_empty());
    assert!(!everything_visible(&state).contains(KEY));
}

#[test]
fn provider_commands_parse_to_the_right_actions() {
    let mut state = with_caps(&["providers"]);
    type_text(&mut state, "/provider");
    assert_eq!(
        state.handle_key(KeyEvent::Enter),
        InputAction::Dispatch(UserAction::ProviderList)
    );
    type_text(&mut state, "/provider list");
    assert_eq!(
        state.handle_key(KeyEvent::Enter),
        InputAction::Dispatch(UserAction::ProviderList)
    );
    for line in ["/provider remove synthetic", "/logout synthetic"] {
        type_text(&mut state, line);
        assert_eq!(
            state.handle_key(KeyEvent::Enter),
            InputAction::Dispatch(UserAction::ProviderRemove {
                name: "synthetic".into()
            })
        );
    }
    type_text(&mut state, "/login nonesuch");
    state.handle_key(KeyEvent::Enter);
    let msg = state.stream_lines.last().unwrap();
    assert!(
        msg.contains("unknown provider") && !msg.contains("nonesuch"),
        "{msg}"
    );
    for id in PROVIDER_IDS {
        assert!(msg.contains(id));
    }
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

    // Rejected locally when typed anyway; nothing starts entry mode.
    let mut state = with_caps(&["approvals"]);
    for line in [
        "/provider",
        "/login synthetic",
        "/logout synthetic",
        "/provider add synthetic",
    ] {
        type_text(&mut state, line);
        assert_eq!(
            state.handle_key(KeyEvent::Enter),
            InputAction::Redraw,
            "{line}"
        );
        assert!(state.secret_entry.is_none());
        let msg = state.stream_lines.last().unwrap();
        assert!(msg.contains("missing capability 'providers'"), "{msg}");
    }
}
