//! Provider cache profiles, model pricing catalog, and exact token/USD cost ledger.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::schema::{ModelId, ProviderId};

/// Wire- and prompt-caching capabilities for a `(provider, model)` pair.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderCacheSpec {
    pub min_cache_tokens: usize,
    pub cache_ttl_ms: u64,
    pub supports_explicit_breakpoints: bool,
    pub supports_rolling_bp3: bool,
    pub supports_vision: bool,
    pub cache_write_multiplier: f64,
    pub cache_read_multiplier: f64,
}

impl ProviderCacheSpec {
    /// Default cache profile for a provider family.
    pub fn for_provider(provider: ProviderId) -> Self {
        match provider {
            ProviderId::Anthropic => Self {
                min_cache_tokens: 1_024,
                cache_ttl_ms: 300_000,
                supports_explicit_breakpoints: true,
                supports_rolling_bp3: true,
                supports_vision: true,
                cache_write_multiplier: 1.25,
                cache_read_multiplier: 0.10,
            },
            ProviderId::OpenAi => Self {
                min_cache_tokens: 1_024,
                cache_ttl_ms: 300_000,
                supports_explicit_breakpoints: false,
                supports_rolling_bp3: false,
                supports_vision: true,
                cache_write_multiplier: 1.0,
                cache_read_multiplier: 0.50,
            },
            ProviderId::Gemini => Self {
                min_cache_tokens: 4_096,
                cache_ttl_ms: 300_000,
                supports_explicit_breakpoints: false,
                supports_rolling_bp3: false,
                supports_vision: true,
                cache_write_multiplier: 1.0,
                cache_read_multiplier: 0.25,
            },
            ProviderId::Synthetic => Self {
                min_cache_tokens: 1_024,
                cache_ttl_ms: 300_000,
                supports_explicit_breakpoints: false,
                supports_rolling_bp3: false,
                supports_vision: true,
                cache_write_multiplier: 1.0,
                cache_read_multiplier: 0.50,
            },
            ProviderId::Local | ProviderId::Codex | ProviderId::Agy => Self {
                min_cache_tokens: 0,
                cache_ttl_ms: 0,
                supports_explicit_breakpoints: false,
                supports_rolling_bp3: false,
                supports_vision: false,
                cache_write_multiplier: 1.0,
                cache_read_multiplier: 0.0,
            },
        }
    }

    /// This profile with its cache multipliers derived from list `prices`: read = cache read
    /// rate over the input rate, write = cache write rate over the input rate (`0` when the
    /// provider charges nothing for a cache write). Nothing else changes. A zero input rate
    /// leaves the multipliers as they were (no ratio exists).
    pub fn with_pricing(mut self, prices: &ModelPricing) -> Self {
        if prices.input_per_mtok_usd > 0.0 {
            self.cache_read_multiplier = prices.cached_input_per_mtok_usd / prices.input_per_mtok_usd;
            self.cache_write_multiplier = prices.cache_write_per_mtok_usd / prices.input_per_mtok_usd;
        }
        self
    }

    /// Resolve the cache profile for a concrete `(provider, model)` with per-model overrides.
    pub fn for_model(model: &ModelId) -> Self {
        let mut spec = Self::for_provider(model.provider);
        let name = model.model.to_ascii_lowercase();

        match model.provider {
            ProviderId::Anthropic => {
                if name.contains("opus") || name.contains("haiku-4-5") || name.contains("haiku-4.5")
                {
                    spec.min_cache_tokens = 4_096;
                } else if name.contains("haiku") {
                    spec.min_cache_tokens = 2_048;
                } else {
                    spec.min_cache_tokens = 1_024;
                }
            }
            ProviderId::OpenAi => {
                if name.contains("gpt-4.1") || name.contains("gpt-5") || name.starts_with("o3") {
                    spec.cache_read_multiplier = 0.25;
                }
                if name.starts_with("o1-mini") || name.starts_with("o3-mini") {
                    spec.supports_vision = false;
                }
            }
            ProviderId::Gemini => {
                spec.min_cache_tokens = 4_096;
            }
            ProviderId::Synthetic => {
                if name.contains("claude") || name.contains("anthropic") {
                    spec.supports_explicit_breakpoints = true;
                    spec.supports_rolling_bp3 = true;
                    spec.cache_write_multiplier = 1.25;
                    spec.cache_read_multiplier = 0.10;
                    if name.contains("opus") {
                        spec.min_cache_tokens = 4_096;
                    }
                } else if name.contains("deepseek") {
                    spec.supports_vision = false;
                    spec.cache_read_multiplier = 0.25;
                } else if name.contains("kimi") || name.contains("glm") {
                    spec.cache_read_multiplier = 0.25;
                }
            }
            ProviderId::Codex => {}
            ProviderId::Local | ProviderId::Agy => {
                if name.contains("-vl")
                    || name.contains("vision")
                    || name.contains("llava")
                    || name.contains("pixtral")
                    || name.contains("gemma-3")
                    || name.contains("minicpm-v")
                {
                    spec.supports_vision = true;
                }
            }
        }

        spec
    }
}

