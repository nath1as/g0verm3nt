//! `secrets.toml`: named values the mind can use but never see, and the output scrubber.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::config::ConfigError;
use crate::util::{atomic_write_private, hex, percent_encode};

/// Secrets shorter than this are refused: scrubbing them would mangle ordinary output.
pub const MIN_SECRET_LEN: usize = 4;

/// A secret value. Debug and Display redact it; the memory is zeroed on drop. The only way to
/// read it is [`SecretValue::expose`], used for injection and scrubbing.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretValue(Vec<u8>);

impl SecretValue {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into().into_bytes())
    }

    /// The value. Never log or send this.
    pub fn expose(&self) -> &str {
        std::str::from_utf8(&self.0).unwrap_or("")
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretValue(***)")
    }
}

impl fmt::Display for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

impl Drop for SecretValue {
    fn drop(&mut self) {
        zero(&mut self.0);
    }
}

fn zero(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: `b` is a valid, aligned, exclusive reference; a volatile write keeps the
        // compiler from removing the zeroing as a dead store.
        #[allow(unsafe_code)]
        unsafe {
            std::ptr::write_volatile(b, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// What `/secret list` shows: a name and a description, never the value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretInfo {
    pub name: String,
    pub description: String,
    pub provider: Option<String>,
}

#[derive(Debug, Clone)]
struct Secret {
    value: SecretValue,
    description: String,
    provider: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSecret {
    value: String,
    #[serde(default)]
    description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawFile {
    /// Kept as is for a later feature (stored logins); never interpreted here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    logins: Option<toml::Table>,
    #[serde(default)]
    secrets: BTreeMap<String, RawSecret>,
}

/// A valid secret name: an environment-variable name.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The secrets file in memory.
#[derive(Clone, Default)]
pub struct SecretStore {
    path: Option<PathBuf>,
    secrets: BTreeMap<String, Secret>,
    logins: Option<toml::Table>,
}

impl fmt::Debug for SecretStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretStore")
            .field("names", &self.secrets.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl SecretStore {
    /// An empty store that is never written to disk.
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Reads `path`. A missing file is an empty store; an invalid one is an error.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let raw = match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str::<RawFile>(&text).map_err(|e| {
                ConfigError(format!("{}: {}", path.display(), redact_toml_error(&e)))
            })?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => RawFile::default(),
            Err(e) => return Err(ConfigError(format!("{}: {e}", path.display()))),
        };
        let mut secrets = BTreeMap::new();
        for (name, s) in raw.secrets {
            if !valid_name(&name) || s.value.len() < MIN_SECRET_LEN {
                return Err(ConfigError(format!(
                    "{}: invalid secret '{name}'",
                    path.display()
                )));
            }
            secrets.insert(
                name,
                Secret {
                    value: SecretValue::new(s.value),
                    description: s.description,
                    provider: s.provider,
                },
            );
        }
        Ok(Self {
            path: Some(path.to_path_buf()),
            secrets,
            logins: raw.logins,
        })
    }

    fn save(&self) -> Result<(), ConfigError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let raw = RawFile {
            logins: self.logins.clone(),
            secrets: self
                .secrets
                .iter()
                .map(|(name, s)| {
                    (
                        name.clone(),
                        RawSecret {
                            value: s.value.expose().to_string(),
                            description: s.description.clone(),
                            provider: s.provider.clone(),
                        },
                    )
                })
                .collect(),
        };
        let mut text = toml::to_string_pretty(&raw).map_err(|e| ConfigError(e.to_string()))?;
        let result = atomic_write_private(path, text.as_bytes())
            .map_err(|e| ConfigError(format!("{}: {e}", path.display())));
        // `text` holds secret values: zero it before it is freed.
        // SAFETY: all-NUL bytes are valid UTF-8, so the String stays valid.
        #[allow(unsafe_code)]
        unsafe {
            zero(text.as_bytes_mut());
        }
        drop(raw);
        result
    }

    /// Adds or replaces a secret and writes the file.
    pub fn add(
        &mut self,
        name: &str,
        value: &str,
        description: &str,
        provider: Option<&str>,
    ) -> Result<(), ConfigError> {
        if !valid_name(name) {
            return Err(ConfigError(format!(
                "'{name}' is not a valid secret name (letters, digits and _; not starting with a digit)"
            )));
        }
        if value.len() < MIN_SECRET_LEN {
            return Err(ConfigError(format!(
                "a secret must be at least {MIN_SECRET_LEN} bytes: shorter values cannot be scrubbed from output safely"
            )));
        }
        if value.contains('\0') {
            return Err(ConfigError("a secret cannot contain NUL".into()));
        }
        let previous = self.secrets.insert(
            name.to_string(),
            Secret {
                value: SecretValue::new(value),
                description: description.to_string(),
                provider: provider.map(str::to_string),
            },
        );
        if let Err(e) = self.save() {
            match previous {
                Some(p) => self.secrets.insert(name.to_string(), p),
                None => self.secrets.remove(name),
            };
            return Err(e);
        }
        Ok(())
    }

    /// Removes a secret and writes the file; `Ok(false)` when it did not exist.
    pub fn remove(&mut self, name: &str) -> Result<bool, ConfigError> {
        let Some(previous) = self.secrets.remove(name) else {
            return Ok(false);
        };
        if let Err(e) = self.save() {
            self.secrets.insert(name.to_string(), previous);
            return Err(e);
        }
        Ok(true)
    }

    pub fn has(&self, name: &str) -> bool {
        self.secrets.contains_key(name)
    }

    /// Names and descriptions only.
    pub fn list(&self) -> Vec<SecretInfo> {
        self.secrets
            .iter()
            .map(|(name, s)| SecretInfo {
                name: name.clone(),
                description: s.description.clone(),
                provider: s.provider.clone(),
            })
            .collect()
    }

    /// The value of `name`, for injection into a command's environment only.
    pub fn value(&self, name: &str) -> Option<&SecretValue> {
        self.secrets.get(name).map(|s| &s.value)
    }

    /// The first secret marked `provider = "<id>"` (by name order): that provider's key for a
    /// local daemon.
    pub fn provider_key(&self, provider: &str) -> Option<&SecretValue> {
        self.secrets
            .values()
            .find(|s| s.provider.as_deref() == Some(provider))
            .map(|s| &s.value)
    }

    /// The `logins` table preserved from the file (not interpreted).
    pub fn logins(&self) -> Option<&toml::Table> {
        self.logins.as_ref()
    }

    /// The environment for an allowed command: `(NAME, value)` for each name in `names` that
    /// exists. The caller passes the values to the child process and nowhere else.
    pub fn injection(&self, names: &[String]) -> Vec<(String, SecretValue)> {
        names
            .iter()
            .filter_map(|n| self.value(n).map(|v| (n.clone(), v.clone())))
            .collect()
    }

    /// A scrubber for every value in the store.
    pub fn scrubber(&self) -> Scrubber {
        Scrubber::new(self.secrets.values().map(|s| s.value.expose()))
    }
}

/// toml errors can quote the offending line; a secrets file line holds a value.
fn redact_toml_error(e: &toml::de::Error) -> String {
    match e.span() {
        Some(_) => format!("invalid TOML: {}", e.message()),
        None => e.message().to_string(),
    }
}

// ============================================================================
// Scrubber
// ============================================================================

const REDACTED: &[u8] = b"[REDACTED]";
const B64_STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64_URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn base64(bytes: &[u8], alphabet: &[u8; 64], pad: bool) -> String {
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        out.push(alphabet[(n >> 18) as usize & 63] as char);
        out.push(alphabet[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(alphabet[(n >> 6) as usize & 63] as char);
        } else if pad {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(alphabet[n as usize & 63] as char);
        } else if pad {
            out.push('=');
        }
    }
    out
}

/// Every form of `value` the scrubber looks for.
fn variants(value: &str) -> Vec<Vec<u8>> {
    let bytes = value.as_bytes();
    let mut out: Vec<String> = vec![value.to_string()];
    for alphabet in [B64_STD, B64_URL] {
        out.push(base64(bytes, alphabet, true));
        out.push(base64(bytes, alphabet, false));
        // The value embedded in larger base64 text lands on any of three alignments: keep the
        // characters that depend on the value only.
        for k in 1..3usize {
            let mut padded = vec![0u8; k];
            padded.extend_from_slice(bytes);
            let enc = base64(&padded, alphabet, false);
            let start = (k * 8).div_ceil(6);
            let end = padded.len() * 8 / 6;
            if end > start + 5 {
                out.push(enc[start..end].to_string());
            }
        }
    }
    out.push(hex(bytes, false));
    out.push(hex(bytes, true));
    out.push(percent_encode(bytes, true));
    out.push(percent_encode(bytes, false));
    out.sort();
    out.dedup();
    out.into_iter()
        .filter(|v| v.len() >= MIN_SECRET_LEN)
        .map(String::into_bytes)
        .collect()
}

/// Replaces every stored secret value, and its common encodings (base64 standard and URL-safe,
/// padded and unpadded, at the three byte alignments; hex in both cases; percent-encoding in
/// both cases), with `[REDACTED]`.
///
/// Scrubbing complete output is [`Scrubber::scrub`]. For streamed output use
/// [`Scrubber::stream`]: it holds back the last `max_len - 1` bytes so a value split across
/// chunks is still found. The command runner in this crate scrubs complete output.
#[derive(Clone, Default)]
pub struct Scrubber {
    patterns: Arc<Vec<Vec<u8>>>,
}

impl fmt::Debug for Scrubber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Scrubber({} patterns)", self.patterns.len())
    }
}

