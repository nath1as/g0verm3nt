//! GitHub App webhook HMAC-SHA256 verification, payload parsing, deduplication, and PR proposal formatting.

use std::collections::BTreeMap;
use std::sync::Mutex;

use ring::hmac;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::jobs::{JobRecord, RepairJobRequest};

/// Computes `"sha256=<64-lowercase-hex>"` over `body` using `ring::hmac::HMAC_SHA256`.
pub fn compute_github_hmac_sha256(secret: &[u8], body: &[u8]) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
    let tag = hmac::sign(&key, body);
    let mut out = String::with_capacity(7 + 64);
    out.push_str("sha256=");
    for b in tag.as_ref() {
        out.push(hex_nibble(b >> 4));
        out.push(hex_nibble(b & 0x0f));
    }
    out
}

fn hex_nibble(n: u8) -> char {
    match n {
        0..=9 => (b'0' + n) as char,
        10..=15 => (b'a' + (n - 10)) as char,
        _ => unreachable!(),
    }
}

fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    let bytes = hex.as_bytes();
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = from_hex_byte(bytes[i * 2])?;
        let lo = from_hex_byte(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn from_hex_byte(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Constant-time verification of GitHub's `X-Hub-Signature-256` header (`sha256=<64-hex>`).
/// Strictly rejects missing, malformed, or wrong-length prefixes/digests.
pub fn verify_github_signature(secret: &[u8], body: &[u8], sig_header: &str) -> bool {
    let Some(hex_part) = sig_header.strip_prefix("sha256=") else {
        return false;
    };
    let Some(tag_bytes) = decode_hex_32(hex_part) else {
        return false;
    };
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
    hmac::verify(&key, body, &tag_bytes).is_ok()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitHubCiEvent {
    pub event_type: String,
    pub installation_id: u64,
    pub repo: String,
    pub branch: String,
    pub head_sha: String,
    pub workflow_id: u64,
    pub conclusion: String,
    pub tenant_id: String,
    #[serde(default)]
    pub repair_bundle: Option<RepairJobRequest>,
    #[serde(default)]
    pub sync: bool,
}

fn sanitize_owner_tenant(owner: &str) -> String {
    let mut s: String = owner
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    if s.is_empty() {
        s.push_str("gh-tenant");
    }
    s
}

/// Parses GitHub `check_suite` or `workflow_run` webhook JSON payloads.
pub fn parse_github_ci_event(event_type: &str, body: &[u8]) -> Result<GitHubCiEvent, String> {
    let v: Value =
        serde_json::from_slice(body).map_err(|e| format!("invalid webhook JSON: {e}"))?;

    let installation_id = v
        .pointer("/installation/id")
        .and_then(|x| x.as_u64())
        .or_else(|| v.get("installation_id").and_then(|x| x.as_u64()))
        .unwrap_or(0);

    let repo = v
        .pointer("/repository/full_name")
        .and_then(|x| x.as_str())
        .or_else(|| v.pointer("/repository/name").and_then(|x| x.as_str()))
        .or_else(|| v.get("repo").and_then(|x| x.as_str()))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing repository.full_name".to_string())?
        .to_string();

    let (branch, head_sha, workflow_id, conclusion) = match event_type {
        "check_suite" => {
            let cs = v
                .get("check_suite")
                .ok_or_else(|| "missing check_suite object".to_string())?;
            let branch = cs
                .get("head_branch")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("main")
                .to_string();
            let head_sha = cs
                .get("head_sha")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "missing check_suite.head_sha".to_string())?
                .to_string();
            let workflow_id = cs
                .get("id")
                .and_then(|x| x.as_u64())
                .or_else(|| v.get("workflow_id").and_then(|x| x.as_u64()))
                .unwrap_or(0);
            let conclusion = cs
                .get("conclusion")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            (branch, head_sha, workflow_id, conclusion)
        }
        "workflow_run" => {
            let wr = v
                .get("workflow_run")
                .ok_or_else(|| "missing workflow_run object".to_string())?;
            let branch = wr
                .get("head_branch")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("main")
                .to_string();
            let head_sha = wr
                .get("head_sha")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "missing workflow_run.head_sha".to_string())?
                .to_string();
            let workflow_id = wr
                .get("workflow_id")
                .and_then(|x| x.as_u64())
                .or_else(|| wr.get("id").and_then(|x| x.as_u64()))
                .or_else(|| v.get("workflow_id").and_then(|x| x.as_u64()))
                .unwrap_or(0);
            let conclusion = wr
                .get("conclusion")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            (branch, head_sha, workflow_id, conclusion)
        }
        other => return Err(format!("unsupported GitHub event type: {other}")),
    };

    let tenant_id = if let Some(explicit) = v
        .get("tenant_id")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
    {
        explicit.to_string()
    } else if let Some(owner) = v
        .pointer("/repository/owner/login")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
    {
        sanitize_owner_tenant(owner)
    } else {
        format!("gh-inst-{installation_id}")
    };

    let repair_bundle = match v.get("repair_bundle") {
        Some(val) if !val.is_null() => Some(
            serde_json::from_value::<RepairJobRequest>(val.clone())
                .map_err(|e| format!("invalid repair_bundle: {e}"))?,
        ),
        _ => None,
    };

    let sync = v.get("sync").and_then(|x| x.as_bool()).unwrap_or(false);

    Ok(GitHubCiEvent {
        event_type: event_type.to_string(),
        installation_id,
        repo,
        branch,
        head_sha,
        workflow_id,
        conclusion,
        tenant_id,
        repair_bundle,
        sync,
    })
}

/// Thread-safe deduplicator keyed on `<installation_id>:<repo>:<head_sha>:<workflow_id>`.
#[derive(Debug, Default)]
pub struct WebhookDeduper {
    seen: Mutex<BTreeMap<String, String>>,
}

impl WebhookDeduper {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn key(installation_id: u64, repo: &str, head_sha: &str, workflow_id: u64) -> String {
        format!("{installation_id}:{repo}:{head_sha}:{workflow_id}")
    }

    pub fn key_for_event(event: &GitHubCiEvent) -> String {
        Self::key(
            event.installation_id,
            &event.repo,
            &event.head_sha,
            event.workflow_id,
        )
    }

    pub fn get(&self, key: &str) -> Option<String> {
        self.seen.lock().unwrap().get(key).cloned()
    }

    /// Inserts `job_id` for `key` if absent, returning `Err(existing_job_id)` on duplicate.
    pub fn insert_if_absent(&self, key: &str, job_id: &str) -> Result<(), String> {
        let mut guard = self.seen.lock().unwrap();
        if let Some(existing) = guard.get(key) {
            return Err(existing.clone());
        }
        guard.insert(key.to_string(), job_id.to_string());
        Ok(())
    }

    pub fn remove(&self, key: &str) -> Option<String> {
        self.seen.lock().unwrap().remove(key)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PrProposal {
    pub branch: String,
    pub title: String,
    pub comment_markdown: String,
    pub receipt_hash: String,
}

/// Formats a PR branch, title, and diagnostic/receipt comment ONLY when the job passed
/// and carries a verified BLAKE3 `CegarReceipt`. Never proposes a PR on failure or `budget_exhausted`.
pub fn format_pr_plan(event: &GitHubCiEvent, job: &JobRecord) -> Option<PrProposal> {
    if job.status != "passed" {
        return None;
    }
    let receipt = job.cegar_receipt.as_ref()?;
    if !receipt.passed || !receipt.verify_hash() {
        return None;
    }

    let short_sha: String = event.head_sha.chars().take(8).collect();
    let branch = format!("xenosynthesis/fix-{short_sha}");
    let title = format!(
        "fix(ci): autonomous repair for {} ({short_sha})",
        event.repo
    );

    let repair_route = if receipt.zero_token_rescued {
        "zero_token"
    } else if receipt.truncation_escalations > 0 {
        "truncation_escalated"
    } else {
        "cegar_patch"
    };

    let error_fingerprint = receipt
        .last_error_fingerprint
        .as_deref()
        .unwrap_or("none");

    let comment_markdown = format!(
        "### xenosynthesis Verified CI Repair\n\n\
         - **Repository:** `{}` (`{}`)\n\
         - **Failure Signature (`error_fingerprint`):** `{}`\n\
         - **Repair Route:** `{}`\n\
         - **Tokens:** `{}`\n\
         - **Wall Time (`wall_ms`):** `{}` ms\n\
         - **Attempts:** `{}`\n\
         - **Receipt Hash (BLAKE3):** `{}`\n",
        event.repo,
        event.branch,
        error_fingerprint,
        repair_route,
        receipt.total_tokens,
        receipt.wall_ms,
        receipt.attempts,
        receipt.receipt_hash,
    );

    Some(PrProposal {
        branch,
        title,
        comment_markdown,
        receipt_hash: receipt.receipt_hash.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_runtime::cegar::CegarReceipt;

    #[test]
    fn hmac_computation_and_verification_rejects_malformed() {
        let secret = b"whsec_super_secret";
        let body = br#"{"action":"completed"}"#;
        let sig = compute_github_hmac_sha256(secret, body);
        assert!(sig.starts_with("sha256="));
        assert_eq!(sig.len(), 7 + 64);
        assert!(verify_github_signature(secret, body, &sig));

        // Wrong secret / body / prefix / length / hex
        assert!(!verify_github_signature(b"wrong", body, &sig));
        assert!(!verify_github_signature(secret, b"tampered", &sig));
        assert!(!verify_github_signature(secret, body, ""));
        assert!(!verify_github_signature(secret, body, &sig[7..]));
        assert!(!verify_github_signature(
            secret,
            body,
            &format!("sha1={}", &sig[7..])
        ));
        assert!(!verify_github_signature(secret, body, "sha256=abcd"));
        assert!(!verify_github_signature(
            secret,
            body,
            &format!("sha256={}", "z".repeat(64))
        ));
    }

    #[test]
    fn parses_check_suite_and_workflow_run_shapes() {
        let cs_body = serde_json::to_vec(&serde_json::json!({
            "installation": { "id": 42 },
            "repository": { "full_name": "acme/demo", "owner": { "login": "acme" } },
            "check_suite": {
                "id": 9001,
                "head_branch": "main",
                "head_sha": "abcdef1234567890",
                "conclusion": "failure"
            }
        }))
        .unwrap();
        let ev1 = parse_github_ci_event("check_suite", &cs_body).unwrap();
        assert_eq!(ev1.event_type, "check_suite");
        assert_eq!(ev1.installation_id, 42);
        assert_eq!(ev1.repo, "acme/demo");
        assert_eq!(ev1.branch, "main");
        assert_eq!(ev1.head_sha, "abcdef1234567890");
        assert_eq!(ev1.workflow_id, 9001);
        assert_eq!(ev1.conclusion, "failure");
        assert_eq!(ev1.tenant_id, "acme");

        let wr_body = serde_json::to_vec(&serde_json::json!({
            "installation": { "id": 77 },
            "repository": { "full_name": "beta/app" },
            "workflow_run": {
                "id": 555,
                "workflow_id": 888,
                "head_branch": "feat/x",
                "head_sha": "112233445566",
                "conclusion": "failure"
            },
            "tenant_id": "tenant-beta",
            "sync": true
        }))
        .unwrap();
        let ev2 = parse_github_ci_event("workflow_run", &wr_body).unwrap();
        assert_eq!(ev2.workflow_id, 888);
        assert_eq!(ev2.tenant_id, "tenant-beta");
        assert!(ev2.sync);
    }

    #[test]
    fn format_pr_plan_requires_passed_and_valid_receipt() {
        let ev = GitHubCiEvent {
            event_type: "workflow_run".to_string(),
            installation_id: 1,
            repo: "acme/repo".to_string(),
            branch: "main".to_string(),
            head_sha: "deadbeef12345678".to_string(),
            workflow_id: 10,
            conclusion: "failure".to_string(),
            tenant_id: "acme".to_string(),
            repair_bundle: None,
            sync: true,
        };
        let receipt = CegarReceipt::finalize(
            "w1",
            "pytest -q",
            true,
            1,
            true,
            0,
            0,
            12,
            None,
            Some("NameError: math".to_string()),
        );
        let job = JobRecord {
            job_id: "job-1".to_string(),
            tenant_id: "acme".to_string(),
            status: "passed".to_string(),
            sandbox_mode: "bwrap_net_disabled".to_string(),
            cegar_receipt: Some(receipt.clone()),
            patched_files: BTreeMap::new(),
            error: None,
        };

        let proposal = format_pr_plan(&ev, &job).unwrap();
        assert_eq!(proposal.branch, "xenosynthesis/fix-deadbeef");
        assert_eq!(proposal.receipt_hash, receipt.receipt_hash);
        assert!(proposal.comment_markdown.contains("zero_token"));
        assert!(proposal.comment_markdown.contains("error_fingerprint"));
        assert!(proposal.comment_markdown.contains("wall_ms"));
        assert!(proposal.comment_markdown.contains("Attempts"));
        assert!(proposal.comment_markdown.contains(&receipt.receipt_hash));

        // Failure / budget_exhausted / tampered receipt must return None
        let mut failed_job = job.clone();
        failed_job.status = "budget_exhausted".to_string();
        assert!(format_pr_plan(&ev, &failed_job).is_none());

        let mut tampered_job = job;
        tampered_job.cegar_receipt.as_mut().unwrap().receipt_hash = "0".repeat(64);
        assert!(format_pr_plan(&ev, &tampered_job).is_none());
    }
}
