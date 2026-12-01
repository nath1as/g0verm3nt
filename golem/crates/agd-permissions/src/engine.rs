//! The [`Engine`]: configuration, secrets, remembered approvals, audit log and undo journal behind
//! one handle, and [`Prepared`], the owned, `'static` description of how to run an allowed
//! request.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use std::future::Future;
use std::pin::Pin;

use agd_effector::{ConfineOptions, Host, LocalConfinement};
use agd_proto::ActionCategory;
use agd_proto::effect::{
    EffectErrorCode, EffectRequest, EffectResponse, FileContent, FolderEntry, HostInfo, SearchHit,
};

use crate::approvals::{Approvals, OnceGrant, OnceGrants};
use crate::audit::{AuditLine, AuditLog, Outcome};
use crate::config::{
    Config, ConfigChange, ConfigError, ConfigHistory, Mode, ModeInfo, Rule, Scope, migrate_guard,
    resolve_mode,
};
use crate::decide::{Allowed, Answer, Consume, Decider, Decision, Denied, Env, Question, decide};
use crate::folders::{FolderSource, OpenedFolder, UserNamed, list_entries, refusal};
use crate::journal::{ChangeKind, Journal};
use crate::ops::Operation;
use crate::paths::{
    Dirs, FsResolver, PathResolver, containing_root, display_command, normalize_lexical, protection,
};
use crate::plan::ExecPlan;
use crate::secrets::{Scrubber, SecretInfo, SecretStore, SecretValue};

/// Appended to the stderr of a failed confined command so the failure is understandable.
const HIDDEN_HOME_NOTE: &str = "[golem] this command ran confined (home directory hidden, network off); if it needs more, allow it in /permissions (an exec rule with a wider sandbox, or a network rule) or add paths to sandbox_read in permissions.toml";
const READONLY_NOTE: &str = "[golem] this folder is read-only for the agent (readonly mode)";
const GIT_NOTE: &str = "[golem] .git is read-only for this command (auto mode); a command that is only git writes (add, commit, checkout, merge, rebase, ...) runs with it writable, and a command that mixes them with others asks first";

/// How long an unanswered question stays pending.
pub const QUESTION_TTL: Duration = Duration::from_secs(15 * 60);

/// What a file looked like when the engine last read it (`None`: it did not exist).
type Stamp = Option<(SystemTime, u64)>;

fn stamp(path: &Path) -> Stamp {
    std::fs::metadata(path)
        .ok()
        .map(|m| (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len()))
}

struct Pending {
    question: Question,
    owner: Option<u64>,
    asked: Instant,
    /// The request was marked untrusted (see [`Env::untrusted`]); the follow-up decision after
    /// an answer keeps the mark.
    untrusted: bool,
}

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
    pending: HashMap<u64, Pending>,
    next_question: u64,
    question_ttl: Duration,
    config_stamp: Stamp,
    secrets_stamp: Stamp,
    /// The stamp of a file that failed to reload (so one change gives one error).
    failed_stamp: [Option<Stamp>; 2],
    reload_errors: Vec<String>,
    hostfull_default: bool,
    notices: Vec<String>,
    /// Folders opened for this process only (canonical); they end with the process.
    opened_once: Vec<PathBuf>,
    /// What the user typed to the agent (in memory only).
    named: UserNamed,
}

/// Most top-level entries `folder_open` lists back.
const LISTING_CAP: usize = 40;

