//! Proactive deterministic elision (`arXiv:2609.20804`) for large tool outputs.
//!
//! Raw tool stdout/stderr is archived verbatim in `History`, while `Present` (Tier 2)
//! receives a deterministically structured slice preserving the exit code, leading lines,
//! high-signal middle diagnostic lines with 1-based line numbers, trailing lines, and a
//! hard UTF-8-safe byte cap.

use serde::{Deserialize, Serialize};

const OMISSION_SUFFIX_TEMPLATE_HEAD: &str = "... [omitted ";
const OMISSION_SUFFIX_TEMPLATE_TAIL: &str = " lines; full output archived in History] ...";
const TRUNCATION_MARKER: &str = "\n... [truncated to byte cap; full output archived in History]";

/// Configuration controlling proactive deterministic elision of tool outputs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElisionConfig {
    /// Maximum byte size allowed in `Present` before deterministic elision triggers.
    pub max_bytes: usize,
    /// Number of leading lines to preserve.
    pub head_lines: usize,
    /// Number of trailing lines to preserve.
    pub tail_lines: usize,
    /// Maximum number of middle diagnostic lines to extract and preserve.
    pub max_diagnostic_lines: usize,
}

impl Default for ElisionConfig {
    fn default() -> Self {
        Self {
            max_bytes: 8_192,
            head_lines: 10,
            tail_lines: 15,
            max_diagnostic_lines: 30,
        }
    }
}

fn looks_like_structured_or_hashline(raw: &str, lines: &[&str]) -> bool {
    let trimmed = raw.trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return true;
    }
    // Hashlined `fs_read` slices start with `<line_no>:<4hex> |` (or `[file:` / `[unchanged_residual]`).
    if let Some(first) = lines.iter().copied().find(|l| !l.trim().is_empty()) {
        let f = first.trim_start();
        if f.starts_with("[unchanged_residual]") || f.starts_with("[file:") {
            return true;
        }
        if let Some((lhs, _)) = f.split_once('|')
            && let Some((num_part, hash_part)) = lhs.trim().split_once(':')
            && !num_part.is_empty()
            && num_part.bytes().all(|b| b.is_ascii_digit())
            && hash_part.len() >= 4
            && hash_part.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return true;
        }
    }
    false
}

/// Result of applying [`elide_tool_output`] to a raw tool output string.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElidedOutput {
    pub content: String,
    pub was_elided: bool,
    pub original_bytes: usize,
    pub original_lines: usize,
    pub omitted_lines: usize,
}

