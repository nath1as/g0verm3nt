//! Provider keys at runtime (`docs/specs/PROVIDERS.md` section 3).
//!
//! [`ProviderManager`] answers `ProviderList`, `ProviderSetCredential` and `ProviderClear`:
//! it validates a key with one request to the provider, stores it in the [`Vault`], and swaps
//! that provider's endpoint and aliases in the shared [`ModelRouter`] without a restart.
//!
//! Nothing here prints, logs or returns a key. Failures carry a code and a message that names
//! the provider only.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use agd_core::redact::SecretRedactor;
use agd_core::resolve::{PromptPlan, RebaseTrigger, SystemBlock};
use agd_core::schema::{ContentBlock, MessageRole, ModelId, ProviderId, TaintLevel};
use agd_core::wire::WireMessage;
use agd_providers::{GenerateOptions, ModelRouter, ProviderError};
use agd_proto::{PROVIDER_IDS, ProviderStatus, Secret};

use crate::config::{AgdConfig, VaultKeys};
use crate::vault::Vault;

/// Shortest key accepted.
pub const MIN_KEY_LEN: usize = 8;
/// Longest key accepted (a sanity bound, well above any real key).
pub const MAX_KEY_LEN: usize = 4096;

/// A refused provider request: `code` is the wire `Error.code`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderFailure {
    pub code: &'static str,
    pub message: String,
}

impl ProviderFailure {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// What a successful `set` or `clear` changed, for the daemon to publish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderChange {
    pub provider: String,
}

/// Why vault-backed storage is not available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultUnavailable {
    /// `effector = "client"` and no `AGD_VAULT_KEY`: a hosted tenant's disk must not hold keys
    /// in the clear.
    ClientModeWithoutKey,
}

/// The model each provider is validated against: its cheapest known model, one short generation.
///
/// The HTTP transport can only POST a streamed request (no GET, so no models-list call), so a
/// key is validated by a generation capped at one output token (OpenAI's Responses API refuses
/// fewer than 16, so 16 there).
pub fn validation_model(provider: &str) -> Option<(ModelId, u32)> {
    Some(match provider {
        "anthropic" => (ModelId::new(ProviderId::Anthropic, "claude-haiku-4-5"), 1),
        "openai" => (ModelId::new(ProviderId::OpenAi, "gpt-4o"), 16),
        "gemini" => (ModelId::new(ProviderId::Gemini, "gemini-2.5-flash-lite"), 1),
        "synthetic" => (ModelId::new(ProviderId::Synthetic, "syn:small:text"), 1),
        _ => return None,
    })
}

/// Check a key's shape: trimmed, 8..=4096 characters, no whitespace or control characters.
pub fn check_key_shape(key: &str) -> Result<(), ProviderFailure> {
    let n = key.chars().count();
    if n == 0 {
        return Err(ProviderFailure::new("invalid_request", "the key is empty"));
    }
    if n < MIN_KEY_LEN {
        return Err(ProviderFailure::new(
            "invalid_request",
            format!("the key is shorter than {MIN_KEY_LEN} characters"),
        ));
    }
    if n > MAX_KEY_LEN {
        return Err(ProviderFailure::new("invalid_request", "the key is too long"));
    }
    if key.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(ProviderFailure::new(
            "invalid_request",
            "the key contains whitespace or control characters",
        ));
    }
    Ok(())
}

/// Whether a provider's HTTP rejection is a definite authentication failure.
fn is_auth_failure(status: u16, body: &str) -> bool {
    if status == 401 || status == 403 {
        return true;
    }
    // Gemini answers a bad key with 400 and an error that says so.
    status == 400 && {
        let lower = body.to_ascii_lowercase();
        ["api key not valid", "api_key_invalid", "invalid api key", "incorrect api key"]
            .iter()
            .any(|needle| lower.contains(needle))
    }
}