impl Engine {
    /// Opens the engine over the user's files in `dirs`: migrates `guard.toml` on first run,
    /// then reads `permissions.toml`, the history and `secrets.toml`. A file that exists but is
    /// broken is an error (the engine never falls back to something looser). Nothing is read
    /// from inside a workspace.
    pub fn open(dirs: Dirs, host: HostInfo) -> Result<Self, ConfigError> {
        let migration = migrate_guard(&dirs.guard_path(), &dirs.permissions_path())?;
        let config = Config::load(&dirs.permissions_path())?;
        let history = ConfigHistory::load(&dirs.history_path())?;
        let secrets = SecretStore::load(&dirs.secrets_path())?;
        let scrubber = secrets.scrubber();
        Ok(Self {
            config_stamp: stamp(&dirs.permissions_path()),
            secrets_stamp: stamp(&dirs.secrets_path()),
            pending: HashMap::new(),
            next_question: 1,
            question_ttl: QUESTION_TTL,
            failed_stamp: [None, None],
            reload_errors: Vec::new(),
            hostfull_default: false,
            opened_once: Vec::new(),
            named: UserNamed::default(),
            notices: if matches!(migration, crate::config::Migration::Migrated(_)) {
                vec![
                    "guard.toml was migrated into permissions.toml (guard.toml is no longer read)"
                        .to_string(),
                ]
            } else {
                Vec::new()
            },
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
            pending: HashMap::new(),
            next_question: 1,
            question_ttl: QUESTION_TTL,
            config_stamp: None,
            secrets_stamp: None,
            failed_stamp: [None, None],
            reload_errors: Vec::new(),
            hostfull_default: false,
            opened_once: Vec::new(),
            named: UserNamed::default(),
            notices: Vec::new(),
        }
    }

    /// Reads a `host_full` command profile as "no preference" (see
    /// [`Env::hostfull_means_default`]). Off by default.
    pub fn with_hostfull_as_default(mut self, on: bool) -> Self {
        self.hostfull_default = on;
        self
    }

    pub fn with_resolver(mut self, resolver: Arc<dyn PathResolver>) -> Self {
        self.resolver = resolver;
        self
    }

    /// How long an unanswered question stays pending (default [`QUESTION_TTL`]).
    pub fn with_question_ttl(mut self, ttl: Duration) -> Self {
        self.question_ttl = ttl;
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
        self.config_stamp = stamp(&self.dirs.permissions_path());
        Ok(())
    }

    /// Reloads `permissions.toml` and `secrets.toml` when they changed on disk (modification
    /// time or length) since the engine last read or wrote them; golem and a local daemon share
    /// these files. Called before every decision. A file that became invalid keeps the last good
    /// configuration and produces one error (see [`Engine::take_reload_errors`]) for that
    /// change of the file.
    pub fn refresh(&mut self) {
        if !self.persist {
            return;
        }
        let path = self.dirs.permissions_path();
        let now = stamp(&path);
        if now != self.config_stamp {
            if self.failed_stamp[0].as_ref() != Some(&now) {
                match Config::load(&path) {
                    Ok(c) => {
                        self.config = c;
                        self.config_stamp = now;
                        self.failed_stamp[0] = None;
                    }
                    Err(e) => {
                        self.failed_stamp[0] = Some(now);
                        self.reload_errors.push(format!(
                            "permissions.toml changed but is invalid; keeping the last good settings ({e})"
                        ));
                    }
                }
            }
        }
        let path = self.dirs.secrets_path();
        let now = stamp(&path);
        if now != self.secrets_stamp && self.failed_stamp[1].as_ref() != Some(&now) {
            match SecretStore::load(&path) {
                Ok(store) => {
                    self.scrubber = store.scrubber();
                    self.secrets = store;
                    self.secrets_stamp = now;
                    self.failed_stamp[1] = None;
                }
                Err(e) => {
                    self.failed_stamp[1] = Some(now);
                    self.reload_errors.push(format!(
                        "secrets.toml changed but is invalid; keeping the last good secrets ({e})"
                    ));
                }
            }
        }
    }

    /// One-time notices from opening the engine (a `guard.toml` migration), returned once.
    pub fn take_notices(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notices)
    }

    /// The errors [`Engine::refresh`] collected since the last call (one per changed file).
    pub fn take_reload_errors(&mut self) -> Vec<String> {
        std::mem::take(&mut self.reload_errors)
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
        if self.persist {
            self.config_stamp = stamp(&self.dirs.permissions_path());
        }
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
        if self.persist {
            self.config_stamp = stamp(&self.dirs.permissions_path());
        }
        Ok(Some(change))
    }

    // ---- opened folders ------------------------------------------------------------------

    fn canonical_workspace(&self) -> PathBuf {
        let root = PathBuf::from(&self.host.workspace_root);
        self.resolver.resolve(&root).unwrap_or(root)
    }

