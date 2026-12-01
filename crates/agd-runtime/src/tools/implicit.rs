//! Implicit opening of folders the user named, and running a command confined when
//! `needs: unconfined` was not required (`docs/specs/GOLEM-PERMISSIONS.md`, section 2.1).
//!
//! A weak model does not always call `folder_open`: it may run `ls -la ~/Code/b` with
//! `needs: unconfined` instead. So the tools do not rely on that choice. Before a tool call is
//! decided, the places it refers to are collected (the working directory, a file tool's `path`,
//! `search_code`'s directory, and the absolute, `~` and `..` paths in a command's text). A place
//! outside every opened folder that is at or below a path the user typed opens the folder the user
//! typed, by the same request as `folder_open` (marked `implicit`: the executing side's engine
//! decides on its own record of the user's typing, a daemon's claim alone opens nothing, and
//! nothing is ever asked).

use super::*;

/// The most commands remembered as already run confined in place of `needs: unconfined`.
const MAX_DOWNGRADED: usize = 32;

/// Special files a confined command sees anyway; a command may name them next to an opened folder.
const ALWAYS_VISIBLE: &[&str] = &["/dev/null", "/dev/stdin", "/dev/stdout", "/dev/stderr"];

/// The decision to run a command confined, and where.
pub(super) struct Downgrade {
    /// The opened folder named in the result line (`~`-shortened).
    pub folder: String,
    /// The working directory to run in when the command `cd`s into another opened folder first.
    pub cwd: Option<PathBuf>,
}

/// `raw` as an absolute, normalized path: `~` expanded, a relative path taken against `base`.
fn locate(raw: &str, base: &Path, home: &str) -> Option<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > 4096 || raw.contains('\0') {
        return None;
    }
    let path = if raw == "~" || raw.starts_with("~/") {
        if home.is_empty() {
            return None;
        }
        expand_tilde_in(raw, home)
    } else {
        base.join(raw)
    };
    path.is_absolute().then(|| normalize_lexical(&path))
}

/// The place a word of a command names: an absolute or `~` path, or a relative path that leaves
/// the folder through `..`. Flags, URLs and plain words are not places. A word with a glob names
/// the directory before the glob.
fn word_location(word: &str, cwd: &Path, home: &str) -> Option<PathBuf> {
    if word.contains("://") || word.starts_with("//") {
        return None;
    }
    let word = match word.find(['*', '?', '[', '{']) {
        Some(i) => match word[..i].rsplit_once('/') {
            Some(("", _)) => "/",
            Some((dir, _)) => dir,
            None => return None,
        },
        None => word,
    };
    let absolute = word == "~" || word.starts_with("~/") || word.starts_with('/');
    let leaves = !absolute
        && !word.starts_with('-')
        && Path::new(word)
            .components()
            .any(|c| matches!(c, Component::ParentDir));
    (absolute || leaves)
        .then(|| locate(word, cwd, home))
        .flatten()
}

/// What a bash command refers to: the places its words name (read with the shell analyser's
/// lexer, so quoted paths and `cd X && ...` are handled) and the `cd` it starts with. `None` when
/// the text cannot be read with confidence.
struct BashRefs {
    places: Vec<PathBuf>,
    leading_cd: Option<PathBuf>,
}

fn bash_refs(command: &str, cwd: &Path, home: &str) -> Option<BashRefs> {
    let words = agd_permissions::shell::path_words(command);
    if words.opaque {
        return None;
    }
    let mut places: Vec<PathBuf> = Vec::new();
    for w in &words.words {
        if let Some(p) = word_location(w, cwd, home)
            && !places.contains(&p)
        {
            places.push(p);
        }
    }
    let leading_cd = words.leading_cd.as_deref().and_then(|t| {
        let p = word_location(t, cwd, home).or_else(|| locate(t, cwd, home))?;
        if !places.contains(&p) {
            places.push(p.clone());
        }
        Some(p)
    });
    Some(BashRefs { places, leading_cd })
}

