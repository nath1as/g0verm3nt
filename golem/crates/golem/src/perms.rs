//! golem's handle on the permission engine: one [`Engine`] per process (behind a mutex shared by
//! the executor and the interface), opened over the files in `$XDG_CONFIG_HOME/golem/` and
//! `$XDG_STATE_HOME/golem/`, and the operations behind `/permissions`, `/undo` and `/secret`.
//!
//! The interface itself (`App`) never touches this: it asks through [`crate::tui::UserAction`]s
//! and the session loop carries them out here, then hands the result back as plain data
//! ([`crate::permissions::PermData`] and friends).

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use agd_effector::Host;
use agd_permissions::journal::{ChangeKind, Drift, JournalEntry};
use agd_permissions::{
    Config, Dirs, Engine, Mode, ModeInfo, ModeSource, Rule, Scope, dangerzone_confirmed,
};

use crate::permissions::{
    DecisionRow, FolderRow, PermData, PermStatus, RuleGroup, RuleRow, UndoRow, mode_words,
};

/// Golem's workspace-wide permission state: the engine and the host it decides for.
#[derive(Clone)]
pub struct Perms {
    engine: Arc<Mutex<Engine>>,
    host: Arc<Host>,
}

fn lock(m: &Mutex<Engine>) -> MutexGuard<'_, Engine> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Perms {
    /// Opens the engine for `workspace` (probing the sandbox), migrating `guard.toml` once. A
    /// broken `permissions.toml` or `secrets.toml` is an error: golem never falls back to
    /// something looser.
    pub fn open(workspace: &Path) -> Result<Self, String> {
        let dirs = Dirs::from_env().ok_or("cannot determine golem's directories (no HOME)")?;
        let host_id =
            crate::load_or_create_host_id(&dirs.config).map_err(|e| format!("host id: {e}"))?;
        let host = Arc::new(Host::probe(workspace).with_host_id(host_id));
        Self::open_in(dirs, host)
    }

    /// [`Perms::open`] over given directories and host (tests).
    pub fn open_in(dirs: Dirs, host: Arc<Host>) -> Result<Self, String> {
        let engine = Engine::open(dirs, host.info().clone())
            .map_err(|e| e.to_string())?
            .with_hostfull_as_default(true);
        Ok(Self::with_engine(engine, host))
    }

    pub fn with_engine(engine: Engine, host: Arc<Host>) -> Self {
        Self {
            engine: Arc::new(Mutex::new(engine)),
            host,
        }
    }

    pub fn engine(&self) -> &Arc<Mutex<Engine>> {
        &self.engine
    }

    pub fn host(&self) -> &Arc<Host> {
        &self.host
    }

    fn e(&self) -> MutexGuard<'_, Engine> {
        lock(&self.engine)
    }

    fn home(&self) -> std::path::PathBuf {
        std::path::PathBuf::from(&self.e().host().home)
    }

    /// One-time notices (the `guard.toml` migration) and errors from reloading a changed file.
    pub fn take_notices(&self) -> Vec<String> {
        let mut e = self.e();
        e.refresh();
        let mut out = e.take_notices();
        out.extend(e.take_reload_errors());
        out
    }

    /// What the status line shows.
    pub fn status(&self) -> PermStatus {
        let e = self.e();
        let info = e.mode_in_force();
        PermStatus {
            mode: info.mode,
            system: matches!(info.source, ModeSource::System),
            no_sandbox: !e.host().sandbox.bwrap_available,
        }
    }

    /// The data of the `/permissions` overlay.
    pub fn view(&self) -> PermData {
        let mut e = self.e();
        e.refresh();
        let home = std::path::PathBuf::from(&e.host().home);
        let info: ModeInfo = e.mode_in_force();
        let workspace = std::path::PathBuf::from(&e.host().workspace_root);
        let ws = std::fs::canonicalize(&workspace).unwrap_or(workspace);
        let cfg: &Config = e.config();
        let mut rules = Vec::new();
        for (index, rule) in cfg.rules.iter().enumerate() {
            let group = match &rule.folder {
                None => RuleGroup::System,
                Some(f) => {
                    let fp = std::fs::canonicalize(f).unwrap_or_else(|_| f.into());
                    if ws.starts_with(&fp) {
                        RuleGroup::ThisFolder
                    } else {
                        RuleGroup::OtherFolder
                    }
                }
            };
            rules.push(RuleRow {
                index,
                group,
                text: crate::permissions::rule_words(rule, Some(&home)),
                rule: rule.clone(),
            });
        }
        let decisions = e
            .recent_decisions(20)
            .into_iter()
            .rev()
            .map(DecisionRow::from)
            .collect();
        PermData {
            mode_text: mode_words(&info, Some(&home)),
            status: PermStatus {
                mode: info.mode,
                system: matches!(info.source, ModeSource::System),
                no_sandbox: !e.host().sandbox.bwrap_available,
            },
            workspace: crate::view::tilde(&ws.to_string_lossy()),
            folders: folder_rows(&e, &home),
            rules,
            decisions,
        }
    }

    // ---- opened folders ------------------------------------------------------------------

    /// The folders open besides the workspace, for the overlay and `/folder close`.
    pub fn folder_rows(&self) -> Vec<FolderRow> {
        let mut e = self.e();
        e.refresh();
        let home = std::path::PathBuf::from(&e.host().home);
        folder_rows(&e, &home)
    }

    /// `/folder open`: opens a folder for the agent on the user's own say-so. A folder opened
    /// for now lives in this process's engine, which only decides for a daemon that runs its
    /// effects through golem (`executes_here`); for a local daemon the folder is recorded in
    /// `permissions.toml`, which that daemon reads.
    pub fn folder_open(
        &self,
        text: &str,
        always: bool,
        executes_here: bool,
    ) -> Result<String, String> {
        let mut e = self.e();
        let path = absolute(text, e.host());
        let persist = always || !executes_here;
        let f = e.open_folder(&path, persist).map_err(|e| e.to_string())?;
        let home = e.host().home.clone();
        Ok(format!(
            "[folder] {} is open for the agent ({}, {})",
            shown_path(&f.path, &home),
            f.mode,
            if persist { "kept" } else { "until golem ends" }
        ))
    }

    /// `/folder close` and `x` in the overlay.
    pub fn folder_close(&self, text: &str) -> Result<String, String> {
        let mut e = self.e();
        let path = absolute(text, e.host());
        match e.close_folder(&path) {
            Ok(true) => Ok(format!(
                "[folder] {} closed",
                shown_path(&path, &e.host().home)
            )),
            Ok(false) => Err(format!("{} is not an opened folder", path.display())),
            Err(e) => Err(e.to_string()),
        }
    }

    pub fn folder_mode(&self, text: &str, mode: Mode) -> Result<String, String> {
        let mut e = self.e();
        let path = absolute(text, e.host());
        e.set_folder_mode(&path, mode)
            .map(|c| c.summary)
            .map_err(|e| e.to_string())
    }

    /// Records the paths in what the user typed to the agent, so that opening those folders
    /// needs no question. Only text the user typed at this prompt belongs here.
    pub fn note_user_text(&self, text: &str) {
        self.e().note_user_text(text);
    }

    /// The opened folders as sent to a daemon with a client effector.
    pub fn opened_entries(&self) -> Vec<agd_proto::effect::FolderEntry> {
        let mut e = self.e();
        e.refresh();
        e.opened_entries()
    }

    /// The audit log, newest first.
    pub fn audit_log(&self) -> Vec<DecisionRow> {
        self.e()
            .recent_decisions(500)
            .into_iter()
            .rev()
            .map(DecisionRow::from)
            .collect()
    }

    /// Sets the mode for the workspace folder or the system. Dangerzone needs the confirmation
    /// words typed at the confirmation prompt (`typed`); nothing else can supply them.
    pub fn set_mode(&self, mode: Mode, system: bool, typed: &[String]) -> Result<String, String> {
        let mut e = self.e();
        let scope = if system {
            Scope::System
        } else {
            Scope::Folder(std::path::PathBuf::from(&e.host().workspace_root))
        };
        if mode == Mode::Dangerzone {
            let words: Vec<&str> = typed.iter().map(String::as_str).collect();
            if !dangerzone_confirmed(&scope, &words) {
                return Err(
                    "dangerzone needs the confirmation word typed at its own prompt".to_string(),
                );
            }
        }
        let change = e.set_mode(&scope, mode).map_err(|e| e.to_string())?;
        Ok(change.summary)
    }

    pub fn add_rule(&self, rule: Rule) -> Result<String, String> {
        self.e()
            .add_rule(rule)
            .map(|c| c.summary)
            .map_err(|e| e.to_string())
    }

    pub fn edit_rule(&self, index: usize, rule: Rule) -> Result<String, String> {
        self.e()
            .edit_rule(index, rule)
            .map(|c| c.summary)
            .map_err(|e| e.to_string())
    }

    pub fn delete_rule(&self, index: usize) -> Result<String, String> {
        self.e()
            .delete_rule(index)
            .map(|c| c.summary)
            .map_err(|e| e.to_string())
    }

    pub fn undo_config(&self) -> Result<String, String> {
        match self.e().undo_config() {
            Ok(Some(c)) => Ok(c.summary),
            Ok(None) => Err("nothing to undo".to_string()),
            Err(e) => Err(e.to_string()),
        }
    }

    // ---- /undo ---------------------------------------------------------------------------

    /// The journalled changes, newest first, for `/undo list` and its picker.
    pub fn undo_list(&self) -> Vec<UndoRow> {
        let home = self.home();
        let e = self.e();
        e.journal()
            .list()
            .unwrap_or_default()
            .into_iter()
            .map(|j| UndoRow {
                id: j.id,
                time: j.time,
                path: crate::view::tilde(&j.path.to_string_lossy())
                    .replace(&home.to_string_lossy().to_string(), "~"),
                kind: match j.kind {
                    ChangeKind::Write if !j.existed => "create".to_string(),
                    k => k.as_str().to_string(),
                },
                size: j.size,
            })
            .collect()
    }

    /// Resolves what `/undo [n]` names: `None` is the last change, a number the n-th most recent
    /// (1 is the last), `#id` an entry by id.
    pub fn resolve_undo(&self, which: &UndoTarget) -> Result<JournalEntry, String> {
        let list = self.e().journal().list().map_err(|e| e.to_string())?;
        match which {
            UndoTarget::Last => list.into_iter().next(),
            UndoTarget::Nth(n) => n.checked_sub(1).and_then(|i| list.into_iter().nth(i)),
            UndoTarget::Id(id) => list.into_iter().find(|j| j.id == *id),
        }
        .ok_or_else(|| match which {
            UndoTarget::Last => "nothing to undo: no journalled file changes yet".to_string(),
            UndoTarget::Nth(n) => format!("no journalled change number {n}"),
            UndoTarget::Id(_) => "that change is no longer in the journal".to_string(),
        })
    }

    /// Whether the file changed since the journalled write (the UI confirms first).
    pub fn undo_drift(&self, id: u64) -> bool {
        matches!(self.e().journal().drift(id), Ok(Drift::Changed))
    }

    /// Restores one journalled change. The state it replaces is journalled first, so `/undo`
    /// again puts it back.
    pub fn undo(&self, id: u64) -> Result<String, String> {
        let e = self.e();
        let home = e.host().home.clone();
        let r = e.journal().restore(id).map_err(|e| e.to_string())?;
        let shown = crate::view::tilde(&r.entry.path.to_string_lossy());
        let shown = if home.is_empty() {
            shown
        } else {
            shown.replace(&home, "~")
        };
        let what = match (r.entry.kind, r.entry.existed) {
            (ChangeKind::Delete, _) => "deletion undone",
            (ChangeKind::Restore, _) => "restore undone",
            (_, false) => "creation undone (file removed)",
            _ => "write undone",
        };
        Ok(format!(
            "restored {shown} ({what}); /undo again puts back what was replaced"
        ))
    }

    // ---- /secret -------------------------------------------------------------------------

    pub fn secret_add(
        &self,
        name: &str,
        value: &str,
        description: &str,
        provider: Option<&str>,
    ) -> Result<(), String> {
        self.e()
            .add_secret(name, value, description, provider)
            .map_err(|e| e.to_string())
    }

    pub fn secret_remove(&self, name: &str) -> Result<bool, String> {
        self.e().remove_secret(name).map_err(|e| e.to_string())
    }

    /// Names and descriptions (never values) as sent to a daemon with a client effector, sorted
    /// by name. Reloads the file first when it changed.
    pub fn secret_index(&self) -> Vec<agd_proto::SecretEntry> {
        let mut e = self.e();
        e.refresh();
        let mut v: Vec<agd_proto::SecretEntry> = e
            .list_secrets()
            .into_iter()
            .map(|s| agd_proto::SecretEntry {
                name: s.name,
                description: s.description,
            })
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    /// Names and descriptions (never values).
    pub fn secret_list(&self) -> Vec<(String, String, Option<String>)> {
        self.e()
            .list_secrets()
            .into_iter()
            .map(|s| (s.name, s.description, s.provider))
            .collect()
    }
}

