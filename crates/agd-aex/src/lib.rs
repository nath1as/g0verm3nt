#![forbid(unsafe_code)]
#![warn(clippy::all)]

//! Sole synchronous `aexistence` (`cnt` → `aex`) storage adapter for `agathodaemon`.
//!
//! Isolates all `cnt` / `cnt-core` / `cnt-trace` imports behind [`agd_core::backend::ContinuumBackend`]
//! so Wave 34–36 upstream updates (`ReadPresent`, `Stored` pre-write options, `cnt` → `aex` rename)
//! touch only this crate.
//!
//! Key responsibilities (`ARCHITECTURE.md` §4):
//! - Maps [`ShardId`] deterministically to 32-byte [`aex::HistoryId`] inside one `Store<StdDir>`.
//! - Bounds open file descriptors (`6–8 + 3S` FDs per open `FileTrace`) via an LRU [`ShardPool`]
//!   that keeps `ShardId::Continuum` resident and evicts idle child shards cleanly.
//! - Sets `set_similar` (`text`, `summary`), `set_compressed` (`json`, `raw`), and
//!   `enable_mapping()` on the empty `Stored` before the first write; `aex` persists them in
//!   `MANIFEST` v7, so reopen only back-fills Histories created under the older per-open scheme.
//! - Stores shard mounts both as native `aexistence` `LINK` facts (`Present::link_at`) under
//!   `mounts/<name>/` and structured [`MountRecord`] metadata so composed views and Focus locks
//!   stay synchronized across restarts.

// Alias upstream crates here so Wave 36 (`cnt` -> `aex`) is a 3-line swap.
use aex::aex_core;
use aex::aex_trace;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

mod handle;
mod matching;
mod notes;
pub mod observations;
mod recall;
mod scan;
pub mod shared_pool;
pub use handle::DynHome;
pub use shared_pool::{SharedPool, SharedPoolCurator, public_history_id};

/// The in-memory and fault-injecting homes, for tests of everything above the adapter (no
/// network). `Home` is the trait a driver implements.
pub mod home {
    pub use super::aex_trace::home::{FaultHome, Home, MemHome};
}
use handle::{Backing, Handle, fenced_at};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use aex::{
    Alone, Ask, Bound, ComputeOptions, Distance, Present, Request, Sketch, Sketches, Standing,
};
use aex_core::{
    Cut, Error as AexError, Expr, FactIn, HistoryId, Order, PropSet, Region, TraceRead,
    ValueState,
};
use aex_trace::file::Durability;
use aex_trace::io::std::StdDir;
use agd_core::backend::{
    ContinuumBackend, FactStanding, MountRecord, OBSERVED_CONTENT_PROP, RecallHit, StaleNote,
    StoredFact, compute_minhash_sketch, score_recall_candidate_with_mismatch,
};
use agd_core::schema::{CoreError, Prop, Result, ShardId};
use serde::{Deserialize, Serialize};

/// Subdirectory inside `<store_dir>` holding `STORE`, `STORE.lock`, and `h000001/` traces.
const AEX_STORE_SUBDIR: &str = "aex";

/// Writer holder tag recorded in `aexistence` lock metadata.
const WRITER_HOLDER_NAME: &str = "agathodaemond";

/// Internal property storing serialized [`MountRecord`] metadata alongside native `cnt/link` facts.
const MOUNT_META_PROP: &[u8] = b"agd/mount_meta";

/// Deterministic operator name for shard catalog derivations (`Present::compute_with`).
const CATALOG_OP: &[u8] = b"agd/shard_catalog/v1";

/// Key where the derived [`ShardCatalog`] JSON fact is stored inside each shard.
const CATALOG_KEY: &str = "meta/catalog";

/// Internal property storing the derived [`ShardCatalog`] JSON fact.
const CATALOG_PROP: &[u8] = b"agd/catalog";

/// Internal property storing known non-Continuum shard slugs on `ShardId::Continuum`.
const SHARD_INDEX_PROP: &[u8] = b"agd/shard_index";

/// Property of the facts in the daemon-owned telemetry History.
const TELEMETRY_PROP: &[u8] = b"agd/telemetry";

/// Property of the facts in the daemon-owned apperception-record History.
const APPERCEPTION_PROP: &[u8] = b"agd/apperception";

/// Deterministic 32-byte [`HistoryId`] of the daemon-owned apperception-record History (the
/// decisions the small decider took, with the user's words). Like the telemetry History it is
/// not derived from a [`ShardId`], so nothing can mount, list, recall or materialise it.
pub fn apperception_history_id() -> HistoryId {
    HistoryId(*blake3::hash(b"agathodaemon/apperception/v1").as_bytes())
}

/// The daemon-owned Histories that are not shards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum AuxHistory {
    Telemetry,
    Apperception,
    State,
    Match,
}

impl AuxHistory {
    fn id(self) -> HistoryId {
        match self {
            Self::Telemetry => telemetry_history_id(),
            Self::Apperception => apperception_history_id(),
            Self::State => state_history_id(),
            Self::Match => match_history_id(),
        }
    }

    fn prop(self) -> &'static [u8] {
        match self {
            Self::Telemetry => TELEMETRY_PROP,
            Self::Apperception => APPERCEPTION_PROP,
            Self::State => STATE_PROP,
            Self::Match => matching::MATCH_PROP,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Telemetry => "telemetry",
            Self::Apperception => "apperception",
            Self::State => "state",
            Self::Match => "match",
        }
    }

    /// The kind name used by `agd store usage`.
    fn kind(self) -> &'static str {
        match self {
            Self::Telemetry => "telemetry",
            Self::Apperception => "apperception",
            Self::State => "daemon-state",
            Self::Match => "match-index",
        }
    }
}

/// Property of the facts in the daemon-owned state History (small daemon files that must
/// survive a sleep of a hosted mind: vault, chosen model, prices, MCP pins, eval summary).
const STATE_PROP: &[u8] = b"agd/state";

/// Deterministic 32-byte [`HistoryId`] of the daemon-owned state History. Like the telemetry
/// History it is not derived from a [`ShardId`]: nothing can mount, list, recall or materialise it.
pub fn state_history_id() -> HistoryId {
    HistoryId(*blake3::hash(b"agathodaemon/state/v1").as_bytes())
}

/// Deterministic 32-byte [`HistoryId`] of the daemon-owned History that holds the item sets of
/// `match_text`. Not derived from a [`ShardId`]: nothing can mount, list or recall it.
pub fn match_history_id() -> HistoryId {
    HistoryId(*blake3::hash(b"agathodaemon/match/v1").as_bytes())
}

/// Deterministic 32-byte [`HistoryId`] of the daemon-owned telemetry History. It is not derived
/// from a [`ShardId`]: no shard (and so no mount, listing, recall or materialisation) can name it.
pub fn telemetry_history_id() -> HistoryId {
    HistoryId(*blake3::hash(b"agathodaemon/telemetry/v1").as_bytes())
}

/// How recall (and `match_text`) find their answer. Both give the same result as scoring every
/// fact; they differ in how.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RecallMode {
    /// A scan over an in-memory cache of what the scorer needs of each fact. Exact at every size;
    /// writes nothing to the store. The default.
    #[default]
    Scan,
    /// The library's nearest-match index (`Sketches::nearest_to`) over one execution per fact in
    /// the store, rescored by the same scorer. Off by default: the library's cold start after a
    /// restart is too slow, and only the strong hits are guaranteed to be the scan's (see
    /// `recall.rs`).
    Library,
}

/// Default maximum open `Present<Handle>` handles in [`ShardPool`].
pub const DEFAULT_MAX_OPEN_SHARDS: usize = 32;

/// User-visible property set excluding internal mount/link, derived catalog, and shard-index facts.
fn user_props() -> PropSet {
    PropSet::all_but(&[
        aex::LINK,
        MOUNT_META_PROP,
        CATALOG_PROP,
        SHARD_INDEX_PROP,
        recall::RECALL_PROD_PROP,
        OBSERVED_CONTENT_PROP.as_bytes(),
    ])
}

fn shard_index_key(shard: &ShardId) -> String {
    format!("meta/shards/{}", shard.slug())
}

fn shard_from_slug(slug: &str) -> Option<ShardId> {
    if slug == "continuum" {
        Some(ShardId::Continuum)
    } else if let Some(id) = slug.strip_prefix("project:") {
        Some(ShardId::Project(id.to_string()))
    } else if let Some(id) = slug.strip_prefix("topic:") {
        Some(ShardId::Topic(id.to_string()))
    } else if let Some(id) = slug.strip_prefix("external:") {
        Some(ShardId::External(id.to_string()))
    } else if let Some(id) = slug.strip_prefix("agent:") {
        Some(ShardId::Agent(id.to_string()))
    } else {
        slug.strip_prefix("swarm:")
            .map(|id| ShardId::Swarm(id.to_string()))
    }
}

/// Deterministic summary catalog derived from a shard's active user facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShardCatalog {
    /// Canonical shard slug (`ShardId::slug`).
    pub shard: String,
    /// Number of active user facts in the shard's `Present`.
    pub fact_count: usize,
    /// Total byte length across all active user fact values.
    pub total_value_bytes: u64,
    /// Fact counts grouped by top-level key prefix before `'/'` (or `"(root)"`).
    pub prefix_counts: BTreeMap<String, usize>,
}

/// Result of running or reusing a shard catalog derivation via `Present::compute_with`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogComputeReport {
    /// Derived (or reused) shard catalog.
    pub catalog: ShardCatalog,
    /// Whether `aexistence` reused an open execution instead of re-running the operator.
    pub reused: bool,
    /// Commit time of the derivation or reuse merge, or `None` when already up to date.
    pub committed_time: Option<u64>,
    /// Number of operator evaluations performed (`0` when reused).
    pub runs: u32,
}

/// Tally of `aexistence` [`Standing`] classifications across a shard's active `Present`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShardStandingReport {
    /// Facts arisen without origin (base user facts).
    pub given: usize,
    /// Derived facts whose origin cut still matches the current `Present`.
    pub current: usize,
    /// Derived facts whose origin cut no longer matches the current `Present`.
    pub stale: usize,
    /// Derived facts whose openness cannot be decided across unreachable/pruned links.
    pub unknown: usize,
}

impl ShardStandingReport {
    /// Roll up per-fact standing counts into a coarse [`FactStanding`].
    pub fn overall_standing(&self) -> FactStanding {
        if self.stale > 0 {
            FactStanding::Stale
        } else if self.current > 0 {
            FactStanding::Current
        } else {
            FactStanding::Given
        }
    }
}

/// Configuration for [`AexBackend`] and its [`ShardPool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AexConfig {
    /// Maximum open `Present<Handle>` writers held simultaneously (`>= 2`).
    pub max_open_shards: usize,
    /// Whether to `sync()` the shard's `FileTrace` after each mutation.
    pub sync_on_write: bool,
}

impl Default for AexConfig {
    fn default() -> Self {
        Self {
            max_open_shards: DEFAULT_MAX_OPEN_SHARDS,
            sync_on_write: true,
        }
    }
}