/// Maps a failed validation request to the wire error. Never includes the provider's response
/// body (some providers echo the key in it).
fn classify_validation_error(provider: &str, err: &ProviderError) -> ProviderFailure {
    match err {
        ProviderError::HttpStatus { status, body } if is_auth_failure(*status, body) => {
            ProviderFailure::new(
                "invalid_credential",
                format!("{provider} rejected the key (HTTP {status})"),
            )
        }
        ProviderError::HttpStatus { status, .. } => ProviderFailure::new(
            "provider_unreachable",
            format!("{provider} answered with HTTP {status}; the key was not stored"),
        ),
        ProviderError::Transport(_) => ProviderFailure::new(
            "provider_unreachable",
            format!("could not reach {provider}; the key was not stored"),
        ),
        _ => ProviderFailure::new(
            "provider_unreachable",
            format!("{provider} gave an unusable answer; the key was not stored"),
        ),
    }
}

/// Provider credential state for one daemon.
pub struct ProviderManager {
    config: AgdConfig,
    router: Arc<ModelRouter>,
    redactor: SecretRedactor,
    vault: Option<Arc<dyn Vault>>,
    unavailable: Option<VaultUnavailable>,
    /// The vault's contents, mirrored in memory.
    keys: Mutex<VaultKeys>,
    /// Serialises `set` and `clear` (a validation request is awaited while holding it).
    op: tokio::sync::Mutex<()>,
    plaintext_warned: AtomicBool,
    validation_timeout: Duration,
}

impl std::fmt::Debug for ProviderManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderManager")
            .field("vault", &self.vault.is_some())
            .finish_non_exhaustive()
    }
}

impl ProviderManager {
    /// `loaded` is what `vault.load_all()` returned at start; `unavailable` says why `vault` is
    /// `None` when it is.
    pub fn new(
        config: AgdConfig,
        router: Arc<ModelRouter>,
        redactor: SecretRedactor,
        vault: Option<Arc<dyn Vault>>,
        unavailable: Option<VaultUnavailable>,
        loaded: VaultKeys,
    ) -> Self {
        Self {
            config,
            router,
            redactor,
            vault,
            unavailable,
            keys: Mutex::new(loaded),
            op: tokio::sync::Mutex::new(()),
            plaintext_warned: AtomicBool::new(false),
            validation_timeout: Duration::from_secs(30),
        }
    }

    /// Test hook: bound the validation request.
    pub fn with_validation_timeout(mut self, timeout: Duration) -> Self {
        self.validation_timeout = timeout;
        self
    }

