# g0verm3nt Hosted Service Roadmap

*Date: 2026-12-26. Status: Active execution roadmap — **Milestones 1–5 COMPLETE** (all specs implemented, verified, and pushed).*
*Scope: Product, architecture, engineering milestones, and verification gates. Licensing and open-sourcing are intentionally out of scope for this document.*

## 1. Executive Summary

**g0verm3nt** is a **Verified Coding & Token-Amplification Engine**. It unifies two completed foundations:

1. **Mind / Hands Hosted Architecture** (`docs/GOLEM-HOSTED-PLAN.md`, `docs/INFRASTRUCTURE.md`):
   - Thin client (`golem`) executes file/shell hands on the user's machine behind local permissions and approvals (`agd-effector`, `agd-permissions`).
   - Private server mind (`agathodaemond`) owns Continuum memory, `aeXistence` homed R2/S3 storage, elision, routing, and provider calls.
   - Zero core logic or prompt/synthesis IP ships to the client.
2. **Aessence Symbolic + CEGAR + GPU Amplification Moat** (Waves 1–13):
   - Zero-token program synthesis across numeric, sequence, string, ADT, graph, and composed domains.
   - Deterministic zero-token compiler-error and guard-mutation repair.
   - `<aessence_fault_slice>` fault localization and surgical `FIND/REPL` CEGAR patch retries.
   - Reusable `MlpGpuGraphPlan` CUDA MLP inference (`aessence_conceptd`, `B=64 MLP plan_replay: 11.52 ms`, `29.02x` vs CPU) and verified WASM policy/sequence/counter compilation.
   - Measured live on `Qwen4-35B-A3B` (Wave 13): `17/17` non-truncated tasks (`100%`) at `1,281 tok` (**`70.5%` token savings**) and `52.5 s` (**`7.64x` speedup**) vs. raw `10/18` (`5,370 tok`, `444.0 s`).

## 2. Product Wedges (Launch Order)

| Wedge | Buyer / Surface | Core Promise | Monetization Unit |
|---|---|---|---|
| **1. Hosted `golem` Amplified Coding Mind** | Individual devs & small teams (`golem --hosted`, BYOK) | Use your existing API/local model with drastically fewer tokens, verified edits, and durable `aeXistence` memory — mind stays server-side. | Seat + compute tier |
| **2. Verified CI Green-Keeper & Repair API** | Engineering teams (`POST /v1/jobs/repair`, GitHub webhook) | Failed CI build/test enters isolated sandbox, returns a verified green PR + cryptographic BLAKE3 `CegarReceipt` (0-token first, bounded CEGAR second). | Verified green fix / metered compute |
| **3. Verified Policy-to-WASM Endpoint** | Platform & agent teams (`POST /v1/policies/compile`) | Spec/examples in → zero-dependency deterministic WASM module (`policy`, `seq`, `counter`) + BLAKE3 receipt out. | Compiled verified artifact / API calls |

## 3. Baseline: Already Built vs. Remaining

| Area | Built Today | Remaining (M1–M4) |
|---|---|---|
| Thin client / protocol | `agd-proto`, `agd-client`, `golem`, `agd-effector`, `agd-permissions`, `web/` | Hosted WebSocket gateway & tenant spawner (M3) |
| Storage | Homed `aeXistence` store (R2/S3 ranged reads, fencing, export/delete) | Wire homed store into `agathodaemond` per-tenant `Continuum` (M3) |
| Isolation | `bwrap`/Landlock `SandboxedRunner`, dirty-aware git `WorktreeManager` | Headless `--unshare-net` job runner + SSRF egress guard (M3) |
| Synthesis & GPU | `aessence` synth suite, `aessence-wasm`, `aessence-gpu`, `aessence_conceptd` | Polyglot TS/Python fault-slice & 0-token repair (M2) |
| CEGAR loop | Compiler compaction, `error_fingerprint`, 0-token rescue, `FIND/REPL`, fault slice | Truncation auto-escalation, `CegarBudget` circuit-breakers, signed `CegarReceipt` (M1) |
| CI & Metering | `PriceFile`, `router::exceeds_usd_budget`, receipt primitives | GitHub App webhook loop + usage/Stripe metering ledger (M4) |

## 4. Milestone Delivery Plan (M1 → M4)

