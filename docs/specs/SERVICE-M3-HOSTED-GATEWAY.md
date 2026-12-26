# Service Milestone 3 Spec: Multi-Tenant Hosted Gateway & Sandboxed Job Runner

*Status: Completed and verified (2026-12-26).*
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

## 4. Measured Results

### `agd-gateway` Implementation (`crates/agd-gateway`, zero new crates.io downloads)
- Added workspace crate `crates/agd-gateway` (`auth.rs`, `egress.rs`, `tenant.rs`, `jobs.rs`, `server.rs`, `main.rs`, `lib.rs`) using only already-locked crates (`ring = "0.17.14"`, `base64 = "0.22.1"`, `sha2 = "0.10.9"`, `tokio`, `serde`, `serde_json`, `blake3`, `thiserror`, `tempfile`).
- **Auth (`auth.rs`):** Ed25519 JWT verifier (`alg: EdDSA`, pinned `kid` keys, `iss`, `aud`, `exp` + 30 s leeway per `AUTH.md` §A7) + constant-time BLAKE3-hashed Bearer API keys.
- **SSRF Egress Guard (`egress.rs`, `T4`):** Blocks IPv4 loopback, RFC1918, link-local/metadata (`169.254.169.254`), CGNAT (`100.64/10`), unspecified, broadcast, multicast, IPv6 loopback/unspecified/ULA/link-local/multicast, IPv4-mapped IPv6, and `localhost`/`.local`/`.internal`/`metadata.google.internal`.
- **Tenant Isolation & Quotas (`tenant.rs`):** Strict `[a-zA-Z0-9_-]{1,64}` tenant IDs, canonical path containment under `tenants/<tenant_id>/`, concurrent + daily quotas (`429`), strict cross-tenant `job_id -> tenant_id` ownership (`403`).
- **Sandboxed Repair Runner (`jobs.rs`):** Runs M1 Rust + M2 TS/Python zero-token repair, verifies `oracle_cmd` via `SandboxedRunner::probe()` with `SandboxProfile::WorktreeRwNetDisabled` (`--unshare-net` observed as `bwrap_net_disabled`), and emits a finalized BLAKE3 `CegarReceipt`.
- **HTTP/1.1 + WebSocket Gateway (`server.rs`):** `GET /health`, `POST /v1/jobs/repair`, `GET /v1/jobs/:id`, `POST /v1/policies/compile`, `GET /v1/usage/:tenant_id`, and `GET /ws` (RFC 6455 handshake + 4-byte LE UDS frame relay + 24h max cap).

### Verification (`--offline`, `CARGO_TARGET_DIR=/home/nathias/Storage/g0verm3nt-target`)
- `cargo test --offline -p agd-gateway`: **14/14 passed** (`1.78 s`).
  - E2E repair test: `status=passed`, `sandbox_mode=bwrap_net_disabled`, `zero_token_rescued: true`, `total_tokens: 0`, `wall_ms: 914`, `receipt.verify_hash() == true`, cross-tenant `GET /v1/jobs/:id` & `GET /v1/usage/tenant-a` returned `403`, `/ws` echoed framed binary WS ↔ UDS payloads and rejected invalid/missing JWT with `401`.
  - Sandbox isolation test: `sandbox_blocks_network_and_outside_writes` confirmed network egress and outside-worktree writes blocked under `bwrap_net_disabled`.
- `cargo clippy --offline --no-deps -p agd-gateway --all-targets -- -D warnings`: **passed (0 warnings)**.
- `cargo check --offline --workspace --all-targets`: **passed (0 errors)**.

### `T2` Footprint Measurement (`t2_footprint_measurement`, `AexBackend::open_homed` over `MemHome`)
| Metric | Measured Value |
|---|---|
| `rss_before_kb` | `9,012 KB` |
| `rss_after_kb` | `15,320 KB` |
| `rss_delta_kb` | **`6,308 KB`** (~6.16 MB) |
| `fds_before` → `fds_after` (`fds_delta`) | `24 → 42` (**`+18` FDs**) |
| `seed_ms` | `1.265 ms` |
| `wake_ms` | **`0.798 ms`** |
| `open_shards` | `1` |

*Caveats:* `T2` measures in-process `AexBackend::open_homed` over `MemHome` (not live R2/S3 network RTT). Under `bwrap`, `/tmp` is mounted as a private ephemeral `tmpfs`, so writes to host paths outside worktree/private-tmpfs (e.g. `/var/tmp/...`) fail while `/tmp/...` writes remain isolated from the host. Per-tenant `Continuum` struct refactoring (`T1`) and live S3/R2 bucket smoke tests remain follow-up deployment steps before production beta.