    /// The folders open besides the workspace, sorted by path: every `[folders."<path>"]` entry
    /// of `permissions.toml` that is an existing folder (persisted), and the folders opened for
    /// this process only. Left out: folders inside the workspace, folders that contain it, and
    /// anything that may never be opened (see [`crate::folders::refusal`]).
    pub fn opened_folders(&self) -> Vec<OpenedFolder> {
        let ws = self.canonical_workspace();
        let mut out: Vec<OpenedFolder> = Vec::new();
        let candidates = self
            .config
            .folders
            .keys()
            .map(|k| (PathBuf::from(k), FolderSource::Persisted))
            .chain(
                self.opened_once
                    .iter()
                    .map(|p| (p.clone(), FolderSource::ForNow)),
            );
        for (raw, source) in candidates {
            let path = self.resolver.resolve(&raw).unwrap_or(raw);
            if path.starts_with(&ws)
                || ws.starts_with(&path)
                || !self.resolver.is_dir(&path)
                || refusal(&path, &self.host, &self.dirs, self.resolver.as_ref()).is_some()
                || out.iter().any(|o| o.path == path)
            {
                continue;
            }
            let mode = resolve_mode(&self.config, &path, self.resolver.as_ref()).mode;
            out.push(OpenedFolder { path, mode, source });
        }
        out.sort_by(|a, b| a.path.cmp(&b.path));
        out
    }

    /// The opened folders as the mind is told about them.
    pub fn opened_entries(&self) -> Vec<FolderEntry> {
        self.opened_folders()
            .into_iter()
            .map(|f| FolderEntry {
                path: f.path.to_string_lossy().into_owned(),
                mode: f.mode.as_str().to_string(),
            })
            .collect()
    }

    /// The mode in force for the folder that contains `path` (the workspace's when none does).
    pub fn mode_for(&self, path: &Path) -> Mode {
        let ws = self.canonical_workspace();
        let mut roots = vec![ws.clone()];
        roots.extend(self.opened_folders().into_iter().map(|f| f.path));
        let resolved = self
            .resolver
            .resolve(path)
            .unwrap_or_else(|| path.to_path_buf());
        let folder = containing_root(&resolved, &roots).cloned().unwrap_or(ws);
        resolve_mode(&self.config, &folder, self.resolver.as_ref()).mode
    }

    /// Opens a folder on the user's own say-so (`/folder open`): no question, but the same
    /// refusals as `folder_open`. `persist` records it in `permissions.toml` (mode `auto`, or
    /// `readonly` where that is already the mode in force for it); otherwise it stays open until
    /// the process ends.
    pub fn open_folder(&mut self, path: &Path, persist: bool) -> Result<OpenedFolder, ConfigError> {
        if !path.is_absolute() {
            return Err(ConfigError(format!(
                "'{}' is not an absolute path",
                path.display()
            )));
        }
        let resolved = self
            .resolver
            .resolve(path)
            .ok_or_else(|| ConfigError(format!("'{}' cannot be resolved", path.display())))?;
        if !self.resolver.is_dir(&resolved) {
            return Err(ConfigError(format!(
                "'{}' is not an existing folder",
                path.display()
            )));
        }
        for form in [normalize_lexical(path), resolved.clone()] {
            if let Some(why) = refusal(&form, &self.host, &self.dirs, self.resolver.as_ref()) {
                return Err(ConfigError(format!(
                    "cannot open {}: {why}",
                    path.display()
                )));
            }
        }
        let ws = self.canonical_workspace();
        if resolved.starts_with(&ws) {
            return Err(ConfigError(format!(
                "{} is inside the workspace already",
                resolved.display()
            )));
        }
        if ws.starts_with(&resolved) {
            return Err(ConfigError(format!(
                "cannot open {}: it contains the workspace folder",
                resolved.display()
            )));
        }
        if persist {
            let mode = match resolve_mode(&self.config, &resolved, self.resolver.as_ref()).mode {
                Mode::Readonly => Mode::Readonly,
                _ => Mode::Auto,
            };
            self.set_mode(&Scope::Folder(resolved.clone()), mode)?;
        } else if !self.opened_once.contains(&resolved) {
            self.opened_once.push(resolved.clone());
        }
        self.opened_folders()
            .into_iter()
            .find(|f| f.path == resolved)
            .ok_or_else(|| ConfigError(format!("{} could not be opened", resolved.display())))
    }

