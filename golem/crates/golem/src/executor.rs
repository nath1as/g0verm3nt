//! The executor: answers the server's `effect` requests, always through the permission engine.
//!
//! Module structure is the enforcement: the only handle to the hands is the private `backend`
//! of [`Executor`], and the only call to it is in `Executor::handle_with_secrets`, reached after
//! a [`Decision`] of the [`Engine`] (`decide` -> `prepare` -> `run`). There is no other public
//! way to execute. A `Deny` is returned to the server and nothing runs; an `Ask` goes to the
//! user and the engine turns the answer into the next decision.
//!
//! Operations run concurrently (one task per `sreq`, see [`EffectLink`]); a `Cancel` reaches a
//! running operation by id, and dropping the link kills everything still running.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use agd_permissions::{Answer, Decision, Engine, Operation};
use agd_proto::effect::{EffectErrorCode, EffectRequest, EffectResponse, FileContent, HostInfo};
use agd_proto::{ActionCategory, CresBody, SreqBody, unsupported_cres_body};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;

use crate::perms::Perms;
pub use agd_permissions::{Hands as Backend, Question};

pub(crate) type BoxFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The user's answer to a question of the engine: the five answers it can offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptAnswer {
    /// Yes, this once.
    Once,
    /// Yes, and always here (a rule for this folder).
    Here,
    /// Yes, and always everywhere (a system rule).
    Everywhere,
    No,
    /// No, and never (a deny rule).
    Never,
    /// There is nobody to ask (no terminal): treated as a denial.
    Unavailable,
}

impl PromptAnswer {
    fn engine_answer(self) -> Option<Answer> {
        match self {
            PromptAnswer::Once => Some(Answer::YesOnce),
            PromptAnswer::Here => Some(Answer::AlwaysHere),
            PromptAnswer::Everywhere => Some(Answer::AlwaysEverywhere),
            PromptAnswer::No => Some(Answer::No),
            PromptAnswer::Never => Some(Answer::Never),
            PromptAnswer::Unavailable => None,
        }
    }
}

/// Asks the user a [`Question`].
pub trait Prompter: Send + Sync {
    fn ask<'a>(&'a self, op_id: u64, question: Question) -> BoxFuture<'a, PromptAnswer>;
}

/// The prompter when there is no terminal (`--once`): every `Ask` becomes a denial.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoTerminal;

impl Prompter for NoTerminal {
    fn ask<'a>(&'a self, _op_id: u64, _question: Question) -> BoxFuture<'a, PromptAnswer> {
        Box::pin(async { PromptAnswer::Unavailable })
    }
}

/// Engine plus hands.
pub struct Executor {
    backend: Arc<dyn Backend>,
    host: HostInfo,
    engine: Arc<Mutex<Engine>>,
    prompter: Arc<dyn Prompter>,
    inflight: Mutex<HashMap<u64, watch::Sender<bool>>>,
    notice_tx: mpsc::UnboundedSender<String>,
    notice_rx: Mutex<Option<mpsc::UnboundedReceiver<String>>>,
}

/// Removes an op from the in-flight table when its `handle` future ends or is dropped, and drops
/// the questions the engine still holds for it.
struct Inflight<'a> {
    exec: &'a Executor,
    op_id: u64,
}

impl Drop for Inflight<'_> {
    fn drop(&mut self) {
        lock(&self.exec.inflight).remove(&self.op_id);
        lock(&self.exec.engine).cancel_owner(self.op_id);
    }
}

fn error(code: EffectErrorCode, message: impl Into<String>) -> EffectResponse {
    EffectResponse::Error {
        code,
        message: message.into(),
    }
}

impl Executor {
    /// An executor over the real host and engine of `perms`.
    pub fn with_perms(perms: &Perms, prompter: Arc<dyn Prompter>) -> Self {
        Self::new(
            perms.host().clone(),
            perms.host().info().clone(),
            Arc::clone(perms.engine()),
            prompter,
        )
    }

