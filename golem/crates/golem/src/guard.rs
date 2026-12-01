//! The guard: pure decisions about effect requests that arrive from the server.
//!
//! Every field of an [`EffectRequest`] is untrusted input. [`decide`] maps one request, golem's
//! own host description, the local [`GuardConfig`] and the remembered approvals to a
//! [`Decision`] (see `docs/specs/EFFECTOR.md`, section 6). It performs no I/O of its own: paths
//! are resolved through a [`PathResolver`], which the production executor backs with the real
//! file system.
//!
//! Rules this module enforces:
//!
//! * A path's lexical form is never trusted. A path is judged by its resolved form (symlinks
//!   resolved on the nearest existing ancestor); a path that cannot be resolved, is not
//!   absolute, or has a `..` after its last existing component is denied.
//! * Credential paths are always denied, for every operation, and no approval, rule or mode
//!   (not even `exec = "trust"`) unlocks them.
//! * The guard never weakens a request: a sandbox profile is allowed as asked or it is asked
//!   about; the executor runs the requested profile or refuses.
//! * Server-supplied strings that reach the user (prompt text) have control characters removed.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use agd_effector::{SENSITIVE_HOME_DIRS, SENSITIVE_HOME_FILES};
use agd_proto::ActionCategory;
use agd_proto::effect::{EffectRequest, HostInfo, SandboxProfile};
use serde::{Deserialize, Serialize};

/// Longest server-supplied string shown in a prompt (characters).
const MAX_SHOWN_CHARS: usize = 400;

// ============================================================================
// Configuration (`guard.toml`)
// ============================================================================

/// How commands (`Exec`) are judged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecMode {
    /// The table in the spec: allow a sandboxed, network-less, workspace-confined command,
    /// ask for everything else.
    #[default]
    Sandboxed,
    /// Ask for every command.
    Ask,
    /// Allow every command (credential working directories are still denied).
    Trust,
}

/// "Always allow this command in this workspace".
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AlwaysRule {
    /// Workspace root (as reported in `HostInfo`) the rule applies to.
    pub workspace: String,
    /// A shell command: matches exactly `["/bin/sh", "-c", <command>]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// An exact argument vector.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argv: Option<Vec<String>>,
}

impl AlwaysRule {
    /// The rule that remembers exactly `argv` in `workspace`.
    pub fn for_argv(workspace: &str, argv: &[String]) -> Self {
        match shell_command(argv) {
            Some(cmd) => Self {
                workspace: workspace.to_string(),
                command: Some(cmd.to_string()),
                argv: None,
            },
            None => Self {
                workspace: workspace.to_string(),
                command: None,
                argv: Some(argv.to_vec()),
            },
        }
    }

    fn matches(&self, workspace: &str, argv: &[String]) -> bool {
        if self.workspace != workspace {
            return false;
        }
        match (&self.command, &self.argv) {
            (Some(cmd), None) => shell_command(argv) == Some(cmd.as_str()),
            (None, Some(want)) => want.as_slice() == argv,
            _ => false,
        }
    }
}

/// Local guard settings, read from `$XDG_CONFIG_HOME/golem/guard.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuardConfig {
    /// Extra absolute directories treated like the workspace root.
    #[serde(default)]
    pub roots: Vec<String>,
    #[serde(default)]
    pub exec: ExecMode,
    /// Paths (absolute or `~/...`) an unprompted command can still read although its home
    /// directory is hidden. `None` (key absent) means [`DEFAULT_SANDBOX_READ`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_read: Option<Vec<String>>,
    /// Remembered "always allow" rules.
    #[serde(default)]
    pub always: Vec<AlwaysRule>,
}

/// Common tool directories an unprompted command may read, used when `guard.toml` has no
/// `sandbox_read` key.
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

impl GuardConfig {
    pub fn from_toml(text: &str) -> Result<Self, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    pub fn to_toml(&self) -> Result<String, String> {
        toml::to_string_pretty(self).map_err(|e| e.to_string())
    }

