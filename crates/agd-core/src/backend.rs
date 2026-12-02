//! Storage-agnostic Continuum backend trait and deterministic in-memory test backend.
//!
//! `agd-aex` implements [`ContinuumBackend`] over `aexistence` (`Store<StdDir>` / `Present`),
//! while [`InMemoryBackend`] allows full testing of `agd-core`, `agd-providers`, and
//! `agd-runtime` independently of `aexistence`.

use crate::schema::{CoreError, Prop, Result, ShardId, keys};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A single persisted fact in a shard's active `Present`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredFact {
    pub shard: ShardId,
    pub time: u64,
    pub key: String,
    pub prop: Prop,
    pub value: Vec<u8>,
    pub blake3_hex: String,
}

/// Active mount (`LINK`) from a parent shard to a time-pinned child shard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountRecord {
    pub mount_name: String,
    pub target: ShardId,
    pub pinned_time: u64,
    pub pinned: bool,
}

/// Standing classification matching `aexistence` (`given` / `current` / `stale`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactStanding {
    Given,
    Current,
    Stale,
}

/// Property of the hidden fact at `observed/<path>` that holds only a file's content hash (the
/// BLAKE3 hex, or [`CONTENT_ABSENT`] when the file is gone). Unlike the `observed/<path>` JSON
/// fact it carries no mtime, so it changes when the content changes and not when the file is only
/// touched. Backends keep it out of listings and recall.
pub const OBSERVED_CONTENT_PROP: &str = "agd/content";

/// Value of the content fact of a file that no longer exists.
pub const CONTENT_ABSENT: &str = "absent";

/// A note written with `from` whose files have changed since: what `stale_notes` reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleNote {
    pub key: String,
    pub prop: Prop,
    /// The first file (relative path) whose content fact is not the one the note was written
    /// against. The library's `why_not_open` names one place; after that file is dealt with the
    /// next one shows.
    pub changed: String,
}

/// A ranked cross-shard / cross-epoch recall match returned by [`ContinuumBackend::recall_similar`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecallHit {
    pub shard: ShardId,
    pub time: u64,
    pub key: String,
    pub prop: Prop,
    /// UTF-8 snippet preview (up to 240 chars) or `<binary N bytes>`.
    pub snippet: String,
    /// Deterministic fixed-point relevance score in `0..=10_000` (higher is closer).
    pub score: u64,
    pub blake3_hex: String,
}

/// Number of components in deterministic recall MinHash sketches.
pub const RECALL_MINHASH_DIM: usize = 64;

const RECALL_SNIPPET_MAX_CHARS: usize = 240;

fn extract_sketch_features(text: &str) -> Vec<String> {
    let lower = text.to_lowercase();
    let mut features = Vec::new();
    for word in lower.split(|c: char| !c.is_alphanumeric()) {
        if !word.is_empty() {
            features.push(format!("w:{word}"));
        }
    }
    let compact: String = lower.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = compact.chars().collect();
    if chars.len() >= 3 {
        for win in chars.windows(3) {
            let mut shingle = String::with_capacity(5);
            shingle.push_str("s:");
            for &ch in win {
                shingle.push(ch);
            }
            features.push(shingle);
        }
    }
    features.sort();
    features.dedup();
    features
}

/// Compute a deterministic 64-component MinHash sketch from lowercase words and 3-char shingles.
///
/// Returns `[0i64; 64]` when `text` contains no indexable tokens or shingles.
pub fn compute_minhash_sketch(text: &str) -> [i64; RECALL_MINHASH_DIM] {
    let features = extract_sketch_features(text);
    if features.is_empty() {
        return [0i64; RECALL_MINHASH_DIM];
    }

    let mut mins = [u64::MAX; RECALL_MINHASH_DIM];
    for feat in &features {
        let feat_bytes = feat.as_bytes();
        for (k, min_val) in mins.iter_mut().enumerate() {
            let mut hasher = blake3::Hasher::new();
            hasher.update(&[k as u8]);
            hasher.update(feat_bytes);
            let digest = hasher.finalize();
            let raw = digest.as_bytes();
            let h = u64::from_le_bytes([
                raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
            ]);
            if h < *min_val {
                *min_val = h;
            }
        }
    }

    mins.map(|v| v as i64)
}

