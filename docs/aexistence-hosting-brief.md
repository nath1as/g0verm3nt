> **Status 2026-12-02:** aeXistence has since built asks 1 to 9 (chunks 96 to 100). See `docs/aexistence-capability-map.md`. This brief is kept as the record of what was asked.

# `aexistence` Hosting Brief from `agathodaemon` (addendum to v3)

*2026-12-01. Addendum to `docs/aexistence-requirements.md`; state of its asks is in `docs/AEXISTENCE-STATUS.md`. Written against aeXistence `master` as read on this date (paths below are relative to `/home/nathias/Code/aeXistence`). Anything I could not confirm in code is marked "not verified". Asks are numbered 1 to 10 within this brief; "chunk N" means an aeXistence chunk.*

| Ask | Priority | Builds on |
|---|---|---|
| 1. Object-storage-backed store | launch-blocking | `Dir`/`Shelf` (`cnt-trace/src/io/mod.rs`, `cnt-trace/src/store.rs`), `cnt-sync` |
| 2. Durability contract | launch-blocking | `Durability` in MANIFEST v7 (chunk 84), `FileTrace::seal` |
| 3. Cold start | launch-blocking | `Store::stat` (84), sealed `.idx` files |
| 4. Writer exclusion without a local lock | launch-blocking | `cnt-trace/src/file/lock.rs`, `WRITER` file, chunk 87 |
| 5. Hibernate and wake cost | needed soon | `docs/performance.md` (chunk 62 table) |
| 6. Usage accounting | needed soon | `Stat` (84) |
| 7. Tenant deletion and export | needed soon | `cnt-trace/src/copy/export.rs` |
| 8. Shared read-only public Histories | needed soon | `Present::link`, `link_at` (`cnt/src/view.rs`) |
| 9. Duplicate-ratio estimator | later | `cnt-sync` value-by-hash store |
| 10. Shared derivation cache | later | `cnt/src/derive.rs` (not verified) |

## The situation

Each tenant has one daemon process. It owns one store: a Continuum History plus shards (project, topic, agent Histories), today a `Store<StdDir>` in a local directory (`crates/agd-aex/src/lib.rs`). The hosted mind runs in scale-to-zero containers (`docs/INFRASTRUCTURE.md` section 0) whose disk does not survive a sleep. So a daemon must start on any machine, reach a consistent store quickly, work, and be stopped at any moment without losing an acknowledged write. An idle tenant must cost only object-storage bytes. There is one writer per tenant, but the platform may start a second instance while the old one is still dying, so exclusion cannot rest on a local lock file. The owner has decided to wait for this work rather than launch on a rented server, so asks 1 to 4 block the hosted product.

## What exists today (verified)

- **Storage trait.** `Dir` (`cnt-trace/src/io/mod.rs`) has `open(name, create)`, `exists`, `rename`, `remove`, `list`, `sync` (makes renames, creations, removals durable) and an optional `lock`. A `File` has `len`, `read_at`, `write_at(off, data)`, `set_len` and `sync`. So the contract is random-access files with in-place writes, atomic rename within a directory, and fsync; there is no append call, but the open segment is written at its end. A store adds `Shelf` (`cnt-trace/src/store.rs`): one subdirectory `h<number>` per History. Backends: `StdDir`, `MemDir`, `FaultDir`, and `OpfsDir`/`HostDir` in `cnt-opfs/src/`. Locks are a no-op where the storage has none (`cnt-trace/src/file/lock.rs`).
- **Files and commit points.** `docs/formats.md`: sealed segment files are written once (`seg-N.gG.idx` by rename); `MANIFEST` is replaced by `MANIFEST.tmp`, sync, rename, directory sync. The open segment's `seg-N.log` and `.val` grow in place. A segment seals at 65,536 facts or 64 MiB of values (`SEAL_BYTES`, `cnt-trace/src/file/mod.rs:67`; the fact count is from `docs/guide.md`). Repack writes a new generation `gG+1`; reclaim may punch holes in local files (`cnt-trace/src/file/map.rs`, not read in detail).
- **Durability.** `Durability::{EveryChange, Batch{changes, millis}, Os}` (`cnt-trace/src/file/mod.rs:127`) is the per-History hint persisted in MANIFEST v7. `FileTrace::seal` is "durable when it returns, with every change before it" (same file, line 2238). There is no timer thread: unsynced changes wait for the next change, `sync`, a structural operation or drop.
- **Sync.** `cnt-sync` is an I/O-free session state machine that brings two holders up to date by entries then values, taking everything in as a checked copy (`docs/sync.md`). `cnt-sync-net` drives it over TCP and QUIC (`cnt-sync-net/src/lib.rs`). I found no object-store driver.
- **Locking.** `LOCK` (writer, exclusive) and `LOCK.r` (readers) are OS advisory locks via `Dir::lock`; `WRITER` is an advisory note naming the holder (`docs/formats.md`). Neither can fence a process on another machine.
- **Links.** `link` takes `others: &dyn Histories`, and `Histories::trace(HistoryId)` is the caller's lookup (`cnt-core/src/traits.rs:236`, `cnt/src/view.rs:791`); `link_at` mounts without opening the target (`cnt/src/view.rs:816`). A `HistoryId` is a 32-byte id, so a link can name a History in another store if the caller supplies one `Histories` covering both. Not verified: any test of that across two `Store`s, or read-only enforcement beyond `Stored::is_reader`.
- `DISTRIBUTED.md` is an exploratory essay about a decentralised computing network, not a plan; this brief does not rely on it.

