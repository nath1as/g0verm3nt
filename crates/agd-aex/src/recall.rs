//! Recall on the library's nearest-match index.
//!
//! Each recallable fact of a shard is indexed as one execution of [`RECALL_OP`] in the shard's own
//! History: the argument is the fact's key, the cut it read is that key, and its product is a
//! never-kept marker at `idx/recall/<key>` (property [`RECALL_PROD_PROP`], hidden from every
//! listing). The operator's sketch (`Sketch::with_values`) is our lexical MinHash of the fact's
//! text; the library keeps a vantage-point tree of them per History and answers `nearest_to`
//! exactly, reading only what is new since its last query.
//!
//! Upkeep is lazy and bounded. A write only notes its key (in memory); [`ShardPool::recall_maintain`]
//! indexes the noted keys, and on the first use after a start surveys the shard once (what has no
//! open execution is indexed, what is stale is indexed again, what is gone loses its marker),
//! all within a time budget so that a turn is never blocked; what is left waits for the next
//! call and is scored directly in the meantime.

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::*;
use aex::near::SketchFact;
use aex_core::{Block, Extent, TimeSpan};

/// Operator name of the per-fact recall sketch execution.
pub(crate) const RECALL_OP: &[u8] = b"agd/recall_sketch/v1";
/// Property of the never-kept marker product of an execution of [`RECALL_OP`].
pub(crate) const RECALL_PROD_PROP: &[u8] = b"agd/recall_idx";
const RECALL_PROD_PREFIX: &str = "idx/recall/";
/// Keys the recall scorer drops unless the query names them (`receipts/`, `mounts/`, `harness/`).
const NOISE_PREFIXES: [&str; 3] = ["receipts/", "mounts/", "harness/"];

/// How long one call may spend indexing.
pub(crate) const DEFAULT_INDEX_BUDGET: Duration = Duration::from_millis(150);
/// Facts per shard above which the scan answers while the index is cold in this process.
pub(crate) const DEFAULT_INDEX_LIMIT: usize = 400;
/// Nearest executions asked for at least, per shard.
pub(crate) const POOL_MIN: usize = 80;
/// Nearest executions asked for per hit wanted.
pub(crate) const POOL_PER_HIT: usize = 8;
/// The most nearest executions asked for per shard (the pool grows by 4x while the hits fall short).
const POOL_MAX: usize = 1_280;
/// Unindexed keys scored directly while the index catches up; beyond this the shard is scanned.
const PENDING_DIRECT_MAX: usize = 2_000;

pub(crate) fn is_noise_key(key: &str) -> bool {
    NOISE_PREFIXES.iter().any(|p| key.starts_with(p))
}

/// Whether the query names a noise prefix, in which case such keys can score and the index (which
/// does not hold them) cannot answer alone.
pub(crate) fn query_names_noise(query: &str) -> bool {
    let q = query.trim().to_lowercase();
    NOISE_PREFIXES
        .iter()
        .any(|p| q.contains(p.trim_end_matches('/')))
}

fn product_key(key: &str) -> String {
    format!("{RECALL_PROD_PREFIX}{key}")
}

/// The text a fact is sketched by: its text when it is non-blank UTF-8, else its key (the same
/// choice `score_recall_candidate_with_mismatch` makes).
pub(crate) fn sketch_input(key: &str, value: Option<&[u8]>) -> String {
    match value.and_then(|v| std::str::from_utf8(v).ok()) {
        Some(text) if !text.trim().is_empty() => text.to_string(),
        _ => key.to_string(),
    }
}

/// The sketch registered for [`RECALL_OP`] (and, by name, for the operators of `match_text`).
pub(crate) fn text_sketch() -> Sketch {
    Sketch::new(
        Arc::new(|facts: &[SketchFact]| {
            let input = match facts.first() {
                Some(f) => sketch_input(&String::from_utf8_lossy(&f.key), f.value.as_deref()),
                None => String::new(),
            };
            Ok(compute_minhash_sketch(&input).to_vec())
        }),
        Distance::Mismatch,
    )
    .with_values()
}

/// What the index of one shard still owes.
#[derive(Default)]
pub(crate) struct RecallState {
    /// The shard has been surveyed in this process.
    caught_up: bool,
    /// Keys to index (noted by writes, or found by the survey).
    todo: BTreeSet<String>,
    /// Recallable facts the survey found (writes since are not added: a bound, not a count).
    facts: usize,
    /// The library has built its index of this shard in this process.
    warm: bool,
}

