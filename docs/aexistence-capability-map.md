# What aeXistence already provides, against what agathodaemon does by hand

*Read 2026-12-02 at aeXistence `master` `1683db4` (its `plans/LEDGER.md`: chunks 82–101 done; only the rename `cnt` → `aex`, chunk 86, is pending). `docs/AEXISTENCE-STATUS.md` in this repository was written at `a1ea509` and is out of date; this file is our own reading of the library's code and guide. Paths are in `../aeXistence` unless they start with `crates/`.*

## 1. The hosting asks are done

`docs/aexistence-hosting-brief.md` asked for ten things. The library now has nine of them:

| Ask in our brief | In aeXistence | Where |
|---|---|---|
| 1. Object-storage-backed store | `Home` trait beside `Dir`; `Store::open_homed(home, cache, budget)`; sealed parts written once under the hash of their bytes, one head replaced by a conditional commit | chunk 96; `docs/home.md` |
| S3 / R2 driver | `cnt-home-s3`: `S3Home` for AWS S3, Cloudflare R2 and MinIO, SigV4 in the crate, blocking HTTP. Tested against an in-process S3 server; **not yet run against a real bucket** | chunk 97 |
| 2. Durability contract | "Acknowledged" = a head naming the change is committed; `flush()` returns only then; loss at an abrupt stop bounded per durability setting; request counts per operation tabulated | `docs/home.md` "Acknowledgement and durability", "Requests" |
| 3. Cold start | Opening fetches the head, small files and one ranged request for the present; sealed parts read by range on use; bounded LRU cache. Reported: a 1 GiB History opens cold in 537 ms at 50 ms per request, 7 requests, about 30 KB fetched | chunk 98 |
| 4. Fencing | Opening commits a takeover head; the previous writer's next commit is refused and it gets `Error::Fenced { at }`, after which it writes nothing. No cooperation needed | chunk 96 |
| 5. Hibernate and wake cost | Measured with the cold start work | chunk 98 |
| 6. Usage accounting | `Store::usage` (10,000 Histories in 376 ms); `HomeStore::usage()` from the head with no request | chunk 99 |
| 7. Deletion and export | `HomeStore::export_archive`, `copy::extract_archive`, `delete_store(&home, force)` | chunk 99 |
| 8. Shared read-only Histories | `ReadStore` (GETs only), `Layered` over several Histories | chunk 100 |
| 9. Duplicate-ratio report | done | chunk 99 |
| 10. Shared derivation cache | parts exist (cross-History reuse through `reach`, `Acceptance`); the owner-written result History and the public-source rule are not built | guide §8b |

So the reason for not launching hosting (`docs/INFRASTRUCTURE.md` section 0: "distributed aeXistence comes first") is largely met on the library side. What remains is on our side: use `open_homed` in `agd-aex`, a real-bucket test, the token-verifying front door, the vault's home, and deployment.

## 2. What we built by hand, item by item

| Ours | Verdict | Use from aeXistence | Keep ours |
|---|---|---|---|
| Recall by scanning and re-sketching every fact per query (`crates/agd-aex/src/lib.rs` `recall_similar`) | **Replace** | `Sketches` with our lexical sketch per indexed fact, `nearest_to(op, vector, k, reach, others)`; exact; VP-tree for MinHash distance (1.5 ms vs 97 ms by scan at 1,000 executions per the guide) | The sketch function (words and 3-character shingles). It is lexical: no synonyms. For meaning, the guide's "embeddings as products" pattern needs a model we supply |
| Telemetry roll-ups folded by hand; retention by ejecting raw records (`crates/agd-runtime/src/telemetry`) | **Mostly replace** | Hourly and daily roll-ups as `compute` over a key range, `recompute` for the open hour. **Retention must be `prune` + `reclaim_storage`, not eject**: ejecting changes a roll-up's inputs and turns it stale; pruning keeps hashes | The aggregate and histogram types; the fixed-width key scheme (there is no secondary index for data) |
| Notes the mind writes about files, with a separate drift scan (`daemon.rs scan_external_drift_notices`) | **Adopt for notes** | Write a note as a derivation that read `observed/<path>`; then `standing` / `why_not_open` say exactly which notes are stale, without reading values | Hashing files on disk (the disk is outside the store); the note tool needs a `from: paths` argument |
| `retry_transient_lock`, per-open option handling, duplicated mount records (`crates/agd-aex`) | **Delete / simplify** | `open_or_create` holds the creation lock throughout; persisted options; `with_batch` group commit (about 50× faster than a sync per write); `usage`, `value_now`, `export_archive` | — |
| Levels of detail and summaries (planned) | **Mostly yes** | Properties on one key derived by operators, recomputed only when the input hash changes, early cutoff, never-kept products for cheap levels; `Pov` (window, link depth, budget) for foveated reads | The policy of which level an item gets; LLM summaries must be kept (a remake would differ) |
| Forked threads, history tree (planned) | **Partly** | A fork is a new History plus `link_at(key, parent, t)`: cheap, copies nothing. Past states readable through pinned links; `keep_digest_versions` for proofs | Navigation and "recall of a stretch" are ours (an operator) |
| Shared results on public inputs (planned) | **Partly** | `ReadStore` pools, `reach`, `Acceptance` | Owner-written result History and the public-source rule (not built in the library) |
| Epoch counter for "still in the model's context" | **Keep** | — | The prompt sent to a provider is not something the store knows |
| Delta output for repeated commands | **Keep** | `set_similar` is storage compression only; `view_diff` compares rows, not text | Line diff with masking |
| Bounding durable memory | **Keep, build** | `reclaim(target_bytes)` covers only derived, remakable values | Consolidation of given facts is ours (an operator plus `prune` of its sources) |
| Golem's undo journal | **Keep for now** | Technically a History of file versions fits | The library is large to link into golem and has **no licence file yet**; the owner must choose one before golem could ship it |
| Sync | **Available** | `cnt-sync` / `cnt-sync-net`: a checked read-only copy of a History on another machine, resumable; one writer per History; remote work (`ask_tcp`) | — |

**Outcome of adopting the index (2026-12-02):** tried, measured, and set aside for now. The library index starts far worse than linearly (`docs/aexistence-findings.md` item 10) and its neighbours differ from our exact scorer's results. Recall and matching use our own feature cache with an exact scan; the library path stays behind a switch.

## 3. Order of adoption

1. **`agd-aex` on the homed store, and the small clean-ups** (delete `retry_transient_lock`, group commit, usage, export): unblocks hosting.
2. **Recall, thread matching and skill shortlisting on `nearest_to`**: removes an O(all facts) scan and serves three planned features with one index.
3. **Notes as derivations**: staleness of memory from the library instead of a parallel mechanism; gives the damaged-memory arm of the experiment a ground truth.
4. **Roll-ups as computations, retention by prune.**
5. Shared results on public inputs, when hosting has more than one tenant.

## 4. Not determined

Whether our `shard_history_id` bytes equal the library's `HistoryId::derive` (adopting it could change ids and need a migration); how `Sketches` behave with a few thousand per-fact operators at start (they are rebuilt by scanning; a persisted cache was deferred); behaviour against a real S3 or R2 bucket.