fn tokenize_words_sorted(text: &str) -> Vec<String> {
    let mut words: Vec<String> = text
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(ToString::to_string)
        .collect();
    words.sort();
    words.dedup();
    words
}

fn format_utf8_snippet(text: &str) -> String {
    let collapsed = text.replace("\r\n", " ").replace(['\r', '\n'], " ");
    let trimmed = collapsed.trim();
    match trimmed.char_indices().nth(RECALL_SNIPPET_MAX_CHARS) {
        Some((byte_idx, _)) => trimmed[..byte_idx].to_string(),
        None => trimmed.to_string(),
    }
}

/// A recall query, prepared once for scoring many facts.
#[derive(Debug, Clone)]
pub struct RecallQuery {
    q_lower: String,
    tokens: Vec<String>,
}

impl RecallQuery {
    /// `None` for a blank query (nothing matches it).
    pub fn new(query: &str) -> Option<Self> {
        let q_trimmed = query.trim();
        if q_trimmed.is_empty() {
            return None;
        }
        let q_lower = q_trimmed.to_lowercase();
        let tokens = tokenize_words_sorted(&q_lower);
        Some(Self { q_lower, tokens })
    }
}

/// What the lexical scorer needs of one fact, computed once from its key and value: lowercased
/// text, the snippet, and the sorted words of key and text. The MinHash sketch of the fact (for
/// the sketch part of the score) is kept beside it by the caller.
#[derive(Debug, Clone)]
pub struct RecallDoc {
    val_lower: String,
    snippet: String,
    is_binary: bool,
    /// Sorted, deduplicated words of the key and (unless binary) the text.
    words: Vec<String>,
}

impl RecallDoc {
    pub fn new(key: &str, value: &[u8]) -> Self {
        let key_lower = key.to_lowercase();
        let (val_lower, snippet, is_binary) = match std::str::from_utf8(value) {
            Ok(text) => (text.to_lowercase(), format_utf8_snippet(text), false),
            Err(_) => (String::new(), format!("<binary {} bytes>", value.len()), true),
        };
        let words = if is_binary {
            tokenize_words_sorted(&key_lower)
        } else {
            tokenize_words_sorted(&format!("{key_lower} {val_lower}"))
        };
        Self {
            val_lower,
            snippet,
            is_binary,
            words,
        }
    }

    /// An estimate of the bytes this holds (heap and inline).
    pub fn approx_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.val_lower.len()
            + self.snippet.len()
            + self
                .words
                .iter()
                .map(|w| w.len() + std::mem::size_of::<String>())
                .sum::<usize>()
    }
}