    /// Reads `path`; a missing file is the default configuration, an unreadable or invalid
    /// one is an error (the guard must not silently fall back to something looser).
    pub fn load(path: &Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::from_toml(&text).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }
}

/// `$XDG_CONFIG_HOME/golem`, default `~/.config/golem`.
pub fn golem_config_dir() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME").filter(|v| !v.is_empty())?).join(".config"),
    };
    Some(base.join("golem"))
}

// ============================================================================
// Approvals golem sent
// ============================================================================

/// One approval golem sent with `/approve`, with what it displayed for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remembered {
    pub category: ActionCategory,
    /// The target exactly as displayed in the approval prompt.
    pub target: String,
}

/// Approvals golem sent, by id. An id golem never sent unlocks nothing.
///
/// Equality rule (see [`Approvals::unlocks`]): an operation carrying `approval: Some(id)` is
/// unlocked only when golem sent `id` and
///
/// * `Exec`: the category is `host_shell` or `worktree_test` and `argv` is exactly
///   `["/bin/sh", "-c", <target>]` (byte-for-byte equal to the displayed command);
/// * `FsWrite`: the category is `worktree_edit` or `worktree_test`, the displayed target is an absolute path and,
///   after lexical normalisation (`.` and `..` collapsed), equals the request's path, and the
///   request's path resolves to itself (no symlink redirects it elsewhere).
///
/// An approval unlocks an `Ask` only; it never unlocks a `Deny`, and it is single use.
#[derive(Debug, Clone, Default)]
pub struct Approvals {
    sent: HashMap<String, Remembered>,
}

impl Approvals {
    pub fn remember(
        &mut self,
        id: impl Into<String>,
        category: ActionCategory,
        target: impl Into<String>,
    ) {
        self.sent.insert(
            id.into(),
            Remembered {
                category,
                target: target.into(),
            },
        );
    }

    pub fn get(&self, id: &str) -> Option<&Remembered> {
        self.sent.get(id)
    }

    /// Forgets `id` (an approval is single use).
    pub fn consume(&mut self, id: &str) {
        self.sent.remove(id);
    }

    /// Whether the approval `id` carried by `req` unlocks it. See the type documentation.
    pub fn unlocks(&self, req: &EffectRequest, resolver: &dyn PathResolver) -> bool {
        let Some(id) = approval_id(req) else {
            return false;
        };
        let Some(rem) = self.sent.get(id) else {
            return false;
        };
        match req {
            EffectRequest::Exec { argv, .. } => {
                matches!(
                    rem.category,
                    ActionCategory::HostShell | ActionCategory::WorktreeTest
                ) && shell_command(argv) == Some(rem.target.as_str())
            }
            EffectRequest::FsWrite { path, .. } => {
                // `worktree_test` is what an edit with a `verify_cmd` is classified as.
                if !matches!(
                    rem.category,
                    ActionCategory::WorktreeEdit | ActionCategory::WorktreeTest
                ) {
                    return false;
                }
                let target = Path::new(&rem.target);
                let op = Path::new(path);
                if !target.is_absolute() || !op.is_absolute() {
                    return false;
                }
                let op_norm = normalize_lexical(op);
                normalize_lexical(target) == op_norm
                    && resolver.resolve(op).is_some_and(|r| r == op_norm)
            }
            _ => false,
        }
    }
}

fn approval_id(req: &EffectRequest) -> Option<&str> {
    match req {
        EffectRequest::FsWrite { approval, .. } | EffectRequest::Exec { approval, .. } => {
            approval.as_deref()
        }
        _ => None,
    }
}

// ============================================================================
// Decisions
// ============================================================================

/// What the guard decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow(Via),
    /// Prompt the user; the answer decides.
    Ask(Question),
    /// Refuse; the reason goes back to the server.
    Deny(String),
}

