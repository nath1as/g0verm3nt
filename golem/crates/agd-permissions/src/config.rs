//! `permissions.toml`: the model, strict parsing, atomic writes, changes with undo, mode
//! resolution and the one-time migration from `guard.toml`.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::glob::{self, GlobMode};
use crate::paths::{PathResolver, normalize_lexical};
use crate::util::atomic_write_private;

/// A configuration error: unreadable file, invalid TOML, unknown field, invalid rule. The engine
/// never falls back to a looser setting because of one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError(pub String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

fn err<T>(msg: impl Into<String>) -> Result<T, ConfigError> {
    Err(ConfigError(msg.into()))
}

/// How much of the machine the agent owns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Observes: reads inside the workspace, nothing is written.
    Readonly,
    /// Works within the folder (default).
    #[default]
    Auto,
    /// Owns the folder or the system.
    Dangerzone,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Readonly => "readonly",
            Mode::Auto => "auto",
            Mode::Dangerzone => "dangerzone",
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Read,
    Write,
    Delete,
    Exec,
    Network,
    Secret,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Action::Read => "read",
            Action::Write => "write",
            Action::Delete => "delete",
            Action::Exec => "exec",
            Action::Network => "network",
            Action::Secret => "secret",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleDecision {
    Allow,
    Ask,
    Deny,
}

impl RuleDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            RuleDecision::Allow => "allow",
            RuleDecision::Ask => "ask",
            RuleDecision::Deny => "deny",
        }
    }
}

/// The most permissive confinement an `exec` rule allows the command to run with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxKind {
    /// Writes only inside the workspace, home hidden, no network.
    Confined,
    /// As `confined`, with the network left on.
    ConfinedNet,
    /// No sandbox.
    Unconfined,
}

impl SandboxKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SandboxKind::Confined => "confined",
            SandboxKind::ConfinedNet => "confined-net",
            SandboxKind::Unconfined => "unconfined",
        }
    }
}

/// One rule of `permissions.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub action: Action,
    /// Command glob for `exec` and `network`; path glob for file actions; secret name (glob)
    /// for `secret`. Optional only for `network` (every command).
    #[serde(rename = "match", default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    pub decision: RuleDecision,
    /// Applies only while the workspace is this folder or inside it; global when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// `exec` rules only: the most permissive confinement the rule allows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxKind>,
    /// `secret` rules only: binds the secret to a command glob (every command when absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

impl Rule {
    pub fn new(action: Action, pattern: impl Into<String>, decision: RuleDecision) -> Self {
        Self {
            action,
            pattern: Some(pattern.into()),
            decision,
            folder: None,
            sandbox: None,
            command: None,
        }
    }

    pub fn in_folder(mut self, folder: impl Into<String>) -> Self {
        self.folder = Some(folder.into());
        self
    }

    pub fn with_sandbox(mut self, sandbox: SandboxKind) -> Self {
        self.sandbox = Some(sandbox);
        self
    }

    pub fn for_command(mut self, command: impl Into<String>) -> Self {
        self.command = Some(command.into());
        self
    }

    /// A rule in one line without its scope: `allow exec "cargo test*" sandbox=confined`.
    pub fn words(&self) -> String {
        let mut s = format!("{} {}", self.decision.as_str(), self.action.as_str());
        if let Some(p) = &self.pattern {
            s.push_str(&format!(" {p:?}"));
        }
        if let Some(c) = &self.command {
            s.push_str(&format!(" for {c:?}"));
        }
        if let Some(k) = self.sandbox {
            s.push_str(&format!(" sandbox={}", k.as_str()));
        }
        s
    }

    /// The exact rule an answer creates, with where it applies, as shown in an approval box:
    /// `allow exec "make" sandbox=confined · in ~/proj` (`home` shortens a folder path).
    pub fn line(&self, home: Option<&Path>) -> String {
        let scope = match &self.folder {
            Some(f) => {
                let shown = match home.map(|h| Path::new(f).strip_prefix(h)) {
                    Some(Ok(rel)) if rel.as_os_str().is_empty() => "~".to_string(),
                    Some(Ok(rel)) => format!("~/{}", rel.display()),
                    _ => f.clone(),
                };
                format!("in {shown}")
            }
            None => "everywhere".to_string(),
        };
        format!("{} · {scope}", self.words())
    }

