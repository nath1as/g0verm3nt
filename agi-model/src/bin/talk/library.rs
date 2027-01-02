use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

const MAX_FILES: usize = 2_000;
const MAX_FILE_BYTES: u64 = 512 * 1024;
const MAX_EXCERPTS: usize = 4;
const EXCERPT_CHARS: usize = 1_200;
const READ_CHARS: usize = 3_500;

fn allowed_extension(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|s| s.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some(
            "txt"
                | "md"
                | "markdown"
                | "rs"
                | "toml"
                | "json"
                | "yaml"
                | "yml"
                | "js"
                | "ts"
                | "tsx"
                | "jsx"
                | "html"
                | "css"
                | "sh"
                | "c"
                | "h"
                | "cpp"
                | "java"
                | "go"
                | "lean"
                | "tex"
                | "csv"
        )
    )
}

fn forbidden_name(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    s.starts_with('.')
        || lower == "target"
        || lower == "node_modules"
        || lower == "vendor"
        || lower == ".git"
        || lower.contains("secret")
        || lower.contains("credential")
        || lower.contains("password")
        || lower.contains("token")
        || lower.ends_with(".pem")
        || lower.ends_with(".key")
        || lower.ends_with(".env")
}

fn checked_root(root: &Path) -> Result<PathBuf, String> {
    let md = fs::symlink_metadata(root).map_err(|e| format!("library root: {e}"))?;
    if md.file_type().is_symlink() || !md.is_dir() {
        return Err("library root must be a real directory".into());
    }
    fs::canonicalize(root).map_err(|e| format!("library root: {e}"))
}

fn checked_file(root: &Path, relative: &str) -> Result<(PathBuf, String), String> {
    if relative.chars().any(char::is_control) {
        return Err("invalid path".into());
    }
    let p = Path::new(relative);
    if p.as_os_str().is_empty()
        || p.is_absolute()
        || p.components().any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err("path must be a local relative path".into());
    }
    let mut at = root.to_path_buf();
    for (i, c) in p.components().enumerate() {
        let Component::Normal(os) = c else {
            return Err("invalid path".into());
        };
        let part = os.to_str().ok_or_else(|| "invalid path".to_string())?;
        if forbidden_name(part) {
            return Err("path is not available".into());
        }
        at.push(os);
        let md = fs::symlink_metadata(&at).map_err(|e| format!("path unavailable: {e}"))?;
        if md.file_type().is_symlink() || (i + 1 < p.components().count() && !md.is_dir()) {
            return Err("symlinks and non-directory path components are not allowed".into());
        }
        if i + 1 == p.components().count() && !md.is_file() {
            return Err("path is not a file".into());
        }
    }
    if !allowed_extension(&at) {
        return Err("file type is not available".into());
    }
    let label = p.to_string_lossy().into_owned();
    if label.chars().any(char::is_control) {
        return Err("invalid label".into());
    }
    Ok((at, label))
}

fn read_text(path: &Path) -> Result<String, String> {
    let md = fs::metadata(path).map_err(|e| format!("file unavailable: {e}"))?;
    if md.len() > MAX_FILE_BYTES {
        return Err("file is too large".into());
    }
    let mut text = String::new();
    fs::File::open(path)
        .and_then(|f| f.take(MAX_FILE_BYTES + 1).read_to_string(&mut text))
        .map_err(|e| format!("file is not readable UTF-8 text: {e}"))?;
    if text.len() as u64 > MAX_FILE_BYTES {
        return Err("file is too large".into());
    }
    Ok(text)
}

pub(super) fn read(root: &Path, relative: &str) -> Result<super::Source, String> {
    let root = checked_root(root)?;
    let (path, label) = checked_file(&root, relative)?;
    let text = read_text(&path)?;
    let excerpt: String = text.chars().take(READ_CHARS).collect();
    Ok(super::Source { label, excerpt })
}

fn snippet(text: &str, lower: &str, at: usize) -> String {
    let line = lower[..at].bytes().filter(|&b| b == b'\n').count() + 1;
    let chars: Vec<_> = text.chars().collect();
    let start = lower[..at].chars().count().min(chars.len());
    let left = start.saturating_sub(EXCERPT_CHARS / 4);
    let end = (left + EXCERPT_CHARS).min(chars.len());
    let body: String = chars[left..end].iter().collect();
    format!("line {line}\n{body}")
}

pub(super) fn search(root: &Path, query: &str) -> Result<Vec<super::Source>, String> {
    let root = checked_root(root)?;
    let query = query.trim();
    if query.is_empty() || query.len() > 512 || query.chars().any(char::is_control) {
        return Err("query must be nonempty plain text".into());
    }
    let lower_query = query.to_lowercase();
    let words: Vec<String> = lower_query.split_whitespace().map(str::to_owned).collect();
    let mut stack = vec![root.clone()];
    let mut candidates: Vec<(usize, String, String)> = Vec::new();
    let mut visited = 0;
    while let Some(dir) = stack.pop() {
        if visited >= MAX_FILES {
            break;
        }
        let mut entries: Vec<_> = fs::read_dir(&dir)
            .map_err(|e| format!("search directory: {e}"))?
            .take(MAX_FILES - visited)
            .filter_map(Result::ok)
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries.into_iter().rev() {
            visited += 1;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if forbidden_name(name) {
                continue;
            }
            let path = entry.path();
            let Ok(md) = fs::symlink_metadata(&path) else {
                continue;
            };
            if md.file_type().is_symlink() {
                continue;
            }
            if md.is_dir() {
                stack.push(path);
                continue;
            }
            if !md.is_file() || md.len() > MAX_FILE_BYTES || !allowed_extension(&path) {
                continue;
            }
            let Ok(text) = read_text(&path) else {
                continue;
            };
            let lower = text.to_lowercase();
            let exact = lower.contains(&lower_query);
            let matched = words.iter().filter(|w| lower.contains(w.as_str())).count();
            if matched == 0 {
                continue;
            }
            let rel = path
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if rel.chars().any(char::is_control) {
                continue;
            }
            let score = matched * 10 + usize::from(exact) * 100;
            let at = lower
                .find(&lower_query)
                .or_else(|| words.iter().filter_map(|w| lower.find(w)).min())
                .unwrap_or_default();
            candidates.push((score, rel, snippet(&text, &lower, at)));
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    Ok(candidates
        .into_iter()
        .take(MAX_EXCERPTS)
        .map(|(_, label, excerpt)| super::Source { label, excerpt })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp() -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "aessence-library-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn search_ranks_phrase_and_read_is_bounded() {
        let root = temp();
        fs::write(
            root.join("a.txt"),
            "alpha only\n".to_owned() + &"x".repeat(5000),
        )
        .unwrap();
        fs::write(root.join("b.md"), "alpha beta exact phrase\n").unwrap();
        let found = search(&root, "alpha beta").unwrap();
        assert_eq!(found[0].label, "b.md");
        let one = read(&root, "a.txt").unwrap();
        assert_eq!(one.excerpt.chars().count(), READ_CHARS);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn refuses_escape_hidden_secret_and_symlink() {
        let root = temp();
        fs::write(root.join("ok.txt"), "ok").unwrap();
        fs::write(root.join(".hidden.txt"), "secret").unwrap();
        fs::write(root.join("api-token.txt"), "secret").unwrap();
        assert!(read(&root, "../outside.txt").is_err());
        assert!(read(&root, ".hidden.txt").is_err());
        assert!(read(&root, "api-token.txt").is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("ok.txt"), root.join("link.txt")).unwrap();
            assert!(read(&root, "link.txt").is_err());
        }
        assert!(read(&root, "ok.txt\nother").is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