pub use agd_proto::UsageReport;

/// Cost computation for [`UsageReport`] (needs [`ModelPricing`], which lives in this crate).
pub trait UsageReportExt {
    /// Compute the exact billed USD cost of this call under `pricing`.
    ///
    /// Note: `reasoning_tokens` is a telemetry breakdown of `output_tokens` and is
    /// already billed via `output_tokens`.
    fn cost_usd(&self, pricing: &ModelPricing) -> f64;
}

impl UsageReportExt for UsageReport {
    fn cost_usd(&self, pricing: &ModelPricing) -> f64 {
        const PER_MTOK: f64 = 1_000_000.0;
        let input_cost = (self.input_tokens as f64 / PER_MTOK) * pricing.input_per_mtok_usd;
        let cached_cost =
            (self.cached_input_tokens as f64 / PER_MTOK) * pricing.cached_input_per_mtok_usd;
        let write_cost =
            (self.cache_write_tokens as f64 / PER_MTOK) * pricing.cache_write_per_mtok_usd;
        let output_cost = (self.output_tokens as f64 / PER_MTOK) * pricing.output_per_mtok_usd;
        input_cost + cached_cost + write_cost + output_cost
    }
}

/// Per-million-token USD rates for a model.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ModelPricing {
    pub input_per_mtok_usd: f64,
    pub cached_input_per_mtok_usd: f64,
    pub cache_write_per_mtok_usd: f64,
    pub output_per_mtok_usd: f64,
}

impl ModelPricing {
    /// Construct pricing from base input/output rates and a [`ProviderCacheSpec`].
    pub fn from_spec(
        input_per_mtok_usd: f64,
        output_per_mtok_usd: f64,
        spec: &ProviderCacheSpec,
    ) -> Self {
        Self {
            input_per_mtok_usd,
            cached_input_per_mtok_usd: input_per_mtok_usd * spec.cache_read_multiplier,
            cache_write_per_mtok_usd: input_per_mtok_usd * spec.cache_write_multiplier,
            output_per_mtok_usd,
        }
    }

    /// Default pricing catalog lookup across Anthropic, OpenAI, Gemini, Synthetic, and Local.
    pub fn for_model(model: &ModelId) -> Self {
        Self::lookup(model).0
    }