    /// One line for `/permissions` and the audit log.
    pub fn describe(&self) -> String {
        let mut s = format!("{} {}", self.decision.as_str(), self.action.as_str());
        if let Some(p) = &self.pattern {
            s.push_str(&format!(" {p:?}"));
        }
        if let Some(c) = &self.command {
            s.push_str(&format!(" for {c:?}"));
        }
        if let Some(k) = self.sandbox {
            s.push_str(&format!(" sandbox={}", k.as_str()));
        }
        match &self.folder {
            Some(f) => s.push_str(&format!(" in {f}")),
            None => s.push_str(" (system)"),
        }
        s
    }

    fn validate(&self) -> Result<(), ConfigError> {
        let what = self.describe();
        match (self.action, self.pattern.as_deref()) {
            (Action::Network, None) => {}
            (_, Some(p)) if !p.is_empty() => {}
            _ => return err(format!("rule needs a non-empty match: {what}")),
        }
        if self.sandbox.is_some() && self.action != Action::Exec {
            return err(format!("only exec rules take a sandbox: {what}"));
        }
        if self.command.as_deref().is_some_and(str::is_empty) {
            return err(format!("empty command in rule: {what}"));
        }
        if self.command.is_some() && self.action != Action::Secret {
            return err(format!("only secret rules take a command: {what}"));
        }
        if let Some(f) = &self.folder
            && !Path::new(f).is_absolute()
        {
            return err(format!("rule folder must be an absolute path: {what}"));
        }
        Ok(())
    }
}

/// Per-folder settings, keyed by the folder's canonical path in `permissions.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderConfig {
    pub mode: Mode,
}

/// An entry of the extensible destructive-pattern list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DestructivePattern {
    /// Glob over the normalised simple command (`program arg arg ...`, lower case, wrappers
    /// such as `sudo` removed), `*` matches anything.
    #[serde(rename = "match")]
    pub pattern: String,
    pub reason: String,
}

/// Common tool directories a confined command may read although its home directory is hidden,
/// used when the configuration has no `sandbox_read` key.
pub const DEFAULT_SANDBOX_READ: &[&str] = &[
    "~/.cargo",
    "~/.rustup",
    "~/.gitconfig",
    "~/.config/git",
    "~/.local/bin",
    "~/.local/share/fnm",
    "~/.local/share/pnpm",
    "~/.local/share/mise",
    "~/.nvm",
    "~/.pyenv",
    "~/.bun",
    "~/.deno",
    "~/go",
    "~/.npm",
    "~/.cache/pip",
    "~/.cache/uv",
];

/// The contents of `permissions.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// System-wide mode (default `auto`).
    #[serde(default)]
    pub mode: Mode,
    /// Paths (absolute or `~/...`) a confined command can still read although its home directory
    /// is hidden. `None` (key absent) means [`DEFAULT_SANDBOX_READ`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_read: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub folders: BTreeMap<String, FolderConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<Rule>,
    /// Extra destructive patterns, added to the built-in list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub destructive: Vec<DestructivePattern>,
}

/// Where a setting applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    System,
    Folder(PathBuf),
}

/// The result of an edit: persist `after`; `before` is what an undo restores.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigChange {
    pub before: Config,
    pub after: Config,
    /// A short description for `/permissions` and the audit log.
    pub summary: String,
}

