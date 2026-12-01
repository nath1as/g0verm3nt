//! The provider key vault (`docs/specs/PROVIDERS.md` section 3.4).
//!
//! [`FileVault`] keeps one file, `vault.json`, in the daemon's state directory (beside the
//! aeXistence store `aex/`, the JSONL `mirror/` and `mcp_pins.json`, never inside the store).
//! The file is `0600`, written atomically (temp file in the same directory, `fsync`, `rename`).
//!
//! Layout:
//!
//! ```json
//! { "version": 1, "cipher": "xchacha20poly1305",
//!   "entries": { "synthetic": { "nonce": "<base64, 24 bytes>", "ct": "<base64>" } } }
//! ```
//!
//! With `cipher = "none"` an entry is `{ "key": "<plaintext>" }` (only allowed in local effector
//! mode, equivalent to `api_key` in `config.toml`). With an encryption key every write re-seals
//! all entries with a fresh random 24-byte nonce each and the provider id as associated data, so
//! an entry copied under another provider id fails authentication. A wrong key or a modified
//! file is an error, never silently an empty vault.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub use agd_proto::Secret;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use chacha20poly1305::aead::{Aead, AeadCore, KeyInit, OsRng, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use zeroize::{Zeroize, Zeroizing};

use crate::config::VaultKeys;

/// Environment variable holding the vault encryption key (32 random bytes, base64).
pub const VAULT_KEY_ENV: &str = "AGD_VAULT_KEY";
/// Name of the vault file inside the state directory.
pub const VAULT_FILE: &str = "vault.json";

const CIPHER_NONE: &str = "none";
const CIPHER_XCHACHA: &str = "xchacha20poly1305";
const NONCE_LEN: usize = 24;

/// Vault failures. Messages name the provider or the file, never a key.
#[derive(Debug, Error)]
pub enum VaultError {
    #[error("vault I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("vault file {path} is not a valid vault: {reason}")]
    Format { path: PathBuf, reason: String },
    #[error(
        "{VAULT_KEY_ENV} must be 32 random bytes encoded as base64 (for example the output of `openssl rand -base64 32`)"
    )]
    BadKey,
    #[error("vault file {path} is encrypted but {VAULT_KEY_ENV} is not set")]
    KeyRequired { path: PathBuf },
    #[error(
        "vault file {path}: the entry for provider `{provider}` could not be decrypted \
         (wrong {VAULT_KEY_ENV}, or the file was modified)"
    )]
    Decrypt { path: PathBuf, provider: String },
    #[error("vault encryption failed for provider `{provider}`")]
    Encrypt { provider: String },
}

/// Where provider keys are persisted.
pub trait Vault: Send + Sync {
    /// Every stored key by provider id. An unreadable, wrongly keyed or tampered vault is an error.
    fn load_all(&self) -> Result<VaultKeys, VaultError>;
    /// Store (or replace) one provider's key.
    fn put(&self, provider: &str, secret: &Secret) -> Result<(), VaultError>;
    /// Remove one provider's key; removing an absent entry is not an error.
    fn remove(&self, provider: &str) -> Result<(), VaultError>;
    /// Whether entries are encrypted at rest.
    fn is_encrypted(&self) -> bool;
}

/// The 32-byte vault encryption key. Zeroed on drop; never printed.
pub struct VaultCipherKey(Zeroizing<[u8; 32]>);

impl VaultCipherKey {
    /// Parse the base64 text of `AGD_VAULT_KEY`.
    pub fn from_base64(text: &str) -> Result<Self, VaultError> {
        let mut bytes = B64.decode(text.trim()).map_err(|_| VaultError::BadKey)?;
        let result = <[u8; 32]>::try_from(bytes.as_slice())
            .map(|arr| Self(Zeroizing::new(arr)))
            .map_err(|_| VaultError::BadKey);
        bytes.zeroize();
        result
    }

    fn cipher(&self) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new(Key::from_slice(&self.0[..]))
    }
}

impl std::fmt::Debug for VaultCipherKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("VaultCipherKey(<redacted>)")
    }
}

// Not `Debug`: plaintext entries hold keys.
#[derive(Serialize, Deserialize)]
struct VaultFileDoc {
    version: u32,
    cipher: String,
    #[serde(default)]
    entries: BTreeMap<String, EntryDoc>,
}