/// The outcome of one maintenance call.
pub(crate) struct Maintained {
    /// The shard is larger than the cold-start limit and the library has not built its index of
    /// it in this process: the scan answers for it (see [`AexBackend::set_recall_index_limit`]).
    pub too_cold: bool,
    /// Keys indexed, indexed again, or dropped in this call.
    pub done: usize,
    /// Keys still waiting.
    pub pending: Vec<String>,
}

/// Indexes of the user facts of `present`: (keys with a kept fact, keys with a marker, markers
/// whose execution is not open).
fn survey(
    present: &Present<Handle>,
) -> Result<(BTreeSet<String>, BTreeMap<String, u64>, BTreeSet<String>)> {
    let mut user = BTreeSet::new();
    let mut indexed: BTreeMap<String, u64> = BTreeMap::new();
    let mut stale = BTreeSet::new();
    let len = present.len();
    if len == 0 {
        return Ok((user, indexed, stale));
    }
    present
        .latest(&Region::full(), &user_props(), &mut |row| {
            if row.state == ValueState::Kept
                && let Ok(k) = std::str::from_utf8(row.key)
                && !is_noise_key(k)
            {
                user.insert(k.to_string());
            }
            ControlFlow::Continue(())
        })
        .map_err(|e| map_aex_err("Present::latest(recall survey)", e))?;
    present
        .latest(
            &Region::prefix(RECALL_PROD_PREFIX.as_bytes()),
            &PropSet::only(&[RECALL_PROD_PROP]),
            &mut |row| {
                if let Ok(k) = std::str::from_utf8(row.key)
                    && let Some(user_key) = k.strip_prefix(RECALL_PROD_PREFIX)
                {
                    indexed.insert(user_key.to_string(), row.time);
                }
                ControlFlow::Continue(())
            },
        )
        .map_err(|e| map_aex_err("Present::latest(recall markers)", e))?;
    if !indexed.is_empty() {
        let span = TimeSpan::new(1, len).map_err(|e| map_aex_err("TimeSpan", e))?;
        if let Some(block) = Block::new(
            present.id(),
            span,
            Region::prefix(RECALL_PROD_PREFIX.as_bytes()),
            PropSet::only(&[RECALL_PROD_PROP]),
        ) {
            present
                .standing(&Extent::of(block), &Alone, &mut |_h, row, standing| {
                    // Markers are not written in place (replaying those is costly), so an earlier
                    // marker of a rewritten key stays in the present, stale for good: only the
                    // newest of a key says whether it is up to date.
                    if standing == Standing::Stale
                        && let Ok(k) = std::str::from_utf8(row.key)
                        && let Some(user_key) = k.strip_prefix(RECALL_PROD_PREFIX)
                        && indexed.get(user_key) == Some(&row.time)
                    {
                        stale.insert(user_key.to_string());
                    }
                    ControlFlow::Continue(())
                })
                .map_err(|e| map_aex_err("Present::standing(recall markers)", e))?;
        }
    }
    Ok((user, indexed, stale))
}

pub(crate) fn eject_point(present: &mut Present<Handle>, key: &[u8], prop: &[u8]) -> Result<()> {
    let len = present.len();
    if len == 0 {
        return Ok(());
    }
    let Some(cut) = Cut::single(PropSet::only(&[prop]), Region::point(key)) else {
        return Ok(());
    };
    let form = Expr::Within(Box::new(Expr::Now(present.id(), len)), cut);
    present
        .eject(&form, &Alone)
        .map_err(|e| map_aex_err("Present::eject(recall marker)", e))?;
    Ok(())
}

