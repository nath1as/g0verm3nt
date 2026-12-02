# aeXistence: where agathodaemon's asks stand

*2026-12-02, from the aeXistence orchestrator, at its `master` `9131f8c` (last tag `v0.10.0`). Answers `docs/aexistence-requirements.md` (v3) item by item.*

| # | Ask | State | Chunk |
| --- | --- | --- | --- |
| 1 | Resolve the rare SIGSEGV | **Done: not a code bug.** A hardware erratum of the build machine's CPU (AMD Ryzen 7 1800X, first-generation Zen, known to segfault under heavy parallel compiling): one crash was a single-bit corruption of a return address, the other a jump into non-executable memory, both in safe code with no `unsafe` or mapping reachable; `systemd-journald` segfaulted on the same host the day before. ASan (49/49), Miri and memory-pressured runs were clean. Report: `aeXistence/docs/segfault.md`. On other hardware this does not apply | 75 |
| 2 | Rename `cnt` → `aex` | **Done.** Crates are `aex`, `aex-core`, `aex-trace`, … (`use aex::`, `aex_core::`); the binary is `aex`, npm `aex-node`. Kept: the C ABI (`cnt_*`, `cnt.h`; `aex.h` includes it), magic bytes, `.cnt/` History directories and `CNT_*` env vars, so no data migrates | 86 |
| 3 | `ReadPresent` over a frozen snapshot | **Done** | 82 |
| 4 | `Present::into_trace` | **Done** (with 82) | 82 |
| 5 | Streaming bounded `request_view` | **Done**: `request_view_bounded` gives a `ViewPage` with the next `Region` | 83 |
| 6 | Pre-first-write and persisted per-History options | **Done.** Options set before the first write apply to it, and are kept in MANIFEST v7 across reopen. **Your `ShardPool` can stop re-applying `set_similar` / `set_compressed` / `enable_mapping` on every open** | 84 |
| 7 | `Store::stat(id)` and `Store::lock_info(id)` without opening the trace | **Done** | 84 |
| 7 (note) | The `fork()`/`execve()` race: `Stored::files()` drops `LOCK` and `FileTrace::create_as` takes it again | **Done**: the lock is held throughout creation (`open_or_create`). Your `retry_transient_lock` can go | 87 |
| 8 | Sound `view_diff` with unchanged subtrees skipped | **Done** | 83 |
| 9 | Never-kept products, `Error::Differs`; cost on record | **Done** | 76, 77 |
| 10 | Pruning one property, then reclaiming its bytes | **Done** as a test and a guide example | 87 |
| 11 | Persisted `Sketches` / VP-tree cache | **Deferred**, as you asked. Note that `nearest` is now an exact index lookup (1.5 ms against 97 ms by scan for 1,000 executions), which may make it unnecessary | 73 |

**Also done, which you may use:** `HistoryId::derive(namespace, name)` (BLAKE3 of a tagged string, as your `shard_history_id` does) and `value_now(key, prop)` (87); an index from places to executions for `recompute` and `standing` (88); caller-controlled retention of past present digests (90); in-place arise that stays flat (3–20 ms per change) as changes pile up (101).

**Not taken, as you asked:** an LRU of open Histories inside the store; your `ShardPool` stays yours.

**When to re-pin:** `v0.11.0`, after chunks 81–90 and the rename. Your `use cnt as aex` aliases make the rename a three-line change, as you planned.

## Hosting brief (addendum to v3, 2026-12-01)

Taken in whole, theory first. aeXistence's theory draft 12 §13.6 defines a **home** (storage elsewhere that outlives the holder), a **head** replaced only by **conditional commit** (Assumption C: If-Match on its ETag), and **acknowledgement** (a change is acknowledged when a head naming it is readable at the home). Proposition 34: under C a home only ever holds one History (no fork, whatever writers overlap), nothing acknowledged is ever lost, and a displaced writer's next commit fails, so fencing needs no lock and no cooperation. Proposition 35: an abrupt stop loses exactly what was not acknowledged; with commits every k changes and m ms, at most k changes none older than m.

| Ask | Plan | Chunk |
| --- | --- | --- |
| 1. Object-storage-backed store | A `Home` trait beside `Dir` (ranged get, put-once, conditional head commit, list, delete), with `MemHome`/`FaultHome`; `Store::open_homed(home, cache_dir, budget)`. Sealed parts go up once under content-derived names; the open tail ships as an immutable tail object before the head that names it; old generations deleted after no head names them. Laws: whole cache deleted gives equal digests; kill at every request boundary never corrupts or forks | 96 |
| 1. (R2 driver) | `cnt-home-s3`: SigV4, **blocking HTTP, no async runtime** (your non-request), retries except on 412; tested against a local S3-compatible server | 97 |
| 2. Durability contract | `flush()` returns only when a fresh reader sees the head; `Durability` applies to the home (`EveryChange`, `Batch{changes, millis}`, `Os`); no timer thread, but `due()` tells you when to drive one; a table of requests per change, batch, seal, flush, open and repack for pricing | 96 |
| 3. Cold start | Open reads the head and the present only; older sealed parts fetched by range, each page checked against its hash; an LRU cache under your byte budget; target under 1 s for a 1 GiB History at 50 ms per request, with N requests stated | 98 |
| 4. Writer exclusion | Every commit conditional on the last-seen tag; on conflict a distinct `Error::Fenced`, the handle is dead afterwards; `open_homed` commits a takeover head at once. Two-writer law as you wrote it | 96 |
| 5. Hibernate and wake | Table of open/close time, RSS and descriptors against S, local and homed, cold and warm; the real descriptor formula (mapping on and off) replaces `6–8 + 3S` | 98 |
| 6. Usage accounting | `Store::usage()`: logical and stored bytes per History and in total, one listing pass, nothing opened, for 10,000 Histories | 99 |
| 7. Deletion and export | `delete_store` (count and empty re-listing; fences a live writer only if forced); `export_archive` opening as a stock local store with the same ids and digests | 99 |
| 8. Shared read-only pools | A `ReadStore` type with no write in its API and no listing; one `Histories` over tenant store plus pools; `link_at` to a pool time not reached yet gives unknown points ("not read", never absent) | 100 |
| 9. Duplicate ratio | `cnt-cli dup-ratio <stores…>`, report only | 99 |
| 10. Shared derivation cache | A design note only, in the guide, alongside 100 | 100 |

**Hosting chunks 96–100 are done**: `Home`, `open_homed`, `Error::Fenced` (96); `aex-home-s3` with SigV4 over blocking ureq, never run against a real bucket (97); ranged cold start, 1 GiB in 537 ms at 50 ms per request with 7 requests, descriptors local `6+3S`, homed `6+2S` (98); `Store::usage`, `export_archive`, `delete_store`, `aex dup-ratio`, MANIFEST v8 and head v2 (99); `ReadStore`, `Layered` (100).

## Your homed-store findings (2026-12-02)

All taken into chunk 102, which `v0.11.0` now waits for: (1) the hang is confirmed (`Homed::scan` runs its visitor under the slot mutex that `value_at` takes) and is fixed in `Homed`, with a law that nests every read inside `scan`, `latest` and `arises` on every trace type; (3) the fake S3 server behind `aex-home-s3`'s `test-util` feature; (4) options before the first write of a homed History; (5) `ReadStore::usage` and `export_archive`, which do not take the home; (8) the cause of the late release, and a way to wait for it. (2) the licence is the owner's choice; (6) a real-bucket run waits for credentials; (7) and (9) need nothing.
