//! Live `rg` + `git` disk search, dirty-aware git worktrees (`git diff --binary HEAD`),
//! optional CoW `target/` pre-seeding, and a serialized 3-way `git merge-tree` gate.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use agd_core::policy::is_credential_path;
use agd_core::schema::AttentionLane;
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::Mutex;
use walkdir::{DirEntry, WalkDir};

/// Unified error type for `agd-runtime::worktree`.
#[derive(Debug, Error)]
pub enum WorktreeError {
    #[error("invalid argument: {0}")]
    InvalidInput(String),
    #[error("git command failed ({cmd}): {stderr}")]
    Git { cmd: String, stderr: String },
    #[error("search command failed ({cmd}): {stderr}")]
    Search { cmd: String, stderr: String },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, WorktreeError>;

/// Single match returned by [`live_search`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchMatch {
    pub path: PathBuf,
    pub line_number: usize,
    pub line: String,
}

/// Output returned by [`live_search`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchOutput {
    pub matches: Vec<SearchMatch>,
    pub truncated: bool,
    pub used_ripgrep: bool,
}

/// Resolves the git repository top-level root for `dir`.
pub async fn git_repo_root(dir: &Path) -> Result<PathBuf> {
    let raw = run_git_stdout(dir, &["rev-parse", "--show-toplevel"]).await?;
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return Err(WorktreeError::Git {
            cmd: "git rev-parse --show-toplevel".to_string(),
            stderr: "empty repository root".to_string(),
        });
    }
    let path = PathBuf::from(trimmed);
    Ok(tokio::fs::canonicalize(&path).await.unwrap_or(path))
}

/// Computes a deterministic BLAKE3 hex identifier for the canonical `--git-common-dir`
/// so the main repository and all linked worktrees share the exact same `ShardId::Project(repo_id)`.
pub async fn git_common_dir_id(dir: &Path) -> Result<String> {
    let raw = run_git_stdout(dir, &["rev-parse", "--git-common-dir"]).await?;
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return Err(WorktreeError::Git {
            cmd: "git rev-parse --git-common-dir".to_string(),
            stderr: "empty git-common-dir".to_string(),
        });
    }
    let candidate = Path::new(trimmed);
    let resolved = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        dir.join(candidate)
    };
    let canonical = tokio::fs::canonicalize(&resolved).await?;
    let hash = blake3::hash(canonical.as_os_str().as_encoded_bytes());
    Ok(hash.to_hex().to_string())
}

/// Searches live files under `dir` using `rg` when available on `PATH`, falling back
/// to pure-Rust `walkdir` traversal when `rg` is absent.
pub async fn live_search(dir: &Path, pattern: &str, max_matches: usize) -> Result<SearchOutput> {
    if pattern.is_empty() {
        return Err(WorktreeError::InvalidInput(
            "search pattern must not be empty".to_string(),
        ));
    }
    if max_matches == 0 {
        return Ok(SearchOutput {
            matches: Vec::new(),
            truncated: false,
            used_ripgrep: false,
        });
    }

    if let Some(rg_path) = find_executable_in_path("rg") {
        return search_with_rg(&rg_path, dir, pattern, max_matches).await;
    }

    let dir_owned = dir.to_path_buf();
    let pattern_owned = pattern.to_string();
    tokio::task::spawn_blocking(move || fallback_walkdir_search(&dir_owned, &pattern_owned, max_matches))
        .await
        .map_err(|err| WorktreeError::Io(std::io::Error::other(err)))?
}