/// Brings the execution of `op` with argument `key` up to date: indexed when a fact of `props`
/// exists at `key` and no open execution stands, its marker removed when the fact is gone.
/// Returns whether anything was written.
pub(crate) fn index_with(
    present: &mut Present<Handle>,
    op: &[u8],
    key: &str,
    props: &PropSet,
    marker: &str,
    marker_prop: &[u8],
) -> Result<bool> {
    let region = Region::point(key.as_bytes());
    let mut exists = false;
    if present.len() > 0 {
        present
            .latest(&region, props, &mut |row| {
                if row.state == ValueState::Kept {
                    exists = true;
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(())
            })
            .map_err(|e| map_aex_err("Present::latest(index key)", e))?;
    }
    if !exists {
        let mut has_marker = false;
        if present.len() > 0 {
            present
                .latest(
                    &Region::point(marker.as_bytes()),
                    &PropSet::only(&[marker_prop]),
                    &mut |_row| {
                        has_marker = true;
                        ControlFlow::Break(())
                    },
                )
                .map_err(|e| map_aex_err("Present::latest(index marker)", e))?;
        }
        if has_marker {
            eject_point(present, marker.as_bytes(), marker_prop)?;
            return Ok(true);
        }
        return Ok(false);
    }
    if present
        .first_open(op, key.as_bytes(), &[], &Alone)
        .map_err(|e| map_aex_err("Present::first_open(index)", e))?
        .is_some()
    {
        return Ok(false);
    }
    let token = present
        .derive_begin(op, key.as_bytes())
        .map_err(|e| map_aex_err("Present::derive_begin(index)", e))?;
    let made = present
        .derive_ask(token, &region, props, &Alone, &mut |_, _, _| {
            ControlFlow::Continue(())
        })
        .and_then(|()| {
            present.derive_end_unkept(
                token,
                &[FactIn {
                    key: marker.as_bytes(),
                    prop: marker_prop,
                    value: &[1],
                }],
                false,
                &Alone,
            )
        });
    match made {
        Ok(_) => Ok(true),
        Err(e) => {
            present.derive_drop(token);
            Err(map_aex_err("Present::derive_end_unkept(index)", e))
        }
    }
}

fn index_key(present: &mut Present<Handle>, key: &str) -> Result<bool> {
    index_with(
        present,
        RECALL_OP,
        key,
        &user_props(),
        &product_key(key),
        RECALL_PROD_PROP,
    )
}

impl ShardPool {
    /// Notes that the fact at `key` of `shard` was written or ejected, so that its execution is
    /// brought up to date by the next [`Self::recall_maintain`]. Costs a set insert.
    pub(crate) fn recall_note(&mut self, shard: &ShardId, key: &str) {
        if is_noise_key(key) {
            return;
        }
        let state = self.recall.entry(shard.clone()).or_default();
        if state.caught_up {
            state.todo.insert(key.to_string());
        }
    }

    /// Surveys `shard` if that has not been done in this process, then indexes the keys that wait
    /// until `budget` is spent. The shard must exist. Never returns an error for a key it cannot
    /// index: that key stays pending.
    pub(crate) fn recall_maintain(
        &mut self,
        shard: &ShardId,
        budget: Duration,
    ) -> Result<Maintained> {
        let started = Instant::now();
        let needs_survey = !self.recall.get(shard).map(|s| s.caught_up).unwrap_or(false);
        if needs_survey {
            let present = self.get_existing_mut(shard)?.ok_or_else(|| {
                CoreError::Backend(format!("shard '{}' does not exist", shard.slug()))
            })?;
            let (user, indexed, stale) = survey(present)?;
            let state = self.recall.entry(shard.clone()).or_default();
            state.facts = user.len();
            for k in user.iter() {
                if !indexed.contains_key(k) || stale.contains(k) {
                    state.todo.insert(k.clone());
                }
            }
            for k in indexed.into_keys() {
                if !user.contains(&k) {
                    state.todo.insert(k);
                }
            }
            state.caught_up = true;
        }
        // A shard too big for the library's cold start is scanned, and not indexed meanwhile.
        let too_cold = self
            .recall
            .get(shard)
            .is_some_and(|s| !s.warm && s.facts > self.recall_index_limit);
        if too_cold {
            return Ok(Maintained {
                too_cold: true,
                done: 0,
                pending: Vec::new(),
            });
        }
        let mut todo: Vec<String> = match self.recall.get(shard) {
            Some(s) => s.todo.iter().cloned().collect(),
            None => Vec::new(),
        };
        let mut done = 0usize;
        if !todo.is_empty() {
            let depth = self.batch_depth;
            let present = self.get_existing_for_write(shard)?.ok_or_else(|| {
                CoreError::Backend(format!("shard '{}' does not exist", shard.slug()))
            })?;
            let t = present.trace_mut();
            t.begin_batch();
            let mut finished = 0usize;
            for key in &todo {
                if started.elapsed() >= budget && finished > 0 {
                    break;
                }
                match index_key(present, key) {
                    Ok(wrote) => {
                        if wrote {
                            done += 1;
                        }
                        finished += 1;
                    }
                    Err(CoreError::Fenced { at }) => return Err(CoreError::Fenced { at }),
                    Err(_) => break,
                }
            }
            let t = present.trace_mut();
            // A batch begun here ends here, unless an outer group commit owns it.
            if depth == 0 {
                t.end_batch()
                    .map_err(|e| map_aex_err("commit_batch(recall)", e))?;
            }
            let state = self.recall.entry(shard.clone()).or_default();
            for key in todo.drain(..finished) {
                state.todo.remove(&key);
            }
        }
        let pending = self
            .recall
            .get(shard)
            .map(|s| s.todo.iter().cloned().collect())
            .unwrap_or_default();
        Ok(Maintained {
            too_cold: false,
            done,
            pending,
        })
    }

    /// The executions of [`RECALL_OP`] nearest `query` in `shard`, nearest first, as
    /// `(key, mismatch)`, each key once and only by its current execution (the one whose marker
    /// is the present one: an earlier execution of a key that was rewritten is not a candidate,
    /// and the distance of a current one is exactly the scan's, so nothing is sketched again).
    /// Also whether the index may hold more beyond `pool`.
    pub(crate) fn recall_nearest(
        &mut self,
        shard: &ShardId,
        query: &[i64],
        pool: usize,
    ) -> Result<(Vec<(String, u64)>, bool)> {
        let Self {
            open,
            sketches,
            recall,
            ..
        } = self;
        let Some(entry) = open.get(shard) else {
            return Ok((Vec::new(), false));
        };
        let present = &entry.present;
        let found = sketches
            .nearest_to(present, RECALL_OP, query, pool, &[], &Alone)
            .map_err(|e| map_aex_err("Sketches::nearest_to(recall)", e))?;
        if let Some(state) = recall.get_mut(shard) {
            state.warm = true;
        }
        let maybe_more = found.len() >= pool;
        let mut seen = BTreeSet::new();
        let mut keys = Vec::with_capacity(found.len());
        for (exec, d) in found {
            let Ok(k) = std::str::from_utf8(&exec.origin.arg) else {
                continue;
            };
            if seen.contains(k) {
                continue;
            }
            // The marker of the key says which execution is the present one.
            let mut marker_time = None;
            present
                .latest(
                    &Region::point(product_key(k).as_bytes()),
                    &PropSet::only(&[RECALL_PROD_PROP]),
                    &mut |row| {
                        marker_time = Some(row.time);
                        ControlFlow::Break(())
                    },
                )
                .map_err(|e| map_aex_err("Present::latest(recall marker)", e))?;
            if marker_time == Some(exec.time) {
                seen.insert(k.to_string());
                keys.push((k.to_string(), d.min(u128::from(u64::MAX)) as u64));
            }
        }
        Ok((keys, maybe_more))
    }
}

/// The facts of `key` (every user property), with values.
fn facts_at_key(present: &Present<Handle>, shard: &ShardId, key: &str) -> Result<Vec<StoredFact>> {
    let len = present.len();
    if len == 0 {
        return Ok(Vec::new());
    }
    let Some(cut) = Cut::single(user_props(), Region::point(key.as_bytes())) else {
        return Ok(Vec::new());
    };
    let req = Request {
        form: Some(Expr::Within(Box::new(Expr::Now(present.id(), len)), cut)),
        bound: Bound {
            max_facts: u64::MAX,
            max_bytes: u64::MAX,
        },
        order: Order::TimeAsc,
        ground: None,
        values: true,
    };
    let rows =
        request_rows(present, req).map_err(|e| map_aex_err("Present::request(recall key)", e))?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let value = row.value?;
            Some(StoredFact {
                shard: shard.clone(),
                time: row.time,
                key: std::str::from_utf8(&row.key).ok()?.to_string(),
                prop: prop_from_bytes(&row.prop),
                value,
                blake3_hex: blake3::Hash::from_bytes(row.hash).to_hex().to_string(),
            })
        })
        .collect())
}

