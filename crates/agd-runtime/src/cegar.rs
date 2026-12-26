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
    pub max_total_tokens: u64,
    pub max_wall_ms: u64,
    pub max_output_tokens_cap: u32,
    pub max_truncation_escalations: usize,
}

impl Default for CegarConfig {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            branch_on_repeat_error: true,
            initial_temp: 0.2,
            branch_temp: 0.6,
            max_diag_bytes: 2_048,
            max_total_tokens: 32_000,
            max_wall_ms: 180_000,
            max_output_tokens_cap: 4_096,
            max_truncation_escalations: 2,
        }
    }
}

/// Compute the next `max_output_tokens` ceiling after a `StopReason::MaxTokens` truncation.
/// Doubles the current limit (minimum step base 512) up to `cap`; returns `None` if already at cap.
pub fn next_max_output_tokens_on_truncation(current: u32, cap: u32) -> Option<u32> {
    if current >= cap || cap == 0 {
        return None;
    }
    Some(current.max(512).saturating_mul(2).min(cap))
}

/// Check per-job CEGAR cost and wall-clock circuit-breakers before launching another retry.
pub fn check_cegar_budget(cfg: &CegarConfig, total_tokens: u64, elapsed_ms: u64) -> Option<String> {
    if cfg.max_total_tokens > 0 && total_tokens >= cfg.max_total_tokens {
        return Some("max_total_tokens_exceeded".to_string());
    }
    if cfg.max_wall_ms > 0 && elapsed_ms >= cfg.max_wall_ms {
        return Some("max_wall_ms_exceeded".to_string());
    }
    None
}

/// Build a clean retry prompt after a `StopReason::MaxTokens` truncation.
/// Never asks for `FIND/REPL` patches against a syntactically incomplete truncated draft.
pub fn build_cegar_truncation_retry_prompt(
    original_task: &str,
    attempt: usize,
    prev_limit: u32,
    new_limit: u32,
) -> String {
    format!(
        "CEGAR attempt {attempt}. Your previous response was truncated at {prev_limit} output tokens \
         before finishing. Output limit has been raised to {new_limit} tokens. Provide the complete, \
         concise solution from start to finish without filler or repeating partial drafts.\n\n\
         Original task:\n{original_task}"
    )
}

/// Deterministic, BLAKE3-hashed audit receipt emitted for every oracle-gated CEGAR run.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CegarReceipt {
    pub worker_id: String,
    pub verify_cmd: String,
    pub passed: bool,
    pub attempts: usize,
    pub zero_token_rescued: bool,
    pub truncation_escalations: usize,
    pub total_tokens: u64,
    pub wall_ms: u64,
    pub budget_exhausted_reason: Option<String>,
    pub last_error_fingerprint: Option<String>,
    pub receipt_hash: String,
}

impl CegarReceipt {
    /// Finalize a receipt by computing the canonical BLAKE3 digest over all fields.
    #[allow(clippy::too_many_arguments)]
    pub fn finalize(
        worker_id: impl Into<String>,
        verify_cmd: impl Into<String>,
        passed: bool,
        attempts: usize,
        zero_token_rescued: bool,
        truncation_escalations: usize,
        total_tokens: u64,
        wall_ms: u64,
        budget_exhausted_reason: Option<String>,
        last_error_fingerprint: Option<String>,
    ) -> Self {
        let mut receipt = Self {
            worker_id: worker_id.into(),
            verify_cmd: verify_cmd.into(),
            passed,
            attempts,
            zero_token_rescued,
            truncation_escalations,
            total_tokens,
            wall_ms,
            budget_exhausted_reason,
            last_error_fingerprint,
            receipt_hash: String::new(),
        };
        receipt.receipt_hash = receipt.compute_hash();
        receipt
    }

    /// Recompute the canonical BLAKE3 hash over every receipt field except `receipt_hash`.
    pub fn compute_hash(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        let mut feed_str = |tag: &str, val: &str| {
            hasher.update(tag.as_bytes());
            hasher.update(b":");
            hasher.update(&(val.len() as u64).to_le_bytes());
            hasher.update(val.as_bytes());
            hasher.update(b"\n");
        };
        feed_str("worker_id", &self.worker_id);
        feed_str("verify_cmd", &self.verify_cmd);
        feed_str("passed", if self.passed { "1" } else { "0" });
        feed_str("attempts", &self.attempts.to_string());
        feed_str(
            "zero_token_rescued",
            if self.zero_token_rescued { "1" } else { "0" },
        );
        feed_str(
            "truncation_escalations",
            &self.truncation_escalations.to_string(),
        );
        feed_str("total_tokens", &self.total_tokens.to_string());
        feed_str("wall_ms", &self.wall_ms.to_string());
        feed_str(
            "budget_exhausted_reason",
            self.budget_exhausted_reason.as_deref().unwrap_or(""),
        );
        feed_str(
            "last_error_fingerprint",
            self.last_error_fingerprint.as_deref().unwrap_or(""),
        );
        hasher.finalize().to_hex().to_string()
    }