    /// Closes an opened folder: forgets it for now and removes its entry from
    /// `permissions.toml`. `false` when it was not open.
    pub fn close_folder(&mut self, path: &Path) -> Result<bool, ConfigError> {
        let resolved = self
            .resolver
            .resolve(path)
            .unwrap_or_else(|| path.to_path_buf());
        // What the user typed no longer opens it again by itself (implicit opening).
        self.named.forget_covering(&resolved);
        self.named.forget_covering(path);
        let before = self.opened_once.len();
        self.opened_once.retain(|p| *p != resolved && p != path);
        let mut closed = self.opened_once.len() != before;
        let keys: Vec<String> = self
            .config
            .folders
            .keys()
            .filter(|k| {
                let kp = PathBuf::from(k);
                kp == resolved
                    || kp == path
                    || self.resolver.resolve(&kp).as_ref() == Some(&resolved)
            })
            .cloned()
            .collect();
        for key in keys {
            let change = self.config.clear_folder_mode(Path::new(&key))?;
            self.apply(&change)?;
            closed = true;
        }
        Ok(closed)
    }

    /// Changes the mode of an opened folder (a folder opened for now becomes persisted: a mode
    /// is a configuration entry).
    pub fn set_folder_mode(
        &mut self,
        path: &Path,
        mode: Mode,
    ) -> Result<ConfigChange, ConfigError> {
        let resolved = self
            .resolver
            .resolve(path)
            .unwrap_or_else(|| path.to_path_buf());
        if !self.opened_folders().iter().any(|f| f.path == resolved) {
            return Err(ConfigError(format!(
                "{} is not an opened folder",
                resolved.display()
            )));
        }
        self.opened_once.retain(|p| *p != resolved);
        self.set_mode(&Scope::Folder(resolved), mode)
    }

    /// Records the paths in `text`, which the user typed to the agent. Only the user's own typed
    /// text belongs here: never tool output, file or web content or text another source injected
    /// (see [`UserNamed`]).
    pub fn note_user_text(&mut self, text: &str) {
        let resolver = Arc::clone(&self.resolver);
        self.named
            .note(text, &self.host, &self.dirs, resolver.as_ref());
    }

    /// The record of what the user typed (read-only view).
    pub fn user_named(&self) -> &UserNamed {
        &self.named
    }

    /// The answer to an allowed `FolderOpen`: the folder, its top-level listing and the opened
    /// list now.
    fn folder_response(&self, path: &str) -> EffectResponse {
        let resolved = self
            .resolver
            .resolve(Path::new(path))
            .unwrap_or_else(|| PathBuf::from(path));
        let (entries, entries_truncated) = list_entries(&resolved, LISTING_CAP);
        EffectResponse::Folder {
            path: resolved.to_string_lossy().into_owned(),
            entries,
            entries_truncated,
            opened: self.opened_entries(),
        }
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
        self.secrets_stamp = stamp(&self.dirs.secrets_path());
        Ok(())
    }

    pub fn remove_secret(&mut self, name: &str) -> Result<bool, ConfigError> {
        let removed = self.secrets.remove(name)?;
        self.scrubber = self.secrets.scrubber();
        self.secrets_stamp = stamp(&self.dirs.secrets_path());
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
        self.decide_owned(None, op, false)
    }

    /// Like [`Engine::decide`], recording `owner` (the operation's id) with a question so that
    /// [`Engine::cancel_owner`] can drop it when the operation is cancelled.
    pub fn decide_for(&mut self, owner: u64, req: &EffectRequest) -> Decision {
        self.decide_owned(Some(owner), &Operation::from_request(req), false)
    }

    /// Like [`Engine::decide_op`], recording `owner` with a question (see
    /// [`Engine::decide_for`]).
    pub fn decide_op_for(&mut self, owner: u64, op: &Operation) -> Decision {
        self.decide_owned(Some(owner), op, false)
    }

    /// Like [`Engine::decide_op_for`] for a request made while untrusted content is in the
    /// mind's context: the decision asks where it would have allowed (see [`Env::untrusted`]).
    /// The mark is remembered with a question, so the decision that follows an answer keeps it.
    pub fn decide_op_marked(&mut self, owner: u64, op: &Operation, untrusted: bool) -> Decision {
        self.decide_owned(Some(owner), op, untrusted)
    }

    /// Drops the questions still pending for operation `owner` (it was cancelled); returns how
    /// many.
    pub fn cancel_owner(&mut self, owner: u64) -> usize {
        let before = self.pending.len();
        self.pending.retain(|_, p| p.owner != Some(owner));
        before - self.pending.len()
    }

    /// Drops a pending question (the user dismissed the prompt).
    pub fn forget_question(&mut self, id: u64) -> bool {
        self.pending.remove(&id).is_some()
    }