impl AexBackend {
    /// Chooses how recall answers; the default is [`RecallMode::Scan`]. `Library` writes index
    /// executions into the shards (and `head_time` then skips them).
    pub fn set_recall_mode(&self, mode: RecallMode) {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        guard.recall_mode = mode;
    }

    /// Sets how long one recall may spend indexing (default 150 ms). Zero indexes one key per
    /// call: a test of resumption, not a setting for use.
    pub fn set_recall_index_budget(&self, budget: Duration) {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        guard.recall_budget = budget;
    }

    /// Sets the size above which a shard is answered by the scan until the library has built its
    /// index of it in this process (default 400 facts). The library builds that index by sketching
    /// every execution of the History again at the first `nearest_to` after a start, which costs
    /// about 0.4 s at 250 facts, 1.4 s at 500 and 8 s at 1,000 (release build; see
    /// `recall_startup_breakdown`), so a big shard would stall its first recall.
    pub fn set_recall_index_limit(&self, facts: usize) {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        guard.recall_index_limit = facts;
    }

    /// Sets the size of the candidate pool asked of the index per shard: at least `min`, and
    /// `per_hit` for each hit wanted (defaults 80 and 8). Smaller pools make a small test corpus
    /// exercise the index instead of fitting in it.
    pub fn set_recall_pool(&self, min: usize, per_hit: usize) {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        guard.recall_pool = (min.max(1), per_hit.max(1));
    }

