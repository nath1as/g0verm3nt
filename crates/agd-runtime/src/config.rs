//! TOML + environment configuration loader for `agathodaemond`.
//!
//! Loads `~/.config/agathodaemon/config.toml` (or an explicit path), applies `AGD_MODEL` /
//! `AGD_LOCAL_URL` overrides, collects known daemon API secrets for [`SecretRedactor`], and
//! wires configured providers into [`ModelRouter`] with proper [`LocalSlotPolicy`] guards.

use std::fs;
use std::io::ErrorKind;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agd_core::redact::SecretRedactor;
use agd_core::schema::{ModelId, ProviderId};
use agd_proto::{PROVIDER_IDS, Secret};
use agd_providers::{
    AnthropicConfig, AnthropicDialect, ChatCompletionsConfig, ChatCompletionsDialect,
    CatalogueKind, CurlTransport, EndpointProfile, GeminiConfig, GeminiDialect, HttpTransport, LocalSlotPolicy,
    ModelRouter, OpenAiResponsesConfig, OpenAiResponsesDialect,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

const DEFAULT_MODEL: &str = "synthetic:syn:small:text";
const DEFAULT_BUDGET_TOKENS: usize = 128_000;
const DEFAULT_IDLE_SLEEP_GRACE_MS: u64 = 30_000;

const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com";
const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com";
const DEFAULT_SYNTHETIC_ANTHROPIC_URL: &str = "https://api.synthetic.new/anthropic";
const DEFAULT_SYNTHETIC_OPENAI_URL: &str = "https://api.synthetic.new/openai/v1";
const DEFAULT_LOCAL_BASE_URL: &str = "http://127.0.0.1:8080/v1";

const ENDPOINT_ANTHROPIC: &str = "anthropic";
const ENDPOINT_OPENAI: &str = "openai";
const ENDPOINT_GEMINI: &str = "gemini";
const ENDPOINT_SYNTHETIC: &str = "synthetic";
const ENDPOINT_LOCAL: &str = "local";

/// Provider keys from the vault, by provider id.
pub type VaultKeys = BTreeMap<String, Secret>;

/// Errors returned while loading or parsing `config.toml`.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("I/O error reading config: {0}")]
    Io(#[from] std::io::Error),
    #[error("TOML parse error: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("invalid configuration: {0}")]
    Invalid(String),
}

fn default_model() -> String {
    DEFAULT_MODEL.to_string()
}

fn default_budget_tokens() -> usize {
    DEFAULT_BUDGET_TOKENS
}

fn default_midturn_keep_recent_steps() -> usize {
    3
}

fn default_always_on_tools() -> Vec<String> {
    ["fs_read", "fs_edit_hashline", "fs_write", "search_code", "bash", "subagent_spawn", "tool_search", "call_deferred"]
        .map(String::from)
        .to_vec()
}

fn default_interactive_tools() -> Vec<String> {
    ["task_update", "ask_user"].map(String::from).to_vec()
}

fn default_transport_retries() -> usize {
    2
}

fn default_transport_retry_backoff_ms() -> u64 {
    1500
}

fn default_call_timeout_ms() -> u64 {
    120_000
}

fn default_idle_sleep_grace_ms() -> u64 {
    DEFAULT_IDLE_SLEEP_GRACE_MS
}

fn default_anthropic_api_key_env() -> String {
    "ANTHROPIC_API_KEY".to_string()
}

fn default_anthropic_base_url() -> String {
    DEFAULT_ANTHROPIC_BASE_URL.to_string()
}

fn default_openai_api_key_env() -> String {
    "OPENAI_API_KEY".to_string()
}

fn default_openai_base_url() -> String {
    DEFAULT_OPENAI_BASE_URL.to_string()
}

fn default_gemini_api_key_env() -> String {
    "GEMINI_API_KEY".to_string()
}

fn default_gemini_base_url() -> String {
    DEFAULT_GEMINI_BASE_URL.to_string()
}

fn default_synthetic_api_key_env() -> String {
    "SYNTHETIC_API_KEY".to_string()
}

fn default_synthetic_anthropic_url() -> String {
    DEFAULT_SYNTHETIC_ANTHROPIC_URL.to_string()
}

fn default_synthetic_openai_url() -> String {
    DEFAULT_SYNTHETIC_OPENAI_URL.to_string()
}

fn default_true() -> bool {
    true
}

fn default_local_base_url() -> String {
    DEFAULT_LOCAL_BASE_URL.to_string()
}

fn default_local_n_parallel() -> usize {
    2
}

/// Anthropic provider configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AnthropicProviderConfig {
    pub api_key: Option<String>,
    #[serde(default = "default_anthropic_api_key_env")]
    pub api_key_env: String,
    #[serde(default = "default_anthropic_base_url")]
    pub base_url: String,
}

impl Default for AnthropicProviderConfig {
    fn default() -> Self {
        Self {
            api_key: None,
            api_key_env: default_anthropic_api_key_env(),
            base_url: default_anthropic_base_url(),
        }
    }
}

/// OpenAI provider configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenAiProviderConfig {
    pub api_key: Option<String>,
    #[serde(default = "default_openai_api_key_env")]
    pub api_key_env: String,
    #[serde(default = "default_openai_base_url")]
    pub base_url: String,
}

impl Default for OpenAiProviderConfig {
    fn default() -> Self {
        Self {
            api_key: None,
            api_key_env: default_openai_api_key_env(),
            base_url: default_openai_base_url(),
        }
    }
}

/// Google Gemini provider configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeminiProviderConfig {
    pub api_key: Option<String>,
    #[serde(default = "default_gemini_api_key_env")]
    pub api_key_env: String,
    #[serde(default = "default_gemini_base_url")]
    pub base_url: String,
}

impl Default for GeminiProviderConfig {
    fn default() -> Self {
        Self {
            api_key: None,
            api_key_env: default_gemini_api_key_env(),
            base_url: default_gemini_base_url(),
        }
    }
}

/// Synthetic provider configuration (supports Anthropic or OpenAI wire dialects).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyntheticProviderConfig {
    pub api_key: Option<String>,
    #[serde(default = "default_synthetic_api_key_env")]
    pub api_key_env: String,
    #[serde(default = "default_synthetic_anthropic_url")]
    pub anthropic_base_url: String,
    #[serde(default = "default_synthetic_openai_url")]
    pub openai_base_url: String,
    #[serde(default = "default_true")]
    pub use_anthropic_dialect: bool,
}

impl Default for SyntheticProviderConfig {
    fn default() -> Self {
        Self {
            api_key: None,
            api_key_env: default_synthetic_api_key_env(),
            anthropic_base_url: default_synthetic_anthropic_url(),
            openai_base_url: default_synthetic_openai_url(),
            use_anthropic_dialect: true,
        }
    }
}

/// Local OpenAI-compatible inference server configuration (`llama.cpp`, `vLLM`, `SGLang`, `Ollama`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalProviderConfig {
    #[serde(default = "default_local_base_url")]
    pub base_url: String,
    pub api_key: Option<String>,
    pub api_key_env: Option<String>,
    #[serde(default = "default_local_n_parallel")]
    pub n_parallel: usize,
    #[serde(default)]
    pub single_slot_allow_eviction: bool,
}

impl Default for LocalProviderConfig {
    fn default() -> Self {
        Self {
            base_url: default_local_base_url(),
            api_key: None,
            api_key_env: None,
            n_parallel: default_local_n_parallel(),
            single_slot_allow_eviction: false,
        }
    }
}

/// Per-provider configuration container.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProvidersConfig {
    /// Local, signed-in Codex CLI executable (opt in on a personal daemon).
    pub codex: Option<CodexProviderConfig>,
    pub anthropic: AnthropicProviderConfig,
    pub openai: OpenAiProviderConfig,
    pub gemini: GeminiProviderConfig,
    pub synthetic: SyntheticProviderConfig,
    pub local: LocalProviderConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexProviderConfig {
    pub executable: PathBuf,
}

/// Adaptive model-routing decider configuration (`[decider]` in `config.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeciderConfig {
    /// Whether adaptive fast/deep decider routing is enabled.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional non-generating Tier-2 classifier model alias (e.g., `"haiku"` or `"local"`).
    pub router_model: Option<String>,
    /// Optional fast model alias for simple/bounded turns.
    pub fast_model: Option<String>,
    /// Optional deep model alias for complex/high-risk turns.
    pub deep_model: Option<String>,
}

impl Default for DeciderConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            router_model: None,
            fast_model: None,
            deep_model: None,
        }
    }
}

/// Where the built-in tools' host effects (files, search, commands) happen (`effector` in
/// `config.toml`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectorMode {
    /// On the machine the daemon runs on.
    #[default]
    Local,
    /// On the client that attached with `EffectorAttach` (the daemon builds no local host).
    Client,
}

