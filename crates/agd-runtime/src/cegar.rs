//! Clean-context Worktree CEGAR (Counterexample-Guided Abstraction Refinement) loop helpers.
//!
//! Converts low-`pass@1` local models (e.g., `Qwen4-35B-A3B`) into high-`pass@K` verified coders:
//! - Compacts compiler/test failures to minimal counterexamples (`max_diag_bytes`).
//! - Computes BLAKE3 `error_fingerprint` to detect repeated identical failures (`Discontinuity`
//!   loops) and trigger a clean-context `branch_temp` escape instead of snowballing transcripts.
//! - Refuses to merge any worktree patch whose verification oracle has not passed.

/// Configuration for the bounded CEGAR verification/repair loop.
#[derive(Debug, Clone, PartialEq)]
pub struct CegarConfig {
    pub max_attempts: usize,
    pub branch_on_repeat_error: bool,
    pub initial_temp: f32,
    pub branch_temp: f32,
    pub max_diag_bytes: usize,
}

impl Default for CegarConfig {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            branch_on_repeat_error: true,
            initial_temp: 0.2,
            branch_temp: 0.6,
            max_diag_bytes: 2_048,
        }
    }
}

/// Outcome of running a verification oracle stage (`analytic`, `check`, `test`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OracleVerdict {
    pub passed: bool,
    pub stage: &'static str,
    pub error_fingerprint: Option<String>,
    pub compact_diagnostic: String,
}

/// Summary returned when a CEGAR loop terminates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CegarOutcome {
    pub passed: bool,
    pub attempts: usize,
    pub branched: bool,
    pub last_diag: String,
}

/// Extract concise compiler/test error lines and a stable BLAKE3 fingerprint.
pub fn compact_compiler_diagnostic(raw: &str, max_bytes: usize) -> (String, String) {
    let mut kept = Vec::new();
    let mut norm_lines = Vec::new();
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let is_signal = t.starts_with("error")
            || t.starts_with("FAILED")
            || t.contains("panicked at")
            || t.contains("assertion")
            || t.contains("--> ")
            || t.starts_with("test ") && t.ends_with("FAILED")
            || t.starts_with("failures:")
            || t.starts_with("left:")
            || t.starts_with("right:");
        if is_signal {
            kept.push(t);
            norm_lines.push(t.to_ascii_lowercase());
        }
    }
    let body = if kept.is_empty() {
        let tail: Vec<&str> = raw.lines().rev().take(20).collect();
        tail.into_iter().rev().collect::<Vec<_>>().join("\n")
    } else {
        kept.join("\n")
    };
    let max_b = max_bytes.max(128);
    let compact = if body.len() > max_b {
        let mut end = max_b;
        while end > 0 && !body.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}\n...[truncated]", &body[..end])
    } else {
        body
    };
    let fp_src = if norm_lines.is_empty() {
        compact.as_str().to_string()
    } else {
        norm_lines.join("\n")
    };
    let fp = blake3::hash(fp_src.as_bytes()).to_hex().to_string();
    (compact, fp)
}

/// Build a minimal clean-context CEGAR repair prompt without stacking prior failed transcripts.
pub fn build_cegar_retry_prompt(
    original_task: &str,
    attempt: usize,
    repeated_error: bool,
    diag: &str,
) -> String {
    build_cegar_retry_prompt_with_prev(original_task, attempt, repeated_error, None, diag)
}

