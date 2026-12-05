//! Where the mind's store lives (`[store]` in `config.toml`) and the small state files that must
//! live with it.
//!
//! - [`open_backend`] opens the store the configuration names: the local directory (today's
//!   behaviour, untouched) or a homed store over an S3-compatible bucket. Everything above
//!   `agd-aex` is the same either way.
//! - [`StateSync`] keeps the daemon's small files (`vault.json`, `model.json`, `pricing.json`,
//!   `mcp_pins.json`, `eval/latest.json`) in a daemon-owned History of a homed store, so that
//!   they survive a sleep of a container whose disk does not. In a local store the files stay
//!   where they are, byte for byte, and nothing here runs.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use agd_aex::{AexBackend, AexConfig, DynHome};

use crate::config::{AgdConfig, ConfigError};
use crate::engine::SharedBackend;

/// Exit status of a daemon that was fenced (another instance took its home).
pub const EXIT_FENCED: u8 = 75;

/// Told once to attached clients when the store's home was taken by another instance.
pub const FENCED_NOTICE: &str = "this mind was opened elsewhere; this instance is stopping";

/// Why the store could not be opened.
#[derive(Debug, thiserror::Error)]
pub enum StoreOpenError {
    #[error("{0}")]
    Config(#[from] ConfigError),
    #[error("store: {0}")]
    Store(#[from] agd_core::schema::CoreError),
    #[error("a homed store ([store] home = \"s3\") needs the vault key: set AGD_VAULT_KEY (the provider keys and the other state files are written to the home, and the vault is written only encrypted)")]
    VaultKeyRequired,
}

/// An opened store.
pub struct OpenedStore {
    pub backend: AexBackend,
    pub homed: bool,
    /// Values that must never reach a log or a record (the object-store credentials).
    pub secrets: Vec<String>,
}

/// Opens the store `cfg.store` names, with its local files under `store_dir`.
///
/// `home_override` stands in for the bucket (tests use an in-memory home; no network). A homed
/// store requires the vault key (`vault_key_present`): checked before the home is taken, so that
/// a refusal does not fence a running instance.
pub fn open_backend(
    store_dir: &Path,
    cfg: &AgdConfig,
    home_override: Option<DynHome>,
    vault_key_present: bool,
) -> Result<OpenedStore, StoreOpenError> {
    let homed = cfg.store.is_homed() || home_override.is_some();
    let recall_mode = match cfg.recall.index {
        crate::config::RecallIndex::Scan => agd_aex::RecallMode::Scan,
        crate::config::RecallIndex::Library => agd_aex::RecallMode::Library,
    };
    if !homed {
        let backend = AexBackend::open(store_dir)?;
        backend.set_recall_mode(recall_mode);
        return Ok(OpenedStore {
            backend,
            homed: false,
            secrets: Vec::new(),
        });
    }
    if !vault_key_present {
        return Err(StoreOpenError::VaultKeyRequired);
    }
    let cache_dir = cfg.store.cache_dir_required()?.to_path_buf();
    let (home, secrets) = match home_override {
        Some(h) => (h, Vec::new()),
        None => {
            let s3 = cfg.store.s3_settings()?;
            let secrets = [Some(s3.access_key.clone()), Some(s3.secret_key.clone()), s3.session_token.clone()]
                .into_iter()
                .flatten()
                .collect();
            (agd_aex::s3_home(&s3)?, secrets)
        }
    };
    let backend = AexBackend::open_homed(
        store_dir,
        home,
        cache_dir,
        cfg.store.homed_options(),
        AexConfig::default(),
    )?;
    backend.set_recall_mode(recall_mode);
    Ok(OpenedStore { backend, homed: true, secrets })
}

/// One small state file and where it lives on this machine.
#[derive(Debug, Clone)]
pub struct StateFile {
    /// Name in the state History (`vault.json`, `eval/latest.json`, ...).
    pub name: &'static str,
    pub path: PathBuf,
}

pub(crate) const WORKER_HISTORY_FILE: &str = "recent-workers.json";

/// The state files of a daemon whose state directory is `store_dir` (and vault at `vault_path`).
pub fn state_files(store_dir: &Path, vault_path: &Path) -> Vec<StateFile> {
    vec![
        StateFile { name: "vault.json", path: vault_path.to_path_buf() },
        StateFile { name: "model.json", path: crate::model_state::model_state_path(vault_path) },
        StateFile { name: "pricing.json", path: crate::prices::prices_path(vault_path) },
        StateFile { name: crate::threads::CATALOG_FILE, path: store_dir.join(crate::threads::CATALOG_FILE) },
        StateFile { name: WORKER_HISTORY_FILE, path: store_dir.join(WORKER_HISTORY_FILE) },
        StateFile { name: "mcp_pins.json", path: store_dir.join("mcp_pins.json") },
        StateFile { name: "eval/latest.json", path: store_dir.join("eval").join("latest.json") },
    ]
}

/// Writes `bytes` to `path` atomically with mode `0600`.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = dir.join(format!(".{name}.pull-{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let result = (|| {
        let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Whether `bytes` is a vault file that keeps its keys in the clear (`cipher = "none"`).
fn vault_is_plaintext(bytes: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|v| v.get("cipher").and_then(|c| c.as_str()).map(|c| c == "none"))
        .unwrap_or(true)
}

/// Keeps the state files in the state History of a homed store.
pub struct StateSync {
    backend: SharedBackend<AexBackend>,
    files: Vec<StateFile>,
    /// Hash of what was last pulled or pushed, per file.
    last: Mutex<BTreeMap<&'static str, [u8; 32]>>,
}

impl StateSync {
    pub fn new(backend: SharedBackend<AexBackend>, files: Vec<StateFile>) -> Self {
        Self { backend, files, last: Mutex::new(BTreeMap::new()) }
    }