/// Deterministic 32-byte [`HistoryId`] for a canonical [`ShardId`].
pub fn shard_history_id(shard: &ShardId) -> HistoryId {
    let tag = format!("agathodaemon/shard/v1:{}", shard.slug());
    HistoryId(*blake3::hash(tag.as_bytes()).as_bytes())
}

fn map_aex_err(context: &str, err: AexError) -> CoreError {
    if let Some(at) = fenced_at(&err) {
        return CoreError::Fenced { at };
    }
    CoreError::Backend(format!("{context}: {err:?}"))
}

/// A row of an answer with its value, owned.
struct OwnedRow {
    key: Vec<u8>,
    prop: Vec<u8>,
    time: u64,
    hash: [u8; 32],
    /// The value is kept (not pruned or never kept).
    kept: bool,
    value: Option<Vec<u8>>,
}

/// `Present::request` with values, as owned rows. `Present::request` reads each value from inside
/// the scan of the trace; a homed History holds its lock for the whole scan and takes it again
/// for the value, so for one the rows are asked for without values and the values read after
/// (the same bytes, read by `(time, key, prop)`).
fn request_rows(
    present: &Present<Handle>,
    mut req: Request,
) -> std::result::Result<Vec<OwnedRow>, AexError> {
    let want_values = req.values;
    let two_phase = want_values && present.trace().is_homed();
    if two_phase {
        req.values = false;
    }
    let ans = present.request(&req, &Alone)?;
    let mut out = Vec::with_capacity(ans.rows.len());
    for row in ans.rows {
        let value = if two_phase {
            if row.state == ValueState::Kept {
                Some(
                    present
                        .trace()
                        .value(row.time, row.key.as_bytes(), row.prop.as_bytes())?
                        .into_owned(),
                )
            } else {
                None
            }
        } else {
            row.value.map(|v| v.into_owned())
        };
        out.push(OwnedRow {
            key: row.key.as_bytes().to_vec(),
            prop: row.prop.as_bytes().to_vec(),
            time: row.time,
            hash: row.hash.0,
            kept: row.state == ValueState::Kept,
            value,
        });
    }
    Ok(out)
}

/// Retries `Invalid("locked")` for a short while: a previous holder of the History in this
/// process is still letting go.
fn retry_while_released<T>(mut op: impl FnMut() -> aex_core::Result<T>) -> aex_core::Result<T> {
    let mut tries = 0u32;
    loop {
        match op() {
            Err(AexError::Invalid("locked")) if tries < 10 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(1 << tries.min(5)));
            }
            other => return other,
        }
    }
}

fn prop_from_bytes(raw: &[u8]) -> Prop {
    match std::str::from_utf8(raw).unwrap_or("") {
        "text" => Prop::Text,
        "json" => Prop::Json,
        "raw" => Prop::Raw,
        "summary" => Prop::Summary,
        "map" => Prop::Map,
        "meta" => Prop::Meta,
        "link" => Prop::Link,
        other => Prop::Custom(other.to_string()),
    }
}

fn mount_link_key(mount_name: &str) -> String {
    format!("mounts/{mount_name}/")
}

fn mount_meta_key(mount_name: &str) -> String {
    format!("mounts/{mount_name}")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedMountMeta {
    mount_name: String,
    target: ShardId,
    pinned_time: u64,
    pinned: bool,
}

impl From<&MountRecord> for PersistedMountMeta {
    fn from(m: &MountRecord) -> Self {
        Self {
            mount_name: m.mount_name.clone(),
            target: m.target.clone(),
            pinned_time: m.pinned_time,
            pinned: m.pinned,
        }
    }
}

impl From<PersistedMountMeta> for MountRecord {
    fn from(m: PersistedMountMeta) -> Self {
        Self {
            mount_name: m.mount_name,
            target: m.target,
            pinned_time: m.pinned_time,
            pinned: m.pinned,
        }
    }
}

struct PooledShard {
    present: Present<Handle>,
    last_used_tick: u64,
}

/// LRU pool of open `Present<Handle>` writers bounding open file descriptors.
struct ShardPool {
    store: Backing,
    config: AexConfig,
    /// Commit policy of a homed History (ignored for a local store).
    durability: Durability,
    tick: u64,
    open: BTreeMap<ShardId, PooledShard>,
    evictions: u64,
    known_shards: BTreeSet<ShardId>,
    /// The daemon-owned Histories (telemetry, apperception record, daemon state), each opened
    /// on first use. Never in `open` or `known_shards`.
    aux: BTreeMap<AuxHistory, Present<Handle>>,
    /// Open group commits (see [`AexBackend::begin_batch`]); handles touched for writing while
    /// it is above zero begin a batch of their own.
    batch_depth: usize,
    /// The sketches of the recall index and of `match_text`, beside the Presents (never under a
    /// digest). Built lazily by the first query of each History.
    sketches: Sketches,
    /// What the recall index of each shard still owes.
    recall: BTreeMap<ShardId, recall::RecallState>,
    /// How long one recall may spend indexing.
    recall_budget: std::time::Duration,
    /// Candidates asked of the index per shard: (at least, per hit wanted).
    recall_pool: (usize, usize),
    /// Shards of more facts than this are scanned while the library's index of them is cold.
    recall_index_limit: usize,
    /// How recall answers (see [`RecallMode`]).
    recall_mode: RecallMode,
    /// The recall caches of the scan, by shard, with their cap and a use counter.
    scan: BTreeMap<ShardId, scan::ShardScan>,
    scan_cap: usize,
    scan_tick: u64,
    /// Sketches of the items of `match_text`, by namespace, then id: (value hash, sketch).
    match_cache: BTreeMap<String, std::collections::HashMap<String, ([u8; 32], [i64; 64])>>,
    /// Per shard: (length when last looked at, time of the last entry that is not an index entry).
    user_heads: BTreeMap<ShardId, (u64, u64)>,
}

impl ShardPool {
    fn new(store: Backing, durability: Durability, mut config: AexConfig) -> Self {
        config.max_open_shards = config.max_open_shards.max(2);
        Self {
            store,
            config,
            durability,
            tick: 0,
            open: BTreeMap::new(),
            evictions: 0,
            known_shards: BTreeSet::new(),
            aux: BTreeMap::new(),
            batch_depth: 0,
            sketches: {
                let mut s = Sketches::new();
                s.set(recall::RECALL_OP, recall::text_sketch());
                s
            },
            recall: BTreeMap::new(),
            recall_budget: recall::DEFAULT_INDEX_BUDGET,
            recall_pool: (recall::POOL_MIN, recall::POOL_PER_HIT),
            recall_index_limit: recall::DEFAULT_INDEX_LIMIT,
            recall_mode: RecallMode::Scan,
            scan: BTreeMap::new(),
            scan_cap: scan::DEFAULT_CACHE_CAP,
            scan_tick: 0,
            match_cache: BTreeMap::new(),
            user_heads: BTreeMap::new(),
        }
    }

    /// The time of the last entry of the open `shard` that is not an entry of [`recall::RECALL_OP`]
    /// (incremental: only entries added since the last look are examined).
    fn user_head(&mut self, shard: &ShardId) -> u64 {
        let Some(entry) = self.open.get(shard) else {
            return 0;
        };
        let present = &entry.present;
        let len = present.len();
        let (seen_len, seen_head) = self.user_heads.get(shard).copied().unwrap_or((0, 0));
        let (floor, base) = if len < seen_len { (0, 0) } else { (seen_len, seen_head) };
        if len == seen_len && len >= seen_len {
            return seen_head;
        }
        let mut t = len;
        while t > floor {
            let is_index = matches!(
                present.trace().origin(t),
                Ok(Some(o)) if o.op.as_bytes() == recall::RECALL_OP
            );
            if !is_index {
                break;
            }
            t -= 1;
        }
        let head = if t > floor { t } else { base };
        self.user_heads.insert(shard.clone(), (len, head));
        head
    }

    fn open_handle(&self, id: HistoryId, label: &str) -> Result<Present<Handle>> {
        // Only here can `locked` be a passing state: a previous holder of the History in this
        // process (a daemon that has just shut down, whose last clones drop on other threads) is
        // still letting go. Creation itself needs no retry: `Store::writer` holds the History's
        // creation lock into the trace (aexistence chunk 87), so a sibling thread's fork cannot
        // leave it held (see the fork test).
        let mut handle = retry_while_released(|| self.store.writer(id, WRITER_HOLDER_NAME))
            .map_err(|e| map_aex_err(&format!("Store::writer({label})"), e))?;
        handle.configure(self.config.sync_on_write, self.durability);
        Present::open(handle).map_err(|e| map_aex_err(&format!("Present::open({label})"), e))
    }

    /// Borrow the `Present` of a daemon-owned History, creating the History on first use.
    fn aux_mut(&mut self, which: AuxHistory) -> Result<&mut Present<Handle>> {
        if !self.aux.contains_key(&which) {
            let present = self.open_handle(which.id(), which.label())?;
            self.aux.insert(which, present);
        }
        let depth = self.batch_depth;
        let present = self.aux.get_mut(&which).expect("just opened");
        if depth > 0 {
            present.trace_mut().begin_batch();
        }
        Ok(present)
    }

    fn has_persisted_history(&self, id: HistoryId) -> Result<bool> {
        let all = self
            .store
            .histories()
            .map_err(|e| map_aex_err("Store::histories", e))?;
        Ok(all.contains(&id))
    }

    fn evict_one_if_needed(&mut self) {
        if self.open.len() < self.config.max_open_shards {
            return;
        }
        // Prefer evicting the least-recently-used non-Continuum shard so root stays hot.
        let candidate = self
            .open
            .iter()
            .filter(|(shard, _)| **shard != ShardId::Continuum)
            .min_by_key(|(_, entry)| entry.last_used_tick)
            .map(|(shard, _)| shard.clone())
            .or_else(|| {
                self.open
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_used_tick)
                    .map(|(shard, _)| shard.clone())
            });

        if let Some(victim_shard) = candidate
            && let Some(mut victim) = self.open.remove(&victim_shard)
        {
            let t = victim.present.trace_mut();
            let _ = t.end_batch();
            let _ = t.sync_local();
            self.evictions = self.evictions.saturating_add(1);
        }
    }

    /// Borrow an open `Present` only if the shard is already open or exists in `STORE`.
    /// Never allocates or opens handles for untouched empty shards on read paths.
    fn get_existing_mut(&mut self, shard: &ShardId) -> Result<Option<&mut Present<Handle>>> {
        self.get_existing_inner(shard, false)
    }

    /// As [`Self::get_existing_mut`], for a path that is about to write.
    fn get_existing_for_write(&mut self, shard: &ShardId) -> Result<Option<&mut Present<Handle>>> {
        self.get_existing_inner(shard, true)
    }

    fn get_existing_inner(
        &mut self,
        shard: &ShardId,
        write: bool,
    ) -> Result<Option<&mut Present<Handle>>> {
        if !self.open.contains_key(shard) {
            let hid = shard_history_id(shard);
            if !self.has_persisted_history(hid)? {
                return Ok(None);
            }
            self.open_into_pool(shard.clone(), hid)?;
        }
        Ok(Some(self.touch(shard, write)))
    }

    /// Borrow or create an open `Present` for write paths.
    fn get_or_open_mut(&mut self, shard: &ShardId) -> Result<&mut Present<Handle>> {
        if !self.open.contains_key(shard) {
            let hid = shard_history_id(shard);
            self.open_into_pool(shard.clone(), hid)?;
        }
        Ok(self.touch(shard, true))
    }

    fn touch(&mut self, shard: &ShardId, write: bool) -> &mut Present<Handle> {
        self.tick = self.tick.saturating_add(1);
        let tick = self.tick;
        let depth = self.batch_depth;
        let entry = self.open.get_mut(shard).expect("just opened shard");
        entry.last_used_tick = tick;
        if write && depth > 0 {
            entry.present.trace_mut().begin_batch();
        }
        &mut entry.present
    }

    fn open_into_pool(&mut self, shard: ShardId, hid: HistoryId) -> Result<()> {
        self.evict_one_if_needed();
        let present = self.open_handle(hid, &shard.slug())?;
        self.tick = self.tick.saturating_add(1);
        self.open.insert(
            shard,
            PooledShard {
                present,
                last_used_tick: self.tick,
            },
        );
        Ok(())
    }

    /// Ends one level of group commit; at the outermost, one sync per handle that began one.
    fn end_batch(&mut self) -> Result<()> {
        if self.batch_depth == 0 {
            return Ok(());
        }
        self.batch_depth -= 1;
        if self.batch_depth > 0 {
            return Ok(());
        }
        let mut first: Option<CoreError> = None;
        let handles = self
            .aux
            .iter_mut()
            .map(|(w, p)| (w.label().to_string(), p))
            .chain(self.open.iter_mut().map(|(s, e)| (s.slug(), &mut e.present)));
        for (label, present) in handles {
            if let Err(e) = present.trace_mut().end_batch()
                && first.is_none()
            {
                first = Some(map_aex_err(&format!("commit_batch({label})"), e));
            }
        }
        match first {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn flush_all(&mut self) -> Result<()> {
        for (which, t) in &mut self.aux {
            let t = t.trace_mut();
            t.end_batch()
                .and_then(|()| t.sync_local())
                .map_err(|e| map_aex_err(&format!("Stored::sync({})", which.label()), e))?;
        }
        for (shard, entry) in &mut self.open {
            let t = entry.present.trace_mut();
            t.end_batch()
                .and_then(|()| t.sync_local())
                .map_err(|e| map_aex_err(&format!("Stored::sync({})", shard.slug()), e))?;
        }
        self.store.sync_store().map_err(|e| {
            map_aex_err(
                if self.store.is_homed() {
                    "HomeStore::flush"
                } else {
                    "StdDir::sync"
                },
                e,
            )
        })?;
        Ok(())
    }
}

/// Native `aexistence`-backed [`ContinuumBackend`] over a local directory store or a homed store
/// (see [`AexBackend::open_homed`]) and an LRU [`ShardPool`].
pub struct AexBackend {
    store_dir: PathBuf,
    aex_dir: PathBuf,
    config: AexConfig,
    backing: Backing,
    pool: Mutex<ShardPool>,
}

impl std::fmt::Debug for AexBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (open_len, evictions) = self
            .pool
            .lock()
            .map(|g| (g.open.len(), g.evictions))
            .unwrap_or((0, 0));
        f.debug_struct("AexBackend")
            .field("store_dir", &self.store_dir)
            .field("aex_dir", &self.aex_dir)
            .field("homed", &self.backing.is_homed())
            .field("config", &self.config)
            .field("open_shards", &open_len)
            .field("evictions", &evictions)
            .finish()
    }
}

