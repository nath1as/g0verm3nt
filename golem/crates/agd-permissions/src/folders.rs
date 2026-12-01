//! Opened folders (spec `GOLEM-PERMISSIONS.md` section 2.1): the folders the agent works within
//! besides the workspace it started in, which folders may never be opened, and the bounded record
//! of paths the user typed that lets the agent open a folder without asking.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use agd_effector::{SENSITIVE_HOME_DIRS, SENSITIVE_HOME_FILES};
use agd_proto::effect::HostInfo;

use crate::config::Mode;
use crate::paths::{Dirs, PathResolver, normalize_lexical, protection};

/// Where an opened folder comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderSource {
    /// A `[folders."<path>"]` entry of `permissions.toml` (it has a mode).
    Persisted,
    /// Opened for this process only ("yes once", `/folder open`).
    ForNow,
}

/// An opened folder (besides the workspace) with the mode in force for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedFolder {
    /// Canonical path.
    pub path: PathBuf,
    pub mode: Mode,
    pub source: FolderSource,
}

/// System directories that can never be opened, with everything below them.
const SYSTEM_TREES: &[&str] = &[
    "/bin", "/boot", "/dev", "/etc", "/lib", "/lib32", "/lib64", "/libx32", "/proc", "/run",
    "/sbin", "/sys", "/usr", "/var",
];
/// Directories that hold other people's folders: they cannot be opened themselves, their
/// children can.
const SYSTEM_PARENTS: &[&str] = &["/home", "/root", "/mnt", "/media", "/srv", "/opt", "/tmp"];

/// Why `path` (any form of it; call with the lexical and the canonical form) must not be opened
/// as a folder: `/`, the home directory itself, system directories, credential paths and
/// golem's own configuration, state and data directories, or any folder that contains one of
/// those. `None` when it may be opened.
pub fn refusal(
    path: &Path,
    host: &HostInfo,
    dirs: &Dirs,
    resolver: &dyn PathResolver,
) -> Option<String> {
    if path.parent().is_none() {
        return Some("the root directory cannot be opened".to_string());
    }
    let home = Path::new(&host.home);
    let canon_home = (!host.home.is_empty())
        .then(|| resolver.resolve(home))
        .flatten();
    if !host.home.is_empty() && (path == home || canon_home.as_deref() == Some(path)) {
        return Some("the home directory itself cannot be opened; open a folder in it".to_string());
    }
    if SYSTEM_PARENTS.iter().any(|d| path == Path::new(d)) {
        return Some(format!(
            "{} holds other folders; open one of them",
            path.display()
        ));
    }
    if SYSTEM_TREES.iter().any(|d| path.starts_with(d)) {
        return Some(
            "system directories cannot be opened; working there needs dangerzone".to_string(),
        );
    }
    if let Some(p) = protection(path, host, dirs, resolver) {
        return Some(p.reason);
    }
    // A folder that contains a credential path or one of golem's directories would hand it to
    // the commands run inside it.
    let mut guarded: Vec<PathBuf> = Vec::new();
    for base in [Some(home.to_path_buf()), canon_home].into_iter().flatten() {
        for rel in SENSITIVE_HOME_DIRS.iter().chain(SENSITIVE_HOME_FILES) {
            guarded.push(base.join(rel));
        }
    }
    for d in [&dirs.config, &dirs.state, &dirs.data] {
        guarded.push(d.clone());
        if let Some(c) = resolver.resolve(d) {
            guarded.push(c);
        }
    }
    if guarded.iter().any(|g| g.starts_with(path)) {
        return Some("it contains credentials or golem's own files".to_string());
    }
    None
}

/// The top-level entries of `dir` (directories end in `/`), sorted, at most `cap`; entries that
/// look like credential files are left out. The flag says whether more existed.
pub fn list_entries(dir: &Path, cap: usize) -> (Vec<String>, bool) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return (Vec::new(), false);
    };
    let mut names: Vec<String> = rd
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with(".env") {
                return None;
            }
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            let name: String = name
                .chars()
                .map(|c| if c.is_control() { '?' } else { c })
                .collect();
            Some(if is_dir { format!("{name}/") } else { name })
        })
        .collect();
    names.sort();
    let truncated = names.len() > cap;
    names.truncate(cap);
    (names, truncated)
}

const MAX_NAMED: usize = 64;
const MAX_PER_TEXT: usize = 16;
const MAX_TOKEN: usize = 4096;

/// The paths the user typed to the agent, remembered in memory only (they expire with the
/// process that holds the record). Feed it with the user's own typed text and nothing else:
/// never tool output, file or web content, or text another source injected.
///
/// A path in the record lets `folder_open` open that folder, or any folder below it, without a
/// question. The record is bounded (the oldest paths are dropped) and a path that could never be
/// opened (`/`, the home directory, system and credential paths) is not kept.
#[derive(Debug, Clone, Default)]
pub struct UserNamed {
    paths: VecDeque<PathBuf>,
}

