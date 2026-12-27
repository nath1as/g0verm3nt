//! Shared read-only public `aeXistence` pool (`ReadStore` + `Layered`) under private tenants.
//!
//! Architecture (D7 hybrid):
//! - Each tenant keeps an isolated writable private [`AexBackend`] / `HomeStore` (`tenants/<id>/`).
//! - Shared public knowledge (verified 0-token motifs, OSS library indices, `CodeJepaWorldModel`
//!   snapshots, public-input derivation caches) lives in a curator-written store exposed to
//!   tenants strictly through [`SharedPool`] (`aex_trace::store::ReadStore`): GET-only, never
//!   puts/lists/deletes, never fences the curator writer, and survives any tenant's `T5` deletion.
//! - Private overrides and pinned cross-History `LINK`s compose naturally via [`aex::Layered`].

use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Mutex;

use aex::aex_core::{
    Extent, FactIn, HistoryId, PropSet, Region, TraceRead, ValueLoc, ValueState,
};
use aex::aex_trace::home::Budget;
use aex::aex_trace::io::Dir;
use aex::aex_trace::io::std::StdDir;
use aex::aex_trace::store::{ReadSet, ReadStore, Store};
use aex::Present;
use agd_core::backend::ContinuumBackend;
use agd_core::schema::{CoreError, Prop, Result, ShardId};

use crate::handle::DynHome;
use crate::{AexBackend, map_aex_err, prop_from_bytes};

const SHARED_POOL_DOMAIN: &[u8] = b"agd/shared_pool/v1:";
const CURATOR_WRITER_NAME: &str = "agd-shared-curator";
const DEFAULT_CURATOR_BUDGET_BYTES: u64 = 64 * 1024 * 1024;

/// Deterministic domain-separated 32-byte `HistoryId` for a public shared-pool History slug.
pub fn public_history_id(slug: &str) -> HistoryId {
    let mut hasher = blake3::Hasher::new();
    hasher.update(SHARED_POOL_DOMAIN);
    hasher.update(slug.as_bytes());
    HistoryId(*hasher.finalize().as_bytes())
}

/// Strictly read-only shared public `aeXistence` pool backed by [`ReadStore`].
///
/// Safe to share across all tenants: puts, lists, and deletes nothing, and never fences the
/// [`SharedPoolCurator`] writer.
pub struct SharedPool {
    store: ReadStore<StdDir>,
    readers: Mutex<ReadSet<StdDir>>,
}

impl SharedPool {
    /// Open a local read-only shared pool directory without creating locks or modifying state.
    pub fn open_local(dir: &Path) -> Result<Self> {
        let store = ReadStore::open(StdDir::new(dir))
            .map_err(|e| map_aex_err("SharedPool::open_local", e))?;
        let readers = store
            .open_set(&[])
            .map_err(|e| map_aex_err("SharedPool::open_set", e))?;
        Ok(Self {
            store,
            readers: Mutex::new(readers),
        })
    }

    /// Open a homed (R2/S3/MemHome) read-only shared pool using `cache_dir` for verified fetches.
    ///
    /// Never writes to `home` and never takes the writer head from [`SharedPoolCurator`].
    pub fn open_homed(home: DynHome, cache_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(cache_dir).map_err(|e| {
            CoreError::Backend(format!(
                "SharedPool::open_homed create cache '{}': {e}",
                cache_dir.display()
            ))
        })?;
        let store = ReadStore::open_homed(home, StdDir::new(cache_dir))
            .map_err(|e| map_aex_err("SharedPool::open_homed", e))?;
        let readers = store
            .open_set(&[])
            .map_err(|e| map_aex_err("SharedPool::open_set", e))?;
        Ok(Self {
            store,
            readers: Mutex::new(readers),
        })
    }

    /// Bring every opened shared History reader up to the latest committed state.
    /// Returns `true` if any History moved forward.
    pub fn refresh(&self) -> Result<bool> {
        let mut guard = self.readers.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .refresh()
            .map_err(|e| map_aex_err("SharedPool::refresh", e))
    }

