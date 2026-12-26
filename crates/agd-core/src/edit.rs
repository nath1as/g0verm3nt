//! Hash-verified line editing (`hashline` / `apply_hashline_edits`) and
//! epoch-based external-drift tracking (`TurnDiffTracker`).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::schema::{CoreError, Result};

/// Compute a deterministic 4-hex-character BLAKE3 prefix for a single line.
pub fn line_hash(line: &str) -> String {
    let hex = blake3::hash(line.as_bytes()).to_hex();
    hex[..4].to_string()
}

/// Compute a compact 2-hex-character BLAKE3 prefix for local small-context models
/// (1-in-256 collision safety per line number with half the anchor token overhead).
pub fn line_hash_short(line: &str) -> String {
    let hex = blake3::hash(line.as_bytes()).to_hex();
    hex[..2].to_string()
}

/// Format `content` as `{line_no}:{hash} | {line}` lines starting at `start_line` (1-based).
pub fn format_hashlines(content: &str, start_line: usize) -> String {
    if content.is_empty() {
        return String::new();
    }
    let base = start_line.max(1);
    content
        .lines()
        .enumerate()
        .map(|(offset, line)| {
            let line_no = base + offset;
            let hash = line_hash(line);
            format!("{line_no}:{hash} | {line}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Atomic line-addressed patch operation verified by content hashes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HashlineEdit {
    ReplaceRange {
        start_line: usize,
        start_hash: String,
        end_line: usize,
        end_hash: String,
        replacement: Vec<String>,
    },
    InsertAfter {
        line: usize,
        hash: String,
        lines: Vec<String>,
    },
    DeleteRange {
        start_line: usize,
        start_hash: String,
        end_line: usize,
        end_hash: String,
    },
}

#[derive(Debug, Clone, Copy)]
struct ValidatedSpan {
    index: usize,
    start: usize,
    end: usize,
    is_insert: bool,
}

/// Validate all anchors and non-overlap constraints against `original` before applying
/// edits bottom-to-top. Returns `CoreError::PatchFailed` on any stale hash, out-of-bounds
/// line, or overlapping edit.
pub fn apply_hashline_edits(original: &str, edits: &[HashlineEdit]) -> Result<String> {
    if edits.is_empty() {
        return Ok(original.to_string());
    }

    let line_ending = if original.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let had_trailing_newline = original.ends_with('\n');
    let mut lines: Vec<String> = original.lines().map(str::to_string).collect();

    let mut spans = Vec::with_capacity(edits.len());
    for (idx, edit) in edits.iter().enumerate() {
        let span = validate_edit_anchor(&lines, idx, edit)?;
        spans.push(span);
    }

    // Sort ascending by `(start, end, is_insert)` to detect any overlap cleanly.
    spans.sort_by_key(|s| (s.start, s.end, s.is_insert));
    for pair in spans.windows(2) {
        let a = pair[0];
        let b = pair[1];
        if spans_overlap(a, b) {
            return Err(CoreError::PatchFailed(format!(
                "overlapping edits at lines {}-{} and {}-{}",
                a.start, a.end, b.start, b.end
            )));
        }
    }

    // Apply in strictly descending order so earlier line indices remain valid.
    for span in spans.into_iter().rev() {
        match &edits[span.index] {
            HashlineEdit::ReplaceRange {
                start_line,
                end_line,
                replacement,
                ..
            } => {
                lines.splice((start_line - 1)..*end_line, replacement.iter().cloned());
            }
            HashlineEdit::DeleteRange {
                start_line,
                end_line,
                ..
            } => {
                lines.drain((start_line - 1)..*end_line);
            }
            HashlineEdit::InsertAfter {
                line,
                lines: new_lines,
                ..
            } => {
                lines.splice(*line..*line, new_lines.iter().cloned());
            }
        }
    }

    if lines.is_empty() {
        return Ok(String::new());
    }

    let mut out = lines.join(line_ending);
    if had_trailing_newline {
        out.push_str(line_ending);
    }
    Ok(out)
}

fn validate_edit_anchor(
    lines: &[String],
    index: usize,
    edit: &HashlineEdit,
) -> Result<ValidatedSpan> {
    let total = lines.len();
    match edit {
        HashlineEdit::ReplaceRange {
            start_line,
            start_hash,
            end_line,
            end_hash,
            ..
        }
        | HashlineEdit::DeleteRange {
            start_line,
            start_hash,
            end_line,
            end_hash,
        } => {
            if *start_line == 0 || *end_line < *start_line || *end_line > total {
                return Err(CoreError::PatchFailed(format!(
                    "edit range {start_line}..={end_line} out of bounds (file has {total} lines)"
                )));
            }
            verify_line_hash(lines, *start_line, start_hash)?;
            verify_line_hash(lines, *end_line, end_hash)?;
            Ok(ValidatedSpan {
                index,
                start: *start_line,
                end: *end_line,
                is_insert: false,
            })
        }
        HashlineEdit::InsertAfter { line, hash, .. } => {
            if *line == 0 || *line > total {
                return Err(CoreError::PatchFailed(format!(
                    "insert_after line {line} out of bounds (file has {total} lines)"
                )));
            }
            verify_line_hash(lines, *line, hash)?;
            Ok(ValidatedSpan {
                index,
                start: *line,
                end: *line,
                is_insert: true,
            })
        }
    }
}

fn verify_line_hash(lines: &[String], line_no: usize, expected_hash: &str) -> Result<()> {
    let actual = line_hash(&lines[line_no - 1]);
    let matched = if expected_hash.len() == 2 {
        actual.starts_with(expected_hash)
    } else {
        actual == expected_hash
    };
    if !matched {
        return Err(CoreError::PatchFailed(format!(
            "stale hash at line {line_no}: expected {expected_hash}, found {actual}"
        )));
    }
    Ok(())
}

fn spans_overlap(a: ValidatedSpan, b: ValidatedSpan) -> bool {
    // `a` is sorted before `b` by `(start, end, is_insert)`.
    // Two spans conflict if their closed line intervals `[start, end]` intersect.
    // This rejects overlapping ranges, two InsertAfter edits at the same line, and an
    // InsertAfter targeting any line inside (or at the boundary of) a replaced/deleted range.
    a.start <= b.end && b.start <= a.end
}

/// Disk fingerprint used to detect external modifications between turns and tool calls.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileFingerprint {
    pub blake3_hex: String,
    pub mtime_ns: u64,
    pub size: u64,
}

impl FileFingerprint {
    /// Compute a fingerprint from raw file bytes and a nanosecond mtime.
    pub fn from_bytes(bytes: &[u8], mtime_ns: u64) -> Self {
        Self {
            blake3_hex: blake3::hash(bytes).to_hex().to_string(),
            mtime_ns,
            size: bytes.len() as u64,
        }
    }
}

/// Result of checking a tracked file's live disk fingerprint against the last observed state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DriftKind {
    Unchanged,
    ModifiedExternally { old_hash: String, new_hash: String },
    DeletedExternally,
    CreatedExternally,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrackedFile {
    baseline: Option<FileFingerprint>,
    baseline_content: Option<String>,
    edit_count: usize,
    last_observed: Option<FileFingerprint>,
}

/// Per-epoch file edit and external-drift tracker for `TurnDiff` notices and rebase triggers.
#[derive(Debug, Clone, Default)]
pub struct TurnDiffTracker {
    files: BTreeMap<String, TrackedFile>,
    /// Counts the points where earlier tool results may have left the model's context (a rebase,
    /// an overflow shrink, a host change). Shareable, so a tool suite can tell whether a result
    /// it produced earlier is still in context.
    epoch_signal: Arc<AtomicU64>,
}

impl TurnDiffTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the epoch baseline for `relpath` when first observed in the current epoch.
    pub fn record_baseline(
        &mut self,
        relpath: impl Into<String>,
        fp: FileFingerprint,
        content: Option<String>,
    ) {
        self.files.insert(
            relpath.into(),
            TrackedFile {
                baseline: Some(fp.clone()),
                baseline_content: content,
                edit_count: 0,
                last_observed: Some(fp),
            },
        );
    }

    /// Record a tool-driven edit to `relpath`, incrementing its sequential edit counter.
    pub fn record_tool_edit(
        &mut self,
        relpath: impl Into<String>,
        new_fp: FileFingerprint,
        new_content: Option<String>,
    ) {
        let key = relpath.into();
        match self.files.get_mut(&key) {
            Some(entry) => {
                entry.edit_count += 1;
                entry.last_observed = Some(new_fp);
                if entry.baseline_content.is_none() {
                    entry.baseline_content = new_content;
                }
            }
            None => {
                self.files.insert(
                    key,
                    TrackedFile {
                        baseline: Some(new_fp.clone()),
                        baseline_content: new_content.or_else(|| Some(String::new())),
                        edit_count: 1,
                        last_observed: Some(new_fp),
                    },
                );
            }
        }
    }

    /// Compare live disk `(mtime_ns, size, blake3_hex)` against `last_observed`, updating
    /// `last_observed` and incrementing `edit_count` when external drift occurred.
    pub fn check_external_drift(
        &mut self,
        relpath: &str,
        live_fp: Option<FileFingerprint>,
    ) -> DriftKind {
        match (self.files.get_mut(relpath), live_fp) {
            (Some(entry), Some(live)) => match &entry.last_observed {
                Some(prev) => {
                    if live.mtime_ns == prev.mtime_ns
                        && live.size == prev.size
                        && live.blake3_hex == prev.blake3_hex
                    {
                        DriftKind::Unchanged
                    } else if live.blake3_hex != prev.blake3_hex {
                        let old_hash = prev.blake3_hex.clone();
                        let new_hash = live.blake3_hex.clone();
                        entry.last_observed = Some(live);
                        entry.edit_count += 1;
                        DriftKind::ModifiedExternally { old_hash, new_hash }
                    } else {
                        // Metadata (e.g. mtime) changed with identical BLAKE3 digest.
                        entry.last_observed = Some(live);
                        DriftKind::Unchanged
                    }
                }
                None => {
                    entry.last_observed = Some(live);
                    entry.edit_count += 1;
                    DriftKind::CreatedExternally
                }
            },
            (Some(entry), None) => {
                if entry.last_observed.is_some() {
                    entry.last_observed = None;
                    entry.edit_count += 1;
                    DriftKind::DeletedExternally
                } else {
                    DriftKind::Unchanged
                }
            }
            (None, Some(live)) => {
                self.files.insert(
                    relpath.to_string(),
                    TrackedFile {
                        baseline: None,
                        baseline_content: Some(String::new()),
                        edit_count: 1,
                        last_observed: Some(live),
                    },
                );
                DriftKind::CreatedExternally
            }
            (None, None) => DriftKind::Unchanged,
        }
    }

    /// Return the tracked file with the largest sequential `edit_count` in this epoch.
    pub fn max_edit_count(&self) -> Option<(String, usize)> {
        let mut best: Option<(&str, usize)> = None;
        for (path, entry) in &self.files {
            match best {
                None => best = Some((path.as_str(), entry.edit_count)),
                Some((_, best_count)) if entry.edit_count > best_count => {
                    best = Some((path.as_str(), entry.edit_count));
                }
                _ => {}
            }
        }
        best.map(|(p, c)| (p.to_string(), c))
    }

    /// Return all relative paths currently tracked in this epoch.
    pub fn tracked_paths(&self) -> Vec<String> {
        self.files.keys().cloned().collect()
    }

    /// Return the baseline fingerprint for `relpath`, if recorded.
    pub fn baseline_fingerprint(&self, relpath: &str) -> Option<&FileFingerprint> {
        self.files.get(relpath).and_then(|e| e.baseline.as_ref())
    }

    /// Compute a compact net unified line diff from `baseline_content` to `live_content`.
    /// Returns `None` if `relpath` has no recorded baseline content or is unchanged.
    pub fn unified_summary_diff(&self, relpath: &str, live_content: &str) -> Option<String> {
        let baseline = self.files.get(relpath)?.baseline_content.as_deref()?;
        if baseline == live_content {
            return None;
        }
        Some(render_unified_diff(relpath, baseline, live_content))
    }

    /// Clear all per-epoch state after a Materializer Rebase.
    pub fn reset_epoch(&mut self) {
        self.files.clear();
        self.bump_epoch();
    }

    /// Say that earlier tool results may no longer be in the model's context.
    pub fn bump_epoch(&self) {
        self.epoch_signal.fetch_add(1, Ordering::AcqRel);
    }

    /// How many times [`Self::bump_epoch`] was called on this tracker or any sharing its signal.
    pub fn epoch(&self) -> u64 {
        self.epoch_signal.load(Ordering::Acquire)
    }

    /// Count epochs on the same signal as `other` from now on.
    pub fn share_epoch_signal_with(&mut self, other: &TurnDiffTracker) {
        self.epoch_signal = Arc::clone(&other.epoch_signal);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffOp<'a> {
    Equal(&'a str),
    Delete(&'a str),
    Insert(&'a str),
}

fn render_unified_diff(relpath: &str, old: &str, new: &str) -> String {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();

    // Trim shared prefix and suffix to keep the DP table small.
    let mut prefix = 0usize;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix < (old_lines.len() - prefix)
        && suffix < (new_lines.len() - prefix)
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid = &old_lines[prefix..old_lines.len() - suffix];
    let new_mid = &new_lines[prefix..new_lines.len() - suffix];

    let mut ops = Vec::with_capacity(old_lines.len() + new_lines.len());
    for line in &old_lines[..prefix] {
        ops.push(DiffOp::Equal(line));
    }

    if old_mid.len().saturating_mul(new_mid.len()) <= 250_000 {
        compute_lcs_ops(old_mid, new_mid, &mut ops);
    } else {
        for line in old_mid {
            ops.push(DiffOp::Delete(line));
        }
        for line in new_mid {
            ops.push(DiffOp::Insert(line));
        }
    }

    for line in &old_lines[old_lines.len() - suffix..] {
        ops.push(DiffOp::Equal(line));
    }

    format_hunks(relpath, &ops, 2)
}

fn compute_lcs_ops<'a>(old: &[&'a str], new: &[&'a str], out: &mut Vec<DiffOp<'a>>) {
    let n = old.len();
    let m = new.len();
    let cols = m + 1;
    let mut dp = vec![0usize; (n + 1) * cols];

    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i * cols + j] = if old[i] == new[j] {
                dp[(i + 1) * cols + (j + 1)] + 1
            } else {
                dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
            };
        }
    }

    let mut i = 0usize;
    let mut j = 0usize;
    while i < n && j < m {
        if old[i] == new[j] {
            out.push(DiffOp::Equal(old[i]));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
            out.push(DiffOp::Delete(old[i]));
            i += 1;
        } else {
            out.push(DiffOp::Insert(new[j]));
            j += 1;
        }
    }
    while i < n {
        out.push(DiffOp::Delete(old[i]));
        i += 1;
    }
    while j < m {
        out.push(DiffOp::Insert(new[j]));
        j += 1;
    }
}

fn format_hunks(relpath: &str, ops: &[DiffOp<'_>], context: usize) -> String {
    let mut out = vec![format!("--- a/{relpath}"), format!("+++ b/{relpath}")];

    // Identify ranges of `ops` around non-equal changes.
    let change_indices: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(idx, op)| (!matches!(op, DiffOp::Equal(_))).then_some(idx))
        .collect();

    if change_indices.is_empty() {
        out.push("@@ -0,0 +0,0 @@ (whitespace/newline change)".to_string());
        return out.join("\n");
    }

    let mut hunks: Vec<(usize, usize)> = Vec::new();
    for idx in change_indices {
        let start = idx.saturating_sub(context);
        let end = (idx + context + 1).min(ops.len());
        match hunks.last_mut() {
            Some((_, prev_end)) if start <= *prev_end => {
                *prev_end = (*prev_end).max(end);
            }
            _ => hunks.push((start, end)),
        }
    }

    for (h_start, h_end) in hunks {
        let mut old_line = 1usize;
        let mut new_line = 1usize;
        for op in &ops[..h_start] {
            match op {
                DiffOp::Equal(_) => {
                    old_line += 1;
                    new_line += 1;
                }
                DiffOp::Delete(_) => old_line += 1,
                DiffOp::Insert(_) => new_line += 1,
            }
        }

        let mut old_count = 0usize;
        let mut new_count = 0usize;
        let mut body = Vec::with_capacity(h_end - h_start);
        for op in &ops[h_start..h_end] {
            match op {
                DiffOp::Equal(line) => {
                    old_count += 1;
                    new_count += 1;
                    body.push(format!(" {line}"));
                }
                DiffOp::Delete(line) => {
                    old_count += 1;
                    body.push(format!("-{line}"));
                }
                DiffOp::Insert(line) => {
                    new_count += 1;
                    body.push(format!("+{line}"));
                }
            }
        }

        let hdr_old = if old_count == 0 {
            old_line.saturating_sub(1)
        } else {
            old_line
        };
        let hdr_new = if new_count == 0 {
            new_line.saturating_sub(1)
        } else {
            new_line
        };
        out.push(format!("@@ -{hdr_old},{old_count} +{hdr_new},{new_count} @@"));
        out.extend(body);
    }

    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_hashlines_produces_deterministic_hashes() {
        let src = "fn main() {\n    println!(\"hi\");\n}\n";
        let formatted = format_hashlines(src, 1);
        let h1 = line_hash("fn main() {");
        let h2 = line_hash("    println!(\"hi\");");
        let h3 = line_hash("}");
        assert_eq!(h1.len(), 4);
        assert_eq!(
            formatted,
            format!("1:{h1} | fn main() {{\n2:{h2} |     println!(\"hi\");\n3:{h3} | }}")
        );

        let offset = format_hashlines("alpha\nbeta", 40);
        assert!(offset.starts_with("40:"));
        assert!(offset.contains("\n41:"));
    }

    #[test]
    fn apply_hashline_edits_multi_hunk_preserves_trailing_newline() {
        let original = "line1\nline2\nline3\nline4\nline5\n";
        let edits = vec![
            HashlineEdit::ReplaceRange {
                start_line: 2,
                start_hash: line_hash("line2"),
                end_line: 2,
                end_hash: line_hash("line2"),
                replacement: vec!["line2_mod_a".into(), "line2_mod_b".into()],
            },
            HashlineEdit::InsertAfter {
                line: 3,
                hash: line_hash("line3"),
                lines: vec!["inserted_after_3".into()],
            },
            HashlineEdit::DeleteRange {
                start_line: 4,
                start_hash: line_hash("line4"),
                end_line: 5,
                end_hash: line_hash("line5"),
            },
        ];

        let updated = apply_hashline_edits(original, &edits).expect("valid multi-hunk patch");
        assert_eq!(
            updated,
            "line1\nline2_mod_a\nline2_mod_b\nline3\ninserted_after_3\n"
        );

        let no_trailing = "alpha\nbeta";
        let updated_no_nl = apply_hashline_edits(
            no_trailing,
            &[HashlineEdit::ReplaceRange {
                start_line: 2,
                start_hash: line_hash("beta"),
                end_line: 2,
                end_hash: line_hash("beta"),
                replacement: vec!["gamma".into()],
            }],
        )
        .expect("no-trailing-newline patch");
        assert_eq!(updated_no_nl, "alpha\ngamma");
    }

    #[test]
    fn apply_hashline_edits_rejects_stale_hash_and_out_of_bounds() {
        let original = "alpha\nbeta\ngamma\n";
        let err = apply_hashline_edits(
            original,
            &[
                HashlineEdit::InsertAfter {
                    line: 1,
                    hash: line_hash("alpha"),
                    lines: vec!["ok".into()],
                },
                HashlineEdit::ReplaceRange {
                    start_line: 2,
                    start_hash: "0000".into(),
                    end_line: 2,
                    end_hash: line_hash("beta"),
                    replacement: vec!["nope".into()],
                },
            ],
        )
        .unwrap_err();
        assert!(matches!(err, CoreError::PatchFailed(_)));

        let oob = apply_hashline_edits(
            original,
            &[HashlineEdit::DeleteRange {
                start_line: 2,
                start_hash: line_hash("beta"),
                end_line: 10,
                end_hash: "0000".into(),
            }],
        )
        .unwrap_err();
        assert!(matches!(oob, CoreError::PatchFailed(_)));
    }

    #[test]
    fn apply_hashline_edits_rejects_overlapping_ranges() {
        let original = "a\nb\nc\nd\n";
        let overlap_ranges = apply_hashline_edits(
            original,
            &[
                HashlineEdit::ReplaceRange {
                    start_line: 1,
                    start_hash: line_hash("a"),
                    end_line: 3,
                    end_hash: line_hash("c"),
                    replacement: vec!["x".into()],
                },
                HashlineEdit::DeleteRange {
                    start_line: 3,
                    start_hash: line_hash("c"),
                    end_line: 4,
                    end_hash: line_hash("d"),
                },
            ],
        )
        .unwrap_err();
        assert!(matches!(overlap_ranges, CoreError::PatchFailed(_)));

        let overlap_insert = apply_hashline_edits(
            original,
            &[
                HashlineEdit::DeleteRange {
                    start_line: 2,
                    start_hash: line_hash("b"),
                    end_line: 3,
                    end_hash: line_hash("c"),
                },
                HashlineEdit::InsertAfter {
                    line: 2,
                    hash: line_hash("b"),
                    lines: vec!["y".into()],
                },
            ],
        )
        .unwrap_err();
        assert!(matches!(overlap_insert, CoreError::PatchFailed(_)));
    }

    #[test]
    fn turn_diff_tracker_counts_edits_detects_drift_and_resets() {
        let mut tracker = TurnDiffTracker::new();
        let base_text = "fn a() {}\nfn b() {}\n";
        let fp0 = FileFingerprint::from_bytes(base_text.as_bytes(), 100);
        tracker.record_baseline("src/lib.rs", fp0.clone(), Some(base_text.to_string()));
        assert_eq!(tracker.max_edit_count(), Some(("src/lib.rs".into(), 0)));
        assert_eq!(tracker.unified_summary_diff("src/lib.rs", base_text), None);

        let v1 = "fn a() { 1 }\nfn b() {}\n";
        let fp1 = FileFingerprint::from_bytes(v1.as_bytes(), 200);
        tracker.record_tool_edit("src/lib.rs", fp1.clone(), Some(v1.to_string()));
        assert_eq!(tracker.max_edit_count(), Some(("src/lib.rs".into(), 1)));

        // Same fingerprint -> unchanged.
        assert_eq!(
            tracker.check_external_drift("src/lib.rs", Some(fp1.clone())),
            DriftKind::Unchanged
        );

        // External edit (e.g., cargo fmt or IDE) -> ModifiedExternally + increments count.
        let v2 = "fn a() {\n    1\n}\nfn b() {}\n";
        let fp2 = FileFingerprint::from_bytes(v2.as_bytes(), 300);
        assert_eq!(
            tracker.check_external_drift("src/lib.rs", Some(fp2.clone())),
            DriftKind::ModifiedExternally {
                old_hash: fp1.blake3_hex.clone(),
                new_hash: fp2.blake3_hex.clone(),
            }
        );
        assert_eq!(tracker.max_edit_count(), Some(("src/lib.rs".into(), 2)));

        let diff = tracker
            .unified_summary_diff("src/lib.rs", v2)
            .expect("net diff from baseline");
        assert!(diff.contains("--- a/src/lib.rs"));
        assert!(diff.contains("+++ b/src/lib.rs"));
        assert!(diff.contains("-fn a() {}"));
        assert!(diff.contains("+fn a() {"));

        // External deletion and subsequent creation.
        assert_eq!(
            tracker.check_external_drift("src/lib.rs", None),
            DriftKind::DeletedExternally
        );
        assert_eq!(
            tracker.check_external_drift("src/lib.rs", Some(fp2)),
            DriftKind::CreatedExternally
        );
        assert_eq!(tracker.max_edit_count(), Some(("src/lib.rs".into(), 4)));

        tracker.reset_epoch();
        assert_eq!(tracker.max_edit_count(), None);
        assert_eq!(tracker.unified_summary_diff("src/lib.rs", v2), None);
    }

    #[test]
    fn the_epoch_counts_resets_and_can_be_shared() {
        let mut engine_side = TurnDiffTracker::new();
        let tool_side = TurnDiffTracker::new();
        assert_eq!(tool_side.epoch(), 0);
        engine_side.share_epoch_signal_with(&tool_side);
        engine_side.reset_epoch();
        engine_side.bump_epoch();
        assert_eq!(tool_side.epoch(), 2);
        assert_eq!(engine_side.epoch(), 2);
    }

    #[test]
    fn apply_hashline_edits_accepts_2hex_compact_anchors_and_rejects_mismatch() {
        let src = "fn a() {}\nfn b() {}\n";
        let h2 = line_hash_short("fn b() {}");
        assert_eq!(h2.len(), 2);
        let edit = HashlineEdit::ReplaceRange {
            start_line: 2,
            start_hash: h2,
            end_line: 2,
            end_hash: line_hash_short("fn b() {}"),
            replacement: vec!["fn b() { 1 }".into()],
        };
        let out = apply_hashline_edits(src, &[edit]).unwrap();
        assert_eq!(out, "fn a() {}\nfn b() { 1 }\n");

        let bad = HashlineEdit::ReplaceRange {
            start_line: 2,
            start_hash: if line_hash_short("fn b() {}") == "00" { "ff".into() } else { "00".into() },
            end_line: 2,
            end_hash: line_hash_short("fn b() {}"),
            replacement: vec!["nope".into()],
        };
        assert!(apply_hashline_edits(src, &[bad]).is_err());
    }
}
