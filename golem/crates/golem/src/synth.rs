//! Local SynthSapience session. Map a private, line-delimited JSON pipe to
//! Golem's normal transcript events. No daemon, hosted credentials or effector.
use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agd_client::{Client, ClientError, ServerMessage, Transport};
use agd_proto::{
    CAPABILITY_TRANSCRIPT_V1, ClientInfo, DaemonStatusSnapshot, Frame, NoticeKind, Request,
    Response, SequencedTurnEvent, StreamSnapshotData, SubmitQueueMode, TaintLevel, TranscriptItem,
    TurnEventKind as Event, TurnOutcome,
};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdout, Command};

use crate::{ConnectFailure, GolemError, Result, TuiArgs};

#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct SynthArgs {
    /// Train isolated student adapters from a four-condition lesson.
    #[arg(long, value_name = "LESSON.json", group = "study")]
    distill: Option<PathBuf>,
    /// Have the student propose the four conditions for a yes/no question.
    #[arg(long, value_name = "QUESTION", group = "study")]
    distill_question: Option<String>,
    /// Use the saved adaptive student on one of its sixteen settings.
    #[arg(long, value_name = "ROW", group = "study", value_parser = clap::value_parser!(u8).range(0..16))]
    apply_distilled: Option<u8>,
    /// Allow reading a specific folder. No files are shared by default.
    #[arg(long, value_name = "DIR")]
    files: Option<PathBuf>,
    /// Journal directory, defaults to agi-model/state/chat.
    #[arg(long, value_name = "DIR")]
    state: Option<PathBuf>,
    /// Local vocabulary scope.
    #[arg(long, default_value = "local")]
    scope: String,
    /// Disable public searches and Wikipedia.
    #[arg(long)]
    offline: bool,
    /// Do not acquire new definitions.
    #[arg(long)]
    no_learn: bool,
    /// Send one message, print the reply and exit.
    #[arg(long, value_name = "TEXT")]
    prompt: Option<String>,
}

impl SynthArgs {
    fn installation_root() -> Result<Option<PathBuf>> {
        let exe = std::env::current_exe()?;
        Ok(exe
            .ancestors()
            .find(|p| p.ends_with("golem/target"))
            .and_then(|p| p.parent()?.parent())
            .map(|p| p.join("agi-model")))
    }

    fn learner_program() -> Result<PathBuf> {
        // Resolve relative to the installed binary, never the caller's workspace.
        let root = Self::installation_root()?;
        std::env::var_os("GOLEM_SYNTH_BIN")
            .map(PathBuf::from)
            .or_else(|| root.as_ref().map(|p| p.join("target/release/talk")))
            .filter(|p| p.is_absolute() && p.is_file())
            .ok_or_else(|| {
                GolemError::InvalidArgument(
                    "Build agi-model's release talk binary or set GOLEM_SYNTH_BIN to its absolute path"
                        .into(),
                )
            })
    }

    fn command(&self) -> Result<Command> {
        let program = Self::learner_program()?;
        let root = Self::installation_root()?;
        let state = self
            .state
            .clone()
            .or_else(|| root.map(|p| p.join("state/chat")))
            .ok_or_else(|| {
                GolemError::InvalidArgument("Specify --state DIR for this installation".into())
            })?;
        let mut cmd = Command::new(program);
        cmd.arg("--golem")
            .arg("--state")
            .arg(state)
            .arg("--scope")
            .arg(&self.scope);
        if let Some(dir) = &self.files {
            cmd.arg("--files").arg(dir);
        }
        if self.no_learn {
            cmd.arg("--no-learn");
        }
        if self.offline {
            cmd.arg("--offline");
        }
        Ok(cmd)
    }

    fn distill_command(&self, program: PathBuf) -> Result<Command> {
        let state = self.state.as_ref().ok_or_else(|| {
            GolemError::InvalidArgument("Specify --state DIR for the local student.".into())
        })?;
        if self.prompt.is_some() || self.files.is_some() || self.no_learn {
            return Err(GolemError::InvalidArgument(
                "--distill cannot be combined with --prompt, --files or --no-learn".into(),
            ));
        }
        if self.scope != "local" {
            return Err(GolemError::InvalidArgument(
                "--distill uses its own directory. Remove --scope.".into(),
            ));
        }
        let mut cmd = Command::new(program);
        if let Some(row) = self.apply_distilled {
            cmd.arg("--apply-distilled").arg(state).arg(row.to_string());
        } else {
            if let Some(question) = &self.distill_question {
                cmd.arg("--distill-question").arg(question);
            } else if let Some(lesson) = &self.distill {
                cmd.arg("--distill").arg(lesson);
            } else {
                return Err(GolemError::InvalidArgument("Missing lesson.".into()));
            }
            cmd.arg("--state").arg(state);
        }
        Ok(cmd)
    }
}

