//! Live code search: ripgrep when available, pure-Rust `walkdir` otherwise, plus PATH lookup.
//! Moved from `agd-runtime::worktree` / `sandbox`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use thiserror::Error;
use tokio::process::Command;
use walkdir::{DirEntry, WalkDir};

/// Search failure. Messages match the former `SearchError` variants.
#[derive(Debug, Error)]
pub enum SearchError {
    #[error("invalid argument: {0}")]
    InvalidInput(String),
    #[error("search command failed ({cmd}): {stderr}")]
    Search { cmd: String, stderr: String },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, SearchError>;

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

/// Searches live files under `dir` using `rg` when available on `PATH`, falling back
/// to pure-Rust `walkdir` traversal when `rg` is absent.
pub async fn live_search(dir: &Path, pattern: &str, max_matches: usize) -> Result<SearchOutput> {
    if pattern.is_empty() {
        return Err(SearchError::InvalidInput(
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
    tokio::task::spawn_blocking(move || {
        fallback_walkdir_search(&dir_owned, &pattern_owned, max_matches)
    })
    .await
    .map_err(|err| SearchError::Io(std::io::Error::other(err)))?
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
        _ => Err(SearchError::Search {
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
        return Err(SearchError::InvalidInput(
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

/// Finds `binary` on `PATH` as an executable regular file.
pub fn find_executable_in_path(binary: &str) -> Option<PathBuf> {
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