/// Top-level `agathodaemond` runtime configuration (`config.toml`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgdConfig {
    #[serde(default = "default_model")]
    pub default_model: String,
    #[serde(default = "default_budget_tokens")]
    pub budget_tokens: usize,
    /// Within a turn, past 85% of `budget_tokens` all but the latest this many steps (at least 1)
    /// of the running exchange are shown to the model compacted.
    #[serde(default = "default_midturn_keep_recent_steps")]
    pub midturn_keep_recent_steps: usize,
    /// Retries of a model call after a transient transport error (nothing delivered yet).
    #[serde(default = "default_transport_retries")]
    pub transport_retries: usize,
    /// First backoff before such a retry, doubled per attempt, capped at 15 s.
    #[serde(default = "default_transport_retry_backoff_ms")]
    pub transport_retry_backoff_ms: u64,
    /// Tools sent with every request of a main-agent epoch. Others stay reachable through
    /// `tool_search` (the engine's frozen list is byte-stable per epoch).
    #[serde(default = "default_always_on_tools")]
    pub always_on_tools: Vec<String>,
    /// Added to `always_on_tools` for turns typed by a user; nobody answers them otherwise.
    #[serde(default = "default_interactive_tools")]
    pub interactive_tools: Vec<String>,
    /// Per-call HTTP timeout (curl `--max-time`).
    #[serde(default = "default_call_timeout_ms")]
    pub call_timeout_ms: u64,
    /// How tool results are shortened for the model: `budget` (whole up to 3% of
    /// `budget_tokens`, at 4 bytes per token, at least 8 KiB), `legacy` (fixed 8 KiB rules) or `off`.
    #[serde(default)]
    pub elision: agd_core::elision::ElisionMode,
    pub daily_budget_usd: Option<f64>,
    #[serde(default = "default_idle_sleep_grace_ms")]
    pub idle_sleep_grace_ms: u64,
    #[serde(default)]
    pub providers: ProvidersConfig,
    #[serde(default)]
    pub decider: DeciderConfig,
    /// `"local"` (default) or `"client"`: where tool effects happen.
    #[serde(default)]
    pub effector: EffectorMode,
    /// Measurement of the mind (`/agatho`): numbers only, kept in the tenant's own store.
    #[serde(default)]
    pub telemetry: TelemetrySettings,
    /// The small decider and the record of its decisions.
    #[serde(default)]
    pub apperception: ApperceptionSettings,
    /// Where the mind's store lives: a local directory (default) or a bucket (`[store]`).
    #[serde(default)]
    pub store: StoreSettings,
    /// How `shard_recall` and `match_text` find their answer (`[recall]`).
    #[serde(default)]
    pub recall: RecallSettings,
    /// Optional local `aessence_conceptd` verifying proxy + wake-sleep bridge (`[concept_bridge]`).
    #[serde(default)]
    pub concept_bridge: ConceptBridgeSettings,
}

/// `[concept_bridge]` in `config.toml` (disabled by default; also enabled by `AGD_CONCEPTD_URL`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConceptBridgeSettings {
    pub enabled: bool,
    pub daemon_url: String,
    pub conceptd_bin: PathBuf,
    pub state_dir: Option<PathBuf>,
    pub min_confidence: f64,
    pub clash_threshold: f64,
    /// When enabled and `AGD_LOCAL_URL` is not explicitly set, route `providers.local.base_url`
    /// through `<daemon_url>/v1` so `golem` hits `aessence_conceptd` directly.
    pub route_local_via_proxy: bool,
    /// Auto-register the taint-safe `HookEvent::Sleep` consolidation hook on local daemons.
    pub auto_register_sleep_hook: bool,
    pub eval_timeout_ms: u64,
}

impl Default for ConceptBridgeSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            daemon_url: crate::concept_bridge::DEFAULT_CONCEPTD_URL.to_string(),
            conceptd_bin: PathBuf::from("aessence_conceptd"),
            state_dir: None,
            min_confidence: crate::concept_bridge::DEFAULT_MIN_CONFIDENCE,
            clash_threshold: crate::concept_bridge::DEFAULT_CLASH_THRESHOLD,
            route_local_via_proxy: true,
            auto_register_sleep_hook: true,
            eval_timeout_ms: 1_500,
        }
    }
}

/// `[recall]` in `config.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RecallSettings {
    /// `"scan"` (default): a scan over an in-memory cache of what the scorer needs of each fact;
    /// exact at every size and writes nothing to the store. `"library"`: the library's
    /// nearest-match index; faster per query on a warm small shard, but its cold start after a
    /// restart is slow above a few hundred facts and the weak tail of the results may differ.
    pub index: RecallIndex,
}

/// The values of `[recall] index`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallIndex {
    #[default]
    Scan,
    Library,
}

/// Where the store's truth lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreHomeKind {
    /// The store directory beside the daemon's state (today's behaviour).
    #[default]
    Dir,
    /// An S3-compatible bucket (AWS S3, Cloudflare R2, MinIO); the local disk is a cache.
    S3,
}

/// `[store]` in `config.toml`. Object-store credentials are never part of the config: it names
/// the environment variables that hold them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StoreSettings {
    /// `"dir"` (default) or `"s3"`.
    pub home: StoreHomeKind,
    /// `https://<account>.r2.cloudflarestorage.com`, `https://s3.<region>.amazonaws.com`, ...
    pub endpoint: String,
    pub bucket: String,
    /// Empty, or ending in `/` (one bucket can hold many minds, each under its own prefix).
    pub prefix: String,
    /// `"auto"` for Cloudflare R2.
    pub region: String,
    /// Names of the environment variables holding the access key id, the secret and the
    /// (optional) session token.
    pub access_key_env: String,
    pub secret_key_env: String,
    pub session_token_env: String,
    /// The local cache (may vanish at any moment). Required for `home = "s3"`.
    pub cache_dir: Option<PathBuf>,
    /// Bytes of the cache kept (the Histories' files and read blocks); unbounded when absent.
    pub cache_budget_bytes: Option<u64>,
    /// When a change is committed to the home: `"every_change"`, `"flush"`, or
    /// `{ batch = { changes = 16, millis = 1000 } }` (the default). Ignored for `home = "dir"`.
    pub durability: agd_aex::StoreDurability,
}

impl Default for StoreSettings {
    fn default() -> Self {
        Self {
            home: StoreHomeKind::Dir,
            endpoint: String::new(),
            bucket: String::new(),
            prefix: String::new(),
            region: "auto".to_string(),
            access_key_env: "AGD_S3_ACCESS_KEY_ID".to_string(),
            secret_key_env: "AGD_S3_SECRET_ACCESS_KEY".to_string(),
            session_token_env: "AGD_S3_SESSION_TOKEN".to_string(),
            cache_dir: None,
            cache_budget_bytes: None,
            durability: agd_aex::StoreDurability::default(),
        }
    }
}

impl StoreSettings {
    pub fn is_homed(&self) -> bool {
        self.home == StoreHomeKind::S3
    }

    /// The place and credentials of the bucket, with the secrets read from the named
    /// environment variables now. Errors name the variable, never its value.
    pub fn s3_settings(&self) -> Result<agd_aex::S3Settings, ConfigError> {
        let need = |what: &str, v: &str| {
            if v.trim().is_empty() {
                Err(ConfigError::Invalid(format!("[store] {what} is required for home = \"s3\"")))
            } else {
                Ok(())
            }
        };
        need("endpoint", &self.endpoint)?;
        need("bucket", &self.bucket)?;
        need("region", &self.region)?;
        let env = |name: &str, required: bool| -> Result<Option<String>, ConfigError> {
            match std::env::var(name) {
                Ok(v) if !v.trim().is_empty() => Ok(Some(v.trim().to_string())),
                _ if required => Err(ConfigError::Invalid(format!(
                    "the environment variable {name} (named in [store]) is not set"
                ))),
                _ => Ok(None),
            }
        };
        Ok(agd_aex::S3Settings {
            endpoint: self.endpoint.trim().to_string(),
            bucket: self.bucket.trim().to_string(),
            prefix: self.prefix.clone(),
            region: self.region.trim().to_string(),
            access_key: env(&self.access_key_env, true)?.unwrap_or_default(),
            secret_key: env(&self.secret_key_env, true)?.unwrap_or_default(),
            session_token: if self.session_token_env.trim().is_empty() {
                None
            } else {
                env(&self.session_token_env, false)?
            },
        })
    }

    /// The cache directory of a homed store.
    pub fn cache_dir_required(&self) -> Result<&Path, ConfigError> {
        self.cache_dir.as_deref().ok_or_else(|| {
            ConfigError::Invalid("[store] cache_dir is required for home = \"s3\"".into())
        })
    }

    pub fn homed_options(&self) -> agd_aex::HomedOptions {
        agd_aex::HomedOptions {
            durability: self.durability,
            cache_budget_bytes: self.cache_budget_bytes,
        }
    }
}

/// `[apperception]` in `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ApperceptionSettings {
    /// Keep a record of every decision (the user's words included, secrets redacted) in a
    /// History of the tenant's own store. It is never sent anywhere, never mounted and never
    /// part of a prompt; it is the future training and evaluation set. `false` stops writing.
    pub record: bool,
    /// Records older than this many days are dropped from the readable present.
    pub record_retention_days: u64,
    /// How long the routing decision waits for its classifier model before it takes the
    /// cautious choice (milliseconds).
    pub route_deadline_ms: u64,
    /// Observe and record whether each message is one of golem's commands in plain words
    /// (rules only, nothing is acted on).
    pub is_command: bool,
}

