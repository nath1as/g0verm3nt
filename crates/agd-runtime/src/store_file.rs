//! Crash-safe, durable file-backed implementation of [`ContinuumBackend`].
//!
//! Persists full Continuum shard state (`time`, append-only `history`, active `present`,
//! and active `mounts`) to `<store_dir>/continuum_store.json` using atomic temp-file write,
//! `fsync`, `0600` permissions, and `rename`, bridging `agathodaemond` until `agd-aex`
//! (`Store<StdDir>`) lands.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

use agd_core::backend::{ContinuumBackend, MountRecord, StoredFact};
use agd_core::schema::{CoreError, Prop, Result, ShardId};
use serde::{Deserialize, Serialize};

const STORE_FILE_NAME: &str = "continuum_store.json";
const TEMP_FILE_PREFIX: &str = "continuum_store.json.tmp.";
const FORMAT_VERSION: u32 = 1;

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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DiskFact {
    shard: ShardId,
    time: u64,
    key: String,
    prop: Prop,
    value: Vec<u8>,
    blake3_hex: String,
}

impl From<&StoredFact> for DiskFact {
    fn from(fact: &StoredFact) -> Self {
        Self {
            shard: fact.shard.clone(),
            time: fact.time,
            key: fact.key.clone(),
            prop: fact.prop.clone(),
            value: fact.value.clone(),
            blake3_hex: fact.blake3_hex.clone(),
        }
    }
}

