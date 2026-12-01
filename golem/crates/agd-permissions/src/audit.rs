//! The audit log: one line per decision. No file content, no secret values.
//!
//! Line format (tab-separated, one per decision):
//! `time \t kind \t decision \t decided-by \t target`, for example
//! `2026-12-01T12:00:00Z	write	allow	mode: auto · system	/home/me/proj/src/a.rs`.
//! The file is `0600`, appended to, and rotated at 5 MB keeping one previous file
//! (`audit.log.1`). Writing never fails the operation: errors are counted
//! ([`AuditLog::errors`]).

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::ops::OpKind;
use crate::paths::sanitize;
use crate::util::{ensure_private_dir, now_secs, rfc3339};

/// Rotation threshold.
pub const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

/// The outcome recorded for a decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Allow,
    Ask,
    Deny,
    /// The user answered a question (the answer is in the decider column).
    Answered,
}

impl Outcome {
    fn as_str(self) -> &'static str {
        match self {
            Outcome::Allow => "allow",
            Outcome::Ask => "ask",
            Outcome::Deny => "deny",
            Outcome::Answered => "answered",
        }
    }
}

/// One parsed line, for `/permissions` ("the last twenty decisions").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditLine {
    pub time: String,
    pub kind: String,
    pub decision: String,
    pub decided_by: String,
    pub target: String,
}

/// Handle to the audit log; cloning shares the error counter.
#[derive(Debug, Clone)]
pub struct AuditLog {
    path: Option<PathBuf>,
    max_bytes: u64,
    errors: Arc<AtomicU64>,
}

fn field(text: &str) -> String {
    sanitize(text).replace(['\t', '\n', '\r'], " ")
}

impl AuditLog {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path: Some(path),
            max_bytes: MAX_LOG_BYTES,
            errors: Arc::default(),
        }
    }

    /// A log that discards everything (tests, `--once` without a config directory).
    pub fn disabled() -> Self {
        Self {
            path: None,
            max_bytes: MAX_LOG_BYTES,
            errors: Arc::default(),
        }
    }

    pub fn with_max_bytes(mut self, max: u64) -> Self {
        self.max_bytes = max;
        self
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// How many lines could not be written.
    pub fn errors(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }

    /// Appends a line. `target` is sanitised here; the caller removes secret values first.
    /// Never fails: an error is counted.
    pub fn record(&self, kind: OpKind, outcome: Outcome, decided_by: &str, target: &str) {
        self.record_at(now_secs(), kind.as_str(), outcome, decided_by, target);
    }

    pub fn record_at(
        &self,
        secs: u64,
        kind: &str,
        outcome: Outcome,
        decided_by: &str,
        target: &str,
    ) {
        let Some(path) = &self.path else { return };
        let line = format!(
            "{}\t{}\t{}\t{}\t{}\n",
            rfc3339(secs),
            field(kind),
            outcome.as_str(),
            field(decided_by),
            field(target)
        );
        if self.append(path, line.as_bytes()).is_err() {
            self.errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn append(&self, path: &Path, line: &[u8]) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            ensure_private_dir(dir)?;
        }
        if std::fs::metadata(path).is_ok_and(|m| m.len() >= self.max_bytes) {
            let mut rotated = path.as_os_str().to_owned();
            rotated.push(".1");
            std::fs::rename(path, PathBuf::from(rotated))?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(line)
    }

    /// The last `n` lines (older ones from the rotated file when needed), oldest first.
    pub fn recent(&self, n: usize) -> Vec<AuditLine> {
        let Some(path) = &self.path else {
            return Vec::new();
        };
        let mut rotated = path.as_os_str().to_owned();
        rotated.push(".1");
        let mut lines: Vec<String> = Vec::new();
        for p in [PathBuf::from(rotated), path.clone()] {
            if let Ok(text) = std::fs::read_to_string(p) {
                lines.extend(text.lines().map(str::to_string));
            }
        }
        let start = lines.len().saturating_sub(n);
        lines[start..]
            .iter()
            .filter_map(|l| {
                let mut f = l.splitn(5, '\t');
                Some(AuditLine {
                    time: f.next()?.to_string(),
                    kind: f.next()?.to_string(),
                    decision: f.next()?.to_string(),
                    decided_by: f.next()?.to_string(),
                    target: f.next()?.to_string(),
                })
            })
            .collect()
    }
}