fn folder_rows(e: &Engine, home: &std::path::Path) -> Vec<FolderRow> {
    let home_s = home.to_string_lossy();
    e.opened_folders()
        .into_iter()
        .map(|f| FolderRow {
            shown: shown_path(&f.path, &home_s),
            path: f.path.to_string_lossy().into_owned(),
            mode: f.mode,
            persisted: f.source == agd_permissions::FolderSource::Persisted,
        })
        .collect()
}

fn shown_path(p: &Path, home: &str) -> String {
    match p.strip_prefix(home) {
        Ok(rel) if !home.is_empty() && !rel.as_os_str().is_empty() => {
            format!("~/{}", rel.display())
        }
        _ => p.display().to_string(),
    }
}

/// A path as the user typed it: `~` expanded, relative to the workspace.
fn absolute(text: &str, host: &agd_proto::effect::HostInfo) -> std::path::PathBuf {
    let text = text.trim();
    let p = if text == "~" {
        std::path::PathBuf::from(&host.home)
    } else if let Some(rest) = text.strip_prefix("~/") {
        Path::new(&host.home).join(rest)
    } else {
        std::path::PathBuf::from(text)
    };
    if p.is_absolute() {
        p
    } else {
        Path::new(&host.workspace_root).join(p)
    }
}

