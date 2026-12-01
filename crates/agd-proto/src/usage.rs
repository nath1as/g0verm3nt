//! Provider usage telemetry.

use serde::{Deserialize, Serialize};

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