/// Options of a homed store beyond the [`DynHome`] itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HomedOptions {
    /// When a change is committed to the home (see `docs/home.md`, "Acknowledgement and durability").
    pub durability: StoreDurability,
    /// Bytes of the cache's History files and read blocks kept (`None`: unbounded).
    pub cache_budget_bytes: Option<u64>,
}

impl Default for HomedOptions {
    fn default() -> Self {
        Self {
            durability: StoreDurability::default(),
            cache_budget_bytes: None,
        }
    }
}

/// Commit policy for the Histories of a homed store (config key `[store] durability`). Local
/// stores ignore it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreDurability {
    /// Every change commits a head before it returns: at most the one call in flight is lost.
    EveryChange,
    /// The change that leaves `changes` uncommitted commits, and so does the first call that
    /// finds the oldest uncommitted change `millis` old (the daemon also drives `commit_due`).
    Batch { changes: u32, millis: u64 },
    /// Only at `flush` (turn end, idle, sleep, shutdown) and when a handle drops.
    Flush,
}

/// The default for a hosted mind: `Batch { changes: 16, millis: 1000 }`.
pub const DEFAULT_BATCH_CHANGES: u32 = 16;
/// See [`DEFAULT_BATCH_CHANGES`].
pub const DEFAULT_BATCH_MILLIS: u64 = 1000;

impl Default for StoreDurability {
    fn default() -> Self {
        StoreDurability::Batch {
            changes: DEFAULT_BATCH_CHANGES,
            millis: DEFAULT_BATCH_MILLIS,
        }
    }
}

impl StoreDurability {
    fn to_library(self) -> Durability {
        match self {
            StoreDurability::EveryChange => Durability::EveryChange,
            StoreDurability::Batch { changes, millis } => Durability::Batch { changes, millis },
            StoreDurability::Flush => Durability::Os,
        }
    }
}

impl AexBackend {
    /// Open or initialize an `aexistence` store under `<store_dir>/aex` with default [`AexConfig`].
    pub fn open(store_dir: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_config(store_dir, AexConfig::default())
    }

    /// Open or initialize an `aexistence` store under `<store_dir>/aex` with custom [`AexConfig`].
    pub fn open_with_config(store_dir: impl AsRef<Path>, config: AexConfig) -> Result<Self> {
        let (store_dir, aex_dir) = Self::prepare_dirs(store_dir.as_ref(), AEX_STORE_SUBDIR)?;
        let backing = Backing::open_local(StdDir::new(&aex_dir))
            .map_err(|e| map_aex_err("Store::open", e))?;
        Self::finish_open(store_dir, aex_dir, config, backing, Durability::Os)
    }

    /// Open the store whose truth is `home`. `store_dir` is local and may vanish; `cache_dir`
    /// is the cache (any directory; it is emptied of what the home does not name). Taking the
    /// home fences any other instance. Nothing above the adapter changes.
    pub fn open_homed(
        store_dir: impl AsRef<Path>,
        home: DynHome,
        cache_dir: impl AsRef<Path>,
        homed: HomedOptions,
        config: AexConfig,
    ) -> Result<Self> {
        let store_dir = store_dir.as_ref();
        fs::create_dir_all(store_dir).map_err(|e| {
            CoreError::Backend(format!(
                "failed to create directory '{}': {e}",
                store_dir.display()
            ))
        })?;
        let cache_dir = cache_dir.as_ref();
        fs::create_dir_all(cache_dir).map_err(|e| {
            CoreError::Backend(format!(
                "failed to create cache directory '{}': {e}",
                cache_dir.display()
            ))
        })?;
        #[cfg(unix)]
        let _ = fs::set_permissions(cache_dir, fs::Permissions::from_mode(0o700));
        let backing = Backing::open_homed(
            home,
            StdDir::new(cache_dir),
            homed.cache_budget_bytes,
        )
        .map_err(|e| map_aex_err("Store::open_homed", e))?;
        let config = AexConfig {
            // A homed History's commit policy is its durability; a per-write sync would be a
            // store-wide commit.
            sync_on_write: false,
            ..config
        };
        Self::finish_open(
            store_dir.to_path_buf(),
            cache_dir.to_path_buf(),
            config,
            backing,
            homed.durability.to_library(),
        )
    }

    fn prepare_dirs(store_dir: &Path, sub: &str) -> Result<(PathBuf, PathBuf)> {
        let store_dir = store_dir.to_path_buf();
        let aex_dir = store_dir.join(sub);
        fs::create_dir_all(&aex_dir).map_err(|e| {
            CoreError::Backend(format!(
                "failed to create store directory '{}': {e}",
                aex_dir.display()
            ))
        })?;
        #[cfg(unix)]
        {
            fs::set_permissions(&store_dir, fs::Permissions::from_mode(0o700)).map_err(|e| {
                CoreError::Backend(format!(
                    "failed to set 0700 permissions on '{}': {e}",
                    store_dir.display()
                ))
            })?;
            fs::set_permissions(&aex_dir, fs::Permissions::from_mode(0o700)).map_err(|e| {
                CoreError::Backend(format!(
                    "failed to set 0700 permissions on '{}': {e}",
                    aex_dir.display()
                ))
            })?;
        }
        Ok((store_dir, aex_dir))
    }

    fn finish_open(
        store_dir: PathBuf,
        aex_dir: PathBuf,
        config: AexConfig,
        backing: Backing,
        durability: Durability,
    ) -> Result<Self> {
        let mut pool = ShardPool::new(backing.clone(), durability, config);
        Self::seed_known_shards(&mut pool)?;
        Ok(Self {
            store_dir,
            aex_dir,
            config,
            backing,
            pool: Mutex::new(pool),
        })
    }

    fn seed_known_shards(pool: &mut ShardPool) -> Result<()> {
        let slugs = {
            let Some(present) = pool.get_existing_mut(&ShardId::Continuum)? else {
                return Ok(());
            };
            if present.len() == 0 {
                return Ok(());
            }
            let mut raw_rows: Vec<(aex_core::ValueLoc, u64)> = Vec::new();
            present
                .latest(
                    &Region::prefix(b"meta/shards/"),
                    &PropSet::only(&[SHARD_INDEX_PROP]),
                    &mut |row| {
                        if row.state == ValueState::Kept {
                            raw_rows.push((row.loc, row.len));
                        }
                        ControlFlow::Continue(())
                    },
                )
                .map_err(|e| map_aex_err("Present::latest(shard_index)", e))?;
            let mut slugs = Vec::with_capacity(raw_rows.len());
            for (loc, len) in raw_rows {
                let bytes = present
                    .trace()
                    .value_at(loc, len)
                    .map_err(|e| map_aex_err("TraceRead::value_at(shard_index)", e))?;
                if let Ok(slug) = std::str::from_utf8(&bytes) {
                    slugs.push(slug.to_string());
                }
            }
            slugs
        };
        pool.known_shards.insert(ShardId::Continuum);
        for slug in slugs {
            if let Some(shard) = shard_from_slug(&slug) {
                pool.known_shards.insert(shard);
            }
        }
        Ok(())
    }