struct Session {
    child: Child,
    output: Lines<BufReader<ChildStdout>>,
    pending: VecDeque<Frame>,
    sequence: u64,
    busy: bool,
    greeting: String,
}

impl Session {
    async fn start(mut cmd: Command, offline: bool) -> Result<Self> {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
        let line = tokio::time::timeout(Duration::from_secs(30), output.next_line())
            .await
            .map_err(|_| GolemError::DaemonProtocol("SynthSapience startup timed out".into()))??
            .ok_or_else(|| {
                GolemError::DaemonProtocol("SynthSapience exited before startup".into())
            })?;
        let data: Value = serde_json::from_str(&line)?;
        if data["ready"] != 1 {
            return Err(GolemError::DaemonReturned(
                data["error"]
                    .as_str()
                    .unwrap_or("Incompatible SynthSapience binary")
                    .into(),
            ));
        }
        let access = if offline {
            "offline"
        } else {
            "public search enabled"
        };
        let terms = data["terms"]
            .as_u64()
            .ok_or_else(|| GolemError::DaemonProtocol("Missing term count".into()))?;
        let unit = if terms == 1 { "term" } else { "terms" };
        let greeting = format!("SynthSapience · local · {terms} {unit} · {access}");
        Ok(Self {
            child,
            output,
            pending: VecDeque::new(),
            sequence: 0,
            busy: false,
            greeting,
        })
    }
    fn status(&self) -> DaemonStatusSnapshot {
        DaemonStatusSnapshot {
            active_model: "SynthSapience".into(),
            continuum_idle: !self.busy,
            effective_taint: TaintLevel::UntrustedExternal,
            kv_cache_hit_pct: 0.,
            total_billed_usd: 0.,
            total_usage: Default::default(),
            llm_calls: 0,
            active_workers: 0,
            worker_activity: vec![],
            recent_workers: vec![],
            tasks: vec![],
            pending_questions: vec![],
            pending_approvals: vec![],
            queued_steers: 0,
            queued_follow_ups: 0,
            shards: vec![],
            intentions_count: 0,
            sleep_triggers: 0,
        }
    }
    fn snapshot(&self) -> StreamSnapshotData {
        StreamSnapshotData {
            committed_lines: vec![],
            provisional_buffer: String::new(),
            status: self.status(),
            latest_event_id: Some(self.sequence),
            partial_text: None,
            partial_reasoning: None,
            transcript: vec![TranscriptItem::Notice {
                kind: NoticeKind::Info,
                text: self.greeting.clone(),
            }],
        }
    }
    fn event(&mut self, kind: Event) {
        self.sequence += 1;
        let id = self.sequence;
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        self.pending.push_back(Frame::Evt {
            id,
            body: SequencedTurnEvent {
                event_id: id,
                timestamp_ms,
                kind,
            },
        });
    }
    async fn close(&mut self) {
        drop(self.child.stdin.take());
        // EOF lets the learner release its journal and local model normally.
        let _ = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // A busy learner may still have llama-server or curl running. This
        // process group was created solely for this private session.
        if let Some(id) = self.child.id() {
            let _ = std::process::Command::new("/usr/bin/kill")
                .args(["-TERM", "--", &format!("-{id}")])
                .stderr(Stdio::null())
                .status();
        }
    }
}

impl Transport for Session {
    async fn send(&mut self, frame: Frame) -> agd_client::Result<()> {
        let Frame::Req { id, body } = frame else {
            return Err(ClientError::Protocol("Expected a local request".into()));
        };
        let ack = Response::Ack {
            accepted: true,
            detail: None,
        };
        let response = match body {
            Request::Hello {
                protocol_version, ..
            } => Response::Welcome {
                protocol_version,
                server_version: env!("CARGO_PKG_VERSION").into(),
                capabilities: vec![CAPABILITY_TRANSCRIPT_V1.into()],
                continuum_id: "synth".into(),
                latest_event_id: Some(self.sequence),
            },
            Request::Subscribe { .. } => Response::Subscribed {
                events: vec![],
                latest_event_id: Some(self.sequence),
                gap_detected: false,
                snapshot: Some(self.snapshot()),
            },
            Request::StreamSnapshot => Response::StreamSnapshot(self.snapshot()),
            Request::Status => Response::Status(self.status()),
            Request::ClientDetach => {
                self.close().await;
                ack
            }
            Request::SubmitPrompt { message, mode, .. } => {
                if self.busy || message.trim().is_empty() || message.chars().count() > 2500 {
                    Response::Error {
                        code: "invalid_turn".into(),
                        message: if self.busy {
                            "SynthSapience is still answering. Send this when the current turn finishes.".into()
                        } else {
                            "Send between 1 and 2500 characters.".into()
                        },
                    }
                } else {
                    let mut line = serde_json::to_vec(&message)?;
                    line.push(b'\n');
                    self.child
                        .stdin
                        .as_mut()
                        .ok_or(ClientError::ConnectionClosed)?
                        .write_all(&line)
                        .await?;
                    self.busy = true;
                    self.event(Event::TurnStarted {
                        exchange_seq: self.sequence + 1,
                    });
                    self.event(Event::UserMessage {
                        node_id: None,
                        reply_to: None,
                        text: message,
                        source: "user".into(),
                        queue_mode: mode,
                    });
                    ack
                }
            }
            _ => Response::Error {
                code: "unsupported".into(),
                message: "Unavailable in local SynthSapience chat.".into(),
            },
        };
        self.pending.push_front(Frame::Res { id, body: response });
        Ok(())
    }

