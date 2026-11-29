//! TOML + environment configuration loader for `agathodaemond`.
//!
//! Loads `~/.config/agathodaemon/config.toml` (or an explicit path), applies `AGD_MODEL` /
//! `AGD_LOCAL_URL` overrides, collects known daemon API secrets for [`SecretRedactor`], and
//! wires configured providers into [`ModelRouter`] with proper [`LocalSlotPolicy`] guards.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agd_core::redact::SecretRedactor;
use agd_core::schema::{ModelId, ProviderId};
use agd_providers::{
    AgyCliDialect, AgyConfig, AnthropicConfig, AnthropicDialect, ChatCompletionsConfig,
    ChatCompletionsDialect, CurlTransport, EndpointProfile, GeminiConfig, GeminiDialect,
    HttpTransport, LocalSlotPolicy, ModelRouter, OpenAiResponsesConfig, OpenAiResponsesDialect,
    find_agy_in_path,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

const DEFAULT_MODEL: &str = "anthropic:claude-sonnet-4-5";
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
const ENDPOINT_AGY: &str = "agy";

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

fn default_agy_bin() -> String {
    "agy".to_string()
}

/// Official Antigravity CLI (`agy`) headless streaming bridge configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgyProviderConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_agy_bin")]
    pub agy_bin: String,
    #[serde(default = "default_true")]
    pub sandbox: bool,
    #[serde(default = "default_true")]
    pub clean_conversations: bool,
}

impl Default for AgyProviderConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            agy_bin: default_agy_bin(),
            sandbox: true,
            clean_conversations: true,
        }
    }
}

/// Per-provider configuration container.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProvidersConfig {
    pub anthropic: AnthropicProviderConfig,
    pub openai: OpenAiProviderConfig,
    pub gemini: GeminiProviderConfig,
    pub synthetic: SyntheticProviderConfig,
    pub local: LocalProviderConfig,
    pub agy: AgyProviderConfig,
}

/// Adaptive model-routing decider configuration (`[decider]` in `config.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeciderConfig {
    /// Whether adaptive fast/deep decider routing is enabled.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional non-generating Tier-2 classifier model alias (e.g., `"agy-lite"` or `"local"`).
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

/// Top-level `agathodaemond` runtime configuration (`config.toml`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgdConfig {
    #[serde(default = "default_model")]
    pub default_model: String,
    #[serde(default = "default_budget_tokens")]
    pub budget_tokens: usize,
    pub daily_budget_usd: Option<f64>,
    #[serde(default = "default_idle_sleep_grace_ms")]
    pub idle_sleep_grace_ms: u64,
    #[serde(default)]
    pub providers: ProvidersConfig,
    #[serde(default)]
    pub decider: DeciderConfig,
}

impl Default for AgdConfig {
    fn default() -> Self {
        Self {
            default_model: default_model(),
            budget_tokens: default_budget_tokens(),
            daily_budget_usd: None,
            idle_sleep_grace_ms: default_idle_sleep_grace_ms(),
            providers: ProvidersConfig::default(),
            decider: DeciderConfig::default(),
        }
    }
}

impl AgdConfig {
    /// Parse an [`AgdConfig`] from a TOML string and apply `AGD_MODEL` / `AGD_LOCAL_URL`
    /// environment overrides if set.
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