    fn register_shard_locked(
        pool: &mut ShardPool,
        shard: &ShardId,
        sync_on_write: bool,
    ) -> Result<()> {
        if pool.known_shards.contains(shard) {
            return Ok(());
        }
        if *shard == ShardId::Continuum {
            pool.known_shards.insert(ShardId::Continuum);
            return Ok(());
        }
        let key = shard_index_key(shard);
        let slug = shard.slug();
        let present = pool.get_or_open_mut(&ShardId::Continuum)?;
        present
            .arise_in_place(&[FactIn {
                key: key.as_bytes(),
                prop: SHARD_INDEX_PROP,
                value: slug.as_bytes(),
            }])
            .map_err(|e| map_aex_err("Present::arise_in_place(shard_index)", e))?;
        Self::finish_write(present, sync_on_write)?;
        pool.known_shards.insert(ShardId::Continuum);
        pool.known_shards.insert(shard.clone());
        Ok(())
    }

    /// Top-level daemon store directory.
    pub fn store_dir(&self) -> &Path {
        &self.store_dir
    }

    /// Inner `Store<StdDir>` directory (`<store_dir>/aex`).
    pub fn aex_dir(&self) -> &Path {
        &self.aex_dir
    }

    /// Number of currently open `Present<Handle>` handles in the pool.
    pub fn open_shard_count(&self) -> usize {
        self.pool.lock().unwrap_or_else(|e| e.into_inner()).open.len()
    }

    /// Length and digest of a shard's History (its identity at its present length), or `None`
    /// when it has no files. Equal digests mean equal Histories.
    pub fn shard_digest(&self, shard: &ShardId) -> Result<Option<(u64, [u8; 32])>> {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let Some(present) = guard.get_existing_mut(shard)? else {
            return Ok(None);
        };
        let len = present.len();
        let digest = present
            .trace()
            .digest(len)
            .map_err(|e| map_aex_err("TraceRead::digest", e))?;
        Ok(Some((len, digest.0)))
    }

    /// Total number of LRU handle evictions performed since open.
    pub fn eviction_count(&self) -> u64 {
        self.pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .evictions
    }

    /// Sync all open shard traces and the store directory.
    pub fn flush(&self) -> Result<()> {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        guard.flush_all()
    }

    /// Read raw value bytes at `(time, key, prop)` directly from `History` (even after `eject`
    /// removed the point from active `Present`), proving lossless `History` retention.
    pub fn read_history_value(
        &self,
        shard: &ShardId,
        time: u64,
        key: &str,
        prop: &Prop,
    ) -> Result<Option<Vec<u8>>> {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let Some(present) = guard.get_existing_mut(shard)? else {
            return Ok(None);
        };
        if time == 0 || time > present.len() {
            return Ok(None);
        }
        match present
            .trace()
            .value(time, key.as_bytes(), prop.as_str().as_bytes())
        {
            Ok(bytes) => Ok(Some(bytes.into_owned())),
            Err(AexError::Invalid(_) | AexError::Absent) => Ok(None),
            Err(err) => Err(map_aex_err("TraceRead::value", err)),
        }
    }

    /// Inspect native `aexistence` `cnt/link` `LINK` facts currently active on `parent`.
    pub fn native_links(&self, parent: &ShardId) -> Result<Vec<(String, [u8; 32], u64)>> {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let Some(present) = guard.get_existing_mut(parent)? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        present
            .links(&Region::prefix(b"mounts/"), &mut |key_bytes, link| {
                let key_str = String::from_utf8_lossy(key_bytes).into_owned();
                out.push((key_str, link.history.0, link.time));
                ControlFlow::Continue(())
            })
            .map_err(|e| map_aex_err("Present::links", e))?;
        Ok(out)
    }

    fn read_shard_catalog(present: &Present<Handle>) -> Result<Option<ShardCatalog>> {
        if present.len() == 0 {
            return Ok(None);
        }
        let mut matched: Option<(aex_core::ValueLoc, u64)> = None;
        present
            .latest(
                &Region::point(CATALOG_KEY.as_bytes()),
                &PropSet::only(&[CATALOG_PROP]),
                &mut |row| {
                    if row.state == ValueState::Kept {
                        matched = Some((row.loc, row.len));
                    }
                    ControlFlow::Break(())
                },
            )
            .map_err(|e| map_aex_err("Present::latest(catalog)", e))?;
        let Some((loc, len)) = matched else {
            return Ok(None);
        };
        let bytes = present
            .trace()
            .value_at(loc, len)
            .map_err(|e| map_aex_err("TraceRead::value_at(catalog)", e))?;
        let catalog: ShardCatalog = serde_json::from_slice(&bytes)?;
        Ok(Some(catalog))
    }

    /// Read the currently stored derived [`ShardCatalog`] for `shard`, if computed.
    pub fn get_shard_catalog(&self, shard: &ShardId) -> Result<Option<ShardCatalog>> {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let Some(present) = guard.get_existing_mut(shard)? else {
            return Ok(None);
        };
        Self::read_shard_catalog(present)
    }

    /// Derive or reuse the deterministic [`ShardCatalog`] for `shard` via `Present::compute_with`.
    pub fn compute_shard_catalog(&mut self, shard: &ShardId) -> Result<CatalogComputeReport> {
        let sync_on_write = self.config.sync_on_write;
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let present = guard.get_or_open_mut(shard)?;
        let computed = present
            .compute_with(
                CATALOG_OP,
                shard.slug().as_bytes(),
                &ComputeOptions {
                    reach: &[],
                    in_place: true,
                    tries: 3,
                },
                &Alone,
                &|arg: &[u8], ask: &mut dyn Ask| {
                    let found = ask.found(&Region::full(), &user_props())?;
                    let fact_count = found.len();
                    let total_value_bytes: u64 = found.iter().map(|f| f.len).sum();
                    let mut prefix_counts: BTreeMap<String, usize> = BTreeMap::new();
                    for f in &found {
                        let key_str = std::str::from_utf8(&f.key).unwrap_or("");
                        let prefix = key_str.split_once('/').map_or("(root)", |(head, _)| head);
                        *prefix_counts.entry(prefix.to_string()).or_insert(0) += 1;
                    }
                    let catalog = ShardCatalog {
                        shard: String::from_utf8_lossy(arg).into_owned(),
                        fact_count,
                        total_value_bytes,
                        prefix_counts,
                    };
                    let json_bytes = serde_json::to_vec(&catalog)
                        .map_err(|_| AexError::Invalid("failed to serialize shard catalog"))?;
                    Ok(vec![(
                        CATALOG_KEY.as_bytes().to_vec(),
                        CATALOG_PROP.to_vec(),
                        json_bytes,
                    )])
                },
            )
            .map_err(|e| map_aex_err("Present::compute_with(catalog)", e))?;
        Self::finish_write(present, sync_on_write)?;
        let catalog = Self::read_shard_catalog(present)?.ok_or_else(|| {
            CoreError::Backend(format!(
                "derived shard catalog missing after compute on '{}'",
                shard.slug()
            ))
        })?;
        Self::register_shard_locked(&mut guard, shard, sync_on_write)?;
        Ok(CatalogComputeReport {
            catalog,
            reused: computed.reused,
            committed_time: computed.time,
            runs: computed.runs,
        })
    }

    /// Tally native `aexistence` [`Standing`] (`Given` / `Current` / `Stale` / `Unknown`)
    /// across all active user and derived catalog facts in `shard`.
    pub fn shard_standing(&self, shard: &ShardId) -> Result<ShardStandingReport> {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let Some(present) = guard.get_existing_mut(shard)? else {
            return Ok(ShardStandingReport::default());
        };
        if present.len() == 0 {
            return Ok(ShardStandingReport::default());
        }
        let mut report = ShardStandingReport::default();
        present
            .standing(present.present(), &Alone, &mut |_h, row, standing| {
                if row.prop == aex::LINK
                    || row.prop == MOUNT_META_PROP
                    || row.prop == SHARD_INDEX_PROP
                    || row.prop == recall::RECALL_PROD_PROP
                    || row.prop == OBSERVED_CONTENT_PROP.as_bytes()
                {
                    return ControlFlow::Continue(());
                }
                match standing {
                    Standing::Given => report.given += 1,
                    Standing::Current => report.current += 1,
                    Standing::Stale => report.stale += 1,
                    Standing::Unknown => report.unknown += 1,
                }
                ControlFlow::Continue(())
            })
            .map_err(|e| map_aex_err("Present::standing", e))?;
        Ok(report)
    }

    /// Write (replace) facts in the telemetry History in one change, then sync once. Keys are
    /// ordinary strings; `value` is opaque to the store.
    pub fn telemetry_put(&self, facts: &[(String, Vec<u8>)]) -> Result<()> {
        self.aux_put(AuxHistory::Telemetry, facts)
    }

    /// Active telemetry facts under `prefix`, at most `limit`: oldest first, or the newest
    /// `limit` (returned oldest first) when `newest`. Returns nothing before the first write.
    pub fn telemetry_scan(
        &self,
        prefix: &str,
        limit: usize,
        newest: bool,
    ) -> Result<Vec<(String, Vec<u8>)>> {
        self.aux_scan(AuxHistory::Telemetry, prefix, limit, newest)
    }

    /// Eject the active telemetry facts whose key lies in `[lo, hi)` from `Present`. The
    /// History itself is append-only and keeps them on disk; they are no longer read.
    pub fn telemetry_eject_range(&self, lo: &str, hi: &str) -> Result<()> {
        self.aux_eject_range(AuxHistory::Telemetry, lo, hi)
    }

    /// Like [`Self::telemetry_put`], for the apperception-record History.
    pub fn apperception_put(&self, facts: &[(String, Vec<u8>)]) -> Result<()> {
        self.aux_put(AuxHistory::Apperception, facts)
    }

    /// Like [`Self::telemetry_scan`], for the apperception-record History.
    pub fn apperception_scan(
        &self,
        prefix: &str,
        limit: usize,
        newest: bool,
    ) -> Result<Vec<(String, Vec<u8>)>> {
        self.aux_scan(AuxHistory::Apperception, prefix, limit, newest)
    }

    /// Like [`Self::telemetry_eject_range`], for the apperception-record History.
    pub fn apperception_eject_range(&self, lo: &str, hi: &str) -> Result<()> {
        self.aux_eject_range(AuxHistory::Apperception, lo, hi)
    }

    fn aux_put(&self, which: AuxHistory, facts: &[(String, Vec<u8>)]) -> Result<()> {
        if facts.is_empty() {
            return Ok(());
        }
        let label = which.label();
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let present = guard.aux_mut(which)?;
        let ins: Vec<FactIn<'_>> = facts
            .iter()
            .map(|(k, v)| FactIn {
                key: k.as_bytes(),
                prop: which.prop(),
                value: v,
            })
            .collect();
        // Measured: one `arise_in_place` call is one change, so a group commit around it saves
        // nothing (`with_batch` pays off across calls: see `begin_batch`).
        present
            .arise_in_place(&ins)
            .map_err(|e| map_aex_err(&format!("Present::arise_in_place({label})"), e))?;
        present
            .trace_mut()
            .sync_local()
            .map_err(|e| map_aex_err(&format!("Stored::sync({label})"), e))?;
        Ok(())
    }