    /// Drops the questions nobody answered within the time to live; returns how many.
    pub fn expire_questions(&mut self) -> usize {
        let ttl = self.question_ttl;
        let before = self.pending.len();
        self.pending.retain(|_, p| p.asked.elapsed() < ttl);
        before - self.pending.len()
    }

    /// How many questions wait for an answer.
    pub fn pending_questions(&self) -> usize {
        self.pending.len()
    }

    fn decide_owned(&mut self, owner: Option<u64>, op: &Operation, untrusted: bool) -> Decision {
        self.refresh();
        self.expire_questions();
        let opened: Vec<PathBuf> = self.opened_folders().into_iter().map(|f| f.path).collect();
        let mut decision = {
            let env = Env {
                host: &self.host,
                config: &self.config,
                dirs: &self.dirs,
                secrets: &self.secrets,
                approvals: &self.approvals,
                once: &self.once,
                resolver: self.resolver.as_ref(),
                hostfull_means_default: self.hostfull_default,
                untrusted,
                opened: &opened,
                named: &self.named,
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
            if let Some(folder) = &a.opens
                && !self.opened_once.contains(folder)
            {
                self.opened_once.push(folder.clone());
            }
        }
        if let Decision::Ask(q) = &mut decision {
            q.id = self.next_question;
            self.next_question += 1;
            self.pending.insert(
                q.id,
                Pending {
                    question: q.clone(),
                    owner,
                    asked: Instant::now(),
                    untrusted,
                },
            );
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
            Operation::OpenFolder { path, .. } => format!("open folder {path}"),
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
        question_id: u64,
        answer: Answer,
    ) -> Result<(Option<ConfigChange>, Decision), ConfigError> {
        self.expire_questions();
        let Some(pending) = self.pending.get(&question_id) else {
            return Err(ConfigError(
                "that question is not pending any more (it expired, was answered or was cancelled)"
                    .into(),
            ));
        };
        if !pending.question.offered.answers().contains(&answer) {
            return Err(ConfigError(format!(
                "{answer:?} is not offered for this question"
            )));
        }
        let Pending {
            question,
            owner,
            untrusted,
            ..
        } = self.pending.remove(&question_id).expect("checked above");
        let question = &question;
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
            Answer::AlwaysHere if matches!(op, Operation::OpenFolder { .. }) => {
                // "Always" for a folder: keep it open, with mode `auto` (`readonly` where the
                // mode in force for it is already readonly), in permissions.toml.
                if let Operation::OpenFolder { path, .. } = &op
                    && let Some(target) = self.resolver.resolve(Path::new(path))
                {
                    let mode =
                        match resolve_mode(&self.config, &target, self.resolver.as_ref()).mode {
                            Mode::Readonly => Mode::Readonly,
                            _ => Mode::Auto,
                        };
                    change = Some(self.set_mode(&Scope::Folder(target), mode)?);
                }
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
        let decision = self.decide_owned(owner, &op, untrusted);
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
        let search_dir = match req {
            EffectRequest::Search { dir, .. } => Some(Path::new(dir.as_str())),
            _ => None,
        };
        let dz = match search_dir {
            Some(dir) => self.mode_for(dir),
            None => self.mode_in_force().mode,
        } == Mode::Dangerzone;
        let folder = match req {
            EffectRequest::FolderOpen { path, .. } => Some(self.folder_response(path)),
            _ => None,
        };
        let (request, secret_env) = match (&allowed.plan, req) {
            (Some(plan), EffectRequest::Exec { .. }) => (
                plan.prepare_request(req),
                self.secrets.injection(&plan.secrets),
            ),
            _ => (req.clone(), Vec::new()),
        };
        Prepared {
            folder,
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

/// The hands that carry out what the engine allowed. [`agd_effector::Host`] is the real one;
/// golem's executor tests put a counting one in its place.
pub trait Hands: Send + Sync {
    fn execute<'a>(
        &'a self,
        op_id: u64,
        req: EffectRequest,
    ) -> Pin<Box<dyn Future<Output = EffectResponse> + Send + 'a>>;

    /// Runs a command with the plan's confinement (home hidden, `.git` and workspace options).
    fn execute_planned<'a>(
        &'a self,
        op_id: u64,
        req: EffectRequest,
        confinement: LocalConfinement,
        options: ConfineOptions,
    ) -> Pin<Box<dyn Future<Output = EffectResponse> + Send + 'a>>;

    /// Like [`Hands::execute`] / [`Hands::execute_planned`] (the confinement is `None` for an
    /// unconfined command), reporting an `Exec`'s process-group id right after spawn. The
    /// default ignores the observer.
    fn execute_observed<'a>(
        &'a self,
        op_id: u64,
        req: EffectRequest,
        confinement: Option<(LocalConfinement, ConfineOptions)>,
        _on_spawned: &'a (dyn Fn(Option<u32>) + Send + Sync),
    ) -> Pin<Box<dyn Future<Output = EffectResponse> + Send + 'a>> {
        match confinement {
            Some((conf, options)) => self.execute_planned(op_id, req, conf, options),
            None => self.execute(op_id, req),
        }
    }
}

impl Hands for Host {
    fn execute<'a>(
        &'a self,
        op_id: u64,
        req: EffectRequest,
    ) -> Pin<Box<dyn Future<Output = EffectResponse> + Send + 'a>> {
        Box::pin(Host::execute(self, op_id, req))
    }

