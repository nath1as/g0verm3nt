//! The shadow baseline of `/agatho`: what an ordinary append-only harness would have paid for
//! the same work. AGATHO-METRICS.md section 3. **This is the only module that computes it.**
//!
//! # What is modelled (every assumption, as coded)
//!
//! The model is `bench.rs`' architecture A, the very same code: [`LinearHarness`] builds the
//! prompt with [`build_linear_prompt`](crate::bench), compacts it with `maybe_compact_linear`
//! and prices it through a [`PrefixCacheSimulator`](crate::bench::PrefixCacheSimulator). Nothing
//! of that logic is copied here; this module only feeds it the real conversation.
//!
//! 1. **Same steps.** The baseline receives one call for every real call of the mind and
//!    produces the same output tokens as the real call ([`ASSUMPTION_SAME_STEPS`]). It cannot
//!    know whether an ordinary harness would have taken other steps.
//! 2. **Full tools and system text on every call.** The tool list is the engine's frozen core
//!    tool set (deferred MCP tools are not counted, which understates the baseline). The system
//!    text is tier 0 plus tier 1 *as of the first call after the daemon started*, frozen
//!    afterwards, which understates the baseline when memory grows.
//! 3. **Raw tool outputs, capped.** Every user message, assistant message and tool output stays
//!    in an append-only transcript. A tool output counts at most [`TOOL_OUTPUT_CAP_CHARS`]
//!    characters. Repeated reads are kept (nothing is deduplicated) and **counted in full**:
//!    when the real system answers a file read with an "unchanged since last read" stub or a
//!    folded view, the baseline's tool result is the whole requested file (still capped), as an
//!    ordinary harness would have received it again ([`ASSUMPTION_REPEATED_READS`]). The engine
//!    passes that size as `baseline_full`; the "tool output trimmed" figures keep describing
//!    what really happened.
//! 4. **Compaction** at [`LINEAR_COMPACTION_RATIO_PCT`] percent of the budget, with the
//!    benchmark's constants (summary size, kept turns, summarisation output tokens). The budget
//!    is the engine's configured budget, the real mind's own window.
//! 5. **Provider caching with the real clock.** The simulator applies the provider's cache
//!    rules, TTL and minimum sizes. Its idle time between two calls is the real time between
//!    the two requests' starts, so an idle gap longer than the TTL expires the baseline's cache
//!    exactly as it expires the real one. After a compaction the benchmark convention (200 ms
//!    of simulated summarisation time) shifts the simulator's own clock by 200 ms; the shift
//!    is negligible against the TTL.
//!    **Prices and cache physics.** The baseline is priced with the same [`ModelPricing`] as the
//!    real calls (the provider's live list prices when known), and its [`ProviderCacheSpec`]
//!    takes its read and write multipliers from those prices, so a provider that writes its
//!    cache for free (Synthetic) gives the baseline free cache writes too.
//! 6. **Tokens from characters.** The baseline counts tokens as characters divided by the
//!    calibrated characters-per-token ratio of the call's model ([`super::Calibration`]).
//! 7. **Two baselines.** `linear_cached` (provider caching, the headline) and `linear_uncached`
//!    (no caching at all: every prompt token at the plain input rate, an upper bound).
//! 8. **Restart.** The transcript and the simulated cache live in memory: after a daemon restart
//!    the baseline starts again from an empty transcript, while the real mind keeps its history.
//!    This understates the baseline.
//! 9. **Memory bound.** The simulator keeps at most [`BASELINE_MAX_CHECKPOINTS`] cached
//!    prefixes (least recently used dropped first); the benchmark has no bound.
//!
//! # Prefix identity without content
//!
//! The simulator decides cache hits by comparing prompt *bytes*. The baseline never stores the
//! conversation's text. Every text arrives as a [`Sized`]: its length in characters and a stable
//! FNV-1a hash. It is replaced by a *filler* of exactly that many ASCII characters derived only
//! from the hash ([`filler`]): the same text always becomes the same filler, different texts
//! diverge at their first characters, and the token estimate (characters divided by the ratio)
//! is identical to the one the real text would give. Only the filler lives in memory, for the
//! life of the baseline's transcript; nothing of it is ever persisted, only the resulting
//! numbers are. Differences from real bytes: two different texts that share a long common
//! prefix would share part of a block for automatic-prefix providers (real bytes) but not here,
//! and JSON escaping makes real serialised blocks a little longer than their filler (this
//! affects only prefix lengths inside a block, never token counts).

