# agathodaemon — Architecture (v3)

*A lean, personal, computer-wide AI **Continuum** harness in Rust, built on `aexistence` (`cnt` → `aex`).*

---

## 1. Core Thesis

Conventional agent harnesses are bound to one repository and a disposable linear chat session. As sessions grow, transcripts bloat, attention degrades, compaction destroys exact state, and long-lived external agents or personas have to fight session boundaries with brittle scripts, JSONL scrapers, and hardcoded CLI subprocesses.

**`agathodaemon`** replaces ephemeral sessions with a **single lifelong Continuum** running as a personal local daemon (`agathodaemond`) on your Linux machine:

- **History** (in `aexistence`) is the immutable, content-addressed record of everything that ever happened: turns, elided raw outputs, observed file slices, receipts, and subagent traces.
- **Present** (in `aexistence`) is the **active context window**: a fluid, non-destructive working set composed from mounted shards (`link`s) and active facts, projected through a **cache-aware materializer** so fluidity never destroys LLM KV prefix caching.
- **Future** (in `aexistence`) tracks open reusable computations and staleness (`standing`: `given` / `current` / `stale`).
- **Generic Extension Surface:** Clean lifecycle hooks (`Wake`, `PreTurn`, pure `Stop` vetoes, `PostYield`, `Sleep`), a headless provider endpoint (`agd infer --no-hooks`), and scheduled event triggers allow external personas, simulations, or automation layers to drive the Continuum cleanly without coupling them into the harness itself.
- **Subagents & Swarms** run as isolated, budgeted child `Present`s ("hands") with surgical context cuts and explicit capability boundaries.

---

## 2. Design Principles (Personal, Lean, Empirically Grounded)

Built for **single-user personal use** with agent-assisted development — keep only what earns its complexity:

1. **Rust directly on `aexistence` (edition 2024, Rust 1.100+):** Direct use of `Store<StdDir>`, `FileTrace::set_similar` (delta storage), `set_compressed` (zstd), `enable_mapping`, native `compute_all` thread pools, and `cnt-sync-net`.
2. **Single `aexistence` boundary (`agd-aex`):** Isolates all `cnt` imports behind one synchronous adapter crate so the upcoming `cnt` → `aex`/`aexistence` rename and brief updates touch one place.
3. **Cache-aware fluidity without wire bugs:** Freeze `tools[]` for each cache epoch, keep Tier 2 strictly epoch-immutable append-only with rolling BP 3, respect provider-signed reasoning blocks, enforce a strict `tool_use`/`tool_result` Wire State Machine, and rebase on TTL expiry / Wake / hard thresholds rather than speculative math.
4. **Disk + `.git` stay the source of truth for live repositories:** Never mirror mutable working trees into append-only `aexistence`. Store only observed file pointers/slices (provenance) and durable semantic memory in `project:<repo_id>`, and search live files directly on disk (`rg` + `git`).
5. **Proactive deterministic elision (`arXiv:2609.20804`):** Agents rarely invoke tools to fetch back elided raw stdout (zero accuracy gain). Deterministically trim noisy tool outputs in Rust before they bloat `Present`, archiving verbatim outputs in `History` for audit and cross-task provenance.
6. **Strict Deterministic vs. Stochastic Split (`THEORY-PROPER` Assumption R):**
   - **Deterministic operators** (pure derivations over facts already inside `aexistence`, e.g., shard index/summary derivations, sketches) run as `aexistence` derivations (`compute` / `compute_all`).
   - **External / stochastic actions** (LLM turns, shell commands, test runs against live disk, GUI, MCP) run outside `aexistence` `compute` as receipted external actions (`Planned` / `Observed` / `Indeterminate`), pinning `(provider, model, params, nonce)` on LLM calls and **always persisting values** (never `remake` or `never_kept`).
7. **Prove the thesis early (`tokenbench.app` discipline):** Run an end-to-end A/B/C benchmark (billed USD, KV cache hit %, wall time, solve rate) at **M2** before building heavier surfaces (TUI, Swarms, MCP, AT-SPI desktop).
8. **Terminal-first, zero-cost Rest:** Always-on Unix-socket daemon (`agathodaemond`) + hand-rolled ANSI diff-renderer TUI + CLI (`agd`). No desktop/web UI. Idle Continuum costs zero tokens.

---

## 3. Lean 5-Crate Workspace Layout

