//! The [`Engine`]: configuration, secrets, remembered approvals, audit log and undo journal behind
//! one handle, and [`Prepared`], the owned, `'static` description of how to run an allowed
//! request.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agd_effector::Host;
use agd_proto::ActionCategory;
use agd_proto::effect::{
    EffectErrorCode, EffectRequest, EffectResponse, FileContent, HostInfo, SearchHit,
};

use crate::approvals::{Approvals, OnceGrant, OnceGrants};
use crate::audit::{AuditLine, AuditLog, Outcome};
use crate::config::{
    Config, ConfigChange, ConfigError, ConfigHistory, Mode, ModeInfo, Rule, Scope, migrate_guard,
    resolve_mode,
};
use crate::decide::{Allowed, Answer, Consume, Decider, Decision, Denied, Env, Question, decide};
use crate::journal::{ChangeKind, Journal};
use crate::ops::Operation;
use crate::paths::{Dirs, FsResolver, PathResolver, display_command, protection};
use crate::plan::ExecPlan;
use crate::secrets::{Scrubber, SecretInfo, SecretStore, SecretValue};

/// Appended to the stderr of a failed confined command so the failure is understandable.
const HIDDEN_HOME_NOTE: &str = "[golem] this command ran with your home directory hidden; add paths to sandbox_read in permissions.toml or approve it to run unconfined";
const READONLY_NOTE: &str = "[golem] readonly mode: the workspace is read-only for commands";
const GIT_NOTE: &str = "[golem] .git is read-only for this command; recognised git commands that write (add, commit, checkout, merge, rebase, ...) run with it writable";

/// See the crate documentation for the integration guide.
pub struct Engine {
    dirs: Dirs,
    host: HostInfo,
    config: Config,
    secrets: SecretStore,
    approvals: Approvals,
    once: OnceGrants,
    history: ConfigHistory,
    audit: AuditLog,
    journal: Journal,
    resolver: Arc<dyn PathResolver>,
    scrubber: Scrubber,
    persist: bool,
}

impl Engine {
    /// Opens the engine over the user's files in `dirs`: migrates `guard.toml` on first run,
    /// then reads `permissions.toml`, the history and `secrets.toml`. A file that exists but is
    /// broken is an error (the engine never falls back to something looser). Nothing is read
    /// from inside a workspace.
    pub fn open(dirs: Dirs, host: HostInfo) -> Result<Self, ConfigError> {
        migrate_guard(&dirs.guard_path(), &dirs.permissions_path())?;
        let config = Config::load(&dirs.permissions_path())?;
        let history = ConfigHistory::load(&dirs.history_path())?;
        let secrets = SecretStore::load(&dirs.secrets_path())?;
        let scrubber = secrets.scrubber();
        Ok(Self {
            audit: AuditLog::new(dirs.audit_path()),
            journal: Journal::new(dirs.journal_dir()),
            dirs,
            host,
            config,
            secrets,
            approvals: Approvals::default(),
            once: OnceGrants::default(),
            history,
            resolver: Arc::new(FsResolver),
            scrubber,
            persist: true,
        })
    }

    /// An engine that persists nothing (config, history, secrets, audit): for tests and for
    /// callers that manage their own storage.
    pub fn in_memory(dirs: Dirs, host: HostInfo, config: Config) -> Self {
        Self {
            audit: AuditLog::disabled(),
            journal: Journal::new(dirs.journal_dir()),
            dirs,
            host,
            config,
            secrets: SecretStore::in_memory(),
            approvals: Approvals::default(),
            once: OnceGrants::default(),
            history: ConfigHistory::in_memory(),
            resolver: Arc::new(FsResolver),
            scrubber: Scrubber::default(),
            persist: false,
        }
    }

    pub fn with_resolver(mut self, resolver: Arc<dyn PathResolver>) -> Self {
        self.resolver = resolver;
        self
    }