impl Config {
    pub fn from_toml(text: &str) -> Result<Self, ConfigError> {
        let cfg: Config = toml::from_str(text).map_err(|e| ConfigError(e.to_string()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn to_toml(&self) -> Result<String, ConfigError> {
        toml::to_string_pretty(self).map_err(|e| ConfigError(e.to_string()))
    }

    /// Reads `path`. A missing file is the default configuration; an unreadable or invalid one
    /// is an error (never a silent fallback to something looser).
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                Self::from_toml(&text).map_err(|e| ConfigError(format!("{}: {e}", path.display())))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => err(format!("{}: {e}", path.display())),
        }
    }

    /// Writes the file atomically with mode `0600`.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        let text = self.to_toml()?;
        atomic_write_private(path, text.as_bytes())
            .map_err(|e| ConfigError(format!("{}: {e}", path.display())))
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        for key in self.folders.keys() {
            if !Path::new(key).is_absolute() {
                return err(format!("folder '{key}' must be an absolute path"));
            }
        }
        for rule in &self.rules {
            rule.validate()?;
        }
        for d in &self.destructive {
            if d.pattern.is_empty() || d.reason.is_empty() {
                return err("a destructive pattern needs a match and a reason");
            }
        }
        Ok(())
    }

    /// The `sandbox_read` list in force, `~/` not yet expanded.
    pub fn sandbox_read_list(&self) -> Vec<String> {
        match &self.sandbox_read {
            Some(list) => list.clone(),
            None => DEFAULT_SANDBOX_READ
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        }
    }

    // ---- edits: each returns the change to persist ---------------------------------------

    fn change(&self, after: Config, summary: String) -> Result<ConfigChange, ConfigError> {
        after.validate()?;
        Ok(ConfigChange {
            before: self.clone(),
            after,
            summary,
        })
    }

    /// Sets the mode for a folder or the whole system.
    pub fn set_mode(&self, scope: &Scope, mode: Mode) -> Result<ConfigChange, ConfigError> {
        let mut after = self.clone();
        let summary = match scope {
            Scope::System => {
                after.mode = mode;
                format!("system mode set to {mode}")
            }
            Scope::Folder(path) => {
                let key = canonical_key(path)?;
                after.folders.insert(key.clone(), FolderConfig { mode });
                format!("mode of {key} set to {mode}")
            }
        };
        self.change(after, summary)
    }

    /// Removes a folder's own mode so it inherits again.
    pub fn clear_folder_mode(&self, path: &Path) -> Result<ConfigChange, ConfigError> {
        let key = canonical_key(path)?;
        let mut after = self.clone();
        if after.folders.remove(&key).is_none() {
            return err(format!("no mode is set for {key}"));
        }
        self.change(after, format!("mode of {key} cleared"))
    }

    pub fn add_rule(&self, rule: Rule) -> Result<ConfigChange, ConfigError> {
        let mut after = self.clone();
        let summary = format!("rule added: {}", rule.describe());
        if after.rules.contains(&rule) {
            return err("that rule already exists");
        }
        after.rules.push(rule);
        self.change(after, summary)
    }

    pub fn edit_rule(&self, index: usize, rule: Rule) -> Result<ConfigChange, ConfigError> {
        let mut after = self.clone();
        let Some(slot) = after.rules.get_mut(index) else {
            return err(format!("no rule number {index}"));
        };
        let summary = format!("rule edited: {} -> {}", slot.describe(), rule.describe());
        *slot = rule;
        self.change(after, summary)
    }

    pub fn delete_rule(&self, index: usize) -> Result<ConfigChange, ConfigError> {
        let mut after = self.clone();
        if index >= after.rules.len() {
            return err(format!("no rule number {index}"));
        }
        let gone = after.rules.remove(index);
        self.change(after, format!("rule deleted: {}", gone.describe()))
    }
}

/// The deliberate-confirmation protocol for dangerzone: the word to type and how many times
/// (once for a folder, twice for the whole system). The UI asks; this states the requirement.
pub fn dangerzone_confirmation(scope: &Scope) -> (&'static str, usize) {
    match scope {
        Scope::System => ("dangerzone", 2),
        Scope::Folder(_) => ("dangerzone", 1),
    }
}

/// Whether the typed answers satisfy [`dangerzone_confirmation`].
pub fn dangerzone_confirmed(scope: &Scope, typed: &[&str]) -> bool {
    let (word, times) = dangerzone_confirmation(scope);
    typed.len() >= times && typed.iter().take(times).all(|t| t.trim() == word)
}

