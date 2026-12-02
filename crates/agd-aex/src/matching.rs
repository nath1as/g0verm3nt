//! `match_text`: nearest items to a text, over a small caller-supplied set of `(id, text)` items
//! held as facts under a namespace in a daemon-owned History. Thread matching and the skills
//! shortlist are its two planned callers.
//!
//! The distance is the one recall uses: the number of components (of 64) in which the lexical
//! MinHash sketches of the two texts differ (`0` identical, `64` nothing shared). Order: distance
//! ascending, then id ascending.
//!
//! Two ways to answer, chosen by the size of the set (see [`MATCH_INDEX_THRESHOLD`]): a plain
//! scan (read every item, sketch it, sort) below it, and the library's `nearest_to` over one
//! execution per item above it, the same index recall uses, in a namespace's own operator so
//! that it sees only that namespace.

use super::recall::index_with;
use super::*;

/// Property of the item facts in the match History.
pub(crate) const MATCH_PROP: &[u8] = b"agd/match";
/// Property of the never-kept marker products of the item executions.
const MATCH_MARK_PROP: &[u8] = b"agd/match_idx";

/// Sets of at least this many items are answered through the index, smaller ones by a scan.
/// Chosen by measurement (release build, `match_text_scan_and_index_times`): the scan costs about
/// 0.8 ms per item (20 ms at 25 items, 150 at 200, 2.1 s at 3,000); a query through the index
/// costs 20 to 35 ms from 25 to 400 items (54 at 1,000, 227 at 3,000) once the sketches are made,
/// which takes about as long as one scan the first time. They cross near 30 items; 50 leaves a
/// margin for the first query.
pub const MATCH_INDEX_THRESHOLD: usize = 50;

fn check_namespace(ns: &str) -> Result<()> {
    if ns.is_empty() || ns.contains('/') || ns.contains('\0') {
        return Err(CoreError::Backend(format!(
            "match namespace '{ns}' must be non-empty and free of '/' and NUL"
        )));
    }
    Ok(())
}

fn item_key(ns: &str, id: &str) -> String {
    format!("{ns}/{id}")
}

fn mark_key(ns: &str, id: &str) -> String {
    format!("idx/match/{ns}/{id}")
}

fn op_name(ns: &str) -> Vec<u8> {
    format!("agd/match/v1/{ns}").into_bytes()
}

/// Which way `match_text` answered, for tests and measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchPath {
    /// Every item read and sketched again (the reference).
    Scan,
    /// The library's index (the `library` recall mode, from [`MATCH_INDEX_THRESHOLD`] items).
    Index,
    /// A scan over cached sketches, keyed by the item's value hash (the default mode).
    Cached,
}

impl AexBackend {
    /// Sets (adds or replaces) items of `namespace` in one change. `namespace` is a short name
    /// without `/`; ids are free text.
    pub fn match_put(&self, namespace: &str, items: &[(String, String)]) -> Result<()> {
        check_namespace(namespace)?;
        if items.is_empty() {
            return Ok(());
        }
        let facts: Vec<(String, Vec<u8>)> = items
            .iter()
            .map(|(id, text)| (item_key(namespace, id), text.as_bytes().to_vec()))
            .collect();
        self.aux_put(AuxHistory::Match, &facts)
    }

    /// Removes items of `namespace` from the present (the History keeps them).
    pub fn match_remove(&self, namespace: &str, ids: &[String]) -> Result<()> {
        check_namespace(namespace)?;
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.aux.contains_key(&AuxHistory::Match)
            && !guard.has_persisted_history(AuxHistory::Match.id())?
        {
            return Ok(());
        }
        let sync = self.config.sync_on_write;
        let present = guard.aux_mut(AuxHistory::Match)?;
        for id in ids {
            recall::eject_point(present, item_key(namespace, id).as_bytes(), MATCH_PROP)?;
        }
        if sync {
            present
                .trace_mut()
                .sync_local()
                .map_err(|e| map_aex_err("Stored::sync(match)", e))?;
        }
        Ok(())
    }

    /// The `k` items of `namespace` nearest `query`: `(id, distance)`, nearest first, ties by id.
    pub fn match_text(&self, namespace: &str, query: &str, k: usize) -> Result<Vec<(String, u64)>> {
        Ok(self.match_text_via(namespace, query, k, None)?.0)
    }

