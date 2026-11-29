# `aexistence` Requirements Brief from `agathodaemon` (v3)

*Consumer brief for `/home/nathias/Code/aeXistence` (`cnt` → `aex`), fact-checked against `cnt`, `cnt-core`, and `cnt-trace` internals. Every request is strictly a **universal, I/O-agnostic or store-level primitive** — no LLM, prompt, token, permission, or harness logic belongs in `aexistence`.*

---

## Context: How `agathodaemon` Uses `aexistence`

`agathodaemon` is a long-running local Rust daemon (`agathodaemond`) hosting a single lifelong **Continuum** (`Present`) that dynamically mounts and unmounts domain, project, topic, and subagent/swarm Histories inside one `Store<StdDir>`.

Hottest paths:
1. Mounting/unmounting/refreshing `link`s across shards (`project:*`, `topic:*`, `agent:*`, `swarm:*`), using `arise_in_place` for mutable keys and chronological `stream/<u64_be>` keys for append-only streams.
2. Reading bounded slices of composed views and recent single-History tails (`Order::TimeDesc` already gives O(N) tail reads for single Histories).
3. Serving concurrent read-only queries (materialization, subagent reads, TUI projections) from frozen `FileTrace::reader()` snapshots without blocking the single-writer actor.
4. Managing hundreds to thousands of Histories in one `Store` over months while bounding open file descriptors (**`6–8 + 3S` FDs** per open `FileTrace` with `S` sealed segments).

---

## P0 — Critical for a Long-Running Daemon

### 1. Resolve the rare `SIGSEGV` (Chunk 75, `plans/75-segfault.md`)
- Two non-reproducing signal-11 crashes occurred in `conformance_file` (safe sort) and `file_behaviour` (**"on disk, no mapping"**) under heavy memory pressure near OOM kills.
- **Why P0:** `agathodaemond` holds the user's lifelong Continuum; an unexplained `SIGSEGV` in safe file-trace code is a store-trustworthiness blocker.

### 2. Finalize crate & module rename (`cnt` → `aex` / `aexistence`)
- Push the final crate names (`aex`, `aex-core`, `aex-trace`, `aex-sync`, `aex-sync-net`) so downstream Rust workspaces can depend on stable paths/names.

---

## P1 — High-Impact Universal Primitives

### 3. Read-only `Present` query surface over `(&Snapshot, &dyn TraceRead)` (`ReadPresent`)
- **Current gap (`cnt/src/present.rs:12`, `cnt-trace/src/file/mod.rs:3974`):** `Reader<D>` implements `TraceRead` only (not `Trace`), while `Present<T: Trace>` owns `view`, `request_view`, `request`, `latest`, `value_now`, `future`, and `standing` (`view::walk` is `pub(crate)`).
- **Verified low implementation cost:** `view::walk`, `seen_facts`, `read_hash_at`, `future_at`, and `wanted_at` already take `(&dyn Histories, Root<'_>)`, and `links: OnceLock<LinkSet>` is already `&self` + `Send + Sync`.
- **What we need:** A read-only `ReadPresent<'a>` (holding `(&Snapshot, &'a dyn TraceRead)` + optional `OnceLock<LinkSet>`) exposing `request`, `view`, `request_view`, `latest`, `value_now`, `future`, and `standing` (read-only; no `compute`/`refresh`). Callers bundle frozen `Reader<D>` snapshots for all mounted links into `&dyn Histories` so cross-shard reads stay consistent and safe against concurrent `ShardPool` eviction or `reclaim()`.

### 4. `Present::into_trace(self) -> T` (for verified `Stored::release()`)
- **Current gap (`cnt/src/present.rs:13`):** `Present<T>` owns `trace: T` privately with no consuming unwrap method, blocking callers from extracting `Stored<StdDir>` to call `Stored::release() -> Result<Released { len, digest }>`.
- **What we need:** `pub fn into_trace(self) -> T` on `Present<T>` (ensuring any clean teardown + `Stored::release()` synchronously drops all `6–8 + 3S` FDs and the writer lock).

### 5. Streaming bounded `request_view` with a compact `Region` / seen-key cursor
- **Clarification vs. `Present::request`:** Verified that `Order::TimeDesc` on `Present::request` **already** gives O(N) reverse-time tail reads for single-History streams (`stream/<u64_be>`).
- **Remaining gap (`cnt/src/view.rs:945-1041`):** `Present::request_view` over composed `link` views still calls `walk()`, collecting and sorting **all** matching rows into `Vec<Owned>` before applying `Bound { max_facts, max_bytes }`, and returns `partial: Vec<SeenPoint>` (O(remaining) allocation). Also, `Order::TimeDesc` on `request_view` only reverses `time` at the 4th tuple element, not seen-key order.
- **What we need:** Early-stopping/streaming `request_view` over a `Region` + `PropSet` (supporting `KeyAsc` and optional `KeyDesc` over a prefix `Region`) that stops once `max_facts`/`max_bytes` is hit and returns a compact resumable `Option<Region>` / seen-key continuation instead of `Vec<SeenPoint>`.

### 6. Pre-first-write & persisted per-History options on `Stored<D>` / `FileTrace<D>`
- **Current gap (`cnt-trace/src/store.rs:392-407, 475-477`, `cnt-trace/src/file/mod.rs:682-684, 1487`):**
  - Before entry 1 is written, `Stored::trace_mut()` returns `None`, so `set_similar`, `set_compressed`, `enable_mapping`, and `set_durability` cannot be configured before entry 1.
  - All four settings are currently **in-memory only** and reset whenever a History is closed and reopened by an LRU handle pool.
