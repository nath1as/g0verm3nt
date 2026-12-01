//! Helpers shared by the interface tests: key presses, scripted conversations and rendering.
#![allow(dead_code)]

use std::time::{Duration, Instant};

use agd_proto::{
    DaemonStatusSnapshot, PendingApproval, SequencedTurnEvent, SubmitQueueMode, TaintLevel,
    TurnEventKind, TurnOutcome, UsageReport,
};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use golem::app::{Action, App, ConnInfo};
use golem::theme::Theme;
use golem::view;

pub fn theme() -> Theme {
    Theme::new(false, true)
}

pub fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

pub fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

pub fn alt(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::ALT)
}

pub fn ch(c: char) -> KeyEvent {
    // Crossterm reports capitals with the Shift modifier.
    let mods = if c.is_uppercase() {
        KeyModifiers::SHIFT
    } else {
        KeyModifiers::NONE
    };
    KeyEvent::new(KeyCode::Char(c), mods)
}

pub fn release(c: char) -> KeyEvent {
    let mut e = ch(c);
    e.kind = KeyEventKind::Release;
    e
}

pub struct Rig {
    pub app: App,
    pub t0: Instant,
    pub now: Instant,
}

impl Rig {
    pub fn new() -> Self {
        let t0 = Instant::now();
        let mut app = App::new(t0);
        app.set_capabilities(vec![
            "subscribe".into(),
            "approvals".into(),
            "shards".into(),
            "intentions".into(),
            "providers".into(),
            "transcript.v1".into(),
        ]);
        app.conn = ConnInfo {
            target: "local socket ~/.run/agathodaemon/daemon.sock".into(),
            short: "local".into(),
            workspace: "~/Code/proj".into(),
            version: "0.1.0".into(),
        };
        app.ambient.model = Some("syn:small:text".into());
        Self { app, t0, now: t0 }
    }

    /// A session in INSERT mode (golem starts in NORMAL: `i` goes to the prompt).
    pub fn insert() -> Self {
        let mut r = Self::new();
        r.keys("i");
        r
    }

    pub fn advance(&mut self, ms: u64) {
        self.now += Duration::from_millis(ms);
    }

    pub fn press(&mut self, e: KeyEvent) -> Vec<Action> {
        self.app.on_key(e, self.now)
    }

    pub fn keys(&mut self, text: &str) -> Vec<Action> {
        let mut out = Vec::new();
        for c in text.chars() {
            out.extend(self.press(ch(c)));
        }
        out
    }

    pub fn code(&mut self, code: KeyCode) -> Vec<Action> {
        self.press(key(code))
    }

    pub fn esc(&mut self) {
        self.code(KeyCode::Esc);
    }

    pub fn event(&mut self, id: u64, kind: TurnEventKind) {
        let ev = SequencedTurnEvent {
            event_id: id,
            timestamp_ms: id * 100,
            kind,
        };
        self.app.on_turn_event(&ev, self.now);
    }

    pub fn screen(&mut self, w: u16, h: u16) -> String {
        self.app.now = self.now;
        view::render_plain(&mut self.app, w, h, &theme())
    }
}

pub fn status(idle: bool) -> DaemonStatusSnapshot {
    DaemonStatusSnapshot {
        continuum_idle: idle,
        active_model: "syn:small:text".into(),
        effective_taint: TaintLevel::TrustedUser,
        kv_cache_hit_pct: 63.0,
        total_billed_usd: 0.0011,
        total_usage: UsageReport::default(),
        llm_calls: 1,
        active_workers: 0,
        pending_approvals: vec![],
        queued_steers: 0,
        queued_follow_ups: 0,
        shards: vec![],
        intentions_count: 0,
        sleep_triggers: 0,
    }
}

pub fn pending_approval(id: &str, target: &str) -> PendingApproval {
    PendingApproval {
        id: id.into(),
        category: agd_proto::ActionCategory::HostShell,
        target: target.into(),
        reason: "the command runs without a sandbox".into(),
        taint: TaintLevel::TrustedUser,
        requested_ms: 0,
    }
}

pub fn user_message(text: &str) -> TurnEventKind {
    TurnEventKind::UserMessage {
        text: text.into(),
        source: "user".into(),
        queue_mode: SubmitQueueMode::StartOrSteer,
    }
}

pub fn usage(input: u64, cached: u64, output: u64) -> UsageReport {
    UsageReport {
        input_tokens: input,
        cached_input_tokens: cached,
        cache_write_tokens: 0,
        output_tokens: output,
        reasoning_tokens: 0,
        latency_ms: 10,
    }
}

pub fn finished() -> TurnEventKind {
    TurnEventKind::TurnFinished {
        outcome: TurnOutcome::Completed,
    }
}

pub fn text(t: &str) -> TurnEventKind {
    TurnEventKind::TextDelta { text: t.into() }
}

pub fn reasoning(t: &str) -> TurnEventKind {
    TurnEventKind::ReasoningDelta { text: t.into() }
}

pub fn tool_start(id: &str, name: &str, args: &str) -> TurnEventKind {
    TurnEventKind::ToolCallStarted {
        tool_call_id: id.into(),
        tool_name: name.into(),
        args_preview: Some(args.into()),
    }
}

pub fn tool_done(id: &str, is_error: bool, summary: &str) -> TurnEventKind {
    TurnEventKind::ToolCallFinished {
        tool_call_id: id.into(),
        is_error,
        summary: Some(summary.into()),
    }
}

pub mod vimtest;
