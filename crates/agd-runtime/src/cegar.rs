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
}
