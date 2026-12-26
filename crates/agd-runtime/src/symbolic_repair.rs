//! Zero-LLM-token counterexample-guided symbolic Rust bug repair (`CEGIS`).
//!
//! Connects Aessence's [`aessence::code_scope`] (`extract_rust_model`, `localize_fault`,
//! `extract_test_io_witnesses`, `generate_guard_mutations`) directly to `cargo test` /
//! `rustc --test`. Repairs everyday guard, boundary, comparison, and pin-aware eviction bugs
//! transactionally (100% verbatim rollback on failure) before invoking any LLM.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use aessence::code_scope::{
    GuardMutation, extract_rust_model, extract_test_io_witnesses, generate_guard_mutations,
    localize_fault,
};

const MAX_FILES: usize = 12;
const MAX_FILE_BYTES: u64 = 65_536;
const MAX_ATTEMPTS: usize = 24;

/// Receipt returned when symbolic CEGIS repairs and verifies a Rust workspace at `0` LLM tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolicRepairReceipt {
    pub files_patched: Vec<String>,
    pub summary: String,
    pub verify_cmd: String,
    pub attempts: usize,
}

#[derive(Clone)]
enum VerifyRunner {
    Cargo { root: PathBuf },
    RustcLib { root: PathBuf, target: PathBuf },
}

impl VerifyRunner {
    fn label(&self) -> String {
        match self {
            Self::Cargo { .. } => "cargo test --quiet".to_string(),
            Self::RustcLib { target, .. } => {
                format!("rustc --edition 2021 --test {}", target.display())
            }
        }
    }

    fn run(&self) -> (bool, usize, String) {
        match self {
            Self::Cargo { root } => {
                let Ok(out) = Command::new("cargo")
                    .args(["test", "--quiet"])
                    .current_dir(root)
                    .output()
                else {
                    return (false, usize::MAX, String::new());
                };
                let text = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                let fails = count_failed_tests(&text);
                (out.status.success(), fails, text)
            }
            Self::RustcLib { root, target } => {
                let bin = std::env::temp_dir().join(format!(
                    "agd_sym_repair_test_{}_{}",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or(0)
                ));
                let compile = Command::new("rustc")
                    .args(["--edition", "2021", "--test", "-o"])
                    .arg(&bin)
                    .arg(target)
                    .current_dir(root)
                    .output();
                let Ok(comp_out) = compile else {
                    return (false, usize::MAX, String::new());
                };
                if !comp_out.status.success() {
                    let _ = fs::remove_file(&bin);
                    let text = String::from_utf8_lossy(&comp_out.stderr).into_owned();
                    return (false, usize::MAX, text);
                }
                let run = Command::new(&bin).current_dir(root).output();
                let _ = fs::remove_file(&bin);
                let Ok(run_out) = run else {
                    return (false, usize::MAX, String::new());
                };
                let text = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&run_out.stdout),
                    String::from_utf8_lossy(&run_out.stderr)
                );
                let fails = count_failed_tests(&text);
                (run_out.status.success(), fails, text)
            }
        }
    }
}

fn count_failed_tests(log: &str) -> usize {
    log.lines()
        .filter(|l| l.trim().ends_with("... FAILED"))
        .count()
}

fn should_attempt_repair(user_text: &str) -> bool {
    let l = user_text.to_ascii_lowercase();
    user_text.contains("FAILED")
        || l.contains("assertion")
        || l.contains("panicked at")
        || l.contains("test_")
        || l.contains("fix")
        || l.contains("bug")
}

fn is_sensitive(rel: &str) -> bool {
    let l = rel.to_ascii_lowercase();
    l.contains(".env")
        || l.contains(".ssh")
        || l.contains("secret")
        || l.contains("credential")
        || l.contains("id_rsa")
}