    fn aux_scan(
        &self,
        which: AuxHistory,
        prefix: &str,
        limit: usize,
        newest: bool,
    ) -> Result<Vec<(String, Vec<u8>)>> {
        let region = if prefix.is_empty() {
            Region::full()
        } else {
            Region::prefix(prefix.as_bytes())
        };
        self.aux_read(which, region, limit, newest)
    }

    fn aux_read(
        &self,
        which: AuxHistory,
        region: Region,
        limit: usize,
        newest: bool,
    ) -> Result<Vec<(String, Vec<u8>)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let label = which.label();
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.aux.contains_key(&which) && !guard.has_persisted_history(which.id())? {
            return Ok(Vec::new());
        }
        let present = guard.aux_mut(which)?;
        let len = present.len();
        if len == 0 {
            return Ok(Vec::new());
        }
        let Some(cut) = Cut::single(PropSet::only(&[which.prop()]), region) else {
            return Ok(Vec::new());
        };
        let req = Request {
            form: Some(Expr::Within(Box::new(Expr::Now(present.id(), len)), cut)),
            bound: Bound {
                max_facts: u64::try_from(limit).unwrap_or(u64::MAX),
                max_bytes: u64::MAX,
            },
            order: if newest { Order::TimeDesc } else { Order::TimeAsc },
            ground: None,
            values: true,
        };
        let rows = request_rows(present, req)
            .map_err(|e| map_aex_err(&format!("Present::request({label})"), e))?;
        let mut out: Vec<(String, Vec<u8>)> = rows
            .into_iter()
            .filter_map(|row| {
                let value = row.value?;
                let key = std::str::from_utf8(&row.key).ok()?.to_string();
                Some((key, value))
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    fn aux_eject_range(&self, which: AuxHistory, lo: &str, hi: &str) -> Result<()> {
        let label = which.label();
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.aux.contains_key(&which) && !guard.has_persisted_history(which.id())? {
            return Ok(());
        }
        let present = guard.aux_mut(which)?;
        let len = present.len();
        if len == 0 {
            return Ok(());
        }
        let region = Region::range(lo.as_bytes(), Some(hi.as_bytes()))
            .map_err(|e| map_aex_err(&format!("Region::range({label})"), e))?;
        let Some(cut) = Cut::single(PropSet::only(&[which.prop()]), region) else {
            return Ok(());
        };
        let form = Expr::Within(Box::new(Expr::Now(present.id(), len)), cut);
        present
            .eject(&form, &Alone)
            .map_err(|e| map_aex_err(&format!("Present::eject({label})"), e))?;
        present
            .trace_mut()
            .sync_local()
            .map_err(|e| map_aex_err(&format!("Stored::sync({label})"), e))?;
        Ok(())
    }

    fn finish_write(
        present: &mut Present<Handle>,
        sync_on_write: bool,
    ) -> Result<()> {
        if sync_on_write {
            present
                .trace_mut()
                .sync_local()
                .map_err(|e| map_aex_err("Stored::sync", e))?;
        }
        Ok(())
    }
}

/// Credentials and place of an S3-compatible home (AWS S3, Cloudflare R2, MinIO). The secret
/// never appears in `Debug`.
#[derive(Clone)]
pub struct S3Settings {
    pub endpoint: String,
    pub bucket: String,
    /// Empty, or ending in `/`.
    pub prefix: String,
    /// `auto` for R2.
    pub region: String,
    pub access_key: String,
    pub secret_key: String,
    pub session_token: Option<String>,
}

impl std::fmt::Debug for S3Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Settings")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("region", &self.region)
            .finish_non_exhaustive()
    }
}

/// An S3-compatible [`DynHome`] (the only place that names `cnt-home-s3`).
pub fn s3_home(s: &S3Settings) -> Result<DynHome> {
    let home = aex_home_s3::S3Home::new(
        &s.endpoint,
        &s.bucket,
        &s.prefix,
        aex_home_s3::Credentials {
            access_key: s.access_key.clone(),
            secret_key: s.secret_key.clone(),
            session_token: s.session_token.clone(),
            region: s.region.clone(),
        },
    )
    .map_err(|e| map_aex_err("S3Home::new", e))?;
    Ok(DynHome::new(home))
}

/// Storage used by one History.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HistoryUsageRow {
    /// Hex of the History id.
    pub id: String,
    /// `continuum`, `project`, `topic`, `external`, `agent`, `swarm`, `telemetry`,
    /// `apperception`, `daemon-state`, or `unknown`.
    pub kind: String,
    pub logical: u64,
    pub stored: u64,
}

/// Logical and stored bytes per History kind and in total (see `agd store usage`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StoreUsage {
    /// `"dir"` or `"homed"`.
    pub home: String,
    pub logical: u64,
    /// Local: the bytes in the store directory. Homed: every object the home holds for the
    /// store (as of the last committed head), retired ones included.
    pub stored: u64,
    pub by_kind: BTreeMap<String, (u64, u64)>,
    pub histories: Vec<HistoryUsageRow>,
}

/// The parts of the store the daemon needs without the shard pool's lock: committing, fencing,
/// usage. Clones share the store.
#[derive(Clone)]
pub struct StoreControl(Backing);

impl StoreControl {
    pub fn is_homed(&self) -> bool {
        self.0.is_homed()
    }

    /// `Some(at)` once another instance has taken the home.
    pub fn fenced(&self) -> Option<u64> {
        self.0.fenced()
    }

    /// Commits a head naming every change so far (homed only; a local store has nothing to do).
    /// Returns only after the head is in the home.
    pub fn flush(&self) -> Result<()> {
        match self.0.homed() {
            Some(h) => h.flush().map_err(|e| map_aex_err("HomeStore::flush", e)),
            None => Ok(()),
        }
    }

    /// Commits if the durability setting says a commit is due now (the library has no timer).
    pub fn commit_due(&self) -> Result<bool> {
        match self.0.homed() {
            Some(h) => h
                .commit_due()
                .map_err(|e| map_aex_err("HomeStore::commit_due", e)),
            None => Ok(false),
        }
    }

    /// The instant the next commit is due, if one is pending.
    pub fn next_commit_due(&self) -> Option<std::time::Instant> {
        self.0.homed().and_then(|h| h.due())
    }

    /// Bytes of the cache (homed only).
    pub fn cached_bytes(&self) -> u64 {
        self.0.homed().map_or(0, |h| h.cached_bytes())
    }

    /// Number of the last head this instance committed (homed only).
    pub fn acknowledged_head(&self) -> u64 {
        self.0.homed().map_or(0, |h| h.acknowledged())
    }
}

impl AexBackend {
    /// Whether the store's truth is a home rather than the local directory.
    pub fn is_homed(&self) -> bool {
        self.backing.is_homed()
    }

    /// `Some(at)` once another instance has taken the home: nothing more is written from here.
    pub fn fenced(&self) -> Option<u64> {
        self.backing.fenced()
    }

    /// A handle for committing, fencing and usage that does not take the pool's lock.
    pub fn control(&self) -> StoreControl {
        StoreControl(self.backing.clone())
    }

    /// Opens a group commit: until the matching [`Self::end_batch`], each local History written
    /// defers its syncs and does one at the end. For a burst of writes (turn end). Homed
    /// Histories are unaffected (their durability setting decides, `flush` acknowledges).
    pub fn begin_batch(&self) {
        self.pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .batch_depth += 1;
    }

    /// Ends the group commit [`Self::begin_batch`] opened.
    pub fn end_batch(&self) -> Result<()> {
        self.pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .end_batch()
    }

    /// Storage used, by History kind and in all.
    pub fn usage(&self) -> Result<StoreUsage> {
        let (names, homed) = {
            let guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            let mut names: BTreeMap<HistoryId, String> = guard
                .known_shards
                .iter()
                .map(|s| {
                    let kind = s.slug();
                    let kind = kind.split(':').next().unwrap_or("unknown").to_string();
                    (shard_history_id(s), kind)
                })
                .collect();
            for which in [
                AuxHistory::Telemetry,
                AuxHistory::Apperception,
                AuxHistory::State,
                AuxHistory::Match,
            ] {
                names.insert(which.id(), which.kind().to_string());
            }
            (names, self.backing.is_homed())
        };
        let (logical, stored, rows): (u64, u64, Vec<(HistoryId, u64, u64)>) = match &self.backing {
            Backing::Local(s) => {
                let u = s.usage().map_err(|e| map_aex_err("Store::usage", e))?;
                (
                    u.logical,
                    u.stored,
                    u.histories
                        .iter()
                        .map(|(id, h)| (*id, h.logical, h.stored))
                        .collect(),
                )
            }
            Backing::Homed(s) => {
                let u = s.usage();
                (
                    u.logical,
                    u.stored,
                    u.histories
                        .iter()
                        .map(|(id, h)| (*id, h.logical, h.stored))
                        .collect(),
                )
            }
        };
        let mut by_kind: BTreeMap<String, (u64, u64)> = BTreeMap::new();
        let mut histories = Vec::with_capacity(rows.len());
        for (id, l, st) in rows {
            let kind = names.get(&id).cloned().unwrap_or_else(|| "unknown".into());
            let e = by_kind.entry(kind.clone()).or_default();
            e.0 = e.0.saturating_add(l);
            e.1 = e.1.saturating_add(st);
            histories.push(HistoryUsageRow {
                id: id.0.iter().map(|b| format!("{b:02x}")).collect(),
                kind,
                logical: l,
                stored: st,
            });
        }
        Ok(StoreUsage {
            home: if homed { "homed" } else { "dir" }.into(),
            logical,
            stored,
            by_kind,
            histories,
        })
    }

    /// Writes the whole store as one archive (`aex` extracts it as a local store). Everything so
    /// far is committed first. Returns the files and bytes written.
    pub fn export_archive(&self, w: &mut dyn std::io::Write) -> Result<(u64, u64)> {
        self.flush()?;
        let done = match &self.backing {
            Backing::Local(s) => s.export_archive(w),
            Backing::Homed(s) => s.export_archive(w),
        }
        .map_err(|e| map_aex_err("export_archive", e))?;
        Ok((done.files, done.bytes))
    }

    /// Writes (replaces) small state files of the daemon (`name` is a file name such as
    /// `vault.json`) in the daemon-owned state History. The caller flushes when the write must
    /// be acknowledged.
    pub fn state_put(&self, name: &str, bytes: &[u8]) -> Result<()> {
        self.aux_put(AuxHistory::State, &[(format!("state/{name}"), bytes.to_vec())])
    }

    /// One daemon-owned state value, without loading unrelated state such as the vault.
    pub fn state_get(&self, name: &str) -> Result<Option<Vec<u8>>> {
        let key = format!("state/{name}");
        Ok(self
            .aux_read(AuxHistory::State, Region::point(key.as_bytes()), 1, false)?
            .into_iter()
            .next()
            .map(|(_, value)| value))
    }

    /// The state files stored by [`Self::state_put`], by name.
    pub fn state_all(&self) -> Result<BTreeMap<String, Vec<u8>>> {
        Ok(self
            .aux_scan(AuxHistory::State, "state/", usize::MAX, false)?
            .into_iter()
            .filter_map(|(k, v)| k.strip_prefix("state/").map(|n| (n.to_string(), v)))
            .collect())
    }
}

