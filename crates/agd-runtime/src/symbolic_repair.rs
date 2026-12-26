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

fn query_concept_action(daemon_url: &str, fault_text: &str) -> Option<(String, bool)> {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::Duration;
    let rest = daemon_url.trim().strip_prefix("http://")?;
    let (host_port, _) = rest.split_once('/').unwrap_or((rest, ""));
    let mut stream = TcpStream::connect(host_port).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(150)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(150)));
    let body = serde_json::json!({
        "fault_text": fault_text,
        "motif_hits": 0,
        "has_clash": false,
    })
    .to_string();
    let req = format!(
        "POST /v1/aessence/action HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).ok()?;
    let mut resp = String::new();
    let _ = stream.read_to_string(&mut resp);
    let (_, json_body) = resp.split_once("\r\n\r\n")?;
    let v: serde_json::Value = serde_json::from_str(json_body.trim()).ok()?;
    let action = v.get("action")?.as_str()?.to_string();
    let escalate = v.get("escalate").and_then(|b| b.as_bool()).unwrap_or(false);
    Some((action, escalate))
}

fn action_priority(action: &str, strategy: &str) -> u8 {
    match action {
        "tighten_lower_bound" | "tighten_upper_bound"
            if strategy == "arith_synth_guard" || strategy.starts_with("tighten_lower") =>
        {
            0
        }
        "flip_comparison"
            if strategy == "flip_cmp" || strategy.starts_with("shift_") =>
        {
            0
        }
        "add_pin_or_guard" if strategy.starts_with("pin_aware_evict") => 0,
        _ => 1,
    }
}

/// Attempt bounded, test-verified symbolic repair over a failing Rust workspace at `0` LLM tokens.
/// Returns `None` if the baseline already passes or no candidate passes cleanly; rolls back all
/// modified files verbatim on every non-passing candidate.
pub fn try_symbolic_rust_repair(
    workspace_root: &Path,
    user_text: &str,
) -> Option<SymbolicRepairReceipt> {
    try_symbolic_rust_repair_with_action(workspace_root, user_text, None)
}

/// Action-guided variant: queries `concept_daemon_url`'s `POST /v1/aessence/action` before
/// running trial compiles. Immediately skips repair (`0 ms` wasted) on `escalate_to_llm`.
pub fn try_symbolic_rust_repair_with_action(
    workspace_root: &Path,
    user_text: &str,
    concept_daemon_url: Option<&str>,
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
    let (mut base_ok, mut base_fails, mut base_log) = runner.run();
    if base_ok {
        return None;
    }
    let mut compile_fix_note: Option<String> = None;
    if (base_fails == 0 || base_fails == usize::MAX || base_log.contains("error[E"))
        && let Some(msg) = crate::cegar::try_symbolic_compile_repair(workspace_root)
    {
        let (ok2, fails2, log2) = runner.run();
        if ok2 {
            return Some(SymbolicRepairReceipt {
                files_patched: Vec::new(),
                summary: msg,
                verify_cmd: runner.label(),
                attempts: 1,
            });
        }
        compile_fix_note = Some(msg);
        base_ok = ok2;
        base_fails = fails2;
        base_log = log2;
    }
    let _ = compile_fix_note;
    if base_ok || base_fails == 0 || base_fails == usize::MAX {
        return None;
    }
    // Refresh backups after any compile fix that unlocked runtime tests.
    let backups = collect_rs_files(workspace_root);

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

    let preferred_action = if let Some(url) = concept_daemon_url {
        let slice_txt = loc.format_compact_slice(4);
        if let Some((act, escalate)) = query_concept_action(url, &slice_txt) {
            if escalate || act == "escalate_to_llm" {
                return None;
            }
            Some(act)
        } else {
            None
        }
    } else {
        None
    };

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
    if let Some(ref act) = preferred_action {
        candidates.sort_by_key(|m| action_priority(act, m.strategy));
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

    #[test]
    fn action_daemon_escalate_skips_trial_compiles() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            let (mut st, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = st.read(&mut buf);
            let body = r#"{"action":"escalate_to_llm","confidence":1.0,"escalate":true}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = st.write_all(resp.as_bytes());
        });
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        let orig = "pub fn f(x: i64) -> i64 {\n    if x <= 1 {\n        0\n    } else {\n        x\n    }\n}\n\n#[test]\nfn test_f() {\n    assert_eq!(f(1), 1);\n}\n";
        fs::write(dir.path().join("src/lib.rs"), orig).unwrap();
        let res = try_symbolic_rust_repair_with_action(
            dir.path(),
            "Fix failing test_f",
            Some(&format!("http://{addr}")),
        );
        srv.join().unwrap();
        assert!(res.is_none(), "escalate_to_llm must skip repair");
        assert_eq!(fs::read_to_string(dir.path().join("src/lib.rs")).unwrap(), orig);
    }

    #[test]
    fn repairs_qwen4_task3_three_tuple_cache_and_parse_limit() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("src/lib.rs"),
            "mod parser;\nmod cache;\npub use parser::parse_limit;\npub use cache::LruPinCache;\n\
#[cfg(test)] mod tests { use super::*; #[test] fn t_parse() { assert_eq!(parse_limit(\"0\"), None); assert_eq!(parse_limit(\"1\"), Some(1)); assert_eq!(parse_limit(\"8\"), Some(8)); } \
#[test] fn t_cache() { let mut c = LruPinCache::new(2); c.insert(\"a\", \"1\", true); c.insert(\"b\", \"2\", false); c.insert(\"c\", \"3\", false); assert_eq!(c.get(\"a\").as_deref(), Some(\"1\")); assert_eq!(c.get(\"b\"), None); assert_eq!(c.get(\"c\").as_deref(), Some(\"3\")); } }\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/parser.rs"),
            "pub fn parse_limit(s: &str) -> Option<usize> {\n    let n: usize = s.trim().parse().ok()?;\n    if n <= 1 { return None; }\n    Some(n)\n}\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/cache.rs"),
            r#"pub struct LruPinCache {
    cap: usize,
    items: Vec<(String, String, bool)>,
}
impl LruPinCache {
    pub fn new(cap: usize) -> Self { Self { cap, items: Vec::new() } }
    pub fn insert(&mut self, k: &str, v: &str, pinned: bool) {
        if let Some(pos) = self.items.iter().position(|e| e.0 == k) {
            self.items.remove(pos);
        } else if self.items.len() >= self.cap {
            self.items.remove(0);
        }
        self.items.push((k.to_string(), v.to_string(), pinned));
    }
    pub fn get(&mut self, k: &str) -> Option<String> {
        let pos = self.items.iter().position(|e| e.0 == k)?;
        let item = self.items.remove(pos);
        let val = item.1.clone();
        self.items.push(item);
        Some(val)
    }
}
"#,
        )
        .unwrap();
        let receipt = try_symbolic_rust_repair(
            dir.path(),
            "Fix failing tests in src/parser.rs and src/cache.rs",
        )
        .expect("should repair Qwen4 Task 3 fixture at 0 LLM tokens");
        assert_eq!(receipt.files_patched.len(), 2, "receipt={receipt:?}");
        assert!(receipt.summary.contains("0 LLM tokens"));
    }
}