impl<B: ContinuumBackend + Send + 'static> BuiltInToolSuite<B> {
    /// The places `tool`'s arguments refer to (lexical, absolute).
    fn referenced_places(&self, tool: &str, args: &Value, host: &HostCtx) -> Vec<PathBuf> {
        let text = |key: &str| args.get(key).and_then(Value::as_str);
        let mut out = Vec::new();
        match tool {
            TOOL_FS_READ | TOOL_FS_WRITE | TOOL_FS_EDIT_HASHLINE | TOOL_SEARCH_CODE => {
                out.extend(text("path").and_then(|p| locate(p, &host.root, &host.home)));
            }
            TOOL_BASH => {
                let cwd = text("cwd")
                    .and_then(|c| locate(c, &host.root, &host.home))
                    .unwrap_or_else(|| host.root.clone());
                if text("cwd").is_some_and(|c| !c.trim().is_empty()) {
                    out.push(cwd.clone());
                }
                if let Some(refs) = text("command").and_then(|c| bash_refs(c, &cwd, &host.home)) {
                    out.extend(refs.places);
                }
            }
            _ => {}
        }
        out
    }

    /// Opens, as `folder_open` would, the folder the user typed for each place this tool call
    /// refers to that lies outside every opened folder and at or below a path the user typed.
    /// Nothing else changes: a place the user did not name opens nothing, a typed file path opens
    /// nothing, and the refusals (credentials, the home directory, system directories) stand
    /// because the executing side's engine applies them.
    pub(super) async fn open_referenced(&self, tool: &str, args: &Value) {
        if !matches!(
            tool,
            TOOL_FS_READ | TOOL_FS_WRITE | TOOL_FS_EDIT_HASHLINE | TOOL_SEARCH_CODE | TOOL_BASH
        ) {
            return;
        }
        let nothing_typed = self
            .user_named
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty();
        if nothing_typed {
            return;
        }
        let Ok(host) = self.attached_host() else {
            return;
        };
        for place in self.referenced_places(tool, args, &host) {
            self.open_for_place(&host, &place).await;
        }
    }

    async fn open_for_place(&self, host: &HostCtx, place: &Path) {
        let inside = |p: &Path, opened: &[PathBuf]| {
            p.starts_with(&host.root) || opened.iter().any(|o| p.starts_with(o))
        };
        let opened_now = |s: &Self| -> Vec<PathBuf> {
            s.effector
                .opened_folders()
                .into_iter()
                .map(|f| PathBuf::from(f.path))
                .collect()
        };
        let before = opened_now(self);
        if inside(place, &before) {
            return;
        }
        let canonical = canonicalize_nearest_existing(&*self.effector, place).await;
        if canonical.as_deref().is_some_and(|c| inside(c, &before)) {
            return;
        }
        let typed = {
            let named = self.user_named.lock().unwrap_or_else(|e| e.into_inner());
            named
                .covering(place)
                .or_else(|| canonical.as_deref().and_then(|c| named.covering(c)))
                .map(Path::to_path_buf)
        };
        let Some(typed) = typed else {
            return;
        };
        let key = typed.to_string_lossy().into_owned();
        if self
            .implicit_failed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&key)
        {
            return;
        }
        let resp = self
            .effector
            .call(EffectRequest::FolderOpen {
                path: key.clone(),
                user_named: true,
                implicit: true,
            })
            .await;
        match resp {
            EffectResponse::Folder { path, .. } => {
                let path = PathBuf::from(path);
                let already = before.iter().any(|o| path.starts_with(o)) || path.starts_with(&host.root);
                if !already && let Some(sink) = &self.notice_sink {
                    let short = agd_permissions::folders::shorten_home(
                        &path.to_string_lossy(),
                        &host.home,
                    );
                    sink(&format!(
                        "opened {short} for this work (you named it); /folder close {short} to undo"
                    ));
                }
            }
            _ => {
                self.implicit_failed
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(key);
            }
        }
    }

    /// Whether a `bash` call that asked for `needs: unconfined` can run confined instead: every
    /// place its command refers to (and its working directory) is inside the workspace or an
    /// opened folder, at least one of them in an opened folder besides the workspace, the text
    /// can be analysed, no folder is in `dangerzone` (there it runs as asked), and the same
    /// command was not already run confined in place of this request (asked again, the normal
    /// question is raised).
    pub(super) async fn confine_instead_of_unconfined(
        &self,
        command: &str,
        cwd: &Path,
        host: &HostCtx,
    ) -> Option<Downgrade> {
        let entries = self.effector.opened_folders();
        if self.effector.workspace_mode().as_deref() == Some("dangerzone")
            || entries.iter().any(|f| f.mode == "dangerzone")
        {
            return None;
        }
        let key = (command.to_string(), cwd.to_string_lossy().into_owned());
        if self
            .downgraded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&key)
        {
            return None;
        }
        let refs = bash_refs(command, cwd, &host.home)?;
        let analysis = agd_permissions::shell::analyze(
            command,
            &agd_permissions::shell::AnalyzeOptions {
                cwd,
                patterns: &[],
                resolver: &agd_permissions::FsResolver,
            },
        );
        if !analysis.unanalysable.is_empty() {
            return None;
        }
        let opened: Vec<PathBuf> = entries.iter().map(|f| PathBuf::from(&f.path)).collect();
        let holder = |p: &Path| opened.iter().find(|o| p.starts_with(o)).cloned();
        let mut folder: Option<PathBuf> = None;
        let mut places = vec![cwd.to_path_buf()];
        places.extend(refs.places.iter().cloned());
        for place in &places {
            if ALWAYS_VISIBLE.iter().any(|v| place == Path::new(v)) {
                continue;
            }
            let canonical = canonicalize_nearest_existing(&*self.effector, place).await;
            let forms = [Some(place.clone()), canonical];
            let mut found = false;
            for form in forms.iter().flatten() {
                if let Some(o) = holder(form) {
                    folder.get_or_insert(o);
                    found = true;
                    break;
                }
                if form.starts_with(&host.root) {
                    found = true;
                    break;
                }
            }
            if !found {
                return None;
            }
        }
        let folder = folder?;
        // The command goes into another opened folder first: run there, so that folder is the
        // writable one (the engine confines a command to the folder holding its working directory).
        let mut new_cwd = None;
        if let Some(target) = &refs.leading_cd
            && holder(target).is_some()
            && holder(cwd) != holder(target)
            && matches!(self.effector.fs_stat(&target.to_string_lossy()).await, Ok(st) if st.is_dir())
        {
            new_cwd = Some(target.clone());
        }
        let mut seen = self.downgraded.lock().unwrap_or_else(|e| e.into_inner());
        seen.push_back(key);
        while seen.len() > MAX_DOWNGRADED {
            seen.pop_front();
        }
        Some(Downgrade {
            folder: agd_permissions::folders::shorten_home(&folder.to_string_lossy(), &host.home),
            cwd: new_cwd,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn places(cmd: &str) -> Vec<String> {
        bash_refs(cmd, Path::new("/ws"), "/home/u")
            .unwrap()
            .places
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn paths_are_read_from_a_command_with_the_shell_lexer() {
        assert_eq!(places("ls -la /home/u/b"), ["/home/u/b"]);
        assert_eq!(places("ls ~/b ~"), ["/home/u/b", "/home/u"]);
        // Quotes: one path, spaces kept.
        assert_eq!(places("cat \"/home/u/my proj/a.txt\" '/x/y z'"), ["/home/u/my proj/a.txt", "/x/y z"]);
        assert_eq!(places("cat /home/u/my\\ proj/a"), ["/home/u/my proj/a"]);
        // cd X && ..., the value of --flag=/path and NAME=/path, redirect targets, substitutions.
        let r = bash_refs("cd /home/u/b && ls", Path::new("/ws"), "/home/u").unwrap();
        assert_eq!(r.leading_cd.as_deref(), Some(Path::new("/home/u/b")));
        assert_eq!(places("git --git-dir=/home/u/b/.git log"), ["/home/u/b/.git"]);
        assert_eq!(places("X=/home/u/b make"), ["/home/u/b"]);
        assert_eq!(places("echo hi > /home/u/b/out"), ["/home/u/b/out"]);
        assert_eq!(places("echo $(ls /home/u/b)"), ["/home/u/b"]);
        assert_eq!(places("sh -c 'ls /home/u/b'"), ["/home/u/b"]);
        // Globs name their directory; `..` that leaves the folder is a place.
        assert_eq!(places("ls /home/u/b/*.rs /*.x"), ["/home/u/b", "/"]);
        assert_eq!(places("ls ../b"), ["/b"]);
        let after_cd = bash_refs("cd /home/u/b; ls", Path::new("/ws"), "/home/u").unwrap();
        assert_eq!(after_cd.leading_cd.as_deref(), Some(Path::new("/home/u/b")));
        // A cd that is not first is not the leading one.
        assert!(bash_refs("ls && cd /home/u/b", Path::new("/ws"), "/home/u").unwrap().leading_cd.is_none());
    }

    #[test]
    fn urls_flags_plain_words_and_expansions_are_not_places() {
        assert!(places("curl -sSL https://example.com/a/b --max-time 5").is_empty());
        assert!(places("echo file:///etc/passwd //host/share").is_empty());
        assert!(places("ls -la src docs/readme.md").is_empty());
        assert!(places("ls $HOME/b \"$DIR/x\" `pwd`/y").is_empty());
        assert!(places("grep -r foo --include=*.rs .").is_empty());
        // A line that does not lex is unreadable, not empty.
        assert!(bash_refs("echo 'unterminated /home/u/b", Path::new("/ws"), "/home/u").is_none());
    }
}