    /// Read the latest kept value for `(key, prop)` in shared History `slug`, if present.
    pub fn get(&self, slug: &str, key: &str, prop: Prop) -> Result<Option<Vec<u8>>> {
        let id = public_history_id(slug);
        let mut guard = self.readers.lock().unwrap_or_else(|e| e.into_inner());
        if !guard
            .ask(id)
            .map_err(|e| map_aex_err("SharedPool::ask", e))?
        {
            return Ok(None);
        }
        let Some(reader) = guard.get(id) else {
            return Ok(None);
        };
        let len = reader.len();
        if len == 0 {
            return Ok(None);
        }
        let present = reader
            .present_at(len)
            .map_err(|e| map_aex_err("SharedPool::present_at", e))?;
        let prop_str = prop.as_str();
        let mut matched: Option<(u64, ValueLoc)> = None;
        reader
            .latest(
                &present,
                &Region::point(key.as_bytes()),
                &PropSet::only(&[prop_str.as_bytes()]),
                &mut |row| {
                    if row.state == ValueState::Kept {
                        matched = Some((row.len, row.loc));
                    }
                    ControlFlow::Break(())
                },
            )
            .map_err(|e| map_aex_err("SharedPool::latest", e))?;

        let Some((val_len, loc)) = matched else {
            return Ok(None);
        };
        let bytes = reader
            .value_at(loc, val_len)
            .map_err(|e| map_aex_err("SharedPool::value_at", e))?
            .into_owned();
        Ok(Some(bytes))
    }

    /// List up to `limit` latest kept facts matching `prefix` in shared History `slug`.
    pub fn list_prefix(
        &self,
        slug: &str,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<(String, Prop, Vec<u8>)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let id = public_history_id(slug);
        let mut guard = self.readers.lock().unwrap_or_else(|e| e.into_inner());
        if !guard
            .ask(id)
            .map_err(|e| map_aex_err("SharedPool::ask", e))?
        {
            return Ok(Vec::new());
        }
        let Some(reader) = guard.get(id) else {
            return Ok(Vec::new());
        };
        let len = reader.len();
        if len == 0 {
            return Ok(Vec::new());
        }
        let present: Extent = reader
            .present_at(len)
            .map_err(|e| map_aex_err("SharedPool::present_at", e))?;
        let region = if prefix.is_empty() {
            Region::full()
        } else {
            Region::prefix(prefix.as_bytes())
        };
        let mut hits: Vec<(String, Prop, u64, ValueLoc)> = Vec::new();
        reader
            .latest(&present, &region, &PropSet::all(), &mut |row| {
                if row.state == ValueState::Kept {
                    let k = String::from_utf8_lossy(row.key).into_owned();
                    let p = prop_from_bytes(row.prop);
                    hits.push((k, p, row.len, row.loc));
                    if hits.len() >= limit {
                        return ControlFlow::Break(());
                    }
                }
                ControlFlow::Continue(())
            })
            .map_err(|e| map_aex_err("SharedPool::list_prefix", e))?;

        let mut out = Vec::with_capacity(hits.len());
        for (k, p, val_len, loc) in hits {
            let bytes = reader
                .value_at(loc, val_len)
                .map_err(|e| map_aex_err("SharedPool::value_at", e))?
                .into_owned();
            out.push((k, p, bytes));
        }
        Ok(out)
    }

    /// Resolve `(key, prop)` checking the tenant's private [`AexBackend`] first and falling back
    /// to the read-only shared pool `shared_slug`.
    ///
    /// Returns `Ok(Some((bytes, from_shared)))`, where `from_shared` is `false` for a private
    /// tenant hit/override and `true` when served from the shared pool.
    pub fn resolve_layered_fact(
        &self,
        tenant: &AexBackend,
        tenant_shard: &ShardId,
        shared_slug: &str,
        key: &str,
        prop: Prop,
    ) -> Result<Option<(Vec<u8>, bool)>> {
        if let Some(fact) = tenant.get(tenant_shard, key, &prop)? {
            return Ok(Some((fact.value, false)));
        }
        Ok(self.get(shared_slug, key, prop)?.map(|bytes| (bytes, true)))
    }

