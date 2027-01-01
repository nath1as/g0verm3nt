# Service Milestone 1 Spec: Production CEGAR Hardening & Budget Circuit-Breakers

*Status: Completed and live-verified (2026-12-26).*
*Parent roadmap: [SERVICE_ROADMAP.md](../SERVICE_ROADMAP.md).*

## 1. Problem Statement

In Wave 13 live benchmarking against `Qwen4-35B-A3B` (`18` tasks), all `17` non-truncated tasks passed (`100%`, `1,281` tokens, `52.5 s`, `70.5%` token savings, `7.64x` speedup). The single failure (`escalate_mini_json_lookup`) revealed a production-critical defect:

1. Attempt 1 hit `max_tokens = 1024` (`finish_reason == "length"`).
2. The retry loop did **not** inspect `StopReason::MaxTokens` / `finish_reason == "length"`.
3. It blindly fed a syntactically incomplete, truncated draft into `FIND/REPL` patch retries and full-rewrite fallbacks capped at the same `1024` token ceiling.
4. Result: `4,096` tokens and `258.7 s` burned on one task, still failing.

In a hosted service, unguarded retry loops destroy gross margins, violate SLA latency, and fail solvable tasks.

## 2. Goals & Non-Goals

**Goals:**
1. Propagate `truncated: bool` (`StopReason::MaxTokens`) through `TurnReport` and `SubagentReport` in `agd-runtime/src/engine.rs`.
2. Add hard per-job budget circuit-breakers and truncation-escalation configuration to `CegarConfig` in `agd-runtime/src/cegar.rs`.
3. Add a deterministic, BLAKE3-hashed `CegarReceipt` emitted on every oracle-gated run (pass, `cegar_failed`, or `budget_exhausted`).
4. Wire truncation auto-escalation (never run `FIND/REPL` on a truncated draft), `CegarBudget` checks, `build_cegar_retry_prompt_with_prev`, and `CegarReceipt` into `orchestration_tools.rs`.
5. Mirror truncation auto-escalation + per-task token circuit-breaker in a live `aessence-gpu` benchmark (`qwen4_m1_hardening_bench.rs`) and run it against `Qwen4-35B-A3B` on `http://127.0.0.1:8080`.

**Non-Goals:**
- Multi-language adapters (covered in M2).
- Multi-tenant HTTP gateway / webhook billing (covered in M3–M4).
- Modifying `llama-server` or `aessence_conceptd`.

## 3. Design Specification

### 3.1 `agd-runtime/src/engine.rs`
- Add to `TurnReport`:
  ```rust
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub truncated: bool,
  ```
- In the turn execution loop, track `let mut last_stop_reason_truncated = false;` and update it on every provider response:
  `last_stop_reason_truncated = response.stop_reason == agd_providers::StopReason::MaxTokens;`
- Populate `truncated: last_stop_reason_truncated` on the returned `TurnReport`.
- Add to `SubagentReport`:
  ```rust
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub truncated: bool,
  ```
- Populate `truncated: turn_report.truncated` inside `spawn_subagent`.

### 3.2 `agd-runtime/src/cegar.rs`
- Extend `CegarConfig` (preserving backward-compatible `Default`):
  - `max_total_tokens: u64` (default `32_000`)
  - `max_wall_ms: u64` (default `180_000`)
  - `max_output_tokens_cap: u32` (default `4_096`)
  - `max_truncation_escalations: usize` (default `2`)
- Helper functions:
  - `next_max_output_tokens_on_truncation(current: u32, cap: u32) -> Option<u32>`
    Returns `Some(current.max(512).saturating_mul(2).min(cap))` when `current < cap`, else `None`.
  - `check_cegar_budget(cfg: &CegarConfig, total_tokens: u64, elapsed_ms: u64) -> Option<String>`
    Returns `Some("max_total_tokens_exceeded".to_string())` if `total_tokens >= cfg.max_total_tokens` (when `> 0`), or `Some("max_wall_ms_exceeded".to_string())` if `elapsed_ms >= cfg.max_wall_ms` (when `> 0`), else `None`.
  - `build_cegar_truncation_retry_prompt(original_task: &str, attempt: usize, prev_limit: u32, new_limit: u32) -> String`
    Instructs the model that the previous response was truncated at `prev_limit` tokens and now has `new_limit` tokens; requests a complete, concise solution without repeating filler.
- Signed receipt type:
  ```rust
  #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
  ```
  `CegarReceipt::finalize(...)` computes a canonical BLAKE3 hex digest over all fields (length/delimiter-framed) and sets `receipt_hash`.

### 3.3 `crates/agd-runtime/src/orchestration_tools.rs`
Inside the worktree CEGAR gate (`if let Some(ref cmd) = verify_cmd`):
1. Track `cegar_started = Instant::now()`, `cegar_total_tokens = report.tokens_used`, `truncation_escalations = 0usize`, `zero_token_rescued = false`, `prev_diag: Option<String> = None`, `budget_exhausted_reason: Option<String> = None`, `attempts_run = 0usize`.
2. On verification success (including 0-token rescue), finalize `CegarReceipt` and attach `"cegar_receipt": receipt` to the merged success JSON payload.
3. On verification failure, before spawning retry `attempt + 1`:
   - Check `check_cegar_budget(&cfg, cegar_total_tokens, cegar_started.elapsed().as_millis() as u64)`. If `Some(reason)`, record `budget_exhausted_reason = Some(reason)` and break immediately.
   - If `report.truncated && truncation_escalations < cfg.max_truncation_escalations`:
     - Compute `cur_limit` from `retry_spec.generate_options.max_output_tokens` (defaulting `0` to `1024`).
     - If `let Some(new_limit) = next_max_output_tokens_on_truncation(cur_limit, cfg.max_output_tokens_cap)`:
       - Escalate `retry_spec.generate_options.get_or_insert_with(Default::default).max_output_tokens = new_limit`.
       - Keep `temperature = Some(cfg.initial_temp)`.
       - Use `build_cegar_truncation_retry_prompt(...)` (never run `FIND/REPL` on a truncated draft).
       - Increment `truncation_escalations`.
   - Else use `build_cegar_retry_prompt_with_prev(..., prev_diag.as_deref(), &compact)` plus optional `<aessence_fault_slice>`.
   - Update `prev_diag = Some(compact)`.
   - After retry `spawn_subagent`, accumulate `cegar_total_tokens = cegar_total_tokens.saturating_add(report.tokens_used)`.