    /// `match_text` with the path forced (`Some`) or chosen by size (`None`); says which was taken.
    pub fn match_text_via(
        &self,
        namespace: &str,
        query: &str,
        k: usize,
        force: Option<MatchPath>,
    ) -> Result<(Vec<(String, u64)>, MatchPath)> {
        check_namespace(namespace)?;
        if k == 0 {
            return Ok((Vec::new(), MatchPath::Scan));
        }
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.aux.contains_key(&AuxHistory::Match)
            && !guard.has_persisted_history(AuxHistory::Match.id())?
        {
            return Ok((Vec::new(), MatchPath::Scan));
        }
        let query_vec = compute_minhash_sketch(query).to_vec();
        let prefix = format!("{namespace}/");
        let mode = guard.recall_mode;
        let path = match (force, mode) {
            (Some(p), _) => p,
            (None, RecallMode::Scan) => MatchPath::Cached,
            (None, RecallMode::Library) => {
                let present = guard.aux_mut(AuxHistory::Match)?;
                if count_items(present, &prefix)? >= MATCH_INDEX_THRESHOLD {
                    MatchPath::Index
                } else {
                    MatchPath::Scan
                }
            }
        };
        let out = match path {
            MatchPath::Scan => {
                let present = guard.aux_mut(AuxHistory::Match)?;
                scan(present, &prefix, &query_vec, k)?
            }
            MatchPath::Index => indexed(&mut guard, namespace, &prefix, &query_vec, k)?,
            MatchPath::Cached => cached(&mut guard, namespace, &prefix, &query_vec, k)?,
        };
        Ok((out, path))
    }
}

fn count_items(present: &Present<Handle>, prefix: &str) -> Result<usize> {
    if present.len() == 0 {
        return Ok(0);
    }
    let mut n = 0usize;
    present
        .latest(
            &Region::prefix(prefix.as_bytes()),
            &PropSet::only(&[MATCH_PROP]),
            &mut |row| {
                if row.state == ValueState::Kept {
                    n += 1;
                }
                ControlFlow::Continue(())
            },
        )
        .map_err(|e| map_aex_err("Present::latest(match count)", e))?;
    Ok(n)
}

/// The items under `prefix` (or the one key `exact`), as `(id, text)`.
fn read_items(
    present: &Present<Handle>,
    region: Region,
    prefix: &str,
) -> Result<Vec<(String, String)>> {
    let len = present.len();
    if len == 0 {
        return Ok(Vec::new());
    }
    let Some(cut) = Cut::single(PropSet::only(&[MATCH_PROP]), region) else {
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
    let rows = request_rows(present, req).map_err(|e| map_aex_err("Present::request(match)", e))?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let value = row.value?;
            let key = std::str::from_utf8(&row.key).ok()?;
            let id = key.strip_prefix(prefix)?.to_string();
            Some((id, String::from_utf8_lossy(&value).into_owned()))
        })
        .collect())
}

fn distance_of(query: &[i64], text: &str) -> u64 {
    Distance::Mismatch.between(query, &compute_minhash_sketch(text)) as u64
}

fn scan(
    present: &Present<Handle>,
    prefix: &str,
    query: &[i64],
    k: usize,
) -> Result<Vec<(String, u64)>> {
    let items = read_items(present, Region::prefix(prefix.as_bytes()), prefix)?;
    let mut scored: Vec<(String, u64)> = items
        .into_iter()
        .map(|(id, text)| {
            let d = distance_of(query, &text);
            (id, d)
        })
        .collect();
    scored.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    scored.truncate(k);
    Ok(scored)
}

/// Rows under `prefix`: (id, time, hash), kept ones only.
fn rows_of(present: &Present<Handle>, prefix: &str) -> Result<Vec<(String, u64, [u8; 32])>> {
    let mut rows = Vec::new();
    if present.len() == 0 {
        return Ok(rows);
    }
    present
        .latest(
            &Region::prefix(prefix.as_bytes()),
            &PropSet::only(&[MATCH_PROP]),
            &mut |row| {
                if row.state == ValueState::Kept
                    && let Ok(key) = std::str::from_utf8(row.key)
                    && let Some(id) = key.strip_prefix(prefix)
                {
                    rows.push((id.to_string(), row.time, row.hash.0));
                }
                ControlFlow::Continue(())
            },
        )
        .map_err(|e| map_aex_err("Present::latest(match rows)", e))?;
    Ok(rows)
}