    pub fn with_secrets(mut self, secrets: SecretStore) -> Self {
        self.scrubber = secrets.scrubber();
        self.secrets = secrets;
        self
    }

    pub fn with_audit(mut self, audit: AuditLog) -> Self {
        self.audit = audit;
        self
    }

    pub fn with_journal(mut self, journal: Journal) -> Self {
        self.journal = journal;
        self
    }

    // ---- state ---------------------------------------------------------------------------

    pub fn config(&self) -> &Config {
        &self.config
    }
    pub fn host(&self) -> &HostInfo {
        &self.host
    }
    pub fn dirs(&self) -> &Dirs {
        &self.dirs
    }
    pub fn audit(&self) -> &AuditLog {
        &self.audit
    }
    pub fn journal(&self) -> &Journal {
        &self.journal
    }
    pub fn secrets(&self) -> &SecretStore {
        &self.secrets
    }

    /// The mode in force for golem's workspace and why.
    pub fn mode_in_force(&self) -> ModeInfo {
        resolve_mode(
            &self.config,
            Path::new(&self.host.workspace_root),
            self.resolver.as_ref(),
        )
    }

    /// Re-reads `permissions.toml` (after the user edited it by hand).
    pub fn reload(&mut self) -> Result<(), ConfigError> {
        self.config = Config::load(&self.dirs.permissions_path())?;
        Ok(())
    }

    /// The last `n` audit lines, oldest first.
    pub fn recent_decisions(&self, n: usize) -> Vec<AuditLine> {
        self.audit.recent(n)
    }

    /// Records an approval golem sent with the category and target it displayed.
    pub fn remember_approval(&mut self, id: &str, category: ActionCategory, target: &str) {
        self.approvals.remember(id, category, target);
    }

    // ---- configuration changes -----------------------------------------------------------

    fn apply(&mut self, change: &ConfigChange) -> Result<(), ConfigError> {
        if self.persist {
            change.after.save(&self.dirs.permissions_path())?;
            self.history.push(change)?;
        }
        self.config = change.after.clone();
        Ok(())
    }

    /// Sets the mode for a folder or the system and persists it. Turning on `dangerzone` is
    /// deliberate: check [`crate::dangerzone_confirmed`] before calling.
    pub fn set_mode(&mut self, scope: &Scope, mode: Mode) -> Result<ConfigChange, ConfigError> {
        let change = self.config.set_mode(scope, mode)?;
        self.apply(&change)?;
        Ok(change)
    }

    pub fn add_rule(&mut self, rule: Rule) -> Result<ConfigChange, ConfigError> {
        let change = self.config.add_rule(rule)?;
        self.apply(&change)?;
        Ok(change)
    }

    pub fn edit_rule(&mut self, index: usize, rule: Rule) -> Result<ConfigChange, ConfigError> {
        let change = self.config.edit_rule(index, rule)?;
        self.apply(&change)?;
        Ok(change)
    }

    pub fn delete_rule(&mut self, index: usize) -> Result<ConfigChange, ConfigError> {
        let change = self.config.delete_rule(index)?;
        self.apply(&change)?;
        Ok(change)
    }

    /// Undoes the last configuration change (`u` in `/permissions`); `None` when there is
    /// nothing to undo.
    pub fn undo_config(&mut self) -> Result<Option<ConfigChange>, ConfigError> {
        let Some(change) = self.history.pop(&self.config)? else {
            return Ok(None);
        };
        if self.persist {
            change.after.save(&self.dirs.permissions_path())?;
        }
        self.config = change.after.clone();
        Ok(Some(change))
    }

    // ---- secrets -------------------------------------------------------------------------

    pub fn add_secret(
        &mut self,
        name: &str,
        value: &str,
        description: &str,
        provider: Option<&str>,
    ) -> Result<(), ConfigError> {
        self.secrets.add(name, value, description, provider)?;
        self.scrubber = self.secrets.scrubber();
        Ok(())
    }