impl Scrubber {
    pub fn new<'a>(values: impl IntoIterator<Item = &'a str>) -> Self {
        let mut patterns: Vec<Vec<u8>> = values
            .into_iter()
            .filter(|v| v.len() >= MIN_SECRET_LEN)
            .flat_map(variants)
            .collect();
        patterns.sort();
        patterns.dedup();
        // Longest first so a longer encoding wins over a shorter one it contains.
        patterns.sort_by_key(|p| std::cmp::Reverse(p.len()));
        Self {
            patterns: Arc::new(patterns),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    fn max_len(&self) -> usize {
        self.patterns.first().map_or(0, Vec::len)
    }

    /// Scrubs a complete byte string.
    pub fn scrub_bytes(&self, input: &[u8]) -> Vec<u8> {
        if self.patterns.is_empty() {
            return input.to_vec();
        }
        let mut out = Vec::with_capacity(input.len());
        let mut i = 0;
        'outer: while i < input.len() {
            for p in self.patterns.iter() {
                if input[i..].starts_with(p) {
                    out.extend_from_slice(REDACTED);
                    i += p.len();
                    continue 'outer;
                }
            }
            out.push(input[i]);
            i += 1;
        }
        out
    }

    /// Removes a trailing fragment of `input` that is a prefix (4 bytes or more) of a secret
    /// value or of one of its encodings. For output that a size cap cut short: the cut may have
    /// fallen inside a value, which [`Scrubber::scrub_bytes`] cannot recognise any more.
    pub fn trim_partial_tail(&self, input: &[u8]) -> Vec<u8> {
        let mut cut = 0usize;
        for p in self.patterns.iter() {
            let longest = p.len().saturating_sub(1).min(input.len());
            for k in (4..=longest).rev() {
                if k <= cut {
                    break;
                }
                if input.ends_with(&p[..k]) {
                    cut = k;
                    break;
                }
            }
        }
        input[..input.len() - cut].to_vec()
    }

    /// Scrubs complete text.
    pub fn scrub(&self, text: &str) -> String {
        String::from_utf8_lossy(&self.scrub_bytes(text.as_bytes())).into_owned()
    }

    /// A streaming scrubber for chunked output.
    pub fn stream(&self) -> StreamScrubber {
        StreamScrubber {
            scrubber: self.clone(),
            carry: Vec::new(),
        }
    }
}