    /// Full constructor; tests pass a counting `backend`.
    pub fn new(
        backend: Arc<dyn Backend>,
        host: HostInfo,
        engine: Arc<Mutex<Engine>>,
        prompter: Arc<dyn Prompter>,
    ) -> Self {
        let (notice_tx, notice_rx) = mpsc::unbounded_channel();
        Self {
            backend,
            host,
            engine,
            prompter,
            inflight: Mutex::new(HashMap::new()),
            notice_tx,
            notice_rx: Mutex::new(Some(notice_rx)),
        }
    }

    /// golem's own description of the machine, sent in `EffectorAttach`.
    pub fn host_info(&self) -> &HostInfo {
        &self.host
    }

    /// The engine this executor decides with (shared with the interface).
    pub fn engine(&self) -> &Arc<Mutex<Engine>> {
        &self.engine
    }

    /// Records an approval golem sent with the category and target it displayed.
    pub fn remember_approval(&self, id: &str, category: ActionCategory, target: &str) {
        lock(&self.engine).remember_approval(id, category, target);
    }

    /// Cancels every running operation (the connection to the server is gone).
    pub fn abort_all(&self) {
        for tx in lock(&self.inflight).values() {
            let _ = tx.send(true);
        }
    }

    /// Answers one operation: engine, then (maybe) the hands.
    pub async fn handle(&self, op_id: u64, req: EffectRequest) -> EffectResponse {
        self.handle_with_secrets(op_id, req, Vec::new()).await
    }

    /// [`Executor::handle`] for a command that wants secrets (by name) as environment
    /// variables. The effect request does not carry secret names yet (the daemon side comes
    /// later); this is the path they will take: the engine asks about each secret, the plan
    /// injects the allowed ones and the output is scrubbed.
    pub async fn handle_with_secrets(
        &self,
        op_id: u64,
        req: EffectRequest,
        secrets: Vec<String>,
    ) -> EffectResponse {
        if let EffectRequest::Cancel { op_id: target } = &req {
            if let Some(tx) = lock(&self.inflight).get(target) {
                let _ = tx.send(true);
            }
            lock(&self.engine).cancel_owner(*target);
            return EffectResponse::Cancelled;
        }
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        lock(&self.inflight).insert(op_id, cancel_tx);
        let _registered = Inflight { exec: self, op_id };

        let op = Operation::from_request(&req).with_secrets(secrets);
        let cancelled = cancelled_response(&req);
        let mut decision = lock(&self.engine).decide_op_for(op_id, &op);
        loop {
            match decision {
                Decision::Deny(denied) => {
                    return error(EffectErrorCode::DeniedByGuard, denied.reason);
                }
                Decision::Allow(allowed) => {
                    let prepared = lock(&self.engine).prepare(&req, &allowed);
                    return tokio::select! {
                        resp = self.run_allowed(op_id, prepared) => resp,
                        () = wait_cancelled(&mut cancel_rx) => cancelled,
                    };
                }
                Decision::Ask(question) => {
                    let answer = tokio::select! {
                        a = self.prompter.ask(op_id, question.clone()) => a,
                        () = wait_cancelled(&mut cancel_rx) => return cancelled,
                    };
                    let Some(engine_answer) = answer.engine_answer() else {
                        lock(&self.engine).forget_question(question.id);
                        return error(
                            EffectErrorCode::DeniedByGuard,
                            format!(
                                "refused: would need to ask the user to {}, but there is no terminal ({})",
                                question.operation, question.why
                            ),
                        );
                    };
                    let applied = lock(&self.engine).apply_answer(question.id, engine_answer);
                    match applied {
                        Err(e) => return error(EffectErrorCode::DeniedByGuard, e.to_string()),
                        Ok((change, next)) => {
                            if let Some(change) = change {
                                let _ = self.notice_tx.send(change.summary);
                            }
                            if matches!(answer, PromptAnswer::No | PromptAnswer::Never) {
                                return error(
                                    EffectErrorCode::DeniedByUser,
                                    format!("the user declined to {}", question.operation),
                                );
                            }
                            decision = next;
                        }
                    }
                }
            }
        }
    }