    /// Apply `AGD_MODEL` and `AGD_LOCAL_URL` environment overrides when non-empty.
    pub fn apply_env_overrides(&mut self) {
        if let Ok(model) = std::env::var("AGD_MODEL") {
            let trimmed = model.trim();
            if !trimmed.is_empty() {
                self.default_model = trimmed.to_string();
            }
        }
        if let Ok(local_url) = std::env::var("AGD_LOCAL_URL") {
            let trimmed = local_url.trim();
            if !trimmed.is_empty() {
                self.providers.local.base_url = trimmed.to_string();
            }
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
        self.build_model_router_internal(transport, false)
    }

    fn build_model_router_internal(
        &self,
        transport: Arc<dyn HttpTransport>,
        auto_detect_agy: bool,
    ) -> ModelRouter {
        let mut router = ModelRouter::new(transport);
        let mut anthropic_registered = false;
        let mut openai_registered = false;
        let mut gemini_registered = false;
        let mut synthetic_registered = false;
        let mut agy_registered = false;

        if let Some(key) = resolve_api_key(
            &self.providers.anthropic.api_key,
            Some(&self.providers.anthropic.api_key_env),
        ) {
            let mut dialect_cfg = AnthropicConfig::anthropic(key);
            dialect_cfg.base_url = self.providers.anthropic.base_url.clone();
            router.register_endpoint(EndpointProfile::new(
                ENDPOINT_ANTHROPIC,
                ProviderId::Anthropic,
                Arc::new(AnthropicDialect::new(dialect_cfg)),
                LocalSlotPolicy::UnboundedPool,
            ));
            register_anthropic_aliases(&mut router);
            anthropic_registered = true;
        }

        if let Some(key) = resolve_api_key(
            &self.providers.openai.api_key,
            Some(&self.providers.openai.api_key_env),
        ) {
            let mut dialect_cfg = OpenAiResponsesConfig::new(key);
            dialect_cfg.base_url = normalize_openai_responses_url(&self.providers.openai.base_url);
            router.register_endpoint(EndpointProfile::new(
                ENDPOINT_OPENAI,
                ProviderId::OpenAi,
                Arc::new(OpenAiResponsesDialect::new(dialect_cfg)),
                LocalSlotPolicy::UnboundedPool,
            ));
            register_openai_aliases(&mut router);
            openai_registered = true;
        }

        if let Some(key) = resolve_api_key(
            &self.providers.gemini.api_key,
            Some(&self.providers.gemini.api_key_env),
        ) {
            let mut dialect_cfg = GeminiConfig::new(key);
            dialect_cfg.base_url = self.providers.gemini.base_url.clone();
            router.register_endpoint(EndpointProfile::new(
                ENDPOINT_GEMINI,
                ProviderId::Gemini,
                Arc::new(GeminiDialect::new(dialect_cfg)),
                LocalSlotPolicy::UnboundedPool,
            ));
            register_gemini_aliases(&mut router);
            gemini_registered = true;
        }

        if let Some(key) = resolve_api_key(
            &self.providers.synthetic.api_key,
            Some(&self.providers.synthetic.api_key_env),
        ) {
            let dialect: Arc<dyn agd_providers::ProviderDialect> =
                if self.providers.synthetic.use_anthropic_dialect {
                    let mut dialect_cfg = AnthropicConfig::synthetic(key);
                    dialect_cfg.base_url = self.providers.synthetic.anthropic_base_url.clone();
                    Arc::new(AnthropicDialect::new(dialect_cfg))
                } else {
                    let mut dialect_cfg = ChatCompletionsConfig::synthetic(key);
                    dialect_cfg.base_url = self.providers.synthetic.openai_base_url.clone();
                    Arc::new(ChatCompletionsDialect::new(dialect_cfg))
                };
            router.register_endpoint(EndpointProfile::new(
                ENDPOINT_SYNTHETIC,
                ProviderId::Synthetic,
                dialect,
                LocalSlotPolicy::UnboundedPool,
            ));
            register_synthetic_aliases(&mut router);
            synthetic_registered = true;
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

        let default_spec = parse_model_spec(&self.default_model);
        let default_wants_agy = default_spec
            .as_ref()
            .is_some_and(|m| m.provider == ProviderId::Agy);
        if self.providers.agy.enabled
            && (default_wants_agy
                || (auto_detect_agy && find_agy_in_path(&self.providers.agy.agy_bin).is_some()))
        {
            let agy_cfg = AgyConfig {
                agy_bin: self.providers.agy.agy_bin.clone(),
                sandbox: self.providers.agy.sandbox,
                clean_conversations: self.providers.agy.clean_conversations,
            };
            router.register_endpoint(EndpointProfile::new(
                ENDPOINT_AGY,
                ProviderId::Agy,
                Arc::new(AgyCliDialect::new(agy_cfg)),
                LocalSlotPolicy::UnboundedPool,
            ));
            register_agy_aliases(&mut router);
            agy_registered = true;
        }

        // Bind `default` and the configured `default_model` string when its provider is active.
        if let Some(model_id) = default_spec {
            let (endpoint_id, is_registered) = match model_id.provider {
                ProviderId::Anthropic => (ENDPOINT_ANTHROPIC, anthropic_registered),
                ProviderId::OpenAi => (ENDPOINT_OPENAI, openai_registered),
                ProviderId::Gemini => (ENDPOINT_GEMINI, gemini_registered),
                ProviderId::Synthetic => (ENDPOINT_SYNTHETIC, synthetic_registered),
                ProviderId::Local => (ENDPOINT_LOCAL, true),
                ProviderId::Agy => (ENDPOINT_AGY, agy_registered),
            };
            if is_registered {
                router.register_alias(self.default_model.clone(), endpoint_id, model_id.clone());
                router.register_alias("default", endpoint_id, model_id);
            }
        }

        router
    }

    /// Build a production [`ModelRouter`] backed by [`CurlTransport`] (and auto-detecting `agy` on `PATH`).
    pub fn build_live_model_router(&self) -> ModelRouter {
        self.build_model_router_internal(Arc::new(CurlTransport::default()), true)
    }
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

fn register_anthropic_aliases(router: &mut ModelRouter) {
    let models = [
        ("sonnet", "claude-sonnet-4-5"),
        ("opus", "claude-opus-4-1"),
        ("haiku", "claude-haiku-4-5"),
    ];
    for (short, full) in models {
        let model = ModelId::new(ProviderId::Anthropic, full);
        router.register_alias(short, ENDPOINT_ANTHROPIC, model.clone());
        router.register_alias(format!("anthropic:{full}"), ENDPOINT_ANTHROPIC, model);
    }
    router.register_alias(
        "anthropic:claude-sonnet-4-6",
        ENDPOINT_ANTHROPIC,
        ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-6"),
    );
}

fn register_openai_aliases(router: &mut ModelRouter) {
    for name in ["gpt-4o", "gpt-4.1", "gpt-5", "o3"] {
        let model = ModelId::new(ProviderId::OpenAi, name);
        router.register_alias(name, ENDPOINT_OPENAI, model.clone());
        router.register_alias(format!("openai:{name}"), ENDPOINT_OPENAI, model);
    }
}

fn register_gemini_aliases(router: &mut ModelRouter) {
    let pro = ModelId::new(ProviderId::Gemini, "gemini-2.5-pro");
    router.register_alias("gemini", ENDPOINT_GEMINI, pro.clone());
    router.register_alias("gemini-pro", ENDPOINT_GEMINI, pro.clone());
    router.register_alias("gemini:gemini-2.5-pro", ENDPOINT_GEMINI, pro);

    let flash = ModelId::new(ProviderId::Gemini, "gemini-2.5-flash");
    router.register_alias("gemini-flash", ENDPOINT_GEMINI, flash.clone());
    router.register_alias("gemini:gemini-2.5-flash", ENDPOINT_GEMINI, flash);
}

fn register_synthetic_aliases(router: &mut ModelRouter) {
    let models = [
        ("deepseek", "deepseek-r1"),
        ("kimi", "kimi-k3.1-pro"),
        ("glm", "glm-4.5"),
    ];
    for (short, full) in models {
        let model = ModelId::new(ProviderId::Synthetic, full);
        router.register_alias(short, ENDPOINT_SYNTHETIC, model.clone());
        router.register_alias(format!("synthetic:{full}"), ENDPOINT_SYNTHETIC, model.clone());
        router.register_alias(format!("syn:{full}"), ENDPOINT_SYNTHETIC, model);
    }
}

fn register_agy_aliases(router: &mut ModelRouter) {
    let aliases = [
        ("agy", "gemini-3.8-flash-high"),
        ("agy-flash", "gemini-3.8-flash-high"),
        ("agy-lite", "gemini-3.8-flash-low"),
        ("agy-fast", "gemini-3.8-flash-low"),
        ("agy-pro", "gemini-4-neon-medium"),
        ("agy-neon", "gemini-4-neon-medium"),
        ("agy-high", "gemini-4-neon-high"),
    ];
    for (short, full) in aliases {
        let model = ModelId::new(ProviderId::Agy, full);
        router.register_alias(short, ENDPOINT_AGY, model);
    }
}

fn parse_model_spec(spec: &str) -> Option<ModelId> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((provider_raw, model_name)) = trimmed.split_once(':') {
        let model_name = model_name.trim();
        if model_name.is_empty() {
            return None;
        }
        let provider = match provider_raw.trim().to_ascii_lowercase().as_str() {
            "anthropic" => ProviderId::Anthropic,
            "openai" => ProviderId::OpenAi,
            "gemini" => ProviderId::Gemini,
            "synthetic" | "syn" => ProviderId::Synthetic,
            "local" => ProviderId::Local,
            "agy" => ProviderId::Agy,
            _ => return None,
        };
        return Some(ModelId::new(provider, model_name));
    }

    let lower = trimmed.to_ascii_lowercase();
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
        "deepseek" => ModelId::new(ProviderId::Synthetic, "deepseek-r1"),
        "kimi" => ModelId::new(ProviderId::Synthetic, "kimi-k3.1-pro"),
        "glm" => ModelId::new(ProviderId::Synthetic, "glm-4.5"),
        "agy" | "agy-flash" => ModelId::new(ProviderId::Agy, "gemini-3.8-flash-high"),
        "agy-lite" | "agy-fast" => ModelId::new(ProviderId::Agy, "gemini-3.8-flash-low"),
        "agy-pro" | "agy-neon" => ModelId::new(ProviderId::Agy, "gemini-4-neon-medium"),
        "agy-high" => ModelId::new(ProviderId::Agy, "gemini-4-neon-high"),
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
    fn defaults_and_toml_parsing_cover_all_fields() {
        let def = AgdConfig::default();
        assert_eq!(def.default_model, "anthropic:claude-sonnet-4-5");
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
router_model = "agy-lite"
fast_model = "local:qwen3-8b"
deep_model = "anthropic:claude-opus-4-1"
"#;
        let parsed = AgdConfig::from_toml_str(toml_src).unwrap();
        assert!(!parsed.decider.enabled);
        assert_eq!(parsed.decider.router_model.as_deref(), Some("agy-lite"));
        assert_eq!(parsed.decider.fast_model.as_deref(), Some("local:qwen3-8b"));
        assert_eq!(
            parsed.decider.deep_model.as_deref(),
            Some("anthropic:claude-opus-4-1")
        );
    }
}
