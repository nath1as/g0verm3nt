//! Provider credential types (see `docs/specs/PROVIDERS.md`).
//!
//! [`Secret`] carries a provider API key over the wire and through memory without ever being
//! printable: `Debug` and `Display` write `<redacted>`, and the only way to read the text is the
//! explicit [`Secret::expose`].

use std::fmt;

use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

/// Capability string in `Welcome` for the provider credential requests.
pub const CAPABILITY_PROVIDERS: &str = "providers";

/// The provider ids the credential requests accept.
pub const PROVIDER_IDS: [&str; 4] = ["anthropic", "openai", "gemini", "synthetic"];

/// A credential. Serialises as a plain string; never prints its content.
///
/// There is deliberately no `Deref<Target = str>`, no `AsRef<str>`, no `From<Secret> for String`
/// and no `Hash`; `PartialEq` compares in constant time. The buffer is zeroed on drop (best
/// effort: copies the serializer or the socket buffer made are not under this type's control).
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The secret text. Call this only where the text must be used (sending it, validating it,
    /// storing it) and never pass the result to a formatter or a log.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl PartialEq for Secret {
    fn eq(&self, other: &Self) -> bool {
        let (a, b) = (self.0.as_bytes(), other.0.as_bytes());
        // Length is not secret here; the content comparison does not short-circuit.
        if a.len() != b.len() {
            return false;
        }
        let mut diff = 0u8;
        for (x, y) in a.iter().zip(b) {
            diff |= x ^ y;
        }
        diff == 0
    }
}

impl Eq for Secret {}

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// One provider's state in [`crate::Response::ProviderList`]. Never contains any part of a key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderStatus {
    pub id: String,
    pub configured: bool,
    /// Where the key in use comes from: `"vault"`, `"config"` or `"env"`.
    #[serde(default)]
    pub source: Option<String>,
    /// The configured default model, when it belongs to this provider.
    #[serde(default)]
    pub default_model: Option<String>,
}

/// Capability string in `Welcome` for `ListModels` / `SetModel`.
pub const CAPABILITY_MODELS: &str = "models";

/// One model in [`crate::Response::ModelList`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    /// Full form, e.g. `synthetic:hf:zai-org/GLM-5.3`.
    pub spec: String,
    pub provider: String,
    /// Built-in short names for this spec.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// False when the provider has no key.
    pub available: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_default: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Context window in tokens, when the provider's catalogue lists it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u64>,
    /// The provider's list price per million input tokens in USD, when its catalogue lists it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_per_mtok_usd: Option<f64>,
    /// The provider's list price per million output tokens in USD, when listed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_per_mtok_usd: Option<f64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_never_prints_and_roundtrips_as_a_string() {
        let s = Secret::new("sk-test-FAKE-0123456789");
        assert_eq!(format!("{s:?}"), "<redacted>");
        assert_eq!(format!("{s}"), "<redacted>");
        assert_eq!(format!("{:#?}", Some(&s)), "Some(\n    <redacted>,\n)");
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(json, "\"sk-test-FAKE-0123456789\"");
        let back: Secret = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s);
        assert_ne!(back, Secret::new("sk-test-FAKE-012345678X"));
        assert_ne!(back, Secret::new("short"));
    }
}