async fn search_with_rg(
    rg_path: &Path,
    dir: &Path,
    pattern: &str,
    max_matches: usize,
) -> Result<SearchOutput> {
    let max_count_str = max_matches.to_string();
    let out = Command::new(rg_path)
        .current_dir(dir)
        .args([
            "--line-number",
            "--no-heading",
            "--color=never",
            "--with-filename",
            "--max-count",
            &max_count_str,
            "--",
            pattern,
            ".",
        ])
        .output()
        .await?;

    match out.status.code() {
        Some(0) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let mut matches = Vec::new();
            let mut truncated = false;
            for raw_line in stdout.lines() {
                let mut parts = raw_line.splitn(3, ':');
                let (Some(raw_path), Some(raw_lno), Some(text)) =
                    (parts.next(), parts.next(), parts.next())
                else {
                    continue;
                };
                let Ok(line_number) = raw_lno.parse::<usize>() else {
                    continue;
                };
                if matches.len() >= max_matches {
                    truncated = true;
                    break;
                }
                let clean_path = raw_path.strip_prefix("./").unwrap_or(raw_path);
                matches.push(SearchMatch {
                    path: PathBuf::from(clean_path),
                    line_number,
                    line: text.to_string(),
                });
            }
            Ok(SearchOutput {
                matches,
                truncated,
                used_ripgrep: true,
            })
        }
        Some(1) => Ok(SearchOutput {
            matches: Vec::new(),
            truncated: false,
            used_ripgrep: true,
        }),
        _ => Err(WorktreeError::Search {
            cmd: "rg".to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        }),
    }
}

/// Pure-Rust `walkdir` search fallback used when `rg` is not installed.
pub fn fallback_walkdir_search(
    dir: &Path,
    pattern: &str,
    max_matches: usize,
) -> Result<SearchOutput> {
    if pattern.is_empty() {
        return Err(WorktreeError::InvalidInput(
            "search pattern must not be empty".to_string(),
        ));
    }
    if max_matches == 0 {
        return Ok(SearchOutput {
            matches: Vec::new(),
            truncated: false,
            used_ripgrep: false,
        });
    }

    let mut matches = Vec::new();
    let mut truncated = false;

    let walker = WalkDir::new(dir)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| !is_ignored_search_entry(entry));

    'walk: for entry_res in walker {
        let entry = match entry_res {
            Ok(e) => e,
            Err(_) => continue,
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let Ok(bytes) = std::fs::read(entry.path()) else {
            continue;
        };
        // Skip binary files quickly.
        let probe_len = bytes.len().min(8192);
        if bytes[..probe_len].contains(&0) {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let rel = entry
            .path()
            .strip_prefix(dir)
            .unwrap_or(entry.path())
            .to_path_buf();

        for (idx, line) in text.lines().enumerate() {
            if line.contains(pattern) {
                if matches.len() >= max_matches {
                    truncated = true;
                    break 'walk;
                }
                matches.push(SearchMatch {
                    path: rel.clone(),
                    line_number: idx + 1,
                    line: line.to_string(),
                });
            }
        }
    }

    Ok(SearchOutput {
        matches,
        truncated,
        used_ripgrep: false,
    })
}

fn is_ignored_search_entry(entry: &DirEntry) -> bool {
    entry.depth() > 0 && entry.file_name() == OsStr::new(".git")
}

/// Metadata tracking an isolated, dirty-initialized git worktree for a subagent/worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirtyWorktree {
    pub worker_id: String,
    pub repo_dir: PathBuf,
    pub worktree_dir: PathBuf,
    pub base_head: String,
    /// Tree OID representing the parent repository's exact dirty state at spawn time.
    pub base_snapshot_tree: String,
}

/// Outcome of the serialized 3-way merge gate in [`WorktreeManager::merge_worktree_back`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    Clean {
        changed_files: Vec<String>,
    },
    Conflict {
        conflicting_files: Vec<String>,
        details: String,
        escalate_lane: AttentionLane,
    },
}

/// Manages dirty-aware git worktrees and serializes 3-way merges back into the parent working tree.
#[derive(Debug, Clone, Default)]
pub struct WorktreeManager {
    merge_lock: Arc<Mutex<()>>,
}