/// Like [`build_cegar_retry_prompt`], emitting a compact diagnostic diff when `prev_diag`
/// overlaps with `diag`.
pub fn build_cegar_retry_prompt_with_prev(
    original_task: &str,
    attempt: usize,
    repeated_error: bool,
    prev_diag: Option<&str>,
    diag: &str,
) -> String {
    let strategy = if repeated_error {
        "WARNING: The previous repair hit the EXACT SAME error signature (Discontinuity loop). \
         Do NOT repeat the previous patch approach — step back, re-read the failing assertion, \
         and take a genuinely different minimal fix."
    } else {
        "Fix ONLY the root cause shown in the minimal oracle counterexample below."
    };
    let rendered = match prev_diag {
        Some(prev) if !repeated_error => {
            agd_core::elision::diff_diagnostic_retry(prev, diag).unwrap_or_else(|| diag.to_string())
        }
        _ => diag.to_string(),
    };
    format!(
        "CEGAR repair attempt {attempt}.\n{strategy}\n\n\
         <oracle_counterexample>\n{rendered}\n</oracle_counterexample>\n\n\
         Original task:\n{original_task}"
    )
}

fn collect_machine_applicable_spans(
    val: &serde_json::Value,
    out: &mut Vec<(String, usize, usize, String)>,
) {
    if let Some(spans) = val.get("spans").and_then(serde_json::Value::as_array) {
        for s in spans {
            let app = s.get("suggestion_applicability").and_then(serde_json::Value::as_str);
            if app != Some("MachineApplicable") {
                continue;
            }
            let Some(file_name) = s.get("file_name").and_then(serde_json::Value::as_str) else {
                continue;
            };
            if file_name.is_empty()
                || file_name.starts_with('/')
                || file_name.contains("..")
                || file_name.contains(".env")
                || file_name.contains(".ssh")
            {
                continue;
            }
            let Some(replacement) = s.get("suggested_replacement").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let (Some(byte_start), Some(byte_end)) = (
                s.get("byte_start").and_then(serde_json::Value::as_u64).and_then(|n| usize::try_from(n).ok()),
                s.get("byte_end").and_then(serde_json::Value::as_u64).and_then(|n| usize::try_from(n).ok()),
            ) else {
                continue;
            };
            if byte_start <= byte_end {
                out.push((file_name.to_string(), byte_start, byte_end, replacement.to_string()));
            }
        }
    }
    if let Some(children) = val.get("children").and_then(serde_json::Value::as_array) {
        for child in children {
            collect_machine_applicable_spans(child, out);
        }
    }
}

/// Apply non-overlapping `MachineApplicable` suggestions from `cargo --message-format=json`
/// output directly to workspace files with zero LLM tokens. Returns count of applied edits.
pub fn apply_machine_applicable_json_spans(
    workspace_root: &std::path::Path,
    cargo_json_stdout: &str,
) -> usize {
    use std::collections::{BTreeMap, HashSet};

    let mut raw_edits: Vec<(String, usize, usize, String)> = Vec::new();
    for line in cargo_json_stdout.lines() {
        let Ok(val) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if val.get("reason").and_then(serde_json::Value::as_str) != Some("compiler-message") {
            continue;
        }
        if let Some(msg) = val.get("message") {
            collect_machine_applicable_spans(msg, &mut raw_edits);
        }
    }
    if raw_edits.is_empty() {
        return 0;
    }

    let mut by_file: BTreeMap<String, Vec<(usize, usize, String)>> = BTreeMap::new();
    let mut seen: HashSet<(String, usize, usize)> = HashSet::new();
    for (file, start, end, repl) in raw_edits {
        if seen.insert((file.clone(), start, end)) {
            by_file.entry(file).or_default().push((start, end, repl));
        }
    }

    let mut applied = 0usize;
    for (rel, mut spans) in by_file {
        let path = workspace_root.join(&rel);
        let Ok(mut bytes) = std::fs::read(&path) else {
            continue;
        };
        spans.sort_by_key(|(s, e, _)| (*s, *e));
        // Discard any overlapping spans conservatively.
        let mut non_overlapping: Vec<(usize, usize, String)> = Vec::with_capacity(spans.len());
        let mut prev_end = 0usize;
        for (s, e, r) in spans {
            if s >= prev_end && e <= bytes.len() {
                prev_end = e;
                non_overlapping.push((s, e, r));
            }
        }
        // Apply descending by byte_start so earlier offsets stay exact.
        let mut changed = false;
        for (s, e, r) in non_overlapping.into_iter().rev() {
            if s <= e && e <= bytes.len() {
                bytes.splice(s..e, r.into_bytes());
                applied += 1;
                changed = true;
            }
        }
        if changed {
            let _ = std::fs::write(&path, &bytes);
        }
    }
    applied
}