    /// Open a [`ReadSet`] covering `slugs`, implementing [`aex::aex_core::Histories`] so callers
    /// can compose directly with [`aex::Layered::new(&private).then(&shared)`].
    pub fn open_read_set(&self, slugs: &[&str]) -> Result<ReadSet<StdDir>> {
        let ids: Vec<HistoryId> = slugs.iter().map(|s| public_history_id(s)).collect();
        self.store
            .open_set(&ids)
            .map_err(|e| map_aex_err("SharedPool::open_read_set", e))
    }
}

enum CuratorBacking {
    Local(Store<StdDir>),
    Homed(aex::aex_trace::home::HomeStore<DynHome, StdDir>),
}

/// Admin/curator-only writer for populating a shared public `aeXistence` pool.
///
/// Kept strictly separate from [`SharedPool`] so tenant processes never hold write capability.
pub struct SharedPoolCurator {
    backing: CuratorBacking,
}

impl SharedPoolCurator {
    /// Open or create a local curator-writable shared pool directory.
    pub fn open_local(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir).map_err(|e| {
            CoreError::Backend(format!(
                "SharedPoolCurator::open_local create '{}': {e}",
                dir.display()
            ))
        })?;
        let store = Store::open(StdDir::new(dir))
            .map_err(|e| map_aex_err("SharedPoolCurator::open_local", e))?;
        Ok(Self {
            backing: CuratorBacking::Local(store),
        })
    }

    /// Open or create a homed (R2/S3/MemHome) curator-writable shared pool.
    pub fn open_homed(home: DynHome, cache_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(cache_dir).map_err(|e| {
            CoreError::Backend(format!(
                "SharedPoolCurator::open_homed create cache '{}': {e}",
                cache_dir.display()
            ))
        })?;
        let store = Store::open_homed(
            home,
            StdDir::new(cache_dir),
            Budget {
                bytes: Some(DEFAULT_CURATOR_BUDGET_BYTES),
            },
        )
        .map_err(|e| map_aex_err("SharedPoolCurator::open_homed", e))?;
        Ok(Self {
            backing: CuratorBacking::Homed(store),
        })
    }

    /// Publish `(key, prop, value)` into public shared History `slug`, flushing durably and
    /// returning the new History time.
    pub fn publish(&mut self, slug: &str, key: &str, prop: Prop, value: &[u8]) -> Result<u64> {
        let id = public_history_id(slug);
        let prop_bytes = prop.as_str().as_bytes().to_vec();
        match &mut self.backing {
            CuratorBacking::Local(store) => {
                let stored = store
                    .writer(id, Some(CURATOR_WRITER_NAME))
                    .map_err(|e| map_aex_err("SharedPoolCurator::writer", e))?;
                let mut present = Present::open(stored)
                    .map_err(|e| map_aex_err("SharedPoolCurator::Present::open", e))?;
                let time = present
                    .arise(&[FactIn {
                        key: key.as_bytes(),
                        prop: &prop_bytes,
                        value,
                    }])
                    .map_err(|e| map_aex_err("SharedPoolCurator::arise", e))?;
                store
                    .dir()
                    .sync()
                    .map_err(|e| map_aex_err("SharedPoolCurator::sync", e))?;
                Ok(time)
            }
            CuratorBacking::Homed(store) => {
                let homed = store
                    .writer(id)
                    .map_err(|e| map_aex_err("SharedPoolCurator::homed_writer", e))?;
                let mut present = Present::open(homed)
                    .map_err(|e| map_aex_err("SharedPoolCurator::Present::open", e))?;
                let time = present
                    .arise(&[FactIn {
                        key: key.as_bytes(),
                        prop: &prop_bytes,
                        value,
                    }])
                    .map_err(|e| map_aex_err("SharedPoolCurator::arise", e))?;
                store
                    .flush()
                    .map_err(|e| map_aex_err("SharedPoolCurator::flush", e))?;
                Ok(time)
            }
        }
    }

    /// Seed curated read-only public library analytic scopes (`stdlib/*`) so every tenant can
    /// query common API invariants with zero cross-tenant leakage.
    pub fn seed_builtin_public_scopes(&mut self) -> Result<usize> {
        let entries: &[(&str, &str, &[u8])] = &[
            (
                "stdlib/tokio",
                "spawn_cancel_safety",
                br#"{"rule":"tokio::select! branches must be cancel-safe; avoid reading partial buffers across awaits","version":1}"#,
            ),
            (
                "stdlib/serde",
                "rename_all_tag",
                br#"{"rule":"use #[serde(tag=\"type\", rename_all=\"snake_case\")] for stable wire enums; default missing fields explicitly","version":1}"#,
            ),
            (
                "stdlib/rustls",
                "crypto_provider",
                br#"{"rule":"install or pass ring default_provider() explicitly when using rustls 0.23 with default-features=false","version":1}"#,
            ),
            (
                "stdlib/pytest",
                "fixture_scope",
                br#"{"rule":"prefer function-scoped tmp_path fixtures for isolated tests; avoid module-level mutable state","version":1}"#,
            ),
            (
                "stdlib/typescript",
                "no_unused_locals",
                br#"{"rule":"under tsconfig noUnusedLocals=true, TS6133 requires removing unused bindings or referencing them (void x;) rather than prefixing with _","version":1}"#,
            ),
        ];
        for (slug, key, value) in entries {
            self.publish(slug, key, Prop::Json, value)?;
        }
        Ok(entries.len())
    }
}

