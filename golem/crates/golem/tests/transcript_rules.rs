//! The transcript commit rules: a view built from live events and a view hydrated from the
//! snapshot the daemon would hold at that point agree item for item (and on screen).

mod common;

use agd_proto::{
    DaemonStatusSnapshot, NoticeKind, SequencedTurnEvent, StreamSnapshotData, SubmitQueueMode,
    ToolStatus, TranscriptItem as T, TurnEventKind as K, TurnOutcome, UsageReport,
};
use common::*;
use golem::app::{App, PendingKind};
use golem::view;

fn live(events: Vec<(u64, K)>) -> Rig {
    let mut r = Rig::new();
    r.app.apply_status(&status(true), r.now);
    for (ts, kind) in events {
        let ev = SequencedTurnEvent {
            event_id: ts,
            timestamp_ms: ts,
            kind,
        };
        r.app.on_turn_event(&ev, r.now);
    }
    r
}

fn hydrate(items: Vec<T>, partial_text: Option<&str>, partial_reasoning: Option<&str>) -> Rig {
    let mut r = Rig::new();
    let snap = StreamSnapshotData {
        committed_lines: vec![],
        provisional_buffer: partial_text.unwrap_or_default().to_string(),
        status: status(true),
        latest_event_id: Some(99),
        transcript: items,
        partial_text: partial_text.map(str::to_string),
        partial_reasoning: partial_reasoning.map(str::to_string),
    };
    r.app.load_snapshot(&snap, r.now);
    r
}

/// The live view built from `events` holds exactly `expected`, and a view hydrated from
/// `expected` looks identical.
fn agree(events: Vec<(u64, K)>, expected: Vec<T>) {
    agree_partial(events, expected, None, None);
}

fn agree_partial(
    events: Vec<(u64, K)>,
    expected: Vec<T>,
    text: Option<&str>,
    reasoning: Option<&str>,
) {
    let mut a = live(events);
    assert_eq!(a.app.transcript.daemon_items(), expected, "live items");
    assert_eq!(
        a.app.transcript.live.text,
        text.unwrap_or(""),
        "live partial text"
    );
    assert_eq!(
        a.app.transcript.live.reasoning,
        reasoning.unwrap_or(""),
        "live partial reasoning"
    );
    let mut b = hydrate(expected, text, reasoning);
    b.app.apply_status(&status(!a.app.running), b.now);
    assert_eq!(
        b.app.transcript.daemon_items(),
        a.app.transcript.daemon_items()
    );
    let (sa, sb) = (a.screen(100, 30), b.screen(100, 30));
    // The transcript area (above the activity/input chrome) is identical.
    let body = |s: &str| s.lines().take(18).collect::<Vec<_>>().join("\n");
    assert_eq!(body(&sa), body(&sb), "screens differ:\n{sa}\n---\n{sb}");
}

fn user(text: &str, ts: u64) -> T {
    T::User {
        node_id: None,
        reply_to: None,
        text: text.into(),
        source: "user".into(),
        queue_mode: SubmitQueueMode::StartOrSteer,
        ts_ms: ts,
    }
}

fn um(text: &str) -> K {
    K::UserMessage {
        node_id: None,
        reply_to: None,
        text: text.into(),
        source: "user".into(),
        queue_mode: SubmitQueueMode::StartOrSteer,
    }
}

fn tool(id: &str, name: &str, args: &str, status: ToolStatus, summary: Option<&str>) -> T {
    T::Tool {
        follows_response: false,
        tool_call_id: id.into(),
        name: name.into(),
        args_preview: Some(args.into()),
        status,
        summary: summary.map(str::to_string),
    }
}

fn end(usage: UsageReport, model: &str, duration_ms: u64) -> T {
    T::TurnEnd {
        outcome: TurnOutcome::Completed,
        usage,
        model: model.into(),
        duration_ms,
    }
}

fn done() -> K {
    K::TurnFinished {
        outcome: TurnOutcome::Completed,
    }
}

