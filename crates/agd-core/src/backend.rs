//! Storage-agnostic Continuum backend trait and deterministic in-memory test backend.
//!
//! `agd-aex` implements [`ContinuumBackend`] over `aexistence` (`Store<StdDir>` / `Present`),
//! while [`InMemoryBackend`] allows full testing of `agd-core`, `agd-providers`, and
//! `agd-runtime` independently of `aexistence`.

use crate::schema::{CoreError, Prop, Result, ShardId};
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

    /// Report whether a mounted shard has newer commits than its pinned time.
    fn is_mount_stale(&self, mount: &MountRecord) -> Result<bool> {
        Ok(self.head_time(&mount.target)? > mount.pinned_time)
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
}
