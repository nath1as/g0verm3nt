//! Proactive deterministic elision (`arXiv:2609.20804`) for large tool outputs.
//!
//! Raw tool stdout/stderr is archived verbatim in `History`, while `Present` (Tier 2)
//! receives a deterministically structured slice preserving the exit code, leading lines,
//! high-signal middle diagnostic lines with 1-based line numbers, trailing lines, and a
//! hard UTF-8-safe byte cap.

use serde::{Deserialize, Serialize};

const TRUNCATION_MARKER: &str =
    "\n... [truncated at the byte cap; get the rest with fs_read start_line/end_line or sed -n 'A,Bp' in narrower slices]";

/// Largest result that passes whole when the model explicitly asked for it (`fs_read` with
/// `force_full` or a line range, `bash` with `full`); the same as the harness-wide tool output cap.
pub const EXPLICIT_REQUEST_CAP_BYTES: usize = 30_000;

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
    /// "Off" mode: no head/tail elision and no exit-0 rules; the only limit is a plain cut of
    /// the head at `max_bytes` characters, with a visible marker (see [`ElisionConfig::off`]).
    #[serde(default)]
    pub off: bool,
    /// Budget-aware mode when non-zero: an output of at most this many bytes passes whole (no
    /// head/tail, diagnostic or exit-0 rule); above it the rules apply with `max_bytes` as the cap.
    /// `0`: the legacy rules ([`ElisionMode::Legacy`]).
    #[serde(default)]
    pub full_bytes: usize,
    /// When `true`, strip repetitive build/download/test progress noise before byte capping
    /// while preserving diagnostics, file locations, summaries, and exit status.
    #[serde(default)]
    pub strip_build_noise: bool,
}

/// How tool results are shortened before they reach the model.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ElisionMode {
    /// Whole up to a size that depends on the context budget, the legacy rules above it.
    #[default]
    Budget,
    /// The fixed 8 KiB rules of [`ElisionConfig::default`].
    Legacy,
    /// No elision: whole, cut only at the hard cap ([`ElisionConfig::off`]).
    Off,
}

impl ElisionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Budget => "budget",
            Self::Legacy => "legacy",
            Self::Off => "off",
        }
    }
}

impl std::str::FromStr for ElisionMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim() {
            "budget" => Ok(Self::Budget),
            "legacy" => Ok(Self::Legacy),
            "off" => Ok(Self::Off),
            other => Err(format!("unknown elision mode `{other}` (expected budget, legacy or off)")),
        }
    }
}

/// Smallest `full_bytes` of the budget mode, the legacy size cap.
const MIN_FULL_BYTES: usize = 8_192;

impl ElisionConfig {
    /// `full_bytes` of the budget mode: 3% of `budget_tokens` at 4 bytes per token, at least
    /// 8192 and at most `hard_cap`.
    pub fn full_bytes_for_budget(budget_tokens: usize, hard_cap: usize) -> usize {
        (budget_tokens.saturating_mul(4) * 3 / 100).clamp(MIN_FULL_BYTES, hard_cap.max(MIN_FULL_BYTES))
    }

    /// Budget-aware elision for a turn materialised against `budget_tokens`.
    pub fn budget(budget_tokens: usize, hard_cap: usize) -> Self {
        let full_bytes = Self::full_bytes_for_budget(budget_tokens, hard_cap);
        Self { max_bytes: full_bytes, full_bytes, ..Self::default() }
    }

    /// The config of `mode`; `hard_cap` is arm B's cap, `budget_tokens` the context budget.
    pub fn for_mode(mode: ElisionMode, budget_tokens: usize, hard_cap: usize) -> Self {
        match mode {
            ElisionMode::Budget => Self::budget(budget_tokens, hard_cap),
            ElisionMode::Legacy => Self::default(),
            ElisionMode::Off => Self::off(hard_cap),
        }
    }

    /// No elision: output is passed whole, cut at `cap_chars` characters if longer.
    pub fn off(cap_chars: usize) -> Self {
        Self { max_bytes: cap_chars, off: true, ..Self::default() }
    }