/// Records are kept this many days unless configured otherwise.
pub const DEFAULT_RECORD_RETENTION_DAYS: u64 = 180;
/// The routing classifier call's own timeout has always been this long.
pub const DEFAULT_ROUTE_DEADLINE_MS: u64 = 15_000;

impl Default for ApperceptionSettings {
    fn default() -> Self {
        Self {
            record: true,
            record_retention_days: DEFAULT_RECORD_RETENTION_DAYS,
            route_deadline_ms: DEFAULT_ROUTE_DEADLINE_MS,
            is_command: false,
        }
    }
}

/// `[telemetry]` in `config.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TelemetrySettings {
    /// Raw telemetry records are kept this many days; hourly and daily roll-ups are kept
    /// indefinitely.
    pub raw_retention_days: u64,
}

impl Default for TelemetrySettings {
    fn default() -> Self {
        Self {
            raw_retention_days: crate::telemetry::DEFAULT_RAW_RETENTION_DAYS,
        }
    }
}

impl Default for AgdConfig {
    fn default() -> Self {
        Self {
            default_model: default_model(),
            budget_tokens: default_budget_tokens(),
            midturn_keep_recent_steps: default_midturn_keep_recent_steps(),
            transport_retries: default_transport_retries(),
            transport_retry_backoff_ms: default_transport_retry_backoff_ms(),
            always_on_tools: default_always_on_tools(),
            interactive_tools: default_interactive_tools(),
            call_timeout_ms: default_call_timeout_ms(),
            elision: Default::default(),
            daily_budget_usd: None,
            idle_sleep_grace_ms: default_idle_sleep_grace_ms(),
            providers: ProvidersConfig::default(),
            decider: DeciderConfig::default(),
            effector: EffectorMode::default(),
            telemetry: TelemetrySettings::default(),
            apperception: ApperceptionSettings::default(),
            store: StoreSettings::default(),
            recall: RecallSettings::default(),
            concept_bridge: ConceptBridgeSettings::default(),
        }
    }
}

impl AgdConfig {
    /// Parse an [`AgdConfig`] from a TOML string and apply `AGD_MODEL`, `AGD_LOCAL_URL`,
    /// `AGD_FAST_MODEL`, `AGD_DEEP_MODEL`, and `AGD_ROUTER_MODEL` environment overrides if set.
    pub fn from_toml_str(s: &str) -> Result<Self, ConfigError> {
        let mut cfg: Self = toml::from_str(s)?;
        cfg.apply_env_overrides();
        Ok(cfg)
    }

    /// Load configuration from `path`, or return [`AgdConfig::default`] (with environment
    /// overrides applied) if `path` is `None` or the file does not exist.
    pub fn load_from_path_or_default(path: Option<&Path>) -> Result<Self, ConfigError> {
        let Some(p) = path else {
            let mut cfg = Self::default();
            cfg.apply_env_overrides();
            return Ok(cfg);
        };
        match fs::read_to_string(p) {
            Ok(contents) => Self::from_toml_str(&contents),
            Err(err) if err.kind() == ErrorKind::NotFound => {
                let mut cfg = Self::default();
                cfg.apply_env_overrides();
                Ok(cfg)
            }
            Err(err) => Err(ConfigError::Io(err)),
        }
    }

    /// Apply `AGD_MODEL`, `AGD_LOCAL_URL`, `AGD_FAST_MODEL`, `AGD_DEEP_MODEL`, and
    /// `AGD_ROUTER_MODEL` environment overrides when non-empty.
    pub fn apply_env_overrides(&mut self) {
        self.apply_env_overrides_with(|key| std::env::var(key).ok());
    }

    pub(crate) fn apply_env_overrides_with<F>(&mut self, mut get_env: F)
    where
        F: FnMut(&str) -> Option<String>,
    {
        let non_empty = |val: Option<String>| -> Option<String> {
            val.and_then(|s| {
                let trimmed = s.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            })
        };

        let explicit_local_url = non_empty(get_env("AGD_LOCAL_URL"));
        if let Some(model) = non_empty(get_env("AGD_MODEL")) {
            self.default_model = model;
        }
        if let Some(local_url) = &explicit_local_url {
            self.providers.local.base_url = local_url.clone();
        }
        if let Some(fast_model) = non_empty(get_env("AGD_FAST_MODEL")) {
            self.decider.fast_model = Some(fast_model);
        }
        if let Some(deep_model) = non_empty(get_env("AGD_DEEP_MODEL")) {
            self.decider.deep_model = Some(deep_model);
        }
        if let Some(router_model) = non_empty(get_env("AGD_ROUTER_MODEL")) {
            self.decider.router_model = Some(router_model);
        }
        if let Some(conceptd_url) = non_empty(get_env(crate::concept_bridge::CONCEPTD_URL_ENV)) {
            self.concept_bridge.enabled = true;
            self.concept_bridge.daemon_url = conceptd_url;
        }
        if let Some(bin) = non_empty(get_env("AGD_CONCEPTD_BIN")) {
            self.concept_bridge.conceptd_bin = PathBuf::from(bin);
        }
        if let Some(dir) = non_empty(get_env("AGD_CONCEPTD_STATE_DIR")) {
            self.concept_bridge.state_dir = Some(PathBuf::from(dir));
        }
        if self.concept_bridge.enabled
            && self.concept_bridge.route_local_via_proxy
            && explicit_local_url.is_none()
        {
            let base = self.concept_bridge.daemon_url.trim().trim_end_matches('/');
            let v1 = if base.ends_with("/v1") {
                base.to_string()
            } else {
                format!("{base}/v1")
            };
            self.providers.local.base_url = v1;
        }
    }

    /// Gather all non-empty API keys (`len >= 8` chars) from config fields and referenced
    /// environment variables so they can be registered in [`SecretRedactor`].
    pub fn collect_known_secrets(&self) -> Vec<String> {
        let mut secrets = Vec::new();
        collect_secret_pair(
            &self.providers.anthropic.api_key,
            Some(&self.providers.anthropic.api_key_env),
            &mut secrets,
        );
        collect_secret_pair(
            &self.providers.openai.api_key,
            Some(&self.providers.openai.api_key_env),
            &mut secrets,
        );
        collect_secret_pair(
            &self.providers.gemini.api_key,
            Some(&self.providers.gemini.api_key_env),
            &mut secrets,
        );
        collect_secret_pair(
            &self.providers.synthetic.api_key,
            Some(&self.providers.synthetic.api_key_env),
            &mut secrets,
        );
        collect_secret_pair(
            &self.providers.local.api_key,
            self.providers.local.api_key_env.as_deref(),
            &mut secrets,
        );
        secrets.sort();
        secrets.dedup();
        secrets
    }

    /// Build a [`SecretRedactor`] preloaded with [`Self::collect_known_secrets`] so the
    /// daemon's own API keys can never leak into `Present` or `History`.
    pub fn build_secret_redactor(&self) -> SecretRedactor {
        SecretRedactor::new(&self.collect_known_secrets())
    }

    /// Build a [`ModelRouter`] backed by `transport`, registering `local` unconditionally and
    /// each cloud provider whenever an API key is configured in TOML or environment.
    pub fn build_model_router(&self, transport: Arc<dyn HttpTransport>) -> ModelRouter {
        self.build_model_router_internal(transport, &VaultKeys::new())
    }

    /// Like [`Self::build_model_router`], with provider keys from the vault taking precedence.
    pub fn build_model_router_with_vault(
        &self,
        transport: Arc<dyn HttpTransport>,
        vault: &VaultKeys,
    ) -> ModelRouter {
        self.build_model_router_internal(transport, vault)
    }

    fn build_model_router_internal(
        &self,
        transport: Arc<dyn HttpTransport>,
        vault: &VaultKeys,
    ) -> ModelRouter {
        let mut router = ModelRouter::new(transport);

        for provider in PROVIDER_IDS {
            if let Some((key, _source)) = self.provider_key(provider, vault)
                && let Some((profile, aliases)) = self.provider_endpoint(provider, key)
            {
                router.register_endpoint(profile);
                for (alias, model) in aliases {
                    router.register_alias(alias, provider, model);
                }
            }
        }

        if self.effector == EffectorMode::Local && let Some(cli) = &self.providers.codex {
            router.register_endpoint(EndpointProfile::new(
                "codex",
                ProviderId::Codex,
                Arc::new(agd_providers::codex::CodexCli(cli.executable.clone())),
                LocalSlotPolicy::UnboundedPool,
            ));
            if let Some(model) = parse_model_spec(&self.default_model)
                && model.provider == ProviderId::Codex
            {
                router.register_alias(self.default_model.clone(), "codex", model.clone());
                router.register_alias("default", "codex", model);
            }
        }

        // Local ChatCompletions endpoint is always registered (works with zero cloud keys).
        let mut local_cfg = ChatCompletionsConfig::llama_cpp(&self.providers.local.base_url);
        local_cfg.api_key = resolve_api_key(
            &self.providers.local.api_key,
            self.providers.local.api_key_env.as_deref(),
        );
        let local_policy = if self.providers.local.n_parallel >= 2 {
            LocalSlotPolicy::MultiSlot {
                n_parallel: self.providers.local.n_parallel,
            }
        } else if self.providers.local.single_slot_allow_eviction {
            LocalSlotPolicy::SingleSlotAllowEviction
        } else {
            LocalSlotPolicy::SingleSlotFailFast
        };
        router.register_endpoint(EndpointProfile::new(
            ENDPOINT_LOCAL,
            ProviderId::Local,
            Arc::new(ChatCompletionsDialect::new(local_cfg)),
            local_policy,
        ));
        router.register_alias(
            "local",
            ENDPOINT_LOCAL,
            ModelId::new(ProviderId::Local, "default"),
        );
        router.register_alias(
            "local:default",
            ENDPOINT_LOCAL,
            ModelId::new(ProviderId::Local, "default"),
        );
        if let Some(model_id) = parse_model_spec(&self.default_model)
            && model_id.provider == ProviderId::Local
        {
            router.register_alias(self.default_model.clone(), ENDPOINT_LOCAL, model_id.clone());
            router.register_alias("default", ENDPOINT_LOCAL, model_id);
        }

        router
    }

