//! Bridge between `g0verm3nt` (`agathodaemond` + `golem`) and the local self-updating
//! `aessence_conceptd` conceptual inference / wake-sleep daemon.
//!
//! Enforces all host-side epistemic & security guardrails without delegating policy
//! authority to model weights:
//! 1. **Taint quarantine**: [`extract_verified_experiences`] strictly drops
//!    `TaintLevel::UntrustedExternal`, `InputSource::ExternalEvent`, non-`Completed`
//!    turn outcomes, and errored/untrusted tool results before writing JSONL shards
//!    for `aessence_conceptd sleep`.
//! 2. **Domain-isolated updates**: routed strictly by `aessence_conceptd` using
//!    deterministic conceptual signatures.
//! 3. **Content-addressed provenance**: every emitted [`VerifiedExperience`] carries
//!    a canonical BLAKE3 digest.
//! 4. **Immutable gate & host authority**: [`route_concept_reply`] keeps escalation,
//!    clarification, and policy decisions strictly inside `g0verm3nt`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use agd_core::schema::{
    ContentBlock, HookEvent, InputSource, StreamExchange, TaintLevel, TurnOutcome,
};
use agd_providers::ChatCompletionsConfig;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::hooks::HookEntry;

/// Environment variable overriding the local `aessence_conceptd` daemon base URL.
pub const CONCEPTD_URL_ENV: &str = "AGD_CONCEPTD_URL";
/// Default local URL for `aessence_conceptd`.
pub const DEFAULT_CONCEPTD_URL: &str = "http://127.0.0.1:8085";
/// Default minimum 4-valued softmax probability to answer locally without escalation.
pub const DEFAULT_MIN_CONFIDENCE: f64 = 0.70;
/// Default clash probability ceiling before escalating to the teacher model.
pub const DEFAULT_CLASH_THRESHOLD: f64 = 0.35;

/// Configuration connecting `g0verm3nt` to a local `aessence_conceptd` daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConceptBridgeConfig {
    pub daemon_base_url: String,
    pub conceptd_bin: PathBuf,
    pub state_dir: PathBuf,
    pub min_confidence: f64,
    pub clash_threshold: f64,
}

impl Default for ConceptBridgeConfig {
    fn default() -> Self {
        let daemon_base_url = std::env::var(CONCEPTD_URL_ENV)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_CONCEPTD_URL.to_string());
        Self {
            daemon_base_url,
            conceptd_bin: PathBuf::from("aessence_conceptd"),
            state_dir: PathBuf::from(".aessence_conceptd"),
            min_confidence: DEFAULT_MIN_CONFIDENCE,
            clash_threshold: DEFAULT_CLASH_THRESHOLD,
        }
    }
}

impl ConceptBridgeConfig {
    /// Build a [`ChatCompletionsConfig`] wired directly into `agd-providers`'s
    /// OpenAI-compatible local dialect (`<daemon_base_url>/v1`).
    pub fn local_chat_completions_config(&self) -> ChatCompletionsConfig {
        let base = self.daemon_base_url.trim().trim_end_matches('/');
        let v1_url = if base.ends_with("/v1") {
            base.to_string()
        } else {
            format!("{base}/v1")
        };
        ChatCompletionsConfig::local(v1_url)
    }

    /// Return the full URL for `POST /v1/aessence/eval`.
    pub fn eval_url(&self) -> String {
        let base = self.daemon_base_url.trim().trim_end_matches('/');
        format!("{base}/v1/aessence/eval")
    }

    /// Return the full URL for `GET /health`.
    pub fn health_url(&self) -> String {
        let base = self.daemon_base_url.trim().trim_end_matches('/');
        format!("{base}/health")
    }
}

/// One of the eight ideas of sense returned by `aessence_conceptd` (`000..111`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IdeaStatus {
    pub code: u8,
    pub copula: String,
    #[serde(default)]
    pub notation: String,
    #[serde(default)]
    pub dominion: String,
    pub interpreter_decides: bool,
    pub outcome: String,
    #[serde(default)]
    pub score: f64,
    #[serde(default)]
    pub evidence: String,
}

/// Real workspace context sent with `/v1/aessence/eval`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnEvalContext {
    pub workspace_facts: Vec<String>,
    pub drift_files: Vec<String>,
    pub recent_errors: Vec<String>,
}

/// Exact refusal metadata from Aessence's `AnalyticScope::lookup` (`ScopeGap`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeGapInfo {
    pub reason: String,
    pub question: String,
    pub role: String,
}