    /// Compact deterministic elision tuned for local small-context models.
    /// Strips repetitive build/download/test progress noise before byte capping while
    /// preserving diagnostics, file locations, summaries, and exit status.
    pub fn local_compact() -> Self {
        Self {
            max_bytes: 3_584,
            head_lines: 6,
            tail_lines: 10,
            max_diagnostic_lines: 18,
            off: false,
            full_bytes: 0,
            strip_build_noise: true,
        }
    }
}

impl Default for ElisionConfig {
    fn default() -> Self {
        Self {
            max_bytes: 8_192,
            head_lines: 10,
            tail_lines: 15,
            max_diagnostic_lines: 30,
            off: false,
            full_bytes: 0,
            strip_build_noise: false,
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

fn is_build_progress_noise_line(line: &str) -> bool {
    if is_diagnostic_line(line, true) {
        return false;
    }
    let t = line.trim_start();
    if t.contains("test result:") || t.contains("SUMMARY:") || t.starts_with("Finished ") {
        return false;
    }
    if t.starts_with("Compiling ")
        || t.starts_with("Downloading ")
        || t.starts_with("Downloaded ")
        || t.starts_with("Updating ")
        || t.starts_with("Fetching ")
        || t.starts_with("Locking ")
        || t.starts_with("Checking ")
        || t.starts_with("Fresh ")
        || t.starts_with("Blocking waiting for file lock")
        || t.starts_with("Adding ")
        || t.starts_with("Removing ")
        || t.starts_with("Resolving ")
        || t.starts_with("Counting objects:")
        || t.starts_with("Compressing objects:")
        || t.starts_with("Receiving objects:")
        || t.starts_with("Writing objects:")
        || t.starts_with("Unpacking objects:")
        || t.starts_with("Preparing to unpack")
        || t.starts_with("Setting up ")
        || t.starts_with("Selecting previously unselected")
    {
        return true;
    }
    t.starts_with("test ") && t.ends_with(" ... ok")
}

/// Strip repetitive build/download/test progress noise lines while keeping every diagnostic,
/// file reference, failure marker, and summary line intact. Returns `(filtered, removed_count)`.
pub fn strip_build_progress_noise(raw: &str) -> (String, usize) {
    let mut kept: Vec<&str> = Vec::new();
    let mut removed = 0usize;
    for line in raw.lines() {
        if is_build_progress_noise_line(line) {
            removed += 1;
        } else {
            kept.push(line);
        }
    }
    if removed == 0 {
        return (raw.to_string(), 0);
    }
    let mut out = String::with_capacity(raw.len().min(kept.iter().map(|l| l.len() + 1).sum::<usize>() + 64));
    out.push_str(&format!("[stripped {removed} build/progress noise lines]"));
    for line in kept {
        out.push('\n');
        out.push_str(line);
    }
    (out, removed)
}

fn extract_canonical_diagnostics(raw: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for line in raw.lines() {
        if !(is_diagnostic_line(line, true) || line.contains("FAILED")) {
            continue;
        }
        let norm = line.trim().to_string();
        if !norm.is_empty() && seen.insert(norm.clone()) {
            out.push(norm);
        }
    }
    out
}

/// Emit a compact delta when retrying a failing build/test command with overlapping diagnostics.
/// Returns `None` if there is no overlap, the output is already short (`<= 300` bytes), or
/// either run had no recognizable diagnostic lines.
pub fn diff_diagnostic_retry(prev_raw: &str, curr_raw: &str) -> Option<String> {
    if curr_raw.len() <= 300 {
        return None;
    }
    let prev = extract_canonical_diagnostics(prev_raw);
    let curr = extract_canonical_diagnostics(curr_raw);
    if prev.is_empty() || curr.is_empty() {
        return None;
    }
    let prev_set: std::collections::HashSet<&str> = prev.iter().map(String::as_str).collect();
    let curr_set: std::collections::HashSet<&str> = curr.iter().map(String::as_str).collect();

    let resolved = prev.iter().filter(|d| !curr_set.contains(d.as_str())).count();
    let unchanged: Vec<&str> = curr
        .iter()
        .filter(|d| prev_set.contains(d.as_str()))
        .map(String::as_str)
        .collect();
    let new_diags: Vec<&str> = curr
        .iter()
        .filter(|d| !prev_set.contains(d.as_str()))
        .map(String::as_str)
        .collect();

    if resolved == 0 && unchanged.is_empty() {
        return None;
    }

    let mut out = format!(
        "[diagnostic_diff vs previous run: {resolved} resolved, {} unchanged, {} new]",
        unchanged.len(),
        new_diags.len()
    );
    for d in new_diags.iter().take(16) {
        out.push('\n');
        out.push_str(d);
    }
    for d in unchanged.iter().take(4) {
        out.push_str("\n[still] ");
        out.push_str(d);
    }
    if out.len() < curr_raw.len() {
        Some(out)
    } else {
        None
    }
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
    let raw_lines: Vec<&str> = raw.lines().collect();
    let original_lines = raw_lines.len();

    if cfg.off {
        let chars = raw.chars().count();
        if chars <= cfg.max_bytes {
            return ElidedOutput { content: raw.to_string(), was_elided: false, original_bytes, original_lines, omitted_lines: 0 };
        }
        let head: String = raw.chars().take(cfg.max_bytes).collect();
        return ElidedOutput {
            content: format!("{head}\n[output cut at {} characters; {} more omitted]", cfg.max_bytes, chars - cfg.max_bytes),
            was_elided: true,
            original_bytes,
            original_lines,
            omitted_lines: 0,
        };
    }

    let (stripped_owned, stripped_count) =
        if cfg.strip_build_noise && !looks_like_structured_or_hashline(raw, &raw_lines) {
            strip_build_progress_noise(raw)
        } else {
            (String::new(), 0)
        };
    let work_raw: &str = if stripped_count > 0 { &stripped_owned } else { raw };
    let lines: Vec<&str> = if stripped_count > 0 { work_raw.lines().collect() } else { raw_lines };
    let work_bytes = work_raw.len();
    let work_lines = lines.len();

    if cfg.full_bytes > 0 && work_bytes <= cfg.full_bytes {
        return ElidedOutput {
            content: work_raw.to_string(),
            was_elided: stripped_count > 0,
            original_bytes,
            original_lines,
            omitted_lines: stripped_count,
        };
    }

    // The exit-0 cap is 3/16 of the size cap (1536 of 8192), so it scales with `full_bytes`.
    let exit0_cap = if cfg.full_bytes > 0 { cfg.max_bytes * 3 / 16 } else { 1_536 };
    let is_plain_log = work_lines >= 20 && !looks_like_structured_or_hashline(work_raw, &lines);
    let effective_max_bytes = if exit_code == Some(0) && is_plain_log && cfg.max_bytes > exit0_cap {
        exit0_cap
    } else {
        cfg.max_bytes
    };

    if work_bytes <= effective_max_bytes {
        return ElidedOutput {
            content: work_raw.to_string(),
            was_elided: stripped_count > 0,
            original_bytes,
            original_lines,
            omitted_lines: stripped_count,
        };
    }

    let per_call = lines_per_call(if cfg.full_bytes > 0 { cfg.full_bytes } else { cfg.max_bytes }, work_bytes, work_lines);
    let nonzero_exit = matches!(exit_code, Some(code) if code != 0);
    let (eff_head, eff_tail) = if exit_code == Some(0) {
        let has_diag = lines.iter().any(|line| is_diagnostic_line(line, false));
        if has_diag {
            (cfg.head_lines, cfg.tail_lines)
        } else {
            // 3 + 5 lines at the 8 KiB cap; proportionally more as `full_bytes` grows.
            let scale = if cfg.full_bytes > 0 { (cfg.max_bytes / MIN_FULL_BYTES).max(1) } else { 1 };
            (cfg.head_lines.min(3 * scale), cfg.tail_lines.min(5 * scale))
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

    let head_end = eff_head.min(work_lines);
    let tail_start = work_lines.saturating_sub(eff_tail).max(head_end);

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

    let kept_lines = head_end + diag_indices.len() + (work_lines - tail_start);
    let mut omitted_lines = work_lines.saturating_sub(kept_lines) + stripped_count;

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
                out_parts.push(format_omission_marker(cursor, diag_idx, per_call));
            }
            out_parts.push(format!("[line {}] {}", diag_idx + 1, lines[diag_idx]));
            cursor = diag_idx + 1;
        }
        if tail_start > cursor {
            out_parts.push(format_omission_marker(cursor, tail_start, per_call));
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
            per_call,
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

/// Marker for the 0-based line indices `from..to`: says which lines are missing and how to get
/// them in one step (`per_call` is how many lines of this output fit in one result).
fn format_omission_marker(from: usize, to: usize, per_call: usize) -> String {
    format!(
        "... [omitted {} lines (lines {}-{}); read them with fs_read start_line/end_line or sed -n '{},{}p', at most ~{per_call} lines per call] ...",
        to - from,
        from + 1,
        to,
        from + 1,
        to
    )
}

/// How many lines of an output with this average line size fit in `limit_bytes`.
fn lines_per_call(limit_bytes: usize, total_bytes: usize, total_lines: usize) -> usize {
    let avg = (total_bytes / total_lines.max(1)).max(1);
    (limit_bytes / avg).max(1)
}

/// Pass `raw` whole when the model explicitly asked for it, up to `cap_bytes`. Longer output is
/// cut at a line boundary with a marker that says which lines were cut and how to read them.
pub fn pass_requested_output(raw: &str, cap_bytes: usize) -> ElidedOutput {
    let original_bytes = raw.len();
    let lines: Vec<&str> = raw.lines().collect();
    let original_lines = lines.len();
    if original_bytes <= cap_bytes {
        return ElidedOutput { content: raw.to_string(), was_elided: false, original_bytes, original_lines, omitted_lines: 0 };
    }
    let per_call = lines_per_call(cap_bytes, original_bytes, original_lines);
    let mut kept = 0usize;
    let mut used = 0usize;
    // Leave room for the marker.
    let budget = cap_bytes.saturating_sub(200);
    for line in &lines {
        if used + line.len() + 1 > budget {
            break;
        }
        used += line.len() + 1;
        kept += 1;
    }
    if kept == 0 {
        // A single huge line: cut it.
        let cut = floor_char_boundary(raw, budget);
        let content = format!(
            "{}\n... [cut at {cap_bytes} bytes of one long line; narrow the read: fs_read start_line/end_line or a command that prints less]",
            &raw[..cut]
        );
        return ElidedOutput { content, was_elided: true, original_bytes, original_lines, omitted_lines: original_lines };
    }
    let mut content = lines[..kept].join("\n");
    content.push('\n');
    content.push_str(&format_omission_marker(kept, original_lines, per_call));
    ElidedOutput { content, was_elided: true, original_bytes, original_lines, omitted_lines: original_lines - kept }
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
    per_call: usize,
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
            parts.push(format_omission_marker(cursor, idx, per_call));
        }
        parts.push(formatted);
        cursor = idx + 1;
        kept_diags += 1;
    }
    if effective_tail_start > cursor {
        parts.push(format_omission_marker(cursor, effective_tail_start, per_call));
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
    fn off_mode_passes_output_whole_and_cuts_only_at_the_cap() {
        let log: String = (1..=200).map(|i| format!("line {i:04} padding padding\n")).collect();
        let cfg = ElisionConfig::off(100_000);
        let out = elide_tool_output(&log, Some(0), &cfg);
        assert!(!out.was_elided && out.content == log);
        let out = elide_tool_output(&log, Some(1), &cfg);
        assert!(!out.was_elided && out.content == log);
        let cut = elide_tool_output(&log, Some(0), &ElisionConfig::off(1_000));
        assert!(cut.was_elided && cut.content.starts_with(&log[..1_000]));
        assert!(cut.content.contains("[output cut at 1000 characters;") && !cut.content.contains("omitted "));
        assert!(elide_tool_output(&log, Some(0), &ElisionConfig::default()).was_elided);
    }

    #[test]
    fn budget_full_bytes_follows_the_context_budget_between_8k_and_the_hard_cap() {
        assert_eq!(ElisionConfig::full_bytes_for_budget(524_288, 30_000), 30_000);
        assert_eq!(ElisionConfig::full_bytes_for_budget(32_000, 30_000), 8_192);
        assert_eq!(ElisionConfig::full_bytes_for_budget(131_072, 30_000), 15_728);
        let cfg = ElisionConfig::budget(131_072, 30_000);
        assert_eq!((cfg.max_bytes, cfg.full_bytes), (15_728, 15_728));
    }

    #[test]
    fn budget_mode_passes_everything_at_or_below_full_bytes_and_elides_above_with_the_marker() {
        let log: String = (1..=300).map(|i| format!("log line {i:04} with some padding text\n")).collect();
        assert!(log.len() > 8_192 && log.len() < 15_728);
        let cfg = ElisionConfig::budget(131_072, 30_000);
        for code in [Some(0), Some(1), None] {
            let out = elide_tool_output(&log, code, &cfg);
            assert!(!out.was_elided && out.content == log);
        }
        // Exactly at the threshold: whole.
        let at: String = "x".repeat(cfg.full_bytes);
        assert!(!elide_tool_output(&at, Some(0), &cfg).was_elided);
        // One byte above: elided, within the cap, with the omission marker.
        let big: String = (1..=600).map(|i| format!("log line {i:04} with some padding text\n")).collect();
        assert!(big.len() > cfg.full_bytes);
        let out = elide_tool_output(&big, Some(0), &cfg);
        assert!(out.was_elided && out.omitted_lines > 0);
        assert!(out.content.contains(" lines per call] ..."));
        assert!(out.content.len() <= cfg.max_bytes * 3 / 16);
        // The exit-0 rule keeps proportionally more lines than the legacy 3 + 5.
        let huge: String = (1..=1_000).map(|i| format!("log line {i:04} with some padding text\n")).collect();
        let wide = elide_tool_output(&huge, Some(0), &ElisionConfig::budget(524_288, 30_000));
        let legacy = elide_tool_output(&huge, Some(0), &ElisionConfig::default());
        assert!(wide.was_elided && wide.omitted_lines < legacy.omitted_lines);
        // A 32000-token window clamps to the legacy size.
        let small = ElisionConfig::budget(32_000, 30_000);
        assert!(!elide_tool_output(&log[..8_192], Some(0), &small).was_elided);
        assert!(elide_tool_output(&log, Some(0), &small).was_elided);
    }

    #[test]
    fn legacy_mode_is_the_default_config_and_cuts_a_200_line_exit_0_log() {
        let log: String = (1..=200).map(|i| format!("log line {i:04} with some padding text\n")).collect();
        assert_eq!(ElisionConfig::for_mode(ElisionMode::Legacy, 524_288, 30_000), ElisionConfig::default());
        let out = elide_tool_output(&log, Some(0), &ElisionConfig::for_mode(ElisionMode::Legacy, 524_288, 30_000));
        assert!(out.was_elided && out.content.len() <= 1_536);
        assert_eq!("budget".parse::<ElisionMode>().unwrap(), ElisionMode::default());
    }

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
            off: false,
            full_bytes: 0,
            strip_build_noise: false,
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
        assert!(out.content.contains("lines per call]"));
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
            off: false,
            full_bytes: 0,
            strip_build_noise: false,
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
            off: false,
            full_bytes: 0,
            strip_build_noise: false,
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
            off: false,
            full_bytes: 0,
            strip_build_noise: false,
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

    #[test]
    fn omission_markers_name_the_lines_and_how_to_read_them() {
        let log: String = (1..=300).map(|i| format!("line {i:04} padding padding padding\n")).collect();
        let out = elide_tool_output(&log, Some(0), &ElisionConfig::default());
        assert!(out.was_elided);
        // 8192 bytes at ~35 bytes per line.
        assert!(out.content.contains("(lines 4-295); read them with fs_read start_line/end_line or sed -n '4,295p', at most ~240 lines per call"), "{}", out.content);
        assert!(!out.content.contains("archived in History"));
    }

    #[test]
    fn requested_output_passes_whole_up_to_the_cap_and_is_cut_after() {
        let text: String = (1..=100).map(|i| format!("{i:03} {}\n", "z".repeat(94))).collect(); // 10 KB
        let whole = pass_requested_output(&text, EXPLICIT_REQUEST_CAP_BYTES);
        assert!(!whole.was_elided && whole.content == text);
        let cut = pass_requested_output(&text, 4_000);
        assert!(cut.was_elided && cut.content.len() <= 4_000 && cut.omitted_lines > 0);
        assert!(cut.content.contains("at most ~40 lines per call"), "{}", cut.content);
        let one_line = "q".repeat(5_000);
        let cut = pass_requested_output(&one_line, 1_000);
        assert!(cut.content.len() <= 1_100 && cut.content.contains("narrow the read"));
    }

    #[test]
    fn local_compact_strips_cargo_progress_noise_and_preserves_errors() {
        let mut lines = Vec::new();
        for i in 1..=140 {
            lines.push(format!("   Compiling dep_{i:03} v1.2.3 (/registry/src/dep_{i:03})"));
        }
        for i in 1..=30 {
            lines.push(format!("   Downloading crate_{i:02} v0.4.0"));
        }
        lines.push("test core::smoke_ok ... ok".to_string());
        lines.push("error[E0308]: mismatched types".to_string());
        lines.push(" --> src/lib.rs:42:5".to_string());
        lines.push("test core::failing_case ... FAILED".to_string());
        lines.push("test result: FAILED. 1 passed; 1 failed".to_string());
        let raw = lines.join("\n");

        let cfg = ElisionConfig::local_compact();
        let out = elide_tool_output(&raw, Some(101), &cfg);
        assert!(out.was_elided);
        assert!(
            out.content.len() * 2 <= raw.len(),
            "expected >= 50% byte reduction, got {} vs {}",
            out.content.len(),
            raw.len()
        );
        assert!(out.omitted_lines >= 170);
        assert!(out.content.contains("[stripped "));
        assert!(out.content.contains("error[E0308]: mismatched types"));
        assert!(out.content.contains("--> src/lib.rs:42:5"));
        assert!(out.content.contains("FAILED"));
        assert!(out.content.contains("test result: FAILED"));
        assert!(!out.content.contains("Compiling dep_050"));
        assert!(!out.content.contains("Downloading crate_15"));
    }

    #[test]
    fn diff_diagnostic_retry_emits_compact_delta_on_repeated_errors() {
        let noise = "   Compiling crate_a v0.1.0\n   Compiling crate_b v0.1.0\n".repeat(12);
        let prev = format!(
            "{noise}error[E0308]: mismatched types\n --> src/lib.rs:10:5\nerror[E0425]: cannot find value `foo`\n --> src/lib.rs:20:5\n"
        );
        let curr = format!(
            "{noise}error[E0308]: mismatched types\n --> src/lib.rs:10:5\nerror[E0599]: no method `bar`\n --> src/lib.rs:30:5\n"
        );
        let delta = diff_diagnostic_retry(&prev, &curr).expect("should emit diff");
        assert!(delta.contains("2 resolved, 2 unchanged, 2 new"), "{delta}");
        assert!(delta.contains("error[E0599]"), "{delta}");
        assert!(delta.contains("[still] error[E0308]"), "{delta}");
        assert!(!delta.contains("Compiling crate_a"));
        assert!(delta.len() < curr.len());
    }
}