    /// The key to use for cloud `provider` and where it comes from: the vault first, then
    /// `api_key` in `config.toml` (`"config"`), then the environment variable (`"env"`).
    pub fn provider_key(&self, provider: &str, vault: &VaultKeys) -> Option<(String, &'static str)> {
        self.provider_key_with(provider, vault, &VaultKeys::new())
    }

    /// [`Self::provider_key`] with the keys of the secrets file (`golem`'s `secrets.toml`, a
    /// secret marked `provider = "<id>"`; local daemon only) between the vault and
    /// `config.toml`: vault, then `"secrets file"`, then `"config"`, then `"env"`.
    pub fn provider_key_with(
        &self,
        provider: &str,
        vault: &VaultKeys,
        secrets_file: &VaultKeys,
    ) -> Option<(String, &'static str)> {
        if let Some(secret) = vault.get(provider) {
            return Some((secret.expose().to_string(), "vault"));
        }
        if let Some(secret) = secrets_file.get(provider) {
            return Some((secret.expose().to_string(), "secrets file"));
        }
        self.config_or_env_key(provider)
    }

    /// The key from `config.toml` or the environment only (what remains after the vault entry is
    /// cleared), with its source.
    pub fn config_or_env_key(&self, provider: &str) -> Option<(String, &'static str)> {
        let (explicit, env) = self.provider_key_fields(provider)?;
        if let Some(key) = explicit.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return Some((key.to_string(), "config"));
        }
        resolve_api_key(&None, Some(env)).map(|k| (k, "env"))
    }

    fn provider_key_fields(&self, provider: &str) -> Option<(&Option<String>, &str)> {
        Some(match provider {
            ENDPOINT_ANTHROPIC => (
                &self.providers.anthropic.api_key,
                self.providers.anthropic.api_key_env.as_str(),
            ),
            ENDPOINT_OPENAI => (
                &self.providers.openai.api_key,
                self.providers.openai.api_key_env.as_str(),
            ),
            ENDPOINT_GEMINI => (
                &self.providers.gemini.api_key,
                self.providers.gemini.api_key_env.as_str(),
            ),
            ENDPOINT_SYNTHETIC => (
                &self.providers.synthetic.api_key,
                self.providers.synthetic.api_key_env.as_str(),
            ),
            _ => return None,
        })
    }

    /// The configured `default_model` when it belongs to cloud `provider`.
    pub fn provider_default_model(&self, provider: &str) -> Option<String> {
        let model = parse_model_spec(&self.default_model)?;
        (provider_endpoint_id(model.provider) == Some(provider)).then(|| self.default_model.clone())
    }

    /// Build cloud `provider`'s endpoint and every alias routed to it (including `default` and
    /// the configured `default_model` string when that model belongs to this provider) for `key`.
    /// `None` for an unknown provider id.
    pub fn provider_endpoint(
        &self,
        provider: &str,
        key: String,
    ) -> Option<(EndpointProfile, Vec<(String, ModelId)>)> {
        let (profile, mut aliases) = match provider {
            ENDPOINT_ANTHROPIC => {
                let mut cfg = AnthropicConfig::anthropic(key);
                cfg.base_url = self.providers.anthropic.base_url.clone();
                (
                    EndpointProfile::new(
                        ENDPOINT_ANTHROPIC,
                        ProviderId::Anthropic,
                        Arc::new(AnthropicDialect::new(cfg)),
                        LocalSlotPolicy::UnboundedPool,
                    ),
                    anthropic_aliases(),
                )
            }
            ENDPOINT_OPENAI => {
                let mut cfg = OpenAiResponsesConfig::new(key);
                cfg.base_url = normalize_openai_responses_url(&self.providers.openai.base_url);
                (
                    EndpointProfile::new(
                        ENDPOINT_OPENAI,
                        ProviderId::OpenAi,
                        Arc::new(OpenAiResponsesDialect::new(cfg)),
                        LocalSlotPolicy::UnboundedPool,
                    ),
                    openai_aliases(),
                )
            }
            ENDPOINT_GEMINI => {
                let mut cfg = GeminiConfig::new(key);
                cfg.base_url = self.providers.gemini.base_url.clone();
                (
                    EndpointProfile::new(
                        ENDPOINT_GEMINI,
                        ProviderId::Gemini,
                        Arc::new(GeminiDialect::new(cfg)),
                        LocalSlotPolicy::UnboundedPool,
                    ),
                    gemini_aliases(),
                )
            }
            ENDPOINT_SYNTHETIC => {
                let dialect: Arc<dyn agd_providers::ProviderDialect> =
                    if self.providers.synthetic.use_anthropic_dialect {
                        let mut cfg = AnthropicConfig::synthetic(key);
                        cfg.base_url = self.providers.synthetic.anthropic_base_url.clone();
                        Arc::new(AnthropicDialect::new(cfg))
                    } else {
                        let mut cfg = ChatCompletionsConfig::synthetic(key);
                        cfg.base_url = self.providers.synthetic.openai_base_url.clone();
                        Arc::new(ChatCompletionsDialect::new(cfg))
                    };
                (
                    EndpointProfile::new(
                        ENDPOINT_SYNTHETIC,
                        ProviderId::Synthetic,
                        dialect,
                        LocalSlotPolicy::UnboundedPool,
                    ),
                    synthetic_aliases(),
                )
            }
            _ => return None,
        };
        // Bind `default` and the configured `default_model` string when it is this provider's.
        if let Some(model_id) = parse_model_spec(&self.default_model)
            && provider_endpoint_id(model_id.provider) == Some(provider)
        {
            aliases.push((self.default_model.clone(), model_id.clone()));
            aliases.push(("default".to_string(), model_id));
        }
        Some((profile, aliases))
    }

    /// The built-in `(alias, model)` pairs of cloud `provider`, available with or without a key.
    pub fn builtin_aliases(&self, provider: &str) -> Vec<(String, ModelId)> {
        self.provider_endpoint(provider, String::new())
            .map(|(_, aliases)| aliases)
            .unwrap_or_default()
    }

    /// Where `provider`'s model catalogue is listed: the listing shape and the configured base
    /// URL its dialect posts to.
    pub fn provider_catalogue(&self, provider: &str) -> Option<(CatalogueKind, String)> {
        Some(match provider {
            ENDPOINT_ANTHROPIC => (CatalogueKind::Anthropic, self.providers.anthropic.base_url.clone()),
            ENDPOINT_OPENAI => (
                CatalogueKind::OpenAi,
                normalize_openai_responses_url(&self.providers.openai.base_url),
            ),
            ENDPOINT_GEMINI => (CatalogueKind::Gemini, self.providers.gemini.base_url.clone()),
            ENDPOINT_SYNTHETIC => {
                (CatalogueKind::Synthetic, self.providers.synthetic.openai_base_url.clone())
            }
            _ => return None,
        })
    }

    /// Warnings about `default_model`: unparseable spec, or its provider has no API key.
    /// Never contains key values.
    pub fn default_model_warnings(&self) -> Vec<String> {
        self.default_model_warnings_with_vault(&VaultKeys::new())
    }

    /// [`Self::default_model_warnings`] counting keys held in the vault.
    pub fn default_model_warnings_with_vault(&self, vault: &VaultKeys) -> Vec<String> {
        let spec = &self.default_model;
        let Some(model) = parse_model_spec(spec) else {
            return vec![format!(
                "default_model \"{spec}\" is not a known model spec"
            )];
        };
        let Some(name) = provider_endpoint_id(model.provider) else {
            return Vec::new();
        };
        if self.provider_key(name, vault).is_some() {
            return Vec::new();
        }
        let env = self.provider_key_fields(name).map(|(_, env)| env).unwrap_or_default();
        vec![format!(
            "default_model \"{spec}\" needs provider {name}, but no API key is configured \
             (set {env} or providers.{name}.api_key)"
        )]
    }

    /// Build a production [`ModelRouter`] backed by [`CurlTransport`].
    pub fn build_live_model_router(&self) -> ModelRouter {
        self.build_model_router_internal(Arc::new(CurlTransport::default()), &VaultKeys::new())
    }

    /// Like [`Self::build_live_model_router`], with provider keys from the vault.
    pub fn build_live_model_router_with_vault(&self, vault: &VaultKeys) -> ModelRouter {
        self.build_model_router_internal(Arc::new(CurlTransport::default()), vault)
    }
}

