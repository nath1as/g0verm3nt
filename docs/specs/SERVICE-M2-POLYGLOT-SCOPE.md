# Service Milestone 2 Spec: Multi-Language Code Scope & 0-Token Repair (TS + Python)

*Status: Planned (depends on M1).*
*Parent roadmap: [SERVICE_ROADMAP.md](../SERVICE_ROADMAP.md).*

## 1. Objective

Expand `aessence` fault localization and `g0verm3nt` zero-token compiler/lint repair beyond Rust to **TypeScript/JavaScript** and **Python**, unlocking the largest addressable CI Green-Keeper and hosted `golem` market while preserving `#![forbid(unsafe_code)]` and zero Python runtime dependencies in our own binaries.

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