fn collect_rs_files(root: &Path) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    for entry in walkdir::WalkDir::new(root)
        .max_depth(4)
        .into_iter()
        .filter_map(Result::ok)
    {
        if files.len() >= MAX_FILES {
            break;
        }
        let p = entry.path();
        if !p.is_file() || p.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let rel = p
            .strip_prefix(root)
            .unwrap_or(p)
            .to_string_lossy()
            .replace('\\', "/");
        if rel.starts_with("target/") || rel.starts_with(".git/") || is_sensitive(&rel) {
            continue;
        }
        let Ok(meta) = fs::metadata(p) else { continue };
        if meta.len() > MAX_FILE_BYTES {
            continue;
        }
        let Ok(text) = fs::read_to_string(p) else { continue };
        files.insert(rel, text);
    }
    files
}

fn detect_runner(root: &Path, user_text: &str) -> Option<VerifyRunner> {
    if root.join("Cargo.toml").is_file() {
        return Some(VerifyRunner::Cargo {
            root: root.to_path_buf(),
        });
    }
    if root.join("src/lib.rs").is_file() {
        return Some(VerifyRunner::RustcLib {
            root: root.to_path_buf(),
            target: root.join("src/lib.rs"),
        });
    }
    for tok in user_text.split(|c: char| {
        c.is_whitespace() || matches!(c, '`' | '"' | '\'' | ',' | ';' | '(' | ')')
    }) {
        if tok.ends_with(".rs") && !tok.starts_with('/') && !tok.contains("..") && !is_sensitive(tok)
        {
            let full = root.join(tok);
            if full.is_file() {
                return Some(VerifyRunner::RustcLib {
                    root: root.to_path_buf(),
                    target: full,
                });
            }
        }
    }
    None
}

fn apply_line_mutation(src: &str, m: &GuardMutation) -> Option<String> {
    let mut lines: Vec<String> = src.lines().map(ToOwned::to_owned).collect();
    let idx = m.line.checked_sub(1)?;
    if idx >= lines.len() || lines[idx] != m.original {
        return None;
    }
    lines[idx] = m.replacement.clone();
    let mut out = lines.join("\n");
    if src.ends_with('\n') {
        out.push('\n');
    }
    Some(out)
}