```text
agathodaemon/
├── Cargo.toml                      # Rust workspace (edition 2024, resolver 3)
├── ARCHITECTURE.md                 # This document
├── docs/
│   ├── aexistence-requirements.md  # Universal library requirements brief for aeXistence
│   └── continuous-self.md          # Reference design note on persistent rest/intentions/core guards
├── tools/                          # Evaluation scripts (SWE-bench smoke)
└── crates/
    ├── agd-aex/                    # Sole synchronous `aexistence` (`cnt` -> `aex`) adapter:
    │                               #   Store<StdDir>, LRU ShardPool (tracking 6–8 + 3S FDs),
    │                               #   pre-first-write set_similar/set_compressed/enable_mapping
    │                               #   on open/post-first-write, ContinuumHistories
    ├── agd-core/                   # Pure, zero-IO domain crate:
    │                               #   Shard schemas, Focus locks, TaintLevel provenance,
    │                               #   `policy.toml` evaluator, 3-tier precision secret redactor,
    │                               #   Wire State Machine, Tier 0/1/2 Materializer (`Resolve`),
    │                               #   3-trigger rebase, deterministic elision, TurnDiff state,
    │                               #   provider cache specs, Aperture lanes (`Now`/`Next`/`Ambient`)
    ├── agd-providers/              # 4 HTTP/SSE wire dialects + cost ledger (depends on agd-core):
    │                               #   AnthropicDialect       (Anthropic, Synthetic /anthropic/v1)
    │                               #   OpenAiResponsesDialect (OpenAI /v1/responses)
    │                               #   ChatCompletionsDialect (Local llama.cpp/vLLM/Ollama/Exo, Synthetic /openai/v1)
    │                               #   GeminiDialect          (Gemini implicit caching)
    │                               #   ModelRouter, reasoning-block handling, exact token/USD ledger
    ├── agd-runtime/                # Continuum Daemon (`agathodaemond`) & Linux Effectors:
    │                               #   Tokio async runtime + `agd-aex` (`Store<StdDir>` + `ShardPool`)
    │                               #   Linux `bwrap`/Landlock (fail-closed), `env_clear()`,
    │                               #   `PR_SET_CHILD_SUBREAPER` PGID cleanup, durable receipts
    │                               #   Core tools: `bash`, `fs_read`/`fs_write`, `fs_edit_hashline`,
    │                               #   `apply_patch`, `search_code` (`rg`+`walkdir`)
    │                               #   JSON-RPC 2.0 stdio MCP client (discovery digest pinning),
    │                               #   `computer-use-linux` AT-SPI desktop (window-class gate)
    │                               #   Hook runner (Wake, PreTurn, Stop, PostYield, Sleep + JSONL mirror)
    │                               #   `agd infer --no-hooks` IPC endpoint, Subagents/Swarms,
    │                               #   dirty-aware git worktrees + 3-way merge gate,
    │                               #   Intentions / scheduled triggers + zero-cost Rest + ApprovalBroker,
    │                               #   Unix socket IPC (`0600` + `SO_PEERCRED` + `daemon.lock`)
    └── agd-cli/                    # `agd` & `agathodaemond` binaries: differential 3-lane ANSI TUI,
                                    #   one-shot CLI, `agd infer`, intentions, shard & daemon control
```

---

## 4. Continuum Data Model over `aexistence`

All Histories live in one `Store<StdDir>` (default `~/.local/share/agathodaemon/store/`). Because an open `FileTrace` holds **`6–8 + 3S` OS file descriptors** (`S` = sealed-segment count), `agd-aex` owns an explicit **LRU `ShardPool`** that drops idle handles when refcounts reach zero and sets `set_similar` / `set_compressed` / `enable_mapping` once on the empty `Stored` before a History's first write (persisted in `MANIFEST` v7; reopen only back-fills Histories made under the older per-open scheme).

### 4.1 Shard Topology

| Shard | Role | Key Schema | Notes |
|---|---|---|---|
| **Root `continuum`** | Single-writer lifelong Present | `core/*`, `harness/*`, `mounts/<name>`, `stream/<u64_be>`, `intentions/<id>`, `receipts/<u64_be>`, `registry/<slug>` | `text` (`set_similar`), `json` (`set_compressed`), `raw` (provider reasoning/blobs, `set_compressed`), `LINK` |
| **`project:<repo_id>`** | Keyed by **canonical git common-dir** (shared across worktrees) | `meta/*`, `observed/<relpath>`, `decisions/<u64_be>`, `notes/<qualified_symbol>` | **No repo mirroring.** Stores observed file pointers (`blake3`, `mtime`, `size`, observed slices) + durable semantic memory tagged with `last_seen_file_hash` |
| **`topic:<slug>`** | Cross-project research, specs, personal threads | `brief`, `notes/<id>`, `decisions/<u64_be>`, `refs/<id>` | `text` (`set_similar`), `summary` (derived), `json` (`set_compressed`) |
| **`external:<source>`** | Quarantined untrusted inputs (MCP/web/AT-SPI) | `items/<u64_be>` | Tagged `TaintLevel::UntrustedExternal`; never auto-promoted to trusted memory |
| **`agent:<id>`** | Isolated subagent execution | `task`, `stream/<u64_be>`, `tools/<u64_be>`, `result` | Raw tool logs (`raw`) prunable after completion; compact `result` merges/links back |
| **`swarm:<id>`** | Multi-worker coordination | `goal`, `board/<u64_be>`, `workers/<name>` (`LINK` → `agent:*`), `summary` | Coordinated under parent budget + serialized 3-way merge gate |

> **No transient OS telemetry in `History`:** Live OS state (`procs`, `windows`, `atspi` trees) is queried **ephemerally on demand** and never polled into append-only `History`. Only explicit tool-observed snapshots are recorded with retention limits.

### 4.2 Modeling Rules

