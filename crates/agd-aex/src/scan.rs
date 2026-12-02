//! Recall by a scan over a cache of what the scorer needs of each fact.
//!
//! The old scan listed every fact of every shard with its value and sketched and tokenised each
//! one again for every query. Here, per shard, an in-memory cache holds for each fact the prepared
//! lexical features ([`RecallDoc`]) and the MinHash sketch, keyed by (key, property, value hash).
//! A query reads the rows of the shard without their values (one pass over hashes), finds each
//! fact in the cache by its hash, reads the value of the facts it does not hold (new or
//! changed ones: another path's writes are noticed here too), and scores every fact with the one
//! scorer of `agd-core`, so the result is what the old scan gave. Nothing is written to the store.
//!
//! Memory: about 0.5 KB of sketch and 0.2 to 0.4 KB of words and bookkeeping per fact, plus the
//! lowercased text and the snippet (at most 240 characters); see [`Entry::bytes`]. A cap with
//! least-recently-used shard eviction bounds the total ([`AexBackend::set_recall_cache_cap`]).

use std::collections::HashMap;
use std::sync::Arc;

use super::*;
use agd_core::backend::{
    RECALL_MINHASH_DIM, RecallDoc, RecallQuery, recall_sketch_input, score_recall_prepared,
};

/// Default cap on the recall caches of all shards together.
pub(crate) const DEFAULT_CACHE_CAP: usize = 256 * 1024 * 1024;

pub(crate) struct Entry {
    doc: RecallDoc,
    sketch: [i64; RECALL_MINHASH_DIM],
    bytes: usize,
}

impl Entry {
    fn new(key: &str, value: &[u8]) -> Self {
        let doc = RecallDoc::new(key, value);
        let sketch = compute_minhash_sketch(&recall_sketch_input(key, value));
        let bytes = doc.approx_bytes() + std::mem::size_of::<Self>();
        Self { doc, sketch, bytes }
    }
}

type Slot = (Arc<str>, Vec<u8>, Arc<Entry>);

/// The cache of one shard: by value hash, then (key, property).
#[derive(Default)]
pub(crate) struct ShardScan {
    docs: HashMap<[u8; 32], Vec<Slot>>,
    facts: usize,
    bytes: usize,
    last_used: u64,
}

impl ShardScan {
    fn get(&self, hash: &[u8; 32], key: &str, prop: &[u8]) -> Option<Arc<Entry>> {
        self.docs
            .get(hash)?
            .iter()
            .find(|(k, p, _)| &**k == key && p == prop)
            .map(|(_, _, e)| e.clone())
    }
}

struct Row {
    key: Arc<str>,
    prop: Vec<u8>,
    time: u64,
    hash: [u8; 32],
    entry: Option<Arc<Entry>>,
    value: Option<Vec<u8>>,
}

fn full_cut() -> Option<Arc<Cut>> {
    Cut::single(user_props(), Region::full())
}

impl ShardPool {
    /// Drops the least recently used shard caches (not `keep`) until the total fits the cap.
    fn scan_evict(&mut self, keep: &ShardId) {
        loop {
            let total: usize = self.scan.values().map(|s| s.bytes).sum();
            if total <= self.scan_cap {
                return;
            }
            let victim = self
                .scan
                .iter()
                .filter(|(k, _)| *k != keep)
                .min_by_key(|(_, s)| s.last_used)
                .map(|(k, _)| k.clone());
            match victim {
                Some(v) => {
                    self.scan.remove(&v);
                }
                None => {
                    // `keep` alone is over the cap: it is not kept.
                    self.scan.remove(keep);
                    return;
                }
            }
        }
    }
}

impl AexBackend {
    /// Sets the cap (bytes) on the recall caches of all shards together (default 256 MiB).
    pub fn set_recall_cache_cap(&self, bytes: usize) {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        guard.scan_cap = bytes;
    }

    /// Bytes the recall caches hold now (an estimate: see `scan.rs`), and how many facts.
    pub fn recall_cache_usage(&self) -> (usize, usize) {
        let guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        (
            guard.scan.values().map(|s| s.bytes).sum(),
            guard.scan.values().map(|s| s.facts).sum(),
        )
    }

    /// Drops every recall cache (what a restart does), for tests and measurement.
    pub fn recall_cache_clear(&self) {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        guard.scan.clear();
    }