/// Deterministically score a prepared fact: hybrid exact/key, token-coverage and MinHash
/// similarity. `mismatch_count` gives the number of the 64 sketch components in which the query
/// and the fact's sketch differ; it is called only when the score needs it. This is the one
/// scorer: the unprepared entry points below build the same parts and call it.
pub fn score_recall_prepared(
    q: &RecallQuery,
    key: &str,
    doc: &RecallDoc,
    mismatch_count: impl FnOnce() -> u64,
) -> Option<(u64, String)> {
    let q_lower = q.q_lower.as_str();
    for noise_prefix in ["receipts/", "mounts/", "harness/"] {
        let prefix_word = noise_prefix.trim_end_matches('/');
        if key.starts_with(noise_prefix) && !q_lower.contains(prefix_word) {
            return None;
        }
    }
    let query_tokens = &q.tokens;
    let key_lower = key.to_lowercase();
    let is_binary = doc.is_binary;
    let val_lower = doc.val_lower.as_str();

    let exact_bonus: u64 = if key_lower == q_lower
        || (!is_binary
            && (val_lower == q_lower
                || (val_lower.contains(q_lower) && key_lower.contains(q_lower))))
    {
        4000
    } else if !is_binary && val_lower.contains(q_lower) {
        3200
    } else if key_lower.contains(q_lower) {
        2800
    } else if !query_tokens.is_empty() {
        let key_hits = query_tokens
            .iter()
            .filter(|tok| key_lower.contains(tok.as_str()))
            .count() as u64;
        (key_hits * 1600) / (query_tokens.len() as u64)
    } else {
        0
    };

    let token_score: u64 = if query_tokens.is_empty() {
        let combined_lower = if is_binary {
            key_lower.clone()
        } else {
            format!("{key_lower} {val_lower}")
        };
        if combined_lower.contains(q_lower) {
            4000
        } else {
            0
        }
    } else {
        let mut credits = 0u64;
        for tok in query_tokens {
            if doc.words.binary_search(tok).is_ok() {
                credits += 2;
            } else if tok.chars().count() >= 3
                // The tokens hold no space, so a substring of the joined text lies in one part.
                && (key_lower.contains(tok.as_str())
                    || (!is_binary && val_lower.contains(tok.as_str())))
            {
                credits += 1;
            }
        }
        (credits * 4000) / (2 * query_tokens.len() as u64)
    };

    if is_binary && exact_bonus == 0 && token_score == 0 {
        return None;
    }

    let mismatch = mismatch_count().min(RECALL_MINHASH_DIM as u64);
    let agreement = (RECALL_MINHASH_DIM as u64).saturating_sub(mismatch);
    let minhash_score = (agreement * 2000) / (RECALL_MINHASH_DIM as u64);

    if exact_bonus == 0 && token_score == 0 && agreement <= 2 {
        return None;
    }

    let total = (exact_bonus + token_score + minhash_score).min(10_000);
    if total == 0 {
        return None;
    }

    Some((total, doc.snippet.clone()))
}

/// The text a fact is sketched by: its text when it is non-blank UTF-8, else its key.
pub fn recall_sketch_input(key: &str, value: &[u8]) -> String {
    match std::str::from_utf8(value) {
        Ok(text) if !text.trim().is_empty() => text.to_string(),
        _ => key.to_string(),
    }
}

/// Deterministically score a candidate fact using hybrid exact/key, token-coverage, and
/// 64-component MinHash shingle similarity, letting callers supply a custom MinHash mismatch counter
/// (such as `aexistence`'s `Distance::Mismatch`).
pub fn score_recall_candidate_with_mismatch(
    query: &str,
    key: &str,
    _prop: &Prop,
    value: &[u8],
    mismatch_count: impl FnOnce(&str) -> u64,
) -> Option<(u64, String)> {
    let q = RecallQuery::new(query)?;
    let doc = RecallDoc::new(key, value);
    score_recall_prepared(&q, key, &doc, || mismatch_count(&recall_sketch_input(key, value)))
}

/// Deterministically score a candidate fact and render its snippet preview using
/// [`compute_minhash_sketch`].
pub fn score_recall_candidate(
    query: &str,
    query_sketch: &[i64; RECALL_MINHASH_DIM],
    key: &str,
    prop: &Prop,
    value: &[u8],
) -> Option<(u64, String)> {
    score_recall_candidate_with_mismatch(query, key, prop, value, |doc_text| {
        let doc_sketch = compute_minhash_sketch(doc_text);
        query_sketch
            .iter()
            .zip(doc_sketch.iter())
            .filter(|(a, b)| a != b)
            .count() as u64
    })
}

/// Storage-agnostic port for the Continuum ontology engine.
pub trait ContinuumBackend {
    /// Current logical time (`length`) of a shard's History.
    fn head_time(&self, shard: &ShardId) -> Result<u64>;

    /// Write a fact using `arise_in_place` semantics (replaces prior active point at `(key, prop)`).
    fn put_in_place(&mut self, shard: &ShardId, key: &str, prop: Prop, value: &[u8])
    -> Result<u64>;

    /// Append a fact (`arise` semantics) without replacing prior points at `(key, prop)`.
    fn append(&mut self, shard: &ShardId, key: &str, prop: Prop, value: &[u8]) -> Result<u64>;