impl WorktreeManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a detached git worktree initialized with the parent's exact dirty state:
    /// `HEAD` + `git diff --binary HEAD` (staged + unstaged + binary) + untracked non-ignored
    /// files excluding `.env`, `.env.*`, `*.pem`, `*.key`, and [`is_credential_path`].
    pub async fn spawn_dirty_worktree(
        &self,
        repo_dir: &Path,
        worktree_root: &Path,
        worker_id: &str,
    ) -> Result<DirtyWorktree> {
        validate_worker_id(worker_id)?;
        let repo_root = git_repo_root(repo_dir).await?;
        let base_head = run_git_stdout(&repo_root, &["rev-parse", "HEAD"])
            .await?
            .trim()
            .to_string();

        let base_snapshot_tree = capture_tree_snapshot(&repo_root, &base_head).await?;

        tokio::fs::create_dir_all(worktree_root).await?;
        let wt_path = worktree_root.join(worker_id);
        let wt_str = wt_path.to_string_lossy().into_owned();

        run_git_stdout(
            &repo_root,
            &["worktree", "add", "--detach", &wt_str, &base_head],
        )
        .await?;

        // Apply staged + unstaged + binary tracked changes from parent onto the new worktree.
        let diff_bytes = run_git_bytes(
            &repo_root,
            &[
                "--no-pager",
                "diff",
                "--no-ext-diff",
                "--no-color",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--binary",
                "HEAD",
            ],
            None,
        )
        .await?;
        if !diff_bytes.is_empty() {
            run_git_bytes(
                &wt_path,
                &["apply", "--binary", "--whitespace=nowarn"],
                Some(&diff_bytes),
            )
            .await?;
        }

        // Copy untracked non-ignored files, explicitly excluding secrets/credentials.
        let untracked_raw = run_git_bytes(
            &repo_root,
            &["ls-files", "--others", "--exclude-standard", "-z"],
            None,
        )
        .await?;

        for entry in untracked_raw.split(|&b| b == 0) {
            if entry.is_empty() {
                continue;
            }
            let rel_str = String::from_utf8_lossy(entry);
            let rel_path = Path::new(rel_str.as_ref());
            if is_excluded_untracked(rel_path) {
                continue;
            }
            let src = repo_root.join(rel_path);
            let dst = wt_path.join(rel_path);
            if let Some(parent) = dst.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            if tokio::fs::metadata(&src)
                .await
                .map(|m| m.is_file())
                .unwrap_or(false)
            {
                tokio::fs::copy(&src, &dst).await?;
            }
        }

        Ok(DirtyWorktree {
            worker_id: worker_id.to_string(),
            repo_dir: repo_root,
            worktree_dir: wt_path,
            base_head,
            base_snapshot_tree,
        })
    }

    /// Serialized 3-way merge gate (`git merge-tree --write-tree`) over
    /// `(base_snapshot_tree, live_parent_tree, worker_tree)`.
    ///
    /// On clean merge, applies the delta `(live_parent_tree -> merged_tree)` onto `wt.repo_dir`.
    /// On conflict, leaves `wt.repo_dir` untouched and escalates to [`AttentionLane::Now`].
    pub async fn merge_worktree_back(&self, wt: &DirtyWorktree) -> Result<MergeOutcome> {
        let _guard = self.merge_lock.lock().await;

        let live_parent_tree = capture_tree_snapshot(&wt.repo_dir, &wt.base_head).await?;
        let worker_tree = capture_tree_snapshot(&wt.worktree_dir, &wt.base_head).await?;

        let merge_base_arg = format!("--merge-base={}", wt.base_snapshot_tree);
        let out = Command::new("git")
            .current_dir(&wt.repo_dir)
            .args([
                "merge-tree",
                "--write-tree",
                "--name-only",
                &merge_base_arg,
                &live_parent_tree,
                &worker_tree,
            ])
            .output()
            .await?;

        match out.status.code() {
            Some(0) => {
                let stdout_str = String::from_utf8_lossy(&out.stdout);
                let merged_tree = stdout_str.lines().next().unwrap_or("").trim().to_string();
                if merged_tree.is_empty() {
                    return Err(WorktreeError::Git {
                        cmd: "git merge-tree --write-tree".to_string(),
                        stderr: "empty merged tree OID".to_string(),
                    });
                }

                let names_raw = run_git_bytes(
                    &wt.repo_dir,
                    &["diff", "--name-only", "-z", &live_parent_tree, &merged_tree],
                    None,
                )
                .await?;
                let changed_files: Vec<String> = names_raw
                    .split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .collect();

                if !changed_files.is_empty() {
                    let patch_bytes = run_git_bytes(
                        &wt.repo_dir,
                        &[
                            "--no-pager",
                            "diff",
                            "--no-ext-diff",
                            "--no-color",
                            "--src-prefix=a/",
                            "--dst-prefix=b/",
                            "--binary",
                            &live_parent_tree,
                            &merged_tree,
                        ],
                        None,
                    )
                    .await?;
                    if !patch_bytes.is_empty() {
                        run_git_bytes(
                            &wt.repo_dir,
                            &["apply", "--binary", "--whitespace=nowarn"],
                            Some(&patch_bytes),
                        )
                        .await?;
                    }
                }

                Ok(MergeOutcome::Clean { changed_files })
            }
            Some(1) => {
                let stdout_str = String::from_utf8_lossy(&out.stdout);
                let (conflicting_files, details) = parse_merge_tree_conflict(&stdout_str);
                Ok(MergeOutcome::Conflict {
                    conflicting_files,
                    details,
                    escalate_lane: AttentionLane::Now,
                })
            }
            _ => Err(WorktreeError::Git {
                cmd: "git merge-tree --write-tree".to_string(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            }),
        }
    }

    /// Force-removes the worker's linked git worktree.
    pub async fn cleanup_worktree(&self, wt: &DirtyWorktree) -> Result<()> {
        let wt_str = wt.worktree_dir.to_string_lossy().into_owned();
        run_git_stdout(&wt.repo_dir, &["worktree", "remove", "--force", &wt_str]).await?;
        Ok(())
    }
}