    /// How many keys of `shard` wait to be indexed after a maintenance call of zero budget
    /// (a test hook: it indexes one key and reports the rest).
    pub fn recall_index_pending(&self, shard: &ShardId) -> Result<usize> {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if guard.get_existing_mut(shard)?.is_none() {
            return Ok(0);
        }
        let budget = guard.recall_budget;
        Ok(guard.recall_maintain(shard, budget)?.pending.len())
    }

    /// Indexes everything that waits, in `shard`, without a time bound (for `agd` maintenance and
    /// tests). Returns the keys written.
    pub fn recall_index_all(&self, shard: &ShardId) -> Result<usize> {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if guard.get_existing_mut(shard)?.is_none() {
            return Ok(0);
        }
        let mut total = 0;
        loop {
            let m = guard.recall_maintain(shard, Duration::from_secs(3600))?;
            total += m.done;
            if m.pending.is_empty() {
                return Ok(total);
            }
        }
    }

    /// The old recall: every fact of every candidate shard listed and sketched per query.
    /// Used for queries that name a noise prefix and for a shard whose index is far behind.
    pub(crate) fn scan_recall_shard(
        &self,
        query: &str,
        query_sketch: &[i64; agd_core::backend::RECALL_MINHASH_DIM],
        shard: &ShardId,
        hits: &mut Vec<RecallHit>,
    ) -> Result<()> {
        let facts = self.list_prefix(shard, "", usize::MAX)?;
        for fact in facts {
            push_scored(query, query_sketch, fact, hits);
        }
        Ok(())
    }

    /// Recall by the index, and by the scan when the index fails for a reason other than a
    /// takeover of the home (the index is an aid: a failure to use it must not cost the answer).
    pub(crate) fn recall_with_fallback(
        &self,
        query: &str,
        candidate_shards: &[ShardId],
        limit: usize,
    ) -> Result<Vec<RecallHit>> {
        match self.recall_indexed(query, candidate_shards, limit) {
            Err(CoreError::Fenced { at }) => Err(CoreError::Fenced { at }),
            Err(_) => {
                let query_sketch = compute_minhash_sketch(query);
                let mut hits = Vec::new();
                for shard in candidate_shards {
                    self.scan_recall_shard(query, &query_sketch, shard, &mut hits)?;
                }
                sort_hits(&mut hits);
                hits.truncate(limit);
                Ok(hits)
            }
            ok => ok,
        }
    }