    /// The only call to the backend. Private: reachable solely from
    /// [`Self::handle_with_secrets`] after an engine decision.
    async fn run_allowed(&self, op_id: u64, prepared: agd_permissions::Prepared) -> EffectResponse {
        prepared.run_on(&*self.backend, op_id).await
    }
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

fn cancelled_response(req: &EffectRequest) -> EffectResponse {
    match req {
        EffectRequest::Exec { .. } => EffectResponse::Exec {
            exit_code: None,
            stdout: FileContent::Utf8(String::new()),
            stderr: FileContent::Utf8(String::new()),
            truncated: false,
            timed_out: false,
            cancelled: true,
            pgid: None,
        },
        _ => EffectResponse::Cancelled,
    }
}

// ============================================================================
// Link to the connection
// ============================================================================

/// A question waiting for the user, handed to the session loop.
pub struct PendingPrompt {
    pub op_id: u64,
    pub question: Question,
    pub reply: oneshot::Sender<PromptAnswer>,
}

/// A [`Prompter`] that forwards questions to the session loop.
pub struct ChannelPrompter {
    tx: mpsc::UnboundedSender<PendingPrompt>,
}

impl Prompter for ChannelPrompter {
    fn ask<'a>(&'a self, op_id: u64, question: Question) -> BoxFuture<'a, PromptAnswer> {
        Box::pin(async move {
            let (reply, rx) = oneshot::channel();
            if self
                .tx
                .send(PendingPrompt {
                    op_id,
                    question,
                    reply,
                })
                .is_err()
            {
                return PromptAnswer::Unavailable;
            }
            rx.await.unwrap_or(PromptAnswer::No)
        })
    }
}

/// What an [`EffectLink`] hands the session loop.
pub enum EffectEvent {
    /// A finished operation: `(sreq id, cres body)`.
    Result(u64, serde_json::Value),
    /// A question for the user.
    Prompt(PendingPrompt),
    /// Something to tell the user (a rule an answer created).
    Notice(String),
}

/// Connects an [`Executor`] to a session: `sreq`s go in, `cres` bodies and user questions come
/// out. Dropping the link (or [`EffectLink::abort`]) kills every running operation.
pub struct EffectLink {
    executor: Arc<Executor>,
    tasks: JoinSet<()>,
    results_tx: mpsc::UnboundedSender<(u64, serde_json::Value)>,
    results_rx: mpsc::UnboundedReceiver<(u64, serde_json::Value)>,
    prompts_rx: mpsc::UnboundedReceiver<PendingPrompt>,
    notices_rx: Option<mpsc::UnboundedReceiver<String>>,
    /// Questions shown to the user and not yet answered, by Now-lane id.
    waiting: HashMap<String, oneshot::Sender<PromptAnswer>>,
    prompts_closed: bool,
}

/// Now-lane id of the guard question for operation `op_id`.
pub fn prompt_id(op_id: u64) -> String {
    format!("guard-{op_id}")
}

impl EffectLink {
    /// Builds the link and its executor over `perms`; questions are routed to
    /// [`Self::next_event`].
    pub fn start(perms: &Perms) -> Self {
        let (ptx, prompts_rx) = mpsc::unbounded_channel();
        let prompter = Arc::new(ChannelPrompter { tx: ptx });
        Self::with_executor(Arc::new(Executor::with_perms(perms, prompter)), prompts_rx)
    }

    /// Wraps an existing executor whose prompter feeds `prompts_rx` (tests).
    pub fn with_executor(
        executor: Arc<Executor>,
        prompts_rx: mpsc::UnboundedReceiver<PendingPrompt>,
    ) -> Self {
        let (results_tx, results_rx) = mpsc::unbounded_channel();
        let notices_rx = lock(&executor.notice_rx).take();
        Self {
            executor,
            notices_rx,
            tasks: JoinSet::new(),
            results_tx,
            results_rx,
            prompts_rx,
            waiting: HashMap::new(),
            prompts_closed: false,
        }
    }

    /// Remembers that `prompt` is on screen under [`prompt_id`]; returns its Now-lane id.
    pub fn show_prompt(&mut self, prompt: PendingPrompt) -> (String, Question) {
        let id = prompt_id(prompt.op_id);
        self.waiting.insert(id.clone(), prompt.reply);
        (id, prompt.question)
    }

