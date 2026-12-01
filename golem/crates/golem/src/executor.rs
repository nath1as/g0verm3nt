//! The executor: answers the server's `effect` requests, always through the guard.
//!
//! Module structure is the enforcement: the only handle to the host is the private `backend`
//! of [`Executor`], and the only call to it is in `Executor::run_allowed`, reached from
//! `Executor::handle` after a [`Decision`]. There is no other public way to execute.
//!
//! Operations run concurrently (one task per `sreq`, see [`EffectLink`]); a `Cancel` reaches a
//! running operation by id, and dropping the link kills everything still running.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};

use agd_effector::{Host, LocalConfinement};
use agd_proto::effect::{EffectErrorCode, EffectRequest, EffectResponse, FileContent, HostInfo};
use agd_proto::{ActionCategory, CresBody, SreqBody, unsupported_cres_body};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;

use crate::guard::{
    Approvals, Decision, FsResolver, GuardConfig, GuardEnv, PathResolver, Question, Via, decide,
    golem_config_dir,
};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The hands the executor drives once the guard has allowed an operation.
pub trait Backend: Send + Sync {
    fn execute<'a>(&'a self, op_id: u64, req: EffectRequest) -> BoxFuture<'a, EffectResponse>;

    /// Like `execute`, but a command runs with its home directory hidden (client-chosen).
    fn execute_confined<'a>(
        &'a self,
        op_id: u64,
        req: EffectRequest,
        confinement: LocalConfinement,
    ) -> BoxFuture<'a, EffectResponse>;
}

impl Backend for Host {
    fn execute<'a>(&'a self, op_id: u64, req: EffectRequest) -> BoxFuture<'a, EffectResponse> {
        Box::pin(Host::execute(self, op_id, req))
    }

    fn execute_confined<'a>(
        &'a self,
        op_id: u64,
        req: EffectRequest,
        confinement: LocalConfinement,
    ) -> BoxFuture<'a, EffectResponse> {
        Box::pin(Host::execute_with(self, op_id, req, confinement))
    }
}

/// The user's answer to a guard question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptAnswer {
    Allow,
    /// Allow and remember "always allow this command in this workspace".
    AllowAlways,
    Deny,
    /// There is nobody to ask (no terminal): treated as a denial by the guard.
    Unavailable,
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

/// Guard plus host.
pub struct Executor {
    backend: Arc<dyn Backend>,
    host: HostInfo,
    config: Mutex<GuardConfig>,
    config_path: Option<PathBuf>,
    config_dir: PathBuf,
    approvals: Mutex<Approvals>,
    prompter: Arc<dyn Prompter>,
    resolver: Arc<dyn PathResolver>,
    inflight: Mutex<HashMap<u64, watch::Sender<bool>>>,
}

/// Removes an op from the in-flight table when its `handle` future ends or is dropped.
struct Inflight<'a> {
    exec: &'a Executor,
    op_id: u64,
}

impl Drop for Inflight<'_> {
    fn drop(&mut self) {
        lock(&self.exec.inflight).remove(&self.op_id);
    }
}

fn error(code: EffectErrorCode, message: impl Into<String>) -> EffectResponse {
    EffectResponse::Error {
        code,
        message: message.into(),
    }
}

impl Executor {
    /// An executor over a real [`Host`] rooted at `workspace`, with `host_id` as its stable id.
    pub fn with_host(
        workspace: &Path,
        host_id: &str,
        config: GuardConfig,
        config_path: Option<PathBuf>,
        prompter: Arc<dyn Prompter>,
    ) -> Self {
        let host = Host::probe(workspace).with_host_id(host_id);
        let info = host.info().clone();
        Self::new(
            Arc::new(host),
            info,
            config,
            config_path,
            golem_config_dir().unwrap_or_else(|| PathBuf::from("/nonexistent/golem")),
            prompter,
            Arc::new(FsResolver),
        )
    }

    /// Full constructor; tests pass a counting `backend`.
    pub fn new(
        backend: Arc<dyn Backend>,
        host: HostInfo,
        config: GuardConfig,
        config_path: Option<PathBuf>,
        config_dir: PathBuf,
        prompter: Arc<dyn Prompter>,
        resolver: Arc<dyn PathResolver>,
    ) -> Self {
        Self {
            backend,
            host,
            config: Mutex::new(config),
            config_path,
            config_dir,
            approvals: Mutex::new(Approvals::default()),
            prompter,
            resolver,
            inflight: Mutex::new(HashMap::new()),
        }
    }

    /// golem's own description of the machine, sent in `EffectorAttach`.
    pub fn host_info(&self) -> &HostInfo {
        &self.host
    }

    /// Records an approval golem sent with the category and target it displayed.
    pub fn remember_approval(&self, id: &str, category: ActionCategory, target: &str) {
        lock(&self.approvals).remember(id, category, target);
    }

