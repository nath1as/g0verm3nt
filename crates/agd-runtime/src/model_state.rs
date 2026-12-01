//! The user's chosen model, kept across daemon restarts (`docs/specs/GOLEM-UX.md` section 4.2).
//!
//! One small file, `model.json`, beside `vault.json`: `{"model": "<full spec>"}`. `0600`,
//! written atomically (temp file in the same directory, `fsync`, `rename`). It holds no secret,
//! but it sits in the same private directory and gets the same care. A missing or unreadable
//! file simply means "no saved choice".

use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Name of the file inside the state directory.
pub const MODEL_STATE_FILE: &str = "model.json";

#[derive(Debug, Serialize, Deserialize)]
struct ModelStateDoc {
    model: String,
}

/// The file that sits beside the vault file `vault_path`.
pub fn model_state_path(vault_path: &Path) -> PathBuf {
    vault_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join(MODEL_STATE_FILE)
}

/// The saved model spec, if the file exists and parses.
pub fn load_model(path: &Path) -> Option<String> {
    let raw = fs::read(path).ok()?;
    let doc: ModelStateDoc = serde_json::from_slice(&raw).ok()?;
    let model = doc.model.trim();
    (!model.is_empty()).then(|| model.to_string())
}

/// Save `model` atomically with mode `0600`.
pub fn save_model(path: &Path, model: &str) -> std::io::Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let bytes = serde_json::to_vec_pretty(&ModelStateDoc { model: model.to_string() })
        .map_err(std::io::Error::other)?;
    let tmp = dir.join(format!(".{MODEL_STATE_FILE}.tmp-{}", std::process::id()));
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

    #[test]
    fn roundtrip_is_private_and_atomic() {
        let dir = tempfile::tempdir().unwrap();
        let path = model_state_path(&dir.path().join("vault.json"));
        assert_eq!(path, dir.path().join("model.json"));
        assert_eq!(load_model(&path), None);
        save_model(&path, "synthetic:syn:small:text").unwrap();
        save_model(&path, "anthropic:claude-haiku-4-5").unwrap();
        assert_eq!(load_model(&path).as_deref(), Some("anthropic:claude-haiku-4-5"));
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let leftovers: Vec<_> = fs::read_dir(dir.path()).unwrap().flatten().collect();
        assert_eq!(leftovers.len(), 1);
        fs::write(&path, b"not json").unwrap();
        assert_eq!(load_model(&path), None);
    }
}
