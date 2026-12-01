//! The local daemon's effector behind the user's permission engine
//! (`docs/specs/GOLEM-PERMISSIONS.md`, section 1).
//!
//! [`GuardedEffector`] wraps the local [`Host`] with an [`Engine`] opened over the same
//! directories golem uses (`$XDG_CONFIG_HOME/golem/`, `$XDG_STATE_HOME/golem/`), so one
//! `permissions.toml`, one `secrets.toml`, one audit log and one undo journal serve both, and
//! `/permissions` in golem governs a local daemon exactly as it governs a hosted mind.
//!
//! Every call goes `decide` -> act on the [`Decision`]:
//!
//! * `Allow`: run by the plan (`Prepared::run_observed`): journal, scrub, audit, confinement,
//!   secrets injected as environment variables;
//! * `Deny`: an error response carrying the reason;
//! * `Ask`: an approval raised through the daemon's [`ApprovalBroker`] carrying the engine's
//!   question (why, the offered answers with the rule each creates) and answered by a client;
//!   the answer goes back to the engine, which may create a rule and gives the next decision.
//!   Unanswered within the broker's timeout (no client attached, say) the call fails and the
//!   response says nobody answered.
//!
//! The engine reloads `permissions.toml` and `secrets.toml` when golem changed them (it does so
//! on each decision).

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use agd_core::policy::ActionCategory;
use agd_core::schema::TaintLevel;
use agd_effector::{CommandOutput, Host, RunSpec, RunStatus, SandboxError};
use agd_permissions::{Answer, ConfigError, Decision, Dirs, Engine, Operation, Question};
use agd_proto::effect::{EffectErrorCode, EffectRequest, EffectResponse, HostInfo};
use agd_proto::{ApprovalAnswer, OfferedAnswer, SecretEntry};
use tokio::sync::watch;

use super::{
    EffectFuture, Effector, Spawn, SpawnedFn, exec_request, exec_response_into_run,
    wait_for_cancel,
};
use crate::scheduler::{ApprovalBroker, AskOutcome, EngineQuestion};

tokio::task_local! {
    /// Whether the tool call running in this task acts on a context that holds untrusted
    /// content (set by [`with_taint`] around a tool call).
    static UNTRUSTED: bool;
}

/// Runs `fut` (a tool call) with the context's taint known to the effector: under
/// `UntrustedExternal` the engine asks where it would have allowed (see
/// `agd_permissions::Env::untrusted`). Calls made outside any scope count as trusted.
pub async fn with_taint<F: std::future::Future>(taint: TaintLevel, fut: F) -> F::Output {
    UNTRUSTED
        .scope(taint == TaintLevel::UntrustedExternal, fut)
        .await
}

fn untrusted_now() -> bool {
    UNTRUSTED.try_with(|u| *u).unwrap_or(false)
}

/// The local [`Host`] behind the permission [`Engine`].
pub struct GuardedEffector {
    host: Arc<Host>,
    engine: Arc<Mutex<Engine>>,
    broker: Arc<ApprovalBroker>,
    next_op: AtomicU64,
}

impl std::fmt::Debug for GuardedEffector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuardedEffector").finish_non_exhaustive()
    }
}

/// Drops the questions the engine still holds for an operation when its future ends or is
/// dropped (the tool was cancelled).
struct OwnerGuard<'a> {
    engine: &'a Mutex<Engine>,
    op_id: u64,
}

