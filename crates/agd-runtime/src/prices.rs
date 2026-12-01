//! Last known provider list prices, kept across restarts (`docs/specs/AGATHO-METRICS.md`).
//!
//! One small file, `pricing.json`, beside `vault.json`: per provider, the time its catalogue was
//! fetched and, for each model, the list prices and context length it carried. `0600`, written
//! atomically (temp file in the same directory, `fsync`, `rename`). It holds numbers and model
//! ids only: never a key, never a response body. A missing or unreadable file means "no saved
//! prices".

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use agd_providers::catalogue::CatalogueModel;
use serde::{Deserialize, Serialize};

/// Name of the file inside the state directory.
pub const PRICES_FILE: &str = "pricing.json";

/// Most models kept per provider.
const MAX_MODELS: usize = 1000;

/// The prices fetched from one provider.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProviderPrices {
    /// When the catalogue was fetched, Unix milliseconds.
    pub fetched_ms: u64,
    pub models: Vec<CatalogueModel>,
}

/// The whole file.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PriceFile {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderPrices>,
}

impl PriceFile {
    /// Replace `provider`'s prices with what its catalogue just said (only entries that carry a
    /// price or a context length are kept).
    pub fn set_provider(&mut self, provider: &str, fetched_ms: u64, models: &[CatalogueModel]) {
        self.version = 1;
        let kept: Vec<CatalogueModel> = models
            .iter()
            .filter(|m| m.price.is_some() || m.context_length.is_some())
            .take(MAX_MODELS)
            .cloned()
            .collect();
        self.providers
            .insert(provider.to_string(), ProviderPrices { fetched_ms, models: kept });
    }

    pub fn model(&self, provider: &str, id: &str) -> Option<&CatalogueModel> {
        self.providers.get(provider)?.models.iter().find(|m| m.id == id)
    }
}

/// The file that sits beside the vault file `vault_path`.
pub fn prices_path(vault_path: &Path) -> PathBuf {
    vault_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join(PRICES_FILE)
}

/// The saved prices; empty when the file is missing or does not parse.
pub fn load_prices(path: &Path) -> PriceFile {
    fs::read(path)
        .ok()
        .and_then(|raw| serde_json::from_slice::<PriceFile>(&raw).ok())
        .unwrap_or_default()
}

/// Save `file` atomically with mode `0600`.
pub fn save_prices(path: &Path, file: &PriceFile) -> std::io::Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let bytes = serde_json::to_vec_pretty(file).map_err(std::io::Error::other)?;
    let tmp = dir.join(format!(".{PRICES_FILE}.tmp-{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let write = || -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        fs::File::open(dir)?.sync_all()
    };
    write().inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_providers::catalogue::CataloguePrice;

    #[test]
    fn roundtrip_is_private_atomic_and_tolerates_a_bad_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = prices_path(&dir.path().join("vault.json"));
        assert_eq!(path, dir.path().join("pricing.json"));
        assert_eq!(load_prices(&path), PriceFile::default());

        let mut file = PriceFile::default();
        file.set_provider(
            "synthetic",
            1_790_000_000_000,
            &[
                CatalogueModel {
                    id: "syn:small:text".into(),
                    price: Some(CataloguePrice { input: 0.1, output: 0.5, cache_read: Some(0.02), cache_write: Some(0.0) }),
                    context_length: Some(196_608),
                },
                CatalogueModel { id: "bare".into(), price: None, context_length: None },
            ],
        );
        save_prices(&path, &file).unwrap();
        save_prices(&path, &file).unwrap();
        assert_eq!(load_prices(&path), file);
        assert_eq!(file.providers["synthetic"].models.len(), 1, "an entry without numbers is not kept");
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read_dir(dir.path()).unwrap().flatten().count(), 1, "no temp file left");
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("fetched_ms") && text.contains("syn:small:text"));

        fs::write(&path, b"not json").unwrap();
        assert_eq!(load_prices(&path), PriceFile::default());
    }
}