// Not `Debug`-derived: a plaintext entry holds a key.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum EntryDoc {
    Sealed { nonce: String, ct: String },
    Plain { key: String },
}

impl Drop for EntryDoc {
    fn drop(&mut self) {
        if let EntryDoc::Plain { key } = self {
            key.zeroize();
        }
    }
}

/// `vault.json` in the daemon's state directory.
pub struct FileVault {
    path: PathBuf,
    key: Option<VaultCipherKey>,
    /// Serialises read-modify-write cycles.
    io: Mutex<()>,
}

impl std::fmt::Debug for FileVault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileVault")
            .field("path", &self.path)
            .field("encrypted", &self.key.is_some())
            .finish()
    }
}

impl FileVault {
    /// Open the vault at `path`. With `key` entries are sealed; without it they are plaintext.
    /// An existing file is read and checked now, so a wrong key, a tampered file or an encrypted
    /// file with no key fails here (at daemon start) rather than at the first use.
    pub fn open(path: impl Into<PathBuf>, key: Option<VaultCipherKey>) -> Result<Self, VaultError> {
        let vault = Self {
            path: path.into(),
            key,
            io: Mutex::new(()),
        };
        let loaded = vault.load_locked()?;
        // A plaintext file opened with a key is sealed now, so it does not stay readable.
        if vault.key.is_some() && vault.file_cipher()?.as_deref() == Some(CIPHER_NONE) {
            vault.write_all(&loaded)?;
        }
        Ok(vault)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the file exists and holds at least one plaintext entry.
    pub fn holds_plaintext_entries(&self) -> bool {
        self.key.is_none()
            && self
                .read_doc()
                .ok()
                .flatten()
                .is_some_and(|d| !d.entries.is_empty())
    }

    fn io_err(&self, source: std::io::Error) -> VaultError {
        VaultError::Io {
            path: self.path.clone(),
            source,
        }
    }

    fn format_err(&self, reason: impl Into<String>) -> VaultError {
        VaultError::Format {
            path: self.path.clone(),
            reason: reason.into(),
        }
    }

    fn read_doc(&self) -> Result<Option<VaultFileDoc>, VaultError> {
        let mut bytes = match fs::read(&self.path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(self.io_err(e)),
        };
        // serde_json errors can quote input; report only that the file is malformed.
        let parsed = serde_json::from_slice::<VaultFileDoc>(&bytes);
        bytes.zeroize();
        let doc = parsed.map_err(|_| self.format_err("not valid vault JSON"))?;
        if doc.version != 1 {
            return Err(self.format_err(format!("unsupported version {}", doc.version)));
        }
        if doc.cipher != CIPHER_NONE && doc.cipher != CIPHER_XCHACHA {
            return Err(self.format_err(format!("unknown cipher `{}`", doc.cipher)));
        }
        Ok(Some(doc))
    }

    fn file_cipher(&self) -> Result<Option<String>, VaultError> {
        Ok(self.read_doc()?.map(|d| d.cipher))
    }

    fn load_locked(&self) -> Result<VaultKeys, VaultError> {
        let Some(doc) = self.read_doc()? else {
            return Ok(VaultKeys::new());
        };
        let mut out = VaultKeys::new();
        match doc.cipher.as_str() {
            CIPHER_XCHACHA => {
                let key = self.key.as_ref().ok_or_else(|| VaultError::KeyRequired {
                    path: self.path.clone(),
                })?;
                let cipher = key.cipher();
                for (provider, entry) in &doc.entries {
                    let EntryDoc::Sealed { nonce, ct } = entry else {
                        return Err(self.format_err(format!(
                            "entry for provider `{provider}` is plaintext in an encrypted vault"
                        )));
                    };
                    let decrypt_err = || VaultError::Decrypt {
                        path: self.path.clone(),
                        provider: provider.clone(),
                    };
                    let nonce = B64.decode(nonce).map_err(|_| decrypt_err())?;
                    if nonce.len() != NONCE_LEN {
                        return Err(decrypt_err());
                    }
                    let ct = B64.decode(ct).map_err(|_| decrypt_err())?;
                    let plain = cipher
                        .decrypt(
                            XNonce::from_slice(&nonce),
                            Payload {
                                msg: &ct,
                                aad: provider.as_bytes(),
                            },
                        )
                        .map_err(|_| decrypt_err())?;
                    let text = String::from_utf8(plain).map_err(|e| {
                        let mut bytes = e.into_bytes();
                        bytes.zeroize();
                        decrypt_err()
                    })?;
                    out.insert(provider.clone(), Secret::new(text));
                }
            }
            _ => {
                for (provider, entry) in &doc.entries {
                    let EntryDoc::Plain { key } = entry else {
                        return Err(self.format_err(format!(
                            "entry for provider `{provider}` is sealed in a plaintext vault"
                        )));
                    };
                    out.insert(provider.clone(), Secret::new(key.clone()));
                }
            }
        }
        Ok(out)
    }

    fn write_all(&self, keys: &VaultKeys) -> Result<(), VaultError> {
        let mut entries = BTreeMap::new();
        let cipher = self.key.as_ref().map(VaultCipherKey::cipher);
        for (provider, secret) in keys {
            let entry = match &cipher {
                Some(cipher) => {
                    let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
                    let ct = cipher
                        .encrypt(
                            &nonce,
                            Payload {
                                msg: secret.expose().as_bytes(),
                                aad: provider.as_bytes(),
                            },
                        )
                        .map_err(|_| VaultError::Encrypt {
                            provider: provider.clone(),
                        })?;
                    EntryDoc::Sealed {
                        nonce: B64.encode(nonce),
                        ct: B64.encode(ct),
                    }
                }
                None => EntryDoc::Plain {
                    key: secret.expose().to_string(),
                },
            };
            entries.insert(provider.clone(), entry);
        }
        let doc = VaultFileDoc {
            version: 1,
            cipher: if cipher.is_some() { CIPHER_XCHACHA } else { CIPHER_NONE }.to_string(),
            entries,
        };
        let mut bytes = serde_json::to_vec_pretty(&doc).map_err(|_| self.format_err("serialize"))?;
        let result = self.atomic_write(&bytes);
        bytes.zeroize();
        result
    }

    fn atomic_write(&self, bytes: &[u8]) -> Result<(), VaultError> {
        let dir = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(dir).map_err(|e| self.io_err(e))?;
        let tmp = dir.join(format!(".{VAULT_FILE}.tmp-{}", std::process::id()));
        let _ = fs::remove_file(&tmp);
        let write = || -> std::io::Result<()> {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(bytes)?;
            f.sync_all()?;
            fs::rename(&tmp, &self.path)?;
            // Belt and braces: the rename keeps the temp file's mode, but pin it anyway.
            fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600))?;
            fs::File::open(dir)?.sync_all()
        };
        write().map_err(|e| {
            let _ = fs::remove_file(&tmp);
            self.io_err(e)
        })
    }
}