/// A folder key: the canonical path when it exists, else the lexically normalised absolute path.
pub fn canonical_key(path: &Path) -> Result<String, ConfigError> {
    if !path.is_absolute() {
        return err(format!("'{}' is not an absolute path", path.display()));
    }
    let p = std::fs::canonicalize(path).unwrap_or_else(|_| normalize_lexical(path));
    Ok(p.to_string_lossy().into_owned())
}

// ============================================================================
// Mode resolution
// ============================================================================

/// Where the mode in force comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModeSource {
    System,
    Folder(PathBuf),
}

/// The mode in force and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeInfo {
    pub mode: Mode,
    pub source: ModeSource,
}

impl ModeInfo {
    /// `auto · system` or `auto · from folder ~/Code/proj` (`home` shortens the path).
    pub fn describe(&self, home: Option<&Path>) -> String {
        match &self.source {
            ModeSource::System => format!("{} · system", self.mode),
            ModeSource::Folder(p) => {
                let shown = match home.and_then(|h| p.strip_prefix(h).ok()) {
                    Some(rel) => format!("~/{}", rel.display()),
                    None => p.display().to_string(),
                };
                format!("{} · from folder {shown}", self.mode)
            }
        }
    }
}

/// The mode for `workspace`: the nearest configured parent folder of its canonical path (a
/// symlinked workspace resolves first), else the system mode. A stricter folder mode inside a
/// system-wide dangerzone therefore wins there. Nothing is read from the workspace itself.
pub fn resolve_mode(config: &Config, workspace: &Path, resolver: &dyn PathResolver) -> ModeInfo {
    let ws = resolver
        .resolve(workspace)
        .unwrap_or_else(|| workspace.to_path_buf());
    let mut best: Option<(usize, PathBuf, Mode)> = None;
    for (key, folder) in &config.folders {
        let key_path = PathBuf::from(key);
        let canon = resolver.resolve(&key_path).unwrap_or(key_path);
        if ws.starts_with(&canon) {
            let depth = canon.components().count();
            if best.as_ref().is_none_or(|(d, _, _)| depth > *d) {
                best = Some((depth, canon, folder.mode));
            }
        }
    }
    match best {
        Some((_, path, mode)) => ModeInfo {
            mode,
            source: ModeSource::Folder(path),
        },
        None => ModeInfo {
            mode: config.mode,
            source: ModeSource::System,
        },
    }
}

// ============================================================================
// Rule lookup
// ============================================================================

/// A rule that applies to a request, with how far its scope is from the workspace.
#[derive(Debug, Clone)]
pub(crate) struct Found<'a> {
    pub rule: &'a Rule,
    /// 0 for system rules, otherwise the depth of the rule's folder (deeper is nearer).
    pub scope_depth: usize,
    pub specificity: usize,
}

/// Rules of `action` that apply to a workspace and whose pattern `test` accepts (returning the
/// pattern's specificity).
pub(crate) fn applicable<'a>(
    config: &'a Config,
    workspace: &Path,
    resolver: &dyn PathResolver,
    action: Action,
    test: impl Fn(&Rule) -> Option<usize>,
) -> Vec<Found<'a>> {
    let ws = resolver
        .resolve(workspace)
        .unwrap_or_else(|| workspace.to_path_buf());
    let mut out = Vec::new();
    for rule in config.rules.iter().filter(|r| r.action == action) {
        let scope_depth = match &rule.folder {
            None => 0,
            Some(f) => {
                let fp = PathBuf::from(f);
                let canon = resolver.resolve(&fp).unwrap_or(fp);
                if !ws.starts_with(&canon) {
                    continue;
                }
                canon.components().count()
            }
        };
        if let Some(specificity) = test(rule) {
            out.push(Found {
                rule,
                scope_depth,
                specificity,
            });
        }
    }
    out
}