    /// Cancels every running operation (the connection to the server is gone).
    pub fn abort_all(&self) {
        for tx in lock(&self.inflight).values() {
            let _ = tx.send(true);
        }
    }

    /// Answers one operation: guard, then (maybe) the host.
    pub async fn handle(&self, op_id: u64, req: EffectRequest) -> EffectResponse {
        if let EffectRequest::Cancel { op_id: target } = &req {
            if let Some(tx) = lock(&self.inflight).get(target) {
                let _ = tx.send(true);
            }
            return EffectResponse::Cancelled;
        }
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        lock(&self.inflight).insert(op_id, cancel_tx);
        let _registered = Inflight { exec: self, op_id };

        let decision = self.decide(&req);
        let cancelled = cancelled_response(&req);
        match decision {
            Decision::Deny(reason) => error(EffectErrorCode::DeniedByGuard, reason),
            Decision::Allow(via) => {
                // A command the policy let through without asking runs with home hidden; one
                // the user approved (approval, rule, answered Ask) or `trust` runs as asked.
                let confine = via == Via::Policy && self.confines_unprompted(&req);
                tokio::select! {
                    resp = self.run_allowed(op_id, req, confine) => resp,
                    () = wait_cancelled(&mut cancel_rx) => cancelled,
                }
            }
            Decision::Ask(question) => {
                let answer = tokio::select! {
                    a = self.prompter.ask(op_id, question.clone()) => a,
                    () = wait_cancelled(&mut cancel_rx) => return cancelled,
                };
                match answer {
                    PromptAnswer::Deny => error(
                        EffectErrorCode::DeniedByUser,
                        format!("the user declined to {}", question.operation),
                    ),
                    PromptAnswer::Unavailable => error(
                        EffectErrorCode::DeniedByGuard,
                        format!(
                            "refused: would need to ask the user to {}, but there is no terminal ({})",
                            question.operation, question.why
                        ),
                    ),
                    PromptAnswer::Allow | PromptAnswer::AllowAlways => {
                        if answer == PromptAnswer::AllowAlways {
                            self.remember_always(&question);
                        }
                        tokio::select! {
                            resp = self.run_allowed(op_id, req, false) => resp,
                            () = wait_cancelled(&mut cancel_rx) => cancelled,
                        }
                    }
                }
            }
        }
    }

    /// Decision plus single-use consumption of the approval it relied on, atomically.
    fn decide(&self, req: &EffectRequest) -> Decision {
        let config = lock(&self.config).clone();
        let env = GuardEnv {
            host: &self.host,
            config: &config,
            config_dir: &self.config_dir,
        };
        let mut approvals = lock(&self.approvals);
        let decision = decide(req, &env, &approvals, self.resolver.as_ref());
        if let Decision::Allow(Via::Approval(id)) = &decision {
            approvals.consume(id);
        }
        decision
    }

    /// Whether `req` is an `Exec` the default table allowed without asking (so it must run with
    /// home hidden). `exec = "trust"` also yields `Via::Policy` but is the user's explicit choice.
    fn confines_unprompted(&self, req: &EffectRequest) -> bool {
        matches!(req, EffectRequest::Exec { .. })
            && matches!(lock(&self.config).exec, crate::guard::ExecMode::Sandboxed)
    }

    /// The home-hiding confinement for a command running with `worktree_dir` writable.
    fn confinement(&self, worktree_dir: Option<&str>) -> LocalConfinement {
        let config = lock(&self.config).clone();
        let home = Path::new(&self.host.home);
        let expand = |raw: &str| -> Option<PathBuf> {
            let p = match raw.strip_prefix("~/") {
                Some(rel) if !self.host.home.is_empty() => home.join(rel),
                _ => PathBuf::from(raw),
            };
            p.is_absolute().then_some(p)
        };
        let listed: Vec<String> = match &config.sandbox_read {
            Some(list) => list.clone(),
            None => crate::guard::DEFAULT_SANDBOX_READ
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        };
        let worktree = worktree_dir.and_then(|w| self.resolver.resolve(Path::new(w)));
        let canon_cfg = self.resolver.resolve(&self.config_dir);
        let mut read_only = Vec::new();
        // Extra roots are read-only unless they are the directory this command may write.
        for raw in listed.iter().chain(config.roots.iter()) {
            let Some(path) = expand(raw) else { continue };
            let canon = self.resolver.resolve(&path);
            if config.roots.contains(raw) && canon.is_some() && canon == worktree {
                continue;
            }
            // Never expose golem's own configuration (it may sit below a listed directory).
            let hides_config = [Some(self.config_dir.as_path()), canon_cfg.as_deref()]
                .into_iter()
                .flatten()
                .any(|c| {
                    c.starts_with(&path) || canon.as_deref().is_some_and(|k| c.starts_with(k))
                });
            if hides_config {
                continue;
            }
            read_only.push(path);
        }
        LocalConfinement {
            home: (!self.host.home.is_empty()).then(|| PathBuf::from(&self.host.home)),
            read_only,
        }
    }