    fn execute_planned<'a>(
        &'a self,
        op_id: u64,
        req: EffectRequest,
        confinement: LocalConfinement,
        options: ConfineOptions,
    ) -> Pin<Box<dyn Future<Output = EffectResponse> + Send + 'a>> {
        Box::pin(Host::execute_planned(
            self,
            op_id,
            req,
            confinement,
            options,
        ))
    }

    fn execute_observed<'a>(
        &'a self,
        op_id: u64,
        req: EffectRequest,
        confinement: Option<(LocalConfinement, ConfineOptions)>,
        on_spawned: &'a (dyn Fn(Option<u32>) + Send + Sync),
    ) -> Pin<Box<dyn Future<Output = EffectResponse> + Send + 'a>> {
        Box::pin(Host::execute_observed(
            self,
            op_id,
            req,
            confinement,
            on_spawned,
        ))
    }
}

/// An allowed request, ready to run. See [`Prepared::run`].
pub struct Prepared {
    /// The answer to an allowed `FolderOpen` (nothing runs on the hands for it).
    folder: Option<EffectResponse>,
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
        self.run_on(host, op_id).await
    }

    /// [`Prepared::run`] over any [`Hands`].
    pub async fn run_on(self, host: &dyn Hands, op_id: u64) -> EffectResponse {
        self.run_observed(host, op_id, None).await
    }

    /// [`Prepared::run_on`], reporting the process-group id of a command right after spawn
    /// through `on_spawned`.
    pub async fn run_observed(
        self,
        host: &dyn Hands,
        op_id: u64,
        on_spawned: Option<&(dyn Fn(Option<u32>) + Send + Sync)>,
    ) -> EffectResponse {
        let Prepared {
            folder,
            mut request,
            plan,
            secret_env,
            scrubber,
            journal,
            filter,
        } = self;
        if let Some(resp) = folder {
            return resp;
        }
        match &mut request {
            EffectRequest::FsWrite { path, .. } => {
                let target = PathBuf::from(path.clone());
                let id = match journal.record(&target, ChangeKind::Write) {
                    Ok(id) => id,
                    Err(e) => {
                        return EffectResponse::Error {
                            code: EffectErrorCode::DeniedByGuard,
                            message: format!(
                                "refused: the change could not be journalled for undo ({e})"
                            ),
                        };
                    }
                };
                let resp = host.execute(op_id, request).await;
                journal.seal(id, &target);
                resp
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
                let mut resp = match (on_spawned, plan.local_confinement()) {
                    (Some(observer), conf) => {
                        let conf = conf.map(|c| (c, plan.confine_options()));
                        host.execute_observed(op_id, request, conf, observer).await
                    }
                    (None, Some(conf)) => {
                        host.execute_planned(op_id, request, conf, plan.confine_options())
                            .await
                    }
                    (None, None) => host.execute(op_id, request).await,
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
    if let EffectResponse::Exec {
        stdout,
        stderr,
        truncated,
        ..
    } = resp
    {
        for out in [stdout, stderr] {
            if let Ok(bytes) = out.to_bytes() {
                let mut clean = scrubber.scrub_bytes(&bytes);
                if *truncated {
                    // The size cap may have cut a secret in half: drop what looks like its start.
                    clean = scrubber.trim_partial_tail(&clean);
                }
                *out = FileContent::from_bytes(clean);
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