    pub fn remove_secret(&mut self, name: &str) -> Result<bool, ConfigError> {
        let removed = self.secrets.remove(name)?;
        self.scrubber = self.secrets.scrubber();
        Ok(removed)
    }

    /// Names and descriptions, for `/secret list` and for the mind.
    pub fn list_secrets(&self) -> Vec<SecretInfo> {
        self.secrets.list()
    }

    /// The provider-marked secret for a local daemon.
    pub fn provider_key(&self, provider: &str) -> Option<&SecretValue> {
        self.secrets.provider_key(provider)
    }

    /// Replaces every stored secret value (and its encodings) in `text`.
    pub fn scrub(&self, text: &str) -> String {
        self.scrubber.scrub(text)
    }

    pub fn scrubber(&self) -> &Scrubber {
        &self.scrubber
    }

    // ---- decisions -----------------------------------------------------------------------

    /// Decides about a request. See [`Engine::decide_op`].
    pub fn decide(&mut self, req: &EffectRequest) -> Decision {
        self.decide_op(&Operation::from_request(req))
    }

    /// Decides about an operation, consumes what an `Allow` relied on (the approval, the "yes
    /// once"), and writes the audit line. Acting on the decision is the caller's job: see the
    /// crate documentation.
    pub fn decide_op(&mut self, op: &Operation) -> Decision {
        let decision = {
            let env = Env {
                host: &self.host,
                config: &self.config,
                dirs: &self.dirs,
                secrets: &self.secrets,
                approvals: &self.approvals,
                once: &self.once,
                resolver: self.resolver.as_ref(),
            };
            decide(op, &env)
        };
        if let Decision::Allow(a) = &decision {
            for c in &a.consume {
                match c {
                    Consume::Approval(id) => self.approvals.consume(id),
                    Consume::Once(g) => self.once.remove(g),
                }
            }
        }
        self.log_decision(op, &decision);
        decision
    }

    fn target_of(&self, op: &Operation) -> String {
        let text = match op {
            Operation::Stat { path }
            | Operation::Read { path }
            | Operation::Realpath { path }
            | Operation::Write { path, .. }
            | Operation::Delete { path } => path.clone(),
            Operation::Search { dir } => dir.clone(),
            Operation::Exec(e) => {
                let mut s = display_command(&e.argv);
                if !e.secrets.is_empty() {
                    s.push_str(&format!("  [secrets: {}]", e.secrets.join(", ")));
                }
                s
            }
            Operation::Cancel => String::new(),
        };
        self.scrubber.scrub(&text)
    }

    fn log_decision(&self, op: &Operation, decision: &Decision) {
        let (outcome, by) = match decision {
            Decision::Allow(a) => (Outcome::Allow, a.decider.describe()),
            Decision::Ask(q) => (
                Outcome::Ask,
                format!("{} ({})", q.decided_by.describe(), q.why),
            ),
            Decision::Deny(d) => (Outcome::Deny, d.decider.describe()),
        };
        self.audit
            .record(op.kind(), outcome, &by, &self.target_of(op));
    }