/// Deterministically elide `raw` when it exceeds `cfg.max_bytes`.
///
/// Outputs within `cfg.max_bytes` are returned verbatim with `was_elided == false`.
/// Larger outputs preserve:
/// 1. `[exit_code: N]` header when `exit_code` is `Some(N)`.
/// 2. First `cfg.head_lines` lines.
/// 3. Up to `cfg.max_diagnostic_lines` middle lines matching high-signal diagnostic
///    patterns, prefixed with their 1-based original line numbers.
/// 4. Last `cfg.tail_lines` lines.
/// 5. Omission markers and a hard UTF-8-safe cap at `cfg.max_bytes`.
pub fn elide_tool_output(raw: &str, exit_code: Option<i32>, cfg: &ElisionConfig) -> ElidedOutput {
    let original_bytes = raw.len();
    let lines: Vec<&str> = raw.lines().collect();
    let original_lines = lines.len();

    let is_plain_log = original_lines >= 20 && !looks_like_structured_or_hashline(raw, &lines);
    let effective_max_bytes = if exit_code == Some(0) && is_plain_log && cfg.max_bytes > 1_536 {
        1_536
    } else {
        cfg.max_bytes
    };

    if original_bytes <= effective_max_bytes {
        return ElidedOutput {
            content: raw.to_string(),
            was_elided: false,
            original_bytes,
            original_lines,
            omitted_lines: 0,
        };
    }

    let nonzero_exit = matches!(exit_code, Some(code) if code != 0);
    let (eff_head, eff_tail) = if exit_code == Some(0) {
        let has_diag = lines.iter().any(|line| is_diagnostic_line(line, false));
        if has_diag {
            (cfg.head_lines, cfg.tail_lines)
        } else {
            (cfg.head_lines.min(3), cfg.tail_lines.min(5))
        }
    } else if nonzero_exit {
        let has_diag = lines.iter().any(|line| is_diagnostic_line(line, true));
        if has_diag {
            (cfg.head_lines.min(4), cfg.tail_lines.min(6))
        } else {
            (cfg.head_lines, cfg.tail_lines)
        }
    } else {
        (cfg.head_lines, cfg.tail_lines)
    };

    let head_end = eff_head.min(original_lines);
    let tail_start = original_lines.saturating_sub(eff_tail).max(head_end);

    let mut diag_indices = Vec::new();
    if cfg.max_diagnostic_lines > 0 && head_end < tail_start {
        for (idx, line) in lines.iter().enumerate().take(tail_start).skip(head_end) {
            if is_diagnostic_line(line, nonzero_exit) {
                diag_indices.push(idx);
                if diag_indices.len() >= cfg.max_diagnostic_lines {
                    break;
                }
            }
        }
    }

    let kept_lines = head_end + diag_indices.len() + (original_lines - tail_start);
    let mut omitted_lines = original_lines.saturating_sub(kept_lines);

    let mut out_parts: Vec<String> = Vec::new();

    if let Some(code) = exit_code {
        out_parts.push(format!("[exit_code: {code}]"));
    }

    for line in &lines[..head_end] {
        out_parts.push((*line).to_string());
    }

    if head_end < tail_start {
        let mut cursor = head_end;
        for &diag_idx in &diag_indices {
            if diag_idx > cursor {
                out_parts.push(format_omission_marker(diag_idx - cursor));
            }
            out_parts.push(format!("[line {}] {}", diag_idx + 1, lines[diag_idx]));
            cursor = diag_idx + 1;
        }
        if tail_start > cursor {
            out_parts.push(format_omission_marker(tail_start - cursor));
        }
    }

    for line in &lines[tail_start..] {
        out_parts.push((*line).to_string());
    }

    let mut content = out_parts.join("\n");
    if content.len() > effective_max_bytes {
        let (capped, capped_omitted) = fit_within_byte_cap(
            exit_code,
            &lines,
            head_end,
            &diag_indices,
            tail_start,
            effective_max_bytes,
        );
        content = capped;
        omitted_lines = capped_omitted;
    }

    ElidedOutput {
        content,
        was_elided: true,
        original_bytes,
        original_lines,
        omitted_lines,
    }
}

fn format_omission_marker(count: usize) -> String {
    format!("{OMISSION_SUFFIX_TEMPLATE_HEAD}{count}{OMISSION_SUFFIX_TEMPLATE_TAIL}")
}

fn is_diagnostic_line(line: &str, nonzero_exit: bool) -> bool {
    if line.contains("error[")
        || line.contains("error:")
        || line.contains("Error:")
        || line.contains("ERROR")
        || line.contains("FAILED")
        || line.contains("[FAIL]")
        || line.contains("panicked at")
        || line.contains("Traceback")
        || line.contains("AssertionError")
        || line.contains("--> ")
    {
        return true;
    }

    if nonzero_exit && line.contains("warning:") {
        return true;
    }

    line.to_ascii_lowercase().contains("caused by")
}