/// The scan over cached sketches: the hashes of the items are read (no values), an item whose
/// hash the cache holds is not read or sketched again, and the rest of the work is the distance.
fn cached(
    pool: &mut ShardPool,
    namespace: &str,
    prefix: &str,
    query: &[i64],
    k: usize,
) -> Result<Vec<(String, u64)>> {
    let rows = rows_of(pool.aux_mut(AuxHistory::Match)?, prefix)?;
    let mut cache = pool.match_cache.remove(namespace).unwrap_or_default();
    let mut next: std::collections::HashMap<String, ([u8; 32], [i64; 64])> =
        std::collections::HashMap::with_capacity(rows.len());
    let mut scored: Vec<(String, u64)> = Vec::with_capacity(rows.len());
    for (id, time, hash) in rows {
        let sketch = match cache.remove(&id) {
            Some((h, s)) if h == hash => s,
            _ => {
                let present = pool.aux.get(&AuxHistory::Match).expect("opened above");
                let value = present
                    .trace()
                    .value(time, item_key(namespace, &id).as_bytes(), MATCH_PROP)
                    .map_err(|e| map_aex_err("TraceRead::value(match)", e))?;
                compute_minhash_sketch(&String::from_utf8_lossy(&value))
            }
        };
        scored.push((
            id.clone(),
            Distance::Mismatch.between(query, &sketch) as u64,
        ));
        next.insert(id, (hash, sketch));
    }
    pool.match_cache.insert(namespace.to_string(), next);
    scored.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    scored.truncate(k);
    Ok(scored)
}

fn indexed(
    pool: &mut ShardPool,
    namespace: &str,
    prefix: &str,
    query: &[i64],
    k: usize,
) -> Result<Vec<(String, u64)>> {
    let op = op_name(namespace);
    if pool.sketches.get(&op).is_none() {
        pool.sketches.set(&op, text_sketch_for_items());
    }
    // Every item has an open execution before the query (the set is small; no time bound).
    let depth = pool.batch_depth;
    {
        let present = pool.aux_mut(AuxHistory::Match)?;
        let ids: Vec<String> = read_ids(present, prefix)?;
        present.trace_mut().begin_batch();
        for id in &ids {
            index_with(
                present,
                &op,
                &item_key(namespace, id),
                &PropSet::only(&[MATCH_PROP]),
                &mark_key(namespace, id),
                MATCH_MARK_PROP,
            )?;
        }
        if depth == 0 {
            present
                .trace_mut()
                .end_batch()
                .map_err(|e| map_aex_err("commit_batch(match)", e))?;
        }
    }
    let ShardPool { aux, sketches, .. } = pool;
    let present = aux.get(&AuxHistory::Match).expect("opened above");
    let mut pool_k = (k * 4).max(32);
    loop {
        let found = sketches
            .nearest_to(present, &op, query, pool_k, &[], &Alone)
            .map_err(|e| map_aex_err("Sketches::nearest_to(match)", e))?;
        let more = found.len() >= pool_k;
        let dmax = found.last().map(|(_, d)| *d);
        let mut seen = BTreeSet::new();
        let mut scored: Vec<(String, u64)> = Vec::new();
        for (exec, _) in &found {
            let Ok(key) = std::str::from_utf8(&exec.origin.arg) else {
                continue;
            };
            let Some(id) = key.strip_prefix(prefix) else {
                continue;
            };
            if !seen.insert(id.to_string()) {
                continue;
            }
            // The current text (an execution may be of an earlier one).
            if let Some((_, text)) = read_items(present, Region::point(key.as_bytes()), prefix)?
                .into_iter()
                .next()
            {
                scored.push((id.to_string(), distance_of(query, &text)));
            }
        }
        scored.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        let complete =
            !more || (scored.len() >= k && dmax.is_some_and(|dm| u128::from(scored[k - 1].1) < dm));
        if complete || pool_k >= 1 << 20 {
            scored.truncate(k);
            return Ok(scored);
        }
        pool_k *= 2;
    }
}

fn read_ids(present: &Present<Handle>, prefix: &str) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    if present.len() == 0 {
        return Ok(ids);
    }
    present
        .latest(
            &Region::prefix(prefix.as_bytes()),
            &PropSet::only(&[MATCH_PROP]),
            &mut |row| {
                if row.state == ValueState::Kept
                    && let Ok(key) = std::str::from_utf8(row.key)
                    && let Some(id) = key.strip_prefix(prefix)
                {
                    ids.push(id.to_string());
                }
                ControlFlow::Continue(())
            },
        )
        .map_err(|e| map_aex_err("Present::latest(match ids)", e))?;
    Ok(ids)
}

/// The item sketch: the text's MinHash (a blank text sketches as zeros; unlike a fact, an item
/// has no key to fall back on).
fn text_sketch_for_items() -> Sketch {
    use aex::near::SketchFact;
    Sketch::new(
        std::sync::Arc::new(|facts: &[SketchFact]| {
            let text = facts
                .first()
                .and_then(|f| f.value.as_deref())
                .map(|v| String::from_utf8_lossy(v).into_owned())
                .unwrap_or_default();
            Ok(compute_minhash_sketch(&text).to_vec())
        }),
        Distance::Mismatch,
    )
    .with_values()
}
