# Service Milestone 2 Spec: Multi-Language Code Scope & 0-Token Repair (TS + Python)

*Status: Completed and verified (2026-12-26).*
*Parent roadmap: [SERVICE_ROADMAP.md](../SERVICE_ROADMAP.md).*

## 1. Objective

Expand `aessence` fault localization and `xenosynthesis` zero-token compiler/lint repair beyond Rust to **TypeScript/JavaScript** and **Python**, unlocking the largest addressable CI Green-Keeper and hosted `golem` market while preserving `#![forbid(unsafe_code)]` and zero Python runtime dependencies in our own binaries.

## 2. Components

### 2.1 `aessence` Polyglot Fault Slice (`crates/aessence/src/code_scope_polyglot.rs`)
- Pure Rust, `#![forbid(unsafe_code)]`, zero external parser crates (fast lexical/structural scanner matching `code_scope.rs`).
- **TypeScript / JavaScript extractor:**
  - Symbols: `function`, `async function`, `const x = (...) =>`, `class`, `method`, `interface`, `type`, `export`.
  - Imports / exports graph (`import { ... } from '...'`, `require(...)`).
  - Test blocks (`describe`, `it`, `test`, `expect`).
- **Python extractor:**
  - Symbols: `def`, `async def`, `class` (indentation-scoped spans).
  - Imports (`import ...`, `from ... import ...`).
  - Test functions (`def test_...`, `pytest` fixtures).
- Output contract: identical `<aessence_fault_slice>` XML-like ranked format (top `<= 4` suspicious sites with file, line range, symbol, and relevance score) so `cegar.rs` and prompts remain language-agnostic.

### 2.2 Diagnostic Compactors (`agd-runtime/src/cegar.rs`)
- Auto-detect oracle tool format or accept explicit `OracleKind` (`Rust`, `TypeScript`, `Python`):
  - **TypeScript:** `tsc --noEmit` (`path(line,col): error TSxxxx: ...`), `vitest`, `jest` failing assertion blocks.
  - **Python:** `pytest` short traceback (`FAILED path::test - AssertionError`), `ruff` JSON diagnostics, `mypy` (`path:line: error: ...`).
- Produce stable BLAKE3 `error_fingerprint` normalized across ANSI stripping, absolute temp-path stripping, and timing noise.

### 2.3 Deterministic 0-Token Repairers (`agd-runtime/src/symbolic_repair.rs`)
- **TypeScript 0-token repairs:**
  - Missing relative/named imports from workspace symbol index.
  - Unused variable/parameter prefixing (`_name`) for `TS6133`.
  - Explicit `undefined`/`null` guard insertion for simple `TS2532` / `TS18048` cases when type signature matches.
  - Missing `return` or mismatched literal type fixes verified immediately by `tsc --noEmit`.
- **Python 0-token repairs:**
  - Invoke `ruff check --fix --exit-zero` (when present in customer sandbox) for safe lint/import autofixes.
  - Missing stdlib imports (`typing`, `dataclasses`, `pathlib`, `json`, `re`, `collections`) on `NameError`/`F821`.
  - Off-by-one/guard mutations on failing `pytest` assertions when a ranked single-condition site is localized.
- **Safety rule:** Every 0-token patch is accepted **only** if the full workspace oracle command re-runs green and a `CegarReceipt` is recorded with `zero_token_rescued: true`.

## 3. Acceptance Criteria
- Unit tests in `aessence` verifying TS and Python symbol extraction, import-graph linking, and `<aessence_fault_slice>` ranking (top-4 includes injected fault site across fixture repos).
- Unit tests in `agd-runtime` verifying `tsc`, `vitest`, `pytest`, `ruff`, and `mypy` compaction + fingerprint stability.
- End-to-end fixture tests (1 TS repo, 1 Python repo) repaired from failing to green with `zero_token_rescued: true` and `0` LLM calls.
- Live A/B eval measuring token savings on mixed Rust/TS/Python tasks vs. raw model baseline.

## 4. Measured Results

### `aessence` (`crates/aessence`)
- Added [code_scope_polyglot.rs](../../../aessence/crates/aessence/src/code_scope_polyglot.rs) (`#![forbid(unsafe_code)]`, Rust 2021, zero external parser crates): `extract_ts_model`, `extract_python_model`, and `extract_polyglot_model`.
- Extended `parse_diagnostic_failures` in `code_scope.rs` for `pytest`, `vitest`/`jest`, `tsc`, and `mypy`.
- `cargo test --lib code_scope`: **15/15 passed** (`0.00 s`) — 11 existing + 4 new polyglot tests (TS & Python multi-file top-4 fault localization + `<aessence_fault_slice>`, mixed Rust+TS+Python merge, and `tsc`/`mypy` diagnostic parsing).
- `cargo clippy --lib -- -D warnings`: zero warnings in `code_scope_polyglot.rs` and `parse_diagnostic_failures` (15 pre-existing errors remain in untouched files: `code_scope.rs:448` and `promises/lambda/*`).

### `xenosynthesis` (`crates/agd-runtime`)
- Extended `cegar.rs` with `OracleKind`, `strip_ansi`, temp-path/timing fingerprint normalization, `compact_polyglot_diagnostic` (delegated from `compact_compiler_diagnostic`), and polyglot `build_cegar_fault_slice_for_workspace` (using `extract_polyglot_model` and skipping `target`, `.git`, `node_modules`, `.venv`, `__pycache__`, `dist`, `build`).
- Added `polyglot_repair.rs` (`PolyglotRepairReceipt`, `try_ts_zero_token_repair`, `try_python_zero_token_repair`, `try_polyglot_zero_token_repair`) and wired it into `orchestration_tools.rs::try_worker_zero_token_rescue`.
- `cargo test --lib -p agd-runtime cegar`: **16/16 passed** (`0.16 s`), including `polyglot_compactor_handles_tsc_and_vitest_with_stable_fingerprints`, `polyglot_compactor_handles_pytest_ruff_and_mypy_with_stable_fingerprints`, and `build_cegar_fault_slice_supports_ts_and_python_workspaces`.
- `cargo test --lib -p agd-runtime polyglot_repair`: **4/4 passed** (`1.32 s`):
  - `ts_zero_token_repair_fixes_missing_import_and_unused_local` (real `tsc 6.0.3` run)
  - `ts_zero_token_repair_fixes_possibly_undefined_guard` (real `tsc 6.0.3` run)
  - `python_zero_token_repair_fixes_missing_stdlib_import_and_off_by_one_guard` (real `pytest 9.2.0` run)
  - `polyglot_repair_rolls_back_verbatim_when_unfixable` (byte-for-byte rollback on unfixable TS & Python tempdirs)
- `cargo check --workspace --all-targets`: passed with zero errors (`11.86 s`).

### Caveats
- `ruff` is not installed on this host, so the optional `ruff check --fix --exit-zero .` pass was verified via graceful skip (`Err(NotFound)`) and `ruff` JSON compaction was verified with synthetic JSON input.
- Live mixed Rust/TS/Python LLM A/B evaluation remains deferred to follow-up benchmarking alongside M3/M4.
