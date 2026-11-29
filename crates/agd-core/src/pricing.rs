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
            ProviderId::Local => Self {
                min_cache_tokens: 0,
                cache_ttl_ms: 0,
                supports_explicit_breakpoints: false,
                supports_rolling_bp3: false,
                supports_vision: false,
                cache_write_multiplier: 1.0,
                cache_read_multiplier: 0.0,
            },
            ProviderId::Agy => Self {
                min_cache_tokens: 4_096,
                cache_ttl_ms: 300_000,
                supports_explicit_breakpoints: false,
                supports_rolling_bp3: false,
                supports_vision: false,
                cache_write_multiplier: 1.0,
                cache_read_multiplier: 0.0,
            },
        }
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
            ProviderId::Gemini | ProviderId::Agy => {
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
            ProviderId::Local => {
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

/// Exact token and latency telemetry reported by a provider call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageReport {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub latency_ms: u64,
}

impl UsageReport {
    /// Compute the exact billed USD cost of this call under `pricing`.
    ///
    /// Note: `reasoning_tokens` is a telemetry breakdown of `output_tokens` and is
    /// already billed via `output_tokens`.
    pub fn cost_usd(&self, pricing: &ModelPricing) -> f64 {
        const PER_MTOK: f64 = 1_000_000.0;
        let input_cost = (self.input_tokens as f64 / PER_MTOK) * pricing.input_per_mtok_usd;
        let cached_cost =
            (self.cached_input_tokens as f64 / PER_MTOK) * pricing.cached_input_per_mtok_usd;
        let write_cost =
            (self.cache_write_tokens as f64 / PER_MTOK) * pricing.cache_write_per_mtok_usd;
        let output_cost = (self.output_tokens as f64 / PER_MTOK) * pricing.output_per_mtok_usd;
        input_cost + cached_cost + write_cost + output_cost
    }

    /// Fraction of prompt input tokens served from KV prefix cache:
    /// `cached / (input + cached + cache_write)`. Returns `0.0` when total prompt tokens is `0`.
    pub fn cache_hit_ratio(&self) -> f64 {
        let total = self.total_prompt_tokens();
        if total == 0 {
            0.0
        } else {
            self.cached_input_tokens as f64 / total as f64
        }
    }

    /// Total prompt tokens (`input + cached_input + cache_write`).
    pub fn total_prompt_tokens(&self) -> u64 {
        self.input_tokens + self.cached_input_tokens + self.cache_write_tokens
    }

    /// Total billed tokens (`total_prompt_tokens + output_tokens`).
    pub fn total_tokens(&self) -> u64 {
        self.total_prompt_tokens() + self.output_tokens
    }

    /// Accumulate `other` into `self`.
    pub fn accumulate(&mut self, other: &Self) {
        self.input_tokens += other.input_tokens;
        self.cached_input_tokens += other.cached_input_tokens;
        self.cache_write_tokens += other.cache_write_tokens;
        self.output_tokens += other.output_tokens;
        self.reasoning_tokens += other.reasoning_tokens;
        self.latency_ms += other.latency_ms;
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
        let spec = ProviderCacheSpec::for_model(model);
        let name = model.model.to_ascii_lowercase();

        match model.provider {
            ProviderId::Anthropic => {
                if name.contains("opus") {
                    Self::from_spec(15.0, 75.0, &spec)
                } else if name.contains("haiku-4-5") || name.contains("haiku-4.5") {
                    Self::from_spec(1.0, 5.0, &spec)
                } else if name.contains("haiku") {
                    Self::from_spec(0.80, 4.0, &spec)
                } else {
                    // Sonnet family default
                    Self::from_spec(3.0, 15.0, &spec)
                }
            }
            ProviderId::OpenAi => {
                if name.contains("gpt-4o-mini") {
                    Self::from_spec(0.15, 0.60, &spec)
                } else if name.contains("gpt-4.1-mini") {
                    Self::from_spec(0.40, 1.60, &spec)
                } else if name.contains("gpt-4.1") {
                    Self::from_spec(2.0, 8.0, &spec)
                } else if name.contains("gpt-5") {
                    Self::from_spec(1.25, 10.0, &spec)
                } else if name.starts_with("o4-mini") {
                    Self::from_spec(1.10, 4.40, &spec)
                } else if name.starts_with("o3") {
                    Self::from_spec(2.0, 8.0, &spec)
                } else {
                    Self::from_spec(2.50, 10.0, &spec)
                }
            }
            ProviderId::Gemini => {
                if name.contains("flash-lite") {
                    Self::from_spec(0.10, 0.40, &spec)
                } else if name.contains("flash") {
                    Self::from_spec(0.30, 2.50, &spec)
                } else {
                    // Gemini Pro default
                    Self::from_spec(1.25, 10.0, &spec)
                }
            }
            ProviderId::Synthetic => {
                if name.contains("deepseek") {
                    Self::from_spec(0.27, 1.10, &spec)
                } else if name.contains("kimi") {
                    Self::from_spec(0.60, 2.50, &spec)
                } else if name.contains("glm") {
                    Self::from_spec(0.50, 2.0, &spec)
                } else if name.contains("sonnet") {
                    Self::from_spec(3.0, 15.0, &spec)
                } else if name.contains("opus") {
                    Self::from_spec(15.0, 75.0, &spec)
                } else {
                    // Generic `syn:*` default
                    Self::from_spec(0.50, 2.0, &spec)
                }
            }
            ProviderId::Local | ProviderId::Agy => Self {
                input_per_mtok_usd: 0.0,
                cached_input_per_mtok_usd: 0.0,
                cache_write_per_mtok_usd: 0.0,
                output_per_mtok_usd: 0.0,
            },
        }
    }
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
    total_usage: UsageReport,
    total_cost_usd: f64,
    call_count: u64,
}

impl CostLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a custom [`ModelPricing`] override for `model`.
    pub fn set_pricing(&mut self, model: ModelId, pricing: ModelPricing) {
        self.custom_pricing.insert(model, pricing);
    }

    /// Resolve effective pricing for `model` (custom override or built-in catalog).
    pub fn pricing_for(&self, model: &ModelId) -> ModelPricing {
        self.custom_pricing
            .get(model)
            .copied()
            .unwrap_or_else(|| ModelPricing::for_model(model))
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

    pub fn total_usage(&self) -> &UsageReport {
        &self.total_usage
    }

    pub fn total_cost_usd(&self) -> f64 {
        self.total_cost_usd
    }

    pub fn total_tokens(&self) -> u64 {
        self.total_usage.total_tokens()
    }

    pub fn call_count(&self) -> u64 {
        self.call_count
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
        self.total_tokens() > limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx_eq(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-12, "expected {b}, got {a}");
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
    fn ledger_accumulates_models_and_checks_budgets() {
        let mut ledger = CostLedger::new();
        let sonnet = ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-5");
        let kimi = ModelId::new(ProviderId::Synthetic, "kimi-k3.1-pro");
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
}