/// Attempt bounded, test-verified symbolic repair over a failing Rust workspace at `0` LLM tokens.
/// Returns `None` if the baseline already passes or no candidate passes cleanly; rolls back all
/// modified files verbatim on every non-passing candidate.
pub fn try_symbolic_rust_repair(
    workspace_root: &Path,
    user_text: &str,
) -> Option<SymbolicRepairReceipt> {
    if !should_attempt_repair(user_text) {
        return None;
    }
    let runner = detect_runner(workspace_root, user_text)?;
    let backups = collect_rs_files(workspace_root);
    if backups.is_empty() {
        return None;
    }

    // Never touch an already-passing workspace.
    let (base_ok, base_fails, base_log) = runner.run();
    if base_ok || base_fails == 0 || base_fails == usize::MAX {
        return None;
    }

    let file_refs: Vec<(&str, &str)> = backups
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let model = extract_rust_model(&file_refs);
    let diag = format!("{user_text}\n{base_log}");
    let loc = localize_fault(&model, &[], &diag);
    if loc.ranked.is_empty() {
        return None;
    }
    let witnesses = extract_test_io_witnesses(&model);

    let mut candidates: Vec<GuardMutation> = Vec::new();
    let mut seen_sites = BTreeSet::new();
    for r in &loc.ranked {
        if candidates.len() >= MAX_ATTEMPTS {
            break;
        }
        if !seen_sites.insert((r.file.clone(), r.line)) {
            continue;
        }
        let Some(src) = backups.get(&r.file) else {
            continue;
        };
        let site = aessence::code_scope::SuspiciousSite {
            file: r.file.clone(),
            line: r.line,
            symbol: r.symbol.clone(),
            kind: r.kind,
            snippet: r.snippet.clone(),
        };
        candidates.extend(generate_guard_mutations(&site, src, &witnesses));
    }
    candidates.truncate(MAX_ATTEMPTS);

    let mut attempts = 0usize;
    let mut best_per_file: BTreeMap<String, (usize, GuardMutation)> = BTreeMap::new();

    // Phase A: single-site trials with verbatim rollback.
    for m in &candidates {
        let Some(orig_src) = backups.get(&m.file) else {
            continue;
        };
        let Some(patched_src) = apply_line_mutation(orig_src, m) else {
            continue;
        };
        let full = workspace_root.join(&m.file);
        if fs::write(&full, patched_src.as_bytes()).is_err() {
            continue;
        }
        attempts += 1;
        let (ok, fails, _) = runner.run();
        if ok {
            let summary = format!(
                "Repaired {}:{} via `{}` ({attempts} symbolic trial(s), verified by `{}`, 0 LLM tokens).",
                m.file,
                m.line,
                m.strategy,
                runner.label()
            );
            return Some(SymbolicRepairReceipt {
                files_patched: vec![m.file.clone()],
                summary,
                verify_cmd: runner.label(),
                attempts,
            });
        }
        let _ = fs::write(&full, orig_src.as_bytes());
        if fails < base_fails {
            let improve = best_per_file
                .get(&m.file)
                .is_none_or(|(prev_f, _)| fails < *prev_f);
            if improve {
                best_per_file.insert(m.file.clone(), (fails, m.clone()));
            }
        }
    }

    // Phase B: compose best improving single-line repair across >= 2 distinct files.
    if best_per_file.len() >= 2 {
        let mut applied_files = Vec::new();
        let mut strategies = Vec::new();
        for (file, (_, m)) in &best_per_file {
            if let Some(orig_src) = backups.get(file)
                && let Some(patched) = apply_line_mutation(orig_src, m)
                && fs::write(workspace_root.join(file), patched.as_bytes()).is_ok()
            {
                applied_files.push(file.clone());
                strategies.push(format!("{file}:{} ({})", m.line, m.strategy));
            }
        }
        attempts += 1;
        let (ok, _, _) = runner.run();
        if ok {
            let summary = format!(
                "Repaired {} file(s) [{}] ({attempts} symbolic trial(s), verified by `{}`, 0 LLM tokens).",
                applied_files.len(),
                strategies.join(", "),
                runner.label()
            );
            return Some(SymbolicRepairReceipt {
                files_patched: applied_files,
                summary,
                verify_cmd: runner.label(),
                attempts,
            });
        }
        // Verbatim rollback of every modified file.
        for file in &applied_files {
            if let Some(orig_src) = backups.get(file) {
                let _ = fs::write(workspace_root.join(file), orig_src.as_bytes());
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repairs_two_file_parse_limit_and_lru_pin_cache_at_zero_llm_tokens() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/lib.rs"), "pub mod parser;\npub mod cache;\n").unwrap();
        fs::write(
            dir.path().join("src/parser.rs"),
            r#"pub fn parse_limit(raw: &str) -> Option<usize> {
    let val: usize = raw.trim().parse().ok()?;
    if val <= 1024 {
        Some(val)
    } else {
        None
    }
}

#[test]
fn test_parse_limit_rejects_zero() {
    assert_eq!(parse_limit("0"), None);
}

#[test]
fn test_parse_limit_accepts_valid() {
    assert_eq!(parse_limit("64"), Some(64));
}
"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("src/cache.rs"),
            r#"pub struct LruPinCache {
    pub cap: usize,
    pub items: Vec<(u64, bool)>,
}

impl LruPinCache {
    pub fn evict(&mut self) {
        if self.items.len() >= self.cap {
            self.items.remove(0);
        }
    }
}

#[test]
fn test_cache_respects_pin() {
    let mut c = LruPinCache { cap: 2, items: vec![(1, true), (2, false)] };
    c.evict();
    assert_eq!(c.items, vec![(1, true)]);
}
"#,
        )
        .unwrap();

        let receipt = try_symbolic_rust_repair(
            dir.path(),
            "Fix failing tests: test_parse_limit_rejects_zero and test_cache_respects_pin",
        )
        .expect("should repair both files symbolically");
        assert_eq!(receipt.files_patched.len(), 2, "receipt={receipt:?}");
        assert!(receipt.summary.contains("0 LLM tokens"), "{}", receipt.summary);

        // Confirm patched workspace passes `rustc --test` standalone.
        let runner = VerifyRunner::RustcLib {
            root: dir.path().to_path_buf(),
            target: dir.path().join("src/lib.rs"),
        };
        let (ok, fails, log) = runner.run();
        assert!(ok && fails == 0, "patched repo still failing:\n{log}");
    }
}