use agd_core::pricing::{ModelPricing, ProviderCacheSpec, UsageReport};
use agd_core::schema::{
    AssistantStep, ContentBlock, InputSource, ModelId, StreamExchange, TaintLevel, ToolCall,
    ToolDef, ToolResult, TurnOutcome,
};
use serde_json::Value;

use super::events::{AssistantMessage, AssistantPart, Sized};
use crate::bench::{LinearHarness, PrefixCacheSimulator, sanitize_cpt};
#[allow(unused_imports)]
use crate::bench::LINEAR_COMPACTION_RATIO_PCT;

/// A tool output counts at most this many characters in the baseline, as in common harnesses.
pub const TOOL_OUTPUT_CAP_CHARS: usize = 30_000;

/// The simulator keeps at most this many cached prefixes (memory bound for long runs).
pub const BASELINE_MAX_CHECKPOINTS: usize = 64;

/// Shown with every estimated figure.
pub const ASSUMPTION_SAME_STEPS: &str = "same steps and outputs";
pub const ASSUMPTION_CAP: &str = "raw tool output capped at 30k chars";
pub const ASSUMPTION_REPEATED_READS: &str = "repeated reads counted in full for the baseline";
pub const ASSUMPTION_COMPACTION: &str = "compaction at 80%";
pub const ASSUMPTION_CACHE: &str = "provider prompt cache with the real clock and TTL";
pub const ASSUMPTION_TOKENS: &str = "baseline tokens from characters and the calibrated ratio";
pub const ASSUMPTION_SUBAGENTS: &str =
    "subagent usage held at measured tokens and cost on both sides, routing and side calls charged to actual usage, headless calls excluded";
pub const ASSUMPTION_RESTART: &str = "baseline transcript restarts empty when the daemon restarts";

/// All assumptions of the baseline, in display order.
pub fn assumptions() -> Vec<String> {
    [
        ASSUMPTION_SAME_STEPS,
        ASSUMPTION_CAP,
        ASSUMPTION_REPEATED_READS,
        ASSUMPTION_COMPACTION,
        ASSUMPTION_CACHE,
        ASSUMPTION_TOKENS,
        ASSUMPTION_SUBAGENTS,
        ASSUMPTION_RESTART,
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect()
}

/// A deterministic ASCII text of exactly `len` characters derived from `seed` alone.
pub fn filler(len: usize, seed: u64) -> String {
    const ALPHABET: &[u8; 36] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut state = seed ^ 0x9e37_79b9_7f4a_7c15;
    let mut out = String::with_capacity(len);
    for _ in 0..len {
        // xorshift64*: cheap, well mixed, never stuck at zero for a non-zero state.
        if state == 0 {
            state = 0x9e37_79b9_7f4a_7c15;
        }
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let r = state.wrapping_mul(0x2545_f491_4f6c_dd1d);
        out.push(ALPHABET[(r >> 59) as usize % ALPHABET.len()] as char);
    }
    out
}

/// A JSON value whose `to_string()` has exactly `chars` characters, derived from `seed`.
fn args_placeholder(chars: usize, seed: u64) -> Value {
    match chars {
        0 | 1 => Value::from(0),
        n => Value::String(filler(n - 2, seed)),
    }
}

/// What the baseline needs to know about one real call, besides time and output tokens.
pub struct BaselineInput<'a> {
    pub model: &'a ModelId,
    pub pricing: ModelPricing,
    /// Cache rules of the model, multipliers already taken from `pricing`.
    pub spec: ProviderCacheSpec,
    pub tools: &'a [ToolDef],
    pub system: Sized,
    pub chars_per_token: f64,
}