    /// Delivers the user's answer; `false` when `id` is not a guard question.
    pub fn answer_prompt(&mut self, id: &str, answer: PromptAnswer) -> bool {
        match self.waiting.remove(id) {
            Some(reply) => {
                let _ = reply.send(answer);
                true
            }
            None => false,
        }
    }

    /// Ids of questions whose operation ended (cancelled) before the user answered.
    pub fn take_stale_prompts(&mut self) -> Vec<String> {
        let stale: Vec<String> = self
            .waiting
            .iter()
            .filter(|(_, tx)| tx.is_closed())
            .map(|(id, _)| id.clone())
            .collect();
        for id in &stale {
            self.waiting.remove(id);
        }
        stale
    }

    pub fn executor(&self) -> &Arc<Executor> {
        &self.executor
    }

    /// Starts handling one `sreq` concurrently. Never blocks.
    pub fn on_sreq(&mut self, id: u64, body: serde_json::Value) {
        let op = match serde_json::from_value::<SreqBody>(body) {
            Ok(SreqBody::Effect { op }) => op,
            Err(_) => {
                let _ = self
                    .results_tx
                    .send((id, unsupported_cres_body("unknown server request")));
                return;
            }
        };
        let exec = Arc::clone(&self.executor);
        let tx = self.results_tx.clone();
        self.tasks.spawn(async move {
            let result = exec.handle(id, op).await;
            let _ = tx.send((id, CresBody::Effect { result }.to_value()));
        });
        // Reap finished tasks so the set does not grow without bound.
        while self.tasks.try_join_next().is_some() {}
    }

    /// Next finished operation or question for the user. Cancel-safe.
    pub async fn next_event(&mut self) -> Option<EffectEvent> {
        loop {
            tokio::select! {
                r = self.results_rx.recv() => {
                    return r.map(|(id, body)| EffectEvent::Result(id, body));
                }
                p = self.prompts_rx.recv(), if !self.prompts_closed => match p {
                    Some(p) => return Some(EffectEvent::Prompt(p)),
                    None => self.prompts_closed = true,
                },
                n = recv_notice(&mut self.notices_rx) => {
                    if let Some(n) = n {
                        return Some(EffectEvent::Notice(n));
                    }
                }
            }
        }
    }

    /// The connection is gone: kill everything still running and drop unsent results.
    pub fn abort(&mut self) {
        self.executor.abort_all();
        self.tasks.abort_all();
        while self.results_rx.try_recv().is_ok() {}
        self.waiting.clear();
    }
}

async fn recv_notice(rx: &mut Option<mpsc::UnboundedReceiver<String>>) -> Option<String> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Serves effects over `client` until the connection ends: every `sreq` goes to `link`
/// (concurrently) and every finished operation is answered with a `cres`. Questions for the user
/// are not shown anywhere here: their reply channel is dropped, which the executor treats as a
/// denial (use [`EffectLink::next_event`] directly to show them). Ends with `Ok(())` when the
/// server closed the connection; running operations are killed when `link` is dropped or
/// [`EffectLink::abort`]ed.
pub async fn serve_effects<T: agd_client::Transport>(
    client: &mut agd_client::Client<T>,
    link: &mut EffectLink,
) -> Result<(), agd_client::ClientError> {
    client.set_handle_server_requests(true);
    loop {
        tokio::select! {
            msg = client.next_event() => match msg? {
                None => return Ok(()),
                Some(agd_client::ServerMessage::Request { id, body }) => link.on_sreq(id, body),
                Some(agd_client::ServerMessage::Event(_)) => {}
            },
            ev = link.next_event() => match ev {
                Some(EffectEvent::Result(id, body)) => client.respond(id, body).await?,
                Some(EffectEvent::Prompt(_) | EffectEvent::Notice(_)) | None => {}
            },
        }
    }
}

impl Drop for EffectLink {
    fn drop(&mut self) {
        self.abort();
    }
}

#[cfg(test)]
mod tests;
