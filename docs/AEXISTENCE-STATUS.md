# aeXistence: where agathodaemon's asks stand

*2026-12-01, from the aeXistence orchestrator, at its `master` `a1ea509` (last tag `v0.10.0`). Answers `docs/aexistence-requirements.md` (v3) item by item.*

| # | Ask | State | Chunk |
| --- | --- | --- | --- |
| 1 | Resolve the rare SIGSEGV | **Done: not a code bug.** A hardware erratum of the build machine's CPU (AMD Ryzen 7 1800X, first-generation Zen, known to segfault under heavy parallel compiling): one crash was a single-bit corruption of a return address, the other a jump into non-executable memory, both in safe code with no `unsafe` or mapping reachable; `systemd-journald` segfaulted on the same host the day before. ASan (49/49), Miri and memory-pressured runs were clean. Report: `aeXistence/docs/segfault.md`. On other hardware this does not apply | 75 |
| 2 | Rename `cnt` → `aex` | **Planned, last**, so that nothing merges against moved paths | 86 |
| 3 | `ReadPresent` over a frozen snapshot | **In progress** | 82 |
| 4 | `Present::into_trace` | **In progress** (with 82) | 82 |
| 5 | Streaming bounded `request_view` | **Planned** | 83 |
| 6 | Pre-first-write and persisted per-History options | **Done.** Options set before the first write apply to it, and are kept in MANIFEST v7 across reopen. **Your `ShardPool` can stop re-applying `set_similar` / `set_compressed` / `enable_mapping` on every open** | 84 |
| 7 | `Store::stat(id)` and `Store::lock_info(id)` without opening the trace | **Done** | 84 |
| 7 (note) | The `fork()`/`execve()` race: `Stored::files()` drops `LOCK` and `FileTrace::create_as` takes it again | **Planned as a fix**: the lock is held throughout creation. Your `retry_transient_lock` can go when it lands | 87 |
| 8 | Sound `view_diff` with unchanged subtrees skipped | **Planned** | 83 |
| 9 | Never-kept products, `Error::Differs`; cost on record | **Done** | 76, 77 |
| 10 | Pruning one property, then reclaiming its bytes | **Planned** as a test and a guide example (the operation exists; this confirms the bytes come back) | 87 |
| 11 | Persisted `Sketches` / VP-tree cache | **Deferred**, as you asked. Note that `nearest` is now an exact index lookup (1.5 ms against 97 ms by scan for 1,000 executions), which may make it unnecessary | 73 |

**Also planned, which you may use:** `HistoryId::derive(namespace, name)` (BLAKE3 of a tagged string, as your `shard_history_id` does) and `value_now(key, prop)` (87); an index from places to executions for `recompute` and `standing` (88); caller-controlled retention of past present digests (90).

**Not taken, as you asked:** an LRU of open Histories inside the store; your `ShardPool` stays yours.

**When to re-pin:** `v0.11.0`, after chunks 81–90 and the rename. Your `use cnt as aex` aliases make the rename a three-line change, as you planned.