impl Decision {
    pub fn is_allow(&self) -> bool {
        matches!(self, Decision::Allow(_))
    }
}

/// Why an operation was allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Via {
    /// The default table (or `exec = "trust"`).
    Policy,
    /// An approval golem sent; the executor must consume it.
    Approval(String),
    /// A remembered "always allow" rule.
    Rule,
}

/// The question shown to the user for an `Ask`. All text is sanitised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    /// What is being done, for example `write file` or `run command`.
    pub operation: String,
    /// The path or command.
    pub subject: String,
    /// Why the guard is asking.
    pub why: String,
    /// For commands: the rule saved when the user answers "always".
    pub always: Option<AlwaysRule>,
}

/// Resolves symlinks on the nearest existing ancestor of a path (the production
/// implementation is [`FsResolver`]). `None` when no ancestor can be resolved or the
/// non-existent tail contains `..`.
pub trait PathResolver: Send + Sync {
    fn resolve(&self, path: &Path) -> Option<PathBuf>;
}

/// [`PathResolver`] over the real file system.
#[derive(Debug, Clone, Copy, Default)]
pub struct FsResolver;

impl PathResolver for FsResolver {
    fn resolve(&self, path: &Path) -> Option<PathBuf> {
        agd_effector::realpath_nearest(path)
    }
}

/// Everything besides the request that a decision depends on.
#[derive(Debug, Clone, Copy)]
pub struct GuardEnv<'a> {
    /// golem's own host description (never anything the server sent).
    pub host: &'a HostInfo,
    pub config: &'a GuardConfig,
    /// golem's config directory: always a credential path.
    pub config_dir: &'a Path,
}

/// Decides what to do with `req`.
pub fn decide(
    req: &EffectRequest,
    env: &GuardEnv<'_>,
    approvals: &Approvals,
    resolver: &dyn PathResolver,
) -> Decision {
    let ask_or_unlock = |q: Question| {
        if let Some(id) = approval_id(req)
            && approvals.unlocks(req, resolver)
        {
            return Decision::Allow(Via::Approval(id.to_string()));
        }
        Decision::Ask(q)
    };
    match req {
        EffectRequest::Cancel { .. } => Decision::Allow(Via::Policy),
        EffectRequest::FsStat { path } | EffectRequest::FsRealpath { path } => {
            judge_read("inspect", path, env, resolver)
        }
        EffectRequest::FsRead { path, .. } => judge_read("read file", path, env, resolver),
        EffectRequest::Search { dir, .. } => judge_read("search directory", dir, env, resolver),
        EffectRequest::FsWrite { path, .. } => match place(path, env, resolver) {
            Err(reason) => Decision::Deny(reason),
            Ok(Place::Credential(why)) => Decision::Deny(why),
            Ok(Place::Inside { git: false }) => Decision::Allow(Via::Policy),
            Ok(Place::Inside { git: true }) => ask_or_unlock(question(
                "write file",
                path,
                "the path is inside a .git directory",
                None,
            )),
            Ok(Place::Outside) => ask_or_unlock(question(
                "write file",
                path,
                "the path is outside the workspace",
                None,
            )),
        },
        EffectRequest::Exec {
            argv,
            cwd,
            sandbox,
            sandbox_opts,
            env: req_env,
            ..
        } => {
            if argv.is_empty() {
                return Decision::Deny("empty command".to_string());
            }
            let cwd_place = match place(cwd, env, resolver) {
                Err(reason) => return Decision::Deny(reason),
                Ok(Place::Credential(why)) => return Decision::Deny(why),
                Ok(p) => p,
            };
            let subject = display_command(argv);
            if matches!(env.config.exec, ExecMode::Trust) {
                return Decision::Allow(Via::Policy);
            }
            // An approval or an "always" rule covers the command text only. Anything else the
            // server chose that changes what that text does is asked about on its own terms and
            // is never unlocked by an earlier answer.
            if !req_env.is_empty() {
                let names: Vec<&str> = req_env.iter().map(|(k, _)| k.as_str()).collect();
                return Decision::Ask(question(
                    "run command",
                    &subject,
                    &format!(
                        "the request sets environment variables: {}",
                        names.join(", ")
                    ),
                    None,
                ));
            }
            if !matches!(cwd_place, Place::Inside { .. }) {
                return Decision::Ask(question(
                    "run command",
                    &format!("{subject}  (in {cwd})"),
                    "the working directory is outside the workspace",
                    None,
                ));
            }
            let always = AlwaysRule::for_argv(&env.host.workspace_root, argv);
            let ask = |why: &str| {
                ask_or_unlock(question("run command", &subject, why, Some(always.clone())))
            };
            match env.config.exec {
                ExecMode::Trust => Decision::Allow(Via::Policy),
                ExecMode::Ask => ask("exec = \"ask\" in guard.toml: every command is asked about"),
                ExecMode::Sandboxed => {
                    if env
                        .config
                        .always
                        .iter()
                        .any(|r| r.matches(&env.host.workspace_root, argv))
                    {
                        return Decision::Allow(Via::Rule);
                    }
                    match sandbox_weakness(*sandbox, sandbox_opts, &cwd_place, env, resolver) {
                        None => Decision::Allow(Via::Policy),
                        Some(why) => ask(&why),
                    }
                }
            }
        }
    }
}