impl Vault for FileVault {
    fn load_all(&self) -> Result<VaultKeys, VaultError> {
        let _guard = self.io.lock().unwrap_or_else(|e| e.into_inner());
        self.load_locked()
    }

    fn put(&self, provider: &str, secret: &Secret) -> Result<(), VaultError> {
        let _guard = self.io.lock().unwrap_or_else(|e| e.into_inner());
        let mut keys = self.load_locked()?;
        keys.insert(provider.to_string(), secret.clone());
        self.write_all(&keys)
    }

    fn remove(&self, provider: &str) -> Result<(), VaultError> {
        let _guard = self.io.lock().unwrap_or_else(|e| e.into_inner());
        let mut keys = self.load_locked()?;
        if keys.remove(provider).is_some() {
            self.write_all(&keys)?;
        }
        Ok(())
    }

    fn is_encrypted(&self) -> bool {
        self.key.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_B64: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    const OTHER_KEY_B64: &str = "HwECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    const SECRET: &str = "sk-FAKE-vault-test-0123456789";

    fn key(b64: &str) -> Option<VaultCipherKey> {
        Some(VaultCipherKey::from_base64(b64).unwrap())
    }

    #[test]
    fn encrypted_vault_roundtrips_and_never_stores_the_key_in_the_clear() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(VAULT_FILE);
        let vault = FileVault::open(&path, key(KEY_B64)).unwrap();
        vault.put("synthetic", &Secret::new(SECRET)).unwrap();
        vault.put("openai", &Secret::new("sk-FAKE-other-key-99999")).unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains(SECRET) && !raw.contains("other-key"), "{raw}");
        assert!(raw.contains("xchacha20poly1305"));
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);

        let reopened = FileVault::open(&path, key(KEY_B64)).unwrap();
        let all = reopened.load_all().unwrap();
        assert_eq!(all["synthetic"].expose(), SECRET);
        assert_eq!(all.len(), 2);
        reopened.remove("openai").unwrap();
        assert_eq!(reopened.load_all().unwrap().len(), 1);
    }

    #[test]
    fn a_fresh_nonce_is_used_for_every_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(VAULT_FILE);
        let vault = FileVault::open(&path, key(KEY_B64)).unwrap();
        vault.put("synthetic", &Secret::new(SECRET)).unwrap();
        let first: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        vault.put("synthetic", &Secret::new(SECRET)).unwrap();
        let second: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_ne!(first["entries"]["synthetic"]["nonce"], second["entries"]["synthetic"]["nonce"]);
        assert_ne!(first["entries"]["synthetic"]["ct"], second["entries"]["synthetic"]["ct"]);
    }

    #[test]
    fn wrong_key_or_tampering_is_an_error_at_open_that_does_not_name_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(VAULT_FILE);
        FileVault::open(&path, key(KEY_B64))
            .unwrap()
            .put("synthetic", &Secret::new(SECRET))
            .unwrap();

        let err = FileVault::open(&path, key(OTHER_KEY_B64)).unwrap_err();
        assert!(matches!(err, VaultError::Decrypt { .. }), "{err}");
        let msg = err.to_string();
        assert!(msg.contains("synthetic") && msg.contains("wrong"), "{msg}");
        assert!(!msg.contains(SECRET) && !msg.contains(KEY_B64) && !msg.contains(OTHER_KEY_B64));

        let err = FileVault::open(&path, None).unwrap_err();
        assert!(matches!(err, VaultError::KeyRequired { .. }), "{err}");

        // Flip one ciphertext byte.
        let mut doc: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let ct = doc["entries"]["synthetic"]["ct"].as_str().unwrap().to_string();
        let mut raw = B64.decode(ct).unwrap();
        raw[0] ^= 1;
        doc["entries"]["synthetic"]["ct"] = B64.encode(raw).into();
        fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        assert!(matches!(
            FileVault::open(&path, key(KEY_B64)).unwrap_err(),
            VaultError::Decrypt { .. }
        ));
    }

    #[test]
    fn the_provider_id_is_authenticated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(VAULT_FILE);
        FileVault::open(&path, key(KEY_B64))
            .unwrap()
            .put("synthetic", &Secret::new(SECRET))
            .unwrap();
        let mut doc: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let entry = doc["entries"]["synthetic"].clone();
        doc["entries"] = serde_json::json!({ "openai": entry });
        fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        assert!(matches!(
            FileVault::open(&path, key(KEY_B64)).unwrap_err(),
            VaultError::Decrypt { provider, .. } if provider == "openai"
        ));
    }

    #[test]
    fn plaintext_vault_is_0600_and_is_sealed_when_a_key_appears() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(VAULT_FILE);
        let vault = FileVault::open(&path, None).unwrap();
        assert!(!vault.is_encrypted());
        vault.put("synthetic", &Secret::new(SECRET)).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(fs::read_to_string(&path).unwrap().contains(SECRET));
        assert!(vault.holds_plaintext_entries());
        drop(vault);

        let sealed = FileVault::open(&path, key(KEY_B64)).unwrap();
        assert!(!fs::read_to_string(&path).unwrap().contains(SECRET));
        assert_eq!(sealed.load_all().unwrap()["synthetic"].expose(), SECRET);
    }

    #[test]
    fn bad_vault_key_values_are_rejected_without_echoing_them() {
        for bad in ["", "not base64!!", "AAEC", &B64.encode([7u8; 31]), &B64.encode([7u8; 33])] {
            let err = VaultCipherKey::from_base64(bad).err().expect("must fail");
            assert!(matches!(err, VaultError::BadKey));
            assert!(!err.to_string().contains(bad) || bad.is_empty());
        }
        assert_eq!(format!("{:?}", VaultCipherKey::from_base64(KEY_B64).unwrap()), "VaultCipherKey(<redacted>)");
    }

    #[test]
    fn a_corrupt_file_is_a_format_error_not_an_empty_vault() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(VAULT_FILE);
        fs::write(&path, b"{ not json").unwrap();
        assert!(matches!(FileVault::open(&path, None).unwrap_err(), VaultError::Format { .. }));
    }
}