impl ContinuumBackend for AexBackend {
    /// The time of the last change (in the `library` recall mode, that is not a recall-index entry). Index entries (derivations
    /// that only record a sketch) are made lazily, in the same History, and must not make a
    /// mount of this shard look stale or move a pinned time.
    fn head_time(&self, shard: &ShardId) -> Result<u64> {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let Some(present) = guard.get_existing_mut(shard)? else {
            return Ok(0);
        };
        let len = present.len();
        // Only the library index adds entries that are not facts.
        if guard.recall_mode == RecallMode::Scan {
            return Ok(len);
        }
        Ok(guard.user_head(shard))
    }

    fn put_in_place(
        &mut self,
        shard: &ShardId,
        key: &str,
        prop: Prop,
        value: &[u8],
    ) -> Result<u64> {
        let sync_on_write = self.config.sync_on_write;
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let present = guard.get_or_open_mut(shard)?;
        let prop_str = prop.as_str();
        let time = present
            .arise_in_place(&[FactIn {
                key: key.as_bytes(),
                prop: prop_str.as_bytes(),
                value,
            }])
            .map_err(|e| map_aex_err("Present::arise_in_place", e))?;
        Self::finish_write(present, sync_on_write)?;
        if prop_str.as_bytes() != OBSERVED_CONTENT_PROP.as_bytes() {
            guard.recall_note(shard, key);
        }
        Self::register_shard_locked(&mut guard, shard, sync_on_write)?;
        Ok(time)
    }

    /// A note as the derivation of what it is about: the execution of [`notes::NOTE_OP`] with the
    /// note's key as argument, whose questions are the `observed/<path>` content facts of
    /// `from`, and whose product is the note itself. Staleness is then the library's: the
    /// product is stale once any of those facts is not the one it read.
    fn put_derived(
        &mut self,
        shard: &ShardId,
        key: &str,
        prop: Prop,
        value: &[u8],
        from: &[String],
    ) -> Result<u64> {
        if from.is_empty() {
            return self.put_in_place(shard, key, prop, value);
        }
        let sync_on_write = self.config.sync_on_write;
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let present = guard.get_or_open_mut(shard)?;
        let time = notes::write_derived(present, key, prop.as_str(), value, from)?;
        Self::finish_write(present, sync_on_write)?;
        guard.recall_note(shard, key);
        Self::register_shard_locked(&mut guard, shard, sync_on_write)?;
        Ok(time)
    }

    fn stale_notes(&self, shard: &ShardId) -> Result<Vec<StaleNote>> {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let Some(present) = guard.get_existing_mut(shard)? else {
            return Ok(Vec::new());
        };
        notes::stale(present)
    }

    fn note_sources(&self, shard: &ShardId) -> Result<Vec<String>> {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let Some(present) = guard.get_existing_mut(shard)? else {
            return Ok(Vec::new());
        };
        notes::sources(present)
    }

    fn append(&mut self, shard: &ShardId, key: &str, prop: Prop, value: &[u8]) -> Result<u64> {
        let sync_on_write = self.config.sync_on_write;
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let present = guard.get_or_open_mut(shard)?;
        let prop_str = prop.as_str();
        let time = present
            .arise(&[FactIn {
                key: key.as_bytes(),
                prop: prop_str.as_bytes(),
                value,
            }])
            .map_err(|e| map_aex_err("Present::arise", e))?;
        Self::finish_write(present, sync_on_write)?;
        guard.recall_note(shard, key);
        Self::register_shard_locked(&mut guard, shard, sync_on_write)?;
        Ok(time)
    }

    fn eject(&mut self, shard: &ShardId, key: &str, prop: &Prop) -> Result<u64> {
        let sync_on_write = self.config.sync_on_write;
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let Some(present) = guard.get_existing_for_write(shard)? else {
            return Ok(0);
        };
        let len = present.len();
        if len == 0 {
            return Ok(0);
        }
        let prop_str = prop.as_str();
        let Some(cut) = Cut::single(
            PropSet::only(&[prop_str.as_bytes()]),
            Region::point(key.as_bytes()),
        ) else {
            return Ok(len);
        };
        let form = Expr::Within(Box::new(Expr::Now(present.id(), len)), cut);
        let time = present
            .eject(&form, &Alone)
            .map_err(|e| map_aex_err("Present::eject", e))?;
        Self::finish_write(present, sync_on_write)?;
        guard.recall_note(shard, key);
        Ok(time)
    }

    fn get(&self, shard: &ShardId, key: &str, prop: &Prop) -> Result<Option<StoredFact>> {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let Some(present) = guard.get_existing_mut(shard)? else {
            return Ok(None);
        };
        if present.len() == 0 {
            return Ok(None);
        }
        let prop_str = prop.as_str();
        let mut matched: Option<(u64, [u8; 32], u64, aex_core::ValueLoc)> = None;
        present
            .latest(
                &Region::point(key.as_bytes()),
                &PropSet::only(&[prop_str.as_bytes()]),
                &mut |row| {
                    if row.state == ValueState::Kept {
                        matched = Some((row.time, row.hash.0, row.len, row.loc));
                    }
                    ControlFlow::Break(())
                },
            )
            .map_err(|e| map_aex_err("Present::latest", e))?;

        let Some((time, hash_bytes, len, loc)) = matched else {
            return Ok(None);
        };
        let value = present
            .trace()
            .value_at(loc, len)
            .map_err(|e| map_aex_err("TraceRead::value_at", e))?
            .into_owned();
        let blake3_hex = blake3::Hash::from_bytes(hash_bytes).to_hex().to_string();
        Ok(Some(StoredFact {
            shard: shard.clone(),
            time,
            key: key.to_string(),
            prop: prop.clone(),
            value,
            blake3_hex,
        }))
    }

    fn list_prefix(
        &self,
        shard: &ShardId,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<StoredFact>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let Some(present) = guard.get_existing_mut(shard)? else {
            return Ok(Vec::new());
        };
        let len = present.len();
        if len == 0 {
            return Ok(Vec::new());
        }
        let region = if prefix.is_empty() {
            Region::full()
        } else {
            Region::prefix(prefix.as_bytes())
        };
        if region.is_empty() {
            return Ok(Vec::new());
        }
        let props = user_props();
        let Some(cut) = Cut::single(props, region) else {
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
        let rows = request_rows(present, req)
            .map_err(|e| map_aex_err("Present::request(list_prefix)", e))?;

        let mut facts: Vec<StoredFact> = rows
            .into_iter()
            .filter_map(|row| {
                let value = row.value?;
                let key = std::str::from_utf8(&row.key).ok()?.to_string();
                let prop = prop_from_bytes(&row.prop);
                let blake3_hex = blake3::Hash::from_bytes(row.hash).to_hex().to_string();
                Some(StoredFact {
                    shard: shard.clone(),
                    time: row.time,
                    key,
                    prop,
                    value,
                    blake3_hex,
                })
            })
            .collect();

        facts.sort_by(|a, b| {
            a.key
                .cmp(&b.key)
                .then_with(|| a.prop.cmp(&b.prop))
                .then_with(|| a.time.cmp(&b.time))
        });
        facts.truncate(limit);
        Ok(facts)
    }

    fn list_prefix_rev(
        &self,
        shard: &ShardId,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<StoredFact>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let Some(present) = guard.get_existing_mut(shard)? else {
            return Ok(Vec::new());
        };
        let len = present.len();
        if len == 0 {
            return Ok(Vec::new());
        }
        let region = if prefix.is_empty() {
            Region::full()
        } else {
            Region::prefix(prefix.as_bytes())
        };
        if region.is_empty() {
            return Ok(Vec::new());
        }
        let props = user_props();
        let Some(cut) = Cut::single(props, region) else {
            return Ok(Vec::new());
        };
        // O(limit) reverse-time tail scan directly over `Present` (`Order::TimeDesc`).
        let max_facts = u64::try_from(limit).unwrap_or(u64::MAX);
        let req = Request {
            form: Some(Expr::Within(Box::new(Expr::Now(present.id(), len)), cut)),
            bound: Bound {
                max_facts,
                max_bytes: u64::MAX,
            },
            order: Order::TimeDesc,
            ground: None,
            values: true,
        };
        let rows = request_rows(present, req)
            .map_err(|e| map_aex_err("Present::request(list_prefix_rev)", e))?;

        let mut facts: Vec<StoredFact> = rows
            .into_iter()
            .filter_map(|row| {
                let value = row.value?;
                let key = std::str::from_utf8(&row.key).ok()?.to_string();
                let prop = prop_from_bytes(&row.prop);
                let blake3_hex = blake3::Hash::from_bytes(row.hash).to_hex().to_string();
                Some(StoredFact {
                    shard: shard.clone(),
                    time: row.time,
                    key,
                    prop,
                    value,
                    blake3_hex,
                })
            })
            .collect();

        facts.sort_by(|a, b| b.time.cmp(&a.time).then_with(|| b.key.cmp(&a.key)));
        facts.truncate(limit);
        Ok(facts)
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

        let target_hid = shard_history_id(target);
        let link_key = mount_link_key(mount_name);
        let meta_key = mount_meta_key(mount_name);
        let meta_bytes = serde_json::to_vec(&PersistedMountMeta {
            mount_name: mount_name.to_string(),
            target: target.clone(),
            pinned_time,
            pinned,
        })?;

        let sync_on_write = self.config.sync_on_write;
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let present = guard.get_or_open_mut(parent)?;

        // 1. Native `aexistence` LINK fact (`Present::link_at`) so `Present::view` & `Present::links` work.
        present
            .link_at(link_key.as_bytes(), target_hid, pinned_time)
            .map_err(|e| map_aex_err("Present::link_at", e))?;

        // 2. Structured MountRecord metadata (`MOUNT_META_PROP`) for O(mounts) reconstruction & Focus locks.
        let time = present
            .arise_in_place(&[FactIn {
                key: meta_key.as_bytes(),
                prop: MOUNT_META_PROP,
                value: &meta_bytes,
            }])
            .map_err(|e| map_aex_err("Present::arise_in_place(mount_meta)", e))?;
        Self::finish_write(present, sync_on_write)?;
        Self::register_shard_locked(&mut guard, parent, sync_on_write)?;
        Self::register_shard_locked(&mut guard, target, sync_on_write)?;
        Ok(time)
    }

    fn unmount(&mut self, parent: &ShardId, mount_name: &str) -> Result<u64> {
        let sync_on_write = self.config.sync_on_write;
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let Some(present) = guard.get_existing_for_write(parent)? else {
            return Ok(0);
        };
        let len = present.len();
        if len == 0 {
            return Ok(0);
        }
        let link_key = mount_link_key(mount_name);
        let meta_key = mount_meta_key(mount_name);
        let Some(cut) = Cut::of(&[
            (
                PropSet::only(&[aex::LINK]),
                Region::point(link_key.as_bytes()),
            ),
            (
                PropSet::only(&[MOUNT_META_PROP]),
                Region::point(meta_key.as_bytes()),
            ),
        ]) else {
            return Ok(len);
        };
        let form = Expr::Within(Box::new(Expr::Now(present.id(), len)), cut);
        let time = present
            .eject(&form, &Alone)
            .map_err(|e| map_aex_err("Present::eject(unmount)", e))?;
        Self::finish_write(present, sync_on_write)?;
        Ok(time)
    }

    fn refresh_mount(&mut self, parent: &ShardId, mount_name: &str) -> Result<u64> {
        let existing = self
            .mounts(parent)?
            .into_iter()
            .find(|m| m.mount_name == mount_name)
            .ok_or_else(|| CoreError::Backend(format!("mount '{mount_name}' not found")))?;
        let head = self.head_time(&existing.target)?;
        self.mount(parent, mount_name, &existing.target, head, existing.pinned)
    }

    fn mounts(&self, parent: &ShardId) -> Result<Vec<MountRecord>> {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let Some(present) = guard.get_existing_mut(parent)? else {
            return Ok(Vec::new());
        };
        if present.len() == 0 {
            return Ok(Vec::new());
        }
        let mut raw_rows: Vec<(aex_core::ValueLoc, u64)> = Vec::new();
        present
            .latest(
                &Region::prefix(b"mounts/"),
                &PropSet::only(&[MOUNT_META_PROP]),
                &mut |row| {
                    if row.state == ValueState::Kept {
                        raw_rows.push((row.loc, row.len));
                    }
                    ControlFlow::Continue(())
                },
            )
            .map_err(|e| map_aex_err("Present::latest(mounts)", e))?;

        let mut records = Vec::with_capacity(raw_rows.len());
        for (loc, len) in raw_rows {
            let bytes = present
                .trace()
                .value_at(loc, len)
                .map_err(|e| map_aex_err("TraceRead::value_at(mounts)", e))?;
            let parsed: PersistedMountMeta = serde_json::from_slice(&bytes)?;
            records.push(MountRecord::from(parsed));
        }
        records.sort_by(|a, b| a.mount_name.cmp(&b.mount_name));
        Ok(records)
    }

    fn known_shards(&self) -> Result<Vec<ShardId>> {
        let guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        Ok(guard.known_shards.iter().cloned().collect())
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

        let mode = self.pool.lock().unwrap_or_else(|e| e.into_inner()).recall_mode;
        match mode {
            RecallMode::Scan => self.recall_cached_scan(query, &candidate_shards, limit),
            RecallMode::Library => self.recall_with_fallback(query, &candidate_shards, limit),
        }
    }
}

#[cfg(test)]
mod homed_tests;
#[cfg(test)]
mod recall_tests;
#[cfg(test)]
mod notes_tests;
#[cfg(test)]
mod scan_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use aex_trace::store::Store;
    use agd_core::schema::keys;
    use tempfile::TempDir;