/// Optional CoW `target/` pre-seeding via `cp -a --reflink=auto`.
pub async fn preseed_target_cow(src_target: &Path, dst_target: &Path) -> Result<()> {
    if !tokio::fs::try_exists(src_target).await? {
        return Ok(());
    }
    if tokio::fs::try_exists(dst_target).await? {
        return Ok(());
    }
    if let Some(parent) = dst_target.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let out = Command::new("cp")
        .arg("-a")
        .arg("--reflink=auto")
        .arg(src_target)
        .arg(dst_target)
        .output()
        .await?;

    if out.status.success() {
        Ok(())
    } else {
        Err(WorktreeError::Io(std::io::Error::other(format!(
            "cp -a --reflink=auto failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))))
    }
}

/// Captures a git tree OID representing the live disk state of `dir` (tracked changes +
/// newly staged files + untracked non-excluded files) using an isolated temporary `GIT_INDEX_FILE`
/// so the repository's real index is never modified.
async fn capture_tree_snapshot(dir: &Path, base_head: &str) -> Result<String> {
    let tmp_dir = tempfile::tempdir()?;
    let tmp_index = tmp_dir.path().join("index");

    // 1. Seed temporary index from `base_head`.
    run_git_with_index(dir, &tmp_index, &["read-tree", base_head], None).await?;

    // 2. Capture all modifications and deletions to HEAD-tracked files.
    run_git_with_index(dir, &tmp_index, &["add", "-u"], None).await?;

    // 3. Collect newly staged files (added in real index, absent from HEAD) and untracked non-ignored files.
    let staged_added = run_git_bytes(
        dir,
        &["diff", "--cached", "--name-only", "--diff-filter=A", "-z"],
        None,
    )
    .await?;
    let untracked = run_git_bytes(
        dir,
        &["ls-files", "--others", "--exclude-standard", "-z"],
        None,
    )
    .await?;

    let mut add_stdin = Vec::new();
    for entry in staged_added
        .split(|&b| b == 0)
        .chain(untracked.split(|&b| b == 0))
    {
        if entry.is_empty() {
            continue;
        }
        let rel_str = String::from_utf8_lossy(entry);
        let rel_path = Path::new(rel_str.as_ref());
        if is_excluded_untracked(rel_path) {
            continue;
        }
        if tokio::fs::symlink_metadata(dir.join(rel_path)).await.is_ok() {
            add_stdin.extend_from_slice(entry);
            add_stdin.push(0);
        }
    }

    if !add_stdin.is_empty() {
        run_git_with_index(
            dir,
            &tmp_index,
            &["update-index", "--add", "-z", "--stdin"],
            Some(&add_stdin),
        )
        .await?;
    }

    let tree_oid = run_git_with_index(dir, &tmp_index, &["write-tree"], None).await?;
    Ok(String::from_utf8_lossy(&tree_oid).trim().to_string())
}

fn parse_merge_tree_conflict(stdout: &str) -> (Vec<String>, String) {
    let mut lines = stdout.lines();
    // Line 0 is the toplevel tree OID containing conflict markers.
    let _tree_oid = lines.next();

    let mut conflicting_files = Vec::new();
    for line in lines.by_ref() {
        if line.is_empty() {
            break;
        }
        conflicting_files.push(line.to_string());
    }

    let details = lines.collect::<Vec<_>>().join("\n").trim().to_string();
    (conflicting_files, details)
}

/// Checks whether an untracked relative path must be excluded from dirty worktrees and snapshots.
pub fn is_excluded_untracked(rel_path: &Path) -> bool {
    let rel_str = rel_path.to_string_lossy();
    if is_credential_path(&rel_str) {
        return true;
    }

    for component in rel_path.components() {
        if let Component::Normal(seg) = component {
            let s = seg.to_string_lossy();
            let lower = s.to_ascii_lowercase();
            if lower == ".env" || lower.starts_with(".env.") {
                return true;
            }
        }
    }

    if let Some(filename) = rel_path.file_name().and_then(|n| n.to_str()) {
        let lower = filename.to_ascii_lowercase();
        if lower == ".env"
            || lower.starts_with(".env.")
            || lower.ends_with(".pem")
            || lower.ends_with(".key")
        {
            return true;
        }
    }

    false
}

fn validate_worker_id(worker_id: &str) -> Result<()> {
    if worker_id.is_empty()
        || worker_id == "."
        || worker_id == ".."
        || worker_id.contains('/')
        || worker_id.contains('\\')
        || worker_id.contains('\0')
    {
        return Err(WorktreeError::InvalidInput(format!(
            "invalid worker_id '{worker_id}'"
        )));
    }
    Ok(())
}

async fn run_git_stdout(dir: &Path, args: &[&str]) -> Result<String> {
    let bytes = run_git_bytes(dir, args, None).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

async fn run_git_bytes(dir: &Path, args: &[&str], stdin_data: Option<&[u8]>) -> Result<Vec<u8>> {
    run_git_env_bytes(dir, None, args, stdin_data).await
}

async fn run_git_with_index(
    dir: &Path,
    index_file: &Path,
    args: &[&str],
    stdin_data: Option<&[u8]>,
) -> Result<Vec<u8>> {
    run_git_env_bytes(dir, Some(index_file), args, stdin_data).await
}

async fn run_git_env_bytes(
    dir: &Path,
    index_file: Option<&Path>,
    args: &[&str],
    stdin_data: Option<&[u8]>,
) -> Result<Vec<u8>> {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir).args(args);
    if let Some(idx) = index_file {
        cmd.env("GIT_INDEX_FILE", idx);
    }
    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = cmd.spawn()?;
    if let Some(data) = stdin_data
        && let Some(mut stdin_pipe) = child.stdin.take()
    {
        stdin_pipe.write_all(data).await?;
        stdin_pipe.shutdown().await?;
    }

    let out = child.wait_with_output().await?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(WorktreeError::Git {
            cmd: format!("git {}", args.join(" ")),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        })
    }
}

fn find_executable_in_path(binary: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if let Ok(meta) = std::fs::metadata(&candidate)
            && meta.is_file()
            && (meta.permissions().mode() & 0o111 != 0)
        {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn init_test_repo(dir: &Path) {
        run_git_stdout(dir, &["init"]).await.unwrap();
        run_git_stdout(dir, &["config", "user.email", "test@agd.local"])
            .await
            .unwrap();
        run_git_stdout(dir, &["config", "user.name", "agd test"])
            .await
            .unwrap();
        tokio::fs::write(dir.join("a.txt"), "line1\nline2\nline3\n")
            .await
            .unwrap();
        tokio::fs::write(dir.join("b.txt"), "alpha\nbeta\ngamma\n")
            .await
            .unwrap();
        run_git_stdout(dir, &["add", "."]).await.unwrap();
        run_git_stdout(dir, &["commit", "-m", "initial"])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn git_common_dir_id_matches_between_main_and_linked_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let wt_root = tmp.path().join("worktrees");
        tokio::fs::create_dir_all(&repo).await.unwrap();
        init_test_repo(&repo).await;

        let mgr = WorktreeManager::new();
        let wt = mgr
            .spawn_dirty_worktree(&repo, &wt_root, "worker-id-test")
            .await
            .unwrap();

        let main_id = git_common_dir_id(&repo).await.unwrap();
        let wt_id = git_common_dir_id(&wt.worktree_dir).await.unwrap();
        assert_eq!(main_id, wt_id);
        assert_eq!(main_id.len(), 64);

        mgr.cleanup_worktree(&wt).await.unwrap();
    }

    #[tokio::test]
    async fn spawn_dirty_worktree_carries_staged_unstaged_and_untracked_while_excluding_env() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let wt_root = tmp.path().join("worktrees");
        tokio::fs::create_dir_all(&repo).await.unwrap();
        init_test_repo(&repo).await;

        // 1. Staged edit to `a.txt` + newly staged file `staged_new.rs`.
        tokio::fs::write(repo.join("a.txt"), "line1-staged\nline2\nline3\n")
            .await
            .unwrap();
        tokio::fs::write(repo.join("staged_new.rs"), "pub fn staged() {}\n")
            .await
            .unwrap();
        run_git_stdout(&repo, &["add", "a.txt", "staged_new.rs"])
            .await
            .unwrap();

        // 2. Unstaged edit to `b.txt`.
        tokio::fs::write(repo.join("b.txt"), "alpha-unstaged\nbeta\ngamma\n")
            .await
            .unwrap();

        // 3. Untracked `.rs` file + untracked `.env` secret file.
        tokio::fs::write(repo.join("untracked.rs"), "pub fn hello() -> u8 { 7 }\n")
            .await
            .unwrap();
        tokio::fs::write(repo.join(".env"), "ANTHROPIC_API_KEY=sk-ant-secret\n")
            .await
            .unwrap();

        let mgr = WorktreeManager::new();
        let wt = mgr
            .spawn_dirty_worktree(&repo, &wt_root, "w-dirty")
            .await
            .unwrap();

        assert_eq!(
            tokio::fs::read_to_string(wt.worktree_dir.join("a.txt"))
                .await
                .unwrap(),
            "line1-staged\nline2\nline3\n"
        );
        assert_eq!(
            tokio::fs::read_to_string(wt.worktree_dir.join("staged_new.rs"))
                .await
                .unwrap(),
            "pub fn staged() {}\n"
        );
        assert_eq!(
            tokio::fs::read_to_string(wt.worktree_dir.join("b.txt"))
                .await
                .unwrap(),
            "alpha-unstaged\nbeta\ngamma\n"
        );
        assert_eq!(
            tokio::fs::read_to_string(wt.worktree_dir.join("untracked.rs"))
                .await
                .unwrap(),
            "pub fn hello() -> u8 { 7 }\n"
        );
        assert!(
            !wt.worktree_dir.join(".env").exists(),
            ".env must never be copied into subagent worktree"
        );

        mgr.cleanup_worktree(&wt).await.unwrap();
    }

    #[tokio::test]
    async fn clean_three_way_merge_preserves_parent_and_worker_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let wt_root = tmp.path().join("worktrees");
        tokio::fs::create_dir_all(&repo).await.unwrap();
        init_test_repo(&repo).await;

        // Parent also has an `.env` file that must survive merge untouched.
        tokio::fs::write(repo.join(".env"), "SECRET=keep-me\n")
            .await
            .unwrap();

        let mgr = WorktreeManager::new();
        let wt = mgr
            .spawn_dirty_worktree(&repo, &wt_root, "w-clean")
            .await
            .unwrap();

        // Parent concurrently edits `a.txt`, subagent concurrently edits `b.txt`.
        tokio::fs::write(repo.join("a.txt"), "parent-edited\nline2\nline3\n")
            .await
            .unwrap();
        tokio::fs::write(
            wt.worktree_dir.join("b.txt"),
            "alpha\nworker-edited\ngamma\n",
        )
        .await
        .unwrap();

        let outcome = mgr.merge_worktree_back(&wt).await.unwrap();
        assert_eq!(
            outcome,
            MergeOutcome::Clean {
                changed_files: vec!["b.txt".to_string()],
            }
        );

        assert_eq!(
            tokio::fs::read_to_string(repo.join("a.txt")).await.unwrap(),
            "parent-edited\nline2\nline3\n"
        );
        assert_eq!(
            tokio::fs::read_to_string(repo.join("b.txt")).await.unwrap(),
            "alpha\nworker-edited\ngamma\n"
        );
        assert_eq!(
            tokio::fs::read_to_string(repo.join(".env")).await.unwrap(),
            "SECRET=keep-me\n"
        );

        mgr.cleanup_worktree(&wt).await.unwrap();
    }

    #[tokio::test]
    async fn conflicting_three_way_merge_escalates_to_now_and_leaves_parent_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let wt_root = tmp.path().join("worktrees");
        tokio::fs::create_dir_all(&repo).await.unwrap();
        init_test_repo(&repo).await;

        let mgr = WorktreeManager::new();
        let wt = mgr
            .spawn_dirty_worktree(&repo, &wt_root, "w-conflict")
            .await
            .unwrap();

        // Both parent and subagent edit line 1 of `a.txt` differently.
        tokio::fs::write(repo.join("a.txt"), "parent-line1\nline2\nline3\n")
            .await
            .unwrap();
        tokio::fs::write(
            wt.worktree_dir.join("a.txt"),
            "worker-line1\nline2\nline3\n",
        )
        .await
        .unwrap();

        let outcome = mgr.merge_worktree_back(&wt).await.unwrap();
        match outcome {
            MergeOutcome::Conflict {
                conflicting_files,
                details,
                escalate_lane,
            } => {
                assert_eq!(escalate_lane, AttentionLane::Now);
                assert!(conflicting_files.iter().any(|f| f == "a.txt"));
                assert!(!details.is_empty());
            }
            other => panic!("expected Conflict, got {other:?}"),
        }

        // Parent `a.txt` must remain completely untouched without conflict markers.
        assert_eq!(
            tokio::fs::read_to_string(repo.join("a.txt")).await.unwrap(),
            "parent-line1\nline2\nline3\n"
        );

        mgr.cleanup_worktree(&wt).await.unwrap();
    }

    #[tokio::test]
    async fn live_search_and_walkdir_fallback_find_expected_matches() {
        let tmp = tempfile::tempdir().unwrap();
        tokio::fs::create_dir_all(tmp.path().join(".git"))
            .await
            .unwrap();
        tokio::fs::write(tmp.path().join(".git/ignored.txt"), "needle\n")
            .await
            .unwrap();
        tokio::fs::write(tmp.path().join("src.rs"), "fn alpha() {}\nfn needle() {}\n")
            .await
            .unwrap();

        let live = live_search(tmp.path(), "needle", 10).await.unwrap();
        assert_eq!(live.matches.len(), 1);
        assert_eq!(live.matches[0].path, PathBuf::from("src.rs"));
        assert_eq!(live.matches[0].line_number, 2);

        let fallback = fallback_walkdir_search(tmp.path(), "needle", 10).unwrap();
        assert!(!fallback.used_ripgrep);
        assert_eq!(fallback.matches.len(), 1);
        assert_eq!(fallback.matches[0].path, PathBuf::from("src.rs"));
        assert_eq!(fallback.matches[0].line_number, 2);
    }
}