#[test]
fn reasoning_closes_at_the_first_answer_text_delta_with_its_duration() {
    agree(
        vec![
            (100, um("q")),
            (110, K::TurnStarted { exchange_seq: 1 }),
            (200, reasoning("think ")),
            (350, reasoning("more")),
            (500, text("answer ")),
            (600, text("continues")),
            (700, done()),
        ],
        vec![
            user("q", 100),
            T::Reasoning {
                text: "think more".into(),
                duration_ms: 150,
            },
            T::Assistant {
                node: None,
                text: "answer continues".into(),
            },
            end(UsageReport::default(), "", 600),
        ],
    );
    // Reasoning with no answer text commits at the next boundary (a tool start) too.
    agree(
        vec![
            (100, um("q")),
            (200, reasoning("only thinking")),
            (300, tool_start("t", "bash", "{}")),
            (400, tool_done("t", false, "ok")),
            (500, done()),
        ],
        vec![
            user("q", 100),
            T::Reasoning {
                text: "only thinking".into(),
                duration_ms: 0,
            },
            tool("t", "bash", "{}", ToolStatus::Ok, Some("ok")),
            end(UsageReport::default(), "", 400),
        ],
    );
    // While streaming, the reasoning and the answer are the live tail, not items.
    agree_partial(
        vec![(100, um("q")), (200, reasoning("thinking so far"))],
        vec![user("q", 100)],
        None,
        Some("thinking so far"),
    );
    agree_partial(
        vec![
            (100, um("q")),
            (200, reasoning("r")),
            (300, text("half an ans")),
        ],
        vec![
            user("q", 100),
            T::Reasoning {
                text: "r".into(),
                duration_ms: 0,
            },
        ],
        Some("half an ans"),
        None,
    );
}

#[test]
fn partial_assistant_text_commits_as_one_item_at_the_boundaries() {
    // At a tool start.
    agree(
        vec![
            (100, um("q")),
            (200, text("let me ")),
            (210, text("look")),
            (300, tool_start("t", "fs_read", "{}")),
            (400, tool_done("t", false, "1 line")),
            (500, text("done")),
            (600, done()),
        ],
        vec![
            user("q", 100),
            T::Assistant {
                node: None,
                text: "let me look".into(),
            },
            tool("t", "fs_read", "{}", ToolStatus::Ok, Some("1 line")),
            T::Assistant {
                node: None,
                text: "done".into(),
            },
            end(UsageReport::default(), "", 500),
        ],
    );
    // At a steer.
    agree(
        vec![
            (100, um("q")),
            (200, text("first part")),
            (
                300,
                K::SteerInjected {
                    message: "actually do X".into(),
                },
            ),
            (400, text("second part")),
            (500, done()),
        ],
        vec![
            user("q", 100),
            T::Assistant {
                node: None,
                text: "first part".into(),
            },
            T::Notice {
                kind: NoticeKind::Steer,
                text: "actually do X".into(),
            },
            T::Assistant {
                node: None,
                text: "second part".into(),
            },
            end(UsageReport::default(), "", 400),
        ],
    );
    // At the next user message, even without a turn end in between.
    agree(
        vec![
            (100, um("q1")),
            (200, text("unfinished")),
            (300, um("q2")),
            (400, text("answer two")),
            (500, done()),
        ],
        vec![
            user("q1", 100),
            T::Assistant {
                node: None,
                text: "unfinished".into(),
            },
            user("q2", 300),
            T::Assistant {
                node: None,
                text: "answer two".into(),
            },
            end(UsageReport::default(), "", 200),
        ],
    );
}

#[test]
fn stop_blocked_discards_the_partial_text_like_the_daemon() {
    agree(
        vec![
            (100, um("q")),
            (200, reasoning("hmm")),
            (300, text("a draft the stop hook will refuse")),
            (
                400,
                K::StopBlocked {
                    reason: "tests not run".into(),
                    retry_count: 1,
                },
            ),
            (500, text("final answer")),
            (600, done()),
        ],
        vec![
            user("q", 100),
            T::Reasoning {
                text: "hmm".into(),
                duration_ms: 0,
            },
            T::Notice {
                kind: NoticeKind::StopBlocked,
                text: "stop blocked: tests not run".into(),
            },
            T::Assistant {
                node: None,
                text: "final answer".into(),
            },
            end(UsageReport::default(), "", 500),
        ],
    );
    // The draft is gone from the live tail at once.
    let r = live(vec![
        (100, um("q")),
        (200, text("draft")),
        (
            300,
            K::StopBlocked {
                reason: "r".into(),
                retry_count: 1,
            },
        ),
    ]);
    assert_eq!(r.app.transcript.live.text, "");
}