/// What `/undo` was asked to restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum UndoTarget {
    /// The last journalled change.
    Last,
    /// The n-th most recent (1 is the last).
    Nth(usize),
    /// A journal entry by id (what the picker chooses).
    Id(u64),
}

// ============================================================================
// User actions that are about this machine (no daemon needed)
// ============================================================================

use crate::app::App;
use crate::tui::UserAction;

const NO_PERMS: &str = "[permissions] not available: golem could not open its permission files (see the notice at the top)";

/// Carries out the actions about this machine's own permissions, undo journal and secrets.
/// Returns the action back when it is not one of those (it is for the daemon).
pub(crate) fn local_action(
    app: &mut App,
    perms: Option<&Perms>,
    executes_here: bool,
    action: UserAction,
) -> Option<UserAction> {
    use crate::picker::RemoteList;
    let local = matches!(
        action,
        UserAction::PermOpen
            | UserAction::PermSetMode { .. }
            | UserAction::PermAddRule { .. }
            | UserAction::PermEditRule { .. }
            | UserAction::PermDeleteRule { .. }
            | UserAction::PermUndoConfig
            | UserAction::PermAuditLog
            | UserAction::FolderOpen { .. }
            | UserAction::FolderClose { .. }
            | UserAction::PermFolderMode { .. }
            | UserAction::Undo { .. }
            | UserAction::SecretList
            | UserAction::SecretRemove { .. }
            | UserAction::SecretStore { .. }
            | UserAction::LoadChoices(RemoteList::Undo | RemoteList::Secrets | RemoteList::Folders)
    );
    if !local {
        return Some(action);
    }
    let Some(perms) = perms else {
        match &action {
            UserAction::LoadChoices(list) => app.picker_failed(*list, NO_PERMS),
            _ => app.flash_error(NO_PERMS),
        }
        return None;
    };
    // A file edited by hand (or by a local daemon) is picked up first.
    let notices = perms.take_notices();
    if !notices.is_empty() {
        app.flash_error(notices.join("; "));
    }
    let report = |app: &mut App, result: Result<String, String>| {
        match result {
            Ok(text) => app.flash(text),
            Err(text) => app.flash_error(format!("[permissions] {text}")),
        }
        app.perm_refresh(perms.view());
    };
    match action {
        UserAction::PermOpen => app.perm_loaded(perms.view()),
        UserAction::PermSetMode {
            mode,
            system,
            typed,
        } => {
            let result = perms.set_mode(mode, system, &typed);
            report(app, result);
        }
        UserAction::PermAddRule { mut rule, system } => {
            rule.folder = (!system).then(|| perms.host().info().workspace_root.clone());
            let result = perms.add_rule(rule);
            report(app, result);
        }
        UserAction::PermEditRule { index, rule } => {
            let result = perms.edit_rule(index, rule);
            report(app, result);
        }
        UserAction::PermDeleteRule { index } => {
            let result = perms.delete_rule(index);
            report(app, result);
        }
        UserAction::PermUndoConfig => {
            let result = perms.undo_config();
            report(app, result);
        }
        UserAction::PermAuditLog => app.perm_log_loaded(perms.audit_log()),
        UserAction::FolderOpen { path, always } => {
            let result = perms.folder_open(&path, always, executes_here);
            report(app, result);
        }
        UserAction::FolderClose { path } => {
            let result = perms.folder_close(&path);
            report(app, result);
        }
        UserAction::PermFolderMode { path, mode } => {
            let result = perms.folder_mode(&path, mode);
            report(app, result);
        }
        UserAction::Undo { target, force } => {
            let entry = match perms.resolve_undo(&target) {
                Ok(e) => e,
                Err(e) => {
                    app.flash(format!("[undo] {e}"));
                    return None;
                }
            };
            if !force && perms.undo_drift(entry.id) {
                let name = entry
                    .path
                    .file_name()
                    .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                app.confirm_undo(
                    entry.id,
                    format!(
                        "{} changed since golem wrote it. Restore the older version anyway? (y/n; what is there now is journalled, so /undo brings it back)",
                        agd_permissions::paths::sanitize(&name)
                    ),
                );
                return None;
            }
            match perms.undo(entry.id) {
                Ok(text) => app.flash(text),
                Err(e) => app.flash_error(format!("[undo] {e}")),
            }
        }
        UserAction::SecretList => {
            let list = perms.secret_list();
            if list.is_empty() {
                app.flash("[secret] no secrets stored (/secret add NAME)");
            } else {
                let mut lines = vec!["[secret] names and descriptions (values are never shown):".to_string()];
                for (name, description, provider) in list {
                    let mut line = format!("  {name}");
                    if !description.is_empty() {
                        line.push_str(&format!("  {}", agd_permissions::paths::sanitize(&description)));
                    }
                    if let Some(p) = provider {
                        line.push_str(&format!("  [key for {p}]"));
                    }
                    lines.push(line);
                }
                app.local_output(lines);
            }
        }
        UserAction::SecretRemove { name } => match perms.secret_remove(&name) {
            Ok(true) => app.flash(format!("[secret] {name} removed")),
            Ok(false) => app.flash_error(format!("[secret] no secret named {name}")),
            Err(e) => app.flash_error(format!("[secret] {e}")),
        },
        UserAction::SecretStore {
            name,
            secret,
            description,
        } => match perms.secret_add(&name, secret.expose(), &description, None) {
            Ok(()) => app.flash(format!(
                "[secret] {name} stored: commands can use it by name (you are asked), the agent never sees it"
            )),
            Err(e) => app.flash_error(format!(
                "[secret] {}",
                e.replace(secret.expose(), "<redacted>")
            )),
        },
        UserAction::LoadChoices(list @ RemoteList::Undo) => {
            let rows = perms.undo_list();
            if rows.is_empty() {
                app.picker_failed(list, "[undo] nothing to undo: no journalled file changes yet");
            } else {
                app.picker_loaded(list, crate::picker::undo_choices(&rows));
            }
        }
        UserAction::LoadChoices(list @ RemoteList::Folders) => {
            let rows = perms.folder_rows();
            if rows.is_empty() {
                app.picker_failed(list, "[folder] no folders are open besides the workspace");
            } else {
                app.picker_loaded(list, crate::picker::folder_choices(&rows));
            }
        }
        UserAction::LoadChoices(list @ RemoteList::Secrets) => {
            let names = perms.secret_list();
            if names.is_empty() {
                app.picker_failed(list, "[secret] no secrets stored");
            } else {
                app.picker_loaded(list, crate::picker::secret_choices(&names));
            }
        }
        other => return Some(other),
    }
    None
}