- **What we need:**
  - Pre-first-write configuration setters directly on **`Stored<D>`** (queued in memory until `Stored::files()` initializes `FileTrace` — no global `Store`-wide schema!).
  - Persistence of `packed` (`set_compressed`), `similar` (`set_similar`), `enable_mapping`, and `durability` hints (in `MANIFEST` outside the digest, or reopen options on `Store::writer`/`reader`) so reopening a History preserves its storage/mapping settings cleanly.

### 7. Lightweight `Store::stat(id)` & `Store::lock_info(id)` (without opening `6–8 + 3S` FDs or dropping `fcntl` locks)
- **Current gap (`cnt-trace/src/store.rs`, `cnt-trace/src/file/mod.rs`):** Opening a non-empty `FileTrace` opens **`6–8 + 3S` OS FDs**.
- **What we need:**
  - `Store::stat(id)` returning cheap metadata (`length`, `floor`, `digest`, sealed segment count, approximate on-disk bytes, writer-held status) by reading `MANIFEST` / `WRITER` without retaining open FDs.
  - `Store::lock_info(id)` exposing writer name / PID for crash diagnostics.
- **Critical POSIX constraint:** Must **never** open and `close()` an `fcntl`-locked file from inside the same process that holds the writer lock (POSIX `close()` silently drops process-wide `fcntl` locks on that inode!). Use `flock(2)`, the in-process `Store` registry, or read-only `MANIFEST` reads; document that on-disk `MANIFEST` lags behind un-flushed batched writes.
- **Empirical POSIX `fork()`/`execve()` race note (`cnt-trace/src/store.rs:497-516`):** In `Stored::files()`, `let g = lock::writer(&d)?; ... drop(g); FileTrace::create_as(d, ...)` releases `LOCK` and immediately re-acquires it via non-blocking `try_lock()`. In a multi-threaded daemon that spawns subprocesses (`git`, `/bin/sh`, MCP servers), a sibling thread calling `fork()` during `g`'s lifetime momentarily inherits the open file description until `execve` triggers `FD_CLOEXEC` (~10–50 µs), causing `FileTrace::create_as` to fail spuriously with `Error::Invalid("locked")`. Adding a short retry loop (like `store_lock` at `store.rs:260`) or passing `g` directly into `FileTrace::create_as` eliminates this race (`agd-aex` currently retries `Invalid("locked")` with a short backoff).
- *(Intentionally **not** asking for `Store::set_max_open_readers` — FD eviction belongs strictly in `agd-aex`'s `ShardPool`.)*

### 8. Sound view-level diff (`view_diff`) with O(1) unchanged-subtree skipping
- **What we need:** Given two root states `(old_root, new_root)` over composed `link` views, compute added/changed seen rows and removed seen keys/points (including **unshadowing**: removing a parent override reveals the underlying link's value rather than emitting `Removed`).
- **Soundness constraints (verified against `cnt/src/view.rs` & `TraceRead::pruned`):**
  - O(1) skipping of an identical `LINK` `(history, time)` at mount prefix `s` is sound when:
    1. Local parent overrides / colliding sibling links under `s` are checked/diffed separately;
    2. `old_pruned.intersect(&mounted_present) == new_pruned.intersect(&mounted_present)` (already cheap via `TraceRead::pruned() -> &Extent` — O(1) when empty, avoiding false invalidation from unrelated prunes outside `mounted_present`) and `floor <= time`; AND
    3. For transitive nested `LINK`s (`continuum → swarm → agent`) across two different `Histories` snapshots, nested links are verified recursively (O(# of links), still O(1) w.r.t. data).

---

## P2 — Lifelong Scale & Wave 31 Roadmap

### 9. Chunks 76 & 77 (already planned in Wave 31)
- **Chunk 76 (`plans/76-never-kept.md`):** `never_kept` products + distinct `Error::Differs` on non-repeatable `remake`.
- **Chunk 77 (`plans/77-cost-on-record.md`):** Side-car execution cost-on-record beside the trace (outside digest) for cost-weighted `reclaim` and budgeted `compute_ahead`.

### 10. Selective property-scoped pruning & `reclaim` ergonomics
- Confirm fast `prune(Form)` over a single property (e.g., pruning bulky `raw` props in completed `agent:*` Histories while keeping `text`/`result`/digests/provenance intact) followed by `reclaim()` freeing the bytes.

### 11. Optional persisted, droppable `Sketches` / VP-tree cache (defer until proven needed)
- `cnt/src/near.rs` currently keeps `Sketches` purely in memory and rebuilds by scanning `arises` on restart (indexing operator derivations only). If cross-month `nearest` recall becomes a startup bottleneck at scale, an optional derived/droppable cache file (outside the digest, like `.idx`) would avoid cold scans.

---

## Explicit Non-Requests (Must Stay Out of `aexistence`)

To keep `aexistence` minimal, fast, and universal, `agathodaemon` explicitly does **not** ask `aexistence` for:
- Token counting, LLM prompt serialization, KV-cache breakpoint logic, or compaction heuristics (`agd-core` owns `Resolve`).
- Async/Tokio runtime dependencies or network/LLM provider clients inside `cnt`/`cnt-core`/`cnt-trace` (`agd-runtime` wraps `aexistence` in a blocking actor).
- Access control, taint tracking, capability policies, or sandboxing (`agd-core` / `agd-runtime`).
- Global `Store`-level property schemas or human-readable shard names (`agd-core` stores the slug → `HistoryId` registry in `continuum`).
- Per-link `latest_at` normalization in views (unnecessary under `arise_in_place` + unique chronological stream keys).
- Internal `Store` reader-FD LRU eviction (`agd-aex` owns `ShardPool`), `Store` change callbacks (single-writer actor already sees every write), or mid-`reclaim` cooperative abort flags.
- Stochastic/non-deterministic operator semantics (`agd-runtime` handles nonces, persistence, and external receipts above `aexistence`).
