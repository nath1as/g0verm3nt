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
            "agatho.v1".into(),
            "context".into(),
            "intentions".into(),
            "providers".into(),
            "transcript.v1".into(),
            "questions.v1".into(),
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
        total_usage: usage(3700, 6300, 250),
        llm_calls: 1,
        active_workers: 0,
        worker_activity: Vec::new(),
        recent_workers: Vec::new(),
        tasks: Vec::new(),
        pending_questions: Vec::new(),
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
        operation: None,
        why: None,
        offered: Vec::new(),
    }
}

pub fn user_message(text: &str) -> TurnEventKind {
    TurnEventKind::UserMessage {
        node_id: None,
        reply_to: None,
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
        follows_response: false,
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

// ---------------------------------------------------------------------------- agatho fixtures

use agd_proto::{
    AgathoReport, AgathoWindow, BaselineSection, CacheSection, ContextSection, CostSection,
    FigureKind, LatencySection, QualitySection, SavingFigure, SavingsSection, TriggerCount,
    VerifiedResult,
};

fn figure(
    name: &str,
    kind: FigureKind,
    percent: f64,
    actual: f64,
    baseline: f64,
    unit: &str,
) -> SavingFigure {
    SavingFigure {
        name: name.into(),
        kind,
        percent,
        actual,
        baseline,
        unit: unit.into(),
    }
}

/// A report with every section filled in; enough calls that the sample is not small.
pub fn full_report(window: AgathoWindow) -> AgathoReport {
    AgathoReport {
        window,
        generated_ms: 1_000,
        first_ms: Some(0),
        last_ms: Some(80_000_000),
        calls: 120,
        turns: 9,
        cost: CostSection {
            billed_usd: 0.0412,
            input_tokens: 182_000,
            cached_read_tokens: 448_000,
            cache_write_tokens: 12_000,
            output_tokens: 9_100,
            reasoning_tokens: 0,
            pricing_known: true,
            price_source: Some("live catalogue 2026-12-01".into()),
            by_role: vec![],
        },
        cache: CacheSection {
            hit_rate_pct: Some(71.0),
            after_rebase_hit_pct: Some(38.0),
            rebases: 2,
            rebases_by_trigger: vec![
                TriggerCount {
                    trigger: "free_ttl_expired".into(),
                    count: 1,
                },
                TriggerCount {
                    trigger: "hard_context_margin".into(),
                    count: 1,
                },
            ],
        },
        context: ContextSection {
            tool_output_raw_chars: 312_000,
            tool_output_kept_chars: 41_000,
            elided_outputs: 23,
            rereads_after_elision: 1,
            overflow_recoveries: 0,
            avg_prompt_tokens: 20_000,
            delta_answers: 0,
        },
        savings: SavingsSection {
            figures: vec![
                figure("cost", FigureKind::Estimated, 68.0, 0.0056, 0.0179, "usd"),
                figure(
                    "input_tokens",
                    FigureKind::Estimated,
                    58.0,
                    182_000.0,
                    433_000.0,
                    "tokens",
                ),
            ],
            baseline: Some(BaselineSection::default()),
            actual_mind_usd: 0.0412,
            excluded_calls: 0,
            excluded_usd: 0.0,
            calls: 120,
            turns: 9,
            small_sample: false,
            assumptions: vec![
                "same steps and outputs".into(),
                "raw tool output capped at 30k chars".into(),
                "compaction at 80%".into(),
            ],
        },
        quality: QualitySection {
            turns: 9,
            turns_completed: 9,
            tool_calls: 57,
            tool_errors: 3,
            edits_attempted: 6,
            edits_applied: 6,
            verify_runs: 5,
            verify_passed: 4,
            interventions: 1,
            ..QualitySection::default()
        },
        latency: LatencySection {
            first_token_median_ms: Some(900),
            first_token_p95_ms: Some(2_400),
            turn_median_ms: Some(14_000),
            turn_p95_ms: Some(51_000),
        },
        per_model: vec![],
        apperception: vec![],
        verified: None,
        notes: vec![],
    }
}

/// Nothing recorded in the window.
pub fn empty_report(window: AgathoWindow) -> AgathoReport {
    AgathoReport {
        window,
        generated_ms: 1_000,
        first_ms: None,
        last_ms: None,
        calls: 0,
        turns: 0,
        cost: CostSection::default(),
        cache: CacheSection::default(),
        context: ContextSection::default(),
        savings: SavingsSection::default(),
        quality: QualitySection::default(),
        latency: LatencySection::default(),
        per_model: vec![],
        apperception: vec![],
        verified: None,
        notes: vec![],
    }
}

/// Few calls, and the estimate says the mind spent MORE than the baseline.
pub fn small_sample_report(window: AgathoWindow) -> AgathoReport {
    let mut r = full_report(window);
    r.calls = 12;
    r.turns = 3;
    r.savings.calls = 12;
    r.savings.turns = 3;
    r.savings.small_sample = true;
    r.savings.figures = vec![
        figure("cost", FigureKind::Estimated, -28.0, 0.0230, 0.0180, "usd"),
        figure(
            "cost_vs_uncached",
            FigureKind::Estimated,
            0.0,
            0.0230,
            0.0230,
            "usd",
        ),
    ];
    r.notes = vec!["price unknown for syn:small:text, cost uses the default rate".into()];
    r
}

pub fn verified_result() -> VerifiedResult {
    VerifiedResult {
        date: "2026-12-01".into(),
        model: "syn:small:text".into(),
        tasks: 12,
        repeats: 3,
        solve_rate_a: 0.83,
        solve_rate_b: 0.80,
        cost_saving_pct: 41.0,
        cost_saving_ci: [32.0, 50.0],
        solve_diff_pts: 3.0,
        solve_diff_ci: [-2.0, 8.0],
        margin_pts: 3.0,
        claim_supported: true,
        detail: None,
    }
}

pub fn verified_report(window: AgathoWindow) -> AgathoReport {
    let mut r = full_report(window);
    r.verified = Some(verified_result());
    r
}

/// Open the agatho overlay through the command and hand it `report`.
pub fn agatho_rig(report: AgathoReport) -> Rig {
    let mut r = Rig::insert();
    let acts = r.keys(&format!("/agatho {}", report.window.as_str()));
    assert!(acts.is_empty(), "{acts:?}");
    let acts = r.code(KeyCode::Enter);
    assert_eq!(acts.len(), 1, "{acts:?}");
    r.app.agatho_loaded(report);
    r
}

/// What the engine would report for `/permissions`: a mode, rules (`this` folder or `system`)
/// and a few decisions.
pub fn permissions_data(
    mode: agd_permissions::Mode,
    system: bool,
    rules: Vec<(&str, &str)>,
) -> golem::permissions::PermData {
    use golem::permissions::{DecisionRow, PermData, PermStatus, RuleGroup, RuleRow};
    let info = agd_permissions::ModeInfo {
        mode,
        source: if system {
            agd_permissions::ModeSource::System
        } else {
            agd_permissions::ModeSource::Folder("/home/me/Code/proj".into())
        },
    };
    let mut rows: Vec<RuleRow> = rules
        .into_iter()
        .enumerate()
        .map(|(index, (scope, text))| RuleRow {
            index,
            group: if scope == "this" {
                RuleGroup::ThisFolder
            } else {
                RuleGroup::System
            },
            text: text.to_string(),
            rule: agd_permissions::Rule::new(
                agd_permissions::Action::Exec,
                "x",
                agd_permissions::RuleDecision::Allow,
            ),
        })
        .collect();
    rows.sort_by_key(|r| (r.group, r.index));
    let d = |time: &str, kind: &str, decision: &str, by: &str, target: &str| DecisionRow {
        time: time.into(),
        kind: kind.into(),
        decision: decision.into(),
        decided_by: by.into(),
        target: target.into(),
    };
    PermData {
        mode_text: golem::permissions::mode_words(&info, Some(std::path::Path::new("/home/me"))),
        status: PermStatus {
            mode,
            system,
            no_sandbox: false,
        },
        workspace: "~/Code/proj".into(),
        folders: Vec::new(),
        rules: rows,
        decisions: vec![
            d(
                "12:04:11",
                "exec",
                "allow",
                "rule: allow exec \"cargo test*\" (folder)",
                "cargo test --all",
            ),
            d(
                "12:04:02",
                "write",
                "allow",
                "mode: auto · from folder ~/Code/proj",
                "~/Code/proj/src/main.rs",
            ),
            d(
                "12:03:40",
                "exec",
                "ask",
                "mode: auto (destructive action: recursive or forced removal)",
                "rm -rf target",
            ),
            d(
                "12:03:41",
                "exec",
                "answered",
                "answer: YesOnce",
                "rm -rf target",
            ),
            d(
                "12:02:10",
                "write",
                "deny",
                "refusal: golem's own configuration",
                "~/.config/golem/permissions.toml",
            ),
        ],
    }
}
