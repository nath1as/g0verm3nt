# Service Milestone 3 Spec: Multi-Tenant Hosted Gateway & Sandboxed Job Runner

*Status: Planned (depends on M1, M2).*
*Parent roadmap: [SERVICE_ROADMAP.md](../SERVICE_ROADMAP.md).*

## 1. Objective

Turn the single-tenant daemon and M1/M2 repair engine into a secure, multi-tenant hosted service (`agd-gateway`) serving both `golem --hosted` (WebSocket relay) and headless API clients (`repair`, `compile`, `usage`), backed by homed `aeXistence` storage on R2/S3.

## 2. Components

### 2.1 Daemon Multi-Tenant Readiness (`T1` + `T2`)
- **Chunk T1:** Encapsulate process-global daemon state (`continuum_id`, ledger, `active_model`, workspace root, vault handle) inside a `Continuum` struct wired to homed `aeXistence` (R2/S3).
- **Chunk T2:** Measure and record in `docs/` per-tenant resident RSS memory, open file descriptors, wake latency from cold R2/S3 ranged reads, and disk footprint. Validate whether one-daemon-per-tenant (hibernated on idle) meets unit-economics targets.

### 2.2 `agd-gateway` Binary (`crates/agd-gateway`)
- **Authentication:** Offline Ed25519 access-token verification matching `docs/specs/AUTH.md` and `docs/INFRASTRUCTURE.md` (claims: `tenant_id`, `node`, `scopes`, `exp`). Bearer API keys for headless CI/API clients mapped to hashed digests in tenant store.
- **WebSocket Relay (`golem --hosted`):** Terminates authenticated WSS upgrade, forwards `agd-proto` frames to `/run/agd/<tenant_id>.sock`, wakes hibernated daemon on demand.
- **Headless HTTP API:**
  - `POST /v1/jobs/repair` — accepts `{ repo_ref | bundle, oracle_cmd, budget?: CegarBudget, language?: "auto"|"rust"|"ts"|"python" }`; returns `202 { job_id }`.
  - `GET /v1/jobs/:id` — returns job status (`queued|running|passed|cegar_failed|budget_exhausted`), diff/patch artifact, and BLAKE3 `CegarReceipt`.
  - `POST /v1/policies/compile` — forwards verified policy/sequence/counter synthesis requests to `aessence_conceptd` and returns base64 WASM + BLAKE3 hash + verification summary.
  - `GET /v1/usage/:tenant_id` — returns metered job counts, tokens used, zero-token rescues, and remaining quota.

### 2.3 Tenant Isolation & Sandboxing (`T4`)
- Strict tenant directory layout: `tenants/<tenant_id>/{aexistence,motifs.ledger,worktrees,jobs}` — path-canonicalized and checked against traversal on every request.
- Headless repair jobs run inside `SandboxedRunner` with:
  - `bwrap` / Landlock filesystem isolation (read-only base, writable ephemeral job worktree only).
  - `--unshare-net` (zero outbound network access during untrusted code execution/tests).
  - Hard CPU, memory, PID, output-byte, and `CegarBudget` wall-clock/token limits.
- **SSRF / Egress Guard (`T4`):** Server-side provider/webhook/MCP calls block RFC1918, loopback, link-local, metadata (`169.254.169.254`), and IPv6 ULA ranges.

### 2.4 Quotas & Rate Limits
- Per-tenant concurrency cap, daily job cap, and hard per-job `CegarBudget` ceiling enforced before job execution.
- Graceful `429` / `503` backpressure responses without dropping in-flight receipts.

## 3. Acceptance Criteria
- Automated cross-tenant isolation tests prove tenant A cannot read, mutate, or query tenant B's jobs, `aeXistence` shards, motifs, or usage.
- Headless repair sandbox test confirms outbound network access and out-of-worktree writes fail inside `--unshare-net` `bwrap`/Landlock.
- SSRF guard unit tests block all private/metadata IP ranges.
- End-to-end smoke test: authenticate → `POST /v1/jobs/repair` → poll `GET /v1/jobs/:id` → verify green diff + valid BLAKE3 `CegarReceipt` + updated `/v1/usage/:tenant_id`.
- `T2` measurements recorded honestly in `docs/`.
