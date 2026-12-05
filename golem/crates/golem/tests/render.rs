//! Rendering on ratatui's test backend at 80x24 and 120x40: every transcript item kind, the
//! welcome block, streaming (following and scrolled up), the command menu, the approval box,
//! secret entry, the status line in each mode, narrow widths, colour and glyph fallbacks, and
//! the speed of a 2,000-item transcript.

mod common;

use std::time::Instant;

use agd_proto::{
    NoticeKind, SubmitQueueMode, ToolStatus, TranscriptItem as T, TurnEventKind as K, TurnOutcome,
};
use common::*;
use crossterm::event::KeyCode;
use golem::app::Approval;
use golem::theme::Theme;
use golem::view;
use ratatui::Terminal;
use ratatui::backend::{Backend, TestBackend};
use ratatui::style::Color;

const SIZES: [(u16, u16); 2] = [(80, 24), (120, 40)];

fn full_conversation(r: &mut Rig) {
    r.app.apply_status(&status(true), r.now);
    r.event(1, user_message("fix the failing test"));
    r.event(2, reasoning("I should look at the parser."));
    r.event(30, reasoning(" And then run it."));
    r.event(31, text("Looking at it now.\n\n# A heading\n\nSome *emphasis* and `code`.\n\n- one\n- two\n\n```rust\nfn main() {}\n```\n\n> a quote\n\nA [link](https://example.com)."));
    r.event(32, tool_start("t1", "fs_read", r#"{"path":"src/lib.rs"}"#));
    r.event(33, tool_done("t1", false, "212 lines"));
    r.event(34, tool_start("t2", "bash", r#"{"command":"cargo test"}"#));
    r.event(35, tool_done("t2", true, "exit 101"));
    r.event(
        36,
        K::StopBlocked {
            reason: "tests are red".into(),
            retry_count: 1,
        },
    );
    r.event(
        37,
        K::SteerInjected {
            message: "also check the docs".into(),
        },
    );
    r.event(
        38,
        K::RebasePerformed {
            trigger: "ttl_expired".into(),
        },
    );
    r.event(
        39,
        K::ModelChanged {
            model: "smart".into(),
        },
    );
    r.event(
        40,
        K::AttentionUpdate {
            lane: agd_proto::AttentionLane::Next,
            summary: "a note".into(),
        },
    );
    r.event(
        41,
        K::Usage {
            model: "m".into(),
            usage: usage(1500, 400, 70),
        },
    );
    r.event(42, text("all done"));
    r.event(
        50,
        K::TurnFinished {
            outcome: TurnOutcome::Completed,
        },
    );
    r.app
        .note(NoticeKind::Error, "connection lost; reconnecting");
    r.app
        .local_output(vec!["[status] idle".into(), "  workers=0".into()]);
}

#[test]
fn every_transcript_item_kind_renders_at_both_sizes() {
    for (w, h) in SIZES {
        let mut r = Rig::new();
        full_conversation(&mut r);
        let normal = r.screen(w, 200.min(h * 5));
        assert!(!normal.contains("context rebased"));
        assert!(normal.contains("stop blocked: tests are red"));
        r.keys("v");
        // Tall enough to hold it all: unfold nothing, just look at the whole transcript.
        let s = r.screen(w, 200.min(h * 5));
        for needle in [
            "> fix the failing test",
            "✻ Model notes",
            "● Looking at it now.",
            "A heading",
            "• one",
            "│ rust",
            "│ fn main() {}",
            "▎ a quote",
            "https://example.com",
            "● fs_read(src/lib.rs)",
            "⎿ 212 lines",
            "● bash(cargo test)",
            "⎿ exit 101",
            "⚠ stop blocked: tests are red",
            "↳ steer: also check the docs",
            "↻ context rebased (ttl_expired)",
            "⇄ model changed to smart",
            "a note",
            "● all done",
            "─ 1.9k in · 70 out · 21% cached",
            "connection lost; reconnecting",
            "│ [status] idle",
        ] {
            assert!(s.contains(needle), "{w}x{h}: missing {needle:?}:\n{s}");
        }
        r.press(key(KeyCode::Esc));
        assert!(!r.screen(w, 200.min(h * 5)).contains("context rebased"));
    }
}

#[test]
fn rows_are_never_wider_than_the_screen_and_every_line_has_the_left_margin() {
    for (w, h) in SIZES {
        let mut r = Rig::new();
        full_conversation(&mut r);
        let s = r.screen(w, h);
        for line in s.lines() {
            assert!(
                unicode_width::UnicodeWidthStr::width(line) <= w as usize,
                "{line:?}"
            );
        }
        // Transcript text starts in column 1 (one-column margin).
        for line in s.lines().take(h as usize - 6) {
            if let Some(c) = line.chars().next() {
                assert!(
                    matches!(c, ' ' | '▌' | '│' | '╭' | '╰' | '├'),
                    "transcript line without margin: {line:?}"
                );
            }
        }
    }
}

#[test]
fn welcome_block_on_an_empty_transcript_at_both_sizes() {
    for (w, h) in SIZES {
        let mut r = Rig::new();
        let s = r.screen(w, h);
        for needle in [
            "golem",
            "minds for hire",
            "v0.1.0",
            "local socket",
            "syn:small:text",
            "~/Code/proj",
            "g? for shortcuts",
        ] {
            assert!(s.contains(needle), "{w}x{h}: {needle}\n{s}");
        }
        assert_eq!(s.lines().count(), h as usize);
        // Once anything is said the welcome block goes away.
        r.event(1, user_message("hi"));
        assert!(!r.screen(w, h).contains("minds for hire"));
    }
}

#[test]
fn streaming_follows_new_output_and_shows_the_activity_line() {
    for (w, h) in SIZES {
        let mut r = Rig::new();
        r.event(1, user_message("write a long story"));
        r.event(2, K::TurnStarted { exchange_seq: 1 });
        r.app.apply_status(&status(false), r.now);
        let s = r.screen(w, h);
        assert!(s.contains("Awaiting update"), "{s}");
        for i in 0..60 {
            r.event(10 + i, text(&format!("line {i} of the story\n\n")));
        }
        r.advance(5_000);
        let s = r.screen(w, h);
        assert!(
            s.contains("line 59 of the story"),
            "following the tail:\n{s}"
        );
        assert!(!s.contains("new output"));
        assert!(s.contains("Receiving reply") && s.contains("5s"), "{s}");
        // Scroll up: the view stays and the box says how much is new.
        r.app.on_key(key(KeyCode::Esc), r.now);
        for _ in 0..30 {
            r.app.on_key(ch('k'), r.now);
        }
        let seen = r.screen(w, h);
        for i in 0..10 {
            r.event(200 + i, text(&format!("late line {i}\n\n")));
        }
        let s = r.screen(w, h);
        assert!(s.contains("↓") && s.contains("new output"), "{w}x{h}:\n{s}");
        assert!(!s.contains("late line 9"));
        assert_eq!(
            seen.lines().next(),
            s.lines().next(),
            "the first visible line did not move"
        );
        r.keys("G");
        r.event(250, text("Newest output after resuming\n\n"));
        assert!(r.screen(w, h).contains("Newest output after resuming"));
    }
}

#[test]
fn running_workers_show_below_the_input_and_leave_when_finished() {
    let mut r = Rig::new();
    r.app.mode = golem::app::Mode::Insert;
    r.event(1, user_message("delegate"));
    r.event(2, tool_start("spawn", "swarm_run", r#"{"goal":"audit"}"#));
    let mut busy = status(false);
    r.app.apply_status(&busy, r.now);
    assert!(r.screen(80, 24).contains("Delegating swarm · audit"));
    busy.worker_activity = ["alpha", "beta"].into_iter().map(|id| agd_proto::WorkerActivity {
        id: id.into(), role: "coder".into(), task: "check files".into(), step: 2,
        tools: vec!["fs_read".into()],
        ..Default::default()
    }).collect();
    busy.active_workers = 2;
    r.app.apply_status(&busy, r.now);
    for mode in [golem::app::Mode::Insert, golem::app::Mode::Normal, golem::app::Mode::Visual] {
        r.app.mode = mode;
        let s = r.screen(80, 24);
        let bottom = s.lines().collect::<Vec<_>>().iter().rposition(|l| l.trim_start().starts_with(['└', '╰'])).unwrap();
        assert!(s.lines().nth(bottom + 1).unwrap().contains("coder alpha · step 2 · Reading file · check files"), "{s}");
        assert!(s.lines().nth(bottom + 2).unwrap().contains("coder beta"), "{s}");
        assert!(!s.contains("Delegating swarm · audit"));
    }
    r.event(3, tool_done("spawn", false, "done"));
    r.app.apply_status(&status(true), r.now);
    r.app.mode = golem::app::Mode::Normal;
    let screen = r.screen(80, 24);
    assert!(!screen.contains("coder alpha"));
    assert!(screen.contains("⎿ done"));
    assert!(!screen.contains("returned") && !screen.contains("swarm_run"));
    r.app.mode = golem::app::Mode::Visual;
    assert!(r.screen(80, 24).contains("swarm_run"));
}

#[test]
fn worker_selection_follows_the_run_through_completion_and_reopens_from_history() {
    let mut r = Rig::insert();
    r.keys("draft");
    let mut status = status(false);
    for i in 0..10 {
        status.worker_activity.push(agd_proto::WorkerActivity {
            run_id: format!("run-{i}"),
            id: "coder".into(),
            task: format!("assignment {i}"),
            ..Default::default()
        });
    }
    r.app.apply_status(&status, r.now);
    r.code(KeyCode::F(3));
    for _ in 0..9 {
        r.code(KeyCode::Down);
    }
    let screen = r.screen(65, 20);
    assert!(screen.contains("assignment 9") && screen.contains("enter inspect"), "{screen}");
    r.code(KeyCode::Enter);
    let screen = r.screen(80, 36);
    assert!(screen.contains("Worker details") && screen.contains("assignment 9") && screen.contains("No usage reported"), "{screen}");
    let mut done = status.worker_activity.pop().unwrap();
    done.latest_result = Some("Fixed the renderer".into());
    done.changed_files = vec!["src/render.rs".into()];
    done.progress.push(agd_proto::WorkerProgress {
        step: 2,
        detail: "Read the viewport".into(),
    });
    done.usage = Some(agd_proto::UsageReport {
        input_tokens: 11,
        cached_input_tokens: 5,
        output_tokens: 4,
        ..Default::default()
    });
    done.outcome = Some("completed".into());
    status.recent_workers.push(done);
    r.app.apply_status(&status, r.now);
    let screen = r.screen(80, 36);
    for field in [
        "completed", "assignment 9", "Fixed the renderer", "src/render.rs",
        "16 input · 4 output · 5 cached input", "Step 2 · Read the viewport",
    ] {
        assert!(screen.contains(field), "{field}\n{screen}");
    }
    r.esc();
    r.esc();
    status.worker_activity.clear();
    status.continuum_idle = true;
    r.app.apply_status(&status, r.now);
    let screen = r.screen(80, 24);
    assert!(screen.contains("F3 workers") && !screen.contains("assignment 9"));
    r.code(KeyCode::F(3));
    r.code(KeyCode::Enter);
    assert!(r.screen(80, 36).contains("Fixed the renderer"));
    assert_eq!(r.app.input.text(), "draft");
}

#[test]
fn normal_transcript_navigation_counts_visible_nodes_and_preserves_line_motions() {
    let mut r = Rig::new();
    r.event(1, user_message("first prompt"));
    r.event(2, text(&"several wrapped lines ".repeat(20)));
    r.event(3, K::RebasePerformed { trigger: "free_model_switch".into() });
    r.event(4, user_message("second prompt"));
    r.event(5, text("live answer"));
    r.screen(40, 24);
    r.keys("gg");
    r.keys("2gj");
    let answer = r.app.twin.anchor();
    r.keys("gj");
    assert_eq!(r.app.twin.anchor().slot, answer.slot);
    assert!(r.app.twin.anchor().off > answer.off);
    r.keys("j");
    r.code(KeyCode::Enter);
    assert!(r.screen(60, 30).contains("second prompt"));
    r.esc();
    r.keys("2k");
    assert_eq!(r.app.twin.anchor().slot, 0);
    r.code(KeyCode::Enter);
    let first = r.screen(60, 30);
    assert!(first.contains("first prompt") && !first.contains("live answer"));
    r.esc();
    r.keys("3j");
    r.code(KeyCode::Enter);
    assert!(r.screen(60, 30).contains("Current model response"));
}

#[test]
fn addressed_replies_and_streaming_answers_stay_in_chronological_order() {
    use agd_proto::ConversationNodeRef as Node;
    let user = |id: &str, text: &str, reply_to| T::User {
        node_id: Some(id.into()),
        reply_to,
        text: text.into(),
        source: "user".into(),
        queue_mode: SubmitQueueMode::FollowUp,
        ts_ms: 0,
    };
    let answer = |id: &str, text: &str| T::Assistant {
        node: Some(Node::Response {
            prompt_id: id.into(),
            index: 0,
        }),
        text: text.into(),
    };
    let mut r = Rig::new();
    r.app.transcript.load_snapshot(
        &[
            user("root", "Root prompt", None),
            answer("root", "Response A"),
            user("b", "Sibling B", None),
            answer("b", "Response B"),
            user(
                "c",
                "Directed question",
                Some(Node::Response {
                    prompt_id: "root".into(),
                    index: 0,
                }),
            ),
        ],
        Some("Streaming C"),
        None,
    );
    let screen = r.screen(80, 48);
    let order = |screen: &str, nodes: &[&str]| {
        let offsets = nodes
            .iter()
            .map(|t| {
                screen
                    .find(t)
                    .unwrap_or_else(|| panic!("missing {t}: {screen}"))
            })
            .collect::<Vec<_>>();
        assert!(offsets.windows(2).all(|p| p[0] < p[1]), "{screen}");
    };
    order(
        &screen,
        &["Response A", "Sibling B", "Response B", "Directed question", "Streaming C"],
    );
    r.keys("gg");
    for slot in [1, 2, 3, 4, 5] {
        r.keys("j");
        assert_eq!(r.app.twin.anchor().slot, slot);
    }
    for slot in [4, 3, 2, 1] {
        r.keys("k");
        assert_eq!(r.app.twin.anchor().slot, slot);
    }
    r.keys(" ");
    let folded = r.screen(80, 48);
    assert!(folded.contains("Directed question") && folded.contains("Sibling B"));
    r.keys("j");
    assert_eq!(r.app.twin.anchor().slot, 2);
    r.keys("ggv");
    let raw = r.screen(80, 48);
    order(
        &raw,
        &[
            "Response A",
            "Sibling B",
            "Response B",
            "Directed question",
            "Streaming C",
        ],
    );
}

#[test]
fn space_folds_a_response_task_and_subtask_in_visible_navigation_order() {
    let mut r = Rig::new();
    r.event(1, user_message("Review the draft"));
    r.event(2, text("Opening the draft"));
    let live = r.screen(86, 38);
    assert!(live.lines().any(|l| l.starts_with("╭─ Prompt ")));
    assert!(live.lines().any(|l| l.starts_with("╰─┬─ Golem ")));
    let linked = |id: &str| K::ToolCallStarted {
        follows_response: true, tool_call_id: id.into(), tool_name: "task_update".into(), args_preview: None
    };
    r.event(3, linked("review"));
    r.event(4, tool_done("review", false, "ok"));
    r.event(5, text("Looking at headings"));
    r.event(6, linked("heads"));
    r.event(7, tool_done("heads", false, "ok"));
    let mut busy = status(false);
    busy.tasks = vec![
        agd_proto::TaskActivity { parent_id: None, id: "review".into(), origin_tool_call_id: "review".into(),
            title: "Verify draft".into(), status: "in_progress".into(), result: None },
        agd_proto::TaskActivity { parent_id: Some("review".into()), id: "heads".into(), origin_tool_call_id: "heads".into(),
            title: "Check headings".into(), status: "completed".into(), result: Some("Two headings verified".into()) },
    ];
    r.app.apply_status(&busy, r.now);
    r.event(8, K::Usage { model: "test".into(), usage: usage(16, 0, 3) });
    r.event(9, finished());
    r.event(10, user_message("Check the appendix"));
    r.event(11, text("Checking the appendix"));
    let screen = r.screen(86, 48);
    for text in ["Verify draft", "Two headings verified", "16 in · 3 out", "├─┬─ Reply ", "╰─┬─ Golem "] {
        assert!(screen.contains(text), "{text}\n{screen}");
    }
    r.keys("ggjjj");
    r.code(KeyCode::Enter);
    let Some(golem::app::Overlay::Node(details)) = &r.app.overlay else { panic!("no task properties") };
    assert!(details.iter().any(|line| line == "Check headings"), "{details:?}");
    r.esc();
    r.keys("k ");
    let screen = r.screen(86, 48);
    assert!(screen.contains("Verify draft") && !screen.contains("Check headings") && screen.contains("Checking the appendix"), "{screen}");
    r.keys("j");
    r.code(KeyCode::Enter);
    let Some(golem::app::Overlay::Node(details)) = &r.app.overlay else { panic!("no response properties") };
    assert!(details.iter().any(|s| s.contains("Looking at headings")), "{details:?}");
    r.esc();
    r.keys("gg ");
    let screen = r.screen(86, 48);
    assert!(screen.contains("Review the draft") && !screen.contains("Verify draft") && !screen.contains("Checking the appendix"), "{screen}");
    r.keys(" j");
    r.code(KeyCode::Enter);
    let Some(golem::app::Overlay::Node(details)) = &r.app.overlay else { panic!("no response properties") };
    assert!(details.iter().any(|s| s.contains("Opening the draft")), "{details:?}");
}

#[test]
fn pending_question_cards_rejoin_their_owner_after_reload_and_disappear_after_answer() {
    use agd_proto::{ConversationNodeRef as Node, PendingQuestion};
    let mut r = Rig::new();
    let mut st = status(true);
    let response = Node::Response { prompt_id: "root".into(), index: 0 };
    st.pending_questions = vec![
        PendingQuestion { id: "q-old".into(), question: "Keep the local copy?".into(), origin_tool_call_id: None, owner: None },
        PendingQuestion { id: "q-new".into(), question: "Which browser should I use?".into(), origin_tool_call_id: None, owner: Some(response.clone()) },
        PendingQuestion { id: "q-orphan".into(), question: "Unattached decision?".into(), origin_tool_call_id: None, owner: None },
    ];
    let items = vec![
        T::User { node_id: Some("root".into()), reply_to: None, text: "Inspect the report".into(), source: "user".into(), queue_mode: SubmitQueueMode::StartOrSteer, ts_ms: 0 },
        T::Assistant { node: Some(response), text: "Located the report".into() },
        T::Tool { follows_response: false, tool_call_id: "old-call".into(), name: "ask_user".into(), args_preview: None, status: ToolStatus::Ok, summary: Some("Question q-old is pending. Continue independent work.".into()) },
        T::User { node_id: Some("sibling".into()), reply_to: None, text: "Separate task".into(), source: "user".into(), queue_mode: SubmitQueueMode::FollowUp, ts_ms: 1 },
    ];
    let snapshot = agd_proto::StreamSnapshotData { committed_lines: vec![], provisional_buffer: String::new(), status: st.clone(), latest_event_id: Some(4), transcript: items, partial_text: None, partial_reasoning: None };
    r.app.load_snapshot(&snapshot, r.now);
    let screen = r.screen(86,45);
    let labels = ["Inspect the report", "Keep the local copy?", "Located the report", "Which browser should I use?", "Separate task", "Unattached decision?"];
    let rows = labels.map(|s| { assert_eq!(screen.matches(s).count(),1,"{screen}"); screen.find(s).unwrap() });
    assert!(rows.windows(2).all(|p| p[0] < p[1]), "{screen}");
    r.keys("gg ");
    let folded = r.screen(86,30);
    assert!(!folded.contains("Keep the local copy?") && !folded.contains("Which browser should I use?") && folded.contains("Unattached decision?"), "{folded}");
    r.keys(" ");
    st.pending_questions.retain(|q| q.id == "q-orphan");
    r.app.apply_status(&st, r.now);
    let resolved = r.screen(86,30);
    assert!(resolved.contains("Located the report") && resolved.contains("Unattached decision?") && !resolved.contains("Keep the local copy?") && !resolved.contains("Which browser should I use?"), "{resolved}");
}

#[test]
fn an_early_question_status_attaches_when_its_legacy_tool_receipt_arrives() {
    let mut r = Rig::new();
    let mut busy = status(false);
    busy.pending_questions.push(agd_proto::PendingQuestion {
        id: "q-early".into(),
        question: "Use local evidence?".into(),
        origin_tool_call_id: None,
        owner: None,
    });
    r.app.apply_status(&busy,r.now);
    assert!(r.screen(78,28).contains("Use local evidence?"));
    r.event(1,user_message("Inspect the output"));
    r.event(2,text("I found a preview"));
    r.event(3,K::ToolCallStarted { follows_response:true, tool_call_id:"ask".into(), tool_name:"ask_user".into(), args_preview:None });
    r.event(4,tool_done("ask",false,"Question q-early is pending. Continue independent work."));
    r.event(5,user_message("A separate item"));
    let frame = r.screen(78,38);
    assert_eq!(frame.matches("Use local evidence?").count(),1,"{frame}");
    assert!(frame.find("I found a preview").unwrap() < frame.find("Use local evidence?").unwrap());
    assert!(frame.find("Use local evidence?").unwrap() < frame.find("A separate item").unwrap(), "{frame}");
}

#[test]
fn a_focused_question_remains_below_the_meter_while_its_owner_scrolls() {
    use agd_proto::{ConversationNodeRef as Node, PendingQuestion};
    let mut r = Rig::new();
    r.app.set_capabilities(vec![agd_proto::CAPABILITY_THREADS.into(),"transcript.v1".into(),"questions.v1".into()]);
    r.app.thread_id = Some("alpha".into());
    let mut st = status(true);
    let response = Node::Response { prompt_id: "alpha".into(), index: 0 };
    st.pending_questions = vec![PendingQuestion { id: "q-browser".into(), question: "Choose a browser?".into(), origin_tool_call_id: Some("ask".into()), owner: Some(Node::Prompt { id: "alpha".into() }) }];
    let snapshot = agd_proto::StreamSnapshotData { committed_lines: vec![], provisional_buffer: String::new(), status: st, latest_event_id: Some(5), partial_text: None, partial_reasoning: None, transcript: vec![
        T::User { node_id: Some("alpha".into()), reply_to: None, text: "Render the document".into(), source: "user".into(), queue_mode: SubmitQueueMode::StartOrSteer, ts_ms: 0 },
        T::Assistant { node: Some(response.clone()), text: "Checked available browsers".into() },
        T::User { node_id: Some("sub".into()), reply_to: Some(response), text: "Browser-independent work".into(), source: "user".into(), queue_mode: SubmitQueueMode::FollowUp, ts_ms: 1 },
        T::Assistant { node: None, text: "Continuing independent work\n".repeat(40) },
    ] };
    r.app.load_snapshot(&snapshot,r.now);
    r.screen(84,26);
    r.keys("ggji");
    let screen = r.screen(84,26);
    let sticky = |frame: &str| frame.lines().position(|line| line.contains("Choose a browser?")).unwrap();
    let question_row = sticky(&screen);
    assert_eq!(screen.matches("Choose a browser?").count(),1,"{screen}");
    let meter = screen.lines().position(|line| line.contains("Thread tokens")).unwrap();
    assert!(meter < question_row && question_row < 9, "{screen}");
    r.code(KeyCode::PageUp);
    r.code(KeyCode::PageUp);
    let top = r.screen(84,26);
    assert!(top.contains("Browser-independent work") && sticky(&top) == question_row, "{top}");
}

#[test]
fn a_pending_question_leaves_the_draft_and_running_task_alone() {
    let mut r = Rig::insert();
    r.keys("unfinished draft");
    let mut busy = status(false);
    busy.pending_questions.push(agd_proto::PendingQuestion {
        id: "q-1234567890".into(),
        question: "Should I inspect the HTML source?".into(),
        origin_tool_call_id: None,
        owner: None,
    });
    r.app.apply_status(&busy, r.now);
    let screen = r.screen(80, 24);
    assert!(screen.find("Pending question").unwrap() < screen.find("unfinished draft").unwrap());
    assert!(r.app.running && r.app.picker.is_none());
    r.code(KeyCode::F(2));
    r.keys("Use the source");
    assert_eq!(
        r.code(KeyCode::Enter),
        [golem::app::Action::User(
            golem::tui::UserAction::AnswerQuestion {
                id: "q-1234567890".into(),
                answer: "Use the source".into(),
            }
        )]
    );
    assert_eq!(r.app.input.text(), "unfinished draft");
    assert!(r.app.running);
}

#[test]
fn an_idle_node_is_gray_and_selection_colors_its_own_frame() {
    let mut r = Rig::new();
    r.event(1, user_message("Inspect the report"));
    r.event(2, text("Found the page title."));
    r.event(3, finished());
    r.event(4, user_message("Check the next page"));
    r.event(5, text("Receiving text"));
    r.app.apply_status(&status(false), r.now);
    r.screen(80, 36);
    r.keys("ggj");
    let mut term = Terminal::new(TestBackend::new(80, 36)).unwrap();
    term.draw(|f| view::draw(f, &mut r.app, &Theme::new(true, true))).unwrap();
    let buf = term.backend().buffer();
    let top = (0..36).find(|&y| buf[(2, y)].symbol() == "┬" && buf[(5, y)].symbol() == "G").unwrap();
    let bottom = (top+1..36).find(|&y| matches!(buf[(2,y)].symbol(), "╰" | "├")).unwrap();
    for y in top..=bottom {
        for x in 2..80 { assert_eq!(buf[(x,y)].bg, Color::DarkGray, "cell {x},{y}"); }
    }
    assert_ne!(buf[(4,1)].fg, Color::DarkGray);
    let reply = (bottom+1..36).find(|&y| buf[(2,y)].symbol() == "┬" && buf[(5,y)].symbol() == "R").unwrap();
    assert_eq!(buf[(6,reply+1)].fg, Color::Green);
    r.code(KeyCode::Enter);
    let Some(golem::app::Overlay::Node(details)) = &r.app.overlay else { panic!("no properties") };
    assert!(details.iter().any(|s| s.contains("Found the page title.")), "{details:?}");
}

#[test]
fn activity_line_says_what_is_happening() {
    let mut r = Rig::new();
    r.event(1, user_message("q"));
    r.app.apply_status(&status(false), r.now);
    assert!(r.screen(100, 30).contains("Awaiting update"));
    r.event(2, tool_start("t", "bash", "{}"));
    assert!(r.screen(100, 30).contains("Running command"));
    r.event(3, tool_done("t", false, "ok"));
    r.event(4, text("typing"));
    assert!(r.screen(100, 30).contains("Receiving reply"));
    r.app.push_approval(Approval {
        id: "a".into(),
        operation: "run command".into(),
        subject: "x".into(),
        why: "y".into(),
        taint: agd_proto::TaintLevel::TrustedUser,
        answers: Vec::new(),
        guard: false,
    });
    assert!(r.screen(100, 30).contains("Waiting for approval · run command"));
    // Hidden when idle, and `esc to interrupt` only with the capability.
    assert!(!r.screen(100, 30).contains("esc to interrupt"));
    r.app.set_capabilities(vec!["interrupt".into()]);
    assert!(r.screen(100, 30).contains("esc to interrupt"));
    r.event(
        5,
        K::TurnFinished {
            outcome: TurnOutcome::Completed,
        },
    );
    r.app.apply_status(&status(true), r.now);
    let s = r.screen(100, 30);
    assert!(
        !s.contains("Waiting for approval · run command")
            && !s.contains("Receiving reply")
            && !s.contains("esc to interrupt")
    );
}

#[test]
fn normal_activity_keeps_the_surf_search_outcome_until_the_next_action() {
    let mut r = Rig::new();
    r.event(1, user_message("Inspect the report"));
    r.event(2, tool_start("a", "tool_search", r#"{"query":"Surf"}"#));
    assert!(r.screen(80, 24).contains("Looking for tools · Surf"));
    r.event(3, tool_done("a", false, r#"{"query":"Surf","admitted":[],"blocked":[]}"#));
    assert!(r.screen(80, 24).contains("No matching tools · Surf"));

    r.event(4, tool_start("b", "fs_read", r#"{"path":"/tmp/report.html"}"#));
    r.event(5, tool_start("c", "bash", r#"{"command":"cargo test"}"#));
    assert!(r.screen(80, 24).contains("Running tests · cargo test"));
    r.event(6, tool_done("c", false, "ok"));
    assert!(r.screen(80, 24).contains("Reading file · report.html"));
    r.event(7, tool_done("b", false, "ok"));
    assert!(r.screen(80, 24).contains("Read file · report.html"));

    r.event(8, finished());
    r.event(9, user_message("Next task"));
    let screen = r.screen(80, 24);
    assert!(screen.contains("Awaiting update"));
    assert!(!screen.contains("Read file · report.html"));
}

#[test]
fn activity_uses_only_the_relevant_field_of_a_shortened_preview() {
    let mut r = Rig::new();
    r.event(1, user_message("Check the renderer"));
    r.event(2, tool_start("a", "tool_search", r#"{"query":"Surf renderer…"#));
    assert!(r.screen(80, 24).contains("Looking for tools · Surf renderer…"));
    r.event(3, tool_done("a", false, "{}"));
    r.event(4, tool_start("b", "fs_write", r#"{"content":"body of document…"#));
    let screen = r.screen(80, 24);
    assert!(screen.contains("Writing file") && !screen.contains("body of document"));
}

#[test]
fn command_menu_lists_commands_with_summaries_and_marks_the_selection() {
    for (w, h) in SIZES {
        let mut r = Rig::insert();
        r.keys("/");
        let s = r.screen(w, h);
        for needle in ["/approve", "/deny", "/model", "Set active model for turns"] {
            assert!(s.contains(needle), "{needle}:\n{s}");
        }
        assert!(s.contains("▸ /approve"), "best match selected:\n{s}");
        r.code(KeyCode::Tab);
        assert!(r.screen(w, h).contains("▸ /deny"));
        r.keys("zzz");
        assert!(!r.screen(w, h).contains("/approve"), "no match, no menu");
    }
}

#[test]
fn the_menu_hides_commands_the_daemon_lacks() {
    let mut r = Rig::insert();
    r.app.set_capabilities(vec!["subscribe".into()]);
    r.keys("/");
    let s = r.screen(100, 30);
    assert!(
        s.contains("/model") && !s.contains("/mount") && !s.contains("/provider"),
        "{s}"
    );
}

#[test]
fn approval_box_at_both_sizes() {
    for (w, h) in SIZES {
        let mut r = Rig::new();
        r.app.apply_status(&status(false), r.now);
        r.app.push_approval(Approval {
            id: "guard-1".into(),
            operation: "run command".into(),
            subject: "cargo publish".into(),
            why: "the command runs without a sandbox".into(),
            taint: agd_proto::TaintLevel::UntrustedExternal,
            answers: golem::app::sample_answers(),
            guard: true,
        });
        r.keys("ga");
        r.advance(500);
        let s = r.screen(w, h);
        for needle in [
            "╭ Approval needed",
            "run command",
            "cargo publish",
            "why: the command runs without a sandbox",
            "y yes once",
            "a always here",
            "A always everywhere",
            "n no",
            "N never",
            "untrusted external",
        ] {
            assert!(s.contains(needle), "{w}x{h} {needle}:\n{s}");
        }
        assert!(s.contains("1 approval"), "status line count");
    }
}

#[test]
fn secret_entry_shows_only_bullets_and_the_secret_mode_block() {
    for (w, h) in SIZES {
        let mut r = Rig::insert();
        r.keys("/login synthetic");
        r.code(KeyCode::Enter);
        r.keys("hunter2-very-secret");
        let s = r.screen(w, h);
        assert!(s.contains("API key for synthetic:"), "{s}");
        assert_eq!(s.matches('•').count(), 19, "{s}");
        assert!(!s.contains("hunter") && !s.contains("secret"));
        assert!(s.contains("SECRET"));
        assert!(s.contains("enter store the key · esc cancel"));
    }
}

#[test]
fn status_line_in_each_mode_and_its_segments() {
    let mut r = Rig::new();
    r.app.apply_status(&status(true), r.now);
    let last = |s: &str| s.lines().rev().nth(1).unwrap().to_string();
    let line = last(&r.screen(100, 30));
    for needle in [
        "NORMAL",
        "syn:small:text",
        "~/Code/proj",
        "● local",
    ] {
        assert!(line.contains(needle), "{needle}: {line}");
    }
    // A taint badge only when the mind is not trusted.
    assert!(!line.contains("[local]") && !line.contains("[untrusted]"));
    let mut st = status(true);
    st.effective_taint = agd_proto::TaintLevel::UntrustedExternal;
    r.app.apply_status(&st, r.now);
    assert!(last(&r.screen(100, 30)).contains("[untrusted]"));
    // The approval count only when above zero.
    assert!(!last(&r.screen(100, 30)).contains("approval"));
    // Connection states.
    r.app.reconnecting = true;
    assert!(last(&r.screen(100, 30)).contains("reconnecting"));
    r.app.reconnecting = false;
    r.app.notice = Some("hosting is not live yet".into());
    assert!(last(&r.screen(100, 30)).contains("offline: hosting is not live yet"));
    // Narrow: the least important segments go first, the mode and connection stay.
    r.app.notice = None;
    let narrow = last(&r.screen(40, 24));
    assert!(
        narrow.contains("NORMAL") && narrow.contains("● local"),
        "{narrow}"
    );
    assert!(unicode_width::UnicodeWidthStr::width(narrow.as_str()) <= 40);
}

#[test]
fn shared_token_meter_survives_tools_workers_idle_and_refresh() {
    let mut r = Rig::new();
    let meter = |s: String| s.lines().rev().nth(2).unwrap().to_string();
    assert!(meter(r.screen(100, 30)).contains("Total tokens pending"));
    let mut st = status(true);
    st.total_usage = usage(0, 0, 0);
    st.total_billed_usd = 0.0;
    r.app.apply_status(&st, r.now);
    assert!(meter(r.screen(80, 24)).contains("0 in · 0 out"));

    st = status(false);
    st.active_workers = 1;
    st.total_usage.cache_write_tokens = 2000;
    st.kv_cache_hit_pct = st.total_usage.cache_hit_ratio() * 100.0;
    st.total_usage.reasoning_tokens = 100;
    r.app.apply_status(&st, r.now);
    r.event(1, tool_start("t", "bash", r#"{"command":"cargo test"}"#));
    let full = meter(r.screen(80, 24));
    assert!(full.contains("12k in · 250 out · $0.0011 metered · 52% cached"), "{full}");

    // A worker changes the shared ledger without a parent Usage event.
    st.total_usage.output_tokens += 40;
    r.app.apply_status(&st, r.now);
    assert!(meter(r.screen(40, 24)).contains("12k in · 290 out"));
    assert!(meter(r.screen(20, 24)).contains("12k tok"));
    r.event(2, tool_done("t", false, "ok"));
    st.continuum_idle = true;
    st.active_workers = 0;
    r.app.apply_status(&st, r.now);
    let idle = meter(r.screen(80, 24));
    let mut reopened = Rig::new();
    reopened.app.load_snapshot(&agd_proto::StreamSnapshotData {
        committed_lines: vec![],
        provisional_buffer: String::new(),
        status: st,
        latest_event_id: Some(2),
        transcript: vec![],
        partial_text: None,
        partial_reasoning: None,
    }, reopened.now);
    reopened.keys("g?");
    assert_eq!(meter(reopened.screen(80, 24)), idle);
}

#[test]
fn message_line_hints_follow_the_mode_and_errors_are_red_and_expire() {
    let mut r = Rig::new();
    let last = |s: &str| s.lines().last().unwrap().to_string();
    assert_eq!(
        last(&r.screen(100, 30)).trim(),
        "j/k move · w/b words · v visual · y yank · / search · : command · i insert · g? help",
        "golem starts in NORMAL mode"
    );
    r.keys("i");
    assert_eq!(
        last(&r.screen(100, 30)).trim(),
        "? shortcuts · / commands · esc normal mode"
    );
    r.esc();
    assert!(last(&r.screen(100, 30)).contains("j/k move"));
    r.keys("v");
    assert!(
        last(&r.screen(100, 30)).contains("y yank"),
        "VISUAL has its own hint"
    );
    r.esc();
    r.keys("R");
    r.keys(":nope");
    r.code(KeyCode::Enter);
    let s = r.screen(100, 30);
    assert!(
        last(&s).contains("E492: not an editor command: nope"),
        "{}",
        last(&s)
    );
    // The error is drawn in red.
    r.app.now = r.now;
    let theme = Theme::new(true, true);
    let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
    term.draw(|f| view::draw(f, &mut r.app, &theme)).unwrap();
    let cell = &term.backend().buffer()[(2, 29)];
    assert_eq!(cell.fg, Color::Red);
    // Cleared by the next key.
    r.keys("j");
    assert!(!last(&r.screen(100, 30)).contains("E492"));
    // Or after five seconds.
    r.keys(":nope");
    r.code(KeyCode::Enter);
    r.advance(5_001);
    r.app.tick(r.now);
    assert!(!last(&r.screen(100, 30)).contains("E492"));
}

#[test]
fn input_box_grows_to_eight_lines_then_scrolls_and_pastes_keep_newlines() {
    let mut r = Rig::insert();
    r.app.on_paste("l1\nl2\nl3", r.now);
    let s = r.screen(80, 24);
    let boxed: Vec<&str> = s.lines().filter(|l| l.starts_with('│')).collect();
    assert_eq!(boxed.len(), 3, "{s}");
    r.app.on_paste("\nl4\nl5\nl6\nl7\nl8\nl9\nl10\nl11", r.now);
    let s = r.screen(80, 24);
    let boxed: Vec<&str> = s.lines().filter(|l| l.starts_with('│')).collect();
    assert_eq!(boxed.len(), 8, "capped at 8 lines:\n{s}");
    assert!(
        s.contains("l11") && !s.contains("l1 "),
        "scrolled to the cursor:\n{s}"
    );
    // A long line wraps instead of growing sideways.
    let mut r = Rig::insert();
    r.keys(&"word ".repeat(40));
    let s = r.screen(60, 24);
    assert!(s.lines().filter(|l| l.starts_with('│')).count() >= 3, "{s}");
}

#[test]
fn the_cursor_sits_in_the_prompt_and_on_the_command_line() {
    let mut r = Rig::insert();
    r.keys("abc");
    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    r.app.now = r.now;
    term.draw(|f| view::draw(f, &mut r.app, &theme())).unwrap();
    let pos = term.backend_mut().get_cursor_position().unwrap();
    assert_eq!(
        (pos.x, pos.y),
        (1 + 3 + 3, 24 - 5),
        "after the prompt and the text"
    );
    r.esc();
    r.keys(":q");
    term.draw(|f| view::draw(f, &mut r.app, &theme())).unwrap();
    let pos = term.backend_mut().get_cursor_position().unwrap();
    assert_eq!((pos.x, pos.y), (2, 23), "on the message line after ':q'");
}

#[test]
fn narrow_and_tiny_terminals_never_panic() {
    let widths = [0u16, 1, 2, 3, 5, 10, 20, 39, 40, 41, 60];
    let heights = [0u16, 1, 2, 3, 4, 6, 8, 12, 24];
    for &w in &widths {
        for &h in &heights {
            let mut r = Rig::new();
            let _ = r.screen(w, h);
            full_conversation(&mut r);
            let _ = r.screen(w, h);
            r.keys("i/mo");
            let _ = r.screen(w, h);
            r.esc();
            r.app.push_approval(Approval {
                id: "a".into(),
                operation: "run command".into(),
                subject: "x".repeat(300),
                why: "y".into(),
                taint: agd_proto::TaintLevel::LocalRepo,
                answers: golem::app::sample_answers(),
                guard: true,
            });
            r.keys("g?");
            let _ = r.screen(w, h);
            r.keys("q");
            r.keys("i/login synthetic");
            r.code(KeyCode::Enter);
            r.keys("zzzzzzzzzzzzzzzzzzzzzzzzzzzz");
            let _ = r.screen(w, h);
        }
    }
    // Down to 40 columns the full conversation still reads.
    let mut r = Rig::new();
    full_conversation(&mut r);
    let s = r.screen(40, 24);
    assert!(s.contains("INSERT") || s.contains("NORMAL"));
}

#[test]
fn no_color_removes_every_colour_and_ascii_removes_every_fancy_glyph() {
    let draw = |theme: Theme| {
        let mut r = Rig::new();
        full_conversation(&mut r);
        r.app.push_approval(Approval {
            id: "a".into(),
            operation: "run command".into(),
            subject: "ls".into(),
            why: "y".into(),
            taint: agd_proto::TaintLevel::LocalRepo,
            answers: golem::app::sample_answers(),
            guard: true,
        });
        r.app.now = r.now;
        let mut term = Terminal::new(TestBackend::new(100, 40)).unwrap();
        term.draw(|f| view::draw(f, &mut r.app, &theme)).unwrap();
        term.backend().buffer().clone()
    };
    let plain = draw(Theme::new(false, true));
    assert!(
        plain
            .content
            .iter()
            .all(|c| c.fg == Color::Reset && c.bg == Color::Reset),
        "NO_COLOR"
    );
    let colourful = draw(Theme::new(true, true));
    let colours: std::collections::BTreeSet<String> = colourful
        .content
        .iter()
        .filter(|c| c.fg != Color::Reset)
        .map(|c| format!("{:?}", c.fg))
        .collect();
    assert!(colours.len() >= 3, "{colours:?}");
    // Only the 16 named colours: no indexed or RGB values.
    assert!(
        colourful
            .content
            .iter()
            .all(|c| !matches!(c.fg, Color::Rgb(..) | Color::Indexed(_)))
    );
    let ascii = draw(Theme::new(true, false));
    let text: String = ascii.content.iter().map(|c| c.symbol()).collect();
    // The conversation text itself has `·` and `…`; the decoration glyphs are what falls back.
    for glyph in ["●", "╭", "│", "─", "⎿", "✻", "⠋", "▌", "⧗", "⚠"] {
        assert!(!text.contains(glyph), "{glyph} in ASCII mode");
    }
}

#[test]
fn theme_honours_no_color_and_locale() {
    let env = |pairs: &'static [(&'static str, &'static str)]| {
        Theme::from_lookup(move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        })
    };
    assert!(env(&[]).color);
    assert!(!env(&[("NO_COLOR", "1")]).color);
    assert!(
        env(&[("NO_COLOR", "")]).color,
        "an empty NO_COLOR does not count"
    );
    assert_eq!(env(&[("LANG", "en_US.UTF-8")]).glyphs.bullet, "●");
    assert_eq!(env(&[("LANG", "C")]).glyphs.bullet, "*");
    assert_eq!(env(&[("TERM", "linux")]).glyphs.bullet, "*");
    assert_eq!(env(&[("GOLEM_ASCII", "1")]).glyphs.bullet, "*");
}

#[test]
fn a_2000_item_transcript_renders_responsively_at_120x40() {
    let items: Vec<T> = (0..2_000)
        .map(|i| match i % 5 {
            0 => T::User { node_id: None, reply_to: None, text: format!("question {i} about the parser and its tokens"), source: "user".into(), queue_mode: SubmitQueueMode::StartOrSteer, ts_ms: 0 },
            1 => T::Assistant { node: None, text: format!("Answer {i}: the **parser** drops the last token.\n\n- point one\n- point two\n\n```rust\nlet x = {i};\n```\n\nA closing paragraph that is long enough to need wrapping at the width of the terminal.") },
            2 => T::Tool { follows_response: false, tool_call_id: format!("t{i}"), name: "bash".into(), args_preview: Some("{\"command\":\"cargo test\"}".into()), status: ToolStatus::Ok, summary: Some("exit 0".into()) },
            3 => T::Reasoning { text: "thinking about it for a while".into(), duration_ms: 3000 },
            _ => T::TurnEnd { outcome: TurnOutcome::Completed, usage: usage(10, 90, 5), model: "m".into(), duration_ms: 1200 },
        })
        .collect();
    let mut r = Rig::new();
    let snap = agd_proto::StreamSnapshotData {
        committed_lines: vec![],
        provisional_buffer: String::new(),
        status: status(true),
        latest_event_id: Some(1),
        transcript: items,
        partial_text: None,
        partial_reasoning: None,
    };
    r.app.load_snapshot(&snap, r.now);
    let t0 = Instant::now();
    let first = r.screen(120, 40);
    let cold = t0.elapsed();
    assert!(first.contains("question 1995"), "the tail is shown");
    // Later frames come from the wrap cache: scrolling and streaming do not re-wrap everything.
    let t1 = Instant::now();
    for i in 0..30 {
        r.app.on_key(ch('k'), r.now);
        r.event(10_000 + i, text("x"));
        let _ = r.screen(120, 40);
    }
    let warm = t1.elapsed() / 30;
    eprintln!("2000 items: cold frame {cold:?}, warm frame {warm:?}");
    assert!(cold.as_secs_f64() < 10.0, "cold render took {cold:?}");
    assert!(warm.as_secs_f64() < 1.0, "a warm frame took {warm:?}");
    assert!(
        warm < cold,
        "the cache must make later frames cheaper ({warm:?} vs {cold:?})"
    );
    // A resize re-wraps once, still within bounds.
    let t2 = Instant::now();
    let _ = r.screen(100, 30);
    assert!(t2.elapsed().as_secs_f64() < 10.0);
}

// ------------------------------------------------------------------------------ Ctrl-L

/// Rows of the rendered screen above the input box's top border: the transcript area.
fn transcript_rows(screen: &str) -> Vec<String> {
    let rows: Vec<&str> = screen.lines().collect();
    let top = rows
        .iter()
        .rposition(|l| l.trim_start().starts_with('┌') || l.trim_start().starts_with('╭'))
        .expect("input box border");
    rows[..top]
        .iter()
        .filter(|l| !l.trim_start().starts_with('╭') && !l.trim_start().starts_with('╰') && !l.starts_with("├─"))
        .map(|l| l.trim_end().to_string())
        .collect()
}

fn blank_area(screen: &str) -> bool {
    // The activity line (spinner) sits below the transcript and is not part of it.
    transcript_rows(screen)
        .iter()
        .all(|l| l.is_empty() || theme().glyphs.spinner.iter().any(|frame| l.trim_start().starts_with(frame)))
}

fn cleared_rig() -> Rig {
    let mut r = Rig::new();
    r.app.apply_status(&status(true), r.now);
    for i in 0..4 {
        r.event(i * 4 + 1, user_message(&format!("old question {i}")));
        r.event(i * 4 + 2, text(&format!("old answer {i}")));
        r.event(i * 4 + 3, finished());
    }
    r.screen(100, 30);
    r
}

#[test]
fn ctrl_l_clears_the_view_new_output_starts_at_the_top_and_history_is_still_there() {
    let mut r = cleared_rig();
    let before = r.screen(100, 30);
    assert!(before.contains("old answer 3"));
    r.keys("idraft");
    let items_before = r.app.transcript.entries.len();
    let acts = r.press(ctrl('l'));
    assert!(acts.is_empty(), "no request for the daemon");
    assert_eq!(r.app.transcript.entries.len(), items_before);
    let s = r.screen(100, 30);
    assert!(blank_area(&s), "area is blank:\n{s}");
    assert!(s.contains("draft"), "input box intact:\n{s}");
    assert!(s.contains("INSERT"), "status line intact:\n{s}");
    assert!(!s.contains("new output"), "no unseen indicator:\n{s}");
    assert!(!s.contains("Welcome") && !s.contains("welcome"));

    // New output starts at the top and grows downward.
    r.event(100, user_message("fresh question"));
    r.event(101, text("fresh answer"));
    let s = r.screen(100, 30);
    let rows = transcript_rows(&s);
    assert!(rows[0].contains("> fresh question"), "{s}");
    assert!(rows.iter().any(|l| l.contains("fresh answer")), "{s}");
    assert!(!s.contains("old answer"), "{s}");
    assert!(!s.contains("new output"), "{s}");

    // k reveals what was there before; G returns to the cleared view. (Esc with text in the
    // prompt stays in the prompt window: Ctrl-w k goes to the transcript.)
    r.esc();
    r.press(ctrl('w'));
    r.keys("k");
    r.press(ctrl('u'));
    let s = r.screen(100, 30);
    assert!(s.contains("old answer 3"), "{s}");
    assert!(
        !s.contains("new output"),
        "nothing new arrived while scrolled up:\n{s}"
    );
    r.keys("G");
    let s = r.screen(100, 30);
    assert!(!s.contains("old answer"), "{s}");
    assert!(transcript_rows(&s)[0].contains("> fresh question"), "{s}");
    assert!(!s.contains("new output"));
    // gg and then scrolling back down past the clear point also return to it.
    r.keys("gg");
    assert!(r.screen(100, 30).contains("old question 0"));
    r.press(ctrl('d'));
    r.keys("G");

    // Output past the area resumes bottom-following.
    r.event(102, finished());
    for i in 0..40 {
        r.event(200 + i, user_message(&format!("filler {i}")));
        r.event(300 + i, finished());
    }
    let s = r.screen(100, 30);
    assert!(s.contains("filler 39"), "{s}");
    assert!(!s.contains("old answer"), "{s}");
    assert!(r.app.follow);
}

#[test]
fn ctrl_l_again_clears_at_the_new_end_and_works_in_normal_mode() {
    let mut r = cleared_rig();
    r.press(ctrl('l'));
    r.event(100, user_message("second batch"));
    r.event(101, finished());
    let s = r.screen(100, 30);
    assert!(s.contains("second batch"), "{s}");
    r.esc();
    r.press(ctrl('l'));
    let s = r.screen(100, 30);
    assert!(blank_area(&s), "{s}");
    assert!(s.contains("NORMAL"));
    r.press(ctrl('u'));
    let s = r.screen(100, 30);
    assert!(s.contains("second batch"), "{s}");
}

#[test]
fn a_resize_keeps_the_clear_point_on_the_same_boundary() {
    let mut r = Rig::new();
    r.app.apply_status(&status(true), r.now);
    for i in 0..6 {
        r.event(
            i * 4 + 1,
            user_message(&format!("question {i} {}", "long words here ".repeat(8))),
        );
        r.event(
            i * 4 + 2,
            text(&format!("old answer {i} {}", "more words ".repeat(20))),
        );
        r.event(i * 4 + 3, finished());
    }
    r.screen(100, 30);
    r.press(ctrl('l'));
    assert!(blank_area(&r.screen(100, 30)));
    let s = r.screen(60, 30);
    assert!(blank_area(&s), "a resize reveals nothing old:\n{s}");
    r.event(100, user_message("after the resize"));
    let s = r.screen(60, 30);
    assert!(transcript_rows(&s)[0].contains("> after the resize"), "{s}");
    let s = r.screen(100, 30);
    assert!(transcript_rows(&s)[0].contains("> after the resize"), "{s}");
    assert!(!s.contains("old answer"));
}

#[test]
fn a_clear_with_a_reply_streaming_survives_a_resize() {
    let mut r = cleared_rig();
    r.event(100, user_message("q"));
    r.event(101, text(&format!("streaming {}", "words ".repeat(40))));
    r.screen(100, 30);
    r.press(ctrl('l'));
    assert!(blank_area(&r.screen(100, 30)));
    let s = r.screen(60, 30);
    assert!(blank_area(&s), "{s}");
    r.event(102, text(" tail"));
    r.event(103, finished());
    let s = r.screen(60, 30);
    assert!(!s.contains("old answer"), "{s}");
    assert!(!s.contains("streaming"), "{s}");
}

#[test]
fn a_snapshot_reload_keeps_the_clear_point_while_its_item_exists() {
    let mut r = cleared_rig();
    let items = r.app.transcript.daemon_items();
    let snap = |items: Vec<T>| agd_proto::StreamSnapshotData {
        committed_lines: vec![],
        provisional_buffer: String::new(),
        status: status(true),
        latest_event_id: Some(1),
        transcript: items,
        partial_text: None,
        partial_reasoning: None,
    };
    r.press(ctrl('l'));
    r.app.load_snapshot(&snap(items.clone()), r.now);
    let s = r.screen(100, 30);
    assert!(blank_area(&s), "reload keeps the clear point:\n{s}");
    r.esc();
    r.press(ctrl('u'));
    assert!(r.screen(100, 30).contains("old answer 3"));
    // With more items after the point, they show from the top.
    let mut more = items.clone();
    more.push(T::Assistant {
        node: None,
        text: "later reply".into(),
    });
    r.app.load_snapshot(&snap(more), r.now);
    let s = r.screen(100, 30);
    assert!(transcript_rows(&s)[0].contains("later reply"), "{s}");
    // The point's item is gone: the ordinary bottom-following view.
    r.app.load_snapshot(&snap(items[..2].to_vec()), r.now);
    let s = r.screen(100, 30);
    assert!(s.contains("old answer 0"), "{s}");
}