- **Explicit chronological keys:** Big-endian zero-padded keys (`stream/0000000000000042`) because `aexistence` operators are time-blind. Single-History tail reads use `Order::TimeDesc` on `Present::request` (O(N), stopping immediately on `max_facts`/`max_bytes`).
- **Mutable keys always use `arise_in_place`:** Ensures each shard's `Present` holds at most 1 active point per `(key, prop)` for mutable metadata (`meta/*`, `brief`, `observed/*`), avoiding duplicate historical versions inside views.
- **Disjoint raw vs. derived properties:** Raw inputs use `text`/`raw`; derived outputs use `summary`/`map` so cuts never self-close and `standing` stays exact.
- **Compute inside the shard:** Reusable derivations run inside their own shard `Present`; `continuum` pulls updates in O(1) via `Present::refresh(mount_key, others)`.
- **Focus Locks:** Mounted shards or keys marked `pin = true` are exempt from automatic eviction/compaction.
- **Derivations for `Sketches`:** Because `Sketches::nearest` indexes operator derivations (not plain `arise` facts), any shard/topic summary meant for semantic recall is emitted through a deterministic `index_shard` derivation.

---

## 5. Generic Lifecycle Hooks & External Driver Interface

`agathodaemon` stays completely agnostic of any specific persona, simulation, or external driver, exposing four clean, configurable extension primitives (`~/.config/agathodaemon/hooks.toml`):

1. **Tier-Safe Lifecycle Hooks (JSON stdin/stdout protocol, Claude-Code-hook compatible):**
   - **`Wake` / `SessionStart`:** Runs startup hook(s) to populate/refresh **Tier 0** (`core/*`, subject to `policy.toml` for `principal = "hook:<name>"`) and triggers a clean **Tier 0+1+2 Rebase**, keeping Tier 0 cache-frozen between wakes.
   - **`PreTurn` (`UserPromptSubmit`):** Passes `{ prompt, continuum_id, transcript_path }` to configured pre-turn hook(s). Returned `additionalContext` (size-capped, omitted when unchanged) attaches as an **epoch-immutable append-only delta** on that turn's `user` boundary in Tier 2 — keeping Rolling BP 3 100% intact across turns and clearing/collapsing only on Rebase.
   - **Pure `Stop` Veto Hooks vs. Side-Effecting `PostYield` Hooks:**
     - `Stop` fires **strictly** on normal final yield (`!has_tool_use && normal_end_turn`), never vetoing `steer`, `halt`, or `budget_exhausted`.
     - `Stop` hooks are pure/idempotent checks short-circuiting on the first `{"decision": "block", "reason": "..."}` (bounded by `max_stop_retries`; `stop_hook_active: true` on retry; `suppressOutput` controls hook stdout visibility only).
     - The blocked draft `A_draft` is persisted in `History` (`outcome = BlockedByStop`), marked provisional in TUI until `Stop` passes, and kept as `[A_draft, user(reason)]` in Tier 2 until Rebase so BP 3 stays warm and the model sees why it was redirected.
     - **`PostYield`** hooks (side-effecting loggers, notifications, external state commits) run **once** after all `Stop` vetoes pass.
   - **`ClientDetach` ≠ `Sleep` ≠ `SessionEnd`:** Closing a TUI client (`ClientDetach`) is a no-op on the Continuum. `Sleep` (`ContinuumIdle`) fires **strictly** when `open_tool_calls == 0 && pending_now_approvals == 0 && active_workers == 0`, preventing mid-tool-loop rebases or races. `SessionEnd` runs only on daemon shutdown.
   - **Hook Trust & Failure Semantics:** Every hook runs with `env_clear()`, `PR_SET_CHILD_SUBREAPER` PGID tracking, stdout/timeout caps, and a configured `max_taint` ceiling (`effective = max(hook.max_taint, json.taint)`). Exit `0` parses JSON; exit `2` supplies a blocking `Stop` reason on stderr; crashes/timeouts/bad JSON default to `warn_and_continue` (or `fail_closed` → escalate to `Now`, never silent infinite retry).
2. **Synchronized Epoch-Rotated JSONL Exchange Mirror:**
   When hooks are enabled, `continuum` `stream/*` remains the **sole source of truth** with a persisted `jsonl_synced_seq` cursor. Before invoking any hook with `transcript_path` (and on startup recovery), `agd-runtime` truncates any partial trailing JSONL line and catches up from `jsonl_synced_seq` (marking subagents `isSidechain: true` and preserving `tool_use` blocks). The mirror rotates per Wake-to-Sleep epoch so hooks never scan multi-year GB files.
3. **Lock-Free Headless Inference Endpoint (`agd infer --no-hooks`):**
   Exposes `agd infer --no-hooks --model <alias> [--system-file ...] [--json]` over the Unix socket (setting a recursion-guard env var and bypassing all hooks). It **never acquires `turn_mutex` or `continuum`'s `Present`** (recording cost telemetry via non-blocking queue), eliminating any possibility of deadlock when called from inside a `PreTurn`/`Stop`/`Sleep` hook.
4. **External Event Triggers & Scratch-Scoped Runs:**
   - Supports non-interactive event/cron prompt submission (`agd send --source <tag> ...`) with source attribution distinct from interactive user input.
   - Supports isolated `intention:<id>` / `agent:<id>` child `Present`s with optional non-persisted `scratch` output and custom path-protection rules in `policy.toml`.

---

## 6. Cache-Aware Materializer (`Resolve`) & Wire State Machine

### 6.1 Prompt Layout & Cache Breakpoints