/// One placement entry from `Session::slice` / `ScopeBasis::plan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeSlicePlacement {
    pub question: String,
    pub alternatives: Vec<Vec<String>>,
}

/// Summary returned by `aessence_conceptd` `POST /v1/aessence/slice`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeSliceSummary {
    pub settled: bool,
    pub minimum_entries: usize,
    #[serde(default)]
    pub static_basis_clauses: usize,
    #[serde(default)]
    pub placements: Vec<ScopeSlicePlacement>,
    #[serde(default)]
    pub scope_gap: Option<ScopeGapInfo>,
}

/// Structured response returned by `aessence_conceptd` `POST /v1/aessence/eval`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConceptEvalResponse {
    pub domain: String,
    pub verdict: String,
    pub probs: [f64; 4],
    pub clash_prob: f64,
    pub clarify_atom: Option<usize>,
    pub should_escalate: bool,
    #[serde(default)]
    pub ideas_8: Vec<IdeaStatus>,
    #[serde(default)]
    pub scope_gap: Option<ScopeGapInfo>,
}

/// Structured verdict returned by `aessence_conceptd` `POST /v1/aessence/verify_tool`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolVerifyVerdict {
    pub allow: bool,
    #[serde(default)]
    pub blocking_ideas: Vec<String>,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub counterexample: Option<String>,
    #[serde(default)]
    pub advisory: Option<String>,
    #[serde(default)]
    pub scope_gap: Option<ScopeGapInfo>,
    #[serde(default)]
    pub ideas_8: Vec<IdeaStatus>,
}

/// Returns `true` for read tools whose settled results can be incorporated into `$observed`.
pub fn is_read_observation_tool(tool: &str) -> bool {
    let l = tool.to_ascii_lowercase();
    matches!(l.as_str(), "fs_read" | "read_file" | "view_file" | "read")
}

/// Extract a target file path from common tool call JSON argument keys.
pub fn extract_tool_target_path(args: &serde_json::Value) -> Option<String> {
    for key in ["path", "Path", "file_path", "target_file", "AbsolutePath", "TargetFile"] {
        if let Some(p) = args.get(key).and_then(serde_json::Value::as_str) {
            let trimmed = p.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Returns `true` for mutating/side-effecting tool names checked by the closed-loop 8-idea gate.
pub fn is_mutating_tool(tool: &str) -> bool {
    let l = tool.to_ascii_lowercase();
    matches!(
        l.as_str(),
        "write_file"
            | "edit_file"
            | "patch_file"
            | "apply_patch"
            | "delete_file"
            | "host_shell"
            | "shell"
            | "bash"
            | "run_command"
            | "execute"
            | "git_commit"
            | "git_push"
    ) || l.contains("write")
        || l.contains("edit")
        || l.contains("delete")
        || l.contains("shell")
}

/// Host-side deterministic routing decision derived from a [`ConceptEvalResponse`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ConceptRouteDecision {
    LocalAnswer {
        domain: String,
        verdict: String,
        confidence: f64,
    },
    Clarify {
        domain: String,
        atom_index: usize,
        reason: String,
    },
    EscalateToTeacher {
        domain: String,
        reason: String,
    },
}

/// Apply `g0verm3nt`'s immutable epistemic routing gate to a conceptual daemon evaluation.
///
/// Contradictions (`distinction` or high `clash_prob`) are never averaged away locally:
/// they always escalate. `outstanding` verdicts with an info-gain target request targeted
/// clarification instead of guessing.
pub fn route_concept_reply(
    eval: &ConceptEvalResponse,
    min_confidence: f64,
    clash_threshold: f64,
) -> ConceptRouteDecision {
    let max_prob = eval
        .probs
        .iter()
        .copied()
        .filter(|v| v.is_finite())
        .fold(0.0f64, f64::max);

    if eval.verdict == "distinction" || eval.clash_prob >= clash_threshold {
        return ConceptRouteDecision::EscalateToTeacher {
            domain: eval.domain.clone(),
            reason: format!(
                "clash detected (verdict={}, clash_prob={:.3} >= {clash_threshold:.3})",
                eval.verdict, eval.clash_prob
            ),
        };
    }

    if eval.verdict == "outstanding"
        && let Some(atom_index) = eval.clarify_atom
    {
        return ConceptRouteDecision::Clarify {
            domain: eval.domain.clone(),
            atom_index,
            reason: format!("outstanding evidence; highest info-gain atom is {atom_index}"),
        };
    }

    if eval.should_escalate || eval.verdict == "outstanding" || max_prob < min_confidence {
        return ConceptRouteDecision::EscalateToTeacher {
            domain: eval.domain.clone(),
            reason: format!(
                "insufficient confidence (verdict={}, max_prob={max_prob:.3}, min={min_confidence:.3})",
                eval.verdict
            ),
        };
    }

    ConceptRouteDecision::LocalAnswer {
        domain: eval.domain.clone(),
        verdict: eval.verdict.clone(),
        confidence: max_prob,
    }
}

/// Sanitized, taint-verified exchange record emitted for `aessence_conceptd sleep`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedExperience {
    pub seq: u64,
    pub taint: TaintLevel,
    pub user_text: String,
    pub assistant_text: String,
    pub outcome: TurnOutcome,
    pub timestamp_ms: u64,
    pub blake3_hex: String,
}

/// Counters explaining every accepted and quarantined/rejected exchange during filtering.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperienceFilterStats {
    pub total: usize,
    pub accepted: usize,
    pub quarantined_taint: usize,
    pub quarantined_external_source: usize,
    pub rejected_incomplete_outcome: usize,
    pub rejected_tool_error: usize,
    pub rejected_empty: usize,
}

