//! Delta answers for repeated commands.
//!
//! A command that runs again (`cargo test`, `git status`, a build) is answered relative to its
//! previous run while that earlier answer is still in the model's context: "same output" or the
//! lines that changed. Deterministic and local: no model is involved.
//!
//! Everything here is a heuristic over text. The comparison masks volatile tokens (durations,
//! timestamps, hex addresses, pids, random temporary names, ANSI escapes, artifact hashes) so
//! that a run that differs only in them counts as the same; the lines shown to the model are
//! always the real ones.

use std::collections::VecDeque;

/// Output (stdout plus stderr) under this many bytes is always sent in full.
pub(crate) const MIN_OUTPUT_BYTES: usize = 1024;
/// A delta larger than this share (percent) of the full output is not worth it.
pub(crate) const MAX_DELTA_PERCENT: usize = 60;
/// Unchanged lines shown around each change.
const CONTEXT_LINES: usize = 2;
/// Commands remembered at once (oldest dropped first).
const MAX_ENTRIES: usize = 16;
/// Outputs larger than this are not remembered.
const MAX_STORED_BYTES: usize = 256 * 1024;
/// Largest table the line comparison fills; beyond it the output is sent in full.
const MAX_DIFF_CELLS: usize = 4_000_000;

/// The tail of every delta answer.
pub(crate) const FULL_HINT: &str = "(full output: run with \"full\": true)";

/// What makes two runs "the same command": the command text, where and with what it ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommandKey {
    /// `bash` or `verify_cmd`.
    pub tool: &'static str,
    pub command: String,
    pub cwd: String,
    pub needs: String,
    /// Sorted and deduplicated.
    pub secrets: Vec<String>,
    /// The sandbox profile the command really ran with.
    pub mode: String,
}

impl CommandKey {
    pub(crate) fn new(
        tool: &'static str,
        command: &str,
        cwd: &str,
        needs: Option<&str>,
        secrets: &[String],
        mode: &str,
    ) -> Self {
        let mut secrets = secrets.to_vec();
        secrets.sort();
        secrets.dedup();
        Self {
            tool,
            // Only the ends are normalised: whitespace inside a command can be significant.
            command: command.trim().replace("\r\n", "\n"),
            cwd: cwd.to_string(),
            needs: needs.map(str::trim).unwrap_or("").to_string(),
            secrets,
            mode: mode.to_string(),
        }
    }
}

/// One finished run, as far as the comparison needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Run {
    pub stdout: String,
    pub stderr: String,
    pub exit: Option<i32>,
}

impl Run {
    pub(crate) fn test_count_change(&self, next: &Self) -> Option<String> {
        let counts = |run: &Self| {
            let a = crate::operation_result::test_counts(&run.stdout);
            let b = crate::operation_result::test_counts(&run.stderr);
            match (a, b) {
                (Some((p, f)), Some((q, g))) => Some((p.saturating_add(q), f.saturating_add(g))),
                _ => a.or(b),
            }
        };
        let (old, new) = (counts(self)?, counts(next)?);
        (old != new).then(|| format!("Test counts · {} → {} passed, {} → {} failed", old.0, new.0, old.1, new.1))
    }

    fn bytes(&self) -> usize {
        self.stdout.len() + self.stderr.len()
    }

    fn lines(&self) -> usize {
        self.stdout.lines().count() + self.stderr.lines().count()
    }
}

/// The last run of each command whose answer is in the model's context. Cleared when the
/// context epoch changes.
#[derive(Debug, Default)]
pub(crate) struct CommandMemory {
    epoch: u64,
    entries: VecDeque<(CommandKey, Run)>,
}

