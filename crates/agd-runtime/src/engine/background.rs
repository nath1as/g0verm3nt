//! Workers owned by one parent turn. The queue lives across model steps and drops with the turn.
use super::*;

tokio::task_local! { pub(super) static CURRENT: Workers; }
tokio::task_local! { static STOP: tokio::sync::watch::Receiver<bool>; }

pub(super) async fn cancelled() {
    if let Ok(mut signal) = STOP.try_with(Clone::clone) {
        let _ = signal.wait_for(|stop| *stop).await;
    } else {
        std::future::pending::<()>().await;
    }
}

#[derive(Clone, Default)]
pub(super) struct Workers(Arc<Mutex<State>>);
#[derive(Default)]
struct State {
    started: bool,
    running: Vec<Job>,
    workspace_gate: Option<Arc<tokio::sync::Mutex<()>>>,
    ready: Vec<Completed>,
    events: Option<mpsc::UnboundedSender<StreamEvent>>,
}
struct Job {
    id: String,
    call_id: String,
    role: AgentRole,
    stop: tokio::sync::watch::Sender<bool>,
    done: tokio::sync::watch::Receiver<bool>,
    handle: tokio::task::JoinHandle<Result<RawToolOutput>>,
    events: Option<mpsc::UnboundedSender<StreamEvent>>,
    consumed: bool,
}
impl Drop for Job {
    fn drop(&mut self) {
        if self.consumed {
            return;
        }
        self.handle.abort();
        if let Some(tx) = &self.events {
            let _ = tx.send(StreamEvent::ToolFinished {
                tool_name: "subagent_spawn".into(), tool_call_id: self.call_id.clone(), is_error: true,
                content: json!({"id": self.id, "error":"Parent turn ended before collecting the worker result."}).to_string(),
            });
        }
    }
}
struct Completed {
    id: String,
    call_id: String,
    raw: RawToolOutput,
}

pub(crate) fn enabled() -> bool {
    CURRENT.try_with(|_| ()).is_ok()
}

pub(crate) fn busy(id: &str) -> bool {
    CURRENT
        .try_with(|w| {
            w.0.lock()
                .unwrap_or_else(|e| e.into_inner())
                .running
                .iter()
                .any(|j| j.id == id)
        })
        .unwrap_or(false)
}

pub(crate) fn launch(
    id: &str,
    call_id: &str,
    role: AgentRole,
    workspace_gate: Option<Arc<tokio::sync::Mutex<()>>>,
    future: EngineFuture<'static, Result<RawToolOutput>>,
) -> RawToolOutput {
    CURRENT.with(|workers| {
        let mut state = workers.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.running.iter().any(|j| j.id == id) {
            return RawToolOutput::err(format!("Worker {id} is already running."));
        }
        state.started = true;
        if workspace_gate.is_some() {
            state.workspace_gate = workspace_gate;
        }
        let events = state.events.clone();
        let (stop, cancelled) = tokio::sync::watch::channel(false);
        let (finished, done) = tokio::sync::watch::channel(false);
        state.running.push(Job {
            id: id.into(),
            call_id: call_id.into(),
            role,
            stop,
            done,
            handle: tokio::spawn(async move {
                let result = STOP.scope(cancelled, future).await;
                finished.send_replace(true);
                result
            }),
            consumed: false,
            events,
        });
        RawToolOutput::ok(json!({"id":id,"status":"running","background":true}).to_string())
    })
}