/// Shrink head/tail budgets to fit diagnostics and tail inside `max_bytes` before falling
/// back to a UTF-8-safe byte truncation.
fn fit_within_byte_cap(
    exit_code: Option<i32>,
    lines: &[&str],
    head_end: usize,
    diag_indices: &[usize],
    tail_start: usize,
    max_bytes: usize,
) -> (String, usize) {
    let mut parts: Vec<String> = Vec::new();
    if let Some(code) = exit_code {
        parts.push(format!("[exit_code: {code}]"));
    }

    // Reserve room for diagnostics and at least some tail before spending budget on head.
    let header_bytes = parts.iter().map(|s| s.len() + 1).sum::<usize>();
    let mut diag_lines: Vec<(usize, String)> = diag_indices
        .iter()
        .map(|&idx| (idx, format!("[line {}] {}", idx + 1, lines[idx])))
        .collect();

    let diag_budget = max_bytes.saturating_sub(header_bytes) / 2;
    let mut diag_bytes = 0usize;
    diag_lines.retain(|(_, formatted)| {
        let needed = formatted.len() + 1;
        if diag_bytes + needed <= diag_budget {
            diag_bytes += needed;
            true
        } else {
            false
        }
    });

    let remaining_for_head_tail = max_bytes.saturating_sub(header_bytes + diag_bytes);
    let head_budget = remaining_for_head_tail / 3;
    let tail_budget = remaining_for_head_tail.saturating_sub(head_budget);

    let mut kept_head = 0usize;
    let mut used_head = 0usize;
    for line in &lines[..head_end] {
        let needed = line.len() + 1;
        if used_head + needed <= head_budget {
            parts.push((*line).to_string());
            used_head += needed;
            kept_head += 1;
        } else {
            break;
        }
    }

    let mut tail_slice: Vec<&str> = Vec::new();
    let mut used_tail = 0usize;
    for line in lines[tail_start..].iter().rev() {
        let needed = line.len() + 1;
        if used_tail + needed <= tail_budget {
            tail_slice.push(*line);
            used_tail += needed;
        } else {
            break;
        }
    }
    tail_slice.reverse();
    let effective_tail_start = lines.len().saturating_sub(tail_slice.len());

    let mut kept_diags = 0usize;
    let mut cursor = kept_head;
    for (idx, formatted) in diag_lines {
        if idx < cursor || idx >= effective_tail_start {
            continue;
        }
        if idx > cursor {
            parts.push(format_omission_marker(idx - cursor));
        }
        parts.push(formatted);
        cursor = idx + 1;
        kept_diags += 1;
    }
    if effective_tail_start > cursor {
        parts.push(format_omission_marker(effective_tail_start - cursor));
    }

    let kept_tail = tail_slice.len();
    for line in tail_slice {
        parts.push(line.to_string());
    }

    let omitted = lines
        .len()
        .saturating_sub(kept_head + kept_diags + kept_tail);
    (truncate_utf8_to_cap(&parts.join("\n"), max_bytes), omitted)
}