/// The decisive non-deny rule: nearest scope first (folders before the system), then the most
/// specific match, `ask` beating `allow` on a tie.
pub(crate) fn best<'a>(found: &[Found<'a>]) -> Option<&'a Rule> {
    let rank = |f: &Found<'a>| {
        (
            f.scope_depth,
            f.specificity,
            usize::from(f.rule.decision == RuleDecision::Ask),
        )
    };
    found
        .iter()
        .filter(|f| f.rule.decision != RuleDecision::Deny)
        .max_by_key(|f| rank(f))
        .map(|f| f.rule)
}

pub(crate) fn first_deny<'a>(found: &[Found<'a>]) -> Option<&'a Rule> {
    found
        .iter()
        .find(|f| f.rule.decision == RuleDecision::Deny)
        .map(|f| f.rule)
}

/// Match test for a rule over a path (resolved, absolute): see the crate docs for the forms.
pub(crate) fn path_rule_specificity(
    rule: &Rule,
    path: &Path,
    workspace: &Path,
    home: &Path,
) -> Option<usize> {
    let pattern = rule.pattern.as_deref()?;
    let abs = path.to_string_lossy();
    let spec = |p: &str| glob::specificity(p, GlobMode::Path);
    if let Some(rest) = pattern.strip_prefix("~/") {
        let full = format!("{}/{rest}", home.display());
        return glob::matches(&full, &abs, GlobMode::Path).then(|| spec(&full));
    }
    if pattern.starts_with('/') {
        return glob::matches(pattern, &abs, GlobMode::Path).then(|| spec(pattern));
    }
    if !pattern.contains('/') {
        let base = path.file_name()?.to_string_lossy();
        return glob::matches(pattern, &base, GlobMode::Path).then(|| spec(pattern));
    }
    if let Ok(rel) = path.strip_prefix(workspace)
        && glob::matches(pattern, &rel.to_string_lossy(), GlobMode::Path)
    {
        return Some(spec(pattern));
    }
    (pattern.starts_with("**/") && glob::matches(pattern, &abs, GlobMode::Path))
        .then(|| spec(pattern))
}

/// Match test for a command glob.
pub(crate) fn command_specificity(pattern: &str, command: &str) -> Option<usize> {
    glob::matches(pattern, command, GlobMode::Command)
        .then(|| glob::specificity(pattern, GlobMode::Command))
}

// ============================================================================
// History (undo of config changes)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryFile {
    #[serde(default)]
    entries: Vec<HistoryEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryEntry {
    summary: String,
    /// The configuration before the change, as TOML.
    before: String,
}

/// The stack of previous configurations behind `u` in `/permissions`, kept on disk next to the
/// configuration (so it survives a restart), at most [`ConfigHistory::LIMIT`] deep.
#[derive(Debug, Clone, Default)]
pub struct ConfigHistory {
    path: Option<PathBuf>,
    entries: Vec<HistoryEntry>,
}

impl ConfigHistory {
    pub const LIMIT: usize = 20;

    pub fn in_memory() -> Self {
        Self::default()
    }

    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let entries = match std::fs::read_to_string(path) {
            Ok(text) => {
                toml::from_str::<HistoryFile>(&text)
                    .map_err(|e| ConfigError(format!("{}: {e}", path.display())))?
                    .entries
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return err(format!("{}: {e}", path.display())),
        };
        Ok(Self {
            path: Some(path.to_path_buf()),
            entries,
        })
    }