/// Content-addressed analytic fact bound to exact BLAKE3 hashes of its origin files.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AnalyticFact {
    pub claim: String,
    pub origins: Vec<(String, String)>,
    pub recorded_at_ms: u64,
}

/// Result of checking an [`AnalyticFact`] against the current workspace on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnalyticValidity {
    Analytic,
    Stale { changed_paths: Vec<String> },
}

/// Capture an analytic fact bound to the exact BLAKE3 hashes of `rel_paths` under `workspace_root`.
pub fn capture_analytic_fact(
    workspace_root: &Path,
    claim: impl Into<String>,
    rel_paths: &[&str],
    recorded_at_ms: u64,
) -> Result<AnalyticFact> {
    let mut origins = Vec::with_capacity(rel_paths.len());
    for &rel in rel_paths {
        let abs = workspace_root.join(rel);
        let bytes = std::fs::read(&abs).map_err(|e| {
            CoreError::Backend(format!(
                "capture_analytic_fact read '{}': {e}",
                abs.display()
            ))
        })?;
        let digest = blake3::hash(&bytes).to_hex().to_string();
        origins.push((rel.to_string(), digest));
    }
    Ok(AnalyticFact {
        claim: claim.into(),
        origins,
        recorded_at_ms,
    })
}

/// Validate whether every origin file of `fact` still matches its recorded BLAKE3 digest.
pub fn validate_analytic_fact(workspace_root: &Path, fact: &AnalyticFact) -> AnalyticValidity {
    let mut changed = Vec::new();
    for (rel, expected_hex) in &fact.origins {
        let abs = workspace_root.join(rel);
        match std::fs::read(&abs) {
            Ok(bytes) => {
                let got = blake3::hash(&bytes).to_hex().to_string();
                if got != *expected_hex {
                    changed.push(rel.clone());
                }
            }
            Err(_) => changed.push(rel.clone()),
        }
    }
    if changed.is_empty() {
        AnalyticValidity::Analytic
    } else {
        AnalyticValidity::Stale {
            changed_paths: changed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::home::MemHome;
    use aex::aex_core::{Histories, RowRef};
    use aex::Layered;

    #[test]
    fn homed_shared_pool_serves_two_tenants_without_fencing_curator_or_leaking_private_state() {
        let shared_home = DynHome::new(MemHome::new());
        let curator_cache = tempfile::tempdir().unwrap();
        let pool_a_cache = tempfile::tempdir().unwrap();
        let pool_b_cache = tempfile::tempdir().unwrap();
        let tenant_a_dir = tempfile::tempdir().unwrap();
        let tenant_b_dir = tempfile::tempdir().unwrap();

        let mut curator =
            SharedPoolCurator::open_homed(shared_home.clone(), curator_cache.path()).unwrap();
        curator
            .publish(
                "public_motifs",
                "port_range",
                Prop::Json,
                br#"{"rule":"1..=65535"}"#,
            )
            .unwrap();
        curator
            .publish(
                "public_jepa",
                "model/latest",
                Prop::Json,
                br#"{"d_lat":6,"version":1}"#,
            )
            .unwrap();

        let pool_a = SharedPool::open_homed(shared_home.clone(), pool_a_cache.path()).unwrap();
        let pool_b = SharedPool::open_homed(shared_home, pool_b_cache.path()).unwrap();
        let mut tenant_a = AexBackend::open(tenant_a_dir.path()).unwrap();
        let tenant_b = AexBackend::open(tenant_b_dir.path()).unwrap();

        // Both tenants read shared facts (from_shared == true).
        let (a_val, a_shared) = pool_a
            .resolve_layered_fact(
                &tenant_a,
                &ShardId::Continuum,
                "public_motifs",
                "port_range",
                Prop::Json,
            )
            .unwrap()
            .unwrap();
        assert!(a_shared);
        assert_eq!(a_val, br#"{"rule":"1..=65535"}"#);

        let (b_val, b_shared) = pool_b
            .resolve_layered_fact(
                &tenant_b,
                &ShardId::Continuum,
                "public_jepa",
                "model/latest",
                Prop::Json,
            )
            .unwrap()
            .unwrap();
        assert!(b_shared);
        assert_eq!(b_val, br#"{"d_lat":6,"version":1}"#);

        // Tenant A overrides port_range privately; Tenant B still sees only shared value.
        tenant_a
            .put_in_place(
                &ShardId::Continuum,
                "port_range",
                Prop::Json,
                br#"{"rule":"1024..=65535"}"#,
            )
            .unwrap();
        let (a_override, a_over_shared) = pool_a
            .resolve_layered_fact(
                &tenant_a,
                &ShardId::Continuum,
                "public_motifs",
                "port_range",
                Prop::Json,
            )
            .unwrap()
            .unwrap();
        assert!(!a_over_shared);
        assert_eq!(a_override, br#"{"rule":"1024..=65535"}"#);

        let (b_still_shared, b_over_shared) = pool_b
            .resolve_layered_fact(
                &tenant_b,
                &ShardId::Continuum,
                "public_motifs",
                "port_range",
                Prop::Json,
            )
            .unwrap()
            .unwrap();
        assert!(b_over_shared);
        assert_eq!(b_still_shared, br#"{"rule":"1..=65535"}"#);

        // Tenant A's private key never leaks to Tenant B or the shared pool.
        tenant_a
            .put_in_place(&ShardId::Continuum, "secret/key", Prop::Text, b"tenant-a-only")
            .unwrap();
        assert!(
            pool_b
                .resolve_layered_fact(
                    &tenant_b,
                    &ShardId::Continuum,
                    "public_motifs",
                    "secret/key",
                    Prop::Text,
                )
                .unwrap()
                .is_none()
        );

        // Curator can STILL publish after both ReadStores opened and read (never fenced!).
        curator
            .publish("public_motifs", "empty_guard", Prop::Text, b"s.is_empty()")
            .unwrap();
        assert!(pool_a.refresh().unwrap());
        assert!(pool_b.refresh().unwrap());
        assert_eq!(
            pool_a
                .get("public_motifs", "empty_guard", Prop::Text)
                .unwrap()
                .as_deref(),
            Some(b"s.is_empty()".as_slice())
        );
        let listed = pool_b.list_prefix("public_motifs", "", 10).unwrap();
        assert_eq!(listed.len(), 2);
    }

    struct EmptyHistories;
    impl Histories for EmptyHistories {
        fn trace(&self, _id: HistoryId) -> Option<&dyn TraceRead> {
            None
        }
        fn pred(&self, _id: aex::aex_core::PredId) -> Option<&dyn Fn(&RowRef<'_>, &[u8]) -> bool> {
            None
        }
    }

    #[test]
    fn layered_view_resolves_pinned_link_from_private_history_into_read_only_shared_pool() {
        let shared_dir = tempfile::tempdir().unwrap();
        let private_dir = tempfile::tempdir().unwrap();

        let mut curator = SharedPoolCurator::open_local(shared_dir.path()).unwrap();
        let pinned_t = curator
            .publish("public_motifs", "clamp", Prop::Text, b"x.clamp(lo, hi)")
            .unwrap();
        let shared_id = public_history_id("public_motifs");

        let pool = SharedPool::open_local(shared_dir.path()).unwrap();
        let shared_set = pool.open_read_set(&["public_motifs"]).unwrap();

        let private_store = Store::open(StdDir::new(private_dir.path())).unwrap();
        let priv_id = HistoryId([7u8; 32]);
        let writer = private_store.writer(priv_id, Some("tenant-a")).unwrap();
        let mut present = Present::open(writer).unwrap();
        present.link_at(b"shared/", shared_id, pinned_t).unwrap();

        // Compose private layer over read-only shared ReadSet with aex::Layered.
        let private_hist = EmptyHistories;
        let layered = Layered::new(&private_hist).then(&shared_set);
        let mut seen: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let mut unknowns = 0usize;
        present
            .view(
                &Region::point(b"shared/clamp"),
                &PropSet::only(&[b"text"]),
                &layered,
                &mut |key, hid, row| {
                    assert_eq!(hid, shared_id);
                    if row.state == ValueState::Kept {
                        let val = layered
                            .trace(hid)
                            .unwrap()
                            .value_at(row.loc, row.len)
                            .unwrap()
                            .into_owned();
                        seen.push((key.to_vec(), val));
                    }
                    ControlFlow::Break(())
                },
                &mut |_key, _link| {
                    unknowns += 1;
                },
            )
            .unwrap();
        assert_eq!(unknowns, 0);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, b"shared/clamp");
        assert_eq!(seen[0].1, b"x.clamp(lo, hi)");
    }

    #[test]
    fn analytic_fact_validates_unchanged_and_invalidates_on_edit() {
        let ws = tempfile::tempdir().unwrap();
        let file = ws.path().join("lib.rs");
        std::fs::write(&file, b"pub fn ok() -> u32 { 1 }\n").unwrap();
        let fact = capture_analytic_fact(ws.path(), "ok returns 1", &["lib.rs"], 1000).unwrap();
        assert_eq!(
            validate_analytic_fact(ws.path(), &fact),
            AnalyticValidity::Analytic
        );
        std::fs::write(&file, b"pub fn ok() -> u32 { 2 }\n").unwrap();
        assert_eq!(
            validate_analytic_fact(ws.path(), &fact),
            AnalyticValidity::Stale {
                changed_paths: vec!["lib.rs".to_string()]
            }
        );
    }

    #[test]
    fn builtin_public_scopes_seed_and_are_readable_across_tenants() {
        let shared_home = DynHome::new(MemHome::new());
        let c_cache = tempfile::tempdir().unwrap();
        let a_cache = tempfile::tempdir().unwrap();
        let b_cache = tempfile::tempdir().unwrap();
        let mut curator =
            SharedPoolCurator::open_homed(shared_home.clone(), c_cache.path()).unwrap();
        let count = curator.seed_builtin_public_scopes().unwrap();
        assert!(count >= 5);

        let pool_a = SharedPool::open_homed(shared_home.clone(), a_cache.path()).unwrap();
        let pool_b = SharedPool::open_homed(shared_home, b_cache.path()).unwrap();
        let v_a = pool_a
            .get("stdlib/typescript", "no_unused_locals", Prop::Json)
            .unwrap()
            .expect("tenant A reads seeded TS scope");
        let v_b = pool_b
            .get("stdlib/rustls", "crypto_provider", Prop::Json)
            .unwrap()
            .expect("tenant B reads seeded rustls scope");
        assert!(std::str::from_utf8(&v_a).unwrap().contains("TS6133"));
        assert!(std::str::from_utf8(&v_b).unwrap().contains("default_provider"));
    }
}