fn truncate_utf8_to_cap(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    if max_bytes == 0 {
        return String::new();
    }
    if max_bytes > TRUNCATION_MARKER.len() {
        let prefix_cap = floor_char_boundary(s, max_bytes - TRUNCATION_MARKER.len());
        let mut out = String::with_capacity(prefix_cap + TRUNCATION_MARKER.len());
        out.push_str(&s[..prefix_cap]);
        out.push_str(TRUNCATION_MARKER);
        out
    } else {
        let cap = floor_char_boundary(s, max_bytes);
        s[..cap].to_string()
    }
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    let mut idx = max_bytes.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_output_passes_through_verbatim() {
        let cfg = ElisionConfig::default();
        let raw = "compiling agd-core\nfinished dev target in 0.42s\n";
        let out = elide_tool_output(raw, Some(0), &cfg);
        assert!(!out.was_elided);
        assert_eq!(out.content, raw);
        assert_eq!(out.original_bytes, raw.len());
        assert_eq!(out.original_lines, 2);
        assert_eq!(out.omitted_lines, 0);
    }

    #[test]
    fn large_build_log_preserves_middle_diagnostics_with_line_numbers() {
        let mut lines = Vec::new();
        for i in 1..=120 {
            match i {
                55 => lines.push("error[E0308]: mismatched types".to_string()),
                56 => lines.push(" --> src/main.rs:42:5".to_string()),
                57 => lines.push("warning: unused variable: `x`".to_string()),
                70 => lines.push("Caused by: type mismatch in closure".to_string()),
                _ => lines.push(format!(
                    "   Compiling crate_{i:03} v0.1.0 (/workspace/crates/crate_{i:03}) padding-text-for-size"
                )),
            }
        }
        let raw = lines.join("\n");
        let cfg = ElisionConfig {
            max_bytes: 2_048,
            head_lines: 5,
            tail_lines: 5,
            max_diagnostic_lines: 20,
        };

        let out = elide_tool_output(&raw, Some(101), &cfg);
        assert!(out.was_elided);
        assert!(out.content.len() <= cfg.max_bytes);
        assert_eq!(out.original_lines, 120);
        assert!(out.omitted_lines > 0);
        assert!(out.content.starts_with("[exit_code: 101]\n"));
        assert!(out.content.contains("[line 55] error[E0308]: mismatched types"));
        assert!(out.content.contains("[line 56]  --> src/main.rs:42:5"));
        assert!(out.content.contains("[line 57] warning: unused variable: `x`"));
        assert!(out.content.contains("[line 70] Caused by: type mismatch in closure"));
        assert!(out.content.contains("full output archived in History"));
        assert!(out.content.contains("crate_001"));
        assert!(out.content.contains("crate_120"));
    }

    #[test]
    fn warnings_only_preserved_on_nonzero_exit() {
        let mut lines = Vec::new();
        for i in 1..=80 {
            if i == 40 {
                lines.push("warning: unused import `std::fmt`".to_string());
            } else {
                lines.push(format!("verbose output line {i:03} with extra padding text"));
            }
        }
        let raw = lines.join("\n");
        let cfg = ElisionConfig {
            max_bytes: 1_024,
            head_lines: 5,
            tail_lines: 5,
            max_diagnostic_lines: 10,
        };

        let ok_out = elide_tool_output(&raw, Some(0), &cfg);
        assert!(!ok_out.content.contains("[line 40]"));

        let err_out = elide_tool_output(&raw, Some(1), &cfg);
        assert!(err_out.content.contains("[line 40] warning: unused import"));
    }

    #[test]
    fn utf8_multibyte_safety_on_hard_byte_cap() {
        // 4-byte emoji repeated on a single long line so truncation lands mid-codepoint.
        let raw = "🦀".repeat(500);
        let cfg = ElisionConfig {
            max_bytes: 101,
            head_lines: 5,
            tail_lines: 5,
            max_diagnostic_lines: 5,
        };
        let out = elide_tool_output(&raw, Some(1), &cfg);
        assert!(out.was_elided);
        assert!(out.content.len() <= cfg.max_bytes);
        assert!(std::str::from_utf8(out.content.as_bytes()).is_ok());

        // Tiny byte cap smaller than truncation marker itself.
        let tiny_cfg = ElisionConfig {
            max_bytes: 7,
            ..cfg
        };
        let tiny_out = elide_tool_output(&raw, None, &tiny_cfg);
        assert!(tiny_out.was_elided);
        assert!(tiny_out.content.len() <= 7);
        assert!(std::str::from_utf8(tiny_out.content.as_bytes()).is_ok());
    }

    #[test]
    fn zero_panic_edge_cases() {
        let zero_cfg = ElisionConfig {
            max_bytes: 0,
            head_lines: 0,
            tail_lines: 0,
            max_diagnostic_lines: 0,
        };

        let empty = elide_tool_output("", None, &zero_cfg);
        assert!(!empty.was_elided);
        assert_eq!(empty.content, "");
        assert_eq!(empty.original_lines, 0);

        let non_empty = elide_tool_output("hello\nworld", Some(2), &zero_cfg);
        assert!(non_empty.was_elided);
        assert_eq!(non_empty.content, "");
        assert_eq!(non_empty.omitted_lines, 2);
    }

    #[test]
    fn green_and_failing_450_line_test_suites_elide_compactly() {
        let cfg = ElisionConfig::default();

        let mut green_lines: Vec<String> = (1..=450)
            .map(|i| format!("[PASS] test_case_{i:03} ... ok (padding for log size)"))
            .collect();
        green_lines.push("SUMMARY: 450/450 passed".to_string());
        let green_raw = green_lines.join("\n");

        let green_out = elide_tool_output(&green_raw, Some(0), &cfg);
        assert!(green_out.was_elided);
        assert!(
            green_out.content.len() < 600,
            "expected green elided output < 600 bytes, got {}",
            green_out.content.len()
        );
        assert!(
            green_out.content.lines().count() <= 10,
            "expected green elided output <= 10 lines, got {}",
            green_out.content.lines().count()
        );
        assert!(green_out.content.contains("[exit_code: 0]"));
        assert!(green_out.content.contains("SUMMARY: 450/450 passed"));

        let mut fail_lines: Vec<String> = Vec::with_capacity(451);
        for i in 1..=450 {
            if i == 225 || i == 226 {
                fail_lines.push(format!("[FAIL] test_case_{i:03} ... assertion failed"));
            } else {
                fail_lines.push(format!("[PASS] test_case_{i:03} ... ok (padding for log size)"));
            }
        }
        fail_lines.push("SUMMARY: 448/450 passed, 2 failed".to_string());
        let fail_raw = fail_lines.join("\n");

        let fail_out = elide_tool_output(&fail_raw, Some(1), &cfg);
        assert!(fail_out.was_elided);
        assert!(
            fail_out.content.len() < 900,
            "expected failing elided output < 900 bytes, got {}",
            fail_out.content.len()
        );
        assert!(fail_out.content.contains("[exit_code: 1]"));
        assert!(fail_out.content.contains("[line 225]"));
        assert!(fail_out.content.contains("[line 226]"));
        assert!(fail_out.content.contains("SUMMARY"));
    }
}
