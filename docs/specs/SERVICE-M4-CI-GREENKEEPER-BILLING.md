# Service Milestone 4 Spec: CI Green-Keeper Webhook & Usage Metering

*Status: Planned (depends on M3).*
*Parent roadmap: [SERVICE_ROADMAP.md](../SERVICE_ROADMAP.md).*

## 1. Objective

Close the autonomous revenue loop: automatically turn failing GitHub CI runs into verified green pull requests backed by signed `CegarReceipt`s, and record durable per-tenant usage/value metrics ready for billing integration (Stripe or merchant-of-record).

## 2. Components

### 2.1 GitHub App & Webhook Receiver
- Verify `X-Hub-Signature-256` HMAC on every incoming webhook before parsing payloads.
- Subscribe to `check_suite` and `workflow_run` events filtered to `conclusion == "failure"` on opted-in repositories/branches.
- Deduplicate retries by `(installation_id, repo, head_sha, workflow_id)` idempotency key.
- Execution flow:
  1. Enqueue headless repair job via M3 runner with tenant `CegarBudget` and `--unshare-net` sandbox.
  2. Run M2 diagnostic compactor + 0-token repairer first; escalate to M1 hardened CEGAR loop only if needed.
  3. On oracle pass (`CegarReceipt.passed == true`), push minimal patch to branch `g0verm3nt/fix-<short_sha>`, open draft/ready PR, and post a structured PR comment containing:
     - Failure signature (`error_fingerprint`)
     - Repair route (`zero_token` vs. `cegar_patch` vs. `truncation_escalated`)
     - Token cost, wall time, and attempts
     - Finalized BLAKE3 `receipt_hash`
  4. On failure or `budget_exhausted`, never push code; optionally post a compact diagnostic note summarizing the last counterexample and budget reason.

### 2.2 Usage & Value-Attribution Ledger
- Append-only per-tenant ledger stored in `aeXistence` with idempotent event IDs (`job_id` / `receipt_hash`).
- Tracked counters per billing period:
  - `verified_green_fixes` (billable outcome unit)
  - `zero_token_fixes` (highest-margin rescues)
  - `llm_tokens_prompt` & `llm_tokens_completion`
  - `truncation_escapes` (reliability KPI)
  - `budget_exhausted_jobs` (cost-cap trip KPI)
  - `estimated_usd_saved` (computed transparently against `PriceFile` baseline)
- Export endpoint / batch sink generating Stripe Meter Event payloads (or merchant-of-record equivalent) without hard-coupling core runtime to a single payment vendor.

### 2.3 Operations, Tenant Lifecycle & Launch Gates (`T5`)
- **Export & Delete (`T5`):** One-command/API tenant export (JSON/archive of `aeXistence` History, receipts, usage) and verified cryptographic deletion.
- **Observability:** Structured JSON logs (no secrets/prompts leaked), latency histograms (P50/P95/P99 job runtime), 0-token rescue rate, and truncation rate alerts.
- **Private-Beta Load Test:** Synthetic multi-tenant burst verifying memory bounds, queue fairness, zero cross-tenant leakage, and accurate ledger reconciliation.

## 3. Acceptance Criteria
- Signed webhook test rejects tampered HMAC signatures and deduplicates identical deliveries.
- End-to-end staging test triggers on a failing CI fixture repo, repairs it in sandbox, opens a PR with verified green oracle + BLAKE3 `CegarReceipt` comment, and records exactly 1 `verified_green_fixes` event.
- Ledger reconciliation test confirms exported metering totals match summed `CegarReceipt`s exactly.
- Tenant export + delete test removes all tenant artifacts and rejects subsequent tokens.