    /// Like [`Self::for_model`], also saying whether the catalogue knows this model. `false`
    /// means the rate is a generic fallback for the provider (an unrecognised model name).
    pub fn lookup(model: &ModelId) -> (Self, bool) {
        let spec = ProviderCacheSpec::for_model(model);
        let name = model.model.to_ascii_lowercase();

        match model.provider {
            ProviderId::Anthropic => {
                if name.contains("opus") {
                    (Self::from_spec(15.0, 75.0, &spec), true)
                } else if name.contains("haiku-4-5") || name.contains("haiku-4.5") {
                    (Self::from_spec(1.0, 5.0, &spec), true)
                } else if name.contains("haiku") {
                    (Self::from_spec(0.80, 4.0, &spec), true)
                } else {
                    // Sonnet family default; any other name is a guess.
                    (Self::from_spec(3.0, 15.0, &spec), name.contains("sonnet"))
                }
            }
            ProviderId::OpenAi => {
                if name.contains("gpt-4o-mini") {
                    (Self::from_spec(0.15, 0.60, &spec), true)
                } else if name.contains("gpt-4.1-mini") {
                    (Self::from_spec(0.40, 1.60, &spec), true)
                } else if name.contains("gpt-4.1") {
                    (Self::from_spec(2.0, 8.0, &spec), true)
                } else if name.contains("gpt-5") {
                    (Self::from_spec(1.25, 10.0, &spec), true)
                } else if name.starts_with("o4-mini") {
                    (Self::from_spec(1.10, 4.40, &spec), true)
                } else if name.starts_with("o3") {
                    (Self::from_spec(2.0, 8.0, &spec), true)
                } else {
                    (Self::from_spec(2.50, 10.0, &spec), false)
                }
            }
            ProviderId::Gemini => {
                if name.contains("flash-lite") {
                    (Self::from_spec(0.10, 0.40, &spec), true)
                } else if name.contains("flash") {
                    (Self::from_spec(0.30, 2.50, &spec), true)
                } else {
                    // Gemini Pro default
                    (Self::from_spec(1.25, 10.0, &spec), name.contains("pro"))
                }
            }
            ProviderId::Synthetic => {
                if name.contains("deepseek") {
                    (Self::from_spec(0.27, 1.10, &spec), true)
                } else if name.contains("kimi") {
                    (Self::from_spec(0.60, 2.50, &spec), true)
                } else if name.contains("glm") {
                    (Self::from_spec(0.50, 2.0, &spec), true)
                } else if name.contains("sonnet") {
                    (Self::from_spec(3.0, 15.0, &spec), true)
                } else if name.contains("opus") {
                    (Self::from_spec(15.0, 75.0, &spec), true)
                } else {
                    // Generic `syn:*` default
                    (Self::from_spec(0.50, 2.0, &spec), false)
                }
            }
            ProviderId::Local | ProviderId::Codex | ProviderId::Agy => (
                Self {
                    input_per_mtok_usd: 0.0,
                    cached_input_per_mtok_usd: 0.0,
                    cache_write_per_mtok_usd: 0.0,
                    output_per_mtok_usd: 0.0,
                },
                true,
            ),
        }
    }
}

/// Date of the built-in list prices below and of the built-in provider tables above.
pub const BUILTIN_PRICES_DATE: &str = "2026-12-01";

/// Where the price used for a model came from, as shown in reports.
pub const PRICE_SOURCE_DEFAULT: &str = "default rate";

/// `built-in <date>`.
pub fn price_source_builtin() -> String {
    format!("built-in {BUILTIN_PRICES_DATE}")
}

/// `live catalogue <date>` for prices fetched at `fetched_ms` (Unix milliseconds, UTC date).
pub fn price_source_live(fetched_ms: u64) -> String {
    format!("live catalogue {}", iso_date(fetched_ms))
}

/// `YYYY-MM-DD` (UTC) of a Unix time in milliseconds.
pub fn iso_date(unix_ms: u64) -> String {
    // Civil-from-days (Howard Hinnant's algorithm), days since 1970-01-01.
    let z = (unix_ms / 86_400_000) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// Synthetic list prices of `BUILTIN_PRICES_DATE`: (lower-case model name, input, cache read,
/// output) in USD per million tokens. Cache writes are free at Synthetic. The name is the part of
/// the id after the last `/` (`hf:zai-org/GLM-5.3` is `glm-5.3`), or the whole `syn:*` id.
const SYNTHETIC_LIST_PRICES: [(&str, f64, f64, f64); 12] = [
    ("syn:small:text", 0.10, 0.02, 0.50),
    ("glm-4.7-flash", 0.10, 0.02, 0.50),
    ("glm-5.3-flash", 0.15, 0.04, 0.50),
    ("glm-5.3", 1.40, 0.26, 4.40),
    ("syn:large:text", 0.60, 0.03, 1.20),
    ("deepseek-v4.1-flash-1017", 0.60, 0.03, 1.20),
    ("syn:large:vision", 2.00, 0.20, 10.00),
    ("kimi-k3.1-pro", 2.00, 0.20, 10.00),
    ("syn:small:vision", 0.08, 0.02, 0.40),
    ("inkling-2-mini", 0.08, 0.02, 0.40),
    ("qwen3.8-27b", 0.45, 0.09, 2.20),
    ("gpt-oss-120b", 0.10, 0.02, 0.10),
];

/// The built-in list price of `model`, for the Synthetic ids of [`SYNTHETIC_LIST_PRICES`].
///
/// This is deliberately separate from [`ModelPricing::lookup`], which the context materializer
/// reads when it decides on a rebase: changing that would change what is sent to the model. Only
/// a [`CostLedger`] that opted in with [`CostLedger::use_builtin_list_prices`] consults it.
pub fn builtin_list_price(model: &ModelId) -> Option<ModelPricing> {
    if model.provider != ProviderId::Synthetic {
        return None;
    }
    let lower = model.model.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    SYNTHETIC_LIST_PRICES
        .iter()
        .find(|(n, ..)| *n == name)
        .map(|&(_, input, read, output)| ModelPricing {
            input_per_mtok_usd: input,
            cached_input_per_mtok_usd: read,
            cache_write_per_mtok_usd: 0.0,
            output_per_mtok_usd: output,
        })
}

/// Accumulated usage and USD spend for a single [`ModelId`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelLedgerEntry {
    pub usage: UsageReport,
    pub cost_usd: f64,
    pub calls: u64,
}