## Asks

### 1. Object-storage-backed store (launch-blocking)
**Need.** A `Store` whose durable home is an S3-compatible bucket (we expect Cloudflare R2), with a bounded local cache (bytes budget passed at open). One bucket prefix per tenant.
**Why.** The container disk is lost at sleep; only the bucket survives.
**What the abstraction must provide, and where objects differ.** (a) Read a byte range of a named file: object stores have ranged GET, so `read_at` maps well. (b) Append and in-place write: objects are immutable, so the open segment cannot live there as one growing object. (c) Durability point: `sync` must mean "uploaded and visible", which costs a round trip, not an fsync. (d) Commit by rename: no atomic multi-key rename exists, but a single-key conditional put (If-Match / If-None-Match on ETag) is atomic. (e) `list` by prefix exists but may cost more and be slower than a directory read. (f) Locking: no OS locks; see ask 4. (g) Hole punching and in-place repack have no equivalent: new generations are new objects, old ones are deleted later.
**Design is yours.** Our understanding is that the format already suits this: sealed segment files are immutable, and `MANIFEST` is the single commit point, so one design is sealed files uploaded as immutable objects plus a small manifest object replaced with a conditional put, with the open segment's tail kept on local disk and shipped under the policy of ask 2. You may prefer a different split, including a new trait beside `Dir` rather than an implementation of it.
**Acceptance.** A store survives deletion of the whole local cache: reopening from the bucket alone gives the same present digest for every History; a fault-injection test (extending `cnt-trace/src/io/fault.rs`) kills the process at every request boundary and never yields a corrupt or forked History; local cache stays within the budget under a read workload larger than the budget.
**Builds on.** `cnt-trace/src/io/mod.rs`, `cnt-trace/src/store.rs` (`Shelf`), `cnt-trace/src/io/fault.rs`, `docs/formats.md`; possibly `cnt-sync` for moving sealed state.

### 2. Durability contract (launch-blocking)
**Need.** A written definition of "acknowledged" with a remote home, and a policy: every change, or batch by count or milliseconds (reuse `Durability::Batch`, which is already persisted in MANIFEST v7), with a stated bound on loss at abrupt stop (for example, "at most the changes since the last completed upload; at most `millis` old"). An explicit `flush` that returns only when every change so far is in the bucket, and `seal` already exists to close a segment.
**Why.** The daemon tells the user a message is saved; it must know when that is true. It will call `flush` before going idle. Object stores bill each write request, so please also state how many requests a change, a batch and a seal cost, so that we can price the policy we choose.
**Acceptance.** `flush` returns Ok only after the manifest commit is visible to a fresh reader; the policy is applied per History and tested with a kill at random points, showing loss never exceeds the stated bound and acknowledged changes are never lost.
**Builds on.** `Durability` (`cnt-trace/src/file/mod.rs:127`), `FileTrace::sync`/`seal`, chunk 84.

### 3. Cold start (launch-blocking)
**Need.** Open a store and a History reading only the manifest and what the present needs; fetch older sealed segments (values, indexes) lazily by range.
**Why.** A woken container must answer fast, and transfer is billed.
**Proposed targets (yours to revise).** Over an object store with 50 ms latency: open the store and read the present of a 1 GiB History in under 1 s and at most N small requests with N stated; bytes downloaded independent of History size apart from the present. Report the benchmark in `docs/performance.md`.
**Builds on.** `Store::stat` (84), sealed `.idx` files with page hashes (`docs/formats.md`), `store_measure` test in `docs/performance.md`.