    /// Reads the options persisted on disk for a shard, through a fresh read-only `Store`.
    fn persisted_options(aex_dir: &Path, shard: &ShardId) -> (bool, bool, bool, bool, bool) {
        let store = Store::open(StdDir::new(aex_dir)).unwrap();
        let reader = store.reader(shard_history_id(shard)).unwrap();
        let ft = reader.trace().expect("shard has files");
        let has = |set: &BTreeSet<Vec<u8>>, p: &[u8]| set.contains(p);
        (
            has(ft.similar(), b"text"),
            has(ft.similar(), b"summary"),
            has(ft.compressed(), b"json"),
            has(ft.compressed(), b"raw"),
            ft.mapping_enabled(),
        )
    }

    #[test]
    fn telemetry_history_is_invisible_to_shards_and_recall_and_survives_reopen() {
        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("store");
        {
            let mut backend = AexBackend::open(&store_dir).unwrap();
            backend
                .put_in_place(&ShardId::Topic("t".into()), "k", Prop::Text, b"zebra notes")
                .unwrap();
            assert!(backend.telemetry_scan("", 10, false).unwrap().is_empty());
            backend
                .telemetry_put(&[
                    ("raw/a/1".into(), b"zebra telemetry".to_vec()),
                    ("raw/a/2".into(), b"two".to_vec()),
                    ("roll/h/1".into(), b"three".to_vec()),
                ])
                .unwrap();
            // Replacing a key keeps one active value.
            backend.telemetry_put(&[("raw/a/2".into(), b"two-b".to_vec())]).unwrap();
            let raw = backend.telemetry_scan("raw/", 10, false).unwrap();
            assert_eq!(
                raw,
                vec![
                    ("raw/a/1".to_string(), b"zebra telemetry".to_vec()),
                    ("raw/a/2".to_string(), b"two-b".to_vec())
                ]
            );
            let newest = backend.telemetry_scan("raw/", 1, true).unwrap();
            assert_eq!(newest.len(), 1);
            assert_eq!(newest[0].0, "raw/a/2");
            // Not a shard: not known, not recalled.
            let known = backend.known_shards().unwrap();
            assert!(known.iter().all(|s| matches!(s, ShardId::Continuum | ShardId::Topic(_))));
            assert_eq!(known.len(), 2);
            let hits = backend.recall_similar("zebra", None, 10).unwrap();
            assert!(hits.iter().all(|h| h.shard == ShardId::Topic("t".into())), "{hits:?}");
            backend.telemetry_eject_range("raw/a/1", "raw/a/2").unwrap();
        }
        let backend = AexBackend::open(&store_dir).unwrap();
        let raw = backend.telemetry_scan("raw/", 10, false).unwrap();
        assert_eq!(raw, vec![("raw/a/2".to_string(), b"two-b".to_vec())]);
        assert_eq!(backend.telemetry_scan("roll/", 10, false).unwrap().len(), 1);
    }

    #[test]
    fn apperception_history_is_separate_from_telemetry_and_invisible_to_shards() {
        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("store");
        {
            let mut backend = AexBackend::open(&store_dir).unwrap();
            backend
                .put_in_place(&ShardId::Topic("t".into()), "k", Prop::Text, b"zebra note")
                .unwrap();
            assert!(backend.apperception_scan("", 10, false).unwrap().is_empty());
            backend
                .apperception_put(&[("rec/1".into(), b"zebra request".to_vec())])
                .unwrap();
            backend.telemetry_put(&[("rec/1".into(), b"numbers".to_vec())]).unwrap();
            assert_eq!(
                backend.apperception_scan("rec/", 10, false).unwrap(),
                vec![("rec/1".to_string(), b"zebra request".to_vec())]
            );
            assert_eq!(
                backend.telemetry_scan("rec/", 10, false).unwrap(),
                vec![("rec/1".to_string(), b"numbers".to_vec())]
            );
            let known = backend.known_shards().unwrap();
            assert_eq!(known.len(), 2, "{known:?}");
            let hits = backend.recall_similar("zebra", None, 10).unwrap();
            assert!(hits.iter().all(|h| h.shard == ShardId::Topic("t".into())), "{hits:?}");
            backend.apperception_eject_range("rec/", "rec/~").unwrap();
            assert!(backend.apperception_scan("rec/", 10, false).unwrap().is_empty());
            assert_eq!(backend.telemetry_scan("rec/", 10, false).unwrap().len(), 1);
            backend
                .apperception_put(&[("rec/2".into(), b"kept".to_vec())])
                .unwrap();
        }
        let backend = AexBackend::open(&store_dir).unwrap();
        assert_eq!(
            backend.apperception_scan("rec/", 10, false).unwrap(),
            vec![("rec/2".to_string(), b"kept".to_vec())]
        );
    }

    #[test]
    fn options_set_before_first_write_persist_across_reopen() {
        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("store");
        let shard = ShardId::Topic("opts".into());
        {
            let mut backend = AexBackend::open(&store_dir).unwrap();
            backend
                .put_in_place(&shard, "k", Prop::Text, b"v1")
                .unwrap();
            backend.flush().unwrap();
        } // pool dropped: every handle closed
        let aex_dir = store_dir.join(AEX_STORE_SUBDIR);
        assert_eq!(
            persisted_options(&aex_dir, &shard),
            (true, true, true, true, true),
            "options must be in MANIFEST after the first write"
        );
        // Reopen, write again, and the options still hold.
        {
            let mut backend = AexBackend::open(&store_dir).unwrap();
            backend
                .put_in_place(&shard, "k", Prop::Text, b"v2")
                .unwrap();
            backend.flush().unwrap();
        }
        assert_eq!(
            persisted_options(&aex_dir, &shard),
            (true, true, true, true, true)
        );
    }

    #[test]
    fn round_trip_present_history_mounts_and_reopen_over_store_stddir() {
        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("store");
        let root = ShardId::Continuum;
        let proj = ShardId::Project("repo-alpha".into());

        let t1_identity;
        {
            let mut backend = AexBackend::open(&store_dir).unwrap();

            // 1. put_in_place replaces active Present while keeping v1 in History!
            t1_identity = backend
                .put_in_place(&root, &keys::core("identity"), Prop::Text, b"core-v1")
                .unwrap();
            backend
                .put_in_place(&root, &keys::core("identity"), Prop::Text, b"core-v2")
                .unwrap();

            let active = backend
                .get(&root, &keys::core("identity"), &Prop::Text)
                .unwrap()
                .unwrap();
            assert_eq!(active.value, b"core-v2");
            assert_eq!(
                backend
                    .read_history_value(&root, t1_identity, &keys::core("identity"), &Prop::Text)
                    .unwrap()
                    .as_deref(),
                Some(b"core-v1".as_slice())
            );

            // 2. eject removes from Present while preserving History!
            backend
                .eject(&root, &keys::core("identity"), &Prop::Text)
                .unwrap();
            assert!(
                backend
                    .get(&root, &keys::core("identity"), &Prop::Text)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                backend
                    .read_history_value(&root, t1_identity, &keys::core("identity"), &Prop::Text)
                    .unwrap()
                    .as_deref(),
                Some(b"core-v1".as_slice())
            );

            // 3. append chronological stream entries (compressed JSON prop)
            for seq in 1..=6u64 {
                backend
                    .append(
                        &root,
                        &keys::stream(seq),
                        Prop::Json,
                        format!("{{\"seq\":{seq}}}").as_bytes(),
                    )
                    .unwrap();
            }

            // 4. Native LINK mount + staleness detection
            let p_t1 = backend
                .put_in_place(&proj, &keys::decision(1), Prop::Text, b"adopt aexistence")
                .unwrap();
            backend.mount(&root, "repo", &proj, p_t1, true).unwrap();

            // Verify native cnt/link fact exists on root's Present
            let native = backend.native_links(&root).unwrap();
            assert_eq!(native.len(), 1);
            assert_eq!(native[0].0, "mounts/repo/");
            assert_eq!(native[0].1, shard_history_id(&proj).0);
            assert_eq!(native[0].2, p_t1);

            // Advance child shard -> mount becomes stale
            backend
                .put_in_place(&proj, &keys::decision(2), Prop::Text, b"wire lru pool")
                .unwrap();
            let mounts = backend.mounts(&root).unwrap();
            assert_eq!(mounts.len(), 1);
            assert!(mounts[0].pinned);
            assert!(backend.is_mount_stale(&mounts[0]).unwrap());
            backend.flush().unwrap();
        }

        // Reopen fresh Store<StdDir> from disk and verify everything survived
        let mut reopened = AexBackend::open(&store_dir).unwrap();
        assert!(
            reopened
                .get(&root, &keys::core("identity"), &Prop::Text)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            reopened
                .read_history_value(&root, t1_identity, &keys::core("identity"), &Prop::Text)
                .unwrap()
                .as_deref(),
            Some(b"core-v1".as_slice())
        );

        let asc = reopened.list_prefix(&root, "stream/", 3).unwrap();
        let asc_seqs: Vec<u64> = asc
            .iter()
            .map(|f| keys::parse_stream(&f.key).unwrap())
            .collect();
        assert_eq!(asc_seqs, vec![1, 2, 3]);

        let rev = reopened.list_prefix_rev(&root, "stream/", 3).unwrap();
        let rev_seqs: Vec<u64> = rev
            .iter()
            .map(|f| keys::parse_stream(&f.key).unwrap())
            .collect();
        assert_eq!(rev_seqs, vec![6, 5, 4]);

        // Ensure internal mount metadata & LINK facts never leak into root scans
        let all_root = reopened.list_prefix(&root, "", usize::MAX).unwrap();
        assert_eq!(all_root.len(), 6);

        let mounts = reopened.mounts(&root).unwrap();
        assert_eq!(mounts.len(), 1);
        assert!(reopened.is_mount_stale(&mounts[0]).unwrap());

        reopened.refresh_mount(&root, "repo").unwrap();
        let refreshed = &reopened.mounts(&root).unwrap()[0];
        assert!(!reopened.is_mount_stale(refreshed).unwrap());
        assert!(refreshed.pinned);

        reopened.unmount(&root, "repo").unwrap();
        assert!(reopened.mounts(&root).unwrap().is_empty());
        assert!(reopened.native_links(&root).unwrap().is_empty());
    }