/// See [`Scrubber::stream`]. Call [`StreamScrubber::push`] per chunk and
/// [`StreamScrubber::finish`] at the end; concatenating the results equals scrubbing the whole
/// output at once.
pub struct StreamScrubber {
    scrubber: Scrubber,
    carry: Vec<u8>,
}

impl StreamScrubber {
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.carry.extend_from_slice(chunk);
        let hold = self.scrubber.max_len().saturating_sub(1);
        if self.carry.len() <= hold {
            return Vec::new();
        }
        // Positions before `cut` have at least `max_len` bytes after them, so any value that
        // starts there is fully in the buffer and is found; the held tail waits for more data.
        let cut = self.carry.len() - hold;
        let mut released = Vec::new();
        let mut i = 0;
        'outer: while i < cut {
            for p in self.scrubber.patterns.iter() {
                if self.carry[i..].starts_with(p) {
                    released.extend_from_slice(REDACTED);
                    i += p.len();
                    continue 'outer;
                }
            }
            released.push(self.carry[i]);
            i += 1;
        }
        self.carry.drain(..i);
        released
    }

    pub fn finish(&mut self) -> Vec<u8> {
        let rest = std::mem::take(&mut self.carry);
        self.scrubber.scrub_bytes(&rest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zeroing_clears_every_byte_and_drop_uses_it() {
        let mut v = SecretValue::new("zeroize-me-please-1234567890");
        zero(&mut v.0);
        assert!(v.0.iter().all(|b| *b == 0));
        assert_eq!(v.len(), 28);
        // `Drop for SecretValue` is `zero(&mut self.0)`: the same function.
    }
}