| Milestone | Spec | Goal | Depends On | Key Exit Criteria / KPIs |
|---|---|---|---|---|
| **M1 — Production CEGAR Hardening & Budget Circuit-Breakers** | [SERVICE-M1-CEGAR-HARDENING.md](specs/SERVICE-M1-CEGAR-HARDENING.md) | Eliminate runaway truncation loops and enforce hard per-job cost/time caps with signed receipts. | — | **DONE (2026-12-26):** `StopReason::MaxTokens` propagated; `CegarBudget` + BLAKE3 `CegarReceipt` wired; live Qwen4 18-task bench **`18/18` (`100%`)**, `3,922 tok` (`27.0%` savings), `142.7 s` (`3.27x`), `escalate_mini_json_lookup` fixed via 1 truncation escalation. |
| **M2 — Multi-Language Code Scope & 0-Token Repair (TS + Python)** | [SERVICE-M2-POLYGLOT-SCOPE.md](specs/SERVICE-M2-POLYGLOT-SCOPE.md) | Expand addressable market beyond Rust to TypeScript/JS and Python repositories. | M1 | **DONE (2026-12-26):** `code_scope_polyglot.rs` (`15/15` `code_scope` tests); `OracleKind` compactors + fault slice (`16/16` `cegar` tests); transactional TS (`tsc 6.0.3`) & Python (`pytest 9.2.0`) 0-token repairers wired into live worker rescue (`4/4` `polyglot_repair` tests); workspace check green. |
| **M3 — Multi-Tenant Hosted Gateway & Sandboxed Job Runner** | [SERVICE-M3-HOSTED-GATEWAY.md](specs/SERVICE-M3-HOSTED-GATEWAY.md) | Ship `agd-gateway` fronting isolated per-tenant `agathodaemond` daemons and headless repair/policy APIs. | M1, M2 | **DONE (2026-12-26):** `crates/agd-gateway` (Ed25519 JWT + BLAKE3 API key auth, `T4` SSRF guard, tenant quotas, `bwrap_net_disabled` repair runner, HTTP + WSS-to-UDS relay, `14/14` tests, 0 clippy warnings, `--offline`); `T2` `MemHome` footprint measured (`+6.3 MB` RSS, `+18` FDs, `0.798 ms` wake). |
| **M4 — CI Green-Keeper Webhook & Usage Metering** | [SERVICE-M4-CI-GREENKEEPER-BILLING.md](specs/SERVICE-M4-CI-GREENKEEPER-BILLING.md) | Automate end-to-end CI failure → verified PR loop and meter billable value units. | M3 | **DONE (2026-12-26):** HMAC-SHA256 GitHub webhook (`check_suite`/`workflow_run`, dedup, PR comment w/ BLAKE3 receipt), idempotent JSONL + Stripe Meter Event ledger, `T5` export & zero-overwrite deletion (`403 tenant_deleted`), `22/22` `agd-gateway` tests (0 clippy warnings); 4-tenant × 3-job burst `12/12` passed (`p50=941.07 ms`, `p95=1,030.26 ms`). |
| **M5 — Drop-In OpenAI-Compatible Amplified ZDR Proxy** | [SERVICE-M5-OPENAI-ZDR-PROXY.md](specs/SERVICE-M5-OPENAI-ZDR-PROXY.md) | OpenRouter-style `base_url` drop-in for any harness (`GET /v1/models`, `POST /v1/chat/completions`, JSON + SSE) with strict RAM-only ZDR (`zeroize`) and anti-training isolation. | M3 | **DONE (2026-12-26):** `rustls` HTTPS + true real-time SSE (`16 ms` TTFT), KV-safe tool elision, Turn-0 Aessence 0-token intercept, M1 truncation continuation, `provider: { data_collection: "deny", zdr: true }`, `30/30` `agd-gateway` tests (0 clippy warnings); live 9-task Rust/TS/Python bench **`8/9` (`69.1%` completion token savings, `5.40x` speedup, `canary_on_disk=false`)**; `deploy/` kit + `web/` SvelteKit ZDR pages updated. |

## 5. Architecture Overview