impl Workers {
    pub(super) fn new(events: Option<mpsc::UnboundedSender<StreamEvent>>) -> Self {
        Self(Arc::new(Mutex::new(State {
            events,
            ..State::default()
        })))
    }
    pub(super) fn started(&self) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).started
    }

    pub(super) fn pending(&self) -> bool {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        !state.ready.is_empty() || !state.running.is_empty()
    }

    pub(super) fn stop(&self) {
        for job in &self.0.lock().unwrap_or_else(|e| e.into_inner()).running {
            job.stop.send_replace(true);
        }
    }

    pub(super) async fn wait_until_done(&self) {
        let signals: Vec<_> = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .running
            .iter()
            .map(|job| job.done.clone())
            .collect();
        for mut signal in signals {
            let _ = signal.wait_for(|done| *done).await;
        }
    }

    async fn collect(&self, select: impl Fn(&Job) -> bool) {
        let jobs: Vec<_> = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .running
            .extract_if(.., |job| select(job))
            .collect();
        for mut job in jobs {
            let output = (&mut job.handle).await;
            job.consumed = true;
            let raw = match output {
                Ok(Ok(out)) => out,
                err => {
                    let reason = match err {
                        Ok(Err(err)) => err.to_string(),
                        Err(err) => err.to_string(),
                        _ => unreachable!(),
                    };
                    RawToolOutput::err(json!({"id":job.id, "error":reason}).to_string())
                        .with_taint(TaintLevel::UntrustedExternal)
                }
            };
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .ready
                .push(Completed {
                    id: job.id.clone(),
                    call_id: job.call_id.clone(),
                    raw,
                });
        }
    }

    pub(super) async fn deliver<B: ContinuumBackend>(
        &self,
        wait: bool,
        backend: &mut B,
        shard: &ShardId,
        exchange: &mut StreamExchange,
        epoch: &mut EpochState,
        dispatcher: &ToolDispatcher,
    ) -> Result<()> {
        self.collect(|j| wait || j.handle.is_finished()).await;
        let (ready, events) = {
            let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
            (std::mem::take(&mut s.ready), s.events.clone())
        };
        for Completed { id, call_id, raw } in ready {
            let full = dispatcher.redactor.redact(&raw.content).text;
            let tool_key = format!("tools/{:020}", epoch.next_tool_log_seq);
            epoch.next_tool_log_seq += 1;
            backend.append(shard, &tool_key, Prop::Raw, full.as_bytes())?;
            let (elided, _) = dispatcher.elide_for_model("subagent_spawn", &raw, &full);
            if let Some(tx) = &events {
                let _ = tx.send(StreamEvent::ToolFinished {
                    tool_name: "subagent_spawn".into(),
                    tool_call_id: call_id.clone(),
                    is_error: raw.is_error,
                    content: elided.content.clone(),
                });
            }
            exchange.taint = exchange.taint.join(raw.taint);
            if let Some(step) = exchange.steps.last_mut() {
                let payload = serde_json::from_str::<Value>(&full).ok();
                let state = match payload.as_ref().and_then(|v| v["status"].as_str()) {
                    Some("blocked") => "is blocked",
                    Some("cancelled") => "was cancelled",
                    _ if raw.is_error => "failed",
                    _ => "finished",
                };
                let detail = payload
                    .and_then(|v| {
                        let mut summary = serde_json::Map::new();
                        for key in [
                            "compact_result",
                            "status",
                            "error",
                            "merged",
                            "changed_files",
                            "preserved_worktree",
                            "questions_for_parent",
                            "outcome",
                        ] {
                            if let Some(value) = v.get(key) {
                                summary.insert(key.to_owned(), value.clone());
                            }
                        }
                        (!summary.is_empty()).then(|| Value::Object(summary).to_string())
                    })
                    .unwrap_or(elided.content);
                let detail = elide_tool_output(&detail, raw.exit_code, &dispatcher.elision).content;
                let id = dispatcher.redactor.redact(&id).text;
                step.post_tool_notices.push(format!(
                    "Background worker {id} {state}. Tool result: {detail}"
                ));
            }
        }
        Ok(())
    }
}

/// Parent writes may run while an isolated coder works. Only a snapshot or a merge holds
/// the same workspace gate. A foreground swarm takes that gate internally, so collect
/// existing jobs first in that case.
pub(super) async fn before_call(
    call: &ToolCall,
) -> (TaintLevel, Option<tokio::sync::OwnedMutexGuard<()>>) {
    let Ok(workers) = CURRENT.try_with(Clone::clone) else {
        return (TaintLevel::TrustedUser, None);
    };
    let gate = workers
        .0
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .workspace_gate
        .clone();
    let guard = if gate.is_none()
        || parallel_group(call).is_some()
        || matches!(
            call.name.as_str(),
            "ask_user" | "task_update" | "tool_search"
        ) {
        None
    } else if call.name == "swarm_run"
        || (call.name == "call_deferred"
            && call.arguments["tool_id"]
                .as_str()
                .is_some_and(|s| s.rsplit(':').next() == Some("swarm_run")))
    {
        workers.collect(|j| j.role == AgentRole::Coder).await;
        None
    } else {
        Some(gate.unwrap().lock_owned().await)
    };
    let s = workers.0.lock().unwrap_or_else(|e| e.into_inner());
    (
        s.ready
            .iter()
            .fold(TaintLevel::TrustedUser, |t, r| t.join(r.raw.taint)),
        guard,
    )
}