    fn keys_snapshot(&self) -> VaultKeys {
        self.keys.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Every provider with its state.
    pub fn list(&self) -> Vec<ProviderStatus> {
        let keys = self.keys_snapshot();
        PROVIDER_IDS
            .iter()
            .map(|id| {
                let key = self.config.provider_key(id, &keys);
                ProviderStatus {
                    id: (*id).to_string(),
                    configured: key.is_some(),
                    source: key.map(|(_, source)| source.to_string()),
                    default_model: self.config.provider_default_model(id),
                }
            })
            .collect()
    }

    fn check_provider(provider: &str) -> Result<(), ProviderFailure> {
        if PROVIDER_IDS.contains(&provider) {
            Ok(())
        } else {
            Err(ProviderFailure::new(
                "invalid_request",
                format!("unknown provider `{}` (known: {})", printable(provider), PROVIDER_IDS.join(", ")),
            ))
        }
    }

    /// Validate `secret` against `provider`, store it and switch the router over to it.
    pub async fn set(&self, provider: &str, secret: &Secret) -> Result<ProviderChange, ProviderFailure> {
        // 1. Shape. The trimmed value is registered with the redactor before anything can fail.
        let trimmed = secret.expose().trim();
        // 2. Register before validation or storage, so the key can never be written out even
        //    if a later step fails.
        self.redactor.add_secret(trimmed);
        Self::check_provider(provider)?;
        check_key_shape(trimmed)?;
        let key = Secret::new(trimmed);

        let Some(vault) = self.vault.clone() else {
            return Err(match self.unavailable {
                Some(VaultUnavailable::ClientModeWithoutKey) => ProviderFailure::new(
                    "vault_unavailable",
                    "this daemon runs in client-effector mode and has no vault encryption key; \
                     set AGD_VAULT_KEY (32 random bytes, base64) to store provider keys",
                ),
                None => ProviderFailure::new("vault_unavailable", "no vault is configured"),
            });
        };

        let _op = self.op.lock().await;

        // 3. Validate with one request to the provider.
        let (profile, aliases) = self
            .config
            .provider_endpoint(provider, key.expose().to_string())
            .ok_or_else(|| ProviderFailure::new("invalid_request", "unknown provider"))?;
        self.validate(provider, &profile).await?;

        // 4. Store.
        vault.put(provider, &key).map_err(|e| {
            // VaultError messages never contain a key.
            ProviderFailure::new("vault_error", format!("could not store the key for {provider}: {e}"))
        })?;
        if !vault.is_encrypted() && !self.plaintext_warned.swap(true, Ordering::AcqRel) {
            eprintln!(
                "agd: warning: provider keys are stored unencrypted in vault.json (mode 0600); \
                 set AGD_VAULT_KEY to encrypt them"
            );
        }
        self.keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(provider.to_string(), key);

        // 5. Swap the endpoint and its aliases (atomic; calls in flight finish on the old one).
        self.router.replace_provider(profile, aliases);
        Ok(ProviderChange {
            provider: provider.to_string(),
        })
    }

    /// Remove `provider`'s vault entry. The provider stays configured when `config.toml` or the
    /// environment still supplies a key.
    pub async fn clear(&self, provider: &str) -> Result<ProviderChange, ProviderFailure> {
        Self::check_provider(provider)?;
        let _op = self.op.lock().await;
        if let Some(vault) = &self.vault {
            vault.remove(provider).map_err(|e| {
                ProviderFailure::new("vault_error", format!("could not update the vault for {provider}: {e}"))
            })?;
        }
        self.keys.lock().unwrap_or_else(|e| e.into_inner()).remove(provider);
        match self
            .config
            .config_or_env_key(provider)
            .and_then(|(key, _)| self.config.provider_endpoint(provider, key))
        {
            Some((profile, aliases)) => self.router.replace_provider(profile, aliases),
            None => self.router.remove_provider(provider),
        }
        Ok(ProviderChange {
            provider: provider.to_string(),
        })
    }

    async fn validate(
        &self,
        provider: &str,
        profile: &agd_providers::EndpointProfile,
    ) -> Result<(), ProviderFailure> {
        let Some((model, max_tokens)) = validation_model(provider) else {
            return Err(ProviderFailure::new("invalid_request", "unknown provider"));
        };
        let plan = PromptPlan {
            tools: Vec::new(),
            system_blocks: vec![SystemBlock {
                text: "Reply with one word.".to_string(),
                cache_breakpoint: None,
            }],
            messages: vec![WireMessage::new(
                MessageRole::User,
                vec![ContentBlock::Text {
                    text: "ping".to_string(),
                }],
            )],
            estimated_tokens: 0,
            effective_taint: TaintLevel::TrustedUser,
            rebase_trigger: RebaseTrigger::None,
            manifest: String::new(),
            bp1_active: false,
            bp2_active: false,
            bp3_message_index: None,
        };
        let opts = GenerateOptions {
            max_output_tokens: max_tokens,
            timeout_ms: u64::try_from(self.validation_timeout.as_millis()).unwrap_or(30_000),
            ..GenerateOptions::default()
        };
        let mut on_event = |_| {};
        let call = profile.dialect.generate(
            self.router.transport().as_ref(),
            &model.model,
            &plan,
            &opts,
            &mut on_event,
        );
        match tokio::time::timeout(self.validation_timeout, call).await {
            Err(_) => Err(ProviderFailure::new(
                "provider_unreachable",
                format!("{provider} did not answer in time; the key was not stored"),
            )),
            Ok(Err(err)) => Err(classify_validation_error(provider, &err)),
            Ok(Ok(_)) => Ok(()),
        }
    }
}

/// A provider id as echoed in an error: short and without control characters.
fn printable(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(32).collect()
}