impl Drop for OwnerGuard<'_> {
    fn drop(&mut self) {
        lock(self.engine).cancel_owner(self.op_id);
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn error(code: EffectErrorCode, message: impl Into<String>) -> EffectResponse {
    EffectResponse::Error {
        code,
        message: message.into(),
    }
}

impl GuardedEffector {
    /// Opens the engine over `dirs` for `host`'s workspace. A broken `permissions.toml` or
    /// `secrets.toml` is an error: there is no looser fallback.
    pub fn open(
        host: Arc<Host>,
        dirs: Dirs,
        broker: Arc<ApprovalBroker>,
    ) -> Result<Self, ConfigError> {
        let engine = Engine::open(dirs, host.info().clone())?;
        Ok(Self::with_engine(host, engine, broker))
    }

    pub fn with_engine(host: Arc<Host>, engine: Engine, broker: Arc<ApprovalBroker>) -> Self {
        Self {
            host,
            engine: Arc::new(Mutex::new(engine)),
            broker,
            next_op: AtomicU64::new(1),
        }
    }

    /// The engine (shared with whatever else needs the user's files).
    pub fn engine(&self) -> &Arc<Mutex<Engine>> {
        &self.engine
    }

    /// The shared host.
    pub fn shared_host(&self) -> &Arc<Host> {
        &self.host
    }

    /// Names and descriptions of the secrets (never values), sorted by name. Reloads the file
    /// first when it changed.
    pub fn secret_index(&self) -> Vec<SecretEntry> {
        let mut e = lock(&self.engine);
        e.refresh();
        let mut v: Vec<SecretEntry> = e
            .list_secrets()
            .into_iter()
            .map(|s| SecretEntry {
                name: s.name,
                description: s.description,
            })
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    /// The provider-marked secrets `(provider id, key)` currently in the secrets file, for the
    /// providers in `ids`. Reloads the file first when it changed.
    pub fn provider_keys(&self, ids: &[&str]) -> Vec<(String, String)> {
        let mut e = lock(&self.engine);
        e.refresh();
        ids.iter()
            .filter_map(|id| {
                e.provider_key(id)
                    .map(|k| ((*id).to_string(), k.expose().to_string()))
            })
            .collect()
    }

    /// Every stored secret value, for registering with the daemon's redactor.
    pub fn secret_values(&self) -> Vec<String> {
        let mut e = lock(&self.engine);
        e.refresh();
        let names: Vec<String> = e.list_secrets().into_iter().map(|s| s.name).collect();
        e.secrets()
            .injection(&names)
            .into_iter()
            .map(|(_, v)| v.expose().to_string())
            .collect()
    }

    /// Errors from reloading a changed file, once each (for the daemon log).
    pub fn take_notices(&self) -> Vec<String> {
        let mut e = lock(&self.engine);
        let mut out = e.take_notices();
        out.extend(e.take_reload_errors());
        out
    }

    fn mark_policy_approval(&self, req: &EffectRequest) {
        let id = match req {
            EffectRequest::FsWrite { approval, .. } | EffectRequest::Exec { approval, .. } => {
                approval.as_deref()
            }
            _ => None,
        };
        if let Some(id) = id
            && let Some((category, target)) = self.broker.take_granted(id)
        {
            lock(&self.engine).remember_approval(id, category, &target);
        }
    }

    /// Decides, asks if need be, and carries the operation out. `on_spawned` hears the
    /// process-group id of a command right after spawn.
    async fn guarded(
        &self,
        op_id: u64,
        req: EffectRequest,
        on_spawned: Option<&(dyn Fn(Option<u32>) + Send + Sync)>,
    ) -> EffectResponse {
        if let EffectRequest::Cancel { op_id: target } = &req {
            lock(&self.engine).cancel_owner(*target);
            return self.host.execute(op_id, req).await;
        }
        let untrusted = untrusted_now();
        self.mark_policy_approval(&req);
        let op = Operation::from_request(&req);
        let _owner = OwnerGuard {
            engine: &self.engine,
            op_id,
        };
        let mut decision = lock(&self.engine).decide_op_marked(op_id, &op, untrusted);
        loop {
            match decision {
                Decision::Deny(denied) => {
                    return error(EffectErrorCode::DeniedByGuard, denied.reason);
                }
                Decision::Allow(allowed) => {
                    let prepared = lock(&self.engine).prepare(&req, &allowed);
                    return prepared
                        .run_observed(&*self.host, op_id, on_spawned)
                        .await;
                }
                Decision::Ask(question) => {
                    let eq = engine_question(&question, &self.host.info().home, untrusted);
                    let timeout = self.broker.timeout();
                    let answer = match self.broker.ask_engine(eq).await {
                        Ok(a) => a,
                        Err(AskOutcome::Unanswered) => {
                            lock(&self.engine).forget_question(question.id);
                            return error(
                                EffectErrorCode::DeniedByUser,
                                format!(
                                    "nobody answered: asking the user to {} ({}) timed out after {} s; \
                                     no client was attached or nobody replied. Nothing was run.",
                                    question.operation,
                                    question.why,
                                    timeout.as_secs()
                                ),
                            );
                        }
                    };
                    let chosen = pick(answer.resolved(), &question);
                    let applied = lock(&self.engine).apply_answer(question.id, chosen);
                    match applied {
                        Err(e) => return error(EffectErrorCode::DeniedByGuard, e.to_string()),
                        Ok((_change, next)) => {
                            if matches!(chosen, Answer::No | Answer::Never) {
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
}

/// The approval the broker shows for an engine question.
fn engine_question(q: &Question, home: &str, untrusted: bool) -> EngineQuestion {
    let home = (!home.is_empty()).then(|| Path::new(home));
    let o = &q.offered;
    let rule = |r: &Option<agd_permissions::Rule>| r.as_ref().map(|r| r.line(home));
    let offered = o
        .answers()
        .into_iter()
        .map(|a| match a {
            Answer::YesOnce => OfferedAnswer {
                answer: ApprovalAnswer::Once,
                rule: None,
            },
            Answer::AlwaysHere => OfferedAnswer {
                answer: ApprovalAnswer::Here,
                rule: o.always_text.clone().or_else(|| rule(&o.always_here)),
            },
            Answer::AlwaysEverywhere => OfferedAnswer {
                answer: ApprovalAnswer::Everywhere,
                rule: rule(&o.always_everywhere),
            },
            Answer::No => OfferedAnswer {
                answer: ApprovalAnswer::No,
                rule: None,
            },
            Answer::Never => OfferedAnswer {
                answer: ApprovalAnswer::Never,
                rule: rule(&o.never),
            },
        })
        .collect();
    let category = match q.operation_under_question() {
        Operation::Exec(_) => ActionCategory::HostShell,
        Operation::Write { .. } | Operation::Delete { .. } => ActionCategory::WorktreeEdit,
        _ => ActionCategory::Read,
    };
    EngineQuestion {
        category,
        target: q.subject.clone(),
        taint: if untrusted {
            TaintLevel::UntrustedExternal
        } else {
            TaintLevel::TrustedUser
        },
        operation: q.operation.clone(),
        why: q.why.clone(),
        offered,
    }
}

/// The engine answer for what a client chose. An answer the question did not offer falls back
/// to the safe reading: a yes becomes "once" (no rule is created), a refusal stays a refusal.
fn pick(chosen: ApprovalAnswer, q: &Question) -> Answer {
    let offered = q.offered.answers();
    let want = match chosen {
        ApprovalAnswer::Once => Answer::YesOnce,
        ApprovalAnswer::Here => Answer::AlwaysHere,
        ApprovalAnswer::Everywhere => Answer::AlwaysEverywhere,
        ApprovalAnswer::No => Answer::No,
        ApprovalAnswer::Never => Answer::Never,
    };
    if offered.contains(&want) {
        return want;
    }
    match want {
        Answer::AlwaysHere | Answer::AlwaysEverywhere if offered.contains(&Answer::YesOnce) => {
            Answer::YesOnce
        }
        _ => Answer::No,
    }
}

impl Effector for GuardedEffector {
    fn host(&self) -> Option<HostInfo> {
        Some(self.host.info().clone())
    }

    /// A guard (the engine) sits in front of the hands, so the daemon's own read-only commands
    /// ask for a sandbox rather than for the whole machine.
    fn is_remote(&self) -> bool {
        true
    }

    fn call<'a>(&'a self, req: EffectRequest) -> EffectFuture<'a> {
        let op_id = self.next_op.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move { self.guarded(op_id, req, None).await })
    }

    fn exec_observed<'a>(
        &'a self,
        spec: RunSpec,
        cancel: Option<watch::Receiver<bool>>,
        approval: Option<String>,
        on_spawned: SpawnedFn<'a>,
    ) -> EffectFuture<'a, Result<(CommandOutput, RunStatus), SandboxError>> {
        Box::pin(async move {
            let op_id = self.next_op.fetch_add(1, Ordering::Relaxed);
            let req = exec_request(&spec, approval);
            let on_spawned = Mutex::new(on_spawned);
            let observer = |pgid: Option<u32>| (lock(&on_spawned))(Spawn::Pgid(pgid));
            let call = self.guarded(op_id, req, Some(&observer));
            let resp = match cancel {
                None => call.await,
                Some(mut rx) => {
                    tokio::select! {
                        resp = call => resp,
                        // Dropping `call` cancels the question and kills the command.
                        () = wait_for_cancel(&mut rx) => {
                            let out = CommandOutput {
                                pgid: None,
                                exit_code: None,
                                stdout: Vec::new(),
                                stderr: Vec::new(),
                                stdout_truncated: false,
                                stderr_truncated: false,
                                timed_out: false,
                                cancelled: true,
                            };
                            return Ok((out, RunStatus::Cancelled));
                        }
                    }
                }
            };
            // The pgid was reported at spawn; the final response must not report it again.
            let mut sink: SpawnedFn<'_> = Box::new(|_| {});
            exec_response_into_run(resp, &mut sink)
        })
    }

    fn opened_folders(&self) -> Vec<agd_proto::effect::FolderEntry> {
        let mut e = lock(&self.engine);
        e.refresh();
        e.opened_entries()
    }

    fn note_user_text(&self, text: &str) {
        lock(&self.engine).note_user_text(text);
    }

    fn workspace_mode(&self) -> Option<String> {
        let mut e = lock(&self.engine);
        e.refresh();
        let ws = std::path::PathBuf::from(&self.host.info().workspace_root);
        Some(e.mode_for(&ws).as_str().to_string())
    }

    fn canonicalize_nearest<'a>(&'a self, path: &'a str) -> EffectFuture<'a, Option<String>> {
        Box::pin(async move {
            // Resolving a symlink reads nothing: the answer is a path, so it needs no decision.
            match self
                .host
                .execute(0, EffectRequest::FsRealpath { path: path.to_string() })
                .await
            {
                EffectResponse::Realpath { path } => path,
                _ => None,
            }
        })
    }
}