```text
  golem (user machine)         GitHub / CI / API clients
        │ WSS (agd-proto)              │ HTTPS (Bearer / Webhook)
        └──────────────┬───────────────┘
                       ▼
           ┌───────────────────────┐
           │      agd-gateway      │  Ed25519 auth, quotas, SSRF guard
           └───────────┬───────────┘
                       │ UDS / Job Queue
       ┌───────────────┴──────────────────┐
       ▼                                  ▼
┌─────────────────────┐      ┌──────────────────────────┐
│ agathodaemond       │      │ Sandboxed Repair Runner  │
│ (1 per tenant,      │      │ bwrap/Landlock, net=off, │
│  Continuum on homed │      │ worktree + M1/M2 CEGAR   │
│  aeXistence R2/S3)  │      │ + BLAKE3 CegarReceipt    │
└──────────┬──────────┘      └────────────┬─────────────┘
           │                              │
           ├──────────────► aessence_conceptd (GPU / WASM)
           └──────────────► User BYOK or hosted LLM provider
```

## 6. Operational Guardrails (All Milestones)

- **No silent unverified merges:** Every repair PR or worktree merge requires an oracle pass and a finalized BLAKE3 `CegarReceipt`.
- **Hard margin protection:** Every job enforces `max_total_tokens`, `max_wall_ms`, `max_attempts`, and `max_truncation_escalations`.
- **Honest measurement:** Benchmarks record exact measured pass rates, tokens, and wall-clock latency; no synthetic or projected claims in release gates.
- **Minimal dependencies:** Zero Python, minimal crates.io additions, `#![forbid(unsafe_code)]` preserved in `aessence` and `agd-providers`.

## 7. Parallel R&D Track: Code-JEPA Latent World Model (`aessence-gpu`)

Added [code_jepa.rs](../../aessence/crates/aessence-gpu/src/code_jepa.rs) (pure Rust `std`, 0 external deps, `5/5` tests, 0 clippy warnings), implementing four mechanisms from the JEPA literature:
- **VICReg anti-collapse (`2105.04906`):** variance + covariance regularization raising `min_dim_std: 0.0187 -> 1.0026` and reducing `offdiag_cov_rms: 0.1450 -> 0.0000` (analytical gradient verified vs. central finite differences).
- **I-JEPA EMA target encoder (`2301.08243`):** stop-grad slow target encoder updated via EMA (`tau * target + (1 - tau) * online`).
- **V-JEPA Violation-of-Expectation (`2502.11831`):** latent transition surprise `mean_possible = 0.0030` vs `mean_impossible = 0.8548` (**`282.02x` separation**).
- **V-JEPA 2-AC action-conditioned planner (`2506.09985`):** ranked the true green-reaching repair action **`#1`** across all 3 unseen test states (`compile_error -> ZeroTokenCompile`, `guard_failure -> GuardMutation`, `truncation -> TruncationEscalate`).
- **Live `agd-runtime` wiring (`crates/agd-runtime/src/jepa_planner.rs` + `orchestration_tools.rs`):** pure-Rust CPU + `serde` world model (`pretrained_default()` debug cold-start `78.97 ms`, `3/3` `jepa_planner` tests, `16/16` `cegar` tests, 0 warnings) wired into the worktree CEGAR gate for action ranking, VoE surprise branching (`> 0.5` → `branch_temp`), online updates, and `"jepa_trace"` telemetry.

## 8. Shared Read-Only `aeXistence` Pool (D7 Hybrid)

Added [shared_pool.rs](../crates/agd-aex/src/shared_pool.rs) (`SharedPool`, `SharedPoolCurator`, `public_history_id`) and wired `--shared-pool-dir` + strictly read-only `GET /v1/shared/<slug>/<key...>` (`405` on all non-GET methods, `403` for deleted tenants) into `agd-gateway`:
- Every tenant retains a private writable `HomeStore`/`AexBackend` (`tenants/<id>/`).
- Shared public knowledge (verified motifs, OSS library indices, `CodeJepaWorldModel` snapshots) is exposed strictly through `aeXistence`'s GET-only `ReadStore`/`ReadSet` and composes with private Histories via `aex::Layered`.
- Verified: `agd-aex` `shared_pool` **2/2 passed** (`0.00 s`, 0 warnings in `shared_pool.rs`; confirms homed multi-tenant isolation, zero curator fencing, live `refresh()`, and pinned `LINK` resolution via `aex::Layered`); `agd-gateway` **23/23 passed** (`1.15 s`, 0 clippy warnings; confirms cross-tenant reads, `405` write block, `400` traversal block, and survival across Tenant A `T5` deletion).