    fn remember_always(&self, question: &Question) {
        let Some(rule) = question.always.clone() else {
            return;
        };
        let snapshot = {
            let mut config = lock(&self.config);
            if !config.always.contains(&rule) {
                config.always.push(rule);
            }
            config.clone()
        };
        if let Some(path) = &self.config_path
            && let Ok(text) = snapshot.to_toml()
        {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(path, text);
        }
    }

    /// The only call to the backend. Private: reachable solely from [`Self::handle`] after a
    /// guard decision.
    async fn run_allowed(&self, op_id: u64, req: EffectRequest, confine: bool) -> EffectResponse {
        let search_dir = match &req {
            EffectRequest::Search { dir, .. } => Some(PathBuf::from(dir)),
            _ => None,
        };
        let mut resp = if confine {
            let worktree = match &req {
                EffectRequest::Exec { sandbox_opts, .. } => sandbox_opts.worktree_dir.clone(),
                _ => None,
            };
            let confinement = self.confinement(worktree.as_deref());
            let mut resp = self.backend.execute_confined(op_id, req, confinement).await;
            note_hidden_home(&mut resp);
            resp
        } else {
            self.backend.execute(op_id, req).await
        };
        if let (EffectResponse::Search { matches, .. }, Some(dir)) = (&mut resp, search_dir) {
            // Never hand credential file contents to the server through a search.
            let home = Path::new(&self.host.home);
            let canon_home = self.resolver.resolve(home);
            let canon_cfg = self.resolver.resolve(&self.config_dir);
            matches.retain(|hit| {
                crate::guard::credential_reason(
                    &dir.join(&hit.path),
                    home,
                    canon_home.as_deref(),
                    &self.config_dir,
                    canon_cfg.as_deref(),
                )
                .is_none()
            });
        }
        resp
    }
}

/// Appended to the stderr of a failed home-hidden command so the failure is understandable.
const HIDDEN_HOME_NOTE: &str = "[golem] this command ran with your home directory hidden; add paths to sandbox_read in guard.toml or approve it to run unconfined";

/// Adds [`HIDDEN_HOME_NOTE`] to stderr when the command exited non-zero (never on success).
fn note_hidden_home(resp: &mut EffectResponse) {
    if let EffectResponse::Exec {
        exit_code: Some(code),
        stderr,
        ..
    } = resp
        && *code != 0
        && let Ok(mut bytes) = stderr.to_bytes()
    {
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        bytes.extend_from_slice(HIDDEN_HOME_NOTE.as_bytes());
        bytes.push(b'\n');
        *stderr = FileContent::from_bytes(bytes);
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
            rx.await.unwrap_or(PromptAnswer::Deny)
        })
    }
}

/// What an [`EffectLink`] hands the session loop.
pub enum EffectEvent {
    /// A finished operation: `(sreq id, cres body)`.
    Result(u64, serde_json::Value),
    /// A question for the user.
    Prompt(PendingPrompt),
}

/// Connects an [`Executor`] to a session: `sreq`s go in, `cres` bodies and user questions come
/// out. Dropping the link (or [`EffectLink::abort`]) kills every running operation.
pub struct EffectLink {
    executor: Arc<Executor>,
    tasks: JoinSet<()>,
    results_tx: mpsc::UnboundedSender<(u64, serde_json::Value)>,
    results_rx: mpsc::UnboundedReceiver<(u64, serde_json::Value)>,
    prompts_rx: mpsc::UnboundedReceiver<PendingPrompt>,
    /// Questions shown to the user and not yet answered, by Now-lane id.
    waiting: HashMap<String, oneshot::Sender<PromptAnswer>>,
    prompts_closed: bool,
}

/// Now-lane id of the guard question for operation `op_id`.
pub fn prompt_id(op_id: u64) -> String {
    format!("guard-{op_id}")
}

impl EffectLink {
    /// Builds the link and its executor; questions are routed to [`Self::next_prompt`].
    pub fn start(
        workspace: &Path,
        host_id: &str,
        config: GuardConfig,
        config_path: Option<PathBuf>,
    ) -> Self {
        let (ptx, prompts_rx) = mpsc::unbounded_channel();
        let prompter = Arc::new(ChannelPrompter { tx: ptx });
        Self::with_executor(
            Arc::new(Executor::with_host(
                workspace,
                host_id,
                config,
                config_path,
                prompter,
            )),
            prompts_rx,
        )
    }

    /// Wraps an existing executor whose prompter feeds `prompts_rx` (tests).
    pub fn with_executor(
        executor: Arc<Executor>,
        prompts_rx: mpsc::UnboundedReceiver<PendingPrompt>,
    ) -> Self {
        let (results_tx, results_rx) = mpsc::unbounded_channel();
        Self {
            executor,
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
                Some(EffectEvent::Prompt(_)) | None => {}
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