impl From<DiskFact> for StoredFact {
    fn from(fact: DiskFact) -> Self {
        Self {
            shard: fact.shard,
            time: fact.time,
            key: fact.key,
            prop: fact.prop,
            value: fact.value,
            blake3_hex: fact.blake3_hex,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DiskMount {
    mount_name: String,
    target: ShardId,
    pinned_time: u64,
    pinned: bool,
}

impl From<&MountRecord> for DiskMount {
    fn from(mount: &MountRecord) -> Self {
        Self {
            mount_name: mount.mount_name.clone(),
            target: mount.target.clone(),
            pinned_time: mount.pinned_time,
            pinned: mount.pinned,
        }
    }
}

impl From<DiskMount> for MountRecord {
    fn from(mount: DiskMount) -> Self {
        Self {
            mount_name: mount.mount_name,
            target: mount.target,
            pinned_time: mount.pinned_time,
            pinned: mount.pinned,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct DiskShard {
    shard: ShardId,
    time: u64,
    history: Vec<DiskFact>,
    present: Vec<DiskFact>,
    mounts: Vec<DiskMount>,
}

#[derive(Debug, Serialize, Deserialize)]
struct DiskStore {
    format_version: u32,
    shards: Vec<DiskShard>,
}

/// Crash-safe, durable file-backed [`ContinuumBackend`] storing state in
/// `<store_dir>/continuum_store.json`.
#[derive(Debug)]
pub struct FileStoreBackend {
    store_dir: PathBuf,
    shards: BTreeMap<ShardId, ShardState>,
    auto_flush: bool,
}

impl FileStoreBackend {
    /// Open (or initialize) a [`FileStoreBackend`] rooted at `store_dir`.
    ///
    /// Creates `store_dir` with `0700` permissions on Unix, removes any leftover
    /// `continuum_store.json.tmp.*` crash files, and restores state from
    /// `continuum_store.json` if present (validating `format_version == 1`).
    pub fn open(store_dir: impl AsRef<Path>) -> Result<Self> {
        let store_dir = store_dir.as_ref().to_path_buf();
        fs::create_dir_all(&store_dir).map_err(|err| {
            CoreError::Backend(format!(
                "failed to create store directory '{}': {err}",
                store_dir.display()
            ))
        })?;
        enforce_dir_permissions(&store_dir)?;
        cleanup_stale_temp_files(&store_dir)?;

        let store_path = store_dir.join(STORE_FILE_NAME);
        let shards = if store_path.exists() {
            let bytes = fs::read(&store_path).map_err(|err| {
                CoreError::Backend(format!(
                    "failed to read store file '{}': {err}",
                    store_path.display()
                ))
            })?;
            let disk: DiskStore = serde_json::from_slice(&bytes)?;
            if disk.format_version != FORMAT_VERSION {
                return Err(CoreError::Backend(format!(
                    "unsupported store format_version {} (expected {FORMAT_VERSION})",
                    disk.format_version
                )));
            }
            restore_shards(disk.shards)
        } else {
            BTreeMap::new()
        };

        Ok(Self {
            store_dir,
            shards,
            auto_flush: true,
        })
    }

    /// Directory holding `continuum_store.json`.
    pub fn store_dir(&self) -> &Path {
        &self.store_dir
    }

    /// Full path to `continuum_store.json`.
    pub fn store_path(&self) -> PathBuf {
        self.store_dir.join(STORE_FILE_NAME)
    }

    /// Enable or disable automatic disk flushing after each mutating operation.
    ///
    /// Disabling auto-flush allows batching multiple writes followed by an explicit [`Self::flush`].
    pub fn set_auto_flush(&mut self, enabled: bool) {
        self.auto_flush = enabled;
    }

    /// Atomically persist the full Continuum store state to `<store_dir>/continuum_store.json`.
    pub fn flush(&self) -> Result<()> {
        let snapshot = self.to_disk_store();
        let bytes = serde_json::to_vec(&snapshot)?;

        let tmp_name = format!("{TEMP_FILE_PREFIX}{}", std::process::id());
        let tmp_path = self.store_dir.join(tmp_name);
        let target_path = self.store_path();

        let mut file = open_private_temp_file(&tmp_path)?;
        file.write_all(&bytes).map_err(|err| {
            CoreError::Backend(format!(
                "failed to write temp store file '{}': {err}",
                tmp_path.display()
            ))
        })?;
        file.sync_all().map_err(|err| {
            CoreError::Backend(format!(
                "failed to sync temp store file '{}': {err}",
                tmp_path.display()
            ))
        })?;
        drop(file);

        enforce_file_permissions(&tmp_path)?;

        fs::rename(&tmp_path, &target_path).map_err(|err| {
            CoreError::Backend(format!(
                "failed to rename '{}' to '{}': {err}",
                tmp_path.display(),
                target_path.display()
            ))
        })?;

        enforce_file_permissions(&target_path)?;

        // Best-effort parent directory sync so the rename is durable across power loss.
        if let Ok(dir) = File::open(&self.store_dir) {
            let _ = dir.sync_all();
        }

        Ok(())
    }

    /// Inspect full append-only History of a shard.
    pub fn history(&self, shard: &ShardId) -> &[StoredFact] {
        self.shards
            .get(shard)
            .map(|s| s.history.as_slice())
            .unwrap_or(&[])
    }

    fn flush_if_auto(&self) -> Result<()> {
        if self.auto_flush {
            self.flush()?;
        }
        Ok(())
    }

    fn to_disk_store(&self) -> DiskStore {
        let shards = self
            .shards
            .iter()
            .map(|(shard, state)| DiskShard {
                shard: shard.clone(),
                time: state.time,
                history: state.history.iter().map(DiskFact::from).collect(),
                present: state.present.values().map(DiskFact::from).collect(),
                mounts: state.mounts.values().map(DiskMount::from).collect(),
            })
            .collect();

        DiskStore {
            format_version: FORMAT_VERSION,
            shards,
        }
    }
}

impl ContinuumBackend for FileStoreBackend {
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
        let t = {
            let state = self.shards.entry(shard.clone()).or_default();
            state.time += 1;
            let t = state.time;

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
            t
        };

        self.flush_if_auto()?;
        Ok(t)
    }

    fn append(&mut self, shard: &ShardId, key: &str, prop: Prop, value: &[u8]) -> Result<u64> {
        let t = {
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
            t
        };

        self.flush_if_auto()?;
        Ok(t)
    }

    fn eject(&mut self, shard: &ShardId, key: &str, prop: &Prop) -> Result<u64> {
        let t = {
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
            state.time
        };

        self.flush_if_auto()?;
        Ok(t)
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
        let t = {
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
            state.time
        };

        self.flush_if_auto()?;
        Ok(t)
    }

    fn unmount(&mut self, parent: &ShardId, mount_name: &str) -> Result<u64> {
        let t = {
            let state = self.shards.entry(parent.clone()).or_default();
            state.time += 1;
            state.mounts.remove(mount_name);
            state.time
        };

        self.flush_if_auto()?;
        Ok(t)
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

fn restore_shards(disk_shards: Vec<DiskShard>) -> BTreeMap<ShardId, ShardState> {
    let mut shards = BTreeMap::new();
    for ds in disk_shards {
        let history: Vec<StoredFact> = ds.history.into_iter().map(StoredFact::from).collect();
        let mut present = BTreeMap::new();
        for df in ds.present {
            let fact = StoredFact::from(df);
            present.insert((fact.key.clone(), fact.prop.clone(), fact.time), fact);
        }
        let mut mounts = BTreeMap::new();
        for dm in ds.mounts {
            let mount = MountRecord::from(dm);
            mounts.insert(mount.mount_name.clone(), mount);
        }
        shards.insert(
            ds.shard,
            ShardState {
                time: ds.time,
                history,
                present,
                mounts,
            },
        );
    }
    shards
}

fn cleanup_stale_temp_files(store_dir: &Path) -> Result<()> {
    let entries = fs::read_dir(store_dir).map_err(|err| {
        CoreError::Backend(format!(
            "failed to scan store directory '{}': {err}",
            store_dir.display()
        ))
    })?;

    for entry in entries {
        let entry = entry.map_err(|err| {
            CoreError::Backend(format!(
                "failed to read store directory entry in '{}': {err}",
                store_dir.display()
            ))
        })?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with(TEMP_FILE_PREFIX) {
            let _ = fs::remove_file(entry.path());
        }
    }
    Ok(())
}

fn open_private_temp_file(path: &Path) -> Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        opts.mode(0o600);
    }
    opts.open(path).map_err(|err| {
        CoreError::Backend(format!(
            "failed to open temp store file '{}': {err}",
            path.display()
        ))
    })
}

fn enforce_dir_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|err| {
            CoreError::Backend(format!(
                "failed to set 0700 permissions on '{}': {err}",
                path.display()
            ))
        })?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn enforce_file_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|err| {
            CoreError::Backend(format!(
                "failed to set 0600 permissions on '{}': {err}",
                path.display()
            ))
        })?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_core::schema::keys;
    use tempfile::TempDir;

    #[test]
    fn round_trip_persistence_across_reopen() {
        let dir = TempDir::new().unwrap();
        let store_dir = dir.path().join("store");
        let root = ShardId::Continuum;
        let proj = ShardId::Project("repo-1".into());

        {
            let mut backend = FileStoreBackend::open(&store_dir).unwrap();

            // put_in_place replaces Present while keeping full append-only History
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

            // eject removes from Present while preserving History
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

            // append chronological stream entries
            for seq in 1..=5u64 {
                backend
                    .append(
                        &root,
                        &keys::stream(seq),
                        Prop::Json,
                        format!("{{\"seq\":{seq}}}").as_bytes(),
                    )
                    .unwrap();
            }

            // mount project shard at t1, then advance project shard so mount becomes stale
            let t1 = backend
                .put_in_place(&proj, &keys::decision(1), Prop::Text, b"use rust")
                .unwrap();
            backend.mount(&root, "repo", &proj, t1, false).unwrap();
            backend
                .put_in_place(&proj, &keys::decision(2), Prop::Text, b"add tests")
                .unwrap();

            let mount = &backend.mounts(&root).unwrap()[0];
            assert!(backend.is_mount_stale(mount).unwrap());

            // also mount a second target so we can test unmount persistence
            let topic = ShardId::Topic("design".into());
            let tt = backend
                .put_in_place(&topic, &keys::note("spec"), Prop::Text, b"notes")
                .unwrap();
            backend.mount(&root, "design", &topic, tt, true).unwrap();
            backend.unmount(&root, "design").unwrap();
        }

        // Reopen fresh from disk and verify every invariant survived
        let mut reopened = FileStoreBackend::open(&store_dir).unwrap();
        assert!(
            reopened
                .get(&root, &keys::core("identity"), &Prop::Text)
                .unwrap()
                .is_none()
        );
        assert_eq!(reopened.history(&root).len(), 7);
        assert_eq!(reopened.history(&root)[0].value, b"v1");
        assert_eq!(reopened.history(&root)[1].value, b"v2");

        let asc = reopened.list_prefix(&root, "stream/", 3).unwrap();
        let asc_seqs: Vec<_> = asc
            .iter()
            .map(|f| keys::parse_stream(&f.key).unwrap())
            .collect();
        assert_eq!(asc_seqs, vec![1, 2, 3]);

        let rev = reopened.list_prefix_rev(&root, "stream/", 3).unwrap();
        let rev_seqs: Vec<_> = rev
            .iter()
            .map(|f| keys::parse_stream(&f.key).unwrap())
            .collect();
        assert_eq!(rev_seqs, vec![5, 4, 3]);

        let mounts = reopened.mounts(&root).unwrap();
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].mount_name, "repo");
        assert!(reopened.is_mount_stale(&mounts[0]).unwrap());

        reopened.refresh_mount(&root, "repo").unwrap();
        let refreshed_mount = &reopened.mounts(&root).unwrap()[0];
        assert!(!reopened.is_mount_stale(refreshed_mount).unwrap());

        // Verify refresh_mount persisted across a third reopen
        let third = FileStoreBackend::open(&store_dir).unwrap();
        let persisted_mount = &third.mounts(&root).unwrap()[0];
        assert!(!third.is_mount_stale(persisted_mount).unwrap());
    }