    /// Recall over `candidate_shards`: exactly the result of scoring every fact with the one
    /// scorer, from the caches.
    pub(crate) fn recall_cached_scan(
        &self,
        query: &str,
        candidate_shards: &[ShardId],
        limit: usize,
    ) -> Result<Vec<RecallHit>> {
        let Some(q) = RecallQuery::new(query) else {
            return Ok(Vec::new());
        };
        let query_sketch = compute_minhash_sketch(query);
        let mut hits: Vec<RecallHit> = Vec::new();
        for shard in candidate_shards {
            // 1. Under the lock: the rows (no values), the cached entries, and the values of
            //    what the cache lacks.
            let (mut rows, old_facts) = {
                let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
                let Some(present) = guard.get_existing_mut(shard)? else {
                    continue;
                };
                let len = present.len();
                let Some(cut) = (if len == 0 { None } else { full_cut() }) else {
                    continue;
                };
                let req = Request {
                    form: Some(Expr::Within(Box::new(Expr::Now(present.id(), len)), cut)),
                    bound: Bound {
                        max_facts: u64::MAX,
                        max_bytes: u64::MAX,
                    },
                    order: Order::TimeAsc,
                    ground: None,
                    values: false,
                };
                let owned = request_rows(present, req)
                    .map_err(|e| map_aex_err("Present::request(recall scan)", e))?;
                let mut rows: Vec<Row> = Vec::with_capacity(owned.len());
                let cache = guard.scan.get(shard);
                let old_facts = cache.map_or(0, |c| c.facts);
                let mut misses: Vec<usize> = Vec::new();
                for r in owned {
                    if !r.kept {
                        continue;
                    }
                    let Ok(key) = String::from_utf8(r.key) else {
                        continue;
                    };
                    let entry = cache.and_then(|c| c.get(&r.hash, &key, &r.prop));
                    if entry.is_none() {
                        misses.push(rows.len());
                    }
                    rows.push(Row {
                        key: key.into(),
                        prop: r.prop,
                        time: r.time,
                        hash: r.hash,
                        entry,
                        value: None,
                    });
                }
                let present = guard.get_existing_mut(shard)?.expect("open above");
                for i in misses {
                    let row = &rows[i];
                    let v = present
                        .trace()
                        .value(row.time, row.key.as_bytes(), &row.prop)
                        .map_err(|e| map_aex_err("TraceRead::value(recall scan)", e))?
                        .into_owned();
                    rows[i].value = Some(v);
                }
                (rows, old_facts)
            };

            // 2. Without the lock: prepare what is new (the sketch costs about a millisecond).
            let mut missed = 0usize;
            for row in &mut rows {
                if row.entry.is_none() {
                    let value = row.value.take().unwrap_or_default();
                    row.entry = Some(Arc::new(Entry::new(&row.key, &value)));
                    missed += 1;
                }
            }

            // 3. Score.
            for row in &rows {
                let entry = row.entry.as_ref().expect("prepared above");
                let scored = score_recall_prepared(&q, &row.key, &entry.doc, || {
                    Distance::Mismatch.between(&query_sketch, &entry.sketch) as u64
                });
                if let Some((score, snippet)) = scored {
                    hits.push(RecallHit {
                        shard: shard.clone(),
                        time: row.time,
                        key: row.key.to_string(),
                        prop: prop_from_bytes(&row.prop),
                        snippet,
                        score,
                        blake3_hex: blake3::Hash::from_bytes(row.hash).to_hex().to_string(),
                    });
                }
            }

            // 4. Keep what is current: the entries of this pass replace the cache when
            //    anything was new or gone.
            if missed > 0 || old_facts != rows.len() {
                let mut docs: HashMap<[u8; 32], Vec<Slot>> = HashMap::with_capacity(rows.len());
                let mut bytes = 0usize;
                for row in &rows {
                    let entry = row.entry.clone().expect("prepared above");
                    bytes += entry.bytes + row.key.len() + row.prop.len() + 96;
                    docs.entry(row.hash).or_default().push((
                        row.key.clone(),
                        row.prop.clone(),
                        entry,
                    ));
                }
                let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
                guard.scan_tick += 1;
                let tick = guard.scan_tick;
                guard.scan.insert(
                    shard.clone(),
                    ShardScan {
                        docs,
                        facts: rows.len(),
                        bytes,
                        last_used: tick,
                    },
                );
                guard.scan_evict(shard);
            } else {
                let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
                guard.scan_tick += 1;
                let tick = guard.scan_tick;
                if let Some(c) = guard.scan.get_mut(shard) {
                    c.last_used = tick;
                }
                guard.scan_evict(shard);
            }
        }
        recall::sort_hits(&mut hits);
        hits.truncate(limit);
        Ok(hits)
    }
}