const KNOWN_PROVIDER_SECTIONS: [&str; 6] = ["codex", "anthropic", "openai", "gemini", "synthetic", "local"];

/// Warnings for `[providers.<name>]` tables in raw config TOML that this build does not know.
pub fn unknown_provider_section_warnings(raw_toml: &str) -> Vec<String> {
    let Ok(value) = toml::from_str::<toml::Value>(raw_toml) else {
        return Vec::new();
    };
    let Some(providers) = value.get("providers").and_then(toml::Value::as_table) else {
        return Vec::new();
    };
    providers
        .keys()
        .filter(|k| !KNOWN_PROVIDER_SECTIONS.contains(&k.as_str()))
        .map(|k| format!("unknown provider section \"{k}\" in config.toml is ignored"))
        .collect()
}

/// Default `config.toml` path (`~/.config/agathodaemon/config.toml`).
pub fn default_config_path() -> PathBuf {
    xdg_config_file("config.toml")
}

/// Default `hooks.toml` path (`~/.config/agathodaemon/hooks.toml`).
pub fn default_hooks_path() -> PathBuf {
    xdg_config_file("hooks.toml")
}

fn xdg_config_file(filename: &str) -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
        PathBuf::from(dir).join("agathodaemon").join(filename)
    } else if let Some(home) = std::env::var_os("HOME").filter(|s| !s.is_empty()) {
        PathBuf::from(home)
            .join(".config")
            .join("agathodaemon")
            .join(filename)
    } else {
        PathBuf::from(filename)
    }
}

fn collect_secret_pair(explicit: &Option<String>, env_var: Option<&str>, out: &mut Vec<String>) {
    if let Some(key) = explicit.as_deref().map(str::trim)
        && key.chars().count() >= 8
    {
        out.push(key.to_string());
    }
    if let Some(var_name) = env_var.map(str::trim).filter(|s| !s.is_empty())
        && let Ok(val) = std::env::var(var_name)
    {
        let trimmed = val.trim();
        if trimmed.chars().count() >= 8 {
            out.push(trimmed.to_string());
        }
    }
}

fn resolve_api_key(explicit: &Option<String>, env_var: Option<&str>) -> Option<String> {
    if let Some(key) = explicit.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(key.to_string());
    }
    if let Some(var_name) = env_var.map(str::trim).filter(|s| !s.is_empty())
        && let Ok(val) = std::env::var(var_name)
    {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn normalize_openai_responses_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.ends_with("/responses") {
        trimmed.to_string()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/responses")
    } else {
        format!("{trimmed}/v1/responses")
    }
}

/// Aliases for a provider's own models: `(alias, model)`. The synthetic list is live at
/// `GET https://api.synthetic.new/openai/v1/models`.
fn anthropic_aliases() -> Vec<(String, ModelId)> {
    let models = [
        ("sonnet", "claude-sonnet-4-5"),
        ("opus", "claude-opus-4-1"),
        ("haiku", "claude-haiku-4-5"),
    ];
    let mut out = Vec::new();
    for (short, full) in models {
        let model = ModelId::new(ProviderId::Anthropic, full);
        out.push((short.to_string(), model.clone()));
        out.push((format!("anthropic:{full}"), model));
    }
    out.push((
        "anthropic:claude-sonnet-4-6".to_string(),
        ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-6"),
    ));
    out
}

fn openai_aliases() -> Vec<(String, ModelId)> {
    let mut out = Vec::new();
    for name in ["gpt-4o", "gpt-4.1", "gpt-5", "o3"] {
        let model = ModelId::new(ProviderId::OpenAi, name);
        out.push((name.to_string(), model.clone()));
        out.push((format!("openai:{name}"), model));
    }
    out
}

fn gemini_aliases() -> Vec<(String, ModelId)> {
    let pro = ModelId::new(ProviderId::Gemini, "gemini-2.5-pro");
    let flash = ModelId::new(ProviderId::Gemini, "gemini-2.5-flash");
    vec![
        ("gemini".to_string(), pro.clone()),
        ("gemini-pro".to_string(), pro.clone()),
        ("gemini:gemini-2.5-pro".to_string(), pro),
        ("gemini-flash".to_string(), flash.clone()),
        ("gemini:gemini-2.5-flash".to_string(), flash),
    ]
}

/// Short Synthetic aliases: `(alias, model string sent to the API)`.
const SYNTHETIC_SHORT_ALIASES: [(&str, &str); 6] = [
    ("syn-large", "syn:large:text"),
    ("syn-small", "syn:small:text"),
    ("flash", "syn:small:text"),
    ("kimi", "hf:moonshotai/Kimi-K3.1-Pro"),
    ("glm", "hf:zai-org/GLM-5.3"),
    ("deepseek", "hf:deepseek-ai/DeepSeek-V4.1-Flash-1017"),
];

/// Synthetic's own stable aliases, sent verbatim as the model string.
const SYNTHETIC_STABLE_MODELS: [&str; 4] = [
    "syn:large:text",
    "syn:small:text",
    "syn:large:vision",
    "syn:small:vision",
];

fn synthetic_aliases() -> Vec<(String, ModelId)> {
    let mut out = Vec::new();
    let mut register = |alias: String, full: &str| {
        out.push((alias, ModelId::new(ProviderId::Synthetic, full)));
    };
    for (short, full) in SYNTHETIC_SHORT_ALIASES {
        register(short.to_string(), full);
        register(format!("synthetic:{full}"), full);
        if full.starts_with("hf:") {
            register(full.to_string(), full);
        }
    }
    for full in SYNTHETIC_STABLE_MODELS {
        register(full.to_string(), full);
        register(format!("synthetic:{full}"), full);
    }
    out
}

/// The full `provider:model` form of a model (`synthetic:hf:zai-org/GLM-5.3`).
pub fn canonical_spec(model: &ModelId) -> String {
    let provider = match model.provider {
        ProviderId::Anthropic => ENDPOINT_ANTHROPIC,
        ProviderId::OpenAi => ENDPOINT_OPENAI,
        ProviderId::Codex => "codex",
        ProviderId::Gemini => ENDPOINT_GEMINI,
        ProviderId::Synthetic => ENDPOINT_SYNTHETIC,
        ProviderId::Local | ProviderId::Agy => ENDPOINT_LOCAL,
    };
    format!("{provider}:{}", model.model)
}

/// The router endpoint id (= provider id) of a cloud provider; `None` for `local`.
fn provider_endpoint_id(provider: ProviderId) -> Option<&'static str> {
    match provider {
        ProviderId::Anthropic => Some(ENDPOINT_ANTHROPIC),
        ProviderId::OpenAi => Some(ENDPOINT_OPENAI),
        ProviderId::Gemini => Some(ENDPOINT_GEMINI),
        ProviderId::Synthetic => Some(ENDPOINT_SYNTHETIC),
        ProviderId::Codex | ProviderId::Local | ProviderId::Agy => None,
    }
}

/// Parse a `provider:model` spec or short alias into a [`ModelId`]; `None` when the spec is empty
/// or names an unknown provider prefix.
///
/// Synthetic rules: `synthetic:<anything>` keeps `<anything>` verbatim; bare `hf:...`,
/// `syn:large:...` and `syn:small:...` are Synthetic model strings sent whole; other `syn:<x>`
/// is a provider prefix.
pub fn parse_model_spec(spec: &str) -> Option<ModelId> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("hf:")
        || lower.starts_with("syn:large:")
        || lower.starts_with("syn:small:")
    {
        return Some(ModelId::new(ProviderId::Synthetic, trimmed));
    }
    if let Some((provider_raw, model_name)) = trimmed.split_once(':') {
        let model_name = model_name.trim();
        if model_name.is_empty() {
            return None;
        }
        let provider = match provider_raw.trim().to_ascii_lowercase().as_str() {
            "anthropic" => ProviderId::Anthropic,
            "openai" => ProviderId::OpenAi,
            "codex" => ProviderId::Codex,
            "gemini" => ProviderId::Gemini,
            "synthetic" | "syn" => ProviderId::Synthetic,
            "local" => ProviderId::Local,
            _ => return None,
        };
        return Some(ModelId::new(provider, model_name));
    }

    if let Some((_, full)) = SYNTHETIC_SHORT_ALIASES
        .iter()
        .find(|(short, _)| *short == lower)
    {
        return Some(ModelId::new(ProviderId::Synthetic, *full));
    }
    let resolved = match lower.as_str() {
        "sonnet" => ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-5"),
        "opus" => ModelId::new(ProviderId::Anthropic, "claude-opus-4-1"),
        "haiku" => ModelId::new(ProviderId::Anthropic, "claude-haiku-4-5"),
        "gpt-4o" => ModelId::new(ProviderId::OpenAi, "gpt-4o"),
        "gpt-4.1" => ModelId::new(ProviderId::OpenAi, "gpt-4.1"),
        "gpt-5" => ModelId::new(ProviderId::OpenAi, "gpt-5"),
        "o3" => ModelId::new(ProviderId::OpenAi, "o3"),
        "gemini" | "gemini-pro" => ModelId::new(ProviderId::Gemini, "gemini-2.5-pro"),
        "gemini-flash" => ModelId::new(ProviderId::Gemini, "gemini-2.5-flash"),
        "gemini-flash-lite" | "gemini-lite" => {
            ModelId::new(ProviderId::Gemini, "gemini-2.5-flash-lite")
        }
        "local" => ModelId::new(ProviderId::Local, "default"),
        _ if lower.starts_with("claude-") => ModelId::new(ProviderId::Anthropic, trimmed),
        _ if lower.starts_with("gpt-") || lower.starts_with("o3") || lower.starts_with("o4") => {
            ModelId::new(ProviderId::OpenAi, trimmed)
        }
        _ if lower.starts_with("gemini-") => ModelId::new(ProviderId::Gemini, trimmed),
        _ => ModelId::new(ProviderId::Local, trimmed),
    };
    Some(resolved)
}