#[test]
fn a_tool_keeps_its_position_and_is_updated_in_place_even_out_of_order() {
    agree(
        vec![
            (100, um("q")),
            (200, tool_start("a", "bash", "{\"command\":\"sleep 9\"}")),
            (210, tool_start("b", "fs_read", "{}")),
            (220, tool_done("b", false, "short")),
            (300, tool_done("a", true, "exit 1")),
            (310, tool_done("ghost", false, "never started")),
            (400, done()),
        ],
        vec![
            user("q", 100),
            tool(
                "a",
                "bash",
                "{\"command\":\"sleep 9\"}",
                ToolStatus::Error,
                Some("exit 1"),
            ),
            tool("b", "fs_read", "{}", ToolStatus::Ok, Some("short")),
            end(UsageReport::default(), "", 300),
        ],
    );
}

#[test]
fn a_tool_still_running_at_the_turn_end_becomes_error_not_run() {
    agree(
        vec![
            (100, um("q")),
            (200, tool_start("a", "bash", "{}")),
            (210, tool_start("b", "bash", "{}")),
            (220, tool_done("b", false, "fine")),
            (300, done()),
        ],
        vec![
            user("q", 100),
            tool("a", "bash", "{}", ToolStatus::Error, Some("not run")),
            tool("b", "bash", "{}", ToolStatus::Ok, Some("fine")),
            end(UsageReport::default(), "", 200),
        ],
    );
    // While it runs, it is running.
    let r = live(vec![(100, um("q")), (200, tool_start("a", "bash", "{}"))]);
    assert!(r.app.transcript.any_tool_running());
}

#[test]
fn turn_end_carries_accumulated_usage_last_model_and_duration() {
    let mut total = usage(100, 900, 20);
    total.accumulate(&usage(50, 950, 30));
    agree(
        vec![
            (1_000, um("q")),
            (1_050, K::TurnStarted { exchange_seq: 1 }),
            (
                1_500,
                K::Usage {
                    model: "first-model".into(),
                    usage: usage(100, 900, 20),
                },
            ),
            (
                2_000,
                K::Usage {
                    model: "last-model".into(),
                    usage: usage(50, 950, 30),
                },
            ),
            (4_200, done()),
        ],
        vec![user("q", 1_000), end(total, "last-model", 3_200)],
    );
    // TurnStarted alone starts the clock when no user message did; it never restarts it.
    agree(
        vec![
            (500, K::TurnStarted { exchange_seq: 1 }),
            (900, K::TurnStarted { exchange_seq: 1 }),
            (2_500, done()),
        ],
        vec![end(UsageReport::default(), "", 2_000)],
    );
    // The next turn starts from zero.
    let mut r = live(vec![
        (100, um("one")),
        (
            200,
            K::Usage {
                model: "m".into(),
                usage: usage(10, 0, 5),
            },
        ),
        (300, done()),
        (400, um("two")),
        (500, done()),
    ]);
    let items = r.app.transcript.daemon_items();
    assert_eq!(items[3], end(UsageReport::default(), "", 100), "{items:?}");
    let _ = r.screen(100, 30);
}

#[test]
fn notices_use_the_daemons_texts() {
    agree(
        vec![
            (
                100,
                K::ModelChanged {
                    model: "smart".into(),
                },
            ),
            (
                200,
                K::RebasePerformed {
                    trigger: "ttl_expired".into(),
                },
            ),
            (
                300,
                K::AttentionUpdate {
                    lane: agd_proto::AttentionLane::Now,
                    summary: "budget low".into(),
                },
            ),
        ],
        vec![
            T::Notice {
                kind: NoticeKind::ModelChanged,
                text: "model changed to smart".into(),
            },
            T::Notice {
                kind: NoticeKind::Rebase,
                text: "context rebased (ttl_expired)".into(),
            },
            T::Notice {
                kind: NoticeKind::Attention,
                text: "budget low".into(),
            },
        ],
    );
}

#[test]
fn a_non_completed_outcome_is_part_of_the_turn_end() {
    let r = live(vec![
        (100, um("q")),
        (
            200,
            K::TurnFinished {
                outcome: TurnOutcome::CancelledBySteer,
            },
        ),
    ]);
    assert!(matches!(
        &r.app.transcript.daemon_items()[1],
        T::TurnEnd {
            outcome: TurnOutcome::CancelledBySteer,
            ..
        }
    ));
}

#[test]
fn the_transcript_is_bounded_like_the_daemons() {
    let mut r = Rig::new();
    for i in 0..2_100u64 {
        r.event(i + 1, text(&format!("t{i}")));
        r.event(i + 5_000, tool_start(&format!("x{i}"), "bash", "{}"));
    }
    assert!(r.app.transcript.entries.len() <= agd_proto::MAX_TRANSCRIPT_ITEMS);
}

