//! Where things live, how paths are judged, and text helpers for anything shown to the user.
//!
//! A path's lexical form is never trusted: it is judged by its resolved form (symlinks resolved
//! on the nearest existing ancestor), and a path that cannot be resolved, is not absolute, or has
//! a `..` after its last existing component is refused.

use std::path::{Component, Path, PathBuf};

use agd_effector::{SENSITIVE_HOME_DIRS, SENSITIVE_HOME_FILES};
use agd_proto::effect::HostInfo;

/// Longest server-supplied string shown in a prompt (characters).
const MAX_SHOWN_CHARS: usize = 400;

/// Golem's own directories. The engine never reads anything from inside a workspace; these are
/// the only places it reads its settings from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dirs {
    /// `$XDG_CONFIG_HOME/golem`: `permissions.toml`, `secrets.toml`, `audit.log`.
    pub config: PathBuf,
    /// `$XDG_STATE_HOME/golem`: the undo journal lives in `undo/`.
    pub state: PathBuf,
    /// `$XDG_DATA_HOME/golem`: browser profiles live in `browser/`.
    pub data: PathBuf,
}

impl Dirs {
    pub fn new(config: PathBuf, state: PathBuf, data: PathBuf) -> Self {
        Self {
            config,
            state,
            data,
        }
    }

    /// The XDG locations, from the environment; `None` without a usable `HOME`.
    pub fn from_env() -> Option<Self> {
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let pick = |var: &str, fallback: &str| -> Option<PathBuf> {
            match std::env::var_os(var).filter(|v| !v.is_empty()) {
                Some(dir) => Some(PathBuf::from(dir).join("golem")),
                None => home.as_ref().map(|h| h.join(fallback).join("golem")),
            }
        };
        Some(Self {
            config: pick("XDG_CONFIG_HOME", ".config")?,
            state: pick("XDG_STATE_HOME", ".local/state")?,
            data: pick("XDG_DATA_HOME", ".local/share")?,
        })
    }

    pub fn permissions_path(&self) -> PathBuf {
        self.config.join("permissions.toml")
    }
    pub fn history_path(&self) -> PathBuf {
        self.config.join("permissions.history.toml")
    }
    pub fn secrets_path(&self) -> PathBuf {
        self.config.join("secrets.toml")
    }
    pub fn audit_path(&self) -> PathBuf {
        self.config.join("audit.log")
    }
    pub fn guard_path(&self) -> PathBuf {
        self.config.join("guard.toml")
    }
    pub fn journal_dir(&self) -> PathBuf {
        self.state.join("undo")
    }
    pub fn browser_dir(&self) -> PathBuf {
        self.data.join("browser")
    }
}

/// What a protected path is, which decides when it is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectedKind {
    /// `~/.ssh`, `.env*`, the sandbox's credential lists.
    Credential,
    /// Golem's configuration directory (permissions, audit log, legacy files).
    Config,
    /// The secrets file.
    Secrets,
    /// The undo journal.
    Journal,
    /// Golem's browser profiles.
    Browser,
}

/// A path the engine protects, with the reason shown to the mind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Protection {
    pub kind: ProtectedKind,
    pub reason: String,
}

impl Protection {
    /// Whether the protection applies for an operation in a mode with file-level refusals
    /// (`readonly`, `auto`: always) or in `dangerzone` (see the crate docs: golem's own leash,
    /// the journal and the secrets file stay out of the mind's reach, credentials do not).
    pub fn applies(&self, dangerzone: bool, write: bool) -> bool {
        if !dangerzone {
            return true;
        }
        match self.kind {
            ProtectedKind::Credential | ProtectedKind::Browser => false,
            ProtectedKind::Config | ProtectedKind::Journal => write,
            ProtectedKind::Secrets => true,
        }
    }
}

/// Resolves symlinks on the nearest existing ancestor of a path (the production implementation is
/// [`FsResolver`]). `None` when no ancestor can be resolved or the non-existent tail contains
/// `..`.
pub trait PathResolver: Send + Sync {
    fn resolve(&self, path: &Path) -> Option<PathBuf>;

    /// Whether `path` names an existing regular file (used for truncating redirects).
    fn is_file(&self, path: &Path) -> bool {
        std::fs::metadata(path).is_ok_and(|m| m.is_file())
    }

    /// Whether `path` names an existing directory.
    fn is_dir(&self, path: &Path) -> bool {
        std::fs::metadata(path).is_ok_and(|m| m.is_dir())
    }
}

/// [`PathResolver`] over the real file system.
#[derive(Debug, Clone, Copy, Default)]
pub struct FsResolver;