    /// Applies the user's answer to a question: returns the configuration change it made (an
    /// "always" or "never" rule, already persisted) and the decision that follows. "Yes once"
    /// unlocks exactly that stage of exactly that request once; the follow-up decision may be
    /// another question (a secret asked about after the command, say). `No` and `Never` deny.
    pub fn apply_answer(
        &mut self,
        question: &Question,
        answer: Answer,
    ) -> Result<(Option<ConfigChange>, Decision), ConfigError> {
        if !question.offered.answers().contains(&answer) {
            return Err(ConfigError(format!(
                "{answer:?} is not offered for this question"
            )));
        }
        let op = question.op.clone();
        let fp = op.fingerprint();
        self.audit.record(
            op.kind(),
            Outcome::Answered,
            &format!("answer: {answer:?}"),
            &self.target_of(&op),
        );
        let mut change = None;
        match answer {
            Answer::YesOnce => {
                self.once.add(OnceGrant {
                    op: fp,
                    stage: question.stage.clone(),
                });
            }
            Answer::AlwaysHere | Answer::AlwaysEverywhere => {
                let rule = if answer == Answer::AlwaysHere {
                    question.offered.always_here.clone()
                } else {
                    question.offered.always_everywhere.clone()
                };
                let rule = rule.ok_or_else(|| ConfigError("no such answer".into()))?;
                change = self.add_rule_if_new(rule)?;
            }
            Answer::No => {
                self.once.clear();
                return Ok((
                    None,
                    self.refusal(&op, "the user declined", Decider::Answer),
                ));
            }
            Answer::Never => {
                let rule = question
                    .offered
                    .never
                    .clone()
                    .ok_or_else(|| ConfigError("no such answer".into()))?;
                change = self.add_rule_if_new(rule)?;
                self.once.clear();
                return Ok((
                    change,
                    self.refusal(&op, "the user chose never", Decider::Answer),
                ));
            }
        }
        let decision = self.decide_op(&op);
        Ok((change, decision))
    }

    fn add_rule_if_new(&mut self, rule: Rule) -> Result<Option<ConfigChange>, ConfigError> {
        if self.config.rules.contains(&rule) {
            return Ok(None);
        }
        self.add_rule(rule).map(Some)
    }

    fn refusal(&self, op: &Operation, why: &str, decider: Decider) -> Decision {
        let decision = Decision::Deny(Denied {
            reason: format!("{why}: {}", crate::decide_label(op)),
            decider,
        });
        self.log_decision(op, &decision);
        decision
    }

    // ---- acting on an allow --------------------------------------------------------------

    /// Everything needed to carry out an allowed request, owned (so it can be moved into a
    /// task and awaited without holding the engine): the request rewritten to the plan, the
    /// secrets to inject, the journal, the scrubber and the output filters.
    pub fn prepare(&self, req: &EffectRequest, allowed: &Allowed) -> Prepared {
        let dz = self.mode_in_force().mode == Mode::Dangerzone;
        let (request, secret_env) = match (&allowed.plan, req) {
            (Some(plan), EffectRequest::Exec { .. }) => (
                plan.prepare_request(req),
                self.secrets.injection(&plan.secrets),
            ),
            _ => (req.clone(), Vec::new()),
        };
        Prepared {
            request,
            plan: allowed.plan.clone(),
            secret_env,
            scrubber: self.scrubber.clone(),
            journal: self.journal.clone(),
            filter: SearchFilter {
                host: self.host.clone(),
                dirs: self.dirs.clone(),
                resolver: self.resolver.clone(),
                dangerzone: dz,
            },
        }
    }
}

struct SearchFilter {
    host: HostInfo,
    dirs: Dirs,
    resolver: Arc<dyn PathResolver>,
    dangerzone: bool,
}

impl SearchFilter {
    /// Drops hits in protected files (never hand credential contents to the server through a
    /// search).
    fn keep(&self, dir: &Path, hit: &SearchHit) -> bool {
        let full = dir.join(&hit.path);
        let resolved = self.resolver.resolve(&full);
        [Some(full), resolved].into_iter().flatten().all(|p| {
            protection(&p, &self.host, &self.dirs, self.resolver.as_ref())
                .is_none_or(|prot| !prot.applies(self.dangerzone, false))
        })
    }
}

/// An allowed request, ready to run. See [`Prepared::run`].
pub struct Prepared {
    request: EffectRequest,
    plan: Option<ExecPlan>,
    secret_env: Vec<(String, SecretValue)>,
    scrubber: Scrubber,
    journal: Journal,
    filter: SearchFilter,
}