### 4. Writer exclusion without a local lock (launch-blocking)
**Need.** A fencing token (a generation or the manifest's ETag) so that after a new instance takes over, the old one cannot commit: its next conditional manifest put fails and returns a distinct error (not `Invalid("locked")`), after which the stale handle is unusable and does not alter the bucket. Takeover must not need the old instance's cooperation.
**Why.** The platform may overlap instances. A lock file cannot stop a process on another machine.
**Acceptance.** A test with two writers on one prefix: the second takes over, the first's later `flush` fails with the new error, and the final store holds only the second's changes plus the first's changes acknowledged before takeover.
**Relationship to existing code.** `LOCK` and `WRITER` stay for local storage. With the fix of chunk 87 (lock held throughout creation) our `retry_transient_lock` goes; with fencing in place we also stop relying on `WRITER` for exclusion.
**Builds on.** `cnt-trace/src/file/lock.rs`, `cnt-trace/src/file/writer.rs` (`WRITER`), chunk 87.

### 5. Hibernate and wake cost (needed soon)
**Need.** Bounded memory and file descriptors per open History, and a measured open and close time with the cache cold and warm.
**Why.** Hundreds of shards per tenant and small containers.
**Check of our figure.** `docs/performance.md` (chunk 62) measures 6 handles and about 50 KiB resident per held writer, open at 3.5 ms each on NVMe. Our `6–8 + 3S` figure (S sealed segments) is from `agd-aex` and `docs/aexistence-requirements.md`; not verified in aeXistence code, and 3S may not hold with mapping off. Please state the real formula.
**Acceptance.** A table of open/close time, RSS and descriptors against S, for the local and the object-backed store.
**Builds on.** `docs/performance.md` chunk 62.

### 6. Usage accounting (needed soon)
**Need.** Per-History and per-store logical bytes (sum of value lengths as written) and stored bytes (what the bucket holds, including old generations awaiting deletion), without opening traces.
**Gap.** `Store::stat` gives `len`, `floor`, `digest`, `sealed_segments`, `bytes_on_disk`, `writer_held` (`cnt-trace/src/store.rs:361`); `bytes_on_disk` sums local files and may lag unflushed changes. Missing: logical bytes, a per-store total, and a stored-bytes figure for the remote home.
**Acceptance.** Both totals for a 10,000-History store in one listing pass with no History opened.

### 7. Tenant deletion and export (needed soon)
**Need.** `delete_store` that removes every object under a prefix and returns a confirmation (count and an empty re-listing); `export_store` writing a self-contained archive that opens with stock aeXistence (a local `StdDir` store).
**Gap.** Per-History frame export exists (`cnt-trace/src/copy/export.rs`); I found no store-level archive. Not verified: whether `STORE` numbering survives export.
**Acceptance.** Export then open locally yields equal digests for every History; after deletion a listing of the prefix is empty.

### 8. Shared read-only public Histories (needed soon)
**Need.** Links from a tenant's History into a History in a different store (a public pool), read-only for tenants, such that a tenant cannot write to, enumerate, or detect other tenants through it.
**Why.** Public material (docs, packages) should be stored once.
**Acceptance.** Test with two tenant stores and one pool: links resolve; a write through the pool handle is refused by type, not by convention; the pool bucket is read-only to tenant credentials; no operation lists other tenants. Say what `link_at` to a pool time that does not exist yet does (documented as `Unknown`, `cnt/src/view.rs:816`).

### 9. Offline duplicate-ratio estimator (later)
**Need.** A report-only tool over several stores estimating the fraction of value bytes (by hash) that appear in more than one store. No dedup implementation.
**Why.** Decides later whether sharing private data is worth building.
**Builds on.** Values are already addressed by hash (`docs/sync.md`).

### 10. Shared derivation cache (later, not for launch)
Possibly a cache of derived results keyed on public inputs, each entry carrying its provenance and shared only with an owner's opt-in. We ask only that the design of ask 8 not rule it out. Not verified: how far `cnt/src/derive.rs` and chunk 77's cost records already support this.

## Not asked
Multiple concurrent writers on one store; cross-region replication; CRDT-style merge; the decentralised network of `DISTRIBUTED.md`.

## What we will do on our side
In `crates/agd-aex`: remove `retry_transient_lock` once chunk 87 and ask 4 land; call `flush` before the daemon reports idle; pass the cache budget in `Config`; handle the stale-writer error by shutting the instance down; stop re-applying per-History options (already possible after chunk 84). Hosting runs one container per tenant (`docs/GOLEM-HOSTED-PLAN.md`, D6). We will measure memory, descriptors and wake time ourselves (chunk T2) and send the numbers.