    fn save(&self) -> Result<(), ConfigError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let text = toml::to_string_pretty(&HistoryFile {
            entries: self.entries.clone(),
        })
        .map_err(|e| ConfigError(e.to_string()))?;
        atomic_write_private(path, text.as_bytes())
            .map_err(|e| ConfigError(format!("{}: {e}", path.display())))
    }

    /// Records the configuration a change replaced.
    pub fn push(&mut self, change: &ConfigChange) -> Result<(), ConfigError> {
        self.entries.push(HistoryEntry {
            summary: change.summary.clone(),
            before: change.before.to_toml()?,
        });
        let excess = self.entries.len().saturating_sub(Self::LIMIT);
        self.entries.drain(..excess);
        self.save()
    }

    /// Pops the last change: returns the change that restores the previous configuration.
    pub fn pop(&mut self, current: &Config) -> Result<Option<ConfigChange>, ConfigError> {
        let Some(entry) = self.entries.last().cloned() else {
            return Ok(None);
        };
        let before = Config::from_toml(&entry.before)?;
        self.entries.pop();
        self.save()?;
        Ok(Some(ConfigChange {
            before: current.clone(),
            after: before,
            summary: format!("undone: {}", entry.summary),
        }))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

// ============================================================================
// Migration from guard.toml
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LegacyExec {
    #[default]
    Sandboxed,
    Ask,
    Trust,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyAlways {
    workspace: String,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    argv: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyGuard {
    #[serde(default)]
    roots: Vec<String>,
    #[serde(default)]
    exec: LegacyExec,
    #[serde(default)]
    sandbox_read: Option<Vec<String>>,
    #[serde(default)]
    always: Vec<LegacyAlways>,
}

/// Converts the text of a `guard.toml` into a [`Config`]:
///
/// * `roots` become system rules allowing read and write of everything below each root (they
///   were "treated like the workspace");
/// * `exec = "ask"` becomes the system rule `ask exec *`; `exec = "trust"` becomes
///   `allow exec * sandbox = "unconfined"`;
/// * each `always` entry becomes `allow exec <exact command>` in its workspace folder with
///   `sandbox = "unconfined"` (the old rule allowed the command however it was sandboxed);
/// * `sandbox_read` is copied.
pub fn migrate_guard_text(text: &str) -> Result<Config, ConfigError> {
    let legacy: LegacyGuard =
        toml::from_str(text).map_err(|e| ConfigError(format!("guard.toml: {e}")))?;
    let mut cfg = Config {
        sandbox_read: legacy.sandbox_read,
        ..Config::default()
    };
    for root in &legacy.roots {
        for action in [Action::Read, Action::Write] {
            cfg.rules.push(Rule::new(
                action,
                format!("{}/**", glob::escape(root.trim_end_matches('/'))),
                RuleDecision::Allow,
            ));
        }
    }
    match legacy.exec {
        LegacyExec::Sandboxed => {}
        LegacyExec::Ask => cfg
            .rules
            .push(Rule::new(Action::Exec, "*", RuleDecision::Ask)),
        LegacyExec::Trust => cfg.rules.push(
            Rule::new(Action::Exec, "*", RuleDecision::Allow).with_sandbox(SandboxKind::Unconfined),
        ),
    }
    for a in &legacy.always {
        let command = match (&a.command, &a.argv) {
            (Some(c), None) => c.clone(),
            (None, Some(argv)) => argv
                .iter()
                .map(|w| crate::paths::quote_word(w))
                .collect::<Vec<_>>()
                .join(" "),
            _ => return err("guard.toml: an always entry needs exactly one of command or argv"),
        };
        cfg.rules.push(
            Rule::new(Action::Exec, glob::escape(&command), RuleDecision::Allow)
                .in_folder(a.workspace.clone())
                .with_sandbox(SandboxKind::Unconfined),
        );
    }
    cfg.validate()?;
    Ok(cfg)
}

/// What [`migrate_guard`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Migration {
    /// `permissions.toml` exists (guard.toml is ignored) or there is no `guard.toml`.
    NotNeeded,
    /// `permissions.toml` was created from `guard.toml`.
    Migrated(Config),
}

/// One-time migration: when `permissions.toml` does not exist and `guard.toml` does, writes
/// `permissions.toml` (atomically, `0600`) from it. `guard.toml` is left in place and ignored
/// from then on. An unreadable or invalid `guard.toml` is an error, never a silent default.
pub fn migrate_guard(guard: &Path, permissions: &Path) -> Result<Migration, ConfigError> {
    if permissions.exists() {
        return Ok(Migration::NotNeeded);
    }
    let text = match std::fs::read_to_string(guard) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Migration::NotNeeded),
        Err(e) => return err(format!("{}: {e}", guard.display())),
    };
    let cfg = migrate_guard_text(&text)?;
    cfg.save(permissions)?;
    Ok(Migration::Migrated(cfg))
}