/// Filter `StreamExchange` records for safe wake-sleep consolidation (Guardrail #1).
///
/// Only `Completed` exchanges with `taint <= TaintLevel::LocalRepo`, non-external
/// input sources, zero `ToolResult::is_error` flags, zero untrusted tool results,
/// and non-empty assistant text are allowed through.
pub fn extract_verified_experiences(
    exchanges: &[StreamExchange],
) -> (Vec<VerifiedExperience>, ExperienceFilterStats) {
    let mut kept = Vec::new();
    let mut stats = ExperienceFilterStats {
        total: exchanges.len(),
        ..Default::default()
    };

    for ex in exchanges {
        if ex.taint > TaintLevel::LocalRepo {
            stats.quarantined_taint += 1;
            continue;
        }
        if matches!(ex.source, InputSource::ExternalEvent { .. }) {
            stats.quarantined_external_source += 1;
            continue;
        }
        if ex.outcome != TurnOutcome::Completed {
            stats.rejected_incomplete_outcome += 1;
            continue;
        }

        let mut has_untrusted_tool = false;
        let mut has_tool_error = false;
        let mut text_parts = Vec::new();

        for step in &ex.steps {
            for tr in &step.tool_results {
                if tr.taint > TaintLevel::LocalRepo {
                    has_untrusted_tool = true;
                }
                if tr.is_error {
                    has_tool_error = true;
                }
            }
            for block in &step.blocks {
                if let ContentBlock::Text { text } = block {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        text_parts.push(trimmed);
                    }
                }
            }
        }

        if has_untrusted_tool {
            stats.quarantined_taint += 1;
            continue;
        }
        if has_tool_error {
            stats.rejected_tool_error += 1;
            continue;
        }
        if text_parts.is_empty() {
            stats.rejected_empty += 1;
            continue;
        }

        let assistant_text = text_parts.join("\n");
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"AGD_AESSENCE_EXP_V1\0");
        hasher.update(&ex.seq.to_le_bytes());
        hasher.update(ex.user_text.as_bytes());
        hasher.update(b"\0");
        hasher.update(assistant_text.as_bytes());
        let blake3_hex = hasher.finalize().to_hex().to_string();

        stats.accepted += 1;
        kept.push(VerifiedExperience {
            seq: ex.seq,
            taint: ex.taint,
            user_text: ex.user_text.clone(),
            assistant_text,
            outcome: ex.outcome.clone(),
            timestamp_ms: ex.timestamp_ms,
            blake3_hex,
        });
    }

    (kept, stats)
}

/// Write verified experience records as newline-delimited JSON ready for `aessence_conceptd sleep`.
pub fn write_verified_experiences_jsonl(
    path: impl AsRef<Path>,
    experiences: &[VerifiedExperience],
) -> std::io::Result<()> {
    let path = path.as_ref();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    for exp in experiences {
        let line = serde_json::to_string(exp)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        writeln!(file, "{line}")?;
    }
    file.flush()
}