impl PathResolver for FsResolver {
    fn resolve(&self, path: &Path) -> Option<PathBuf> {
        agd_effector::realpath_nearest(path)
    }
}

/// Where a resolved path lies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    Protected(Protection),
    /// Inside the workspace root or an opened folder (`folder`, the deepest one containing the
    /// path); `git` when under a `.git` component of it.
    Inside {
        git: bool,
        folder: PathBuf,
    },
    Outside,
}

/// Judges `raw` (untrusted) against the folders the agent works within (`roots`: the canonical
/// workspace and every opened folder). `Err` is a denial reason for a path that cannot be judged.
pub fn place(
    raw: &str,
    roots: &[PathBuf],
    host: &HostInfo,
    dirs: &Dirs,
    resolver: &dyn PathResolver,
) -> Result<Place, String> {
    if raw.is_empty() || raw.contains('\0') {
        return Err("invalid path".to_string());
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(format!("path '{}' is not absolute", sanitize(raw)));
    }
    let Some(resolved) = resolver.resolve(path) else {
        return Err(format!("path '{}' cannot be resolved", sanitize(raw)));
    };
    for form in [path, resolved.as_path()] {
        if let Some(p) = protection(form, host, dirs, resolver) {
            return Ok(Place::Protected(p));
        }
    }
    if let Some(root) = containing_root(&resolved, roots) {
        let rel = resolved.strip_prefix(root).unwrap_or(&resolved);
        let git = rel.components().any(|c| c.as_os_str() == ".git");
        return Ok(Place::Inside {
            git,
            folder: root.clone(),
        });
    }
    Ok(Place::Outside)
}

/// The deepest of `roots` that contains `path`.
pub fn containing_root<'a>(path: &Path, roots: &'a [PathBuf]) -> Option<&'a PathBuf> {
    roots
        .iter()
        .filter(|r| path.starts_with(r))
        .max_by_key(|r| r.components().count())
}

/// The protection that covers `path` (already in one of its forms), if any.
pub fn protection(
    path: &Path,
    host: &HostInfo,
    dirs: &Dirs,
    resolver: &dyn PathResolver,
) -> Option<Protection> {
    let home = Path::new(&host.home);
    let canon_home = resolver.resolve(home);
    if path
        .file_name()
        .is_some_and(|n| n.as_encoded_bytes().starts_with(b".env"))
    {
        return Some(Protection {
            kind: ProtectedKind::Credential,
            reason: "access to .env files is denied".to_string(),
        });
    }
    for base in [Some(home), canon_home.as_deref()].into_iter().flatten() {
        for rel in SENSITIVE_HOME_DIRS.iter().chain(SENSITIVE_HOME_FILES) {
            if path.starts_with(base.join(rel)) {
                return Some(Protection {
                    kind: ProtectedKind::Credential,
                    reason: format!("access to credential path ~/{rel} is denied"),
                });
            }
        }
    }
    let both =
        |dir: &Path| -> [Option<PathBuf>; 2] { [Some(dir.to_path_buf()), resolver.resolve(dir)] };
    for dir in both(&dirs.config).into_iter().flatten() {
        if path.starts_with(&dir) {
            let name = path
                .strip_prefix(&dir)
                .ok()
                .and_then(|r| r.components().next())
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .unwrap_or_default();
            let secrets = name.trim_start_matches('.').starts_with("secrets.toml");
            return Some(if secrets {
                Protection {
                    kind: ProtectedKind::Secrets,
                    reason: "access to golem's secrets file is denied".to_string(),
                }
            } else {
                Protection {
                    kind: ProtectedKind::Config,
                    reason: "access to golem's own configuration is denied".to_string(),
                }
            });
        }
    }
    for dir in both(&dirs.journal_dir()).into_iter().flatten() {
        if path.starts_with(&dir) {
            return Some(Protection {
                kind: ProtectedKind::Journal,
                reason: "access to golem's undo journal is denied".to_string(),
            });
        }
    }
    for dir in both(&dirs.browser_dir()).into_iter().flatten() {
        if path.starts_with(&dir) {
            return Some(Protection {
                kind: ProtectedKind::Browser,
                reason: "access to golem's browser profiles is denied".to_string(),
            });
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
        None => argv
            .iter()
            .map(|a| quote_word(a))
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// The argv as one line (every word quoted when needed), also for a `sh -c` command.
pub fn argv_text(argv: &[String]) -> String {
    argv.iter()
        .map(|a| quote_word(a))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Shell-quotes a word only when it needs it.
pub fn quote_word(word: &str) -> String {
    if !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:,@%+".contains(c))
    {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}
