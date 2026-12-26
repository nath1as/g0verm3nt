# Service Milestone 5 Spec: Drop-In OpenAI-Compatible Amplified ZDR Proxy

*Status: Completed and verified (2026-12-26).*
*Parent roadmap: [SERVICE_ROADMAP.md](../SERVICE_ROADMAP.md).*

## 1. Product Rationale

Developers strongly resist switching coding harnesses even when an alternative offers better reasoning or lower cost. Their top three adoption requirements are:

1. **Drop-in OpenAI-compatible API** (`GET /v1/models`, `POST /v1/chat/completions`, JSON + SSE streaming) usable in **any** harness (`Cursor`, `Claude Code`, `Codex`, `Cline`, `Aider`, `OpenCode`, `golem`) by swapping `base_url` + API key.
2. **Strict Zero Data Retention (`ZDR`)** — enforced in code, not just terms of service: customer prompts, tool outputs, and completions stay exclusively in volatile RAM (`Zeroizing` buffers) and never touch disk or logs.
3. **Hard Anti-Data-Training Guarantee** — customer proxy traffic never trains global models, `CodeJepaWorldModel`, or shared `ReadStore` pools (`public_motifs` / `public_jepa`), and upstream requests carry OpenRouter-style `provider: { data_collection: "deny", zdr: true }` preferences when enabled.

## 2. Wire Contract

| Endpoint | Auth | Response |
|---|---|---|
| `GET /v1/models` | Bearer JWT or API key (`!is_deleted`) | OpenAI `list` payload (`{ object: "list", data: [...] }`) |
| `POST /v1/chat/completions` | Bearer JWT or API key (`!is_deleted`) | OpenAI `chat.completion` JSON (`stream: false`) or SSE (`stream: true`, `data: ...\n\ndata: [DONE]\n\n`) |

Every response emits transparency headers:
- `X-Agd-Zdr: enforced` (when `zero_data_retention == true`)
- `X-Agd-Training: disabled` (when `allow_training == false`)
- `X-Agd-Route: zero_token_synth:<family> | upstream | upstream_trunc_continued`
- `X-Agd-Tokens-Saved: <estimated_tokens_saved>`
- `X-Agd-Zero-Token-Hit: true | false`

## 3. Structural ZDR & Anti-Training Invariants

1. **RAM-only volatile buffers:** Serialized upstream requests, API keys, and upstream response bodies live inside `zeroize::Zeroizing<...>` so sensitive bytes are wiped on drop.
2. **Zero disk persistence:** Proxy handlers never write to `aeXistence`, `billing_ledger.jsonl`, temp files, or debug/error logs. Only content-free integer counters are kept in `ZdrMeterLedger` (`requests_total`, `zero_token_hits`, `truncation_escalations`, `prompt_tokens`, `completion_tokens`, `estimated_tokens_saved`).
3. **Anti-training isolation:** `POST /v1/chat/completions` never invokes `CodeJepaWorldModel::observe_and_update` or `SharedPoolCurator::publish`.
4. **SSRF guard (`T4`):** Upstream endpoint URLs are validated with `egress::validate_egress_url(url, allow_loopback)` on every request.

## 4. Amplification Pipeline

1. **KV-Cache-Safe Context Compaction:** `role == "system"` and `role == "developer"` messages are preserved verbatim. `role == "tool"` messages are compacted via `agd_core::elision::{strip_build_progress_noise, diff_diagnostic_retry, elide_tool_output}` with `ElisionConfig::local_compact()`.
2. **Turn-0 Aessence 0-Token Intercept:** Only when `tools` is absent/empty (never interfering with harness tool loops) and the latest user message contains Rust `#[test]` / `assert_eq!` specs, `aessence::code_scope` + `aessence::promises::lambda` synthesizers attempt to return a verified Rust implementation in **0 upstream tokens**.
3. **M1 Truncation Auto-Escalation:** For non-streaming upstream calls returning `finish_reason == "length"`, the proxy doubles `max_tokens` (up to `max_output_tokens_cap`, default `4096`) and retries once cleanly with a concise continuation instruction (`X-Agd-Route: upstream_trunc_continued`).

## 5. Acceptance Criteria
- Tool-output compaction shrinks noisy build/test logs while leaving `system` prompts byte-identical.
- Turn-0 intercept serves valid `gcd` / `parse_port` Rust specs in 0 upstream tokens (both JSON and SSE).
- Mock upstream truncation test verifies `finish_reason == "length"` auto-escalates cleanly.
- Disk canary test confirms a unique secret string (`CANARY_ZDR_SECRET_9917`) sent in prompts appears **0 times** anywhere under `data_dir`.
- SSRF guard rejects private/metadata upstreams, and deleted tenants receive `403 tenant_deleted`.
- `cargo test --offline -p agd-gateway`, `cargo clippy --offline --no-deps -p agd-gateway --all-targets -- -D warnings`, and `cargo check --offline --workspace --all-targets` all pass.

## 6. Measured Results