impl std::fmt::Debug for Prepared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Prepared")
            .field("plan", &self.plan)
            .field(
                "secrets",
                &self.secret_env.iter().map(|(n, _)| n).collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl Prepared {
    /// The request as it will be run (sandbox fields replaced by the plan's; secrets are not in
    /// it: they are added when running).
    pub fn request(&self) -> &EffectRequest {
        &self.request
    }

    /// Runs it on `host`:
    ///
    /// * `FsWrite`: journals the previous content first and refuses the write if it cannot;
    /// * `Exec`: runs with the plan's confinement and the secrets in its environment, scrubs
    ///   every stored secret value from stdout and stderr, and adds a note to the stderr of a
    ///   failed confined command;
    /// * `Search`: drops hits in protected files;
    /// * everything else: runs as is.
    pub async fn run(self, host: &Host, op_id: u64) -> EffectResponse {
        let Prepared {
            mut request,
            plan,
            secret_env,
            scrubber,
            journal,
            filter,
        } = self;
        match &mut request {
            EffectRequest::FsWrite { path, .. } => {
                if let Err(e) = journal.record(Path::new(path), ChangeKind::Write) {
                    return EffectResponse::Error {
                        code: EffectErrorCode::DeniedByGuard,
                        message: format!(
                            "refused: the change could not be journalled for undo ({e})"
                        ),
                    };
                }
                host.execute(op_id, request).await
            }
            EffectRequest::Exec { env, .. } => {
                for (name, value) in &secret_env {
                    env.retain(|(k, _)| k != name);
                    env.push((name.clone(), value.expose().to_string()));
                }
                let Some(plan) = plan else {
                    return EffectResponse::Error {
                        code: EffectErrorCode::DeniedByGuard,
                        message: "refused: no execution plan".to_string(),
                    };
                };
                let mut resp = match plan.local_confinement() {
                    Some(conf) => {
                        host.execute_planned(op_id, request, conf, plan.confine_options())
                            .await
                    }
                    None => host.execute(op_id, request).await,
                };
                scrub_response(&mut resp, &scrubber);
                add_notes(&mut resp, &plan);
                resp
            }
            EffectRequest::Search { dir, .. } => {
                let dir = PathBuf::from(dir.clone());
                let mut resp = host.execute(op_id, request).await;
                if let EffectResponse::Search { matches, .. } = &mut resp {
                    matches.retain(|hit| filter.keep(&dir, hit));
                    for hit in matches.iter_mut() {
                        hit.line = scrubber.scrub(&hit.line);
                    }
                }
                resp
            }
            _ => host.execute(op_id, request).await,
        }
    }
}

fn scrub_response(resp: &mut EffectResponse, scrubber: &Scrubber) {
    if let EffectResponse::Exec { stdout, stderr, .. } = resp {
        for out in [stdout, stderr] {
            if let Ok(bytes) = out.to_bytes() {
                *out = FileContent::from_bytes(scrubber.scrub_bytes(&bytes));
            }
        }
    }
}

fn add_notes(resp: &mut EffectResponse, plan: &ExecPlan) {
    let EffectResponse::Exec {
        exit_code: Some(code),
        stderr,
        stdout,
        ..
    } = resp
    else {
        return;
    };
    if *code == 0 || !plan.hide_home || plan.confinement == crate::Confinement::Unconfined {
        return;
    }
    let Ok(mut bytes) = stderr.to_bytes() else {
        return;
    };
    let mentions_git = [&bytes[..], &stdout.to_bytes().unwrap_or_default()[..]]
        .iter()
        .any(|b| b.windows(4).any(|w| w == b".git"));
    let mut notes = vec![HIDDEN_HOME_NOTE];
    if plan.workspace_read_only {
        notes.push(READONLY_NOTE);
    } else if !plan.git_writable && mentions_git {
        notes.push(GIT_NOTE);
    }
    for note in notes {
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        bytes.extend_from_slice(note.as_bytes());
        bytes.push(b'\n');
    }
    *stderr = FileContent::from_bytes(bytes);
}
