//! Per-tenant billing & value-attribution ledger with durable JSONL append,
//! Stripe Meter Event export, and exact `CegarReceipt` reconciliation.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use agd_runtime::cegar::CegarReceipt;
use serde::{Deserialize, Serialize};

pub const DEFAULT_BASELINE_TOKENS_PER_FIX: u64 = 12_000;
pub const DEFAULT_USD_PER_MILLION_TOKENS: f64 = 15.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BillingEntry {
    pub idempotency_key: String,
    pub tenant_id: String,
    pub job_id: String,
    pub timestamp_secs: u64,
    pub verified_green_fix: bool,
    pub zero_token_fix: bool,
    pub llm_tokens_prompt: u64,
    pub llm_tokens_completion: u64,
    pub truncation_escapes: u64,
    pub budget_exhausted: bool,
    pub estimated_usd_saved: f64,
    pub receipt_hash: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BillingSummary {
    pub tenant_id: String,
    pub verified_green_fixes: u64,
    pub zero_token_fixes: u64,
    pub llm_tokens_prompt: u64,
    pub llm_tokens_completion: u64,
    pub truncation_escapes: u64,
    pub budget_exhausted_jobs: u64,
    pub estimated_usd_saved: f64,
    pub entries_count: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StripeMeterEvent {
    pub event_name: String,
    pub identifier: String,
    pub timestamp: u64,
    pub payload: serde_json::Value,
}

#[derive(Debug, Default)]
struct LedgerInner {
    keys: HashSet<String>,
    entries: Vec<BillingEntry>,
}

/// Thread-safe, idempotent per-tenant billing & value-attribution ledger.
#[derive(Debug, Default)]
pub struct BillingLedger {
    inner: Mutex<LedgerInner>,
}

impl BillingLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Idempotently records a `BillingEntry` derived from a finalized `CegarReceipt`,
    /// appending durably to `<tenant_root>/billing_ledger.jsonl`.
    /// Returns `Ok(true)` if newly recorded or `Ok(false)` if deduplicated.
    pub fn record_from_receipt(
        &self,
        tenant_root: &Path,
        tenant_id: &str,
        job_id: &str,
        receipt: &CegarReceipt,
        baseline_tokens_per_fix: u64,
        usd_per_million_tokens: f64,
    ) -> Result<bool, String> {
        if !receipt.verify_hash() {
            return Err("CegarReceipt failed BLAKE3 hash verification".to_string());
        }

        let idempotency_key = format!("{tenant_id}:{job_id}:{}", receipt.receipt_hash);
        let mut inner = self.inner.lock().unwrap();
        if inner.keys.contains(&idempotency_key) {
            return Ok(false);
        }

        let verified_green_fix = receipt.passed;
        let zero_token_fix = receipt.passed && receipt.zero_token_rescued;
        let llm_tokens_prompt = receipt.total_tokens;
        let llm_tokens_completion = 0;
        let truncation_escapes = u64::try_from(receipt.truncation_escalations).unwrap_or(u64::MAX);
        let budget_exhausted = receipt.budget_exhausted_reason.is_some();

        let estimated_usd_saved = if verified_green_fix {
            let saved_tokens = baseline_tokens_per_fix.saturating_sub(receipt.total_tokens);
            (saved_tokens as f64 / 1_000_000.0) * usd_per_million_tokens.max(0.0)
        } else {
            0.0
        };

        let entry = BillingEntry {
            idempotency_key: idempotency_key.clone(),
            tenant_id: tenant_id.to_string(),
            job_id: job_id.to_string(),
            timestamp_secs: now_unix_secs(),
            verified_green_fix,
            zero_token_fix,
            llm_tokens_prompt,
            llm_tokens_completion,
            truncation_escapes,
            budget_exhausted,
            estimated_usd_saved,
            receipt_hash: receipt.receipt_hash.clone(),
        };

        fs::create_dir_all(tenant_root)
            .map_err(|e| format!("failed to create tenant ledger dir: {e}"))?;
        let ledger_path = tenant_root.join("billing_ledger.jsonl");
        let line = serde_json::to_string(&entry)
            .map_err(|e| format!("failed to serialize billing entry: {e}"))?;

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&ledger_path)
            .map_err(|e| format!("failed to open billing_ledger.jsonl: {e}"))?;
        writeln!(file, "{line}")
            .and_then(|_| file.flush())
            .and_then(|_| file.sync_data())
            .map_err(|e| format!("failed to write billing_ledger.jsonl: {e}"))?;

        inner.keys.insert(idempotency_key);
        inner.entries.push(entry);
        Ok(true)
    }

    pub fn entries_for(&self, tenant_id: &str) -> Vec<BillingEntry> {
        let inner = self.inner.lock().unwrap();
        inner
            .entries
            .iter()
            .filter(|e| e.tenant_id == tenant_id)
            .cloned()
            .collect()
    }

    pub fn summarize(&self, tenant_id: &str) -> BillingSummary {
        let inner = self.inner.lock().unwrap();
        let mut summary = BillingSummary {
            tenant_id: tenant_id.to_string(),
            verified_green_fixes: 0,
            zero_token_fixes: 0,
            llm_tokens_prompt: 0,
            llm_tokens_completion: 0,
            truncation_escapes: 0,
            budget_exhausted_jobs: 0,
            estimated_usd_saved: 0.0,
            entries_count: 0,
        };
        for entry in inner.entries.iter().filter(|e| e.tenant_id == tenant_id) {
            summary.entries_count += 1;
            if entry.verified_green_fix {
                summary.verified_green_fixes += 1;
            }
            if entry.zero_token_fix {
                summary.zero_token_fixes += 1;
            }
            summary.llm_tokens_prompt = summary
                .llm_tokens_prompt
                .saturating_add(entry.llm_tokens_prompt);
            summary.llm_tokens_completion = summary
                .llm_tokens_completion
                .saturating_add(entry.llm_tokens_completion);
            summary.truncation_escapes = summary
                .truncation_escapes
                .saturating_add(entry.truncation_escapes);
            if entry.budget_exhausted {
                summary.budget_exhausted_jobs += 1;
            }
            summary.estimated_usd_saved += entry.estimated_usd_saved;
        }
        summary
    }

    pub fn purge_tenant(&self, tenant_id: &str) {
        let mut inner = self.inner.lock().unwrap();
        inner.entries.retain(|e| e.tenant_id != tenant_id);
        let keys: HashSet<String> = inner
            .entries
            .iter()
            .map(|e| e.idempotency_key.clone())
            .collect();
        inner.keys = keys;
    }

    /// Exports Stripe Meter Event payloads for billable outcome units (`verified_green_fix`).
    pub fn export_stripe_meter_events(&self, tenant_id: &str) -> Vec<StripeMeterEvent> {
        let entries = self.entries_for(tenant_id);
        entries
            .into_iter()
            .filter(|e| e.verified_green_fix)
            .map(|e| StripeMeterEvent {
                event_name: "agd_verified_green_fix".to_string(),
                identifier: e.idempotency_key,
                timestamp: e.timestamp_secs,
                payload: serde_json::json!({
                    "stripe_customer_id": e.tenant_id,
                    "value": "1",
                    "job_id": e.job_id,
                    "receipt_hash": e.receipt_hash,
                    "zero_token_fix": e.zero_token_fix,
                    "llm_tokens_prompt": e.llm_tokens_prompt,
                    "llm_tokens_completion": e.llm_tokens_completion,
                    "estimated_usd_saved": e.estimated_usd_saved,
                }),
            })
            .collect()
    }

    /// Proves exact reconciliation between `summarize(tenant_id)` and the given `CegarReceipt`s
    /// across `verified_green_fixes`, `zero_token_fixes`, `truncation_escapes`, and `budget_exhausted_jobs`.
    pub fn reconcile_against_receipts(
        &self,
        tenant_id: &str,
        receipts: &[CegarReceipt],
    ) -> Result<(), String> {
        let summary = self.summarize(tenant_id);
        let mut exp_verified = 0u64;
        let mut exp_zero_token = 0u64;
        let mut exp_truncation = 0u64;
        let mut exp_budget_exhausted = 0u64;

        for r in receipts {
            if r.passed {
                exp_verified += 1;
                if r.zero_token_rescued {
                    exp_zero_token += 1;
                }
            }
            exp_truncation = exp_truncation
                .saturating_add(u64::try_from(r.truncation_escalations).unwrap_or(u64::MAX));
            if r.budget_exhausted_reason.is_some() {
                exp_budget_exhausted += 1;
            }
        }

        if summary.verified_green_fixes != exp_verified {
            return Err(format!(
                "verified_green_fixes mismatch: ledger={} expected={exp_verified}",
                summary.verified_green_fixes
            ));
        }
        if summary.zero_token_fixes != exp_zero_token {
            return Err(format!(
                "zero_token_fixes mismatch: ledger={} expected={exp_zero_token}",
                summary.zero_token_fixes
            ));
        }
        if summary.truncation_escapes != exp_truncation {
            return Err(format!(
                "truncation_escapes mismatch: ledger={} expected={exp_truncation}",
                summary.truncation_escapes
            ));
        }
        if summary.budget_exhausted_jobs != exp_budget_exhausted {
            return Err(format!(
                "budget_exhausted_jobs mismatch: ledger={} expected={exp_budget_exhausted}",
                summary.budget_exhausted_jobs
            ));
        }
        Ok(())
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn billing_ledger_reconciles_exactly_with_receipts_and_exports_stripe_events() {
        let tmp = TempDir::new().unwrap();
        let tenant_root = tmp.path().join("tenants").join("tenant-bill");
        let ledger = BillingLedger::new();

        // 1) Zero-token verified green fix
        let r1 = CegarReceipt::finalize(
            "gateway:tenant-bill:job-1",
            "pytest -q",
            true,
            1,
            true,
            0,
            0,
            25,
            None,
            None,
        );
        // 2) Truncation-escalated LLM verified green fix
        let r2 = CegarReceipt::finalize(
            "gateway:tenant-bill:job-2",
            "cargo test",
            true,
            3,
            false,
            2,
            1_500,
            400,
            None,
            None,
        );
        // 3) Budget-exhausted failed fix
        let r3 = CegarReceipt::finalize(
            "gateway:tenant-bill:job-3",
            "cargo test",
            false,
            4,
            false,
            1,
            4_000,
            5_000,
            Some("wall-clock budget exceeded".to_string()),
            Some("E0308".to_string()),
        );

        assert!(
            ledger
                .record_from_receipt(&tenant_root, "tenant-bill", "job-1", &r1, 12_000, 15.0)
                .unwrap()
        );
        // Idempotent duplicate returns false
        assert!(
            !ledger
                .record_from_receipt(&tenant_root, "tenant-bill", "job-1", &r1, 12_000, 15.0)
                .unwrap()
        );
        assert!(
            ledger
                .record_from_receipt(&tenant_root, "tenant-bill", "job-2", &r2, 12_000, 15.0)
                .unwrap()
        );
        assert!(
            ledger
                .record_from_receipt(&tenant_root, "tenant-bill", "job-3", &r3, 12_000, 15.0)
                .unwrap()
        );

        let receipts = vec![r1, r2, r3];
        ledger
            .reconcile_against_receipts("tenant-bill", &receipts)
            .unwrap();

        let summary = ledger.summarize("tenant-bill");
        assert_eq!(summary.entries_count, 3);
        assert_eq!(summary.verified_green_fixes, 2);
        assert_eq!(summary.zero_token_fixes, 1);
        assert_eq!(summary.truncation_escapes, 3);
        assert_eq!(summary.budget_exhausted_jobs, 1);
        assert_eq!(summary.llm_tokens_prompt + summary.llm_tokens_completion, 5_500);
        assert!(summary.estimated_usd_saved > 0.0);

        // Durable JSONL file has exactly 3 lines (deduplication worked)
        let jsonl = fs::read_to_string(tenant_root.join("billing_ledger.jsonl")).unwrap();
        assert_eq!(jsonl.lines().count(), 3);

        // Stripe meter events emitted for verified green fixes
        let events = ledger.export_stripe_meter_events("tenant-bill");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event_name, "agd_verified_green_fix");
        assert_eq!(events[0].payload["stripe_customer_id"], "tenant-bill");
        assert_eq!(events[0].payload["value"], "1");
        assert_ne!(events[0].identifier, events[1].identifier);
    }
}