    /// Lays the stored files down at their local paths (at start: before the vault, the model
    /// choice and the prices are read). Returns the names written.
    pub fn pull(&self) -> Result<Vec<&'static str>, agd_core::schema::CoreError> {
        let stored = self.backend.inner().lock().unwrap_or_else(|e| e.into_inner()).state_all()?;
        let mut done = Vec::new();
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        for f in &self.files {
            let Some(bytes) = stored.get(f.name) else { continue };
            write_private(&f.path, bytes).map_err(|e| {
                agd_core::schema::CoreError::Backend(format!("writing {}: {e}", f.path.display()))
            })?;
            last.insert(f.name, *blake3::hash(bytes).as_bytes());
            done.push(f.name);
        }
        Ok(done)
    }

    /// Writes the files that changed since the last pull or push into the state History (not yet
    /// acknowledged: the caller flushes). Returns how many were written. A plaintext vault is
    /// refused: only the encrypted vault is ever written to the home.
    pub fn push_changed(&self) -> Result<usize, agd_core::schema::CoreError> {
        let mut pushed = 0;
        for f in &self.files {
            let Ok(bytes) = fs::read(&f.path) else { continue };
            let hash = *blake3::hash(&bytes).as_bytes();
            if self.last.lock().unwrap_or_else(|e| e.into_inner()).get(f.name) == Some(&hash) {
                continue;
            }
            if f.name == "vault.json" && vault_is_plaintext(&bytes) {
                return Err(agd_core::schema::CoreError::Backend(
                    "vault.json keeps keys in the clear; it is not written to the home".into(),
                ));
            }
            self.backend
                .inner()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .state_put(f.name, &bytes)?;
            self.last.lock().unwrap_or_else(|e| e.into_inner()).insert(f.name, hash);
            pushed += 1;
        }
        Ok(pushed)
    }
}

/// One-way import of a local state directory's state files into a homed store (the first
/// move of a mind from a directory to a bucket). Returns the names carried. The vault is carried
/// only if it is encrypted.
pub fn import_state_files(
    local_store_dir: &Path,
    local_vault_path: Option<&Path>,
    into: &AexBackend,
) -> Result<Vec<&'static str>, agd_core::schema::CoreError> {
    let vault = local_vault_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| local_store_dir.join(crate::vault::VAULT_FILE));
    let mut carried = Vec::new();
    for f in state_files(local_store_dir, &vault) {
        let Ok(bytes) = fs::read(&f.path) else { continue };
        if f.name == "vault.json" && vault_is_plaintext(&bytes) {
            return Err(agd_core::schema::CoreError::Backend(
                "the local vault keeps keys in the clear: start the local daemon once with AGD_VAULT_KEY set (it seals the vault), then import".into(),
            ));
        }
        into.state_put(f.name, &bytes)?;
        carried.push(f.name);
    }
    into.flush()?;
    Ok(carried)
}