### Implementation (`crates/agd-gateway/src/openai_proxy.rs`, `#![forbid(unsafe_code)]`, zero new crates.io downloads)
- Reused already-locked `zeroize = "1.9.2"` (`Zeroizing<String>`, `Zeroizing<Vec<u8>>`, `Zeroizing<[u8; 8192]>`) so API keys, serialized requests, and upstream responses are wiped from RAM on drop.
- Added `PrivacyPolicy::strict_zdr()`, `UpstreamOpenAiConfig`, content-free `ZdrMeterLedger`, `compact_openai_messages` (preserves `system`/`developer` prompts verbatim, elides `tool` build noise & diffs repeated diagnostics), `try_zero_token_chat_intercept` (non-tool requests only; normalizes single-line and multi-line Rust `#[test]` specs), and `handle_chat_completion` (Turn-0 intercept → SSRF-checked upstream forward → `provider: { data_collection: "deny", zdr: true }` → M1 `finish_reason == "length"` escalation).
- Wired `GET /v1/models`, `POST /v1/chat/completions`, and CLI flags (`--upstream-openai-url`, `--upstream-api-key-env`, `--upstream-model`, `--allow-loopback-upstream`) into `server.rs` and `main.rs`; deleted tenants are rejected with `403 tenant_deleted` and purged from `zdr_meter`.

### Verification (`--offline`, `CARGO_TARGET_DIR=/home/nathias/Storage/g0verm3nt-target`)
- `cargo test --offline -p agd-gateway`: **28/28 passed** (`1.05 s`), including 5 new M5 tests:
  - `openai_proxy::tests::compaction_elides_noisy_tool_output_and_preserves_system_prompt` (`> 1000` chars saved, `system` prompt byte-identical)
  - `openai_proxy::tests::turn0_intercept_synthesizes_gcd_and_parse_port_at_zero_tokens` (`num_synth` & `str_synth` at 0 upstream tokens; skipped when `tools` is present)
  - `server::tests::zdr_openai_proxy_e2e_turn0_json_and_sse_with_zero_disk_persistence` (`GET /v1/models` + JSON & SSE Turn-0 `gcd`, `X-Agd-Zdr: enforced`, `X-Agd-Training: disabled`, `X-Agd-Zero-Token-Hit: true`, `0` canary bytes on disk)
  - `server::tests::zdr_openai_proxy_forwards_escalates_truncation_and_zero_canary_on_disk` (verified `provider.data_collection == "deny"`, `provider.zdr == true`, `X-Agd-Route: upstream_trunc_continued`, `X-Agd-Tokens-Saved > 100`, and `0` occurrences of `CANARY_ZDR_SECRET_9917` on disk)
  - `server::tests::zdr_openai_proxy_enforces_ssrf_guard_and_blocks_deleted_tenants` (`127.0.0.1` rejected when `allow_loopback == false`, `169.254.169.254` always rejected, deleted tenant receives `403`)
- `cargo clippy --offline --no-deps -p agd-gateway --all-targets -- -D warnings`: **0 warnings**.
- `cargo check --offline --workspace --all-targets`: **passed**.

### TLS + Live SSE Streaming + Mixed Rust/TS/Python Live Benchmark (`2026-12-26`)
- Upgraded `openai_proxy.rs` and `server.rs` with offline-locked `rustls = "0.23.47"` + `webpki-roots = "1.0.12"` (`https://` upstream forwarding) and true chunk-by-chunk real-time SSE streaming (`ProxyBody::Stream`).
- `cargo test --offline -p agd-gateway`: **30/30 passed** (`0` clippy warnings); measured real-time loopback SSE TTFT = **`16 ms`** (vs. `250 ms` upstream delay before chunk 2).
- **Live 9-task mixed Rust/TS/Python benchmark** (`examples/live_polyglot_zdr_bench.rs` against live `Qwen4-35B-A3B` at `http://127.0.0.1:8080`, after fixing `TS6133` unused `const`/`let`/`var` locals via `void {ident};` in `polyglot_repair.rs`):
  - **Arm A (Raw Qwen4 direct `:8080`):** `8/9` (`88.9%`) | `1,048 tok` | `23,759 ms`
  - **Arm B (`agd-gateway` ZDR + `bwrap_net_disabled`):** **`9/9` (`100.0%`) | `324 tok` (`69.1%` completion token savings) | `11,786 ms` (`2.02x` speedup)**
  - `proxy header tokens_saved = 591` (`clamp_sum_live_sse` elided `527` prompt tokens with live SSE TTFT **`81 ms`**; `parse_port_turn0_sse` `0 tok`, TTFT **`0.2 ms`**).
  - `canary_on_disk = false` (zero bytes of `CANARY_LIVE_ZDR_8821` written to `data_dir`).
  - Content-free meter: `requests=5 zero_token_hits=2 est_tokens_saved=591`.

### Local Release Build, Web Verification & Staging Smoke (`2026-12-26`)
- `polyglot_repair` unit tests: **5/5 passed** (`1.21 s`, including `ts_zero_token_repair_fixes_unused_const_local_under_no_unused_locals`).
- **Release binaries built offline** under `/home/nathias/Storage/g0verm3nt-target/release/`:
  - `agd-gateway` (`9.5M`), `golem` (`16M`), `agathodaemond` (`34M`), `agd` (`38M`).
- **`deploy/smoke_staging.sh` against live release `agd-gateway` (`:18090`):** **5/5 PASSED** (`/health`, `/v1/models` ZDR/no-training headers, non-streaming Turn-0 `gcd`, streaming SSE `data: [DONE]`, and `405` read-only shared pool).
- **Local SvelteKit `web/` build:** `pnpm install --frozen-lockfile` (`4.4 s`), `pnpm check` (**0 errors, 0 warnings**), `pnpm test` (**6/6 files, 71/71 tests passed**), `pnpm build` (**`2.17 s`**, `@sveltejs/adapter-cloudflare`).

*Caveat:* External live `https://` TLS handshake was not exercised in the offline test suite (unit-tested URL parsing, `build_tls_client_config()`, `ServerName`, and `https://` SSRF rejection).