    /// Recall by the nearest-match index, rescored by the same hybrid scorer as the scan.
    pub(crate) fn recall_indexed(
        &self,
        query: &str,
        candidate_shards: &[ShardId],
        limit: usize,
    ) -> Result<Vec<RecallHit>> {
        let query_sketch = compute_minhash_sketch(query);
        let query_vec = query_sketch.to_vec();
        let noisy = query_names_noise(query);
        let mut hits: Vec<RecallHit> = Vec::new();

        // Shards the index answers for, and the keys scored directly for each.
        let mut indexed_shards: Vec<(ShardId, Vec<String>)> = Vec::new();
        let mut scanned: BTreeSet<ShardId> = BTreeSet::new();
        {
            let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            for shard in candidate_shards {
                if guard.get_existing_mut(shard)?.is_none() {
                    continue;
                }
                if noisy {
                    scanned.insert(shard.clone());
                    indexed_shards.push((shard.clone(), vec![]));
                    continue;
                }
                let budget = guard.recall_budget;
                let m = guard.recall_maintain(shard, budget)?;
                if m.too_cold || m.pending.len() > PENDING_DIRECT_MAX {
                    scanned.insert(shard.clone());
                }
                indexed_shards.push((shard.clone(), m.pending));
            }
        }
        for (shard, _) in &indexed_shards {
            if scanned.contains(shard) {
                self.scan_recall_shard(query, &query_sketch, shard, &mut hits)?;
            }
        }

        let (pool_min, per_hit) = self
            .pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .recall_pool;
        let mut pool_k = pool_min.max(limit.saturating_mul(per_hit));
        loop {
            let mut round: Vec<RecallHit> = Vec::new();
            let mut any_more = false;
            {
                let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
                for (shard, pending) in &indexed_shards {
                    if scanned.contains(shard) {
                        continue;
                    }
                    let (near, more) = guard.recall_nearest(shard, &query_vec, pool_k)?;
                    any_more |= more;
                    let pending_set: BTreeSet<&String> = pending.iter().collect();
                    let mut keys: Vec<(String, Option<u64>)> = near
                        .into_iter()
                        .filter(|(k, _)| !pending_set.contains(k))
                        .map(|(k, d)| (k, Some(d)))
                        .collect();
                    keys.extend(pending.iter().map(|p| (p.clone(), None)));
                    let Some(present) = guard.get_existing_mut(shard)? else {
                        continue;
                    };
                    for (key, index_mismatch) in keys {
                        let facts = facts_at_key(present, shard, &key)?;
                        // The index sketched the first fact of the key; with one fact its
                        // distance is the scan's.
                        let known = if facts.len() == 1 {
                            index_mismatch
                        } else {
                            None
                        };
                        for fact in facts {
                            push_scored_with(query, &query_sketch, fact, known, &mut round);
                        }
                    }
                }
            }
            let enough = hits.len() + round.len() >= limit;
            if enough || !any_more || pool_k >= POOL_MAX {
                hits.extend(round);
                break;
            }
            pool_k = (pool_k * 4).min(POOL_MAX);
        }
        sort_hits(&mut hits);
        hits.truncate(limit);
        Ok(hits)
    }
}

pub(crate) fn push_scored(
    query: &str,
    query_sketch: &[i64; agd_core::backend::RECALL_MINHASH_DIM],
    fact: StoredFact,
    hits: &mut Vec<RecallHit>,
) {
    push_scored_with(query, query_sketch, fact, None, hits);
}

/// Scores a fact as the scan does; `known_mismatch` is the sketch distance when the index has
/// it already (otherwise the fact's text is sketched).
pub(crate) fn push_scored_with(
    query: &str,
    query_sketch: &[i64; agd_core::backend::RECALL_MINHASH_DIM],
    fact: StoredFact,
    known_mismatch: Option<u64>,
    hits: &mut Vec<RecallHit>,
) {
    let scored = score_recall_candidate_with_mismatch(
        query,
        &fact.key,
        &fact.prop,
        &fact.value,
        |doc_text| match known_mismatch {
            Some(m) => m,
            None => {
                let doc_sketch = compute_minhash_sketch(doc_text);
                Distance::Mismatch.between(query_sketch, &doc_sketch) as u64
            }
        },
    );
    if let Some((score, snippet)) = scored {
        hits.push(RecallHit {
            shard: fact.shard,
            time: fact.time,
            key: fact.key,
            prop: fact.prop,
            snippet,
            score,
            blake3_hex: fact.blake3_hex,
        });
    }
}

pub(crate) fn sort_hits(hits: &mut [RecallHit]) {
    hits.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.time.cmp(&a.time))
            .then_with(|| a.key.cmp(&b.key))
            .then_with(|| a.shard.cmp(&b.shard))
            .then_with(|| a.prop.cmp(&b.prop))
    });
}