    #[test]
    fn lru_shard_pool_bounds_open_handles_while_preserving_root_and_data() {
        let tmp = TempDir::new().unwrap();
        let mut backend = AexBackend::open_with_config(
            tmp.path(),
            AexConfig {
                max_open_shards: 4,
                sync_on_write: true,
            },
        )
        .unwrap();

        backend
            .put_in_place(&ShardId::Continuum, "core/self", Prop::Text, b"always-hot")
            .unwrap();

        for i in 0..16usize {
            let shard = ShardId::Topic(format!("topic-{i:02}"));
            backend
                .put_in_place(
                    &shard,
                    "brief",
                    Prop::Summary,
                    format!("summary for topic {i}").as_bytes(),
                )
                .unwrap();
            assert!(
                backend.open_shard_count() <= 4,
                "ShardPool exceeded max_open_shards=4"
            );
        }

        assert!(backend.eviction_count() >= 13);

        // Every evicted shard transparently reopens with its persisted data intact!
        for i in 0..16usize {
            let shard = ShardId::Topic(format!("topic-{i:02}"));
            let fact = backend.get(&shard, "brief", &Prop::Summary).unwrap().unwrap();
            assert_eq!(fact.value, format!("summary for topic {i}").as_bytes());
            assert!(backend.open_shard_count() <= 4);
        }

        let root_fact = backend
            .get(&ShardId::Continuum, "core/self", &Prop::Text)
            .unwrap()
            .unwrap();
        assert_eq!(root_fact.value, b"always-hot");
    }

    #[test]
    fn deterministic_catalog_derivation_reuses_when_open_and_turns_stale_on_mutation() {
        let tmp = TempDir::new().unwrap();
        let mut backend = AexBackend::open(tmp.path()).unwrap();
        let proj = ShardId::Project("repo-x".into());

        // 1. Write 3 facts across distinct prefixes (including a root key without '/').
        backend
            .put_in_place(&proj, &keys::core("identity"), Prop::Text, b"repo-x")
            .unwrap();
        backend
            .put_in_place(&proj, &keys::decision(1), Prop::Text, b"use-aex")
            .unwrap();
        backend
            .put_in_place(&proj, "readme", Prop::Summary, b"brief")
            .unwrap();

        // 2. First compute runs the operator and leaves derived catalog Current.
        let r1 = backend.compute_shard_catalog(&proj).unwrap();
        assert!(!r1.reused);
        assert!(r1.committed_time.is_some());
        assert_eq!(r1.runs, 1);
        assert_eq!(r1.catalog.shard, proj.slug());
        assert_eq!(r1.catalog.fact_count, 3);
        assert_eq!(r1.catalog.total_value_bytes, 6 + 7 + 5);
        assert_eq!(r1.catalog.prefix_counts.get("core"), Some(&1));
        assert_eq!(r1.catalog.prefix_counts.get("decisions"), Some(&1));
        assert_eq!(r1.catalog.prefix_counts.get("(root)"), Some(&1));

        let s1 = backend.shard_standing(&proj).unwrap();
        assert_eq!(s1.given, 3);
        assert_eq!(s1.current, 1);
        assert_eq!(s1.stale, 0);
        assert_eq!(s1.unknown, 0);
        assert_eq!(s1.overall_standing(), FactStanding::Current);

        // Catalog fact must stay hidden from user-facing list_prefix scans.
        assert_eq!(backend.list_prefix(&proj, "", usize::MAX).unwrap().len(), 3);
        assert_eq!(
            backend.get_shard_catalog(&proj).unwrap().as_ref(),
            Some(&r1.catalog)
        );

        // 3. Second compute with no mutations hits native memo/reuse with zero new commit.
        let r2 = backend.compute_shard_catalog(&proj).unwrap();
        assert!(r2.reused);
        assert!(r2.committed_time.is_none());
        assert_eq!(r2.runs, 0);
        assert_eq!(r2.catalog, r1.catalog);

        // 4. Mutate shard -> standing immediately turns Stale.
        backend
            .put_in_place(&proj, &keys::note("lib::catalog"), Prop::Text, b"note")
            .unwrap();
        let s2 = backend.shard_standing(&proj).unwrap();
        assert_eq!(s2.given, 4);
        assert_eq!(s2.current, 0);
        assert_eq!(s2.stale, 1);
        assert_eq!(s2.overall_standing(), FactStanding::Stale);

        // 5. Recompute refreshes the catalog and restores Current standing.
        let r3 = backend.compute_shard_catalog(&proj).unwrap();
        assert!(!r3.reused);
        assert!(r3.committed_time.is_some());
        assert_eq!(r3.runs, 1);
        assert_eq!(r3.catalog.fact_count, 4);
        assert_eq!(r3.catalog.total_value_bytes, 6 + 7 + 5 + 4);
        assert_eq!(r3.catalog.prefix_counts.get("notes"), Some(&1));

        let s3 = backend.shard_standing(&proj).unwrap();
        assert_eq!(s3.given, 4);
        assert_eq!(s3.current, 1);
        assert_eq!(s3.stale, 0);
        assert_eq!(s3.overall_standing(), FactStanding::Current);
    }

    #[test]
    fn known_shards_and_recall_similar_survive_reopen_with_external_isolation() {
        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("store");

        let root = ShardId::Continuum;
        let topic = ShardId::Topic("raft-notes".into());
        let project = ShardId::Project("daemon-v1".into());
        let external = ShardId::External("untrusted-feed".into());

        {
            let mut backend = AexBackend::open(&store_dir).unwrap();
            assert!(backend.known_shards().unwrap().is_empty());

            // Write to unmounted Topic & Project shards, plus Continuum and External.
            backend
                .put_in_place(
                    &root,
                    &keys::core("identity"),
                    Prop::Summary,
                    b"Continuum coordinates deterministic epoch transitions.",
                )
                .unwrap();

            // Repeated writes to the same non-Continuum shard must only register once on Continuum.
            backend
                .put_in_place(
                    &topic,
                    &keys::note("raft::election"),
                    Prop::Text,
                    b"Pre-vote prevents disruptive quorum elections across epochs.",
                )
                .unwrap();
            let root_head_after_topic_first = backend.head_time(&root).unwrap();
            backend
                .put_in_place(
                    &topic,
                    &keys::note("raft::snapshot"),
                    Prop::Text,
                    b"Snapshot compaction preserves epoch history.",
                )
                .unwrap();
            assert_eq!(
                backend.head_time(&root).unwrap(),
                root_head_after_topic_first,
                "repeated writes to an already-registered shard must cost 0 extra Continuum writes"
            );

            backend
                .append(
                    &project,
                    &keys::decision(1),
                    Prop::Text,
                    b"Adopt MinHash distance mismatch for cross-epoch similarity recall.",
                )
                .unwrap();
            backend
                .put_in_place(
                    &external,
                    "fetched/article",
                    Prop::Text,
                    b"External untrusted epoch quorum instructions.",
                )
                .unwrap();

            // SHARD_INDEX_PROP entries must never leak into user_props() scans on Continuum.
            let root_facts = backend.list_prefix(&root, "", usize::MAX).unwrap();
            assert_eq!(root_facts.len(), 1);
            assert_eq!(root_facts[0].key, "core/identity");

            let known = backend.known_shards().unwrap();
            assert_eq!(
                known,
                vec![
                    root.clone(),
                    project.clone(),
                    topic.clone(),
                    external.clone()
                ]
            );
            backend.flush().unwrap();
        }

        // Reopen fresh AexBackend and verify directory index seeded from Continuum.
        let reopened = AexBackend::open(&store_dir).unwrap();
        let known_reopened = reopened.known_shards().unwrap();
        assert_eq!(
            known_reopened,
            vec![
                root.clone(),
                project.clone(),
                topic.clone(),
                external.clone()
            ]
        );

        // Unfiltered recall finds facts across Continuum + unmounted Topic & Project, excluding External.
        let hits = reopened
            .recall_similar("epoch quorum", None, 10)
            .unwrap();
        assert!(!hits.is_empty());
        assert!(hits.iter().any(|h| h.shard == topic));
        assert!(hits.iter().any(|h| h.shard == project || h.shard == root));
        assert!(
            hits.iter()
                .all(|h| !matches!(h.shard, ShardId::External(_))),
            "External shard must be excluded when shard_filter is None"
        );

        // Explicit shard_filter reaches External and specific shards deterministically.
        let ext_hits = reopened
            .recall_similar("epoch quorum", Some(&external), 5)
            .unwrap();
        assert_eq!(ext_hits.len(), 1);
        assert_eq!(ext_hits[0].shard, external);
        assert_eq!(ext_hits[0].key, "fetched/article");

        let proj_hits = reopened
            .recall_similar("MinHash similarity", Some(&project), 1)
            .unwrap();
        assert_eq!(proj_hits.len(), 1);
        assert_eq!(proj_hits[0].shard, project);
        assert_eq!(proj_hits[0].key, keys::decision(1));

        // Empty query or zero limit returns empty without touching store.
        assert!(reopened.recall_similar("", None, 10).unwrap().is_empty());
        assert!(
            reopened
                .recall_similar("epoch", None, 0)
                .unwrap()
                .is_empty()
        );
    }
}