/// Format a compact pre-turn grounding notice for `agathodaemond`'s `pre_turn_parts`.
pub fn format_pre_turn_grounding(
    eval: &ConceptEvalResponse,
    decision: &ConceptRouteDecision,
) -> String {
    let conf = eval
        .probs
        .iter()
        .copied()
        .filter(|v| v.is_finite())
        .fold(0.0f64, f64::max);
    let action = match decision {
        ConceptRouteDecision::LocalAnswer { verdict, .. } => {
            format!("proceed_local(verdict={verdict})")
        }
        ConceptRouteDecision::Clarify { atom_index, reason, .. } => {
            format!("clarify(atom={atom_index}: {reason})")
        }
        ConceptRouteDecision::EscalateToTeacher { reason, .. } => {
            format!("escalate({reason})")
        }
    };
    let mut ideas_summary = Vec::new();
    for iv in &eval.ideas_8 {
        let active = match iv.code {
            1 | 4 | 6 => iv.outcome == "yes" || iv.outcome == "distinction",
            5 | 7 => iv.outcome == "no" || iv.outcome == "outstanding",
            3 => iv.score >= 0.45,
            _ => false,
        };
        if active {
            let mode = if iv.interpreter_decides { "apriori" } else { "aposteriori" };
            ideas_summary.push(format!("{}={}[{mode}]", iv.copula, iv.outcome));
        }
    }
    let ideas_attr = if ideas_summary.is_empty() {
        "all_8_clear".to_string()
    } else {
        ideas_summary.join(";")
    };
    let gap_attr = match &eval.scope_gap {
        Some(g) => format!(" scope_gap=\"{}({}:{})\"", g.reason, g.role, g.question),
        None => String::new(),
    };
    format!(
        "<aessence_concept_grounding domain=\"{}\" verdict=\"{}\" conf=\"{conf:.3}\" clash=\"{:.3}\" ideas=\"{ideas_attr}\"{gap_attr} action=\"{action}\" />",
        eval.domain, eval.verdict, eval.clash_prob
    )
}

fn parse_http_host_port(base_url: &str) -> Option<(String, String)> {
    let rest = base_url.trim().strip_prefix("http://")?;
    let (host_port, raw_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].trim_end_matches('/')),
        None => (rest, ""),
    };
    if host_port.is_empty() {
        return None;
    }
    let host_port = if host_port.contains(':') {
        host_port.to_string()
    } else {
        format!("{host_port}:80")
    };
    let base_path = raw_path.strip_suffix("/v1").unwrap_or(raw_path).to_string();
    Some((host_port, base_path))
}

/// Fail-open async loopback call to `aessence_conceptd` `POST /v1/aessence/eval`.
pub async fn eval_turn_async(
    cfg: &ConceptBridgeConfig,
    user_text: &str,
    timeout_ms: u64,
) -> Option<ConceptEvalResponse> {
    eval_turn_with_context_async(cfg, user_text, &TurnEvalContext::default(), timeout_ms).await
}

