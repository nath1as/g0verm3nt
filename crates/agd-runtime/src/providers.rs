//! Provider keys at runtime (`docs/specs/PROVIDERS.md` section 3).
//!
//! [`ProviderManager`] answers `ProviderList`, `ProviderSetCredential` and `ProviderClear`:
//! it validates a key with one request to the provider, stores it in the [`Vault`], and swaps
//! that provider's endpoint and aliases in the shared [`ModelRouter`] without a restart.
//!
//! Nothing here prints, logs or returns a key. Failures carry a code and a message that names
//! the provider only.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agd_core::redact::SecretRedactor;
use agd_core::resolve::{PromptPlan, RebaseTrigger, SystemBlock};
use agd_core::schema::{ContentBlock, MessageRole, ModelId, ProviderId, TaintLevel};
use agd_core::wire::WireMessage;
use agd_core::pricing::{ModelPricing, ProviderCacheSpec, price_source_live};
use agd_providers::catalogue::{CatalogueModel, catalogue_request, fetch_catalogue};
use agd_providers::router::{CallOutcome, CallerRole};
use agd_providers::{GenerateOptions, ModelRouter, ProviderError};
use agd_proto::{ModelInfo, PROVIDER_IDS, ProviderStatus, Secret};

use crate::config::{AgdConfig, VaultKeys, canonical_spec, parse_model_spec};
use crate::prices::{PriceFile, load_prices, save_prices};
use crate::vault::Vault;

/// Shortest key accepted.
pub const MIN_KEY_LEN: usize = 8;
/// Longest key accepted (a sanity bound, well above any real key).
pub const MAX_KEY_LEN: usize = 4096;