#[cfg(test)]
mod tests {
    #[test]
    fn effector_mode_defaults_to_local_and_parses_client() {
        use super::*;
        assert_eq!(AgdConfig::default().effector, EffectorMode::Local);
        assert_eq!(AgdConfig::from_toml_str("").unwrap().effector, EffectorMode::Local);
        let cfg = AgdConfig::from_toml_str("effector = \"client\"\n").unwrap();
        assert_eq!(cfg.effector, EffectorMode::Client);
        assert_eq!(
            AgdConfig::from_toml_str("effector = \"local\"\n").unwrap().effector,
            EffectorMode::Local
        );
        assert!(AgdConfig::from_toml_str("effector = \"remote\"\n").is_err());
    }

    use super::*;
    use agd_core::resolve::{PromptPlan, RebaseTrigger, SystemBlock};
    use agd_core::schema::{ContentBlock, MessageRole, TaintLevel};
    use agd_core::wire::WireMessage;
    use agd_providers::router::CallerRole;
    use agd_providers::{GenerateOptions, MockTransport, ProviderError};
    use tempfile::TempDir;

    fn minimal_plan(prompt: &str) -> PromptPlan {
        PromptPlan {
            tools: Vec::new(),
            system_blocks: vec![SystemBlock {
                text: "System".into(),
                cache_breakpoint: None,
            }],
            messages: vec![WireMessage::new(
                MessageRole::User,
                vec![ContentBlock::Text {
                    text: prompt.to_string(),
                }],
            )],
            estimated_tokens: 16,
            effective_taint: TaintLevel::TrustedUser,
            rebase_trigger: RebaseTrigger::None,
            manifest: String::new(),
            bp1_active: false,
            bp2_active: false,
            bp3_message_index: None,
        }
    }

    #[test]
    fn codex_uses_the_cli_only_on_an_opted_in_local_daemon() {
        let mut cfg = AgdConfig::from_toml_str(
            r#"default_model = "codex:example"
[providers.codex]
executable = "/usr/bin/codex""#,
        ).unwrap();
        let router = cfg.build_live_model_router();
        let (_, model) = router.resolve_alias("default").unwrap();
        assert_eq!(model.provider, ProviderId::Codex);
        assert_eq!(canonical_spec(&model), "codex:example");
        cfg.effector = EffectorMode::Client;
        assert!(cfg.build_live_model_router().resolve_alias("codex:example").is_err());
        assert!(AgdConfig::default().build_live_model_router().endpoint("codex").is_none());
    }

    #[test]
    fn synthetic_model_specs_parse_verbatim() {
        let syn = |m: &str| Some(ModelId::new(ProviderId::Synthetic, m));
        assert_eq!(
            parse_model_spec("synthetic:syn:large:text"),
            syn("syn:large:text")
        );
        assert_eq!(
            parse_model_spec("synthetic:hf:zai-org/GLM-5.3"),
            syn("hf:zai-org/GLM-5.3")
        );
        assert_eq!(
            parse_model_spec("syn:small:vision"),
            syn("syn:small:vision")
        );
        assert_eq!(parse_model_spec("syn:large:text"), syn("syn:large:text"));
        assert_eq!(
            parse_model_spec("hf:moonshotai/Kimi-K3.1-Pro"),
            syn("hf:moonshotai/Kimi-K3.1-Pro")
        );
        assert_eq!(parse_model_spec("syn-large"), syn("syn:large:text"));
        assert_eq!(parse_model_spec("syn-small"), syn("syn:small:text"));
        assert_eq!(parse_model_spec("flash"), syn("syn:small:text"));
        assert_eq!(parse_model_spec("kimi"), syn("hf:moonshotai/Kimi-K3.1-Pro"));
        assert_eq!(parse_model_spec("glm"), syn("hf:zai-org/GLM-5.3"));
        assert_eq!(
            parse_model_spec("deepseek"),
            syn("hf:deepseek-ai/DeepSeek-V4.1-Flash-1017")
        );
        // Other `syn:<x>` stays a provider prefix.
        assert_eq!(parse_model_spec("syn:custom"), syn("custom"));
        assert_eq!(parse_model_spec("agy:gemini-3"), None);
        assert_eq!(parse_model_spec(""), None);
    }

    #[test]
    fn synthetic_aliases_register_with_verbatim_models() {
        let cfg = AgdConfig {
            providers: ProvidersConfig {
                synthetic: SyntheticProviderConfig {
                    api_key: Some("syn-test-key-123456789".into()),
                    ..SyntheticProviderConfig::default()
                },
                ..ProvidersConfig::default()
            },
            ..AgdConfig::default()
        };
        let router = cfg.build_model_router(Arc::new(MockTransport::default()));
        for alias in ["syn-large", "syn:large:text", "synthetic:syn:large:text"] {
            let (_, model) = router.resolve_alias(alias).unwrap();
            assert_eq!(model.model, "syn:large:text", "{alias}");
        }
        for alias in ["flash", "syn-small", "default"] {
            let (_, model) = router.resolve_alias(alias).unwrap();
            assert_eq!(model.model, "syn:small:text", "{alias}");
        }
        let (_, model) = router.resolve_alias("glm").unwrap();
        assert_eq!(model.model, "hf:zai-org/GLM-5.3");
    }

    #[test]
    fn default_model_warnings_detect_bad_spec_and_missing_key() {
        let mut cfg = AgdConfig::default();
        cfg.providers.synthetic.api_key_env = "AGD_TEST_UNSET_SYNTHETIC_KEY".into();
        // Default model is synthetic and no key is set.
        assert_eq!(
            cfg.default_model_warnings(),
            vec![
                "default_model \"synthetic:syn:small:text\" needs provider synthetic, but no API \
                 key is configured (set AGD_TEST_UNSET_SYNTHETIC_KEY or providers.synthetic.api_key)"
            ]
        );
        cfg.providers.synthetic.api_key = Some("secret-value-xyz".into());
        assert!(cfg.default_model_warnings().is_empty());

        cfg.default_model = "agy:gemini-3".into();
        let w = cfg.default_model_warnings();
        assert_eq!(
            w,
            vec!["default_model \"agy:gemini-3\" is not a known model spec"]
        );
        assert!(!w.concat().contains("secret-value-xyz"));

        cfg.default_model = "local".into();
        assert!(cfg.default_model_warnings().is_empty());
    }

    #[test]
    fn unknown_provider_sections_are_reported() {
        let raw = "[providers.agy]\napi_key = \"x\"\n[providers.synthetic]\n[providers.local]\n";
        assert_eq!(
            unknown_provider_section_warnings(raw),
            vec!["unknown provider section \"agy\" in config.toml is ignored"]
        );
        assert!(unknown_provider_section_warnings("default_model = \"local\"").is_empty());
        assert!(unknown_provider_section_warnings("not toml [[").is_empty());
    }