impl CommandMemory {
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }

    /// Forget everything when the context epoch is not the one the entries were made in.
    pub(crate) fn sync_epoch(&mut self, epoch: u64) {
        if self.epoch != epoch {
            self.epoch = epoch;
            self.entries.clear();
        }
    }

    pub(crate) fn previous(&self, key: &CommandKey) -> Option<&Run> {
        self.entries.iter().find(|(k, _)| k == key).map(|(_, r)| r)
    }

    pub(crate) fn forget(&mut self, key: &CommandKey) {
        self.entries.retain(|(k, _)| k != key);
    }

    pub(crate) fn remember(&mut self, key: CommandKey, run: Run) {
        self.forget(&key);
        if run.bytes() > MAX_STORED_BYTES {
            return;
        }
        self.entries.push_back((key, run));
        while self.entries.len() > MAX_ENTRIES {
            self.entries.pop_front();
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// The answer relative to `prev`, or `None` when the output should be sent in full (small
/// output, a change too large to be worth it, an output too large to compare).
pub(crate) fn delta_answer(prev: &Run, new: &Run) -> Option<String> {
    let bytes = new.bytes();
    if bytes < MIN_OUTPUT_BYTES {
        return None;
    }
    let total = new.lines();
    let out = diff_stream(&prev.stdout, &new.stdout)?;
    let err = diff_stream(&prev.stderr, &new.stderr)?;
    let changed = out.changed + err.changed;
    let exit_changed = prev.exit != new.exit;
    if changed == 0 && !exit_changed {
        return Some(format!(
            "same output as the previous run of this command (exit {}, {total} lines)\n{FULL_HINT}",
            exit_text(new.exit)
        ));
    }
    let mut text = format!(
        "{changed} {} changed of {total} since the previous run",
        if changed == 1 { "line" } else { "lines" }
    );
    if exit_changed {
        text.push_str(&format!(
            "; exit code {} -> {}",
            exit_text(prev.exit),
            exit_text(new.exit)
        ));
    }
    for (label, d) in [("stdout", &out), ("stderr", &err)] {
        if d.changed > 0 {
            text.push_str(&format!("\n{label}:\n{}", d.rendered));
        }
    }
    text.push('\n');
    text.push_str(FULL_HINT);
    (text.len() * 100 <= bytes * MAX_DELTA_PERCENT).then_some(text)
}

fn exit_text(exit: Option<i32>) -> String {
    exit.map_or_else(|| "none".to_string(), |c| c.to_string())
}

struct StreamDiff {
    /// Removed plus added lines.
    changed: usize,
    /// Hunks in unified-diff style (empty when nothing changed).
    rendered: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Equal,
    Del,
    Ins,
}

fn diff_stream(old: &str, new: &str) -> Option<StreamDiff> {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let old_masked: Vec<String> = old_lines.iter().map(|l| mask_volatile(l)).collect();
    let new_masked: Vec<String> = new_lines.iter().map(|l| mask_volatile(l)).collect();

    let mut prefix = 0;
    while prefix < old_masked.len()
        && prefix < new_masked.len()
        && old_masked[prefix] == new_masked[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < old_masked.len() - prefix
        && suffix < new_masked.len() - prefix
        && old_masked[old_masked.len() - 1 - suffix] == new_masked[new_masked.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let om = &old_masked[prefix..old_masked.len() - suffix];
    let nm = &new_masked[prefix..new_masked.len() - suffix];
    if om.is_empty() && nm.is_empty() {
        return Some(StreamDiff { changed: 0, rendered: String::new() });
    }
    if (om.len() + 1).saturating_mul(nm.len() + 1) > MAX_DIFF_CELLS {
        return None;
    }

    // Longest common subsequence of the middle.
    let (n, m) = (om.len(), nm.len());
    let width = m + 1;
    let mut table = vec![0u32; (n + 1) * width];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[i * width + j] = if om[i] == nm[j] {
                table[(i + 1) * width + j + 1] + 1
            } else {
                table[(i + 1) * width + j].max(table[i * width + j + 1])
            };
        }
    }
    let mut ops: Vec<Op> = vec![Op::Equal; prefix];
    let (mut i, mut j) = (0, 0);
    while i < n || j < m {
        if i < n && j < m && om[i] == nm[j] {
            ops.push(Op::Equal);
            i += 1;
            j += 1;
        } else if i < n && (j == m || table[(i + 1) * width + j] >= table[i * width + j + 1]) {
            // Removed lines come before the lines that replace them.
            ops.push(Op::Del);
            i += 1;
        } else {
            ops.push(Op::Ins);
            j += 1;
        }
    }
    ops.extend(std::iter::repeat_n(Op::Equal, suffix));

    let changed = ops.iter().filter(|o| **o != Op::Equal).count();
    Some(StreamDiff {
        changed,
        rendered: render_hunks(&ops, &old_lines, &new_lines),
    })
}

fn render_hunks(ops: &[Op], old: &[&str], new: &[&str]) -> String {
    // Op index ranges to show: each change widened by the context, overlapping ranges merged.
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for (idx, op) in ops.iter().enumerate() {
        if *op == Op::Equal {
            continue;
        }
        let start = idx.saturating_sub(CONTEXT_LINES);
        let end = (idx + CONTEXT_LINES + 1).min(ops.len());
        match ranges.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => ranges.push((start, end)),
        }
    }
    // Line numbers (0-based) in both texts at the start of each op.
    let mut at: Vec<(usize, usize)> = Vec::with_capacity(ops.len() + 1);
    let (mut oi, mut ni) = (0, 0);
    for op in ops {
        at.push((oi, ni));
        match op {
            Op::Equal => {
                oi += 1;
                ni += 1;
            }
            Op::Del => oi += 1,
            Op::Ins => ni += 1,
        }
    }
    at.push((oi, ni));

    let mut out = Vec::new();
    for (start, end) in ranges {
        let (o0, n0) = at[start];
        let (o1, n1) = at[end];
        out.push(format!("@@ -{},{} +{},{} @@", o0 + 1, o1 - o0, n0 + 1, n1 - n0));
        for idx in start..end {
            let (oi, ni) = at[idx];
            match ops[idx] {
                Op::Equal => out.push(format!(" {}", new[ni])),
                Op::Del => out.push(format!("-{}", old[oi])),
                Op::Ins => out.push(format!("+{}", new[ni])),
            }
        }
    }
    out.join("\n")
}

// ---------------------------------------------------------------------------------------------
// Masking of volatile tokens (comparison only)
// ---------------------------------------------------------------------------------------------

/// `line` with its volatile tokens replaced by fixed placeholders, for comparison only:
/// ANSI escapes (removed), timestamps, hex addresses (`0x` and four or more digits), durations
/// (`0.42s`, `finished in 1.2 seconds`, `1m2.5s`), pids (`pid 123`), random temporary
/// directory names under `/tmp/`, and 16-digit artifact hashes (`name-0123456789abcdef`).
/// A heuristic: it can hide a real change that looks like one of these.
pub(crate) fn mask_volatile(line: &str) -> String {
    let s = strip_ansi(line);
    let s = replace_with(&s, timestamp_at);
    let s = replace_with(&s, hex_address_at);
    let s = replace_with(&s, duration_at);
    let s = replace_with(&s, pid_at);
    let s = replace_with(&s, tmp_dir_at);
    replace_with(&s, artifact_hash_at)
}

fn strip_ansi(s: &str) -> String {
    if !s.contains('\u{1b}') {
        return s.to_string();
    }
    let c: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < c.len() {
        if c[i] != '\u{1b}' {
            out.push(c[i]);
            i += 1;
            continue;
        }
        match c.get(i + 1) {
            // CSI: parameters, then a final byte in @..~
            Some('[') => {
                i += 2;
                while i < c.len() && !('\u{40}'..='\u{7e}').contains(&c[i]) {
                    i += 1;
                }
                i += 1;
            }
            // OSC: up to BEL or ESC \
            Some(']') => {
                i += 2;
                while i < c.len() && c[i] != '\u{7}' && c[i] != '\u{1b}' {
                    i += 1;
                }
                if i < c.len() && c[i] == '\u{1b}' {
                    i += 1;
                }
                i += 1;
            }
            _ => i += 2,
        }
    }
    out
}

type Matcher = fn(&[char], usize) -> Option<(usize, &'static str)>;

fn replace_with(s: &str, f: Matcher) -> String {
    let c: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < c.len() {
        match f(&c, i) {
            Some((len, rep)) if len > 0 => {
                out.push_str(rep);
                i += len;
            }
            _ => {
                out.push(c[i]);
                i += 1;
            }
        }
    }
    out
}

fn prev_is_word(c: &[char], i: usize) -> bool {
    i > 0 && (c[i - 1].is_alphanumeric() || c[i - 1] == '_')
}

fn digits_at(c: &[char], i: usize, n: usize) -> bool {
    (0..n).all(|k| c.get(i + k).is_some_and(char::is_ascii_digit))
}

fn count_digits(c: &[char], mut i: usize) -> usize {
    let start = i;
    while c.get(i).is_some_and(char::is_ascii_digit) {
        i += 1;
    }
    i - start
}

/// End of `hh:mm:ss[.fff][Z|+hh[:]mm]` starting at `i`.
fn time_end(c: &[char], i: usize) -> Option<usize> {
    if !(digits_at(c, i, 2)
        && c.get(i + 2) == Some(&':')
        && digits_at(c, i + 3, 2)
        && c.get(i + 5) == Some(&':')
        && digits_at(c, i + 6, 2))
    {
        return None;
    }
    let mut j = i + 8;
    if matches!(c.get(j), Some('.') | Some(',')) {
        let d = count_digits(c, j + 1);
        if d > 0 {
            j += 1 + d;
        }
    }
    match c.get(j) {
        Some('Z') => j += 1,
        Some('+') | Some('-') if digits_at(c, j + 1, 2) => {
            j += 3;
            if c.get(j) == Some(&':') && digits_at(c, j + 1, 2) {
                j += 3;
            } else if digits_at(c, j, 2) {
                j += 2;
            }
        }
        _ => {}
    }
    Some(j)
}

fn timestamp_at(c: &[char], i: usize) -> Option<(usize, &'static str)> {
    if !c[i].is_ascii_digit() || prev_is_word(c, i) {
        return None;
    }
    if digits_at(c, i, 4)
        && c.get(i + 4) == Some(&'-')
        && digits_at(c, i + 5, 2)
        && c.get(i + 7) == Some(&'-')
        && digits_at(c, i + 8, 2)
    {
        let mut j = i + 10;
        if matches!(c.get(j), Some('T') | Some(' '))
            && let Some(e) = time_end(c, j + 1)
        {
            j = e;
        }
        return Some((j - i, "<ts>"));
    }
    time_end(c, i).map(|e| (e - i, "<ts>"))
}

fn hex_address_at(c: &[char], i: usize) -> Option<(usize, &'static str)> {
    if c[i] != '0' || !matches!(c.get(i + 1), Some('x') | Some('X')) || prev_is_word(c, i) {
        return None;
    }
    let mut j = i + 2;
    while c.get(j).is_some_and(char::is_ascii_hexdigit) {
        j += 1;
    }
    (j - (i + 2) >= 4).then_some((j - i, "<hex>"))
}

const UNITS: [&str; 14] = [
    "seconds", "second", "minutes", "minute", "secs", "sec", "mins", "min", "ms", "ns", "us",
    "µs", "μs", "s",
];

fn starts_with_at(c: &[char], i: usize, word: &str) -> bool {
    word.chars().enumerate().all(|(k, w)| c.get(i + k) == Some(&w))
}

/// End of one `number unit` group starting at `i`, and whether a further group follows
/// directly (`1m2.5s`).
fn duration_group(c: &[char], i: usize) -> Option<(usize, bool)> {
    let int = count_digits(c, i);
    if int == 0 {
        return None;
    }
    let mut j = i + int;
    if c.get(j) == Some(&'.') {
        let frac = count_digits(c, j + 1);
        if frac > 0 {
            j += 1 + frac;
        }
    }
    // `m` and `h` count as units only when more digits follow at once (`0m0.123s`, `1h2m`).
    if matches!(c.get(j), Some('m') | Some('h')) && digits_at(c, j + 1, 1) {
        return Some((j + 1, true));
    }
    // A bare `s` takes no space ("3 s" is rarely a duration); longer units may.
    let mut candidates = vec![j];
    if c.get(j) == Some(&' ') {
        candidates.push(j + 1);
    }
    for (n, at) in candidates.into_iter().enumerate() {
        for unit in UNITS {
            if n == 1 && unit.chars().count() < 2 {
                continue;
            }
            if starts_with_at(c, at, unit) {
                let end = at + unit.chars().count();
                if c.get(end).is_none_or(|ch| !(ch.is_alphanumeric() || *ch == '_')) {
                    return Some((end, false));
                }
            }
        }
    }
    None
}

fn duration_at(c: &[char], i: usize) -> Option<(usize, &'static str)> {
    if !c[i].is_ascii_digit() || prev_is_word(c, i) || (i > 0 && c[i - 1] == '.') {
        return None;
    }
    let mut j = i;
    loop {
        let (end, more) = duration_group(c, j)?;
        j = end;
        if !more {
            return Some((j - i, "<dur>"));
        }
    }
}

fn pid_at(c: &[char], i: usize) -> Option<(usize, &'static str)> {
    if prev_is_word(c, i) {
        return None;
    }
    let is_pid = (0..3).all(|k| {
        c.get(i + k)
            .is_some_and(|ch| ch.eq_ignore_ascii_case(&['p', 'i', 'd'][k]))
    });
    if !is_pid {
        return None;
    }
    let mut j = i + 3;
    while matches!(c.get(j), Some(' ') | Some('=') | Some(':') | Some('#')) {
        j += 1;
    }
    let d = count_digits(c, j);
    (d > 0).then_some((j + d - i, "pid <pid>"))
}

fn tmp_dir_at(c: &[char], i: usize) -> Option<(usize, &'static str)> {
    if !starts_with_at(c, i, "/tmp/") {
        return None;
    }
    let start = i + 5;
    let mut j = start;
    while c
        .get(j)
        .is_some_and(|ch| !ch.is_whitespace() && !matches!(ch, '/' | '\'' | '"' | ')' | ':' | ',' | ';'))
    {
        j += 1;
    }
    let seg: String = c[start..j].iter().collect();
    looks_random(&seg).then_some((j - i, "/tmp/<tmp>"))
}

/// `.tmpAbC123`, `tmp.x8Zq2P`, `build-9fK2xQ7a`: a temporary name with a random suffix.
fn looks_random(seg: &str) -> bool {
    if seg.len() >= 7 && (seg.starts_with(".tmp") || seg.starts_with("tmp")) {
        return true;
    }
    let suffix = seg.rsplit(['-', '_', '.']).next().unwrap_or("");
    suffix.len() >= 6
        && suffix.len() < seg.len()
        && suffix.chars().all(|ch| ch.is_ascii_alphanumeric())
        && suffix.chars().any(|ch| ch.is_ascii_digit())
        && suffix.chars().any(|ch| ch.is_ascii_alphabetic())
}

fn artifact_hash_at(c: &[char], i: usize) -> Option<(usize, &'static str)> {
    if c[i] != '-' || !prev_is_word(c, i) {
        return None;
    }
    let hex = |ch: &char| matches!(ch, '0'..='9' | 'a'..='f');
    let run = c[i + 1..].iter().take_while(|ch| hex(ch)).count();
    let after = c.get(i + 1 + run);
    (run == 16 && after.is_none_or(|ch| !ch.is_alphanumeric())).then_some((17, "-<hash>"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(stdout: &str, exit: i32) -> Run {
        Run { stdout: stdout.into(), stderr: String::new(), exit: Some(exit) }
    }

    fn test_log(n: usize) -> String {
        (1..=n)
            .map(|i| format!("test module::case_{i:03} ... ok\n"))
            .collect()
    }

    #[test]
    fn masking_covers_each_volatile_kind() {
        let m = mask_volatile;
        assert_eq!(m("\u{1b}[32mok\u{1b}[0m done"), "ok done");
        assert_eq!(m("finished in 1.2s"), "finished in <dur>");
        assert_eq!(m("finished in 0.42 seconds"), "finished in <dur>");
        assert_eq!(m("took 15ms and 3µs"), "took <dur> and <dur>");
        assert_eq!(m("real 0m0.123s"), "real <dur>");
        assert_eq!(m("elapsed 1h2m3s"), "elapsed <dur>");
        assert_eq!(m("2024-05-06T07:08:09.123Z start"), "<ts> start");
        assert_eq!(m("[2024-05-06 07:08:09] start"), "[<ts>] start");
        assert_eq!(m("at 07:08:09 now"), "at <ts> now");
        assert_eq!(m("ptr 0x7ffd1234abcd end"), "ptr <hex> end");
        assert_eq!(m("child pid 4242 exited"), "child pid <pid> exited");
        assert_eq!(m("PID=77 up"), "pid <pid> up");
        assert_eq!(m("dir /tmp/.tmpAb12Cd/x"), "dir /tmp/<tmp>/x");
        assert_eq!(m("Running deps/core-0123456789abcdef"), "Running deps/core-<hash>");
    }

    #[test]
    fn masking_leaves_ordinary_text_alone() {
        let m = mask_volatile;
        for s in [
            "test result: ok. 5 passed; 0 failed",
            "3 tests",
            "0x12 is short",
            "/tmp/notes.txt",
            "error[E0425]: cannot find value `x` in this scope",
            "version 1.2.3",
            "x86s",
        ] {
            assert_eq!(m(s), s, "{s}");
        }
        // A number that is not a duration stays visible, so a changed count is seen.
        assert_ne!(m("5 passed"), m("6 passed"));
    }

    #[test]
    fn identical_runs_are_the_same_even_with_volatile_differences() {
        let a = run(&format!("{}finished in 0.42s\n", test_log(60)), 0);
        let b = run(&format!("{}finished in 1.97s\n", test_log(60)), 0);
        let text = delta_answer(&a, &b).unwrap();
        assert!(text.starts_with("same output as the previous run of this command (exit 0, 61 lines)"), "{text}");
        assert!(text.ends_with(FULL_HINT));
    }

    #[test]
    fn a_small_change_shows_only_the_changed_lines_with_context() {
        let old = test_log(80);
        let new = old.replace("case_040 ... ok", "case_040 ... FAILED");
        let text = delta_answer(&run(&old, 0), &run(&new, 1)).unwrap();
        assert_eq!(
            text,
            "2 lines changed of 80 since the previous run; exit code 0 -> 1\n\
             stdout:\n\
             @@ -38,5 +38,5 @@\n \
             test module::case_038 ... ok\n \
             test module::case_039 ... ok\n\
             -test module::case_040 ... ok\n\
             +test module::case_040 ... FAILED\n \
             test module::case_041 ... ok\n \
             test module::case_042 ... ok\n\
             (full output: run with \"full\": true)"
        );
    }

    #[test]
    fn only_the_exit_code_changing_is_a_delta() {
        let o = test_log(60);
        let text = delta_answer(&run(&o, 0), &run(&o, 2)).unwrap();
        assert!(text.starts_with("0 lines changed of 60 since the previous run; exit code 0 -> 2"), "{text}");
    }

    #[test]
    fn stderr_is_compared_separately() {
        let out = test_log(60);
        let a = Run { stdout: out.clone(), stderr: "warning: a\n".repeat(30), exit: Some(0) };
        let b = Run { stdout: out, stderr: format!("{}warning: new\n", "warning: a\n".repeat(30)), exit: Some(0) };
        let text = delta_answer(&a, &b).unwrap();
        assert!(text.contains("stderr:\n@@"), "{text}");
        assert!(!text.contains("stdout:"), "{text}");
        assert!(text.contains("+warning: new"), "{text}");
    }

    #[test]
    fn small_outputs_and_large_deltas_are_sent_in_full() {
        let small = run("a\nb\nc\n", 0);
        assert!(delta_answer(&small, &small).is_none());
        let a = run(&test_log(60), 0);
        let b = run(&test_log(60).replace("... ok", "... FAILED"), 1);
        assert!(delta_answer(&a, &b).is_none());
    }

    #[test]
    fn inserted_and_removed_blocks_are_found() {
        let old = test_log(70);
        let mut lines: Vec<&str> = old.lines().collect();
        lines.insert(30, "note: inserted line");
        lines.remove(55);
        let new = format!("{}\n", lines.join("\n"));
        let text = delta_answer(&run(&old, 0), &run(&new, 0)).unwrap();
        assert!(text.starts_with("2 lines changed of 70"), "{text}");
        assert!(text.contains("+note: inserted line"));
        assert!(text.contains("-test module::case_055 ... ok"));
    }

    #[test]
    fn memory_is_keyed_bounded_and_cleared_by_epoch() {
        let key = |c: &str| CommandKey::new("bash", c, "/ws", None, &[], "ReadOnly");
        let mut mem = CommandMemory::default();
        mem.sync_epoch(0);
        mem.remember(key("a"), run("x", 0));
        assert!(mem.previous(&key("a")).is_some());
        assert!(mem.previous(&key("a ")).is_some(), "ends are trimmed");
        assert!(mem.previous(&key("b")).is_none());
        let other = CommandKey::new("bash", "a", "/ws", Some("network"), &[], "ReadOnly");
        assert!(mem.previous(&other).is_none());
        let sec_a = CommandKey::new("bash", "a", "/ws", None, &["B".into(), "A".into()], "ReadOnly");
        let sec_b = CommandKey::new("bash", "a", "/ws", None, &["A".into(), "B".into(), "A".into()], "ReadOnly");
        assert_eq!(sec_a, sec_b);
        for i in 0..40 {
            mem.remember(key(&format!("c{i}")), run("x", 0));
        }
        assert_eq!(mem.len(), MAX_ENTRIES);
        mem.sync_epoch(1);
        assert_eq!(mem.len(), 0);
    }
}