/// Run `cargo check --tests --message-format=json --quiet` and apply any `MachineApplicable`
/// compiler suggestions directly (`0` LLM tokens). Returns number of applied edits.
pub fn try_apply_rustc_machine_applicable_fixes(workspace_root: &std::path::Path) -> usize {
    if !workspace_root.join("Cargo.toml").exists() {
        return 0;
    }
    let Ok(out) = std::process::Command::new("cargo")
        .args(["check", "--tests", "--message-format=json", "--quiet"])
        .current_dir(workspace_root)
        .output()
    else {
        return 0;
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    apply_machine_applicable_json_spans(workspace_root, &stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_diagnostic_filters_signal_and_detects_repeat_fingerprint() {
        let raw1 = "Compiling foo v0.1.0\n   Downloading bar\nerror[E0308]: mismatched types\n  --> src/lib.rs:12:5\n";
        let raw2 = "Compiling foo v0.1.0\nerror[E0308]: mismatched types\n  --> src/lib.rs:12:5\n";
        let (d1, fp1) = compact_compiler_diagnostic(raw1, 1024);
        let (_d2, fp2) = compact_compiler_diagnostic(raw2, 1024);
        assert!(d1.contains("error[E0308]"));
        assert!(!d1.contains("Downloading bar"));
        assert_eq!(fp1, fp2, "same error lines must produce identical fingerprint");

        let prompt = build_cegar_retry_prompt("Fix parser", 2, true, &d1);
        assert!(prompt.contains("Discontinuity loop"));
        assert!(prompt.contains("<oracle_counterexample>"));
        assert!(prompt.contains("Fix parser"));
    }

    #[test]
    fn compact_diagnostic_respects_utf8_byte_limit() {
        let big = format!("error: {}\n", "é".repeat(500));
        let (compact, fp) = compact_compiler_diagnostic(&big, 200);
        assert!(compact.len() < 240);
        assert!(compact.contains("...[truncated]"));
        assert_eq!(fp.len(), 64);
    }

    #[test]
    fn apply_machine_applicable_json_spans_fixes_multiple_non_overlapping_edits() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let file = src_dir.join("main.rs");
        let orig = "fn main() { let x: i32 = 1; let y: i32 = 2; println!(\"{x} {y}\"); }";
        std::fs::write(&file, orig).unwrap();
        let s1 = orig.find("x: i32").unwrap();
        let s2 = orig.find("y: i32").unwrap();
        let json_lines = format!(
            "{{\"reason\":\"compiler-message\",\"message\":{{\"spans\":[],\"children\":[{{\"spans\":[{{\"file_name\":\"src/main.rs\",\"byte_start\":{s1},\"byte_end\":{},\"suggestion_applicability\":\"MachineApplicable\",\"suggested_replacement\":\"mut x: i32\"}}]}},{{\"spans\":[{{\"file_name\":\"src/main.rs\",\"byte_start\":{s2},\"byte_end\":{},\"suggestion_applicability\":\"MachineApplicable\",\"suggested_replacement\":\"mut y: i32\"}}]}}]}}}}\n",
            s1 + 6,
            s2 + 6
        );
        let applied = apply_machine_applicable_json_spans(dir.path(), &json_lines);
        assert_eq!(applied, 2);
        let updated = std::fs::read_to_string(&file).unwrap();
        assert_eq!(
            updated,
            "fn main() { let mut x: i32 = 1; let mut y: i32 = 2; println!(\"{x} {y}\"); }"
        );
    }
}