    /// Verify that `receipt_hash` matches the canonical field contents.
    pub fn verify_hash(&self) -> bool {
        !self.receipt_hash.is_empty() && self.receipt_hash == self.compute_hash()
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

/// Verification oracle language/tool family for diagnostic compaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OracleKind {
    Auto,
    Rust,
    TypeScript,
    Python,
}

/// Strip ANSI escape sequences (CSI, OSC, and 2-byte ESC sequences) from terminal output.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            if bytes[i] == b'[' {
                i += 1;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            } else if bytes[i] == b']' {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            } else {
                i += 1;
            }
        } else {
            let ch = s[i..].chars().next().unwrap_or('\0');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn normalize_temp_paths(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    let prefixes = ["/private/tmp/", "/var/tmp/", "/tmp/"];
    while i < s.len() {
        let rest = &s[i..];
        if let Some(prefix) = prefixes.iter().copied().find(|p| rest.starts_with(p)) {
            let after_prefix = &rest[prefix.len()..];
            // Handle pytest tempdir layout: /tmp/pytest-of-<user>/pytest-<num>/...
            if prefix == "/tmp/"
                && after_prefix.starts_with("pytest-of-")
                && let Some(slash1) = after_prefix.find('/')
            {
                let after_user = &after_prefix[slash1 + 1..];
                if let Some(after_pytest) = after_user.strip_prefix("pytest-") {
                    let digits_len = after_pytest
                        .bytes()
                        .take_while(|b| b.is_ascii_digit())
                        .count();
                    if digits_len > 0 {
                        let consumed =
                            prefix.len() + slash1 + 1 + "pytest-".len() + digits_len;
                        out.push_str("<tmp>");
                        i += consumed;
                        continue;
                    }
                }
            }
            let seg_len = after_prefix
                .bytes()
                .take_while(|b| {
                    !matches!(
                        b,
                        b'/' | b'\\' | b' ' | b'\t' | b'\r' | b'\n' | b':' | b'\'' | b'"' | b'(' | b')' | b'[' | b']'
                    )
                })
                .count();
            if seg_len > 0 {
                out.push_str("<tmp>");
                i += prefix.len() + seg_len;
                continue;
            }
        }
        let ch = rest.chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn normalize_timings(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let prev_is_ident = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if !prev_is_ident && bytes[i].is_ascii_digit() {
            let start = i;
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            let mut has_dot = false;
            if j + 1 < bytes.len() && bytes[j] == b'.' && bytes[j + 1].is_ascii_digit() {
                has_dot = true;
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
            }
            let mut k = j;
            while k < bytes.len() && bytes[k] == b' ' {
                k += 1;
            }
            let tail = &s[k..];
            let unit_len = if tail.starts_with("seconds") {
                Some("seconds".len())
            } else if tail.starts_with("second") {
                Some("second".len())
            } else if tail.starts_with("secs") {
                Some("secs".len())
            } else if tail.starts_with("sec") {
                Some("sec".len())
            } else if tail.starts_with("ms") {
                Some("ms".len())
            } else if tail.starts_with("us") {
                Some("us".len())
            } else if tail.starts_with("µs") {
                Some("µs".len())
            } else if tail.starts_with('s') {
                let prev_context = s[..start].to_ascii_lowercase();
                let timed_ctx = has_dot
                    || prev_context.ends_with("in ")
                    || prev_context.ends_with('(')
                    || prev_context.ends_with("time: ")
                    || prev_context.ends_with("duration ");
                if timed_ctx { Some(1) } else { None }
            } else {
                None
            };
            if let Some(ulen) = unit_len {
                let end = k + ulen;
                let next_ok = end == bytes.len()
                    || (!bytes[end].is_ascii_alphanumeric() && bytes[end] != b'_');
                if next_ok {
                    out.push_str("<time>");
                    i = end;
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn normalize_diag_line_for_fingerprint(line: &str) -> String {
    normalize_timings(&normalize_temp_paths(line)).to_ascii_lowercase()
}

fn contains_ts_error_code(line: &str) -> bool {
    let mut search = line;
    while let Some(pos) = search.find("error TS") {
        let after = &search[pos + "error TS".len()..];
        if after.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
            return true;
        }
        search = &search[pos + "error TS".len()..];
    }
    false
}

fn is_pytest_failed_line(line: &str) -> bool {
    line.starts_with("FAILED ") && line.contains("::")
}

fn is_rust_signal(t: &str) -> bool {
    t.starts_with("error")
        || t.starts_with("FAILED")
        || t.contains("panicked at")
        || t.contains("assertion")
        || t.contains("--> ")
        || (t.starts_with("test ") && t.ends_with("FAILED"))
        || t.starts_with("failures:")
        || t.starts_with("left:")
        || t.starts_with("right:")
}

fn is_ts_signal(t: &str) -> bool {
    contains_ts_error_code(t)
        || t.starts_with("FAIL ")
        || t.contains(" FAIL ")
        || t.starts_with("× ")
        || t.starts_with("✕ ")
        || t.contains("AssertionError")
        || t.contains("Expected:")
        || t.contains("Received:")
        || t.contains("ReferenceError")
        || t.contains("TypeError")
}

fn is_python_signal(t: &str) -> bool {
    is_pytest_failed_line(t)
        || t.starts_with("E  ")
        || t.contains("AssertionError")
        || t.contains("NameError")
        || t.contains("TypeError")
        || t.contains("IndexError")
        || t.contains("SyntaxError")
        || t.contains(": error:")
        || t.contains("F821")
        || t.contains("F401")
        || (t.contains("\"code\":") && t.contains("\"message\":"))
}

fn try_format_ruff_json(cleaned: &str) -> Option<Vec<String>> {
    let trimmed = cleaned.trim();
    if !trimmed.starts_with('[') {
        return None;
    }
    let items: Vec<serde_json::Value> = serde_json::from_str(trimmed).ok()?;
    let mut lines = Vec::new();
    for item in items {
        let filename = item
            .get("filename")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("<unknown>");
        let code = item
            .get("code")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let message = item
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if code.is_empty() && message.is_empty() {
            continue;
        }
        let row = item
            .get("location")
            .and_then(|l| l.get("row"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let col = item
            .get("location")
            .and_then(|l| l.get("column"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        lines.push(format!("{filename}:{row}:{col}: {code} {message}"));
    }
    if lines.is_empty() { None } else { Some(lines) }
}

fn detect_oracle_kind(cleaned: &str) -> Option<OracleKind> {
    if contains_ts_error_code(cleaned)
        || cleaned.contains("vitest")
        || cleaned.contains("jest")
        || cleaned.contains("× ")
        || cleaned.contains("✕ ")
        || (cleaned.contains("FAIL ")
            && (cleaned.contains(".ts")
                || cleaned.contains(".js")
                || cleaned.contains(".tsx")
                || cleaned.contains(".jsx")))
    {
        return Some(OracleKind::TypeScript);
    }
    if cleaned.lines().any(|l| is_pytest_failed_line(l.trim()))
        || cleaned.contains("pytest")
        || (cleaned.contains(": error:") && cleaned.contains(".py"))
        || cleaned.contains("NameError")
        || cleaned.contains("IndexError")
        || cleaned.contains("F821")
        || cleaned.contains("F401")
        || (cleaned.contains("\"filename\"") && cleaned.contains("\"code\""))
    {
        return Some(OracleKind::Python);
    }
    if cleaned.contains("error[E")
        || cleaned.contains("--> ")
        || cleaned.contains("panicked at")
        || cleaned
            .lines()
            .any(|l| l.trim().starts_with("test ") && l.trim().ends_with("FAILED"))
    {
        return Some(OracleKind::Rust);
    }
    None
}

/// Extract concise compiler/test error lines for Rust, TypeScript, or Python oracles and compute
/// a stable ANSI/temp-path/timing-normalized BLAKE3 fingerprint.
pub fn compact_polyglot_diagnostic(
    raw: &str,
    max_bytes: usize,
    kind: OracleKind,
) -> (String, String) {
    let cleaned = strip_ansi(raw);
    let effective_kind = match kind {
        OracleKind::Auto => detect_oracle_kind(&cleaned),
        other => Some(other),
    };

    let mut kept: Vec<String> = Vec::new();
    let mut norm_lines: Vec<String> = Vec::new();

    if matches!(effective_kind, Some(OracleKind::Python) | None)
        && let Some(ruff_lines) = try_format_ruff_json(&cleaned)
    {
        for l in ruff_lines {
            norm_lines.push(normalize_diag_line_for_fingerprint(&l));
            kept.push(l);
        }
    }

    if kept.is_empty() {
        for line in cleaned.lines() {
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            let is_signal = match effective_kind {
                Some(OracleKind::Rust) => is_rust_signal(t),
                Some(OracleKind::TypeScript) => is_ts_signal(t),
                Some(OracleKind::Python) => is_python_signal(t),
                Some(OracleKind::Auto) | None => {
                    is_rust_signal(t) || is_ts_signal(t) || is_python_signal(t)
                }
            };
            if is_signal {
                kept.push(t.to_string());
                norm_lines.push(normalize_diag_line_for_fingerprint(t));
            }
        }
    }

    let body = if kept.is_empty() {
        let tail: Vec<&str> = cleaned.lines().rev().take(20).collect();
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
        normalize_diag_line_for_fingerprint(&compact)
    } else {
        norm_lines.join("\n")
    };
    let fp = blake3::hash(fp_src.as_bytes()).to_hex().to_string();
    (compact, fp)
}

/// Extract concise compiler/test error lines and a stable BLAKE3 fingerprint.
pub fn compact_compiler_diagnostic(raw: &str, max_bytes: usize) -> (String, String) {
    compact_polyglot_diagnostic(raw, max_bytes, OracleKind::Auto)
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

/// Extract a compact `<aessence_fault_slice>` (<= 4 ranked sites) for a workspace directory
/// to guide clean-context CEGAR retry turns without shipping full source files.
pub fn build_cegar_fault_slice_for_workspace(
    workspace_root: &std::path::Path,
    diag: &str,
) -> Option<String> {
    let mut owned: Vec<(String, String)> = Vec::new();
    for entry in walkdir::WalkDir::new(workspace_root)
        .max_depth(4)
        .into_iter()
        .filter_entry(|e| {
            let n = e.file_name().to_string_lossy();
            !matches!(
                n.as_ref(),
                "target" | ".git" | "node_modules" | ".venv" | "__pycache__" | "dist" | "build"
            )
        })
        .flatten()
    {
        if owned.len() >= 32 {
            break;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if !matches!(
            path.extension().and_then(|s| s.to_str()),
            Some("rs" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "py")
        ) {
            continue;
        }
        if let Ok(src) = std::fs::read_to_string(path)
            && src.len() <= 65_536
        {
            let rel = path
                .strip_prefix(workspace_root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            owned.push((rel, src));
        }
    }
    if owned.is_empty() {
        return None;
    }
    let refs: Vec<(&str, &str)> = owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let model = aessence::code_scope_polyglot::extract_polyglot_model(&refs);
    let loc = aessence::code_scope::localize_fault(&model, &[], diag);
    if loc.ranked.is_empty() {
        return None;
    }
    Some(loc.format_compact_slice(4))
}

/// Build a surgical patch-diff CEGAR retry prompt injecting `<oracle_counterexample>` and
/// optional `<aessence_fault_slice>`, requesting minimal `FIND / REPL / END` hunks instead of
/// rewriting the entire file.
pub fn build_cegar_patch_retry_prompt(
    original_task: &str,
    attempt: usize,
    repeated_error: bool,
    prev_diag: Option<&str>,
    diag: &str,
    fault_slice: Option<&str>,
) -> String {
    let strategy = if repeated_error {
        "WARNING: Same error signature repeated (Discontinuity loop). Take a genuinely different fix."
    } else {
        "Fix ONLY the root cause shown below."
    };
    let rendered = match prev_diag {
        Some(prev) if !repeated_error => {
            agd_core::elision::diff_diagnostic_retry(prev, diag).unwrap_or_else(|| diag.to_string())
        }
        _ => diag.to_string(),
    };
    let slice_block = match fault_slice {
        Some(s) if !s.trim().is_empty() => format!("\n\n{s}"),
        _ => String::new(),
    };
    format!(
        "CEGAR patch retry {attempt}. {strategy}\n\
         Output ONLY minimal patch block(s) in this exact format (no prose, no fences):\n\
         FIND\n<exact unique snippet from previous draft>\nREPL\n<replacement snippet>\nEND\n\n\
         <oracle_counterexample>\n{rendered}\n</oracle_counterexample>{slice_block}\n\n\
         Task:\n{original_task}"
    )
}

/// Apply surgical `FIND / REPL / END` patch hunks to `source`. Every `FIND` hunk must match
/// uniquely (`matches.len() == 1`); returns `None` if zero hunks parse or any hunk is missing
/// or ambiguous so the caller can safely fall back to full-file replacement.
pub fn apply_find_repl_patches(source: &str, patch_text: &str) -> Option<String> {
    let mut t = patch_text.trim();
    if let Some(after) = t.strip_prefix("```").map(|s| {
        if let Some(nl) = s.find('\n') {
            &s[nl + 1..]
        } else {
            s
        }
    }) {
        t = after.trim_end_matches("```").trim();
    }
    let mut hunks: Vec<(String, String)> = Vec::new();
    let lines: Vec<&str> = t.lines().collect();
    let mut i = 0usize;
    while i < lines.len() {
        if lines[i].trim() == "FIND" {
            i += 1;
            let mut find_lines = Vec::new();
            while i < lines.len() && lines[i].trim() != "REPL" {
                find_lines.push(lines[i].trim_end_matches('\r'));
                i += 1;
            }
            if i >= lines.len() || lines[i].trim() != "REPL" {
                return None;
            }
            i += 1;
            let mut repl_lines = Vec::new();
            while i < lines.len() && lines[i].trim() != "END" {
                repl_lines.push(lines[i].trim_end_matches('\r'));
                i += 1;
            }
            if i >= lines.len() || lines[i].trim() != "END" {
                return None;
            }
            i += 1;
            let f = find_lines.join("\n");
            let r = repl_lines.join("\n");
            if f.is_empty() {
                return None;
            }
            hunks.push((f, r));
        } else {
            i += 1;
        }
    }
    if hunks.is_empty() {
        return None;
    }
    let mut cur = source.to_string();
    for (f, r) in hunks {
        let mut iter = cur.match_indices(&f);
        let Some((start, _)) = iter.next() else {
            return None;
        };
        if iter.next().is_some() {
            return None;
        }
        cur.replace_range(start..start + f.len(), &r);
    }
    Some(cur)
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

/// One compiler-diagnostic-derived single-span edit candidate for zero-token repair.
/// Single byte-span edit belonging to a [`CompileRepairCandidate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ByteSpanEdit {
    pub file: String,
    pub byte_start: usize,
    pub byte_end: usize,
    pub replacement: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompileRepairCandidate {
    pub file: String,
    pub byte_start: usize,
    pub byte_end: usize,
    pub replacement: String,
    pub code: String,
    pub strategy: &'static str,
    pub extra_edits: Vec<ByteSpanEdit>,
}

fn parse_expected_and_found_ty(msg: &str) -> Option<(&str, &str)> {
    let ei = msg.find("expected `")? + "expected `".len();
    let e_rest = &msg[ei..];
    let e_end = e_rest.find('`')?;
    let expected = &e_rest[..e_end];
    let after = &e_rest[e_end + 1..];
    let fi = after.find("found `")? + "found `".len();
    let f_rest = &after[fi..];
    let f_end = f_rest.find('`')?;
    let found = &f_rest[..f_end];
    Some((expected, found))
}

fn parse_expected_int_ty(msg: &str) -> Option<&'static str> {
    let idx = msg.find("expected `")?;
    let rest = &msg[idx + "expected `".len()..];
    let end = rest.find('`')?;
    match &rest[..end] {
        "usize" => Some("usize"),
        "isize" => Some("isize"),
        "i64" => Some("i64"),
        "u64" => Some("u64"),
        "i32" => Some("i32"),
        "u32" => Some("u32"),
        _ => None,
    }
}

/// Extract bounded symbolic repair candidates from `cargo check`/`rustc --error-format=json`
/// stdout/stderr lines (supports both `MachineApplicable` and `MaybeIncorrect` suggestions plus
/// targeted `E0308` cast, `E0382` clone, and `E0004` wildcard-arm synthesis).
pub fn extract_compiler_repair_candidates(
    workspace_root: &std::path::Path,
    json_lines: &str,
) -> Vec<CompileRepairCandidate> {
    let mut out: Vec<CompileRepairCandidate> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut push = |c: CompileRepairCandidate| {
        if out.len() >= 12 {
            return;
        }
        let key = (c.file.clone(), c.byte_start, c.byte_end, c.replacement.clone());
        if seen.insert(key) {
            out.push(c);
        }
    };

    let normalize_rel_file = |raw: &str| -> Option<String> {
        let rel = if raw.starts_with('/') {
            let p = std::path::Path::new(raw);
            let stripped = p.strip_prefix(workspace_root).ok()?;
            stripped.to_string_lossy().into_owned()
        } else {
            raw.to_string()
        };
        if rel.is_empty() || rel.starts_with('/') || rel.contains("..") {
            return None;
        }
        Some(rel)
    };

    for line in json_lines.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        // Support both cargo wrapper (`{"reason":"compiler-message","message":{...}}`) and raw rustc JSON.
        let msg = if v.get("reason").and_then(|r| r.as_str()) == Some("compiler-message") {
            let Some(m) = v.get("message") else { continue };
            m
        } else if v.get("level").and_then(|l| l.as_str()) == Some("error") {
            &v
        } else {
            continue;
        };
        let code = msg
            .pointer("/code/code")
            .and_then(|c| c.as_str())
            .unwrap_or("")
            .to_string();
        let msg_text = msg.get("message").and_then(|m| m.as_str()).unwrap_or("");

        // 1. Compiler children suggestions (`MachineApplicable` or `MaybeIncorrect`), atomic multi-span
        if let Some(children) = msg.get("children").and_then(|c| c.as_array()) {
            for ch in children {
                let Some(spans) = ch.get("spans").and_then(|s| s.as_array()) else {
                    continue;
                };
                let mut child_edits: Vec<(ByteSpanEdit, &'static str)> = Vec::new();
                for sp in spans {
                    let app = sp
                        .get("suggestion_applicability")
                        .and_then(|a| a.as_str())
                        .unwrap_or("");
                    if !matches!(app, "MachineApplicable" | "MaybeIncorrect") {
                        continue;
                    }
                    let Some(file_raw) = sp.get("file_name").and_then(|f| f.as_str()) else {
                        continue;
                    };
                    let Some(file) = normalize_rel_file(file_raw) else {
                        continue;
                    };
                    let Some(bs) = sp.get("byte_start").and_then(|x| x.as_u64()) else {
                        continue;
                    };
                    let Some(be) = sp.get("byte_end").and_then(|x| x.as_u64()) else {
                        continue;
                    };
                    let Some(rep) = sp.get("suggested_replacement").and_then(|r| r.as_str()) else {
                        continue;
                    };
                    let strat = if app == "MachineApplicable" {
                        "machine_applicable"
                    } else {
                        "maybe_incorrect"
                    };
                    child_edits.push((
                        ByteSpanEdit {
                            file,
                            byte_start: bs as usize,
                            byte_end: be as usize,
                            replacement: rep.to_string(),
                        },
                        strat,
                    ));
                }
                if !child_edits.is_empty() {
                    let (first, first_strat) = child_edits.remove(0);
                    let strat = if child_edits.is_empty() {
                        first_strat
                    } else {
                        "multi_span_suggestion"
                    };
                    let extra_edits: Vec<ByteSpanEdit> =
                        child_edits.into_iter().map(|(e, _)| e).collect();
                    push(CompileRepairCandidate {
                        file: first.file,
                        byte_start: first.byte_start,
                        byte_end: first.byte_end,
                        replacement: first.replacement,
                        code: code.clone(),
                        strategy: strat,
                        extra_edits,
                    });
                }
            }
        }

        // 2. Targeted E0308 coercions (int cast, String/&str, &T, Option::Some, Result::Ok)
        if code == "E0308"
            && let Some(spans) = msg.get("spans").and_then(|s| s.as_array())
        {
            for sp in spans {
                if !sp.get("is_primary").and_then(|b| b.as_bool()).unwrap_or(false) {
                    continue;
                }
                let lbl = sp.get("label").and_then(|l| l.as_str()).unwrap_or("");
                let (Some(file_raw), Some(bs), Some(be)) = (
                    sp.get("file_name").and_then(|f| f.as_str()),
                    sp.get("byte_start").and_then(|x| x.as_u64()),
                    sp.get("byte_end").and_then(|x| x.as_u64()),
                ) else {
                    continue;
                };
                let Some(file) = normalize_rel_file(file_raw) else {
                    continue;
                };
                let Ok(src) = std::fs::read(workspace_root.join(&file)) else {
                    continue;
                };
                let Some(expr_bytes) = src.get(bs as usize..be as usize) else {
                    continue;
                };
                let Ok(expr) = std::str::from_utf8(expr_bytes) else {
                    continue;
                };
                if expr.is_empty() {
                    continue;
                }
                if let Some(expected_ty) =
                    parse_expected_int_ty(lbl).or_else(|| parse_expected_int_ty(msg_text))
                {
                    push(CompileRepairCandidate {
                        file: file.clone(),
                        byte_start: bs as usize,
                        byte_end: be as usize,
                        replacement: format!("({expr}) as {expected_ty}"),
                        code: code.clone(),
                        strategy: "e0308_int_cast",
                        extra_edits: Vec::new(),
                    });
                }
                if let Some((expected, found)) =
                    parse_expected_and_found_ty(lbl).or_else(|| parse_expected_and_found_ty(msg_text))
                {
                    let coercion = if expected == "String" && found == "&str" {
                        Some((format!("{expr}.to_string()"), "e0308_to_string"))
                    } else if expected == "&str" && found == "String" {
                        Some((format!("{expr}.as_str()"), "e0308_as_str"))
                    } else if expected.starts_with("Option<") && !found.starts_with("Option<") {
                        Some((format!("Some({expr})"), "e0308_wrap_some"))
                    } else if expected.starts_with("Result<") && !found.starts_with("Result<") {
                        Some((format!("Ok({expr})"), "e0308_wrap_ok"))
                    } else if expected.starts_with('&') && !found.starts_with('&') {
                        Some((format!("&{expr}"), "e0308_borrow"))
                    } else {
                        None
                    };
                    if let Some((rep, strat)) = coercion {
                        push(CompileRepairCandidate {
                            file,
                            byte_start: bs as usize,
                            byte_end: be as usize,
                            replacement: rep,
                            code: code.clone(),
                            strategy: strat,
                            extra_edits: Vec::new(),
                        });
                    }
                }
            }
        }

        // 3. Targeted E0382 use-of-moved-value -> `.clone()` on the first move span
        if code == "E0382"
            && let Some(spans) = msg.get("spans").and_then(|s| s.as_array())
        {
            for sp in spans {
                let lbl = sp.get("label").and_then(|l| l.as_str()).unwrap_or("");
                if !lbl.contains("value moved here") {
                    continue;
                }
                let (Some(file_raw), Some(bs), Some(be)) = (
                    sp.get("file_name").and_then(|f| f.as_str()),
                    sp.get("byte_start").and_then(|x| x.as_u64()),
                    sp.get("byte_end").and_then(|x| x.as_u64()),
                ) else {
                    continue;
                };
                let Some(file) = normalize_rel_file(file_raw) else {
                    continue;
                };
                if let Ok(src) = std::fs::read(workspace_root.join(&file))
                    && let Some(expr_bytes) = src.get(bs as usize..be as usize)
                    && let Ok(expr) = std::str::from_utf8(expr_bytes)
                    && !expr.is_empty()
                    && !expr.ends_with(".clone()")
                {
                    push(CompileRepairCandidate {
                        file,
                        byte_start: bs as usize,
                        byte_end: be as usize,
                        replacement: format!("{expr}.clone()"),
                        code: code.clone(),
                        strategy: "e0382_clone",
                        extra_edits: Vec::new(),
                    });
                }
            }
        }

        // 4. E0433 / E0412 / E0425 standard collection auto-import
        if matches!(code.as_str(), "E0433" | "E0412" | "E0425")
            && let Some(spans) = msg.get("spans").and_then(|s| s.as_array())
        {
            let rendered = msg.get("rendered").and_then(|r| r.as_str()).unwrap_or("");
            for sp in spans {
                if !sp.get("is_primary").and_then(|b| b.as_bool()).unwrap_or(false) {
                    continue;
                }
                let Some(file_raw) = sp.get("file_name").and_then(|f| f.as_str()) else {
                    continue;
                };
                let Some(file) = normalize_rel_file(file_raw) else {
                    continue;
                };
                let Ok(src_str) = std::fs::read_to_string(workspace_root.join(&file)) else {
                    continue;
                };
                for coll in ["HashMap", "BTreeMap", "HashSet", "BTreeSet", "VecDeque"] {
                    let import_line = format!("use std::collections::{coll};\n");
                    if (msg_text.contains(coll) || rendered.contains(coll))
                        && !src_str.contains(&format!("std::collections::{coll}"))
                    {
                        push(CompileRepairCandidate {
                            file: file.clone(),
                            byte_start: 0,
                            byte_end: 0,
                            replacement: import_line,
                            code: code.clone(),
                            strategy: "e0433_std_import",
                            extra_edits: Vec::new(),
                        });
                    }
                }
            }
        }

        // 5. E0277 / E0369 missing standard #[derive(Debug, Clone, PartialEq, Eq)]
        if matches!(code.as_str(), "E0277" | "E0369")
            && (msg_text.contains("Debug")
                || msg_text.contains("PartialEq")
                || msg_text.contains("Eq")
                || msg_text.contains("Clone")
                || msg_text.contains("cannot be formatted")
                || msg_text.contains("binary operation `==`"))
            && let Some(spans) = msg.get("spans").and_then(|s| s.as_array())
        {
            let rendered = msg.get("rendered").and_then(|r| r.as_str()).unwrap_or("");
            for sp in spans {
                if !sp.get("is_primary").and_then(|b| b.as_bool()).unwrap_or(false) {
                    continue;
                }
                let Some(file_raw) = sp.get("file_name").and_then(|f| f.as_str()) else {
                    continue;
                };
                let Some(file) = normalize_rel_file(file_raw) else {
                    continue;
                };
                let Ok(src_str) = std::fs::read_to_string(workspace_root.join(&file)) else {
                    continue;
                };
                let mut byte_off = 0usize;
                let mut prev_line = "";
                for line in src_str.split_inclusive('\n') {
                    let t = line.trim();
                    let rest = t
                        .strip_prefix("pub struct ")
                        .or_else(|| t.strip_prefix("struct "));
                    if let Some(after) = rest {
                        let sname: String = after
                            .chars()
                            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                            .collect();
                        if !sname.is_empty()
                            && (msg_text.contains(&sname) || rendered.contains(&sname))
                            && !prev_line.trim().starts_with("#[derive(")
                        {
                            push(CompileRepairCandidate {
                                file: file.clone(),
                                byte_start: byte_off,
                                byte_end: byte_off,
                                replacement: "#[derive(Debug, Clone, PartialEq, Eq)]\n".to_string(),
                                code: code.clone(),
                                strategy: "e0277_derive",
                                extra_edits: Vec::new(),
                            });
                        }
                    }
                    byte_off += line.len();
                    prev_line = line;
                }
            }
        }

        // 6. E0596 cannot borrow as mutable -> `let x` -> `let mut x`
        if code == "E0596"
            && let Some(spans) = msg.get("spans").and_then(|s| s.as_array())
        {
            for sp in spans {
                if !sp.get("is_primary").and_then(|b| b.as_bool()).unwrap_or(false) {
                    continue;
                }
                let (Some(file_raw), Some(bs), Some(be)) = (
                    sp.get("file_name").and_then(|f| f.as_str()),
                    sp.get("byte_start").and_then(|x| x.as_u64()),
                    sp.get("byte_end").and_then(|x| x.as_u64()),
                ) else {
                    continue;
                };
                let Some(file) = normalize_rel_file(file_raw) else {
                    continue;
                };
                let Ok(src_str) = std::fs::read_to_string(workspace_root.join(&file)) else {
                    continue;
                };
                let Some(expr) = src_str.get(bs as usize..be as usize) else {
                    continue;
                };
                let ident = expr.trim().split('.').next().unwrap_or("").trim();
                if ident.is_empty() || !ident.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    continue;
                }
                for pat in [format!("let {ident} ="), format!("let {ident}:")] {
                    if let Some(pos) = src_str.find(&pat) {
                        let rep = pat.replacen(&format!("let {ident}"), &format!("let mut {ident}"), 1);
                        push(CompileRepairCandidate {
                            file: file.clone(),
                            byte_start: pos,
                            byte_end: pos + pat.len(),
                            replacement: rep,
                            code: code.clone(),
                            strategy: "e0596_let_mut",
                            extra_edits: Vec::new(),
                        });
                        break;
                    }
                }
            }
        }

        // 7. E0507 / E0505 cannot move out of borrowed/shared context -> `.clone()`
        if matches!(code.as_str(), "E0507" | "E0505")
            && let Some(spans) = msg.get("spans").and_then(|s| s.as_array())
        {
            for sp in spans {
                if !sp.get("is_primary").and_then(|b| b.as_bool()).unwrap_or(false) {
                    continue;
                }
                let (Some(file_raw), Some(bs), Some(be)) = (
                    sp.get("file_name").and_then(|f| f.as_str()),
                    sp.get("byte_start").and_then(|x| x.as_u64()),
                    sp.get("byte_end").and_then(|x| x.as_u64()),
                ) else {
                    continue;
                };
                let Some(file) = normalize_rel_file(file_raw) else {
                    continue;
                };
                let Ok(src_str) = std::fs::read_to_string(workspace_root.join(&file)) else {
                    continue;
                };
                let Some(expr) = src_str.get(bs as usize..be as usize) else {
                    continue;
                };
                let trimmed = expr.trim();
                if trimmed.is_empty() || trimmed.ends_with(".clone()") {
                    continue;
                }
                let rep = if let Some(inner) = trimmed.strip_prefix('*') {
                    format!("{}.clone()", inner.trim())
                } else {
                    format!("{trimmed}.clone()")
                };
                push(CompileRepairCandidate {
                    file,
                    byte_start: bs as usize,
                    byte_end: be as usize,
                    replacement: rep,
                    code: code.clone(),
                    strategy: "e0507_clone",
                    extra_edits: Vec::new(),
                });
            }
        }

        // 8. E0599 common method aliases + missing std trait imports
        if code == "E0599"
            && let Some(spans) = msg.get("spans").and_then(|s| s.as_array())
        {
            let rendered = msg.get("rendered").and_then(|r| r.as_str()).unwrap_or("");
            for sp in spans {
                if !sp.get("is_primary").and_then(|b| b.as_bool()).unwrap_or(false) {
                    continue;
                }
                let (Some(file_raw), Some(bs), Some(be)) = (
                    sp.get("file_name").and_then(|f| f.as_str()),
                    sp.get("byte_start").and_then(|x| x.as_u64()),
                    sp.get("byte_end").and_then(|x| x.as_u64()),
                ) else {
                    continue;
                };
                let Some(file) = normalize_rel_file(file_raw) else {
                    continue;
                };
                let Ok(src_str) = std::fs::read_to_string(workspace_root.join(&file)) else {
                    continue;
                };
                if let Some(mname) = src_str.get(bs as usize..be as usize) {
                    let alias = match mname.trim() {
                        "length" => Some("len"),
                        "size" => Some("len"),
                        "push_back" => Some("push"),
                        "append_str" => Some("push_str"),
                        _ => None,
                    };
                    if let Some(rep) = alias {
                        push(CompileRepairCandidate {
                            file: file.clone(),
                            byte_start: bs as usize,
                            byte_end: be as usize,
                            replacement: rep.to_string(),
                            code: code.clone(),
                            strategy: "e0599_method_alias",
                            extra_edits: Vec::new(),
                        });
                    }
                }
                for trait_path in [
                    "std::io::Write",
                    "std::fmt::Write",
                    "std::io::Read",
                    "std::str::FromStr",
                ] {
                    if (msg_text.contains(trait_path) || rendered.contains(trait_path))
                        && !src_str.contains(trait_path)
                    {
                        push(CompileRepairCandidate {
                            file: file.clone(),
                            byte_start: 0,
                            byte_end: 0,
                            replacement: format!("use {trait_path};\n"),
                            code: code.clone(),
                            strategy: "e0599_trait_import",
                            extra_edits: Vec::new(),
                        });
                    }
                }
            }
        }

        // 9. E0277 Option/Result `?` mismatch -> `.ok()?` or `.ok_or("missing")?`
        if code == "E0277"
            && (msg_text.contains("the `?` operator can only be used")
                || msg_text.contains("cannot use the `?` operator")
                || msg_text.contains("FromResidual"))
            && let Some(spans) = msg.get("spans").and_then(|s| s.as_array())
        {
            let rendered = msg.get("rendered").and_then(|r| r.as_str()).unwrap_or("");
            for sp in spans {
                if !sp.get("is_primary").and_then(|b| b.as_bool()).unwrap_or(false) {
                    continue;
                }
                let (Some(file_raw), Some(bs), Some(be)) = (
                    sp.get("file_name").and_then(|f| f.as_str()),
                    sp.get("byte_start").and_then(|x| x.as_u64()),
                    sp.get("byte_end").and_then(|x| x.as_u64()),
                ) else {
                    continue;
                };
                let Some(file) = normalize_rel_file(file_raw) else {
                    continue;
                };
                let Ok(src_str) = std::fs::read_to_string(workspace_root.join(&file)) else {
                    continue;
                };
                let (bs_u, mut be_u) = (bs as usize, be as usize);
                if src_str.get(bs_u..be_u).is_some_and(|s| !s.ends_with('?'))
                    && src_str.as_bytes().get(be_u) == Some(&b'?')
                {
                    be_u += 1;
                }
                let Some(expr) = src_str.get(bs_u..be_u) else {
                    continue;
                };
                let Some(inner) = expr.strip_suffix('?') else {
                    continue;
                };
                if msg_text.contains("Option") || rendered.contains("Option") {
                    push(CompileRepairCandidate {
                        file: file.clone(),
                        byte_start: bs_u,
                        byte_end: be_u,
                        replacement: format!("{inner}.ok()?"),
                        code: code.clone(),
                        strategy: "e0277_try_ok",
                        extra_edits: Vec::new(),
                    });
                }
                if msg_text.contains("Result") || rendered.contains("Result") {
                    push(CompileRepairCandidate {
                        file,
                        byte_start: bs_u,
                        byte_end: be_u,
                        replacement: format!("{inner}.ok_or(\"missing\")?"),
                        code: code.clone(),
                        strategy: "e0277_try_ok_or",
                        extra_edits: Vec::new(),
                    });
                }
            }
        }
    }
    out
}

fn run_check_json(workspace_root: &std::path::Path) -> Option<(bool, String)> {
    if workspace_root.join("Cargo.toml").is_file() {
        let out = std::process::Command::new("cargo")
            .args(["check", "--tests", "--message-format=json", "--quiet"])
            .current_dir(workspace_root)
            .output()
            .ok()?;
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        return Some((out.status.success(), combined));
    }
    if workspace_root.join("src/lib.rs").is_file() {
        let meta = std::env::temp_dir().join(format!(
            "agd_cegar_check_{}_{}.rmeta",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let out = std::process::Command::new("rustc")
            .args([
                "--edition",
                "2021",
                "--test",
                "--emit=metadata",
                "--error-format=json",
                "-o",
            ])
            .arg(&meta)
            .arg("src/lib.rs")
            .current_dir(workspace_root)
            .output()
            .ok()?;
        let _ = std::fs::remove_file(&meta);
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        return Some((out.status.success(), combined));
    }
    None
}

/// Count concrete compiler errors (excluding summary `"aborting due to ..."` lines).
pub fn count_compiler_errors(json_lines: &str) -> usize {
    let mut count = 0usize;
    for line in json_lines.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        let msg = if v.get("reason").and_then(|r| r.as_str()) == Some("compiler-message") {
            let Some(m) = v.get("message") else { continue };
            m
        } else if v.get("level").and_then(|l| l.as_str()) == Some("error") {
            &v
        } else {
            continue;
        };
        if msg.get("level").and_then(|l| l.as_str()) != Some("error") {
            continue;
        }
        let text = msg.get("message").and_then(|m| m.as_str()).unwrap_or("");
        if text.starts_with("aborting due to") || text.starts_with("could not compile") {
            continue;
        }
        count += 1;
    }
    count
}

/// Attempt monotone-iterative transactional compiler-error-guided repair (`E0308`, `E0382`,
/// `MachineApplicable`, `MaybeIncorrect`) up to `6` rounds at `0` LLM tokens.
/// Commits only if final error count reaches `0`; rolls back every modified file verbatim otherwise.
pub fn try_symbolic_compile_repair(workspace_root: &std::path::Path) -> Option<String> {
    const MAX_COMPILE_ROUNDS: usize = 6;
    let (base_ok, mut cur_json) = run_check_json(workspace_root)?;
    if base_ok {
        return None;
    }
    let mut cur_errors = count_compiler_errors(&cur_json);
    if cur_errors == 0 {
        return None;
    }
    let mut originals: std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> =
        std::collections::BTreeMap::new();
    let mut applied_log: Vec<String> = Vec::new();

    for _round in 0..MAX_COMPILE_ROUNDS {
        let candidates = extract_compiler_repair_candidates(workspace_root, &cur_json);
        if candidates.is_empty() {
            break;
        }
        let mut improved = false;
        for c in &candidates {
            let mut by_file: std::collections::BTreeMap<String, Vec<ByteSpanEdit>> =
                std::collections::BTreeMap::new();
            by_file.entry(c.file.clone()).or_default().push(ByteSpanEdit {
                file: c.file.clone(),
                byte_start: c.byte_start,
                byte_end: c.byte_end,
                replacement: c.replacement.clone(),
            });
            for ex in &c.extra_edits {
                by_file.entry(ex.file.clone()).or_default().push(ex.clone());
            }

            let mut trial_backups: std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> =
                std::collections::BTreeMap::new();
            let mut valid = true;
            for (rel, mut edits) in by_file {
                let path = workspace_root.join(&rel);
                let Ok(cur_bytes) = std::fs::read(&path) else {
                    valid = false;
                    break;
                };
                edits.sort_by(|a, b| b.byte_start.cmp(&a.byte_start));
                let mut patched = cur_bytes.clone();
                let mut last_start = usize::MAX;
                for ed in &edits {
                    if ed.byte_start > ed.byte_end
                        || ed.byte_end > cur_bytes.len()
                        || ed.byte_end > last_start
                    {
                        valid = false;
                        break;
                    }
                    patched.splice(
                        ed.byte_start..ed.byte_end,
                        ed.replacement.as_bytes().iter().copied(),
                    );
                    last_start = ed.byte_start;
                }
                if !valid {
                    break;
                }
                originals
                    .entry(path.clone())
                    .or_insert_with(|| cur_bytes.clone());
                trial_backups.insert(path.clone(), cur_bytes);
                if std::fs::write(&path, &patched).is_err() {
                    valid = false;
                    break;
                }
            }
            if !valid {
                for (p, b) in &trial_backups {
                    let _ = std::fs::write(p, b);
                }
                continue;
            }
            let Some((ok, next_json)) = run_check_json(workspace_root) else {
                for (p, b) in &trial_backups {
                    let _ = std::fs::write(p, b);
                }
                continue;
            };
            let code_lbl = if c.code.is_empty() {
                "rustc"
            } else {
                c.code.as_str()
            };
            if ok {
                applied_log.push(format!("{code_lbl} in {} via `{}`", c.file, c.strategy));
                return Some(format!(
                    "Fixed {} compile error(s) [{}] (0 LLM tokens).",
                    applied_log.len(),
                    applied_log.join("; ")
                ));
            }
            let next_errors = count_compiler_errors(&next_json);
            if next_errors < cur_errors {
                applied_log.push(format!("{code_lbl} in {} via `{}`", c.file, c.strategy));
                cur_json = next_json;
                cur_errors = next_errors;
                improved = true;
                break;
            }
            for (p, b) in &trial_backups {
                let _ = std::fs::write(p, b);
            }
        }
        if !improved {
            break;
        }
    }

    // Roll back every modified file verbatim if final check still fails.
    for (path, orig_bytes) in &originals {
        let _ = std::fs::write(path, orig_bytes);
    }
    None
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

    #[test]
    fn symbolic_compile_repair_fixes_e0308_cast_and_e0382_clone() {
        // 1. E0308: i64 -> usize mismatch
        let d1 = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d1.path().join("src")).unwrap();
        std::fs::write(
            d1.path().join("src/lib.rs"),
            "pub fn as_idx(i: i64) -> usize {\n    i\n}\n",
        )
        .unwrap();
        let r1 = try_symbolic_compile_repair(d1.path()).expect("should fix E0308");
        assert!(r1.contains("0 LLM tokens"), "{r1}");
        assert!(run_check_json(d1.path()).unwrap().0);

        // 2. E0382: use of moved String
        let d2 = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d2.path().join("src")).unwrap();
        std::fs::write(
            d2.path().join("src/lib.rs"),
            "pub fn dup(s: String) -> (String, String) {\n    let a = s;\n    (s, a)\n}\n",
        )
        .unwrap();
        let r2 = try_symbolic_compile_repair(d2.path()).expect("should fix E0382");
        assert!(r2.contains("0 LLM tokens"), "{r2}");
        assert!(run_check_json(d2.path()).unwrap().0);
    }

    #[test]
    fn symbolic_compile_repair_fixes_multi_error_crate_e0308_and_e0382() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("src")).unwrap();
        std::fs::write(
            d.path().join("src/lib.rs"),
            "pub fn as_idx(i: i64) -> usize {\n    i\n}\n\npub fn dup(s: String) -> (String, String) {\n    let a = s;\n    (s, a)\n}\n",
        )
        .unwrap();
        let msg = try_symbolic_compile_repair(d.path())
            .expect("should iteratively fix both E0308 and E0382");
        assert!(msg.contains("0 LLM tokens"), "{msg}");
        assert!(msg.contains("E0308") && msg.contains("E0382"), "{msg}");
        assert!(run_check_json(d.path()).unwrap().0);
    }

    #[test]
    fn symbolic_compile_repair_fixes_e0308_string_str_option_result_and_multispan() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("src")).unwrap();
        std::fs::write(
            d.path().join("src/lib.rs"),
            r#"pub fn to_owned_s(s: &str) -> String {
    s
}

fn need_str(s: &str) -> usize { s.len() }
pub fn as_borrowed_s(s: String) -> usize {
    need_str(s)
}

pub fn wrap_opt(x: i64) -> Option<i64> {
    x
}

pub fn wrap_res(x: i64) -> Result<i64, ()> {
    x
}
"#,
        )
        .unwrap();
        let msg = try_symbolic_compile_repair(d.path())
            .expect("should fix String, Option, and Result E0308 mismatches");
        assert!(msg.contains("0 LLM tokens"), "{msg}");
        assert!(run_check_json(d.path()).unwrap().0);
    }

    #[test]
    fn symbolic_compile_repair_fixes_e0433_import_e0277_derive_and_e0596_mut() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("src")).unwrap();
        std::fs::write(
            d.path().join("src/lib.rs"),
            r#"pub struct Point {
    pub x: i64,
}

pub fn make_map(k: i64, v: i64) -> BTreeMap<i64, i64> {
    let mut m = BTreeMap::new();
    m.insert(k, v);
    m
}

pub fn push_one() -> Vec<i64> {
    let xs = Vec::new();
    xs.push(1);
    xs
}

#[test]
fn t_point_eq() {
    assert_eq!(Point { x: 1 }, Point { x: 1 });
}
"#,
        )
        .unwrap();
        let msg = try_symbolic_compile_repair(d.path())
            .expect("should fix E0433 BTreeMap import, E0277/E0369 derive, and E0596 let mut");
        assert!(msg.contains("0 LLM tokens"), "{msg}");
        assert!(run_check_json(d.path()).unwrap().0);
    }

    #[test]
    fn symbolic_compile_repair_fixes_e0507_e0599_and_option_result_try() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("src")).unwrap();
        std::fs::write(
            d.path().join("src/lib.rs"),
            r#"pub fn take_name(v: &Vec<String>) -> String {
    v[0]
}

pub fn vec_len(xs: &[i64]) -> usize {
    xs.length()
}

pub fn parse_opt(s: &str) -> Option<i64> {
    let x: i64 = s.parse()?;
    Some(x)
}

pub fn first_res(xs: &[i64]) -> Result<i64, &'static str> {
    let x = xs.first()?;
    Ok(*x)
}
"#,
        )
        .unwrap();
        let msg = try_symbolic_compile_repair(d.path())
            .expect("should fix E0507 clone, E0599 alias, Option ?, and Result ?");
        assert!(msg.contains("0 LLM tokens"), "{msg}");
        assert!(run_check_json(d.path()).unwrap().0);
    }

    #[test]
    fn cegar_patch_retry_prompt_and_find_repl_applier_work() {
        let prompt = build_cegar_patch_retry_prompt(
            "Fix eval",
            2,
            false,
            None,
            "left: 6, right: 7",
            Some("<aessence_fault_slice>\n1. eval.rs:10\n</aessence_fault_slice>"),
        );
        assert!(prompt.contains("FIND") && prompt.contains("REPL") && prompt.contains("END"));
        assert!(prompt.contains("<aessence_fault_slice>"));
        assert!(prompt.contains("<oracle_counterexample>"));

        let src = "fn f(x: i64) -> i64 {\n    let a = x + 1;\n    let b = a * 2;\n    b\n}\n";
        let patch = "FIND\n    let a = x + 1;\nREPL\n    let a = x + 2;\nEND\nFIND\n    let b = a * 2;\nREPL\n    let b = a * 3;\nEND\n";
        let out = apply_find_repl_patches(src, patch).expect("apply 2 hunks");
        assert!(out.contains("x + 2") && out.contains("a * 3"), "{out}");

        // Ambiguous FIND returns None.
        let dup_src = "let a = 1;\nlet a = 1;\n";
        assert!(apply_find_repl_patches(dup_src, "FIND\nlet a = 1;\nREPL\nlet a = 2;\nEND").is_none());
        // Missing FIND returns None.
        assert!(apply_find_repl_patches(src, "FIND\nmissing line\nREPL\nx\nEND").is_none());
    }

    #[test]
    fn truncation_escalation_doubles_until_cap() {
        assert_eq!(next_max_output_tokens_on_truncation(1024, 4096), Some(2048));
        assert_eq!(next_max_output_tokens_on_truncation(2048, 4096), Some(4096));
        assert_eq!(next_max_output_tokens_on_truncation(4096, 4096), None);
        assert_eq!(next_max_output_tokens_on_truncation(5000, 4096), None);
        assert_eq!(next_max_output_tokens_on_truncation(0, 4096), Some(1024));
        assert_eq!(next_max_output_tokens_on_truncation(3000, 4096), Some(4096));
    }

    #[test]
    fn cegar_budget_trips_on_tokens_and_wall_ms() {
        let cfg = CegarConfig {
            max_total_tokens: 4_000,
            max_wall_ms: 10_000,
            ..CegarConfig::default()
        };
        assert_eq!(check_cegar_budget(&cfg, 3_999, 9_999), None);
        assert_eq!(
            check_cegar_budget(&cfg, 4_000, 1_000).as_deref(),
            Some("max_total_tokens_exceeded")
        );
        assert_eq!(
            check_cegar_budget(&cfg, 1_000, 10_000).as_deref(),
            Some("max_wall_ms_exceeded")
        );
    }

    #[test]
    fn cegar_truncation_retry_prompt_avoids_find_repl() {
        let prompt = build_cegar_truncation_retry_prompt("Implement json lookup", 2, 1024, 2048);
        assert!(prompt.contains("1024") && prompt.contains("2048"));
        assert!(prompt.contains("truncated"));
        assert!(prompt.contains("Implement json lookup"));
        assert!(!prompt.contains("FIND\n"));
    }

    #[test]
    fn cegar_receipt_is_deterministic_and_tamper_evident() {
        let r1 = CegarReceipt::finalize(
            "worker-1",
            "cargo test",
            true,
            2,
            false,
            1,
            1_850,
            4_200,
            None,
            Some("fp_abc".to_string()),
        );
        let r2 = CegarReceipt::finalize(
            "worker-1",
            "cargo test",
            true,
            2,
            false,
            1,
            1_850,
            4_200,
            None,
            Some("fp_abc".to_string()),
        );
        assert_eq!(r1.receipt_hash, r2.receipt_hash);
        assert_eq!(r1.receipt_hash.len(), 64);
        assert!(r1.verify_hash());

        let mut tampered = r1.clone();
        tampered.total_tokens += 1;
        assert!(!tampered.verify_hash());
        let mut tampered_flag = r1.clone();
        tampered_flag.zero_token_rescued = true;
        assert!(!tampered_flag.verify_hash());
    }

    #[test]
    fn polyglot_compactor_handles_tsc_and_vitest_with_stable_fingerprints() {
        let tsc1 = "\x1b[31msrc/app.ts(4,12): error TS2304: Cannot find name 'add'.\x1b[0m\n\
                    Found 1 error in /tmp/.tmpAAA111/src/app.ts:4\n";
        let tsc2 = "src/app.ts(4,12): error TS2304: Cannot find name 'add'.\n\
                    Found 1 error in /tmp/.tmpBBB999/src/app.ts:4\n";
        let (d_tsc, fp_tsc1) = compact_polyglot_diagnostic(tsc1, 1024, OracleKind::TypeScript);
        let (_, fp_tsc2) = compact_polyglot_diagnostic(tsc2, 1024, OracleKind::Auto);
        assert!(d_tsc.contains("error TS2304: Cannot find name 'add'."), "{d_tsc}");
        assert!(!d_tsc.contains('\x1b'));
        assert_eq!(fp_tsc1, fp_tsc2);

        let vitest1 = "\x1b[2m RUN v2.1.0 /tmp/.tmp111/proj\x1b[0m\n\
                       \x1b[31m FAIL \x1b[39msrc/math.test.ts > adds numbers\n\
                       \x1b[31m× adds numbers (12 ms)\x1b[39m\n\
                       AssertionError: expected 3 to be 4\n\
                       Expected: 4\n\
                       Received: 3\n\
                       Duration 1.24s (transform 45ms)\n";
        let vitest2 = " RUN v2.1.0 /tmp/.tmp222/proj\n\
                        FAIL src/math.test.ts > adds numbers\n\
                       × adds numbers (98 ms)\n\
                       AssertionError: expected 3 to be 4\n\
                       Expected: 4\n\
                       Received: 3\n\
                       Duration 0.42s (transform 11ms)\n";
        let (d_vit, fp_v1) = compact_polyglot_diagnostic(vitest1, 1024, OracleKind::Auto);
        let (_, fp_v2) = compact_polyglot_diagnostic(vitest2, 1024, OracleKind::TypeScript);
        assert!(d_vit.contains("FAIL src/math.test.ts"));
        assert!(d_vit.contains("Expected: 4"));
        assert!(d_vit.contains("Received: 3"));
        assert!(!d_vit.contains("Duration"));
        assert_eq!(fp_v1, fp_v2);
    }

    #[test]
    fn polyglot_compactor_handles_pytest_ruff_and_mypy_with_stable_fingerprints() {
        let pytest1 = "\x1b[31mFAILED tests/test_calc.py::test_bound - AssertionError: assert 2 == 3\x1b[0m\n\
                       E       assert 2 == 3\n\
                       E       +  where 2 = clamp(2)\n\
                       /tmp/pytest-of-u/pytest-10/test_a0/calc.py:9: AssertionError\n\
                       1 failed in 0.12s\n";
        let pytest2 = "FAILED tests/test_calc.py::test_bound - AssertionError: assert 2 == 3\n\
                       E       assert 2 == 3\n\
                       E       +  where 2 = clamp(2)\n\
                       /tmp/pytest-of-u/pytest-99/test_a0/calc.py:9: AssertionError\n\
                       1 failed in 1.87s\n";
        let (d_py, fp_py1) = compact_polyglot_diagnostic(pytest1, 1024, OracleKind::Auto);
        let (_, fp_py2) = compact_polyglot_diagnostic(pytest2, 1024, OracleKind::Python);
        assert!(d_py.contains("FAILED tests/test_calc.py::test_bound"));
        assert!(d_py.contains("E       assert 2 == 3"));
        assert_eq!(fp_py1, fp_py2);

        let ruff_json1 = r#"[{"code":"F821","filename":"/tmp/.tmpOne/app.py","location":{"row":3,"column":12},"message":"Undefined name `Path`"}]"#;
        let ruff_json2 = r#"[{"code":"F821","filename":"/tmp/.tmpTwo/app.py","location":{"row":3,"column":12},"message":"Undefined name `Path`"}]"#;
        let (d_ruff, fp_r1) = compact_polyglot_diagnostic(ruff_json1, 1024, OracleKind::Python);
        let (_, fp_r2) = compact_polyglot_diagnostic(ruff_json2, 1024, OracleKind::Auto);
        assert!(d_ruff.contains("F821 Undefined name `Path`"), "{d_ruff}");
        assert_eq!(fp_r1, fp_r2);

        let mypy = "pkg/mod.py:14: error: Name \"Optional\" is not defined  [name-defined]\nFound 1 error in 1 file (checked 2 source files)\n";
        let (d_mypy, fp_mypy) = compact_polyglot_diagnostic(mypy, 1024, OracleKind::Auto);
        assert!(d_mypy.contains(": error: Name \"Optional\" is not defined"));
        assert!(!d_mypy.contains("checked 2 source files"));
        assert_eq!(fp_mypy.len(), 64);
    }

    #[test]
    fn build_cegar_fault_slice_supports_ts_and_python_workspaces() {
        let ts_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            ts_dir.path().join("clamp.ts"),
            "export function clampMax(x: number, limit: number): number {\n  if (x < limit) {\n    return limit;\n  }\n  return x;\n}\n",
        )
        .unwrap();
        std::fs::write(
            ts_dir.path().join("clamp.test.ts"),
            "import { clampMax } from './clamp';\ntest('test_clamp_max', () => {\n  expect(clampMax(5, 3)).toBe(3);\n});\n",
        )
        .unwrap();
        let ts_slice = build_cegar_fault_slice_for_workspace(
            ts_dir.path(),
            "FAIL clamp.test.ts > test_clamp_max\n× test_clamp_max\nExpected: 3\nReceived: 5\n",
        )
        .expect("should localize TS fault");
        assert!(ts_slice.contains("<aessence_fault_slice>"), "{ts_slice}");
        assert!(
            ts_slice.contains("clamp.ts") && ts_slice.contains("clampMax"),
            "{ts_slice}"
        );

        let py_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            py_dir.path().join("bounds.py"),
            "def is_valid_port(p: int) -> bool:\n    if p < 65535 and p >= 1:\n        return True\n    return False\n",
        )
        .unwrap();
        std::fs::write(
            py_dir.path().join("test_bounds.py"),
            "from bounds import is_valid_port\ndef test_max_port():\n    assert is_valid_port(65535) is True\n",
        )
        .unwrap();
        let py_slice = build_cegar_fault_slice_for_workspace(
            py_dir.path(),
            "FAILED test_bounds.py::test_max_port - AssertionError\nE   assert False is True\n",
        )
        .expect("should localize Python fault");
        assert!(py_slice.contains("<aessence_fault_slice>"), "{py_slice}");
        assert!(
            py_slice.contains("bounds.py") && py_slice.contains("is_valid_port"),
            "{py_slice}"
        );
    }
}