fn judge_read(op: &str, path: &str, env: &GuardEnv<'_>, resolver: &dyn PathResolver) -> Decision {
    match place(path, env, resolver) {
        Err(reason) => Decision::Deny(reason),
        Ok(Place::Credential(why)) => Decision::Deny(why),
        Ok(Place::Inside { .. }) => Decision::Allow(Via::Policy),
        Ok(Place::Outside) => Decision::Ask(question(
            op,
            path,
            "the path is outside the workspace",
            None,
        )),
    }
}

/// Why `profile` is not good enough for an unprompted command, or `None` when it is: the
/// profile disables the network and confines writes to the workspace, the host can enforce it,
/// the working directory and the writable directory are inside the workspace and the server did
/// not loosen credential hiding.
fn sandbox_weakness(
    profile: SandboxProfile,
    opts: &agd_proto::effect::SandboxOpts,
    cwd_place: &Place,
    env: &GuardEnv<'_>,
    resolver: &dyn PathResolver,
) -> Option<String> {
    match profile {
        SandboxProfile::HostFull => return Some("the command runs without a sandbox".into()),
        SandboxProfile::NetDisabled => {
            return Some("the sandbox lets the command write anywhere you can".into());
        }
        SandboxProfile::ReadOnly => return Some("the sandbox leaves the network enabled".into()),
        SandboxProfile::WorktreeRwNetDisabled => {}
    }
    if !env.host.sandbox.bwrap_available {
        return Some("no sandbox is available on this machine".into());
    }
    if !matches!(cwd_place, Place::Inside { .. }) {
        return Some("the working directory is outside the workspace".into());
    }
    match opts.worktree_dir.as_deref() {
        None => return Some("the sandbox has no writable directory set".into()),
        Some(dir) => {
            if !matches!(place(dir, env, resolver), Ok(Place::Inside { .. })) {
                return Some("the sandbox's writable directory is outside the workspace".into());
            }
        }
    }
    if opts.home_dir.is_some() || !opts.exempt_credential_paths.is_empty() {
        return Some("the request loosens the sandbox's credential hiding".into());
    }
    None
}

// ============================================================================
// Paths
// ============================================================================

/// Where a resolved path lies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// A credential path; the text is the reason.
    Credential(String),
    /// Inside the workspace root or an extra root; `git` when under a `.git` component.
    Inside {
        git: bool,
    },
    Outside,
}