    async fn recv(&mut self) -> agd_client::Result<Option<Frame>> {
        if let Some(frame) = self.pending.pop_front() {
            return Ok(Some(frame));
        }
        // Lines::next_line retains a partial response if the TUI handles
        // a key or redraws its spinner before the rest of the line arrives.
        let Some(line) = self.output.next_line().await? else {
            return Ok(None);
        };
        let packet: Value = serde_json::from_str(&line)?;
        let (text, outcome) = if let Some(error) = packet["error"].as_str() {
            (
                error,
                TurnOutcome::BlockedByStop {
                    reason: error.into(),
                },
            )
        } else {
            (
                packet["text"]
                    .as_str()
                    .ok_or_else(|| ClientError::Protocol("Missing SynthSapience reply".into()))?,
                TurnOutcome::Completed,
            )
        };
        self.busy = false;
        self.event(Event::TextDelta {
            text: text.to_owned(),
        });
        self.event(Event::TurnFinished { outcome });
        Ok(self.pending.pop_front())
    }
}

struct Exited;
impl ConnectFailure for Exited {
    fn retryable(&self) -> bool {
        false
    }
    fn message(&self) -> Option<String> {
        Some("SynthSapience exited. Restart golem synth to reconnect.".into())
    }
}

pub async fn run(tui: TuiArgs, args: SynthArgs) -> Result<()> {
    if tui.hosted || tui.socket.is_some() {
        return Err(GolemError::InvalidArgument(
            "SynthSapience uses a private local process. Remove --hosted and --socket.".into(),
        ));
    }
    if args.distill.is_some() || args.distill_question.is_some() || args.apply_distilled.is_some() {
        let program = SynthArgs::learner_program()?;
        let status = args.distill_command(program)?.status().await?;
        return if status.success() {
            Ok(())
        } else {
            Err(GolemError::DaemonReturned(format!(
                "SynthSapience distillation failed with {status}"
            )))
        };
    }
    let session = Session::start(args.command()?, args.offline).await?;
    let (mut client, welcome) =
        Client::connect(session, ClientInfo::new("golem", env!("CARGO_PKG_VERSION")))
            .await
            .map_err(crate::map_client_error)?;
    let conn = crate::conn_info("SynthSapience".into(), "synth", Some(&tui));
    if let Some(text) = args.prompt {
        client
            .subscribe(None)
            .await
            .map_err(crate::map_client_error)?;
        client
            .submit_prompt("tui", SubmitQueueMode::StartOrSteer, text, None)
            .await
            .map_err(crate::map_client_error)?;
        while let Some(ServerMessage::Event(ev)) =
            client.next_event().await.map_err(crate::map_client_error)?
        {
            match ev.kind {
                Event::TextDelta { text } => println!("{text}"),
                Event::TurnFinished { outcome } => {
                    client
                        .client_detach()
                        .await
                        .map_err(crate::map_client_error)?;
                    return if outcome == TurnOutcome::Completed {
                        Ok(())
                    } else {
                        Err(GolemError::DaemonReturned(
                            "SynthSapience could not complete the turn".into(),
                        ))
                    };
                }
                _ => {}
            }
        }
        return Err(GolemError::DaemonProtocol(
            "SynthSapience exited before answering".into(),
        ));
    }
    if crate::one_shot(&tui) {
        let result = crate::write_once(&mut client, &welcome, conn, &tui).await;
        client
            .client_detach()
            .await
            .map_err(crate::map_client_error)?;
        return result;
    }
    crate::drive(client, welcome, &tui, conn, false, || async { Err(Exited) }).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn stub(script: &str) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script]);
        cmd
    }

    #[tokio::test]
    async fn private_session_maps_two_turns_to_a_single_transcript() {
        let session = Session::start(
            stub(
                r#"printf '%s\n' '{"ready":1,"terms":3}'
            IFS= read -r msg || exit 1
            [ "$msg" = '"ask\nagain"' ] || exit 2
            printf '%s\n' '{"text":"what do you mean?"}'
            IFS= read -r msg || exit 1
            printf '%s\n' '{"error":"no sources"}'
            cat >/dev/null"#,
            ),
            true,
        )
        .await
        .unwrap();
        let (mut client, welcome) = Client::connect(session, ClientInfo::new("test", "1"))
            .await
            .unwrap();
        assert_eq!(welcome.capabilities, [CAPABILITY_TRANSCRIPT_V1]);
        let sub = client.subscribe(None).await.unwrap();
        let snapshot = sub.snapshot.unwrap();
        assert!(
            matches!(&snapshot.transcript[0],TranscriptItem::Notice{text,..} if text.contains("3 terms") && text.contains("offline"))
        );
        let mut id = 0;
        for (msg, expected, success) in [
            ("ask\nagain", "what do you mean?", true),
            ("next", "no sources", false),
        ] {
            client
                .submit_prompt("tui", SubmitQueueMode::StartOrSteer, msg, None)
                .await
                .unwrap();
            assert!(
                client
                    .submit_prompt("tui", SubmitQueueMode::Steer, "busy", None)
                    .await
                    .is_err()
            );
            for phase in 0..4 {
                let Some(ServerMessage::Event(ev)) = client.next_event().await.unwrap() else {
                    panic!()
                };
                id += 1;
                assert_eq!(ev.event_id, id);
                match (phase, ev.kind) {
                    (0, Event::TurnStarted { .. }) => {}
                    (1, Event::UserMessage { text, .. }) => assert_eq!(text, msg),
                    (2, Event::TextDelta { text }) => assert_eq!(text, expected),
                    (3, Event::TurnFinished { outcome }) => {
                        assert_eq!(outcome == TurnOutcome::Completed, success)
                    }
                    unexpected => panic!("{unexpected:?}"),
                }
            }
        }
        client.client_detach().await.unwrap();
        assert!(client.transport().child.id().is_none());
    }

    #[tokio::test]
    async fn startup_error_is_visible_and_never_uses_another_backend() {
        let result = Session::start(stub(r#"echo '{"error":"journal locked"}'"#), false).await;
        assert!(matches!(result,Err(GolemError::DaemonReturned(s)) if s=="journal locked"));
        let cli = crate::cli::Cli::parse_from(["golem", "--hosted", "synth"]);
        assert!(matches!(
            crate::cli::dispatch(cli).await,
            Err(GolemError::InvalidArgument(_))
        ));
    }

    #[test]
    fn distill_forwards_only_lesson_and_explicit_state() {
        let args = SynthArgs {
            distill_question: None,
            apply_distilled: None,
            distill: Some("lesson.json".into()),
            files: None,
            state: Some("out-state".into()),
            scope: "local".into(),
            offline: true,
            no_learn: false,
            prompt: None,
        };
        let cmd = args.distill_command("/opt/talk".into()).unwrap();
        let forwarded: Vec<_> = cmd.as_std().get_args().collect();
        assert_eq!(
            forwarded,
            ["--distill", "lesson.json", "--state", "out-state"]
        );
        assert_eq!(cmd.as_std().get_program(), "/opt/talk");
        let question = SynthArgs {
            distill: None,
            distill_question: Some("Is it on?".into()),
            ..args.clone()
        };
        let cmd = question.distill_command("/opt/talk".into()).unwrap();
        assert_eq!(
            cmd.as_std().get_args().collect::<Vec<_>>(),
            ["--distill-question", "Is it on?", "--state", "out-state"]
        );
        let replay = SynthArgs {
            distill: None,
            apply_distilled: Some(12),
            ..args
        };
        let cmd = replay.distill_command("/opt/talk".into()).unwrap();
        assert_eq!(
            cmd.as_std().get_args().collect::<Vec<_>>(),
            ["--apply-distilled", "out-state", "12"]
        );
    }

    #[test]
    fn distill_rejects_missing_state_and_incompatible_options() {
        let base = SynthArgs {
            distill_question: None,
            apply_distilled: None,
            distill: Some("lesson.json".into()),
            files: None,
            state: None,
            scope: "local".into(),
            offline: false,
            no_learn: false,
            prompt: None,
        };
        assert!(matches!(
            base.distill_command("/opt/talk".into()),
            Err(GolemError::InvalidArgument(_))
        ));
        for args in [
            SynthArgs {
                state: Some("state".into()),
                prompt: Some("hello".into()),
                ..base.clone()
            },
            SynthArgs {
                state: Some("state".into()),
                files: Some("files".into()),
                ..base.clone()
            },
            SynthArgs {
                state: Some("state".into()),
                no_learn: true,
                ..base.clone()
            },
            SynthArgs {
                state: Some("state".into()),
                scope: "global".into(),
                ..base.clone()
            },
        ] {
            assert!(matches!(
                args.distill_command("/opt/talk".into()),
                Err(GolemError::InvalidArgument(_))
            ));
        }
    }
}