/// Fail-open async loopback call to `aessence_conceptd` `POST /v1/aessence/eval` with real
/// workspace facts, drifted file paths, and recent errors for full 8-idea grounding.
pub async fn eval_turn_with_context_async(
    cfg: &ConceptBridgeConfig,
    user_text: &str,
    ctx: &TurnEvalContext,
    timeout_ms: u64,
) -> Option<ConceptEvalResponse> {
    let (host_port, base_path) = parse_http_host_port(&cfg.daemon_base_url)?;
    let body = serde_json::json!({
        "query": user_text,
        "workspace_facts": ctx.workspace_facts,
        "drift_files": ctx.drift_files,
        "recent_errors": ctx.recent_errors,
    })
    .to_string();
    let req = format!(
        "POST {base_path}/v1/aessence/eval HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let timeout = Duration::from_millis(timeout_ms.max(50));
    let fut = async {
        let mut stream = TcpStream::connect(&host_port).await.ok()?;
        stream.write_all(req.as_bytes()).await.ok()?;
        stream.flush().await.ok()?;
        let mut raw = Vec::with_capacity(2048);
        stream.read_to_end(&mut raw).await.ok()?;
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
        let hdr = std::str::from_utf8(&raw[..split]).ok()?;
        let status: u16 = hdr
            .lines()
            .next()?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()?;
        if !(200..300).contains(&status) {
            return None;
        }
        serde_json::from_slice::<ConceptEvalResponse>(&raw[split + 4..]).ok()
    };
    match tokio::time::timeout(timeout, fut).await {
        Ok(res) => res,
        Err(_) => {
            tracing::debug!(url = %cfg.daemon_base_url, "aessence_conceptd eval timed out");
            None
        }
    }
}

/// Fail-open closed-loop call to `aessence_conceptd` `POST /v1/aessence/verify_tool`.
pub async fn verify_tool_call_async(
    cfg: &ConceptBridgeConfig,
    tool_name: &str,
    arguments: &serde_json::Value,
    taint: TaintLevel,
    drift_files: &[String],
    timeout_ms: u64,
) -> Option<ToolVerifyVerdict> {
    let (host_port, base_path) = parse_http_host_port(&cfg.daemon_base_url)?;
    let taint_str = match taint {
        TaintLevel::TrustedUser => "trusted_user",
        TaintLevel::LocalRepo => "local_repo",
        TaintLevel::UntrustedExternal => "untrusted_external",
    };
    let body = serde_json::json!({
        "tool": tool_name,
        "arguments": arguments,
        "taint": taint_str,
        "drift_files": drift_files,
        "recent_errors": [],
    })
    .to_string();
    let req = format!(
        "POST {base_path}/v1/aessence/verify_tool HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let timeout = Duration::from_millis(timeout_ms.max(50));
    let fut = async {
        let mut stream = TcpStream::connect(&host_port).await.ok()?;
        stream.write_all(req.as_bytes()).await.ok()?;
        stream.flush().await.ok()?;
        let mut raw = Vec::with_capacity(2048);
        stream.read_to_end(&mut raw).await.ok()?;
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
        let hdr = std::str::from_utf8(&raw[..split]).ok()?;
        let status: u16 = hdr
            .lines()
            .next()?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()?;
        if !(200..300).contains(&status) {
            return None;
        }
        serde_json::from_slice::<ToolVerifyVerdict>(&raw[split + 4..]).ok()
    };
    match tokio::time::timeout(timeout, fut).await {
        Ok(res) => res,
        Err(_) => {
            tracing::debug!(url = %cfg.daemon_base_url, tool = tool_name, "aessence_conceptd verify_tool timed out");
            None
        }
    }
}

/// Fail-open call to `aessence_conceptd` `POST /v1/aessence/incorporate`.
///
/// Client-side enforces Guardrail #1 too: `UntrustedExternal` observations are never sent.
pub async fn incorporate_observation_async(
    cfg: &ConceptBridgeConfig,
    kind: &str,
    targets: &[String],
    taint: TaintLevel,
    timeout_ms: u64,
) -> Option<bool> {
    if taint > TaintLevel::LocalRepo || targets.is_empty() {
        return Some(false);
    }
    let (host_port, base_path) = parse_http_host_port(&cfg.daemon_base_url)?;
    let taint_str = match taint {
        TaintLevel::TrustedUser => "trusted_user",
        TaintLevel::LocalRepo => "local_repo",
        TaintLevel::UntrustedExternal => return Some(false),
    };
    let body = serde_json::json!({
        "kind": kind,
        "targets": targets,
        "taint": taint_str,
    })
    .to_string();
    let req = format!(
        "POST {base_path}/v1/aessence/incorporate HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let timeout = Duration::from_millis(timeout_ms.max(50));
    let fut = async {
        let mut stream = TcpStream::connect(&host_port).await.ok()?;
        stream.write_all(req.as_bytes()).await.ok()?;
        stream.flush().await.ok()?;
        let mut raw = Vec::with_capacity(512);
        stream.read_to_end(&mut raw).await.ok()?;
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
        let hdr = std::str::from_utf8(&raw[..split]).ok()?;
        let status: u16 = hdr.lines().next()?.split_whitespace().nth(1)?.parse().ok()?;
        Some((200..300).contains(&status))
    };
    tokio::time::timeout(timeout, fut).await.ok().flatten()
}

/// Fail-open call to `aessence_conceptd` `POST /v1/aessence/slice` (`Session::slice` + `ScopeBasis`).
pub async fn slice_scope_async(
    cfg: &ConceptBridgeConfig,
    target: Option<&str>,
    command: Option<&str>,
    timeout_ms: u64,
) -> Option<ScopeSliceSummary> {
    let (host_port, base_path) = parse_http_host_port(&cfg.daemon_base_url)?;
    let body = serde_json::json!({
        "target": target,
        "command": command,
    })
    .to_string();
    let req = format!(
        "POST {base_path}/v1/aessence/slice HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let timeout = Duration::from_millis(timeout_ms.max(50));
    let fut = async {
        let mut stream = TcpStream::connect(&host_port).await.ok()?;
        stream.write_all(req.as_bytes()).await.ok()?;
        stream.flush().await.ok()?;
        let mut raw = Vec::with_capacity(2048);
        stream.read_to_end(&mut raw).await.ok()?;
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
        let hdr = std::str::from_utf8(&raw[..split]).ok()?;
        let status: u16 = hdr.lines().next()?.split_whitespace().nth(1)?.parse().ok()?;
        if !(200..300).contains(&status) {
            return None;
        }
        serde_json::from_slice::<ScopeSliceSummary>(&raw[split + 4..]).ok()
    };
    tokio::time::timeout(timeout, fut).await.ok().flatten()
}

/// Build a native [`HookEntry`] for `HookEvent::Sleep` invoking `aessence_conceptd sleep`.
///
/// Sets `max_taint: TaintLevel::LocalRepo` so `HookRunner` itself also blocks
/// `UntrustedExternal` sessions, and `fail_closed: false` so background sleep
/// consolidation can never brick an interactive session.
pub fn sleep_consolidation_hook_entry(
    conceptd_bin: impl AsRef<Path>,
    mirror_path: impl AsRef<Path>,
    state_dir: impl AsRef<Path>,
    daemon_url: impl Into<String>,
) -> HookEntry {
    HookEntry {
        name: "aessence_concept_sleep".to_string(),
        event: HookEvent::Sleep,
        command: vec![
            conceptd_bin.as_ref().display().to_string(),
            "sleep".to_string(),
            "--mirror".to_string(),
            mirror_path.as_ref().display().to_string(),
            "--state-dir".to_string(),
            state_dir.as_ref().display().to_string(),
            "--daemon-url".to_string(),
            daemon_url.into(),
        ],
        timeout_ms: 60_000,
        max_stdout_bytes: 64 * 1024,
        max_taint: TaintLevel::LocalRepo,
        fail_closed: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_core::schema::{AssistantStep, ModelId, ProviderId, ToolResult};
    use agd_providers::{GenerateOptions, ProviderDialect};
    use crate::hooks::HooksConfig;

    fn mk_exchange(
        seq: u64,
        source: InputSource,
        taint: TaintLevel,
        outcome: TurnOutcome,
        text: &str,
        tool_results: Vec<ToolResult>,
    ) -> StreamExchange {
        StreamExchange {
            node: None,
            seq,
            source,
            user_text: format!("user query {seq}"),
            pre_turn_context: None,
            images: Vec::new(),
            taint,
            steps: vec![AssistantStep {
                model: ModelId::new(ProviderId::Local, "aessence-belnap-moe"),
                blocks: if text.is_empty() {
                    Vec::new()
                } else {
                    vec![ContentBlock::Text {
                        text: text.to_string(),
                    }]
                },
                tool_results,
                post_tool_notices: Vec::new(),
            }],
            outcome,
            timestamp_ms: 1_000 + seq,
        }
    }

    #[test]
    fn extract_verified_experiences_quarantines_tainted_and_failed_turns() {
        let exchanges = vec![
            mk_exchange(
                1,
                InputSource::InteractiveUser,
                TaintLevel::TrustedUser,
                TurnOutcome::Completed,
                "verdict=yes",
                Vec::new(),
            ),
            mk_exchange(
                2,
                InputSource::InteractiveUser,
                TaintLevel::LocalRepo,
                TurnOutcome::Completed,
                "verdict=no",
                vec![ToolResult {
                    tool_call_id: "c1".into(),
                    content: "ok".into(),
                    is_error: false,
                    taint: TaintLevel::LocalRepo,
                }],
            ),
            mk_exchange(
                3,
                InputSource::InteractiveUser,
                TaintLevel::UntrustedExternal,
                TurnOutcome::Completed,
                "poisoned",
                Vec::new(),
            ),
            mk_exchange(
                4,
                InputSource::ExternalEvent {
                    tag: "webhook".into(),
                },
                TaintLevel::LocalRepo,
                TurnOutcome::Completed,
                "injected",
                Vec::new(),
            ),
            mk_exchange(
                5,
                InputSource::InteractiveUser,
                TaintLevel::TrustedUser,
                TurnOutcome::BlockedByStop {
                    reason: "policy".into(),
                },
                "blocked",
                Vec::new(),
            ),
            mk_exchange(
                6,
                InputSource::InteractiveUser,
                TaintLevel::TrustedUser,
                TurnOutcome::Completed,
                "tool boom",
                vec![ToolResult {
                    tool_call_id: "c2".into(),
                    content: "err".into(),
                    is_error: true,
                    taint: TaintLevel::LocalRepo,
                }],
            ),
            mk_exchange(
                7,
                InputSource::InteractiveUser,
                TaintLevel::LocalRepo,
                TurnOutcome::Completed,
                "tainted tool output",
                vec![ToolResult {
                    tool_call_id: "c3".into(),
                    content: "external".into(),
                    is_error: false,
                    taint: TaintLevel::UntrustedExternal,
                }],
            ),
        ];

        let (kept, stats) = extract_verified_experiences(&exchanges);
        assert_eq!(stats.total, 7);
        assert_eq!(stats.accepted, 2);
        assert_eq!(stats.quarantined_taint, 2);
        assert_eq!(stats.quarantined_external_source, 1);
        assert_eq!(stats.rejected_incomplete_outcome, 1);
        assert_eq!(stats.rejected_tool_error, 1);
        assert_eq!(kept[0].seq, 1);
        assert_eq!(kept[1].seq, 2);
        assert_eq!(kept[0].blake3_hex.len(), 64);

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("verified.jsonl");
        write_verified_experiences_jsonl(&out, &kept).unwrap();
        let lines: Vec<String> = fs::read_to_string(&out)
            .unwrap()
            .lines()
            .map(ToOwned::to_owned)
            .collect();
        assert_eq!(lines.len(), 2);
        let parsed: VerifiedExperience = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(parsed.blake3_hex, kept[0].blake3_hex);
    }

    #[test]
    fn route_concept_reply_handles_all_four_belnap_states() {
        let yes = ConceptEvalResponse {
            domain: "boolean_macro".into(),
            verdict: "yes".into(),
            probs: [0.94, 0.03, 0.02, 0.01],
            clash_prob: 0.01,
            clarify_atom: None,
            should_escalate: false,
            ideas_8: Vec::new(),
            scope_gap: None,
        };
        assert_eq!(
            route_concept_reply(&yes, 0.70, 0.35),
            ConceptRouteDecision::LocalAnswer {
                domain: "boolean_macro".into(),
                verdict: "yes".into(),
                confidence: 0.94,
            }
        );

        let outstanding = ConceptEvalResponse {
            domain: "epistemic_4val".into(),
            verdict: "outstanding".into(),
            probs: [0.10, 0.10, 0.75, 0.05],
            clash_prob: 0.05,
            clarify_atom: Some(2),
            should_escalate: true,
            ideas_8: Vec::new(),
            scope_gap: None,
        };
        assert!(matches!(
            route_concept_reply(&outstanding, 0.70, 0.35),
            ConceptRouteDecision::Clarify { atom_index: 2, .. }
        ));

        let clash = ConceptEvalResponse {
            domain: "epistemic_4val".into(),
            verdict: "distinction".into(),
            probs: [0.10, 0.05, 0.05, 0.80],
            clash_prob: 0.80,
            clarify_atom: None,
            should_escalate: true,
            ideas_8: Vec::new(),
            scope_gap: None,
        };
        assert!(matches!(
            route_concept_reply(&clash, 0.70, 0.35),
            ConceptRouteDecision::EscalateToTeacher { .. }
        ));

        let low_conf = ConceptEvalResponse {
            domain: "belief_revision".into(),
            verdict: "no".into(),
            probs: [0.35, 0.45, 0.10, 0.10],
            clash_prob: 0.10,
            clarify_atom: None,
            should_escalate: false,
            ideas_8: Vec::new(),
            scope_gap: None,
        };
        assert!(matches!(
            route_concept_reply(&low_conf, 0.70, 0.35),
            ConceptRouteDecision::EscalateToTeacher { .. }
        ));
    }

    #[test]
    fn sleep_hook_entry_roundtrips_through_hooks_toml() {
        let entry = sleep_consolidation_hook_entry(
            "/usr/local/bin/aessence_conceptd",
            "/var/lib/agd/mirror.jsonl",
            "/var/lib/aessence",
            "http://127.0.0.1:8085",
        );
        assert_eq!(entry.event, HookEvent::Sleep);
        assert_eq!(entry.max_taint, TaintLevel::LocalRepo);
        assert!(!entry.fail_closed);

        let cfg = HooksConfig {
            hooks: vec![entry.clone()],
            ..Default::default()
        };
        let encoded = toml::to_string(&cfg).unwrap();
        let decoded = HooksConfig::from_toml_str(&encoded).unwrap();
        assert_eq!(decoded.hooks.len(), 1);
        assert_eq!(decoded.hooks[0], entry);
    }

    #[test]
    fn local_chat_completions_config_targets_aessence_conceptd_endpoint() {
        let bridge = ConceptBridgeConfig {
            daemon_base_url: "http://127.0.0.1:8085".into(),
            ..Default::default()
        };
        let dialect = agd_providers::ChatCompletionsDialect::new(bridge.local_chat_completions_config());
        let plan = agd_core::resolve::PromptPlan {
            tools: Vec::new(),
            system_blocks: Vec::new(),
            messages: vec![agd_core::wire::WireMessage::new(
                agd_core::schema::MessageRole::User,
                vec![ContentBlock::Text {
                    text: "Check clash".into(),
                }],
            )],
            estimated_tokens: 4,
            effective_taint: TaintLevel::TrustedUser,
            rebase_trigger: agd_core::resolve::RebaseTrigger::None,
            manifest: String::new(),
            bp1_active: false,
            bp2_active: false,
            bp3_message_index: None,
        };
        let req = dialect
            .build_request("aessence-belnap-moe", &plan, &GenerateOptions::default())
            .unwrap();
        assert_eq!(req.url, "http://127.0.0.1:8085/v1/chat/completions");
    }

    #[tokio::test]
    async fn eval_turn_async_roundtrips_and_fails_open_when_offline() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await.unwrap();
            let body = r#"{"domain":"epistemic_4val","verdict":"distinction","probs":[0.05,0.05,0.05,0.85],"clash_prob":0.85,"clarify_atom":null,"should_escalate":true}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
        });

        let cfg = ConceptBridgeConfig {
            daemon_base_url: format!("http://{addr}"),
            ..Default::default()
        };
        let eval = eval_turn_async(&cfg, "Check contradiction clash", 1_000)
            .await
            .expect("mock conceptd eval must succeed");
        srv.await.unwrap();
        assert_eq!(eval.verdict, "distinction");
        let decision = route_concept_reply(&eval, cfg.min_confidence, cfg.clash_threshold);
        assert!(matches!(decision, ConceptRouteDecision::EscalateToTeacher { .. }));
        let tag = format_pre_turn_grounding(&eval, &decision);
        assert!(tag.contains("aessence_concept_grounding"));
        assert!(tag.contains("clash=\"0.850\""));

        // Closed port must fail open (return None).
        let dead_cfg = ConceptBridgeConfig {
            daemon_base_url: "http://127.0.0.1:1".into(),
            ..Default::default()
        };
        assert!(eval_turn_async(&dead_cfg, "hi", 200).await.is_none());
    }

    #[tokio::test]
    async fn verify_tool_call_async_blocks_on_hard_gate_and_fails_open() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await.unwrap();
            let body = r#"{"allow":false,"blocking_ideas":["discontinues-from"],"reason":"drifted file","counterexample":"drifted=src/lib.rs","advisory":null,"ideas_8":[]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
        });
        let cfg = ConceptBridgeConfig {
            daemon_base_url: format!("http://{addr}"),
            ..Default::default()
        };
        let v = verify_tool_call_async(
            &cfg,
            "edit_file",
            &serde_json::json!({"Path": "src/lib.rs"}),
            TaintLevel::LocalRepo,
            &["src/lib.rs".into()],
            1_000,
        )
        .await
        .expect("mock verify_tool must respond");
        srv.await.unwrap();
        assert!(!v.allow);
        assert!(v.blocking_ideas.iter().any(|s| s == "discontinues-from"));

        // Closed port fails open.
        let dead = ConceptBridgeConfig {
            daemon_base_url: "http://127.0.0.1:1".into(),
            ..Default::default()
        };
        assert!(
            verify_tool_call_async(
                &dead,
                "edit_file",
                &serde_json::json!({}),
                TaintLevel::LocalRepo,
                &[],
                200,
            )
            .await
            .is_none()
        );
    }

    #[tokio::test]
    async fn incorporate_blocks_untrusted_and_slice_roundtrips() {
        let dead = ConceptBridgeConfig {
            daemon_base_url: "http://127.0.0.1:1".into(),
            ..Default::default()
        };
        // Client-side refuses UntrustedExternal immediately without even connecting.
        assert_eq!(
            incorporate_observation_async(
                &dead,
                "observed",
                &["evil.rs".into()],
                TaintLevel::UntrustedExternal,
                200,
            )
            .await,
            Some(false)
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await.unwrap();
            let body = r#"{"settled":true,"minimum_entries":2,"static_basis_clauses":2,"placements":[{"question":"file_readme_md ... observed","alternatives":[["observed"]]}],"scope_gap":null}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
        });
        let cfg = ConceptBridgeConfig {
            daemon_base_url: format!("http://{addr}"),
            ..Default::default()
        };
        let slice = slice_scope_async(&cfg, Some("README.md"), None, 1_000)
            .await
            .expect("mock slice must succeed");
        srv.await.unwrap();
        assert!(slice.settled);
        assert_eq!(slice.minimum_entries, 2);
        assert_eq!(slice.placements.len(), 1);
    }
}
