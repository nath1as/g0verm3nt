//! Offline Ed25519 JWT verification (`AUTH.md` §A7) and constant-time BLAKE3 Bearer API keys.

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::rand::SystemRandom;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::tenant::validate_tenant_id;

pub const DEFAULT_EXPECTED_ISS: &str = "https://xenosynthesis.com";
pub const DEFAULT_EXPECTED_AUD: &str = "agd-gateway";
pub const DEFAULT_LEEWAY_SECS: u64 = 30;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AuthError {
    #[error("missing authorization header")]
    MissingAuth,
    #[error("malformed authorization header")]
    MalformedHeader,
    #[error("malformed JWT")]
    MalformedToken,
    #[error("unsupported JWT algorithm: {0}")]
    UnsupportedAlg(String),
    #[error("unknown or missing key id: {0}")]
    UnknownKid(String),
    #[error("invalid Ed25519 public key length (expected 32 bytes, got {0})")]
    InvalidPublicKey(usize),
    #[error("invalid token signature")]
    InvalidSignature,
    #[error("invalid token issuer")]
    InvalidIssuer,
    #[error("invalid token audience")]
    InvalidAudience,
    #[error("token expired")]
    TokenExpired,
    #[error("invalid subject / tenant id")]
    InvalidSubject,
    #[error("invalid API key")]
    InvalidApiKey,
    #[error("signing failed: {0}")]
    SigningError(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JwtClaims {
    pub iss: String,
    pub aud: String,
    pub sub: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub did: Option<String>,
    pub iat: u64,
    pub exp: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jti: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthContext {
    pub tenant_id: String,
    pub uid: Option<String>,
    pub did: Option<String>,
    pub via_api_key: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JwtHeader {
    alg: String,
    #[serde(default)]
    kid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    typ: Option<String>,
}

/// Offline token verifier checking pinned Ed25519 public keys and hashed Bearer API keys.
#[derive(Debug, Clone)]
pub struct TokenVerifier {
    pub pinned_keys: BTreeMap<String, Vec<u8>>,
    pub expected_iss: String,
    pub expected_aud: String,
    pub leeway_secs: u64,
    api_keys: Vec<([u8; 32], String)>,
}

impl Default for TokenVerifier {
    fn default() -> Self {
        Self::new()
    }
}

impl TokenVerifier {
    pub fn new() -> Self {
        Self {
            pinned_keys: BTreeMap::new(),
            expected_iss: DEFAULT_EXPECTED_ISS.to_string(),
            expected_aud: DEFAULT_EXPECTED_AUD.to_string(),
            leeway_secs: DEFAULT_LEEWAY_SECS,
            api_keys: Vec::new(),
        }
    }

    pub fn with_expected_iss(mut self, iss: impl Into<String>) -> Self {
        self.expected_iss = iss.into();
        self
    }

    pub fn with_expected_aud(mut self, aud: impl Into<String>) -> Self {
        self.expected_aud = aud.into();
        self
    }

    pub fn with_leeway_secs(mut self, leeway_secs: u64) -> Self {
        self.leeway_secs = leeway_secs;
        self
    }

    pub fn add_pinned_key(
        &mut self,
        kid: impl Into<String>,
        pubkey: Vec<u8>,
    ) -> Result<(), AuthError> {
        if pubkey.len() != 32 {
            return Err(AuthError::InvalidPublicKey(pubkey.len()));
        }
        self.pinned_keys.insert(kid.into(), pubkey);
        Ok(())
    }

    pub fn with_pinned_key(
        mut self,
        kid: impl Into<String>,
        pubkey: Vec<u8>,
    ) -> Result<Self, AuthError> {
        self.add_pinned_key(kid, pubkey)?;
        Ok(self)
    }

    /// Registers a raw Bearer API key by storing only its BLAKE3 digest.
    pub fn add_api_key(&mut self, raw_key: &str, tenant_id: impl Into<String>) {
        let digest = *blake3::hash(raw_key.as_bytes()).as_bytes();
        self.api_keys.push((digest, tenant_id.into()));
    }

    /// Registers a pre-hashed 32-byte BLAKE3 API key digest for a tenant.
    pub fn add_hashed_api_key(&mut self, blake3_digest: [u8; 32], tenant_id: impl Into<String>) {
        self.api_keys.push((blake3_digest, tenant_id.into()));
    }

    pub fn verify_jwt(&self, token: &str, now_secs: u64) -> Result<JwtClaims, AuthError> {
        let mut parts = token.split('.');
        let header_b64 = parts.next().ok_or(AuthError::MalformedToken)?;
        let payload_b64 = parts.next().ok_or(AuthError::MalformedToken)?;
        let sig_b64 = parts.next().ok_or(AuthError::MalformedToken)?;
        if parts.next().is_some()
            || header_b64.is_empty()
            || payload_b64.is_empty()
            || sig_b64.is_empty()
        {
            return Err(AuthError::MalformedToken);
        }

        let header_bytes = URL_SAFE_NO_PAD
            .decode(header_b64)
            .map_err(|_| AuthError::MalformedToken)?;
        let header: JwtHeader =
            serde_json::from_slice(&header_bytes).map_err(|_| AuthError::MalformedToken)?;

        if header.alg != "EdDSA" {
            return Err(AuthError::UnsupportedAlg(header.alg));
        }
        let kid = header
            .kid
            .filter(|k| !k.is_empty())
            .ok_or_else(|| AuthError::UnknownKid(String::new()))?;
        let pk = self
            .pinned_keys
            .get(&kid)
            .ok_or_else(|| AuthError::UnknownKid(kid.clone()))?;

        let sig_bytes = URL_SAFE_NO_PAD
            .decode(sig_b64)
            .map_err(|_| AuthError::MalformedToken)?;
        if sig_bytes.len() != 64 {
            return Err(AuthError::InvalidSignature);
        }

        let signing_input = format!("{header_b64}.{payload_b64}");
        UnparsedPublicKey::new(&ED25519, pk)
            .verify(signing_input.as_bytes(), &sig_bytes)
            .map_err(|_| AuthError::InvalidSignature)?;

        let payload_bytes = URL_SAFE_NO_PAD
            .decode(payload_b64)
            .map_err(|_| AuthError::MalformedToken)?;
        let claims: JwtClaims =
            serde_json::from_slice(&payload_bytes).map_err(|_| AuthError::MalformedToken)?;

        if claims.iss != self.expected_iss {
            return Err(AuthError::InvalidIssuer);
        }
        if claims.aud != self.expected_aud {
            return Err(AuthError::InvalidAudience);
        }
        if validate_tenant_id(&claims.sub).is_err() {
            return Err(AuthError::InvalidSubject);
        }
        if claims.exp.saturating_add(self.leeway_secs) < now_secs {
            return Err(AuthError::TokenExpired);
        }

        Ok(claims)
    }

    pub fn verify_bearer(&self, auth_header: &str, now_secs: u64) -> Result<AuthContext, AuthError> {
        let token = parse_bearer_token(auth_header)?;
        if token.split('.').count() == 3 {
            let claims = self.verify_jwt(token, now_secs)?;
            return Ok(AuthContext {
                tenant_id: claims.sub,
                uid: claims.uid,
                did: claims.did,
                via_api_key: false,
            });
        }

        let candidate_digest = *blake3::hash(token.as_bytes()).as_bytes();
        let mut matched_tenant: Option<&str> = None;
        for (stored_digest, tenant_id) in &self.api_keys {
            if ct_eq_32(&candidate_digest, stored_digest) {
                matched_tenant = Some(tenant_id.as_str());
            }
        }
        let tenant_id = matched_tenant.ok_or(AuthError::InvalidApiKey)?;
        if validate_tenant_id(tenant_id).is_err() {
            return Err(AuthError::InvalidSubject);
        }
        Ok(AuthContext {
            tenant_id: tenant_id.to_string(),
            uid: None,
            did: None,
            via_api_key: true,
        })
    }
}

fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= std::hint::black_box(a[i] ^ b[i]);
    }
    diff == 0
}

pub fn parse_bearer_token(auth_header: &str) -> Result<&str, AuthError> {
    let trimmed = auth_header.trim();
    if trimmed.is_empty() {
        return Err(AuthError::MissingAuth);
    }
    let Some((scheme, rest)) = trimmed.split_once(' ') else {
        return Err(AuthError::MalformedHeader);
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return Err(AuthError::MalformedHeader);
    }
    let token = rest.trim();
    if token.is_empty() {
        return Err(AuthError::MalformedHeader);
    }
    Ok(token)
}

/// Generates a fresh Ed25519 keypair, returning `(pkcs8_bytes, raw_32_byte_public_key)`.
pub fn generate_ed25519_keypair_pkcs8() -> Result<(Vec<u8>, Vec<u8>), AuthError> {
    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng)
        .map_err(|e| AuthError::SigningError(format!("keygen failed: {e}")))?;
    let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
        .map_err(|e| AuthError::SigningError(format!("from_pkcs8 failed: {e}")))?;
    Ok((pkcs8.as_ref().to_vec(), kp.public_key().as_ref().to_vec()))
}

/// Signs `JwtClaims` with an Ed25519 PKCS#8 keypair (`alg: "EdDSA"`, `kid`).
pub fn sign_ed25519_jwt(
    pkcs8_bytes: &[u8],
    kid: &str,
    claims: &JwtClaims,
) -> Result<String, AuthError> {
    let kp = Ed25519KeyPair::from_pkcs8(pkcs8_bytes)
        .map_err(|e| AuthError::SigningError(format!("invalid pkcs8 key: {e}")))?;
    let header = JwtHeader {
        alg: "EdDSA".to_string(),
        kid: Some(kid.to_string()),
        typ: Some("JWT".to_string()),
    };
    let header_json = serde_json::to_vec(&header)
        .map_err(|e| AuthError::SigningError(format!("header serialize: {e}")))?;
    let claims_json = serde_json::to_vec(claims)
        .map_err(|e| AuthError::SigningError(format!("claims serialize: {e}")))?;
    let signing_input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header_json),
        URL_SAFE_NO_PAD.encode(claims_json)
    );
    let sig = kp.sign(signing_input.as_bytes());
    Ok(format!(
        "{signing_input}.{}",
        URL_SAFE_NO_PAD.encode(sig.as_ref())
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_claims(exp: u64) -> JwtClaims {
        JwtClaims {
            iss: DEFAULT_EXPECTED_ISS.to_string(),
            aud: DEFAULT_EXPECTED_AUD.to_string(),
            sub: "tenant-alpha".to_string(),
            uid: Some("user-1".to_string()),
            did: Some("device-1".to_string()),
            iat: 1_000,
            exp,
            jti: Some("jti-123".to_string()),
        }
    }

    #[test]
    fn valid_jwt_and_leeway() {
        let (pkcs8, pubkey) = generate_ed25519_keypair_pkcs8().unwrap();
        let verifier = TokenVerifier::new().with_pinned_key("k1", pubkey).unwrap();
        let token = sign_ed25519_jwt(&pkcs8, "k1", &sample_claims(1_300)).unwrap();

        let claims = verifier.verify_jwt(&token, 1_300).unwrap();
        assert_eq!(claims.sub, "tenant-alpha");
        // Within 30s leeway
        assert!(verifier.verify_jwt(&token, 1_330).is_ok());
        // Beyond 30s leeway
        assert_eq!(
            verifier.verify_jwt(&token, 1_331).unwrap_err(),
            AuthError::TokenExpired
        );
    }

    #[test]
    fn rejects_wrong_aud_wrong_iss_tampered_sig_and_unknown_kid() {
        let (pkcs8, pubkey) = generate_ed25519_keypair_pkcs8().unwrap();
        let verifier = TokenVerifier::new().with_pinned_key("k1", pubkey).unwrap();

        let mut wrong_aud = sample_claims(2_000);
        wrong_aud.aud = "other-service".to_string();
        let tok_aud = sign_ed25519_jwt(&pkcs8, "k1", &wrong_aud).unwrap();
        assert_eq!(
            verifier.verify_jwt(&tok_aud, 1_500).unwrap_err(),
            AuthError::InvalidAudience
        );

        let mut wrong_iss = sample_claims(2_000);
        wrong_iss.iss = "https://evil.example".to_string();
        let tok_iss = sign_ed25519_jwt(&pkcs8, "k1", &wrong_iss).unwrap();
        assert_eq!(
            verifier.verify_jwt(&tok_iss, 1_500).unwrap_err(),
            AuthError::InvalidIssuer
        );

        let tok_unknown_kid = sign_ed25519_jwt(&pkcs8, "k2", &sample_claims(2_000)).unwrap();
        assert_eq!(
            verifier.verify_jwt(&tok_unknown_kid, 1_500).unwrap_err(),
            AuthError::UnknownKid("k2".to_string())
        );

        let valid = sign_ed25519_jwt(&pkcs8, "k1", &sample_claims(2_000)).unwrap();
        let mut bytes = valid.into_bytes();
        let last = bytes.len() - 2;
        bytes[last] = if bytes[last] == b'A' { b'B' } else { b'A' };
        let tampered = String::from_utf8(bytes).unwrap();
        assert_eq!(
            verifier.verify_jwt(&tampered, 1_500).unwrap_err(),
            AuthError::InvalidSignature
        );
    }

    #[test]
    fn bearer_supports_jwt_and_blake3_api_key() {
        let (pkcs8, pubkey) = generate_ed25519_keypair_pkcs8().unwrap();
        let mut verifier = TokenVerifier::new().with_pinned_key("k1", pubkey).unwrap();
        verifier.add_api_key("agk_live_secret_token_123", "tenant-ci");

        let jwt = sign_ed25519_jwt(&pkcs8, "k1", &sample_claims(2_000)).unwrap();
        let ctx_jwt = verifier
            .verify_bearer(&format!("Bearer {jwt}"), 1_500)
            .unwrap();
        assert!(!ctx_jwt.via_api_key);
        assert_eq!(ctx_jwt.tenant_id, "tenant-alpha");
        assert_eq!(ctx_jwt.uid.as_deref(), Some("user-1"));

        let ctx_key = verifier
            .verify_bearer("Bearer agk_live_secret_token_123", 1_500)
            .unwrap();
        assert!(ctx_key.via_api_key);
        assert_eq!(ctx_key.tenant_id, "tenant-ci");
        assert!(ctx_key.uid.is_none());

        assert_eq!(
            verifier
                .verify_bearer("Bearer agk_live_wrong_key", 1_500)
                .unwrap_err(),
            AuthError::InvalidApiKey
        );
    }
}