/// Session/continuum ledger accumulating per-model and total token usage and USD spend.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CostLedger {
    per_model: BTreeMap<ModelId, ModelLedgerEntry>,
    custom_pricing: BTreeMap<ModelId, ModelPricing>,
    /// Where each custom price came from (`live catalogue <date>`).
    #[serde(default)]
    custom_price_source: BTreeMap<ModelId, String>,
    /// Consult [`builtin_list_price`] before the generic catalogue.
    #[serde(default)]
    builtin_list_prices: bool,
    total_usage: UsageReport,
    total_cost_usd: f64,
    call_count: u64,
    /// Totals carried over from earlier daemon runs (see [`CostLedger::seed_carried`]). Included
    /// in the `total_*` accessors, excluded from the budget checks, which stay per run.
    #[serde(default)]
    carried_usage: UsageReport,
    #[serde(default)]
    carried_cost_usd: f64,
    #[serde(default)]
    carried_calls: u64,
}

impl CostLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Keep the configured price tables when starting an independent conversation ledger.
    pub fn with_fresh_usage(&self) -> Self {
        Self {
            custom_pricing: self.custom_pricing.clone(),
            custom_price_source: self.custom_price_source.clone(),
            builtin_list_prices: self.builtin_list_prices,
            ..Self::default()
        }
    }

    /// Register a custom [`ModelPricing`] override for `model`.
    pub fn set_pricing(&mut self, model: ModelId, pricing: ModelPricing) {
        self.custom_pricing.insert(model, pricing);
    }

    /// Register the list price `pricing` of `model` as fetched from the provider (`source` names
    /// where and when, see [`price_source_live`]). Replaces any earlier custom price.
    pub fn set_listed_pricing(&mut self, model: ModelId, pricing: ModelPricing, source: String) {
        self.custom_price_source.insert(model.clone(), source);
        self.custom_pricing.insert(model, pricing);
    }

    /// Let this ledger use the built-in Synthetic list prices ([`builtin_list_price`]) for models
    /// without a registered price.
    pub fn use_builtin_list_prices(&mut self, on: bool) {
        self.builtin_list_prices = on;
    }

    fn builtin_for(&self, model: &ModelId) -> Option<ModelPricing> {
        if self.builtin_list_prices { builtin_list_price(model) } else { None }
    }

    /// Resolve effective pricing for `model` (custom override, built-in list price when enabled,
    /// or built-in catalog).
    pub fn pricing_for(&self, model: &ModelId) -> ModelPricing {
        self.custom_pricing
            .get(model)
            .copied()
            .or_else(|| self.builtin_for(model))
            .unwrap_or_else(|| ModelPricing::for_model(model))
    }

    /// Whether the price of `model` is known: a custom override, a built-in list price, or a
    /// model the built-in catalogue recognises. When `false`, [`Self::pricing_for`] returns a
    /// generic default.
    pub fn pricing_known(&self, model: &ModelId) -> bool {
        self.custom_pricing.contains_key(model)
            || self.builtin_for(model).is_some()
            || ModelPricing::lookup(model).1
    }

    /// The registered or built-in list price of `model`, `None` for a guess (default rate or
    /// a family heuristic of the generic catalogue).
    pub fn listed_pricing(&self, model: &ModelId) -> Option<ModelPricing> {
        self.custom_pricing.get(model).copied().or_else(|| self.builtin_for(model))
    }

    /// Where the price of `model` comes from: `live catalogue <date>`, `built-in <date>` or
    /// `default rate`.
    pub fn price_source(&self, model: &ModelId) -> String {
        if self.custom_pricing.contains_key(model) {
            return self
                .custom_price_source
                .get(model)
                .cloned()
                .unwrap_or_else(|| "custom".to_string());
        }
        if self.pricing_known(model) {
            price_source_builtin()
        } else {
            PRICE_SOURCE_DEFAULT.to_string()
        }
    }

    /// The cache profile of `model` as it prices cache reads and writes: the provider profile
    /// with its multipliers taken from the effective prices when those are listed or built-in
    /// list prices (a free cache write stays free), the plain profile otherwise.
    pub fn cache_spec_for(&self, model: &ModelId) -> ProviderCacheSpec {
        let spec = ProviderCacheSpec::for_model(model);
        match self.custom_pricing.get(model).copied().or_else(|| self.builtin_for(model)) {
            Some(p) => spec.with_pricing(&p),
            None => spec,
        }
    }

    /// Record a call's `usage` under `model` using [`Self::pricing_for`], returning its USD cost.
    pub fn record(&mut self, model: &ModelId, usage: UsageReport) -> f64 {
        let pricing = self.pricing_for(model);
        self.record_with_pricing(model, usage, &pricing)
    }

    /// Record a call's `usage` under `model` with explicit `pricing`, returning its USD cost.
    pub fn record_with_pricing(
        &mut self,
        model: &ModelId,
        usage: UsageReport,
        pricing: &ModelPricing,
    ) -> f64 {
        let cost = usage.cost_usd(pricing);
        let entry = self.per_model.entry(model.clone()).or_default();
        entry.usage.accumulate(&usage);
        entry.cost_usd += cost;
        entry.calls += 1;

        self.total_usage.accumulate(&usage);
        self.total_cost_usd += cost;
        self.call_count += 1;
        cost
    }

    /// Add totals from earlier runs (read back from durable telemetry at daemon start) so the
    /// reported totals survive a restart. Does not touch the per-model entries or the budget
    /// checks, which describe this run only.
    pub fn seed_carried(&mut self, usage: UsageReport, cost_usd: f64, calls: u64) {
        self.carried_usage = usage;
        self.carried_cost_usd = cost_usd;
        self.carried_calls = calls;
    }

    /// Usage of this run plus the carried totals.
    pub fn total_usage(&self) -> UsageReport {
        let mut u = self.total_usage;
        u.accumulate(&self.carried_usage);
        u
    }

    /// Cost of this run plus the carried totals.
    pub fn total_cost_usd(&self) -> f64 {
        self.total_cost_usd + self.carried_cost_usd
    }

    pub fn total_tokens(&self) -> u64 {
        self.total_usage().total_tokens()
    }

    /// Calls of this run plus the carried calls.
    pub fn call_count(&self) -> u64 {
        self.call_count + self.carried_calls
    }

    pub fn model_entry(&self, model: &ModelId) -> Option<&ModelLedgerEntry> {
        self.per_model.get(model)
    }

    pub fn per_model(&self) -> &BTreeMap<ModelId, ModelLedgerEntry> {
        &self.per_model
    }

    /// Return `true` when accumulated USD spend strictly exceeds `limit`.
    pub fn exceeds_usd_budget(&self, limit: f64) -> bool {
        self.total_cost_usd > limit
    }

    /// Return `true` when accumulated billed tokens strictly exceed `limit`.
    pub fn exceeds_token_budget(&self, limit: u64) -> bool {
        self.total_usage.total_tokens() > limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx_eq(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-12, "expected {b}, got {a}");
    }

    #[test]
    fn pricing_lookup_says_whether_the_catalogue_knows_the_model() {
        let known = |p, m: &str| ModelPricing::lookup(&ModelId::new(p, m)).1;
        assert!(known(ProviderId::Anthropic, "claude-sonnet-4-5"));
        assert!(known(ProviderId::Anthropic, "claude-opus-4-1"));
        assert!(!known(ProviderId::Anthropic, "claude-mystery"));
        assert!(known(ProviderId::OpenAi, "gpt-4.1-mini"));
        assert!(!known(ProviderId::OpenAi, "gpt-x"));
        assert!(known(ProviderId::Synthetic, "hf:zai-org/GLM-5.3"));
        assert!(!known(ProviderId::Synthetic, "syn:small:text"));
        assert!(known(ProviderId::Local, "anything"));
        // for_model is unchanged by the refactor.
        let m = ModelId::new(ProviderId::Synthetic, "syn:small:text");
        assert_eq!(ModelPricing::for_model(&m), ModelPricing::lookup(&m).0);
        // A custom price counts as known.
        let mut ledger = CostLedger::new();
        assert!(!ledger.pricing_known(&m));
        ledger.set_pricing(m.clone(), ModelPricing::for_model(&m));
        assert!(ledger.pricing_known(&m));
    }

    #[test]
    fn carried_totals_add_to_the_totals_but_not_to_the_budget_checks() {
        let m = ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-5");
        let mut ledger = CostLedger::new();
        let carried = UsageReport { input_tokens: 1_000_000, ..UsageReport::default() };
        ledger.seed_carried(carried, 12.5, 40);
        assert_eq!(ledger.call_count(), 40);
        approx_eq(ledger.total_cost_usd(), 12.5);
        assert!(!ledger.exceeds_usd_budget(1.0));
        assert!(!ledger.exceeds_token_budget(10));
        let cost = ledger.record(&m, UsageReport { input_tokens: 1_000, ..UsageReport::default() });
        assert_eq!(ledger.call_count(), 41);
        approx_eq(ledger.total_cost_usd(), 12.5 + cost);
        assert_eq!(ledger.total_usage().input_tokens, 1_001_000);
        assert!(ledger.exceeds_usd_budget(cost / 2.0));
    }

    #[test]
    fn provider_cache_specs_match_provider_profiles() {
        let sonnet = ProviderCacheSpec::for_model(&ModelId::new(
            ProviderId::Anthropic,
            "claude-sonnet-4-5",
        ));
        assert_eq!(sonnet.min_cache_tokens, 1_024);
        assert_eq!(sonnet.cache_ttl_ms, 300_000);
        assert!(sonnet.supports_explicit_breakpoints);
        assert!(sonnet.supports_rolling_bp3);
        assert!(sonnet.supports_vision);
        approx_eq(sonnet.cache_write_multiplier, 1.25);
        approx_eq(sonnet.cache_read_multiplier, 0.10);

        let opus =
            ProviderCacheSpec::for_model(&ModelId::new(ProviderId::Anthropic, "claude-opus-4-1"));
        assert_eq!(opus.min_cache_tokens, 4_096);

        let openai = ProviderCacheSpec::for_model(&ModelId::new(ProviderId::OpenAi, "gpt-4o"));
        assert!(!openai.supports_explicit_breakpoints);
        assert!(!openai.supports_rolling_bp3);
        approx_eq(openai.cache_write_multiplier, 1.0);
        approx_eq(openai.cache_read_multiplier, 0.50);

        let gemini =
            ProviderCacheSpec::for_model(&ModelId::new(ProviderId::Gemini, "gemini-2.5-pro"));
        assert_eq!(gemini.min_cache_tokens, 4_096);
        assert!(!gemini.supports_explicit_breakpoints);
        approx_eq(gemini.cache_read_multiplier, 0.25);

        let deepseek =
            ProviderCacheSpec::for_model(&ModelId::new(ProviderId::Synthetic, "deepseek-r1"));
        assert!(!deepseek.supports_vision);

        let local_text =
            ProviderCacheSpec::for_model(&ModelId::new(ProviderId::Local, "qwen3-32b-q4"));
        assert_eq!(local_text.min_cache_tokens, 0);
        assert_eq!(local_text.cache_ttl_ms, 0);
        assert!(!local_text.supports_vision);
        approx_eq(local_text.cache_read_multiplier, 0.0);

        let local_vl =
            ProviderCacheSpec::for_model(&ModelId::new(ProviderId::Local, "qwen2.5-vl-7b"));
        assert!(local_vl.supports_vision);
    }

    #[test]
    fn exact_cached_vs_uncached_usd_math_and_hit_ratio() {
        let sonnet = ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-5");
        let pricing = ModelPricing::for_model(&sonnet);
        // Sonnet: $3/M input, $0.30/M cached, $3.75/M cache_write, $15/M output.
        approx_eq(pricing.input_per_mtok_usd, 3.0);
        approx_eq(pricing.cached_input_per_mtok_usd, 0.30);
        approx_eq(pricing.cache_write_per_mtok_usd, 3.75);
        approx_eq(pricing.output_per_mtok_usd, 15.0);

        let usage = UsageReport {
            input_tokens: 100_000,        // $0.30
            cached_input_tokens: 800_000, // $0.24
            cache_write_tokens: 100_000,  // $0.375
            output_tokens: 20_000,        // $0.30
            reasoning_tokens: 5_000,
            latency_ms: 850,
        };
        approx_eq(usage.cost_usd(&pricing), 1.215);
        approx_eq(usage.cache_hit_ratio(), 0.8);

        let zero = UsageReport::default();
        approx_eq(zero.cache_hit_ratio(), 0.0);
        approx_eq(zero.cost_usd(&pricing), 0.0);
    }

    #[test]
    fn synthetic_hf_ids_classify_case_insensitively() {
        let price = |m: &str| ModelPricing::for_model(&ModelId::new(ProviderId::Synthetic, m));
        approx_eq(
            price("hf:deepseek-ai/DeepSeek-V4.1-Flash-1017").input_per_mtok_usd,
            0.27,
        );
        approx_eq(
            price("hf:moonshotai/Kimi-K3.1-Pro").input_per_mtok_usd,
            0.60,
        );
        approx_eq(price("hf:zai-org/GLM-5.3").input_per_mtok_usd, 0.50);
        // Stable aliases fall through to the generic Synthetic default.
        approx_eq(price("syn:large:text").input_per_mtok_usd, 0.50);
        let spec = ProviderCacheSpec::for_model(&ModelId::new(
            ProviderId::Synthetic,
            "hf:deepseek-ai/DeepSeek-V4.1-Flash-1017",
        ));
        assert!(!spec.supports_vision);
    }

    #[test]
    fn ledger_accumulates_models_and_checks_budgets() {
        let mut ledger = CostLedger::new();
        let sonnet = ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-5");
        let kimi = ModelId::new(ProviderId::Synthetic, "hf:moonshotai/Kimi-K3.1-Pro");
        let local = ModelId::new(ProviderId::Local, "llama-3.3-70b");

        let c1 = ledger.record(
            &sonnet,
            UsageReport {
                input_tokens: 1_000_000,
                cached_input_tokens: 0,
                cache_write_tokens: 0,
                output_tokens: 100_000,
                reasoning_tokens: 0,
                latency_ms: 400,
            },
        );
        // $3.00 + $1.50 = $4.50
        approx_eq(c1, 4.50);

        let c2 = ledger.record(
            &kimi,
            UsageReport {
                input_tokens: 500_000,
                cached_input_tokens: 500_000,
                cache_write_tokens: 0,
                output_tokens: 100_000,
                reasoning_tokens: 0,
                latency_ms: 300,
            },
        );
        // Kimi: 0.5*0.60 + 0.5*0.15 + 0.1*2.50 = 0.30 + 0.075 + 0.25 = 0.625
        approx_eq(c2, 0.625);

        let c3 = ledger.record(
            &local,
            UsageReport {
                input_tokens: 100_000,
                cached_input_tokens: 400_000,
                cache_write_tokens: 0,
                output_tokens: 50_000,
                reasoning_tokens: 0,
                latency_ms: 120,
            },
        );
        approx_eq(c3, 0.0);

        approx_eq(ledger.total_cost_usd(), 5.125);
        assert_eq!(ledger.call_count(), 3);
        assert_eq!(ledger.total_tokens(), 2_750_000);
        assert_eq!(ledger.model_entry(&sonnet).unwrap().calls, 1);

        assert!(!ledger.exceeds_usd_budget(5.125));
        assert!(ledger.exceeds_usd_budget(5.0));
        assert!(!ledger.exceeds_token_budget(2_750_000));
        assert!(ledger.exceeds_token_budget(2_749_999));
    }

    fn syn(id: &str) -> ModelId {
        ModelId::new(ProviderId::Synthetic, id)
    }

    #[test]
    fn listed_prices_override_for_that_model_only_and_free_cache_writes_stay_free() {
        let small = syn("syn:small:text");
        let other = syn("hf:x/Other");
        let mut ledger = CostLedger::new();
        // A plain ledger knows nothing about the built-in list prices.
        assert!(!ledger.pricing_known(&small));
        assert_eq!(ledger.price_source(&small), PRICE_SOURCE_DEFAULT);

        let live = ModelPricing {
            input_per_mtok_usd: 0.10,
            cached_input_per_mtok_usd: 0.02,
            cache_write_per_mtok_usd: 0.0,
            output_per_mtok_usd: 0.50,
        };
        ledger.set_listed_pricing(small.clone(), live, price_source_live(1_790_000_000_000));
        assert_eq!(ledger.pricing_for(&small), live);
        assert!(ledger.pricing_known(&small));
        assert_eq!(ledger.price_source(&small), "live catalogue 2026-09-21");
        assert_eq!(ledger.listed_pricing(&small), Some(live));
        // The generic profile for Synthetic charges a write like an input token; the listed
        // prices say writes are free, and only this model's profile changes.
        let generic = ProviderCacheSpec::for_model(&small);
        assert_eq!(generic.cache_write_multiplier, 1.0);
        let spec = ledger.cache_spec_for(&small);
        assert_eq!(spec.cache_write_multiplier, 0.0);
        assert!((spec.cache_read_multiplier - 0.2).abs() < 1e-12);
        assert_eq!(spec.min_cache_tokens, generic.min_cache_tokens);
        assert_eq!(ledger.cache_spec_for(&other), ProviderCacheSpec::for_model(&other));
        assert!(!ledger.pricing_known(&other));

        // Cost uses the listed prices, and a cache write costs nothing.
        let cost = ledger.record(
            &small,
            UsageReport {
                input_tokens: 1_000_000,
                cached_input_tokens: 1_000_000,
                cache_write_tokens: 5_000_000,
                output_tokens: 1_000_000,
                reasoning_tokens: 0,
                latency_ms: 0,
            },
        );
        approx_eq(cost, 0.10 + 0.02 + 0.50);
    }

    #[test]
    fn builtin_list_prices_cover_the_synthetic_ids_by_name_when_enabled() {
        let table = [
            ("syn:small:text", 0.10, 0.02, 0.50),
            ("hf:zai-org/GLM-4.7-Flash", 0.10, 0.02, 0.50),
            ("hf:zai-org/GLM-5.3-Flash", 0.15, 0.04, 0.50),
            ("hf:zai-org/GLM-5.3", 1.40, 0.26, 4.40),
            ("syn:large:text", 0.60, 0.03, 1.20),
            ("hf:deepseek-ai/DeepSeek-V4.1-Flash-1017", 0.60, 0.03, 1.20),
            ("syn:large:vision", 2.00, 0.20, 10.00),
            ("hf:moonshotai/Kimi-K3.1-Pro", 2.00, 0.20, 10.00),
            ("syn:small:vision", 0.08, 0.02, 0.40),
            ("hf:inkling/Inkling-2-Mini", 0.08, 0.02, 0.40),
            ("hf:Qwen/Qwen3.8-27B", 0.45, 0.09, 2.20),
            ("hf:openai/gpt-oss-120b", 0.10, 0.02, 0.10),
        ];
        let mut ledger = CostLedger::new();
        ledger.use_builtin_list_prices(true);
        for (id, input, read, output) in table {
            let m = syn(id);
            let p = ledger.pricing_for(&m);
            assert_eq!(
                (p.input_per_mtok_usd, p.cached_input_per_mtok_usd, p.cache_write_per_mtok_usd, p.output_per_mtok_usd),
                (input, read, 0.0, output),
                "{id}"
            );
            assert!(ledger.pricing_known(&m), "{id}");
            assert_eq!(ledger.price_source(&m), "built-in 2026-12-01", "{id}");
            assert_eq!(ledger.cache_spec_for(&m).cache_write_multiplier, 0.0, "{id}");
        }
        // Not in the table: a guess, as before. Other providers are untouched.
        assert!(!ledger.pricing_known(&syn("hf:x/Unlisted")));
        assert_eq!(ledger.pricing_for(&syn("hf:x/Unlisted")), ModelPricing::for_model(&syn("hf:x/Unlisted")));
        let sonnet = ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-5");
        assert_eq!(ledger.pricing_for(&sonnet), ModelPricing::for_model(&sonnet));
        // The materializer's view (`ModelPricing::for_model`) is unchanged: it never sees the table.
        approx_eq(ModelPricing::for_model(&syn("syn:small:text")).input_per_mtok_usd, 0.50);
        // A fetched price wins over the built-in one.
        let live = ModelPricing { input_per_mtok_usd: 0.2, ..ledger.pricing_for(&syn("syn:small:text")) };
        ledger.set_listed_pricing(syn("syn:small:text"), live, price_source_live(1_790_000_000_000));
        assert_eq!(ledger.pricing_for(&syn("syn:small:text")).input_per_mtok_usd, 0.2);
    }

    #[test]
    fn iso_dates_are_utc_calendar_dates() {
        assert_eq!(iso_date(0), "1970-01-01");
        assert_eq!(iso_date(951_782_400_000), "2000-02-29");
        assert_eq!(iso_date(1_700_000_000_000), "2023-11-14");
        assert_eq!(iso_date(1_798_761_599_999), "2026-12-31");
        assert_eq!(iso_date(1_798_761_600_000), "2027-01-01");
    }
}