// ---------------------------------------------------------------------- display of sources

fn render_items(items: Vec<T>) -> String {
    let mut r = hydrate(items, None, None);
    r.screen(100, 30)
}

#[test]
fn another_source_shows_its_tag_dim_and_never_twice() {
    let mk = |text: &str, source: &str| T::User {
        node_id: None,
        reply_to: None,
        text: text.into(),
        source: source.into(),
        queue_mode: SubmitQueueMode::StartOrSteer,
        ts_ms: 0,
    };
    let s = render_items(vec![mk("water the plants", "cron")]);
    assert!(s.contains("> [cron] water the plants"), "{s}");
    // The text already carries the tag while the source is `user`: print one tag.
    let s = render_items(vec![mk("[cron] water the plants", "user")]);
    assert_eq!(s.matches("[cron]").count(), 1, "{s}");
    assert!(s.contains("> [cron] water the plants"));
    // Both carry it: still one.
    let s = render_items(vec![mk("[cron] water the plants", "cron")]);
    assert_eq!(s.matches("[cron]").count(), 1, "{s}");
    // The interactive user has no tag.
    let s = render_items(vec![mk("hello", "user")]);
    assert!(s.contains("> hello") && !s.contains("[user]"));
    // The tag is dim, the text bold.
    use ratatui::style::Modifier;
    let items = vec![mk("water", "cron")];
    let mut r = hydrate(items, None, None);
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 12)).unwrap();
    term.draw(|f| view::draw(f, &mut r.app, &theme())).unwrap();
    let buf = term.backend().buffer();
    let row: Vec<_> = (0..60u16).map(|x| &buf[(x, 1)]).collect();
    let tag_cell = row.iter().find(|c| c.symbol() == "c").unwrap();
    assert!(tag_cell.modifier.contains(Modifier::DIM));
    let text_cell = row.iter().find(|c| c.symbol() == "w").unwrap();
    assert!(text_cell.modifier.contains(Modifier::BOLD));
}

#[test]
fn a_steer_shows_the_steer_glyph() {
    let s = render_items(vec![T::User {
        node_id: None,
        reply_to: None,
        text: "use the other file".into(),
        source: "user".into(),
        queue_mode: SubmitQueueMode::Steer,
        ts_ms: 0,
    }]);
    assert!(s.contains("↳ steer use the other file"), "{s}");
    let s = render_items(vec![T::Notice {
        kind: NoticeKind::Steer,
        text: "use the other file".into(),
    }]);
    assert!(s.contains("↳ steer: use the other file"), "{s}");
}

#[test]
fn a_snapshot_after_a_daemon_restart_has_no_reasoning_or_turn_end_and_renders_sensibly() {
    let s = render_items(vec![
        user("what is in the repo", 5),
        tool(
            "t1",
            "fs_read",
            "{\"path\":\"README.md\"}",
            ToolStatus::Ok,
            Some("40 lines"),
        ),
        tool(
            "t2",
            "bash",
            "{\"command\":\"make\"}",
            ToolStatus::Error,
            Some("not run"),
        ),
        T::Assistant {
            node: None,
            text: "It is a **Rust** workspace.".into(),
        },
        T::Notice {
            kind: NoticeKind::Info,
            text: "turn BudgetExhausted".into(),
        },
        user("and the tests?", 9),
        T::Assistant {
            node: None,
            text: "They pass.".into(),
        },
    ]);
    for needle in [
        "> what is in the repo",

        "It is a Rust workspace.",
        "turn BudgetExhausted",
        "> and the tests?",
        "They pass.",
    ] {
        assert!(s.contains(needle), "{needle}:\n{s}");
    }
    let (transcript, _) = s.split_once(" Total tokens").expect("usage footer");
    assert!(!transcript.contains("Model notes") && !transcript.contains("in ·"));
}

#[test]
fn hostile_server_text_never_reaches_the_terminal_as_control_characters() {
    let evil = "\x1b[2J\x1b]0;pwned\x07\u{202e}tail\x08\x00end";
    let s = render_items(vec![
        user(evil, 1),
        T::Assistant {
            node: None,
            text: format!("answer {evil}"),
        },
        T::Reasoning {
            text: evil.into(),
            duration_ms: 1000,
        },
        tool("t", evil, evil, ToolStatus::Ok, Some(evil)),
        T::Notice {
            kind: NoticeKind::Info,
            text: evil.into(),
        },
    ]);
    assert!(s.chars().all(|c| c == '\n' || !c.is_control()), "{s:?}");
    assert!(!s.contains('\u{202e}'));
}