    #[test]
    fn defaults_and_toml_parsing_cover_all_fields() {
        let def = AgdConfig::default();
        assert_eq!(def.default_model, "synthetic:syn:small:text");
        assert_eq!(def.budget_tokens, 128_000);
        assert!(def.daily_budget_usd.is_none());
        assert_eq!(def.idle_sleep_grace_ms, 30_000);
        assert_eq!(def.providers.anthropic.api_key_env, "ANTHROPIC_API_KEY");
        assert_eq!(def.providers.anthropic.base_url, "https://api.anthropic.com");
        assert_eq!(def.providers.openai.api_key_env, "OPENAI_API_KEY");
        assert_eq!(def.providers.openai.base_url, "https://api.openai.com");
        assert_eq!(def.providers.gemini.api_key_env, "GEMINI_API_KEY");
        assert_eq!(
            def.providers.gemini.base_url,
            "https://generativelanguage.googleapis.com"
        );
        assert_eq!(def.providers.synthetic.api_key_env, "SYNTHETIC_API_KEY");
        assert_eq!(
            def.providers.synthetic.anthropic_base_url,
            "https://api.synthetic.new/anthropic"
        );
        assert_eq!(
            def.providers.synthetic.openai_base_url,
            "https://api.synthetic.new/openai/v1"
        );
        assert!(def.providers.synthetic.use_anthropic_dialect);
        assert_eq!(def.providers.local.base_url, "http://127.0.0.1:8080/v1");
        assert_eq!(def.providers.local.n_parallel, 2);
        assert!(!def.providers.local.single_slot_allow_eviction);

        let toml_src = r#"
default_model = "local:qwen3-32b"
budget_tokens = 64000
daily_budget_usd = 12.5
idle_sleep_grace_ms = 45000

[providers.anthropic]
api_key = "custom-anthropic-key-123"

[providers.synthetic]
use_anthropic_dialect = false

[providers.local]
base_url = "http://127.0.0.1:9090/v1"
n_parallel = 1
single_slot_allow_eviction = true
"#;
        let parsed = AgdConfig::from_toml_str(toml_src).unwrap();
        assert_eq!(parsed.default_model, "local:qwen3-32b");
        assert_eq!(parsed.budget_tokens, 64_000);
        assert!((parsed.daily_budget_usd.unwrap() - 12.5).abs() < 1e-12);
        assert_eq!(parsed.idle_sleep_grace_ms, 45_000);
        assert_eq!(
            parsed.providers.anthropic.api_key.as_deref(),
            Some("custom-anthropic-key-123")
        );
        // Unspecified fields retain defaults
        assert_eq!(parsed.providers.anthropic.api_key_env, "ANTHROPIC_API_KEY");
        assert!(!parsed.providers.synthetic.use_anthropic_dialect);
        assert_eq!(parsed.providers.local.base_url, "http://127.0.0.1:9090/v1");
        assert_eq!(parsed.providers.local.n_parallel, 1);
        assert!(parsed.providers.local.single_slot_allow_eviction);
    }

    #[test]
    fn load_from_path_or_default_handles_missing_and_malformed_files() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("does_not_exist.toml");

        let from_none = AgdConfig::load_from_path_or_default(None).unwrap();
        assert_eq!(from_none.budget_tokens, 128_000);

        let from_missing = AgdConfig::load_from_path_or_default(Some(&missing)).unwrap();
        assert_eq!(from_missing.budget_tokens, 128_000);

        let malformed = dir.path().join("bad.toml");
        fs::write(&malformed, "budget_tokens = \"not-an-integer\"").unwrap();
        let err = AgdConfig::load_from_path_or_default(Some(&malformed)).unwrap_err();
        assert!(matches!(err, ConfigError::Toml(_)));
    }

    #[test]
    fn build_secret_redactor_redacts_configured_api_keys() {
        let cfg = AgdConfig {
            providers: ProvidersConfig {
                anthropic: AnthropicProviderConfig {
                    api_key: Some("custom_ant_secret_987654".into()),
                    ..AnthropicProviderConfig::default()
                },
                openai: OpenAiProviderConfig {
                    api_key: Some("custom_oai_secret_112233".into()),
                    ..OpenAiProviderConfig::default()
                },
                gemini: GeminiProviderConfig {
                    api_key: Some("custom_gem_secret_445566".into()),
                    ..GeminiProviderConfig::default()
                },
                synthetic: SyntheticProviderConfig {
                    api_key: Some("custom_syn_secret_778899".into()),
                    ..SyntheticProviderConfig::default()
                },
                local: LocalProviderConfig {
                    api_key: Some("short".into()), // < 8 chars, ignored
                    ..LocalProviderConfig::default()
                },
                ..ProvidersConfig::default()
            },
            ..AgdConfig::default()
        };

        let secrets = cfg.collect_known_secrets();
        assert!(secrets.contains(&"custom_ant_secret_987654".to_string()));
        assert!(secrets.contains(&"custom_oai_secret_112233".to_string()));
        assert!(secrets.contains(&"custom_gem_secret_445566".to_string()));
        assert!(secrets.contains(&"custom_syn_secret_778899".to_string()));
        assert!(!secrets.contains(&"short".to_string()));

        let redactor = cfg.build_secret_redactor();
        let res = redactor.redact(
            "keys: custom_ant_secret_987654 and custom_syn_secret_778899; keep short",
        );
        assert_eq!(res.count, 2);
        assert!(!res.text.contains("custom_ant_secret_987654"));
        assert!(!res.text.contains("custom_syn_secret_778899"));
        assert!(res.text.contains("keep short"));
    }

    #[tokio::test]
    async fn build_model_router_configures_local_slot_policies_and_cloud_endpoints() {
        // 1. MultiSlot when n_parallel >= 2 and zero cloud keys
        let local_only_cfg = AgdConfig {
            default_model: "local:qwen3-32b".into(),
            providers: ProvidersConfig {
                anthropic: AnthropicProviderConfig {
                    api_key_env: "AGD_TEST_MISSING_ENV_KEY_1".into(),
                    ..AnthropicProviderConfig::default()
                },
                openai: OpenAiProviderConfig {
                    api_key_env: "AGD_TEST_MISSING_ENV_KEY_2".into(),
                    ..OpenAiProviderConfig::default()
                },
                gemini: GeminiProviderConfig {
                    api_key_env: "AGD_TEST_MISSING_ENV_KEY_3".into(),
                    ..GeminiProviderConfig::default()
                },
                synthetic: SyntheticProviderConfig {
                    api_key_env: "AGD_TEST_MISSING_ENV_KEY_4".into(),
                    ..SyntheticProviderConfig::default()
                },
                local: LocalProviderConfig {
                    n_parallel: 4,
                    ..LocalProviderConfig::default()
                },
                ..ProvidersConfig::default()
            },
            ..AgdConfig::default()
        };

        let mock = Arc::new(MockTransport::new());
        mock.push_sse_chunks([
            "data: {\"choices\":[{\"delta\":{\"content\":\"local ok\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n",
        ]);

        let router = local_only_cfg.build_model_router(mock.clone());
        assert_eq!(
            router.endpoint("local").unwrap().slot_policy,
            LocalSlotPolicy::MultiSlot { n_parallel: 4 }
        );
        assert!(router.endpoint("anthropic").is_none());

        let resp = router
            .generate(
                "default",
                CallerRole::Continuum,
                &minimal_plan("hello"),
                &GenerateOptions::default(),
                &mut |_| {},
            )
            .await
            .unwrap();
        assert_eq!(
            resp.blocks,
            vec![ContentBlock::Text {
                text: "local ok".into()
            }]
        );
        let recorded = mock.take_recorded();
        let body: serde_json::Value = serde_json::from_slice(&recorded[0].body).unwrap();
        assert_eq!(body["model"], "qwen3-32b");
        assert_eq!(body["id_slot"], 0);

        // 2. SingleSlotFailFast when n_parallel <= 1 and single_slot_allow_eviction == false
        let mut fail_fast_cfg = local_only_cfg.clone();
        fail_fast_cfg.providers.local.n_parallel = 1;
        fail_fast_cfg.providers.local.single_slot_allow_eviction = false;

        let router_ff = fail_fast_cfg.build_model_router(Arc::new(MockTransport::new()));
        assert_eq!(
            router_ff.endpoint("local").unwrap().slot_policy,
            LocalSlotPolicy::SingleSlotFailFast
        );
        let _held = router_ff
            .acquire_slot("local", CallerRole::Continuum)
            .await
            .unwrap();
        let busy_err = router_ff
            .acquire_slot("local", CallerRole::SideCallOrSubagent)
            .await
            .unwrap_err();
        assert!(matches!(
            busy_err,
            ProviderError::SlotBusy { ref endpoint } if endpoint == "local"
        ));

        // 3. SingleSlotAllowEviction + all cloud endpoints registered when keys are configured
        let full_cfg = AgdConfig {
            providers: ProvidersConfig {
                anthropic: AnthropicProviderConfig {
                    api_key: Some("sk-ant-test-key-123456".into()),
                    ..AnthropicProviderConfig::default()
                },
                openai: OpenAiProviderConfig {
                    api_key: Some("sk-proj-test-key-123456".into()),
                    ..OpenAiProviderConfig::default()
                },
                gemini: GeminiProviderConfig {
                    api_key: Some("AIzaSyTestKey1234567890".into()),
                    ..GeminiProviderConfig::default()
                },
                synthetic: SyntheticProviderConfig {
                    api_key: Some("syn-test-key-123456789".into()),
                    ..SyntheticProviderConfig::default()
                },
                local: LocalProviderConfig {
                    n_parallel: 1,
                    single_slot_allow_eviction: true,
                    ..LocalProviderConfig::default()
                },
                ..ProvidersConfig::default()
            },
            ..AgdConfig::default()
        };

        let cloud_mock = Arc::new(MockTransport::new());
        cloud_mock.push_sse_chunks([
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"model\":\"claude-sonnet-4-5\",\"role\":\"assistant\",\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"cloud ok\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ]);

        let full_router = full_cfg.build_model_router(cloud_mock.clone());
        assert_eq!(
            full_router.endpoint("local").unwrap().slot_policy,
            LocalSlotPolicy::SingleSlotAllowEviction
        );
        assert!(full_router.endpoint("anthropic").is_some());
        assert!(full_router.endpoint("openai").is_some());
        assert!(full_router.endpoint("gemini").is_some());
        assert!(full_router.endpoint("synthetic").is_some());

        // Check normalized OpenAI Responses endpoint URL via resolve_alias + build_request
        let (oai_ep, oai_model) = full_router.resolve_alias("openai:gpt-4o").unwrap();
        let oai_req = oai_ep
            .dialect
            .build_request(&oai_model.model, &minimal_plan("hi"), &GenerateOptions::default())
            .unwrap();
        assert_eq!(oai_req.url, "https://api.openai.com/v1/responses");

        let ant_resp = full_router
            .generate(
                "default",
                CallerRole::Continuum,
                &minimal_plan("hello cloud"),
                &GenerateOptions::default(),
                &mut |_| {},
            )
            .await
            .unwrap();
        assert_eq!(
            ant_resp.blocks,
            vec![ContentBlock::Text {
                text: "cloud ok".into()
            }]
        );
    }

    #[test]
    fn xdg_path_resolvers_return_expected_filenames() {
        let cfg_path = default_config_path();
        let hooks_path = default_hooks_path();
        assert_eq!(
            cfg_path.file_name().and_then(|s| s.to_str()),
            Some("config.toml")
        );
        assert_eq!(
            hooks_path.file_name().and_then(|s| s.to_str()),
            Some("hooks.toml")
        );
        assert_eq!(cfg_path.parent(), hooks_path.parent());
    }

    #[test]
    fn decider_config_parses_defaults_and_overrides() {
        let def = AgdConfig::default();
        assert!(def.decider.enabled);
        assert_eq!(def.decider.router_model, None);
        assert_eq!(def.decider.fast_model, None);
        assert_eq!(def.decider.deep_model, None);

        let empty_parsed = AgdConfig::from_toml_str("").unwrap();
        assert_eq!(empty_parsed.decider, DeciderConfig::default());

        let toml_src = r#"
[decider]
enabled = false
router_model = "haiku"
fast_model = "local:qwen3-8b"
deep_model = "anthropic:claude-opus-4-1"
"#;
        let parsed = AgdConfig::from_toml_str(toml_src).unwrap();
        assert!(!parsed.decider.enabled);
        assert_eq!(parsed.decider.router_model.as_deref(), Some("haiku"));
        assert_eq!(parsed.decider.fast_model.as_deref(), Some("local:qwen3-8b"));
        assert_eq!(
            parsed.decider.deep_model.as_deref(),
            Some("anthropic:claude-opus-4-1")
        );
    }

    #[test]
    fn decider_env_overrides_apply_non_empty_and_ignore_empty() {
        let mut cfg = AgdConfig::from_toml_str(
            r#"
[decider]
router_model = "haiku"
fast_model = "local:qwen3-8b"
deep_model = "opus"
"#,
        )
        .unwrap();

        cfg.apply_env_overrides_with(|key| match key {
            "AGD_FAST_MODEL" => Some("  synthetic:syn:small:text  ".to_string()),
            "AGD_DEEP_MODEL" => Some("   ".to_string()),
            "AGD_ROUTER_MODEL" => Some(String::new()),
            _ => None,
        });
        assert_eq!(
            cfg.decider.fast_model.as_deref(),
            Some("synthetic:syn:small:text")
        );
        assert_eq!(cfg.decider.deep_model.as_deref(), Some("opus"));
        assert_eq!(cfg.decider.router_model.as_deref(), Some("haiku"));

        let mut fresh = AgdConfig::default();
        fresh.apply_env_overrides_with(|key| match key {
            "AGD_FAST_MODEL" => Some("haiku".to_string()),
            "AGD_DEEP_MODEL" => Some("anthropic:claude-opus-4-1".to_string()),
            "AGD_ROUTER_MODEL" => Some("local".to_string()),
            _ => None,
        });
        assert_eq!(fresh.decider.fast_model.as_deref(), Some("haiku"));
        assert_eq!(
            fresh.decider.deep_model.as_deref(),
            Some("anthropic:claude-opus-4-1")
        );
        assert_eq!(fresh.decider.router_model.as_deref(), Some("local"));
    }
}