    #[test]
    fn cleans_up_leftover_tmp_files_and_enforces_permissions() {
        let dir = TempDir::new().unwrap();
        let store_dir = dir.path().join("private_store");
        fs::create_dir_all(&store_dir).unwrap();

        let leftover_tmp = store_dir.join("continuum_store.json.tmp.99999");
        fs::write(&leftover_tmp, b"{corrupt partial crash bytes").unwrap();
        assert!(leftover_tmp.exists());

        let mut backend = FileStoreBackend::open(&store_dir).unwrap();
        assert!(!leftover_tmp.exists());

        backend
            .put_in_place(&ShardId::Continuum, &keys::core("id"), Prop::Text, b"ok")
            .unwrap();

        let store_path = backend.store_path();
        assert!(store_path.exists());

        #[cfg(unix)]
        {
            let dir_mode = fs::metadata(&store_dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            let file_mode = fs::metadata(&store_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);
        }
    }

    #[test]
    fn batched_auto_flush_and_invalid_version_check() {
        let dir = TempDir::new().unwrap();
        let store_dir = dir.path().join("batched");
        let root = ShardId::Continuum;

        let mut backend = FileStoreBackend::open(&store_dir).unwrap();
        backend.set_auto_flush(false);
        backend
            .put_in_place(&root, &keys::core("a"), Prop::Text, b"1")
            .unwrap();
        assert!(!backend.store_path().exists());

        backend.flush().unwrap();
        assert!(backend.store_path().exists());

        let reopened = FileStoreBackend::open(&store_dir).unwrap();
        assert_eq!(
            reopened
                .get(&root, &keys::core("a"), &Prop::Text)
                .unwrap()
                .unwrap()
                .value,
            b"1"
        );

        // Reject unsupported format_version on open
        fs::write(
            backend.store_path(),
            br#"{"format_version":99,"shards":[]}"#,
        )
        .unwrap();
        let err = FileStoreBackend::open(&store_dir).unwrap_err();
        assert!(err.to_string().contains("format_version"));
    }
}