// ---------------------------------------------------------------------- local prompts

fn rig_with_pending_start() -> Rig {
    let mut r = Rig::insert();
    r.app.apply_status(&status(true), r.now);
    r.keys("fix it");
    r.code(crossterm::event::KeyCode::Enter);
    r
}

#[test]
fn a_typed_prompt_shows_once_before_and_after_the_user_message_event() {
    let mut r = rig_with_pending_start();
    assert_eq!(r.app.pending.len(), 1);
    assert_eq!(r.app.pending[0].kind, PendingKind::Start);
    let before = r.screen(100, 30);
    assert_eq!(
        before.matches("> fix it").count(),
        1,
        "optimistic echo:\n{before}"
    );
    r.event(1, um("fix it"));
    r.event(2, K::TurnStarted { exchange_seq: 1 });
    assert!(r.app.pending.is_empty());
    let after = r.screen(100, 30);
    assert_eq!(
        after.matches("> fix it").count(),
        1,
        "reconciled, not duplicated:\n{after}"
    );
    // The echo and the real item are drawn identically on the row.
    let row = |s: &str| {
        s.lines()
            .find(|l| l.contains("> fix it"))
            .unwrap()
            .to_string()
    };
    assert_eq!(row(&before), row(&after));
}

#[test]
fn pending_steers_and_follow_ups_show_dim_above_the_input_until_taken() {
    let mut r = Rig::insert();
    r.app.apply_status(&status(false), r.now);
    r.keys("change course");
    r.code(crossterm::event::KeyCode::Enter);
    r.keys("afterwards");
    r.press(alt(crossterm::event::KeyCode::Enter));
    assert_eq!(r.app.pending[0].kind, PendingKind::Steer);
    assert_eq!(r.app.pending[1].kind, PendingKind::FollowUp);
    let s = r.screen(100, 30);
    assert!(
        s.contains("↳ steer: change course") && s.contains("⧗ queued: afterwards"),
        "{s}"
    );
    // The steer is taken: the notice replaces the pending line.
    r.event(
        1,
        K::SteerInjected {
            message: "change course".into(),
        },
    );
    assert_eq!(r.app.pending.len(), 1);
    let s = r.screen(100, 30);
    assert!(
        !s.contains("steer: change course\n") || s.matches("steer: change course").count() == 1
    );
    // The turn ends and the follow-up starts its own turn.
    r.event(2, done());
    r.event(3, um("afterwards"));
    assert!(r.app.pending.is_empty());
}

#[test]
fn a_failed_submit_drops_its_pending_line_and_a_redacted_echo_still_reconciles() {
    let mut r = rig_with_pending_start();
    r.app.drop_pending("fix it");
    assert!(r.app.pending.is_empty());
    // The daemon redacts secrets in the echoed text: the oldest start is reconciled anyway.
    let mut r = rig_with_pending_start();
    r.event(1, um("fix [REDACTED]"));
    assert!(r.app.pending.is_empty());
    // Another source's prompt leaves our pending line alone.
    let mut r = rig_with_pending_start();
    r.event(
        1,
        K::UserMessage {
            node_id: None,
            reply_to: None,
            text: "water the plants".into(),
            source: "cron".into(),
            queue_mode: SubmitQueueMode::StartOrSteer,
        },
    );
    assert_eq!(r.app.pending.len(), 1);
}

#[test]
fn a_legacy_daemon_without_user_messages_still_shows_the_prompt_in_the_transcript() {
    let mut app = App::new(std::time::Instant::now());
    app.set_capabilities(vec!["subscribe".into()]);
    app.legacy = true;
    app.pending.push(golem::app::Pending {
        kind: PendingKind::Start,
        text: "hello".into(),
    });
    let ev = SequencedTurnEvent {
        event_id: 1,
        timestamp_ms: 5,
        kind: K::TurnStarted { exchange_seq: 1 },
    };
    app.on_turn_event(&ev, std::time::Instant::now());
    assert!(app.pending.is_empty());
    assert!(matches!(&app.transcript.daemon_items()[0], T::User { text, .. } if text == "hello"));
}

#[allow(dead_code)]
fn _unused(_: DaemonStatusSnapshot) {}