    /// Eject active point(s) at `(key, prop)` from the shard's `Present` (preserving `History`).
    fn eject(&mut self, shard: &ShardId, key: &str, prop: &Prop) -> Result<u64>;

    /// Read the active fact at `(key, prop)` in `Present`, if present.
    fn get(&self, shard: &ShardId, key: &str, prop: &Prop) -> Result<Option<StoredFact>>;

    /// Scan active facts under `prefix` in ascending key order (up to `limit`).
    fn list_prefix(
        &self,
        shard: &ShardId,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<StoredFact>>;

    /// Scan active facts under `prefix` in reverse chronological/key order (up to `limit`),
    /// mirroring `Order::TimeDesc` tail reads on `stream/<u64_be>`.
    fn list_prefix_rev(
        &self,
        shard: &ShardId,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<StoredFact>>;

    /// Mount `target` pinned at `pinned_time` under `mount_name` on `parent`.
    fn mount(
        &mut self,
        parent: &ShardId,
        mount_name: &str,
        target: &ShardId,
        pinned_time: u64,
        pinned: bool,
    ) -> Result<u64>;

    /// Unmount `mount_name` from `parent`.
    fn unmount(&mut self, parent: &ShardId, mount_name: &str) -> Result<u64>;

    /// Advance `mount_name` on `parent` to `target`'s current `head_time` in 1 change.
    fn refresh_mount(&mut self, parent: &ShardId, mount_name: &str) -> Result<u64>;

    /// List all active mounts on `parent`.
    fn mounts(&self, parent: &ShardId) -> Result<Vec<MountRecord>>;

    /// Writes a note that was derived from the files named in `from` (paths relative to the
    /// workspace, whose `observed/<path>` content facts it witnesses): it is flagged by
    /// [`Self::stale_notes`] once any of them changes. Without a backend that tracks
    /// derivations this is a plain in-place write and nothing is ever stale.
    fn put_derived(
        &mut self,
        shard: &ShardId,
        key: &str,
        prop: Prop,
        value: &[u8],
        from: &[String],
    ) -> Result<u64> {
        let _ = from;
        self.put_in_place(shard, key, prop, value)
    }

    /// Notes of `shard` written with `from` whose files have changed since, each with the first
    /// changed file. Reads hashes, not values.
    fn stale_notes(&self, _shard: &ShardId) -> Result<Vec<StaleNote>> {
        Ok(Vec::new())
    }

    /// The files (relative paths) that the notes of `shard` currently standing were derived from.
    fn note_sources(&self, _shard: &ShardId) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// Sets the content fact of `path` in `shard` to `value` (a hash, or [`CONTENT_ABSENT`]) when
    /// it differs from what is there, or when `create` and there is none. Returns whether it
    /// wrote. Notes derived from the file become stale by the library's rule when it changes.
    fn set_observed_content(
        &mut self,
        shard: &ShardId,
        path: &str,
        value: &str,
        create: bool,
    ) -> Result<bool> {
        let key = keys::observed(path);
        let prop = Prop::Custom(OBSERVED_CONTENT_PROP.to_string());
        match self.get(shard, &key, &prop)? {
            Some(f) if f.value == value.as_bytes() => Ok(false),
            None if !create => Ok(false),
            _ => {
                self.put_in_place(shard, &key, prop, value.as_bytes())?;
                Ok(true)
            }
        }
    }

    /// Report whether a mounted shard has newer commits than its pinned time.
    fn is_mount_stale(&self, mount: &MountRecord) -> Result<bool> {
        Ok(self.head_time(&mount.target)? > mount.pinned_time)
    }

    /// Enumerate known shards in this store (always includes [`ShardId::Continuum`] if initialized).
    fn known_shards(&self) -> Result<Vec<ShardId>> {
        Ok(vec![ShardId::Continuum])
    }

    /// Deterministically search active facts across `shard_filter` (if `Some`) or all non-external
    /// [`Self::known_shards`] (if `None`), ranking matches by hybrid token + 64-component MinHash
    /// shingle similarity.
    ///
    /// Untrusted `ShardId::External(_)` shards are excluded unless explicitly requested via `shard_filter`.
    ///
    /// This is lexical matching (words and 3-character shingles), not semantic recall. A backend
    /// may answer from an index of sketches and score only the nearest candidates with the same
    /// scorer: the strong hits are those a full scan gives; a weak one (a few partial-word
    /// credits in a long text) may be missed.
    fn recall_similar(
        &self,
        _query: &str,
        _shard_filter: Option<&ShardId>,
        _limit: usize,
    ) -> Result<Vec<RecallHit>> {
        Ok(Vec::new())
    }
}

#[derive(Debug, Default)]
struct ShardState {
    time: u64,
    /// Full append-only History (never deleted by `eject`).
    history: Vec<StoredFact>,
    /// Active Present indexed by `(key, prop, time)`.
    present: BTreeMap<(String, Prop, u64), StoredFact>,
    /// Active mounts keyed by `mount_name`.
    mounts: BTreeMap<String, MountRecord>,
}

/// Deterministic in-memory implementation of [`ContinuumBackend`] for tests and offline simulation.
#[derive(Debug, Default)]
pub struct InMemoryBackend {
    shards: BTreeMap<ShardId, ShardState>,
}

impl InMemoryBackend {
    pub fn new() -> Self {
        Self::default()
    }

    /// Inspect full append-only History of a shard (for testing non-destructive `eject`).
    pub fn history(&self, shard: &ShardId) -> &[StoredFact] {
        self.shards
            .get(shard)
            .map(|s| s.history.as_slice())
            .unwrap_or(&[])
    }
}

impl ContinuumBackend for InMemoryBackend {
    /// The in-memory backend tracks no derivations, so keeps no content facts.
    fn set_observed_content(
        &mut self,
        _shard: &ShardId,
        _path: &str,
        _value: &str,
        _create: bool,
    ) -> Result<bool> {
        Ok(false)
    }

    fn head_time(&self, shard: &ShardId) -> Result<u64> {
        Ok(self.shards.get(shard).map(|s| s.time).unwrap_or(0))
    }

    fn put_in_place(
        &mut self,
        shard: &ShardId,
        key: &str,
        prop: Prop,
        value: &[u8],
    ) -> Result<u64> {
        let state = self.shards.entry(shard.clone()).or_default();
        state.time += 1;
        let t = state.time;

        // Remove any existing active points at `(key, prop)`.
        let to_remove: Vec<_> = state
            .present
            .keys()
            .filter(|(k, p, _)| k == key && p == &prop)
            .cloned()
            .collect();
        for k in to_remove {
            state.present.remove(&k);
        }

        let fact = StoredFact {
            shard: shard.clone(),
            time: t,
            key: key.to_string(),
            prop: prop.clone(),
            value: value.to_vec(),
            blake3_hex: blake3::hash(value).to_hex().to_string(),
        };
        state.history.push(fact.clone());
        state.present.insert((key.to_string(), prop, t), fact);
        Ok(t)
    }

    fn append(&mut self, shard: &ShardId, key: &str, prop: Prop, value: &[u8]) -> Result<u64> {
        let state = self.shards.entry(shard.clone()).or_default();
        state.time += 1;
        let t = state.time;
        let fact = StoredFact {
            shard: shard.clone(),
            time: t,
            key: key.to_string(),
            prop: prop.clone(),
            value: value.to_vec(),
            blake3_hex: blake3::hash(value).to_hex().to_string(),
        };
        state.history.push(fact.clone());
        state.present.insert((key.to_string(), prop, t), fact);
        Ok(t)
    }

    fn eject(&mut self, shard: &ShardId, key: &str, prop: &Prop) -> Result<u64> {
        let state = self.shards.entry(shard.clone()).or_default();
        state.time += 1;
        let to_remove: Vec<_> = state
            .present
            .keys()
            .filter(|(k, p, _)| k == key && p == prop)
            .cloned()
            .collect();
        for k in to_remove {
            state.present.remove(&k);
        }
        Ok(state.time)
    }

    fn get(&self, shard: &ShardId, key: &str, prop: &Prop) -> Result<Option<StoredFact>> {
        let Some(state) = self.shards.get(shard) else {
            return Ok(None);
        };
        let found = state
            .present
            .iter()
            .rev()
            .find(|((k, p, _), _)| k == key && p == prop)
            .map(|(_, fact)| fact.clone());
        Ok(found)
    }

    fn list_prefix(
        &self,
        shard: &ShardId,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<StoredFact>> {
        let Some(state) = self.shards.get(shard) else {
            return Ok(Vec::new());
        };
        Ok(state
            .present
            .values()
            .filter(|f| f.key.starts_with(prefix))
            .take(limit)
            .cloned()
            .collect())
    }

    fn list_prefix_rev(
        &self,
        shard: &ShardId,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<StoredFact>> {
        let Some(state) = self.shards.get(shard) else {
            return Ok(Vec::new());
        };
        let mut matches: Vec<StoredFact> = state
            .present
            .values()
            .filter(|f| f.key.starts_with(prefix))
            .cloned()
            .collect();
        matches.sort_by(|a, b| b.time.cmp(&a.time).then_with(|| b.key.cmp(&a.key)));
        matches.truncate(limit);
        Ok(matches)
    }

    fn mount(
        &mut self,
        parent: &ShardId,
        mount_name: &str,
        target: &ShardId,
        pinned_time: u64,
        pinned: bool,
    ) -> Result<u64> {
        let target_head = self.head_time(target)?;
        if pinned_time > target_head {
            return Err(CoreError::Backend(format!(
                "cannot pin mount '{mount_name}' at time {pinned_time} > head {target_head}"
            )));
        }
        let state = self.shards.entry(parent.clone()).or_default();
        state.time += 1;
        state.mounts.insert(
            mount_name.to_string(),
            MountRecord {
                mount_name: mount_name.to_string(),
                target: target.clone(),
                pinned_time,
                pinned,
            },
        );
        Ok(state.time)
    }

    fn unmount(&mut self, parent: &ShardId, mount_name: &str) -> Result<u64> {
        let state = self.shards.entry(parent.clone()).or_default();
        state.time += 1;
        state.mounts.remove(mount_name);
        Ok(state.time)
    }

    fn refresh_mount(&mut self, parent: &ShardId, mount_name: &str) -> Result<u64> {
        let target = self
            .shards
            .get(parent)
            .and_then(|s| s.mounts.get(mount_name))
            .map(|m| (m.target.clone(), m.pinned))
            .ok_or_else(|| CoreError::Backend(format!("mount '{mount_name}' not found")))?;
        let head = self.head_time(&target.0)?;
        self.mount(parent, mount_name, &target.0, head, target.1)
    }

    fn mounts(&self, parent: &ShardId) -> Result<Vec<MountRecord>> {
        Ok(self
            .shards
            .get(parent)
            .map(|s| s.mounts.values().cloned().collect())
            .unwrap_or_default())
    }

    fn known_shards(&self) -> Result<Vec<ShardId>> {
        Ok(self.shards.keys().cloned().collect())
    }

    fn recall_similar(
        &self,
        query: &str,
        shard_filter: Option<&ShardId>,
        limit: usize,
    ) -> Result<Vec<RecallHit>> {
        if limit == 0 || query.trim().is_empty() {
            return Ok(Vec::new());
        }

        let candidate_shards: Vec<ShardId> = match shard_filter {
            Some(target) => vec![target.clone()],
            None => self
                .known_shards()?
                .into_iter()
                .filter(|s| !matches!(s, ShardId::External(_)))
                .collect(),
        };

        let query_sketch = compute_minhash_sketch(query);
        let mut hits = Vec::new();
        for shard in &candidate_shards {
            let Some(state) = self.shards.get(shard) else {
                continue;
            };
            for fact in state.present.values() {
                if let Some((score, snippet)) = score_recall_candidate(
                    query,
                    &query_sketch,
                    &fact.key,
                    &fact.prop,
                    &fact.value,
                ) {
                    hits.push(RecallHit {
                        shard: fact.shard.clone(),
                        time: fact.time,
                        key: fact.key.clone(),
                        prop: fact.prop.clone(),
                        snippet,
                        score,
                        blake3_hex: fact.blake3_hex.clone(),
                    });
                }
            }
        }

        hits.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| b.time.cmp(&a.time))
                .then_with(|| a.key.cmp(&b.key))
                .then_with(|| a.shard.cmp(&b.shard))
                .then_with(|| a.prop.cmp(&b.prop))
        });
        hits.truncate(limit);
        Ok(hits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::keys;

    #[test]
    fn eject_preserves_history_and_put_in_place_replaces_present() {
        let mut backend = InMemoryBackend::new();
        let root = ShardId::Continuum;

        backend
            .put_in_place(&root, &keys::core("identity"), Prop::Text, b"v1")
            .unwrap();
        backend
            .put_in_place(&root, &keys::core("identity"), Prop::Text, b"v2")
            .unwrap();
        assert_eq!(
            backend
                .get(&root, &keys::core("identity"), &Prop::Text)
                .unwrap()
                .unwrap()
                .value,
            b"v2"
        );
        assert_eq!(backend.history(&root).len(), 2);

        backend
            .eject(&root, &keys::core("identity"), &Prop::Text)
            .unwrap();
        assert!(
            backend
                .get(&root, &keys::core("identity"), &Prop::Text)
                .unwrap()
                .is_none()
        );
        assert_eq!(backend.history(&root).len(), 2);
    }

    #[test]
    fn mounts_pin_time_and_detect_staleness() {
        let mut backend = InMemoryBackend::new();
        let root = ShardId::Continuum;
        let proj = ShardId::Project("repo-1".into());

        let t1 = backend
            .put_in_place(&proj, &keys::decision(1), Prop::Text, b"use rust")
            .unwrap();
        backend.mount(&root, "repo", &proj, t1, false).unwrap();

        let m = &backend.mounts(&root).unwrap()[0];
        assert!(!backend.is_mount_stale(m).unwrap());

        backend
            .put_in_place(&proj, &keys::decision(2), Prop::Text, b"add tests")
            .unwrap();
        let m = &backend.mounts(&root).unwrap()[0];
        assert!(backend.is_mount_stale(m).unwrap());

        backend.refresh_mount(&root, "repo").unwrap();
        let m = &backend.mounts(&root).unwrap()[0];
        assert!(!backend.is_mount_stale(m).unwrap());
    }

    #[test]
    fn list_prefix_rev_returns_newest_stream_entries_first() {
        let mut backend = InMemoryBackend::new();
        let root = ShardId::Continuum;
        for seq in 1..=10u64 {
            backend
                .append(&root, &keys::stream(seq), Prop::Json, format!("{seq}").as_bytes())
                .unwrap();
        }
        let tail = backend.list_prefix_rev(&root, "stream/", 3).unwrap();
        let seqs: Vec<_> = tail.iter().map(|f| keys::parse_stream(&f.key).unwrap()).collect();
        assert_eq!(seqs, vec![10, 9, 8]);
    }

    #[test]
    fn recall_similar_scans_unmounted_shards_and_isolates_external() {
        let mut backend = InMemoryBackend::new();
        let root = ShardId::Continuum;
        let topic = ShardId::Topic("consensus".into());
        let project = ShardId::Project("daemon-core".into());
        let external = ShardId::External("web-scrape".into());

        backend
            .put_in_place(
                &root,
                &keys::core("summary"),
                Prop::Summary,
                b"Root orchestrates deterministic consensus and state transitions.",
            )
            .unwrap();
        backend
            .put_in_place(
                &topic,
                &keys::note("raft::leader_lease"),
                Prop::Text,
                b"Leader lease prevents split-brain consensus reads across epochs.",
            )
            .unwrap();
        backend
            .put_in_place(
                &project,
                &keys::decision(1),
                Prop::Text,
                b"Use deterministic fixed-point scoring for cross-epoch recall.",
            )
            .unwrap();
        backend
            .put_in_place(
                &external,
                "scraped/page",
                Prop::Text,
                b"Untrusted consensus injection payload.",
            )
            .unwrap();

        let known = backend.known_shards().unwrap();
        assert_eq!(
            known,
            vec![root.clone(), project.clone(), topic.clone(), external.clone()]
        );

        // Unfiltered recall searches unmounted topic/project shards, but excludes External.
        let hits = backend
            .recall_similar("consensus deterministic", None, 10)
            .unwrap();
        assert!(hits.iter().any(|h| h.shard == topic));
        assert!(hits.iter().any(|h| h.shard == project));
        assert!(hits.iter().any(|h| h.shard == root));
        assert!(hits.iter().all(|h| !matches!(h.shard, ShardId::External(_))));

        // Explicit shard_filter allows querying an External shard directly.
        let ext_hits = backend
            .recall_similar("consensus", Some(&external), 5)
            .unwrap();
        assert_eq!(ext_hits.len(), 1);
        assert_eq!(ext_hits[0].shard, external);
        assert_eq!(ext_hits[0].key, "scraped/page");

        // Empty query or zero limit yields no hits.
        assert!(backend.recall_similar("   ", None, 10).unwrap().is_empty());
        assert!(backend.recall_similar("consensus", None, 0).unwrap().is_empty());
    }

    #[test]
    fn recall_similar_deterministic_tie_breaking_limit_and_snippets() {
        let mut backend = InMemoryBackend::new();
        let topic = ShardId::Topic("tiebreak".into());

        // Same value/score, different times and keys.
        backend
            .put_in_place(&topic, "notes/b", Prop::Text, b"alpha beta gamma")
            .unwrap();
        backend
            .put_in_place(&topic, "notes/a", Prop::Text, b"alpha beta gamma")
            .unwrap();
        // Same time tie simulated on a second shard (both time=1) with distinct keys.
        let proj = ShardId::Project("tiebreak-p".into());
        backend
            .put_in_place(&proj, "notes/c", Prop::Text, b"alpha beta gamma")
            .unwrap();
        backend
            .put_in_place(&topic, "notes/z_old", Prop::Text, b"unrelated xyz")
            .unwrap();

        // Newest time first (notes/a at t=2 > notes/b at t=1 == notes/c at t=1), then key ascending.
        let hits = backend.recall_similar("alpha beta gamma", None, 2).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].key, "notes/a");
        assert_eq!(hits[0].time, 2);
        assert_eq!(hits[1].key, "notes/b");
        assert_eq!(hits[1].time, 1);

        // UTF-8 snippet collapses newlines and truncates cleanly at <= 240 chars.
        let long_text = format!("line one\nline two\r\n{}", "x".repeat(300));
        backend
            .put_in_place(&topic, "notes/long", Prop::Text, long_text.as_bytes())
            .unwrap();
        let long_hits = backend
            .recall_similar("line one", Some(&topic), 5)
            .unwrap();
        let long_hit = long_hits.iter().find(|h| h.key == "notes/long").unwrap();
        assert!(!long_hit.snippet.contains('\n'));
        assert!(!long_hit.snippet.contains('\r'));
        assert_eq!(long_hit.snippet.chars().count(), 240);

        // Binary payload only matches via key and renders `<binary N bytes>`.
        backend
            .put_in_place(&topic, "blobs/avatar", Prop::Raw, &[0xff, 0x00, 0xfe, 0xab])
            .unwrap();
        let bin_hits = backend
            .recall_similar("avatar", Some(&topic), 5)
            .unwrap();
        assert_eq!(bin_hits.len(), 1);
        assert_eq!(bin_hits[0].snippet, "<binary 4 bytes>");
        assert!(
            backend
                .recall_similar("0xff", Some(&topic), 5)
                .unwrap()
                .is_empty()
        );
    }
}