/// What one real call would have cost an ordinary harness. Numbers only.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct BaselineCharge {
    /// Cost with provider caching (the summarisation call of a compaction included).
    pub cached_usd: f64,
    /// Cost with no caching at all.
    pub uncached_usd: f64,
    /// Usage the cached simulation produced, compaction included.
    pub cached_usage: UsageReport,
    /// Prompt tokens of the same calls without caching.
    pub uncached_prompt_tokens: u64,
    pub compactions: u32,
    pub overflows: u32,
}

/// The shadow ordinary harness.
pub struct LinearBaseline {
    tool_cap: usize,
    budget_tokens: usize,
    harness: Option<LinearHarness>,
    /// Exchanges received before the first call created the harness.
    pending: Vec<StreamExchange>,
    last_model: Option<ModelId>,
    last_start_ms: Option<u64>,
    next_seq: u64,
}

impl LinearBaseline {
    pub fn new(tool_cap_chars: usize, budget_tokens: usize) -> Self {
        Self {
            tool_cap: tool_cap_chars,
            budget_tokens: budget_tokens.max(1),
            harness: None,
            pending: Vec::new(),
            last_model: None,
            last_start_ms: None,
            next_seq: 1,
        }
    }

    /// Exchanges currently in the baseline's transcript (after compaction), for tests.
    pub fn transcript_len(&self) -> usize {
        self.harness
            .as_ref()
            .map_or(self.pending.len(), |h| h.exchanges.len())
    }

    fn exchanges_mut(&mut self) -> &mut Vec<StreamExchange> {
        match &mut self.harness {
            Some(h) => &mut h.exchanges,
            None => &mut self.pending,
        }
    }

    /// Append a new user message (an exchange of the mind) to the transcript.
    pub fn user_message(&mut self, user: Sized, pre_turn: Option<Sized>) {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.exchanges_mut().push(StreamExchange {
            node: None,
            seq,
            source: InputSource::InteractiveUser,
            user_text: filler(user.chars, user.hash),
            pre_turn_context: pre_turn.map(|p| filler(p.chars, p.hash)),
            images: Vec::new(),
            taint: TaintLevel::TrustedUser,
            steps: Vec::new(),
            outcome: TurnOutcome::Completed,
            timestamp_ms: 0,
        });
    }