impl UserNamed {
    /// Remembers the absolute or `~` paths that appear in `text`.
    pub fn note(&mut self, text: &str, host: &HostInfo, dirs: &Dirs, resolver: &dyn PathResolver) {
        let mut taken = 0;
        for token in path_tokens(text) {
            if taken >= MAX_PER_TEXT {
                break;
            }
            let Some(lexical) = expand(&token, &host.home) else {
                continue;
            };
            let mut forms = vec![lexical.clone()];
            if let Some(resolved) = resolver.resolve(&lexical)
                && resolved != lexical
            {
                forms.push(resolved);
            }
            // Naming something nobody could open (or a place far above any project) grants nothing.
            if forms
                .iter()
                .any(|f| refusal(f, host, dirs, resolver).is_some())
            {
                continue;
            }
            taken += 1;
            for f in forms {
                self.paths.retain(|p| *p != f);
                self.paths.push_back(f);
            }
            while self.paths.len() > MAX_NAMED {
                self.paths.pop_front();
            }
        }
    }

    /// Like [`UserNamed::note`] for a holder that cannot see the user's file system (the
    /// daemon with a client effector): paths are kept in their lexical form, and only the places
    /// no folder could be opened at are skipped (`/`, the home directory itself). It only feeds
    /// the claim sent with `FolderOpen`; the executing side's engine decides.
    pub fn note_lexical(&mut self, text: &str, home: &str) {
        let mut taken = 0;
        for token in path_tokens(text) {
            if taken >= MAX_PER_TEXT {
                break;
            }
            let Some(p) = expand(&token, home) else {
                continue;
            };
            if p.parent().is_none() || (!home.is_empty() && p == Path::new(home)) {
                continue;
            }
            taken += 1;
            self.paths.retain(|q| *q != p);
            self.paths.push_back(p);
            while self.paths.len() > MAX_NAMED {
                self.paths.pop_front();
            }
        }
    }

    /// Whether `folder` (canonical) is at or below a path the user typed.
    pub fn covers(&self, folder: &Path) -> bool {
        self.paths.iter().any(|p| folder.starts_with(p))
    }

    /// The most specific typed path that `path` is at or below (the folder an implicit opening
    /// opens), if any.
    pub fn covering(&self, path: &Path) -> Option<&Path> {
        self.paths
            .iter()
            .filter(|p| path.starts_with(p))
            .max_by_key(|p| p.components().count())
            .map(PathBuf::as_path)
    }

    /// Forgets every typed path that covers `folder`: the user closed the folder, so what they
    /// typed earlier no longer opens it again by itself.
    pub fn forget_covering(&mut self, folder: &Path) {
        self.paths.retain(|p| !folder.starts_with(p));
    }

    pub fn len(&self) -> usize {
        self.paths.len()
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    pub fn clear(&mut self) {
        self.paths.clear();
    }
}

/// Absolute path from a typed token: `~` and `~/..` expanded with `home`, `..` collapsed.
fn expand(token: &str, home: &str) -> Option<PathBuf> {
    let raw = if token == "~" {
        PathBuf::from(home)
    } else if let Some(rest) = token.strip_prefix("~/") {
        if home.is_empty() {
            return None;
        }
        Path::new(home).join(rest)
    } else {
        PathBuf::from(token)
    };
    if !raw.is_absolute() {
        return None;
    }
    let norm = normalize_lexical(&raw);
    (norm.is_absolute() && !norm.components().any(|c| c.as_os_str() == "..")).then_some(norm)
}

/// The words of `text` that look like absolute or `~` paths, with surrounding quotes and
/// sentence punctuation removed.
fn path_tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for word in text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | ',' | ';' | '|'
            )
    }) {
        let word = word.trim_end_matches(['.', ':', '!', '?', '*']);
        if word.len() > MAX_TOKEN || word.is_empty() || word.contains('\0') {
            continue;
        }
        if word.starts_with("//") || word.contains("://") {
            continue;
        }
        if word == "~" || word.starts_with("~/") || word.starts_with('/') {
            out.push(word.to_string());
        }
    }
    out
}

/// `path` with the home directory written as `~`.
pub fn shorten_home(path: &str, home: &str) -> String {
    match Path::new(path).strip_prefix(home) {
        Ok(rel) if !home.is_empty() && !rel.as_os_str().is_empty() => {
            format!("~/{}", rel.display())
        }
        _ => path.to_string(),
    }
}

/// The text listing the opened folders for the mind (the stable head of tier 1, next to the
/// secret index): compact, `~`-shortened, sorted, at most `max` folders besides the workspace.
pub fn render_opened(
    folders: &[agd_proto::effect::FolderEntry],
    workspace: &str,
    home: &str,
    max: usize,
) -> String {
    let short = |p: &str| shorten_home(p, home);
    let mut sorted: Vec<&agd_proto::effect::FolderEntry> = folders.iter().collect();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));
    sorted.dedup_by(|a, b| a.path == b.path);
    let mut out = format!(
        "[folders]\nCommands see only these folders (workspace first); open another with folder_open:\n- {} (workspace)",
        short(workspace)
    );
    for f in sorted.into_iter().take(max) {
        let ro = if f.mode == "readonly" {
            " (read-only)"
        } else {
            ""
        };
        out.push_str(&format!("\n- {}{ro}", short(&f.path)));
    }
    out
}