/// How long a fetched model catalogue is reused.
pub const CATALOGUE_TTL: Duration = Duration::from_secs(600);
/// Longest wait for a provider's model listing.
pub const CATALOGUE_TIMEOUT: Duration = Duration::from_secs(5);
/// `ModelInfo.note` on a provider's first model when its live catalogue could not be fetched.
pub const CATALOGUE_UNAVAILABLE_NOTE: &str = "live catalogue unavailable; showing built-in models";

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
    /// Provider keys from the secrets file (local daemon only), below the vault and above
    /// `config.toml` and the environment.
    file_keys: Mutex<VaultKeys>,
    /// Serialises `set` and `clear` (a validation request is awaited while holding it).
    op: tokio::sync::Mutex<()>,
    plaintext_warned: AtomicBool,
    validation_timeout: Duration,
    /// Live model catalogues by provider id, with the time they were fetched.
    catalogues: Mutex<HashMap<String, (Instant, Vec<CatalogueModel>)>>,
    /// Bumped whenever a key changes, so a fetch that started before the change is not cached.
    catalogue_epoch: AtomicU64,
    catalogue_ttl: Duration,
    catalogue_timeout: Duration,
    /// Where the last known list prices are kept (`pricing.json`), and their in-memory mirror.
    prices_path: Option<std::path::PathBuf>,
    price_file: Mutex<PriceFile>,
    /// Wakes the background price refresh early (a key was set).
    price_wake: Arc<tokio::sync::Notify>,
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
            file_keys: Mutex::new(VaultKeys::new()),
            op: tokio::sync::Mutex::new(()),
            plaintext_warned: AtomicBool::new(false),
            validation_timeout: Duration::from_secs(30),
            catalogues: Mutex::new(HashMap::new()),
            catalogue_epoch: AtomicU64::new(0),
            catalogue_ttl: CATALOGUE_TTL,
            catalogue_timeout: CATALOGUE_TIMEOUT,
            prices_path: None,
            price_file: Mutex::new(PriceFile::default()),
            price_wake: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Keep the last known list prices in `path` (`pricing.json`) and apply what the file holds
    /// to the cost ledger right now, so prices are known at start and offline.
    pub fn with_prices_path(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        let path = path.into();
        let file = load_prices(&path);
        for (provider, prices) in &file.providers {
            self.apply_prices(provider, &prices.models, prices.fetched_ms);
        }
        *self.price_file.lock().unwrap_or_else(|e| e.into_inner()) = file;
        self.prices_path = Some(path);
        self
    }

    /// Put the list prices of `models` (one provider's catalogue, fetched at `fetched_ms`) into
    /// the cost ledger, under the id each model has in the router. An alias resolves to the same
    /// id, so it is priced too; the `syn:*` ids the Synthetic catalogue lists are entries of
    /// their own.
    fn apply_prices(&self, provider: &str, models: &[CatalogueModel], fetched_ms: u64) {
        let Some(pid) = provider_id(provider) else {
            return;
        };
        let source = price_source_live(fetched_ms);
        let mut ledger = self.router.ledger().lock().unwrap_or_else(|e| e.into_inner());
        for m in models {
            let Some(price) = m.price else {
                continue;
            };
            let id = ModelId::new(pid, m.id.clone());
            let spec = ProviderCacheSpec::for_model(&id);
            // A cache rate the listing omits keeps the provider's usual ratio to the input rate.
            let pricing = ModelPricing {
                input_per_mtok_usd: price.input,
                cached_input_per_mtok_usd: price
                    .cache_read
                    .unwrap_or(price.input * spec.cache_read_multiplier),
                cache_write_per_mtok_usd: price
                    .cache_write
                    .unwrap_or(price.input * spec.cache_write_multiplier),
                output_per_mtok_usd: price.output,
            };
            ledger.set_listed_pricing(id, pricing, source.clone());
        }
    }

    /// Remember and persist a fresh catalogue's prices. A failed write is dropped silently (the
    /// prices are in the ledger regardless).
    fn remember_prices(&self, provider: &str, models: &[CatalogueModel]) {
        let fetched_ms = now_ms();
        self.apply_prices(provider, models, fetched_ms);
        let snapshot = {
            let mut file = self.price_file.lock().unwrap_or_else(|e| e.into_inner());
            file.set_provider(provider, fetched_ms, models);
            file.clone()
        };
        let Some(path) = self.prices_path.clone() else {
            return;
        };
        let write = move || {
            let _ = save_prices(&path, &snapshot);
        };
        match tokio::runtime::Handle::try_current() {
            Ok(h) => {
                h.spawn_blocking(write);
            }
            Err(_) => write(),
        }
    }

    /// Fetch the catalogue of every provider with a key in the background, now and then again
    /// every catalogue TTL (and as soon as a key is set), so list prices stay current. Never
    /// blocks start or a turn; a failure keeps the last known prices.
    pub fn spawn_price_refresh(self: &Arc<Self>) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let weak = Arc::downgrade(self);
        let wake = Arc::clone(&self.price_wake);
        let ttl = self.catalogue_ttl;
        handle.spawn(async move {
            loop {
                let Some(manager) = weak.upgrade() else {
                    break;
                };
                manager.refresh_prices().await;
                drop(manager);
                tokio::select! {
                    () = tokio::time::sleep(ttl) => {}
                    () = wake.notified() => {}
                }
            }
        });
    }

    /// One pass of the background refresh: every keyed provider's catalogue, through the
    /// ten-minute cache.
    pub async fn refresh_prices(&self) {
        for id in PROVIDER_IDS {
            if let Some((key, _)) = self.effective_key(id) {
                let _ = self.live_catalogue(id, &key).await;
            }
        }
    }

    /// Test hook: how long a catalogue is cached and how long a fetch may take.
    pub fn with_catalogue_limits(mut self, ttl: Duration, timeout: Duration) -> Self {
        self.catalogue_ttl = ttl;
        self.catalogue_timeout = timeout;
        self
    }

    fn invalidate_catalogue(&self, provider: &str) {
        self.catalogue_epoch.fetch_add(1, Ordering::AcqRel);
        self.catalogues.lock().unwrap_or_else(|e| e.into_inner()).remove(provider);
    }

    /// The provider's live model ids: cached, else fetched. `None` on any failure (nothing about
    /// the failure beyond a status code is kept or logged; never a key or a body).
    async fn live_catalogue(&self, provider: &str, key: &str) -> Option<Vec<CatalogueModel>> {
        if let Some((at, ids)) = self.catalogues.lock().unwrap_or_else(|e| e.into_inner()).get(provider)
            && at.elapsed() < self.catalogue_ttl
        {
            return Some(ids.clone());
        }
        let (kind, base) = self.config.provider_catalogue(provider)?;
        let req = catalogue_request(kind, &base, key, self.catalogue_timeout)?;
        let epoch = self.catalogue_epoch.load(Ordering::Acquire);
        match fetch_catalogue(self.router.transport().as_ref(), kind, req, self.catalogue_timeout).await {
            Ok(models) => {
                if self.catalogue_epoch.load(Ordering::Acquire) == epoch {
                    self.catalogues
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(provider.to_string(), (Instant::now(), models.clone()));
                    self.remember_prices(provider, &models);
                }
                Some(models)
            }
            Err(err) => {
                tracing::debug!(provider, error = ?err, "model catalogue not fetched");
                None
            }
        }
    }

    /// The model a client asked for, as its full `provider:model` spec, resolved the way the
    /// router does (aliases and `provider:model`), then by the spec parser for a cloud model
    /// whose provider is registered. Errors: `unknown_model`, `provider_not_configured`.
    pub fn resolve_model(&self, requested: &str) -> Result<String, ProviderFailure> {
        let requested = requested.trim();
        if requested.is_empty() || requested.len() > 200 || requested.chars().any(char::is_control) {
            return Err(ProviderFailure::new("unknown_model", "no such model"));
        }
        if let Ok((_, id)) = self.router.resolve_alias(requested) {
            return Ok(canonical_spec(&id));
        }
        if let Some(parsed) = parse_model_spec(requested)
            && parsed.provider != ProviderId::Local
            && parsed.provider != ProviderId::Agy
        {
            let spec = canonical_spec(&parsed);
            let provider = spec.split(':').next().unwrap_or_default().to_string();
            if self.router.resolve_alias(&spec).is_ok() {
                return Ok(spec);
            }
            if parsed.provider == ProviderId::Codex {
                return Err(ProviderFailure::new("provider_not_configured",
                    "configure providers.codex.executable on a local daemon"));
            }
            if self.router.endpoint(&provider).is_none() {
                return Err(ProviderFailure::new(
                    "provider_not_configured",
                    format!("{provider} has no API key; add one with /provider add {provider}"),
                ));
            }
        }
        Err(ProviderFailure::new(
            "unknown_model",
            format!("no such model `{}`", printable(requested)),
        ))
    }

    /// `active` as a full spec when it resolves, else unchanged.
    pub fn canonical_active(&self, active: &str) -> String {
        self.router
            .resolve_alias(active)
            .map(|(_, id)| canonical_spec(&id))
            .unwrap_or_else(|_| active.to_string())
    }

    /// Every model the daemon can route to, grouped by provider in provider order: the built-in
    /// aliases (also for providers without a key, `available: false`) plus each keyed provider's
    /// live catalogue. Providers are fetched concurrently.
    pub async fn list_models(&self) -> Vec<ModelInfo> {
        let default_spec = parse_model_spec(&self.config.default_model).map(|m| canonical_spec(&m));
        let fetches = PROVIDER_IDS.iter().map(|id| {
            let key = self.effective_key(id).map(|(k, _)| k);
            async move {
                match key {
                    Some(key) => Some(self.live_catalogue(id, &key).await),
                    None => None,
                }
            }
        });
        let live: Vec<Option<Option<Vec<CatalogueModel>>>> = futures::future::join_all(fetches).await;

        let mut out = Vec::new();
        for (id, live) in PROVIDER_IDS.iter().zip(live) {
            let available = live.is_some();
            // (spec, aliases) in built-in order.
            let mut entries: Vec<(String, Vec<String>)> = Vec::new();
            for (alias, model) in self.config.builtin_aliases(id) {
                let spec = canonical_spec(&model);
                let at = match entries.iter().position(|(s, _)| *s == spec) {
                    Some(i) => i,
                    None => {
                        entries.push((spec.clone(), Vec::new()));
                        entries.len() - 1
                    }
                };
                if alias != spec && alias != model.model && alias != "default" && !entries[at].1.contains(&alias) {
                    entries[at].1.push(alias);
                }
            }
            if let Some(spec) = &default_spec
                && spec.split(':').next() == Some(id)
                && !entries.iter().any(|(s, _)| s == spec)
            {
                entries.push((spec.clone(), Vec::new()));
            }
            let mut note_first = false;
            let mut listed: HashMap<String, CatalogueModel> = HashMap::new();
            match live {
                Some(Some(models)) => {
                    let mut extra: Vec<String> = models
                        .iter()
                        .map(|m| format!("{id}:{}", m.id))
                        .filter(|spec| !entries.iter().any(|(s, _)| s == spec))
                        .collect();
                    extra.sort();
                    entries.extend(extra.into_iter().map(|s| (s, Vec::new())));
                    listed = models.into_iter().map(|m| (m.id.clone(), m)).collect();
                }
                Some(None) => note_first = true,
                None => {}
            }
            for (i, (spec, aliases)) in entries.into_iter().enumerate() {
                let (context_length, input_per_mtok_usd, output_per_mtok_usd) =
                    self.listing_facts(id, &spec, &listed);
                out.push(ModelInfo {
                    is_default: default_spec.as_deref() == Some(spec.as_str()),
                    context_length,
                    input_per_mtok_usd,
                    output_per_mtok_usd,
                    spec,
                    provider: (*id).to_string(),
                    aliases,
                    available,
                    note: (note_first && i == 0).then(|| CATALOGUE_UNAVAILABLE_NOTE.to_string()),
                });
            }
        }
        if let Some(spec) = default_spec.as_ref().filter(|s| s.starts_with("codex:")) {
            out.push(ModelInfo {
                spec: spec.clone(),
                provider: "codex".into(),
                is_default: true,
                available: self.router.endpoint("codex").is_some(),
                aliases: Vec::new(),
                note: Some("Local Codex CLI".into()),
                context_length: None,
                input_per_mtok_usd: None,
                output_per_mtok_usd: None,
            });
        }
        // The local endpoint is always registered.
        out.push(ModelInfo {
            is_default: default_spec.as_deref() == Some("local:default"),
            spec: "local:default".into(),
            provider: "local".into(),
            aliases: vec!["local".into()],
            available: true,
            note: None,
            context_length: None,
            input_per_mtok_usd: None,
            output_per_mtok_usd: None,
        });
        out
    }

    /// Context length and list prices of `spec` for the model list: from this answer's live
    /// catalogue, else from the last known prices (the file and the ledger), else nothing.
    fn listing_facts(
        &self,
        provider: &str,
        spec: &str,
        listed: &HashMap<String, CatalogueModel>,
    ) -> (Option<u64>, Option<f64>, Option<f64>) {
        let Some(model_name) = spec.strip_prefix(provider).and_then(|r| r.strip_prefix(':')) else {
            return (None, None, None);
        };
        let saved = self.price_file.lock().unwrap_or_else(|e| e.into_inner()).model(provider, model_name).cloned();
        let entry = listed.get(model_name).cloned().or(saved);
        let context_length = entry.as_ref().and_then(|e| e.context_length);
        if let Some(price) = entry.as_ref().and_then(|e| e.price) {
            return (context_length, Some(price.input), Some(price.output));
        }
        let listed_price = provider_id(provider).and_then(|pid| {
            self.router
                .ledger()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .listed_pricing(&ModelId::new(pid, model_name))
        });
        (
            context_length,
            listed_price.map(|p| p.input_per_mtok_usd),
            listed_price.map(|p| p.output_per_mtok_usd),
        )
    }

    /// Test hook: bound the validation request.
    pub fn with_validation_timeout(mut self, timeout: Duration) -> Self {
        self.validation_timeout = timeout;
        self
    }

    fn keys_snapshot(&self) -> VaultKeys {
        self.keys.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn file_keys_snapshot(&self) -> VaultKeys {
        self.file_keys.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The key to use for `provider` and its source: vault, secrets file, `config.toml`, env.
    fn effective_key(&self, provider: &str) -> Option<(String, &'static str)> {
        self.config
            .provider_key_with(provider, &self.keys_snapshot(), &self.file_keys_snapshot())
    }

    /// Takes the provider keys of the secrets file as they are now (the daemon calls it at start
    /// and whenever the file changed). A provider whose effective key changes is switched over
    /// without a restart, as `set` does; a key in the vault still wins. Never called in
    /// client-effector mode: that file is on another machine.
    pub fn sync_secrets_file(&self, keys: VaultKeys) {
        let old = std::mem::replace(
            &mut *self.file_keys.lock().unwrap_or_else(|e| e.into_inner()),
            keys.clone(),
        );
        let vault = self.keys_snapshot();
        for id in PROVIDER_IDS {
            if vault.contains_key(id) {
                continue;
            }
            let before = old.get(id).map(|s| s.expose().to_string());
            let after = keys.get(id).map(|s| s.expose().to_string());
            if before == after {
                continue;
            }
            if let Some(k) = &after {
                self.redactor.add_secret(k.trim());
            }
            match self
                .config
                .provider_key_with(id, &vault, &keys)
                .and_then(|(key, _)| self.config.provider_endpoint(id, key))
            {
                Some((profile, aliases)) => self.router.replace_provider(profile, aliases),
                None => self.router.remove_provider(id),
            }
            self.invalidate_catalogue(id);
            self.price_wake.notify_one();
        }
    }

    /// The keys of the secrets file the manager currently uses (start-up wiring).
    pub fn with_secrets_file_keys(self, keys: VaultKeys) -> Self {
        *self.file_keys.lock().unwrap_or_else(|e| e.into_inner()) = keys;
        self
    }

    /// Every provider with its state.
    pub fn list(&self) -> Vec<ProviderStatus> {
        PROVIDER_IDS
            .iter()
            .map(|id| {
                let key = self.effective_key(id);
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
        self.invalidate_catalogue(provider);
        // Fetch the new key's catalogue (and so its prices) in the background.
        self.price_wake.notify_one();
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
            .effective_key(provider)
            .and_then(|(key, _)| self.config.provider_endpoint(provider, key))
        {
            Some((profile, aliases)) => self.router.replace_provider(profile, aliases),
            None => self.router.remove_provider(provider),
        }
        self.invalidate_catalogue(provider);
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
        let started = Instant::now();
        let elapsed_ms = |s: &Instant| u64::try_from(s.elapsed().as_millis()).unwrap_or(u64::MAX);
        let call = profile.dialect.generate(
            self.router.transport().as_ref(),
            &model.model,
            &plan,
            &opts,
            &mut on_event,
        );
        // The request is observed like any routed call (role `validation`) and its cost counted.
        let observe = |outcome: CallOutcome, usage: Option<agd_core::pricing::UsageReport>| {
            self.router.record_external_call(
                &model,
                CallerRole::SideCallOrSubagent,
                "validation",
                outcome,
                usage,
                elapsed_ms(&started),
                None,
                plan.estimated_tokens,
            );
        };
        match tokio::time::timeout(self.validation_timeout, call).await {
            Err(_) => {
                observe(CallOutcome::Timeout, None);
                Err(ProviderFailure::new(
                    "provider_unreachable",
                    format!("{provider} did not answer in time; the key was not stored"),
                ))
            }
            Ok(Err(err)) => {
                observe(
                    match &err {
                        ProviderError::ContextOverflow { .. } => CallOutcome::ContextOverflow,
                        ProviderError::HttpStatus { .. } => CallOutcome::Error("http_status"),
                        ProviderError::Transport(_) => CallOutcome::Error("transport"),
                        ProviderError::Decode(_) => CallOutcome::Error("decode"),
                        _ => CallOutcome::Error("other"),
                    },
                    None,
                );
                Err(classify_validation_error(provider, &err))
            }
            Ok(Ok(response)) => {
                observe(CallOutcome::Ok, Some(response.usage));
                Ok(())
            }
        }
    }
}

/// The [`ProviderId`] of a provider's wire id (`synthetic`, ...).
fn provider_id(provider: &str) -> Option<ProviderId> {
    Some(match provider {
        "anthropic" => ProviderId::Anthropic,
        "openai" => ProviderId::OpenAi,
        "gemini" => ProviderId::Gemini,
        "synthetic" => ProviderId::Synthetic,
        _ => return None,
    })
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// A provider id as echoed in an error: short and without control characters.
fn printable(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(32).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_providers::types::ProviderFuture;
    use agd_providers::{BoxByteStream, HttpMethod, HttpRequest, HttpTransport, MockTransport};
    use crate::vault::FileVault;

    const KEY_A: &str = "ant-live-key-AAAA-1111";
    const KEY_B: &str = "ant-live-key-BBBB-2222";

    fn config() -> AgdConfig {
        let mut cfg = AgdConfig {
            default_model: "synthetic:syn:small:text".into(),
            ..AgdConfig::default()
        };
        cfg.providers.anthropic.api_key_env = "AGD_TEST_UNSET_ANTHROPIC".into();
        cfg.providers.openai.api_key_env = "AGD_TEST_UNSET_OPENAI".into();
        cfg.providers.gemini.api_key_env = "AGD_TEST_UNSET_GEMINI".into();
        cfg.providers.synthetic.api_key_env = "AGD_TEST_UNSET_SYNTHETIC".into();
        cfg
    }

    fn manager(
        cfg: AgdConfig,
        transport: Arc<dyn HttpTransport>,
        keys: &[(&str, &str)],
        vault: Option<Arc<dyn Vault>>,
    ) -> ProviderManager {
        let mut loaded = VaultKeys::new();
        for (p, k) in keys {
            loaded.insert((*p).to_string(), Secret::new(*k));
        }
        let router = Arc::new(cfg.build_model_router_with_vault(transport, &loaded));
        ProviderManager::new(cfg, router, SecretRedactor::new(&[]), vault, None, loaded)
    }

    fn by_provider<'a>(models: &'a [ModelInfo], provider: &str) -> Vec<&'a ModelInfo> {
        models.iter().filter(|m| m.provider == provider).collect()
    }

    #[tokio::test]
    async fn without_keys_every_provider_lists_its_builtin_models_unavailable() {
        let transport = Arc::new(MockTransport::new());
        let m = manager(config(), transport.clone(), &[], None);
        let models = m.list_models().await;
        assert!(transport.take_recorded().is_empty(), "no key, no request");
        for p in PROVIDER_IDS {
            let group = by_provider(&models, p);
            assert!(!group.is_empty(), "{p}");
            assert!(group.iter().all(|e| !e.available && e.note.is_none()), "{p}");
            assert!(group.iter().all(|e| e.spec.starts_with(&format!("{p}:"))));
        }
        let sonnet = models.iter().find(|e| e.spec == "anthropic:claude-sonnet-4-5").unwrap();
        assert_eq!(sonnet.aliases, vec!["sonnet".to_string()]);
        let glm = models.iter().find(|e| e.spec == "synthetic:hf:zai-org/GLM-5.3").unwrap();
        assert_eq!(glm.aliases, vec!["glm".to_string()]);
        let small = models.iter().find(|e| e.spec == "synthetic:syn:small:text").unwrap();
        assert!(small.is_default && small.aliases.contains(&"flash".to_string()));
        assert_eq!(models.iter().filter(|e| e.is_default).count(), 1);
        let local = models.last().unwrap();
        assert_eq!((local.spec.as_str(), local.available), ("local:default", true));
        // Specs are unique.
        let mut specs: Vec<_> = models.iter().map(|e| e.spec.clone()).collect();
        specs.sort();
        specs.dedup();
        assert_eq!(specs.len(), models.len());
    }

    #[tokio::test]
    async fn live_catalogue_is_merged_cached_and_dropped_when_the_key_changes() {
        let dir = tempfile::tempdir().unwrap();
        let vault: Arc<dyn Vault> = Arc::new(FileVault::open(dir.path().join("vault.json"), None).unwrap());
        let transport = Arc::new(MockTransport::new());
        let m = manager(config(), transport.clone(), &[("anthropic", KEY_A)], Some(vault));
        let body = br#"{"data":[{"id":"claude-sonnet-4-5"},{"id":"claude-live-9"}]}"#;
        transport.push_get_body("api.anthropic.com/v1/models", body.to_vec());

        let models = m.list_models().await;
        let ant = by_provider(&models, "anthropic");
        assert!(ant.iter().all(|e| e.available && e.note.is_none()));
        assert_eq!(ant.iter().filter(|e| e.spec == "anthropic:claude-sonnet-4-5").count(), 1);
        let live = ant.iter().find(|e| e.spec == "anthropic:claude-live-9").unwrap();
        assert!(live.aliases.is_empty());
        assert!(models.iter().filter(|e| e.provider == "openai").all(|e| !e.available));

        let recorded = transport.take_recorded();
        assert_eq!(recorded.len(), 1, "only the keyed provider is fetched");
        let req = &recorded[0];
        assert_eq!(req.method, HttpMethod::Get);
        assert_eq!(req.url, "https://api.anthropic.com/v1/models?limit=1000");
        assert!(req.headers.iter().any(|(k, v)| k == "x-api-key" && v == KEY_A));
        assert_eq!(req.timeout_ms, 5000);

        // Second call: served from the cache, no request.
        let again = m.list_models().await;
        assert_eq!(again, models);
        assert!(transport.take_recorded().is_empty());

        // A key change drops that provider's cache.
        transport.push_sse_chunks(vec![b"{}".to_vec()]); // validation POST answer (any stream)
        m.set("anthropic", &Secret::new(KEY_B)).await.unwrap();
        transport.take_recorded();
        transport.push_get_body("api.anthropic.com/v1/models", br#"{"data":[{"id":"claude-new-1"}]}"#.to_vec());
        let after = m.list_models().await;
        let recorded = transport.take_recorded();
        assert_eq!(recorded.len(), 1, "refetched after the key changed");
        // Whether or not the validation call accepted the stub answer, the cache was dropped.
        assert!(after.iter().any(|e| e.provider == "anthropic"));
    }

    #[tokio::test]
    async fn clearing_a_key_drops_the_cache_too() {
        let transport = Arc::new(MockTransport::new());
        let m = manager(config(), transport.clone(), &[("anthropic", KEY_A)], None);
        transport.push_get_body("v1/models", br#"{"data":[{"id":"claude-a"}]}"#.to_vec());
        m.list_models().await;
        transport.take_recorded();
        m.clear("anthropic").await.unwrap();
        let models = m.list_models().await;
        assert!(transport.take_recorded().is_empty(), "no key, no fetch");
        assert!(by_provider(&models, "anthropic").iter().all(|e| !e.available && e.spec != "anthropic:claude-a"));
    }

    #[tokio::test]
    async fn failures_fall_back_to_the_builtin_list_with_a_note_and_leak_nothing() {
        // Error whose body carries the key, a garbage 200 body, an empty listing.
        let cases: Vec<Box<dyn Fn(&MockTransport)>> = vec![
            Box::new(|t| {
                t.push_get_error(
                    "v1/models",
                    ProviderError::HttpStatus { status: 401, body: format!("bad key {KEY_A}") },
                )
            }),
            Box::new(|t| t.push_get_body("v1/models", b"<html>oops".to_vec())),
            Box::new(|t| t.push_get_body("v1/models", br#"{"data":[]}"#.to_vec())),
            Box::new(|_| {}), // nothing scripted: transport error
        ];
        for script in cases {
            let transport = Arc::new(MockTransport::new());
            script(&transport);
            let m = manager(config(), transport.clone(), &[("anthropic", KEY_A)], None);
            let models = m.list_models().await;
            let ant = by_provider(&models, "anthropic");
            assert_eq!(ant[0].note.as_deref(), Some(CATALOGUE_UNAVAILABLE_NOTE));
            assert!(ant[1..].iter().all(|e| e.note.is_none()));
            assert!(ant.iter().all(|e| e.available));
            assert!(ant.iter().any(|e| e.spec == "anthropic:claude-sonnet-4-5"));
            assert!(!serde_json::to_string(&models).unwrap().contains(KEY_A));
            // Failures are not cached: the next call tries again.
            transport.take_recorded();
            m.list_models().await;
            assert_eq!(transport.take_recorded().len(), 1);
        }
    }

    /// Never answers a GET.
    struct Hang;
    impl HttpTransport for Hang {
        fn post_stream<'a>(
            &'a self,
            _req: HttpRequest,
        ) -> ProviderFuture<'a, Result<BoxByteStream, ProviderError>> {
            Box::pin(futures::future::pending())
        }
    }

    #[tokio::test]
    async fn a_hanging_provider_times_out_and_falls_back() {
        let m = manager(config(), Arc::new(Hang), &[("anthropic", KEY_A)], None)
            .with_catalogue_limits(CATALOGUE_TTL, Duration::from_millis(100));
        let started = Instant::now();
        let models = m.list_models().await;
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(by_provider(&models, "anthropic")[0].note.as_deref(), Some(CATALOGUE_UNAVAILABLE_NOTE));
    }

    #[tokio::test]
    async fn providers_are_fetched_concurrently_and_expiry_refetches() {
        let transport = Arc::new(MockTransport::new());
        let keys = [("anthropic", KEY_A), ("openai", "oai-key-1234567"), ("gemini", "gem-key-1234567"), ("synthetic", "syn-key-1234567")];
        let m = manager(config(), transport.clone(), &keys, None)
            .with_catalogue_limits(Duration::ZERO, CATALOGUE_TIMEOUT);
        transport.push_get_body("api.anthropic.com", br#"{"data":[{"id":"a1"}]}"#.to_vec());
        transport.push_get_body("api.openai.com/v1/models", br#"{"data":[{"id":"gpt-live"}]}"#.to_vec());
        transport.push_get_body("v1beta/models", br#"{"models":[{"name":"models/gemini-live"}]}"#.to_vec());
        transport.push_get_body("synthetic.new/openai/v1/models", br#"{"data":[{"id":"hf:x/Live"}]}"#.to_vec());
        let models = m.list_models().await;
        for spec in ["anthropic:a1", "openai:gpt-live", "gemini:gemini-live", "synthetic:hf:x/Live"] {
            assert!(models.iter().any(|e| e.spec == spec), "{spec}");
        }
        let recorded = transport.take_recorded();
        assert_eq!(recorded.len(), 4);
        let auth = |needle: &str| recorded.iter().find(|r| r.url.contains(needle)).unwrap();
        assert!(auth("api.openai.com").headers.iter().any(|(k, v)| k == "authorization" && v == "Bearer oai-key-1234567"));
        assert!(auth("v1beta").headers.iter().any(|(k, v)| k == "x-goog-api-key" && v == "gem-key-1234567"));
        assert!(auth("synthetic.new").headers.iter().any(|(k, v)| k == "authorization" && v == "Bearer syn-key-1234567"));
        // TTL zero: the next call fetches again.
        m.list_models().await;
        assert_eq!(transport.take_recorded().len(), 4);
    }

    const SYN_KEY: &str = "syn-key-1234567";

    /// A Synthetic listing as the live endpoint answers (prices per token, `$` or plain).
    const SYN_LISTING: &[u8] = br#"{"data":[
      {"id":"syn:small:text","context_length":196608,"pricing":{"prompt":"$0.0000001","completion":"$0.0000005","input_cache_reads":"$0.00000002","input_cache_writes":"0","image":"0","request":"0"}},
      {"id":"hf:zai-org/GLM-5.3","context_length":131072,"pricing":{"prompt":"$0.0000014","completion":"$0.0000044","input_cache_reads":"$0.00000026","input_cache_writes":"0"}},
      {"id":"hf:x/Priceless"}]}"#;

    fn syn_model(id: &str) -> ModelId {
        ModelId::new(ProviderId::Synthetic, id)
    }

    #[tokio::test]
    async fn live_catalogue_prices_reach_the_ledger_every_alias_and_the_model_list() {
        let transport = Arc::new(MockTransport::new());
        let m = manager(config(), transport.clone(), &[("synthetic", SYN_KEY)], None);
        // Before the fetch the built-in table is not enabled on a plain ledger: a guess.
        assert!(!m.router.ledger().lock().unwrap().pricing_known(&syn_model("syn:small:text")));
        transport.push_get_body("synthetic.new/openai/v1/models", SYN_LISTING.to_vec());
        let models = m.list_models().await;

        let ledger = m.router.ledger().lock().unwrap();
        let small = syn_model("syn:small:text");
        let p = ledger.pricing_for(&small);
        assert_eq!(
            (p.input_per_mtok_usd, p.cached_input_per_mtok_usd, p.cache_write_per_mtok_usd, p.output_per_mtok_usd),
            (0.1, 0.02, 0.0, 0.5)
        );
        assert!(ledger.pricing_known(&small));
        assert!(ledger.price_source(&small).starts_with("live catalogue 20"), "{}", ledger.price_source(&small));
        // Cache physics follow the prices: a free write, a read at a fifth of the input rate.
        let spec = ledger.cache_spec_for(&small);
        assert_eq!(spec.cache_write_multiplier, 0.0);
        assert!((spec.cache_read_multiplier - 0.2).abs() < 1e-12);
        // Every alias resolves to the model id that was priced.
        for alias in ["flash", "syn-small", "synthetic:syn:small:text"] {
            let (_, id) = m.router.resolve_alias(alias).unwrap();
            assert_eq!(ledger.pricing_for(&id), p, "{alias}");
        }
        let (_, glm) = m.router.resolve_alias("glm").unwrap();
        assert_eq!(ledger.pricing_for(&glm).input_per_mtok_usd, 1.4);
        assert_eq!(ledger.pricing_for(&glm).cached_input_per_mtok_usd, 0.26);
        // An entry without prices stays a guess.
        assert!(!ledger.pricing_known(&syn_model("hf:x/Priceless")));
        drop(ledger);

        let info = |spec: &str| models.iter().find(|e| e.spec == spec).unwrap();
        let small_info = info("synthetic:syn:small:text");
        assert_eq!(small_info.context_length, Some(196_608));
        assert_eq!(small_info.input_per_mtok_usd, Some(0.1));
        assert_eq!(small_info.output_per_mtok_usd, Some(0.5));
        let priceless = info("synthetic:hf:x/Priceless");
        assert_eq!((priceless.context_length, priceless.input_per_mtok_usd), (None, None));
    }

    #[tokio::test]
    async fn prices_survive_a_restart_in_pricing_json_and_are_known_offline() {
        let dir = tempfile::tempdir().unwrap();
        let path = crate::prices::prices_path(&dir.path().join("vault.json"));
        let transport = Arc::new(MockTransport::new());
        let m = manager(config(), transport.clone(), &[("synthetic", SYN_KEY)], None).with_prices_path(&path);
        transport.push_get_body("synthetic.new/openai/v1/models", SYN_LISTING.to_vec());
        m.list_models().await;
        // The write runs on a blocking thread; wait for it.
        for _ in 0..100 {
            if path.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("fetched_ms") && !text.contains(SYN_KEY));

        // A new process, offline (the transport has no answer): prices are known at once.
        let offline = manager(config(), Arc::new(MockTransport::new()), &[("synthetic", SYN_KEY)], None)
            .with_prices_path(&path);
        {
            let ledger = offline.router.ledger().lock().unwrap();
            let small = syn_model("syn:small:text");
            assert_eq!(ledger.pricing_for(&small).output_per_mtok_usd, 0.5);
            assert_eq!(ledger.cache_spec_for(&small).cache_write_multiplier, 0.0);
            assert!(ledger.price_source(&small).starts_with("live catalogue 20"));
        }
        // The picker still gets context and prices, with a note that the catalogue is down.
        let models = offline.list_models().await;
        let small = models.iter().find(|e| e.spec == "synthetic:syn:small:text").unwrap();
        assert_eq!(small.context_length, Some(196_608));
        assert_eq!(small.input_per_mtok_usd, Some(0.1));
        assert_eq!(by_provider(&models, "synthetic")[0].note.as_deref(), Some(CATALOGUE_UNAVAILABLE_NOTE));

        // A file that does not parse is no prices, not an error.
        std::fs::write(&path, b"{ not json").unwrap();
        let bad = manager(config(), Arc::new(MockTransport::new()), &[], None).with_prices_path(&path);
        assert!(!bad.router.ledger().lock().unwrap().pricing_known(&syn_model("syn:small:text")));
    }

    #[tokio::test]
    async fn the_background_refresh_fetches_prices_without_a_list_request_and_never_blocks() {
        let transport = Arc::new(MockTransport::new());
        transport.push_get_body("synthetic.new/openai/v1/models", SYN_LISTING.to_vec());
        let m = Arc::new(manager(config(), transport.clone(), &[("synthetic", SYN_KEY)], None));
        let started = Instant::now();
        m.spawn_price_refresh();
        assert!(started.elapsed() < Duration::from_millis(500), "spawning returns at once");
        let small = syn_model("syn:small:text");
        let mut known = false;
        for _ in 0..100 {
            if m.router.ledger().lock().unwrap().pricing_known(&small) {
                known = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(known, "the refresh priced the catalogue in the background");
        // A hung provider only delays the background task, never a caller.
        let hung = Arc::new(manager(config(), Arc::new(Hang), &[("synthetic", SYN_KEY)], None)
            .with_catalogue_limits(CATALOGUE_TTL, Duration::from_millis(100)));
        let started = Instant::now();
        hung.spawn_price_refresh();
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    /// Collects what the router's observer is told.
    struct Collect(Mutex<Vec<agd_providers::router::CallObservation>>);
    impl agd_providers::router::CallObserver for Collect {
        fn call_finished(&self, o: &agd_providers::router::CallObservation) {
            self.0.lock().unwrap().push(o.clone());
        }
    }

    #[tokio::test]
    async fn key_validation_is_an_observed_counted_call_with_role_validation() {
        let transport = Arc::new(MockTransport::new());
        let dir = tempfile::tempdir().unwrap();
        let vault: Arc<dyn Vault> = Arc::new(FileVault::open(dir.path().join("vault.json"), None).unwrap());
        let m = manager(config(), transport.clone(), &[], Some(vault)).with_validation_timeout(Duration::from_millis(300));
        let seen = Arc::new(Collect(Mutex::new(Vec::new())));
        m.router.set_observer(seen.clone());

        // Accepted: an Anthropic stream with usage.
        transport.push_sse_chunks(vec![
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"model\":\"m\",\"role\":\"assistant\",\"usage\":{\"input_tokens\":40,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0,\"output_tokens\":0}}}\n\n".to_string(),
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n".to_string(),
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_string(),
        ]);
        m.set("anthropic", &Secret::new(KEY_A)).await.unwrap();
        // Rejected.
        transport.push_error(ProviderError::HttpStatus { status: 401, body: format!("bad {KEY_B}") });
        assert!(m.set("anthropic", &Secret::new(KEY_B)).await.is_err());

        let obs = seen.0.lock().unwrap().clone();
        assert_eq!(obs.len(), 2);
        assert!(obs.iter().all(|o| o.label == "validation" && o.model.model == "claude-haiku-4-5"));
        assert_eq!(obs[0].outcome, CallOutcome::Ok);
        assert_eq!(obs[0].usage.unwrap().input_tokens, 40);
        assert_eq!(obs[1].outcome, CallOutcome::Error("http_status"));
        assert!(obs[1].usage.is_none());
        // The accepted call's cost is in the ledger; the rejected one added no cost.
        let ledger = m.router.ledger().lock().unwrap();
        assert_eq!(ledger.call_count(), 1);
        assert!(ledger.total_cost_usd() > 0.0);
        drop(ledger);

        // A validation that times out is observed as a timeout.
        let hung = manager(config(), Arc::new(Hang), &[], None).with_validation_timeout(Duration::from_millis(100));
        let dir2 = tempfile::tempdir().unwrap();
        let vault2: Arc<dyn Vault> = Arc::new(FileVault::open(dir2.path().join("vault.json"), None).unwrap());
        let hung = ProviderManager { vault: Some(vault2), ..hung };
        let seen2 = Arc::new(Collect(Mutex::new(Vec::new())));
        hung.router.set_observer(seen2.clone());
        assert!(hung.set("anthropic", &Secret::new(KEY_A)).await.is_err());
        let obs = seen2.0.lock().unwrap().clone();
        assert_eq!(obs.len(), 1);
        assert_eq!((obs[0].label, obs[0].outcome), ("validation", CallOutcome::Timeout));
    }

    #[tokio::test]
    async fn resolve_model_reports_unknown_and_unconfigured() {
        let m = manager(config(), Arc::new(MockTransport::new()), &[("synthetic", "syn-key-1234567")], None);
        assert_eq!(m.resolve_model("flash").unwrap(), "synthetic:syn:small:text");
        assert_eq!(m.resolve_model("glm").unwrap(), "synthetic:hf:zai-org/GLM-5.3");
        assert_eq!(m.resolve_model("synthetic:hf:some/Other").unwrap(), "synthetic:hf:some/Other");
        assert_eq!(m.resolve_model("local").unwrap(), "local:default");
        for (input, code) in [
            ("nonsense", "unknown_model"),
            ("", "unknown_model"),
            ("local-ish", "unknown_model"),
            ("sonnet", "provider_not_configured"),
            ("anthropic:claude-whatever", "provider_not_configured"),
            ("gpt-4o", "provider_not_configured"),
            ("gemini-flash", "provider_not_configured"),
        ] {
            assert_eq!(m.resolve_model(input).unwrap_err().code, code, "{input:?}");
        }
        assert_eq!(m.canonical_active("flash"), "synthetic:syn:small:text");
    }
}