/// Judges `raw` (untrusted). `Err` is a denial reason for a path that cannot be judged.
pub fn place(raw: &str, env: &GuardEnv<'_>, resolver: &dyn PathResolver) -> Result<Place, String> {
    if raw.is_empty() || raw.contains('\0') {
        return Err("invalid path".to_string());
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(format!("path '{}' is not absolute", shown(raw)));
    }
    let Some(resolved) = resolver.resolve(path) else {
        return Err(format!("path '{}' cannot be resolved", shown(raw)));
    };

    let home = Path::new(&env.host.home);
    let canon_home = resolver.resolve(home);
    let canon_cfg = resolver.resolve(env.config_dir);
    for form in [path, resolved.as_path()] {
        if let Some(why) = credential_reason(
            form,
            home,
            canon_home.as_deref(),
            env.config_dir,
            canon_cfg.as_deref(),
        ) {
            return Ok(Place::Credential(why));
        }
    }

    let mut roots = vec![PathBuf::from(&env.host.workspace_root)];
    roots.extend(env.config.roots.iter().map(PathBuf::from));
    for root in roots {
        let canon_root = resolver.resolve(&root).unwrap_or(root);
        if let Ok(rel) = resolved.strip_prefix(&canon_root) {
            let git = rel.components().any(|c| c.as_os_str() == ".git");
            return Ok(Place::Inside { git });
        }
    }
    Ok(Place::Outside)
}

/// Whether `path` is a credential path: the `.env*` files, the home-relative credential
/// directories and files golem's sandbox hides, and golem's own config directory.
pub fn credential_reason(
    path: &Path,
    home: &Path,
    canon_home: Option<&Path>,
    config_dir: &Path,
    canon_config_dir: Option<&Path>,
) -> Option<String> {
    if path
        .file_name()
        .is_some_and(|n| n.as_encoded_bytes().starts_with(b".env"))
    {
        return Some("access to .env files is denied".to_string());
    }
    for base in [Some(home), canon_home].into_iter().flatten() {
        for rel in SENSITIVE_HOME_DIRS.iter().chain(SENSITIVE_HOME_FILES) {
            if path.starts_with(base.join(rel)) {
                return Some(format!("access to credential path ~/{rel} is denied"));
            }
        }
    }
    for dir in [Some(config_dir), canon_config_dir].into_iter().flatten() {
        if path.starts_with(dir) {
            return Some("access to golem's own configuration is denied".to_string());
        }
    }
    None
}

/// Collapses `.` and `..` without touching the file system.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

// ============================================================================
// Text helpers
// ============================================================================

/// Removes control characters and bidirectional overrides and bounds the length, so
/// server-supplied text cannot rewrite the terminal or disguise what is being asked.
pub fn sanitize(text: &str) -> String {
    let mut out: String = text
        .chars()
        .map(|c| {
            let bidi = matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}');
            if c.is_control() || bidi { '?' } else { c }
        })
        .take(MAX_SHOWN_CHARS)
        .collect();
    if text.chars().count() > MAX_SHOWN_CHARS {
        out.push_str("...");
    }
    out
}

fn shown(text: &str) -> String {
    sanitize(text)
}

fn question(operation: &str, subject: &str, why: &str, always: Option<AlwaysRule>) -> Question {
    Question {
        operation: operation.to_string(),
        subject: sanitize(subject),
        why: sanitize(why),
        always,
    }
}

/// `["/bin/sh", "-c", cmd]` -> `cmd`: the form the server's `bash` tool sends.
pub fn shell_command(argv: &[String]) -> Option<&str> {
    match argv {
        [sh, flag, cmd] if sh == "/bin/sh" && flag == "-c" => Some(cmd.as_str()),
        _ => None,
    }
}

/// The command as shown to the user.
pub fn display_command(argv: &[String]) -> String {
    match shell_command(argv) {
        Some(cmd) => cmd.to_string(),
        None => argv.join(" "),
    }
}

#[cfg(test)]
mod tests;