4. On failure exit, return `outcome: "budget_exhausted"` if `budget_exhausted_reason.is_some()` else `"cegar_failed"`, with `"cegar_receipt": receipt` included.

### 3.4 Live Benchmark (`aessence-gpu/examples/qwen4_m1_hardening_bench.rs`)
- Preserves `qwen4_wave13_ab_bench.rs` unchanged as the historical Wave 13 baseline.
- Evaluates the exact same 18 tasks (15 symbolic + 3 hard non-synthesizable escalations) against live `Qwen4-35B-A3B`.
- Parses `choices[0].finish_reason` from `llama-server`.
- Enforces `MAX_TASK_TOKENS = 4096` per-task circuit-breaker in Arm B.
- On `finish_reason == "length"`, doubles `cur_max_tokens` (`1024 -> 2048 -> 4096`) and retries cleanly without calling `FIND/REPL` on a truncated draft.

## 4. Acceptance Criteria
- Unit tests pass for `StopReason::MaxTokens` → `TurnReport.truncated` (both `true` and `false`).
- Unit tests pass for `next_max_output_tokens_on_truncation`, `check_cegar_budget`, `build_cegar_truncation_retry_prompt`, and `CegarReceipt::finalize` determinism/tamper sensitivity.
- `cargo check --workspace --all-targets` and `cargo clippy -p agd-runtime --lib -- -D warnings` pass cleanly.
- Live `qwen4_m1_hardening_bench` executes against `http://127.0.0.1:8080` and records honest measured results below.

## 5. Measured Results

### Unit Tests & Static Checks (`xenosynthesis` + `aessence`)
- `agd-runtime` `cegar` unit tests: **13/13 passed** (`0.97 s`), including:
  - `truncation_escalation_doubles_until_cap`
  - `cegar_budget_trips_on_tokens_and_wall_ms`
  - `cegar_truncation_retry_prompt_avoids_find_repl`
  - `cegar_receipt_is_deterministic_and_tamper_evident`
- `engine::tests::turn_report_propagates_max_tokens_truncation`: **1/1 passed** (`0.02 s`).
- `cargo check --workspace --all-targets`: passed with zero errors.
- `cargo clippy --no-deps -p agd-runtime --lib`: zero new warnings in edited modules (`cegar.rs`, `engine.rs`, `orchestration_tools.rs`; 21 pre-existing warnings elsewhere).
- `cargo clippy --example qwen4_m1_hardening_bench -- -D warnings`: passed with zero warnings.

### Live 18-Task `Qwen4-35B-A3B` Benchmark (`qwen4_m1_hardening_bench`)
Config: `http://127.0.0.1:8080`, `model=qwen4-35b-a3b`, `initial_max_tokens=1024`, `cap=4096`, `max_task_tokens=4096`, `max_trunc_escalations=2`.

| Metric | Arm A (Raw Qwen4) | Wave 13 Arm B (No Trunc Escalation) | M1 Hardened Arm B |
|---|---|---|---|
| **Overall Pass Rate** | `10/18` (`55.6%`) | `17/18` (`94.4%`) | **`18/18` (`100.0%`)** |
| **Total Completion Tokens** | `5,370` | `5,377` (`-0.1%`) | **`3,922` (`27.0%` savings)** |
| **Total Wall-Clock** | `466.2 s` (`466,246 ms`) | `311.2 s` (`1.43x`) | **`142.7 s` (`142,718 ms`, `3.27x`)** |
| **15 Symbolic Tasks** | `10/15` (`3,182 tok`, `365.0 s`) | `15/15` (`0 tok`) | **`15/15` (`0 tok`, `1.58 s`)** |
| **3 Hard Escalations** | `0/3` (`2,188 tok`, `101.3 s`) | `2/3` (`5,377 tok`) | **`3/3` (`3,922 tok`, `141.1 s`)** |
| **`escalate_mini_json_lookup`** | `false` (`1,024 tok [LEN]`, `64.8 s`) | `false` (`4,096 tok`, `258.7 s`) | **`true` (`2,639 tok`, `90.2 s`, `trunc_esc1+qwen4_escalated`)** |

**Per-task escalation breakdown (M1 Hardened):**
- `escalate_expr_eval_prec`: `ok=true`, `936 tok` (`35,534 ms`), `[qwen4+find_repl_retry]` (vs Arm A `ok=false`, `848 tok`)
- `escalate_wildcard_glob_dp`: `ok=true`, `347 tok` (`15,428 ms`), `[qwen4+find_repl_retry]` (vs Arm A `ok=false`, `316 tok`)
- `escalate_mini_json_lookup`: `ok=true`, `2,639 tok` (`90,173 ms`), `[trunc_esc1+qwen4_escalated]` (vs Arm A `ok=false`, `1,024 tok [LEN]`)
- Totals: `trunc_escalations=1`, `budget_trips=0`.