```text
[tools[]]          FROZEN for cache epoch (~6–8 core tools + `tool_search` + `call_deferred(tool_id, args)`)
[system / Tier 0]  Frozen core identity (`core/` / Wake hook), preferences          ──► CACHE BP 1 (if ≥ min_tokens)
[Tier 1]           Time-pinned mounted shards (`project:*` meta/decisions/notes,    ──► CACHE BP 2
                   `topic:*` brief/decisions/notes, promoted `observed/*` slices)
[Tier 2]           Epoch-immutable append-only tail: exchange-atomic `stream/*`,    ──► ROLLING CACHE BP 3
                   `PreTurn` deltas, `TurnDiff` / external-drift notices,           (penultimate turn boundary)
                   unmount tombstones, newly read file slices, compact Manifest
```

- **Frozen `tools[]` (Uniform Across All 4 Dialects):** `tool_search` returns deferred MCP/desktop schemas as plain `tool_result` text in Tier 2, invoked through one stable `call_deferred(tool_id, args)` tool in `tools[]`. `tools[]` never mutates mid-epoch.
- **Rolling BP 3 on Tier 2:** Eliminates $O(T^2)$ uncached re-reads on multi-turn tool loops (Anthropic gives 4 breakpoints: BP 1 = Tier 0 if ≥1,024–4,096 tokens, BP 2 = Tier 1, BP 3 = penultimate turn in Tier 2). Because every item appended to Tier 2 is **epoch-immutable**, BP 3 stays warm across turns and retries.
- **Wire State Machine Invariants (`agd-core`):**
  - Strictly enforces `user`/`assistant` alternation and `tool_use`↔`tool_result` ID pairing.
  - On mid-batch `steer` (`Enter`) or daemon crash recovery, synthesizes `"cancelled_by_steer"` / `"indeterminate_after_crash"` `tool_result` blocks for every unfulfilled `tool_use_id`.
  - Folds Tier 2 diffs, external-drift notices, and manifest deltas strictly at valid post-tool-result / `user` boundaries — never between `assistant(tool_use)` and `user(tool_result)`.
  - **Reasoning Blocks:** Pins `(provider, model)` across any open tool-use loop. Stores provider reasoning blobs (`thinking.signature`, OpenAI `encrypted_content`, Gemini `thought_signature`) tagged by `(provider, model)` in `raw`, and cleanly strips/collapses them at completed turn boundaries on model switch or rebase.
  - **Multimodal & `413` Recovery:** Keeps only the latest 1–2 turn screenshots in `Present` (auto-dropped on rebase after text summary), downgrades images to text captions when routing to text-only models, and runs a reactive `ContextOverflow` emergency shrink-and-rebase retry calibrated from provider token counts.

### 6.2 Three-Trigger Rebase Policy
Rebase always rewrites **Tier 1 + Tier 2** (promoting active `observed/*` slices, dropping completed bulky tool dumps, old `PreTurn` deltas, folded `TurnDiff`s, blocked drafts, and unmount tombstones). `Wake` rewrites **Tier 0 + Tier 1 + Tier 2**.
1. **Free Rebase:** Automatically whenever `now - last_turn_at > provider_cache_ttl` (e.g., 5 min on Anthropic), or on explicit focus switch / model switch / `Wake` hook / `/clean`.
2. **Immediate Hard Rebase:** On security/poison ejection, context-window margin pressure, or when a single file accumulates `>K` sequential Tier 2 diffs.
3. **Empirical Hysteresis:** Mid-TTL, rebase only when stale/tombstoned Tier 1 content exceeds `~35–40%` of Tier 1 size (avoiding unprofitable `1.25×` cache-write churn).

### 6.3 Proactive Deterministic Elision (`arXiv:2609.20804`)
Large raw stdout/stderr and file dumps are archived verbatim in `History` immediately, while Tier 2 receives a deterministically structured slice (exit code, head/tail lines, matched error/diagnostic lines, file/line pointers). Completed bulky tool outputs drop cleanly on Rebase without LLM summarization.

---

## 7. Providers & Model Router (`agd-providers`)

Four clean wire dialects covering all 5 provider families:

| Dialect | Providers | Caching & Execution Rules |
|---|---|---|
| **`AnthropicDialect`** | Anthropic, Synthetic (`/anthropic/v1`) | Explicit `cache_control` (BP 1/2/rolling BP 3), min-token check, signed `thinking` preservation; per-endpoint capability flags for Synthetic |
| **`OpenAiResponsesDialect`** | OpenAI (`/v1/responses`) | Automatic prefix caching + `prompt_cache_key`, `encrypted_content` reasoning handling |
| **`ChatCompletionsDialect`** | Local (`llama.cpp`, `vLLM`, `SGLang`, `Ollama`, `Exo`), Synthetic (`/openai/v1` — Kimi K3.1-Pro, DeepSeek, GLM, `syn:*`) | Byte-identical Tier 0+1 prefix; HTTP slot locks release immediately on stream end (never held across hooks/tools); slot pinning (`id_slot`) requires `n_parallel >= 2` (slot 0 = continuum, 1+ = infer/subagents), while `n_parallel == 1` fails fast (`SlotBusy`) or explicitly opts into KV eviction; global Tier-0 reuse on `vLLM`/`SGLang` applies strictly when `(tools[], Tier 0)` match verbatim |
| **`GeminiDialect`** | Gemini | Implicit prefix caching only (no explicit `cachedContents` hourly storage billing that breaks zero-cost Rest); `thought_signature` preservation |

Every call records exact `input_tokens`, `cached_input_tokens`, `cache_write_tokens`, `output_tokens`, `reasoning_tokens`, `latency_ms`, and estimated USD cost. Frontier bash-capable models receive a lean tool set; smaller/local models can opt into structured planning scaffolds (`arXiv:2609.20804`).

---

## 8. Protected Kernel, Customizable Access & Computer Tools

### 8.1 Declarative Capability Policy (`~/.config/agathodaemon/policy.toml`)
Highly customizable rule chain evaluated in `agd-core` top-to-bottom per `(principal, taint, tool, target)`:
- **Principals:** `continuum`, `hook:<name>`, `subagent:<role>`, `swarm:<id>`, `intention:<id>`, `mcp:<server>`.
- **Verdicts:** `allow`, `sandbox(profile)`, `ask(lane="now")`, `deny(reason)` (plus optional `classify(system1_policy)` once Tier 2+3 classifiers land in M5; defaults to `ask(lane="now")` until backed).
- **Usable, Scoped Monotone `TaintLevel` (`TrustedUser` | `LocalRepo` | `UntrustedExternal`):**
  - `turn_taint` is computed strictly over **currently materialized prompt tokens (Tier 1+2)**, never `History`.
  - Under `UntrustedExternal`: local worktree edits (`hashline`/`apply_patch`) and `cargo test` remain permitted **inside `worktree-rw + net-disabled` sandbox** (with credentials `/dev/null`-mounted) to avoid approval fatigue; **egress, `host-full`, credential paths, protected `core/*` paths, AT-SPI input, and `intention_set`** are unconditionally attenuated to `ask(lane="now")` or `deny`.
  - Untrusted ingestion (`web_fetch`, untrusted `mcp:*`) can run in a quarantined read-only subagent or stage into `external:<source>`. One command **`/clean`** unmounts `external:*` and performs a hard Tier 1+2 rebase to drop tainted tokens from `Present` while preserving `History`.
- **Inline Rejection Feedback (`Copilot CLI`):** Denied actions return the policy/user reason inline as a `tool_result` so the model adapts cleanly.

### 8.2 Sandboxing, Precision Secret Redaction & Operational Safety
- **Linux Sandboxing (`bwrap` / Landlock):** Probe `bwrap` (`userns` / Ubuntu AppArmor check) and Landlock ABI on startup; **fail closed** (never silently fall back to unsandboxed host execution). Profiles: `readonly`, `worktree-rw`, `net-disabled`, `host-full`.
- **Secrets & Environment Hygiene:**
  - `env_clear()` + strict allowlist on *all* spawned children (tools, hooks, MCP servers). LLM API keys stay in OS keyring / daemon memory, never in child `environ`.
  - Default-deny / `/dev/null` bind-mounts in sandboxes for `~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.kube`, and browser auth profiles unless explicitly approved via `Now`.
  - **3-Tier Precision Secret Redactor (Zero Hash Corruption):** Runs pre-History and pre-Provider using: (1) known structured token prefixes/PEMs (`sk-ant-`, `ghp_`, `AKIA`, `-----BEGIN .* PRIVATE KEY-----`, `Authorization: Bearer`, URL `user:pass@`), (2) exact-match Aho-Corasick trie over daemon-held env/keyring secrets (100% precision), and (3) entropy **only** next to credential key-context (`api_key=`, `token:`, `.env`) with explicit exclusions for pure hex `[0-9a-fA-F]{32,128}`, UUIDs, `sha256-`/`blake3:`, and `checksum =`.
- **MCP Discovery Pinning:** Verify `(server, tool_name, sha256(description + inputSchema))` **at discovery / `tool_search` time** before admitting any tool description into Tier 2 (stopping description-level prompt-injection rug-pulls before `call_deferred` is ever invoked).
- **Durable Receipts & Crash Recovery:**
  - Every external action records a `Planned` receipt (including child **PGID**) before dispatch, updated to `Observed` or `Indeterminate`.
  - Daemon sets `PR_SET_CHILD_SUBREAPER`, holds `daemon.lock` (`flock` + PID), enforces `0600` + `SO_PEERCRED` UID match on the Unix socket, kills orphan PGIDs on shutdown/crash, reconciles unresolved `Planned` receipts into `Indeterminate` `tool_result`s, and catches up/truncates the JSONL mirror on startup.

### 8.3 Computer-Wide Tools in v1 (`agd-runtime`)
1. **Shell & Process Runner:** Sandbox-profile aware, streaming bounded output, PGID cancellation.
2. **Filesystem, `hashline` / `apply_patch` & External-Drift `TurnDiffTracker`:** Short content hashes per line (`42:f1`) auto-reject stale edits. `TurnDiffTracker` diffs `(turn_epoch_baseline, live_disk)` via `(mtime, size, blake3)` before `PreTurn` and after mutating `bash` commands so external IDE/`cargo fmt` edits never cause silent drift.
3. **Live Disk Search (`rg` + `git`):** Fast `ripgrep` + `git status`/`diff` directly against the active working tree or worktree.
4. **MCP Client (`rmcp` over Tokio):** Stdio & Streamable HTTP with discovery SHA-256 pinning and `tool_search` / `call_deferred`.
5. **Linux Desktop / GUI Control (`agent-sh/computer-use-linux` in v1):** Managed stdio MCP server using **AT-SPI semantic accessibility trees** + compositor-aware window targeting + **single-round-trip post-action verification** + visual safety indicator. **Safety default:** runs inside `agent-workspace-linux` (isolated hidden desktop) or strict **window-class allowlist** (default-deny terminals, auth browsers, password managers, `agd` TUI).

---

## 9. Subagents, Swarms, Concurrency & TUI

- **Blocking `aex` Actor + Readers:** `agd-runtime` owns a single dedicated blocking actor thread holding all single-writer `Present<Stored<StdDir>>` handles, batching non-critical raw writes (`fsync` strictly on `Planned` receipts and turn commits). Once `aexistence` adds read-only `ReadPresent` over `(&Snapshot, &dyn TraceRead)` (Brief #3), concurrent Tokio tasks will also query consistent multi-shard `Reader` snapshots directly.
- **Isolated Subagents & Dirty-Aware Git Worktrees:**
  - Subagents run in isolated `agent:<id>` child `Present`s with minimal shard cuts, typed non-recursive roles (`explore`, `plan`, `coder`, `desktop`, `verifier`), and optional per-worker step, token and wall-time limits. Ordinary workers run to completion by default. Swarms enforce a shared token and wall-time budget. A coder can select an opened writable Git project with the `repo` argument.
  - Coding subagents get isolated git worktrees initialized from **`git diff --binary HEAD`** (capturing staged + unstaged + binary edits) plus allowlisted untracked files (explicitly excluding `.env`/keys), using `sccache` or CoW `reflink` `target/` pre-seeding to avoid `.cargo-lock` serialization or multi-GB duplicate builds. Non-git directories serialize or use CoW workspaces.
  - Completed changes pass through a serialized **3-way merge gate** `(base_snapshot_tree, live_parent_tree, subagent_tree)` (escalating conflicts to `Now` instead of clobbering a dirty main tree).
- **hand-rolled ANSI diff-renderer TUI (`agd`):**
  - **Three Attention Lanes (`aperture`):** `Now` (blocking approvals, escalations, conflicts), `Next` (completed subagent/swarm outputs), `Ambient` (mounted shards, `standing`, active workers, KV cache hit %, billed USD).
  - **Two-Queue Steering (`Pi`):** `Enter` = `steer` (cancels remaining queued tool calls with synthetic `cancelled_by_steer` results after the current tool finishes); `Alt+Enter` = `followUp` (runs after active loop finishes).
  - Detach-safe with bounded active-turn ring buffer replay on reconnect.

---

## 10. Re-Sequenced Delivery Roadmap (Prove Early, Stay Lean)

| Milestone | Scope | Gate / Proof |
|---|---|---|
| **M0 — Workspace & `agd-aex`** | 5-crate Cargo workspace scaffold, `agd-aex` `Store<StdDir>` + LRU `ShardPool` (setting `set_similar`/`set_compressed`/`enable_mapping` before the first write), `continuum` + lightweight `project:<repo_id>` + `agent:<id>`. | Unit + crash/restart + FD-bound tests pass against local `aeXistence`. |
| **M1 — Materializer, Core Providers & Hook Runner** | `agd-core` Wire State Machine + Tier 0/1/2 Materializer (epoch-immutable Tier 2, rolling BP 3, 3-trigger rebase, deterministic elision, reasoning-block handling, `TurnDiff` drift checks); `AnthropicDialect` + `ChatCompletionsDialect` (Local + Synthetic); 4 core tools (`bash`, `hashline`/`apply_patch`, `rg`, continuum tools); generic hook runner (`Wake`, `PreTurn`, `Stop` vs `PostYield`, `Sleep`, synchronized JSONL mirror) + lock-free `agd infer --no-hooks`. | End-to-end headless turn + hook chain passing with verified `cache_read` hits, zero BP 3 busting across turns, and zero HTTP 400s on `steer`/crash/blocked `Stop`. |
| **M2 — Empirical A/B/C Benchmark (Early!)** | Headless evaluation harness comparing **(A)** linear transcript vs. **(B)** naive `Present` vs. **(C)** Cache-Aware `Present` on multi-file coding + long-horizon continuity tasks. | Measured whole-run billed USD, KV cache hit %, latency, and solve rate validate `Resolve` before building heavier surfaces. |
| **M3 — Daemon, Protected Kernel, Remaining Providers & TUI** | `agathodaemond` (`daemon.lock`, `SO_PEERCRED`, `PR_SET_CHILD_SUBREAPER`, receipts), `policy.toml` + scoped `TaintLevel` + `/clean` + 3-tier secret redactor + fail-closed `bwrap`/Landlock, `OpenAiResponsesDialect` + `GeminiDialect`, and hand-rolled ANSI diff-renderer TUI (`Now`/`Next`/`Ambient`, `steer`/`followUp`). | Daily-driver TUI + daemon surviving `SIGKILL` recovery with clean policy enforcement and zero hash-corrupting redaction false positives. |
| **M4 — Subagents/Swarms, MCP, Desktop v1 & Intentions** | Isolated `agent:*`/`swarm:*` child `Present`s + dirty-aware git worktrees (`git diff --binary HEAD`, 3-way merge gate, CoW/`sccache`), `rmcp` MCP client (discovery SHA-256 pinning + `tool_search`/`call_deferred`), `computer-use-linux` AT-SPI desktop (isolated desktop + window allowlists), external event triggers / Intentions scheduler + zero-cost Rest. | Parallel swarm + live MCP + AT-SPI desktop action running cleanly under `policy.toml`. |
| **M5 — Phase 2 Extensions (Data-Driven Only)** | 3-tier System-1 calibrated classifier (`strands-decider`/Jev + Henning gate), `Sketches` derivation recall (if cross-month eval needs it), idle `FrontierMemory` dreaming consolidation, `gortex`-style `preview_edit` in `Future`, `harness2` budgeted self-evolution. | Only built where M2–M4 telemetry demonstrates clear value. |

---

## 11. Apperception: Jarvis, the small decider (planned)

*Added 2026-12-01. A planned component, not built. The name is the owner's; it is our own design and uses nothing from the OpenJarvis project.*

### 11.0 The mind's faculties (the owner's framing, 2026-12-02)

The system is a mind, and Jarvis with its small model is its **apperception**: the faculty that is always deciding what the mind attends to. The term fits in three senses, and each one is a design rule.

| Sense | In the system |
|---|---|
| **Focus within a field** (Wundt: contents enter the focal point of consciousness from a wider field) | The Present is the field, held coarsely; the focus is what is shown in full. Apperception decides what is at the focus, what stays in the field, and what returns to memory. It owns a level of detail for every item, and the materialiser builds the prompt from those levels. |
| **Assimilation** (Herbart: the new is taken in by what is already known) | Every new result is related to memory before it enters context: unchanged, changed in this way, new. Deterministic where it can be (residual reads, delta output); the small model where meaning is involved. |
| **Unity** (Kant: the one "I" that accompanies every representation) | There is one apperception per mind, not one per thread. It is what makes many threads one mind: it routes requests to threads, gives them the same core, and carries what one learns to where another needs it. |

The other faculties, for orientation:

| Faculty | Component |
|---|---|
| Senses and hands | Golem and the effector |
| Perception | Deterministic shaping of what comes back: trimming, redaction, hashing |
| **Apperception** | Jarvis: rules, and a small model (section 11.5) |
| Thought | The large model, working in the context apperception gave it |
| Memory | aeXistence: History, Present, Future |
| Limits | The permission engine and the policy layer. Not part of apperception: attention decides what is looked at, never what is allowed |

Two consequences. First, **always deciding does not mean always running**: apperception is driven by events (a message, a result, a file changing, a thread finishing), never by a clock, so an idle mind still costs nothing. A small model that runs locally in milliseconds is what makes it affordable to consult on every event rather than only when the rules are unsure. Second, apperception is the part of the mind most able to make it wrong without anyone noticing, because thought only sees what it is shown; that is why its decisions are recorded, measured per kind, and introduced in order of risk (11.6).

### 11.1 What it is

The mind (the large model working through the Continuum) is expensive and should spend its tokens on the work. Around that work sit many small decisions that do not need it: who should do this, what belongs in context, is this safe, is this finished, what is this thread called. **Jarvis is the one place those decisions are made**: a service inside the daemon that answers small, typed questions quickly and cheaply. The mind is the cortex; Jarvis is the reflexes.

It generalises the existing three-tier turn decider (`agd-core/src/decider.rs`): rules first, a small model only when the rules are unsure. Today that decider answers one question (which model tier and tools for this turn). Jarvis answers many, through one interface.

### 11.2 The interface

Every question has the same shape:

| Part | Meaning |
|---|---|
| A typed question with a **closed set of answers** | `Route{…}` → agent type, tier; `Belongs{…}` → thread id or new; `Destructive{…}` → yes, no, unsure. Never free text that is acted on. |
| Rules | A deterministic answer with a confidence. Free and instant. Most questions end here. |
| A small model | Asked only when the rules are unsure, with a deadline of a few hundred milliseconds. |
| A fallback | What happens on timeout, a malformed answer or low confidence. Always the cautious choice. |
| A record | Question kind, the question's inputs and options, the answer, who answered (rules or model), confidence, time, and later the outcome. It holds the user's words, so it lives in its own History, never mounted and never part of telemetry; telemetry gets the counts only. This is the future training and evaluation set (`agd apperception export`). |

### 11.3 Where it sits

| Area | Decisions | Replaces today | Risk if wrong |
|---|---|---|---|
| **Chores** | Thread and turn titles, one-line activity and progress text, upward summaries, notification wording | The mind writing them, or nothing | Low: cosmetic |
| **Routing** | Agent type, model tier, skills shortlist, tool subset, which thread a request belongs to | Rules only; one model for everything | Medium: a hard task on a weak worker. Mitigated by "doubt goes up" and re-running one level up on failure signs |
| **Context** | What to recall from memory, what a rebuild may drop, what from a turn is worth keeping as durable memory, compaction summaries, which lines of a large output matter for this task | Fixed rules and deterministic trimming | High for quality: the mind works on what it is given. Introduced last, one decision at a time, each behind an experiment |
| **Safety, as a second opinion** | Is this command destructive, is this page action irreversible, does this outside text try to instruct the mind | Pattern lists | Low by construction: Jarvis may only **add** caution (turn an allow into an ask, mark content untrusted). It can never grant, approve or lower a mode |
| **Supervision** | Is the task actually finished before stopping, is a worker looping or failing and should be re-run higher, is a scheduled intention still relevant | Stop hooks and rules | Medium: a wrong "not finished" costs a retry; a wrong "finished" is caught by the user |
| **Housekeeping** | "This was done twice, save it as a skill", duplicate skills, a password typed into the conversation, a plain-language request that is really a command | Nothing | Low |

### 11.4 Rules it lives by

1. **Never on the path of a guarantee.** Permissions, the sandbox, site binding of passwords and the wire state machine stay deterministic code. Jarvis advises; where safety is concerned it can only make things stricter.
2. **Never blocks.** Deadline, then the fallback. A slow or absent Jarvis makes the system slightly less clever, never stuck.
3. **Sees little.** Each question carries only what it needs (the request, an index of names and descriptions, sizes), not the conversation or file content, except the context decisions, which are scoped per question and stated in the spec for each.
4. **Counts against us.** Every Jarvis call is recorded under its own role and added to the actual side of the savings estimate. It has to pay for itself.
5. **Measured per decision kind.** `/agatho` shows, for each kind: how often rules answered and how often the model, cost, latency, and outcomes. A decision kind is switched on for real work only with an experiment arm that shows it helps.

### 11.5 Where the small model runs

In order of when each becomes sensible:

1. A cheap hosted model on the user's own key (the flash tier). Works today through `decider.router_model`.
2. A small model on the user's machine, reached through golem, for users who run one. Needed for the safety second opinions to stay on the machine with the guard.
3. **Our own small model**, trained on the recorded decisions and their outcomes. Decided 2026-12-02: we design our own rather than depend on a closed engine; the staged plan is `docs/specs/APPERCEPTION-MODEL.md`. This is what makes the system improve with use. On a hosted service it runs on our servers, so it is a cost per tenant that the savings it produces must exceed; it is trained only on data whose owner agreed.

### 11.5.1 Candidate small model: Needle (noted 2026-12-02; spike in `research/needle-spike/REPORT.md`)

Cactus Compute's Needle is built for exactly the shape of Jarvis's questions: given a small set of functions it picks one and fills its arguments, returns nothing when none fits, reports a confidence, does schema-bound extraction whose output always parses, and gives text embeddings. It is 29 to 121 million parameters in an 8 to 29 MB file, runs on a CPU (the vendor quotes hundreds to thousands of tokens per second on a Raspberry Pi 5), and can be fine-tuned with LoRA. That would let Jarvis run inside the daemon and inside golem with no model call to a provider at all.

How it would map: routing and thread choice as function selection with the confidence deciding "doubt goes up"; skills shortlist, thread matching and recall relevance on its embeddings; titles, plan steps and "this plain sentence is really a command" as extraction; the safety second opinions on the user's machine, since it is small enough to ship with golem.

Open before it can be relied on, from the vendor's page and one web search:
- **Licence.** Sources disagree (Apache 2.0, MIT, and an older note of a source-available engine licence). The actual licence files for the current weights and engine must be read.
- **Integration.** The official interface is a Python package and a CLI. The daemon and golem are Rust; a C interface or a Rust binding has to exist or be written. A third-party Rust runtime exists for an older release.
- **Claims.** The accuracy claims are the vendor's, shown as charts; the page itself says tool sets should stay small and that results are best on narrow tasks after fine-tuning. It must be measured on our own recorded decisions, per decision kind, like any other Jarvis model.

**Spike result (2026-12-02).** Licence: weights, prebuilt engine and Python package are Apache-2.0 (the conflicting older notes are from earlier versions); the engine's source is not published. Integration: an official C interface exists and a small Rust proof over it ran here: 17 ms load, about 80 MB resident, about 80 ms per function selection, about 8 ms per embedding. On five test sentences it selected correctly, including returning nothing for an off-topic one, but its confidence was erratic (0.15 on a correct call), and raw embedding similarity barely separated related from unrelated text. It emits only calls and typed fields, so it does not fit the chores (titles, summaries). Uploading data to the vendor's platform gives them the right to train on it; fine-tune locally.

**Decision.** Needle is kept as a baseline to beat, not adopted as a dependency.

None of this changes the order below: the interface and the record come first, so that any small model, this one included, can be measured against the rules and against a hosted cheap model.

### 11.6 Order of introduction

1. The interface and the record, with the existing turn decision moved onto it (no behaviour change).
2. Chores: titles, activity lines, summaries. Pure saving, no quality risk.
3. Routing: agent types, tiers, skills, threads (`docs/specs/SKILLS-AND-AGENTS.md` section 10, `docs/specs/THREADS.md`).
4. Safety second opinions, with the permission engine and the browser.
5. Supervision.
6. Context decisions, one at a time, each with its own experiment.
7. Our own model, once enough recorded decisions exist.