#[cfg(test)]
mod store_settings_tests {
    use super::*;
    use agd_aex::StoreDurability;

    #[test]
    fn store_defaults_to_the_local_directory() {
        let cfg = AgdConfig::from_toml_str("").unwrap();
        assert_eq!(cfg.store.home, StoreHomeKind::Dir);
        assert!(!cfg.store.is_homed());
    }

    #[test]
    fn every_durability_form_parses_and_the_default_is_a_batch() {
        let d = |s: &str| {
            AgdConfig::from_toml_str(&format!("[store]\nhome = \"s3\"\n{s}\n")).unwrap().store.durability
        };
        assert_eq!(d(""), StoreDurability::Batch { changes: 16, millis: 1000 });
        assert_eq!(d("durability = \"every_change\""), StoreDurability::EveryChange);
        assert_eq!(d("durability = \"flush\""), StoreDurability::Flush);
        assert_eq!(
            d("durability = { batch = { changes = 4, millis = 250 } }"),
            StoreDurability::Batch { changes: 4, millis: 250 }
        );
    }

    #[test]
    fn s3_settings_read_credentials_from_the_named_variables_only() {
        // Variables that exist in any environment stand in for the credentials (no unsafe
        // `set_var`): the point is that the values come from the named variables.
        let (ak, sk) = (std::env::var("PATH").unwrap(), std::env::var("HOME").unwrap());
        let cfg = AgdConfig::from_toml_str(
            "[store]\nhome = \"s3\"\nendpoint = \"https://x.example\"\nbucket = \"b\"\nprefix = \"t/\"\n\
             access_key_env = \"PATH\"\nsecret_key_env = \"HOME\"\nsession_token_env = \"\"\n\
             cache_dir = \"/tmp/c\"\n",
        )
        .unwrap();
        let s = cfg.store.s3_settings().unwrap();
        assert_eq!((s.access_key.as_str(), s.secret_key.as_str()), (ak.trim(), sk.trim()));
        assert!(s.session_token.is_none());
        // Neither the config nor the settings' Debug can carry the secret.
        assert!(!format!("{s:?}").contains(sk.trim()));
        assert!(!toml::to_string(&cfg).unwrap().contains(sk.trim()));
        // A variable that is not set is an error that names it, never a value.
        let unset = AgdConfig::from_toml_str(
            "[store]\nhome = \"s3\"\nendpoint = \"https://x.example\"\nbucket = \"b\"\n\
             access_key_env = \"AGD_TEST_SURELY_UNSET_AK\"\n",
        )
        .unwrap();
        let err = unset.store.s3_settings().unwrap_err().to_string();
        assert!(err.contains("AGD_TEST_SURELY_UNSET_AK"), "{err}");
        // Missing endpoint / cache_dir are refused.
        let bad = AgdConfig::from_toml_str("[store]\nhome = \"s3\"\n").unwrap();
        assert!(bad.store.s3_settings().is_err());
        assert!(bad.store.cache_dir_required().is_err());
    }

    #[test]
    fn recall_index_defaults_to_scan_and_takes_library() {
        assert_eq!(AgdConfig::default().recall.index, RecallIndex::Scan);
        assert_eq!(AgdConfig::from_toml_str("").unwrap().recall.index, RecallIndex::Scan);
        assert_eq!(
            AgdConfig::from_toml_str("[recall]\nindex = \"library\"\n").unwrap().recall.index,
            RecallIndex::Library
        );
        assert_eq!(
            AgdConfig::from_toml_str("[recall]\nindex = \"scan\"\n").unwrap().recall.index,
            RecallIndex::Scan
        );
        assert!(AgdConfig::from_toml_str("[recall]\nindex = \"fast\"\n").is_err());
    }

    #[test]
    fn concept_bridge_env_enables_proxy_and_respects_explicit_local_url() {
        let mut cfg = AgdConfig::default();
        assert!(!cfg.concept_bridge.enabled);
        cfg.apply_env_overrides_with(|k| match k {
            "AGD_CONCEPTD_URL" => Some("http://127.0.0.1:8085".into()),
            _ => None,
        });
        assert!(cfg.concept_bridge.enabled);
        assert_eq!(cfg.providers.local.base_url, "http://127.0.0.1:8085/v1");

        let mut override_cfg = AgdConfig::default();
        override_cfg.apply_env_overrides_with(|k| match k {
            "AGD_CONCEPTD_URL" => Some("http://127.0.0.1:8085".into()),
            "AGD_LOCAL_URL" => Some("http://127.0.0.1:9999/v1".into()),
            _ => None,
        });
        assert!(override_cfg.concept_bridge.enabled);
        assert_eq!(override_cfg.providers.local.base_url, "http://127.0.0.1:9999/v1");
    }
}