    /// Append what the model said after its call.
    pub fn assistant_message(&mut self, msg: &AssistantMessage) {
        let Some(model) = self.last_model.clone() else {
            return;
        };
        let blocks: Vec<ContentBlock> = msg
            .parts
            .iter()
            .map(|p| match p {
                AssistantPart::Text(t) => ContentBlock::Text {
                    text: filler(t.chars, t.hash),
                },
                AssistantPart::ToolUse { id, name, args } => ContentBlock::ToolUse(ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: args_placeholder(args.chars, args.hash),
                    malformed: None,
                    repaired: false,
                }),
            })
            .collect();
        if let Some(last) = self.exchanges_mut().last_mut() {
            last.steps.push(AssistantStep {
                model,
                blocks,
                tool_results: Vec::new(),
                post_tool_notices: Vec::new(),
            });
        }
    }

    /// Append the output of a tool call (capped) to the step that made the call. `raw` is what
    /// the real system produced; `baseline_full`, when given, is what an ordinary harness would
    /// have received instead (the whole file for a residual or folded read) and replaces it.
    pub fn tool_result(
        &mut self,
        tool_call_id: &str,
        raw: Sized,
        baseline_full: Option<Sized>,
        is_error: bool,
    ) {
        let raw = baseline_full.unwrap_or(raw);
        let cap = self.tool_cap;
        let Some(last) = self.exchanges_mut().last_mut() else {
            return;
        };
        let Some(step) = last.steps.iter_mut().rev().find(|s| {
            s.blocks
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolUse(c) if c.id == tool_call_id))
        }) else {
            return;
        };
        step.tool_results.push(ToolResult {
            tool_call_id: tool_call_id.to_string(),
            content: filler(raw.chars.min(cap), raw.hash),
            is_error,
            taint: TaintLevel::LocalRepo,
        });
    }

    /// Give every tool use without a result an empty one, so the transcript always projects to
    /// a valid wire conversation (a budget-exhausted step, for instance, has no tool events).
    fn complete_results(&mut self) {
        for ex in self.exchanges_mut().iter_mut().rev().take(1) {
            for step in &mut ex.steps {
                let missing: Vec<String> = step
                    .blocks
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::ToolUse(c)
                            if !step.tool_results.iter().any(|r| r.tool_call_id == c.id) =>
                        {
                            Some(c.id.clone())
                        }
                        _ => None,
                    })
                    .collect();
                for id in missing {
                    step.tool_results.push(ToolResult {
                        tool_call_id: id,
                        content: String::new(),
                        is_error: true,
                        taint: TaintLevel::LocalRepo,
                    });
                }
            }
        }
    }

    fn fresh_sim(model: &ModelId, spec: ProviderCacheSpec, pricing: ModelPricing) -> PrefixCacheSimulator {
        let mut sim = PrefixCacheSimulator::with_spec(model.clone(), spec, pricing);
        sim.set_max_checkpoints(Some(BASELINE_MAX_CHECKPOINTS));
        sim
    }

    /// Price one real call as an ordinary harness would have paid for it. `start_ms` is when the
    /// real request started (the real clock: it drives cache expiry), `output_tokens` what the
    /// real call produced. `None` when the baseline holds no user message yet.
    pub fn call(
        &mut self,
        input: &BaselineInput<'_>,
        start_ms: u64,
        output_tokens: u64,
    ) -> Option<BaselineCharge> {
        self.complete_results();
        if self.harness.is_none() {
            if self.pending.is_empty() {
                return None;
            }
            let mut h = LinearHarness::new(
                Self::fresh_sim(input.model, input.spec.clone(), input.pricing),
                input.chars_per_token,
                input.tools.to_vec(),
                filler(input.system.chars, input.system.hash),
                self.budget_tokens,
            );
            h.exchanges = std::mem::take(&mut self.pending);
            self.harness = Some(h);
        }
        let h = self.harness.as_mut()?;
        if h.model != *input.model {
            // A different model has its own provider cache; the transcript carries over.
            h.sim = Self::fresh_sim(input.model, input.spec.clone(), input.pricing);
            h.model = input.model.clone();
        }
        self.last_model = Some(input.model.clone());
        h.cpt = sanitize_cpt(input.chars_per_token);
        if h.tools.len() != input.tools.len() {
            h.tools = input.tools.to_vec();
        }

        let mut delay_ms = self
            .last_start_ms
            .map_or(0, |last| start_ms.saturating_sub(last));
        self.last_start_ms = Some(start_ms);

        let cost_before = h.sim.ledger().total_cost_usd();
        let usage_before = h.sim.ledger().total_usage();
        let compactions_before = h.compaction_count;
        let overflows_before = h.overflow_count;
        h.call(&mut delay_ms, output_tokens);
        let usage_after = h.sim.ledger().total_usage();

        let cached_usage = UsageReport {
            input_tokens: usage_after.input_tokens - usage_before.input_tokens,
            cached_input_tokens: usage_after.cached_input_tokens - usage_before.cached_input_tokens,
            cache_write_tokens: usage_after.cache_write_tokens - usage_before.cache_write_tokens,
            output_tokens: usage_after.output_tokens - usage_before.output_tokens,
            reasoning_tokens: 0,
            latency_ms: 0,
        };
        let uncached_prompt_tokens = cached_usage.total_prompt_tokens();
        let uncached_usd = (uncached_prompt_tokens as f64 * input.pricing.input_per_mtok_usd
            + cached_usage.output_tokens as f64 * input.pricing.output_per_mtok_usd)
            / 1_000_000.0;
        Some(BaselineCharge {
            cached_usd: h.sim.ledger().total_cost_usd() - cost_before,
            uncached_usd,
            cached_usage,
            uncached_prompt_tokens,
            compactions: u32::try_from(h.compaction_count - compactions_before).unwrap_or(u32::MAX),
            overflows: u32::try_from(h.overflow_count - overflows_before).unwrap_or(u32::MAX),
        })
    }
}
