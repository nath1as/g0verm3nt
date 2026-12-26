//! M2 Empirical A/B/C Benchmark Harness (`tokenbench.app` discipline).
//!
//! Compares three context architectures head-to-head over realistic multi-turn coding,
//! cross-project subagent, and long-horizon idle-TTL workloads using exact token-prefix
//! KV cache physics (`PrefixCacheSimulator`) and `agd_core` pricing/materialization/elision:
//! - **A (`LinearTranscript`)**: Append-only chat history with raw tool outputs, repeated file
//!   reads, summary compaction on window pressure, and full linear context inheritance.
//! - **B (`NaivePresent`)**: Fluid `Present` with in-place shard mutations and stale tool
//!   ejection, without stability tiers or Rolling BP 3.
//! - **C (`CacheAwarePresent`)**: Full `agathodaemon` [`Resolve`] architecture with frozen `tools[]`,
//!   Tier 0 BP 1, time-pinned Tier 1 BP 2, epoch-immutable Tier 2 with Rolling BP 3,
//!   proactive deterministic elision (`elide_tool_output`), and 3-trigger TTL/hysteresis rebase.

use std::collections::BTreeMap;
use std::fmt;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use agd_core::elision::{ElisionConfig, elide_tool_output};
use agd_core::pricing::{CostLedger, ModelPricing, ProviderCacheSpec, UsageReport};
use agd_core::resolve::{CachePolicy, MaterializeInput, PromptPlan, RebaseTrigger, Resolve};
use agd_core::schema::{
    AssistantStep, ContentBlock, InputSource, MessageRole, ModelId, MountedShardView, Prop,
    ProviderId, ShardEntry, ShardId, StreamExchange, TaintLevel, ToolCall, ToolDef, ToolResult,
    TurnOutcome, canonical_json_bytes,
};
use agd_core::wire::{WireMessage, WireOptions, project_exchanges};

const MAX_ANTHROPIC_BREAKPOINTS: usize = 4;
const BLOCK_BOUNDARY_MARKER: &[u8] = b"\n--agd-block--\n";
const NAIVE_TOOL_RETENTION_TURNS: usize = 2;
pub(crate) const LINEAR_COMPACTION_RATIO_PCT: usize = 80;
pub(crate) const LINEAR_COMPACTION_KEEP_TURNS: usize = 2;
pub(crate) const LINEAR_COMPACTION_SUMMARY_CHARS: usize = 6_000;
pub(crate) const LINEAR_COMPACTION_OUTPUT_TOKENS: u64 = 1_200;
pub(crate) const MIN_CHARS_PER_TOKEN: f64 = 1.5;
pub(crate) const MAX_CHARS_PER_TOKEN: f64 = 6.0;

/// Context architecture variants compared in the M2 A/B/C benchmark.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BenchArchitecture {
    /// Standard append-only chat session with raw tool outputs and summary compaction.
    LinearTranscript,
    /// Fluid `Present` mutating shards in-place and ejecting stale tool outputs without stability tiers or Rolling BP 3.
    NaivePresent,
    /// Full `agathodaemon` `Resolve` architecture with Tier 0/1/2 stability, Rolling BP 3, elision, and 3-trigger rebase.
    CacheAwarePresent,
}

impl BenchArchitecture {
    /// All benchmarked architectures in canonical A/B/C order.
    pub const ALL: [Self; 3] = [
        Self::LinearTranscript,
        Self::NaivePresent,
        Self::CacheAwarePresent,
    ];

    /// Human-readable display label.
    pub fn label(self) -> &'static str {
        match self {
            Self::LinearTranscript => "A: LinearTranscript",
            Self::NaivePresent => "B: NaivePresent",
            Self::CacheAwarePresent => "C: CacheAwarePresent",
        }
    }
}

impl fmt::Display for BenchArchitecture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// One serialized cacheable unit of a prompt sent to [`PrefixCacheSimulator`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheBlock {
    pub label: String,
    pub bytes: Vec<u8>,
    pub tokens: u64,
    pub breakpoint: bool,
}

/// Ordered sequence of cacheable prompt blocks representing a complete LLM request.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SimulatedPrompt {
    pub blocks: Vec<CacheBlock>,
}

impl SimulatedPrompt {
    /// Sum of prompt tokens across all blocks.
    pub fn total_tokens(&self) -> u64 {
        self.blocks.iter().map(|b| b.tokens).sum()
    }
}

#[derive(Debug, Clone)]
struct CachedCheckpoint {
    prefix_bytes: Vec<u8>,
    tokens: u64,
    last_used_ms: u64,
}

/// Exact token-prefix KV cache physics simulator supporting both Anthropic 4-breakpoint
/// caching and automatic prefix matching, TTL expiration, `min_cache_tokens` floors,
/// and exact `agd_core::pricing` USD billing.
#[derive(Debug, Clone)]
pub struct PrefixCacheSimulator {
    model: ModelId,
    spec: ProviderCacheSpec,
    pricing: ModelPricing,
    ledger: CostLedger,
    now_ms: u64,
    last_call_ms: Option<u64>,
    last_prompt_bytes: Vec<u8>,
    last_block_spans: Vec<(usize, usize, u64)>,
    checkpoints: Vec<CachedCheckpoint>,
    /// Memory bound for long live runs: keep at most this many checkpoints, dropping the least
    /// recently used. `None` (the benchmark) never drops one early.
    max_checkpoints: Option<usize>,
}

impl PrefixCacheSimulator {
    /// Create a simulator using the built-in `ProviderCacheSpec` and `ModelPricing` for `model`.
    pub fn new(model: ModelId) -> Self {
        let spec = ProviderCacheSpec::for_model(&model);
        let pricing = ModelPricing::for_model(&model);
        Self::with_spec(model, spec, pricing)
    }

    /// Create a simulator with explicit cache spec and pricing overrides.
    pub fn with_spec(model: ModelId, spec: ProviderCacheSpec, pricing: ModelPricing) -> Self {
        let mut ledger = CostLedger::new();
        ledger.set_pricing(model.clone(), pricing);
        Self {
            model,
            spec,
            pricing,
            ledger,
            now_ms: 0,
            last_call_ms: None,
            last_prompt_bytes: Vec::new(),
            last_block_spans: Vec::new(),
            checkpoints: Vec::new(),
            max_checkpoints: None,
        }
    }

    /// Bound the number of cached prefixes kept (see [`Self::max_checkpoints`]).
    pub(crate) fn set_max_checkpoints(&mut self, max: Option<usize>) {
        self.max_checkpoints = max;
    }

    pub fn model(&self) -> &ModelId {
        &self.model
    }

    pub fn spec(&self) -> &ProviderCacheSpec {
        &self.spec
    }

    pub fn pricing(&self) -> &ModelPricing {
        &self.pricing
    }

    pub fn ledger(&self) -> &CostLedger {
        &self.ledger
    }

    pub fn now_ms(&self) -> u64 {
        self.now_ms
    }

    /// Simulate one LLM API request after `delay_ms` idle time, producing `output_tokens`.
    pub fn step(
        &mut self,
        prompt: &SimulatedPrompt,
        delay_ms: u64,
        output_tokens: u64,
    ) -> UsageReport {
        self.step_with_cost(prompt, delay_ms, output_tokens).0
    }

    /// Simulate one LLM API request and return `(UsageReport, cost_usd)`.
    pub fn step_with_cost(
        &mut self,
        prompt: &SimulatedPrompt,
        delay_ms: u64,
        output_tokens: u64,
    ) -> (UsageReport, f64) {
        self.now_ms = self.now_ms.saturating_add(delay_ms);

        // Check global TTL expiration since last request.
        if let Some(last_ms) = self.last_call_ms
            && self.spec.cache_ttl_ms > 0
            && self.now_ms.saturating_sub(last_ms) > self.spec.cache_ttl_ms
        {
            self.checkpoints.clear();
            self.last_prompt_bytes.clear();
            self.last_block_spans.clear();
        }

        // Expire individual checkpoints past TTL.
        if self.spec.cache_ttl_ms > 0 {
            let now = self.now_ms;
            let ttl = self.spec.cache_ttl_ms;
            self.checkpoints
                .retain(|ckpt| now.saturating_sub(ckpt.last_used_ms) <= ttl);
        }

        let flattened = flatten_prompt(prompt);
        let total_tokens = prompt.total_tokens();
        let min_tokens = self.spec.min_cache_tokens as u64;

        let (input_tokens, cached_input_tokens, cache_write_tokens) =
            if self.spec.supports_explicit_breakpoints {
                self.simulate_explicit_breakpoints(
                    &flattened.bytes,
                    &flattened.breakpoints,
                    total_tokens,
                    min_tokens,
                )
            } else {
                self.simulate_automatic_prefix(&flattened.bytes, total_tokens, min_tokens)
            };

        if let Some(max) = self.max_checkpoints
            && self.checkpoints.len() > max
        {
            self.checkpoints.sort_by_key(|c| std::cmp::Reverse(c.last_used_ms));
            self.checkpoints.truncate(max);
        }

        self.last_call_ms = Some(self.now_ms);
        self.last_prompt_bytes = flattened.bytes;
        self.last_block_spans = flattened.spans;

        let usage = UsageReport {
            input_tokens,
            cached_input_tokens,
            cache_write_tokens,
            output_tokens,
            reasoning_tokens: 0,
            latency_ms: 150 + (input_tokens + cache_write_tokens) / 50 + output_tokens * 8,
        };
        let cost = self
            .ledger
            .record_with_pricing(&self.model, usage, &self.pricing);
        (usage, cost)
    }

    fn simulate_explicit_breakpoints(
        &mut self,
        full_bytes: &[u8],
        bp_candidates: &[(usize, u64)],
        total_tokens: u64,
        min_tokens: u64,
    ) -> (u64, u64, u64) {
        // Anthropic allows at most 4 cache breakpoints per request; prefixes below `min_tokens`
        // cannot be cached.
        let eligible_bps: Vec<(usize, u64)> = bp_candidates
            .iter()
            .copied()
            .take(MAX_ANTHROPIC_BREAKPOINTS)
            .filter(|&(_, cum_tokens)| cum_tokens >= min_tokens)
            .collect();

        let mut best_cached_tokens = 0u64;
        for ckpt in &mut self.checkpoints {
            if full_bytes.starts_with(&ckpt.prefix_bytes) {
                ckpt.last_used_ms = self.now_ms;
                if ckpt.tokens > best_cached_tokens {
                    best_cached_tokens = ckpt.tokens;
                }
            }
        }
        let cached_input_tokens = best_cached_tokens.min(total_tokens);

        let (cache_write_tokens, input_tokens) =
            if let Some(&(_, highest_bp_tokens)) = eligible_bps.last() {
                let capped_bp = highest_bp_tokens.min(total_tokens);
                if capped_bp > cached_input_tokens {
                    (capped_bp - cached_input_tokens, total_tokens - capped_bp)
                } else {
                    (0, total_tokens.saturating_sub(cached_input_tokens))
                }
            } else {
                (0, total_tokens.saturating_sub(cached_input_tokens))
            };

        for (end_byte, cum_tokens) in eligible_bps {
            let prefix_slice = &full_bytes[..end_byte];
            if let Some(existing) = self
                .checkpoints
                .iter_mut()
                .find(|c| c.prefix_bytes.as_slice() == prefix_slice)
            {
                existing.last_used_ms = self.now_ms;
                existing.tokens = cum_tokens;
            } else {
                self.checkpoints.push(CachedCheckpoint {
                    prefix_bytes: prefix_slice.to_vec(),
                    tokens: cum_tokens,
                    last_used_ms: self.now_ms,
                });
            }
        }

        (input_tokens, cached_input_tokens, cache_write_tokens)
    }

    fn simulate_automatic_prefix(
        &mut self,
        full_bytes: &[u8],
        total_tokens: u64,
        min_tokens: u64,
    ) -> (u64, u64, u64) {
        let common_bytes = common_prefix_len(full_bytes, &self.last_prompt_bytes);
        let mut matched_tokens = 0u64;

        for &(start_byte, end_byte, block_tokens) in &self.last_block_spans {
            if common_bytes >= end_byte {
                matched_tokens += block_tokens;
            } else if common_bytes > start_byte {
                let content_len = end_byte.saturating_sub(start_byte + BLOCK_BOUNDARY_MARKER.len());
                if content_len > 0 {
                    let overlap = (common_bytes - start_byte).min(content_len);
                    let partial =
                        ((overlap as u128 * block_tokens as u128) / content_len as u128) as u64;
                    matched_tokens += partial;
                }
                break;
            } else {
                break;
            }
        }

        let matched_tokens = matched_tokens.min(total_tokens);
        let cached_input_tokens = if matched_tokens >= min_tokens {
            matched_tokens
        } else {
            0
        };
        let input_tokens = total_tokens.saturating_sub(cached_input_tokens);
        (input_tokens, cached_input_tokens, 0)
    }
}

struct FlattenedPrompt {
    bytes: Vec<u8>,
    spans: Vec<(usize, usize, u64)>,
    breakpoints: Vec<(usize, u64)>,
}

fn flatten_prompt(prompt: &SimulatedPrompt) -> FlattenedPrompt {
    let mut bytes = Vec::new();
    let mut spans = Vec::with_capacity(prompt.blocks.len());
    let mut breakpoints = Vec::new();
    let mut cum_tokens = 0u64;

    for block in &prompt.blocks {
        let start = bytes.len();
        bytes.extend_from_slice(&block.bytes);
        bytes.extend_from_slice(BLOCK_BOUNDARY_MARKER);
        let end = bytes.len();
        cum_tokens += block.tokens;
        spans.push((start, end, block.tokens));
        if block.breakpoint {
            breakpoints.push((end, cum_tokens));
        }
    }

    FlattenedPrompt {
        bytes,
        spans,
        breakpoints,
    }
}

fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
}

/// Semantic category of a simulated tool execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SimulatedToolKind {
    /// Bulky command/test output (elidable under `CacheAwarePresent`, archived in `History`).
    CommandLog,
    /// Reading a file from disk (candidates for `observed/*` promotion and deduplication).
    FileRead { relpath: String, content: String },
    /// Editing a file on disk (generates `TurnDiff` notice and per-file drift tracking).
    FileEdit {
        relpath: String,
        diff_summary: String,
        note: Option<String>,
    },
    /// Lightweight search query.
    Search,
}

/// Simulated tool invocation inside a [`WorkloadStep`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SimulatedToolCall {
    pub call_id: String,
    pub tool_name: String,
    pub arguments: serde_json::Value,
    pub raw_output: String,
    pub exit_code: Option<i32>,
    pub is_error: bool,
    pub taint: TaintLevel,
    pub kind: SimulatedToolKind,
}

/// Mutation applied to mounted project/topic shards before a workload step runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShardUpdate {
    pub mount_name: String,
    pub shard: ShardId,
    pub entry_key: String,
    pub entry_prop: Prop,
    pub content: String,
    pub pinned: bool,
    pub mark_stale: bool,
}

/// Scoped subagent execution spawned during a workload step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentTask {
    pub id: String,
    pub role: String,
    pub task_prompt: String,
    pub target_mounts: Vec<String>,
    pub surgical_slice: String,
    pub turns: usize,
    pub raw_tool_output_per_turn: String,
    pub output_tokens_per_turn: u64,
}

/// Single turn in a benchmark [`WorkloadScenario`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkloadStep {
    pub label: String,
    pub delay_ms: u64,
    pub user_prompt: String,
    pub pre_turn_context: Option<String>,
    pub tool_calls: Vec<SimulatedToolCall>,
    pub assistant_reply: String,
    pub output_tokens: u64,
    pub shard_updates: Vec<ShardUpdate>,
    pub focus_switch_mounts: Option<Vec<MountedShardView>>,
    pub spawn_subagents: Vec<SubagentTask>,
    pub wake_pending: bool,
    pub clean_requested: bool,
    pub security_ejection_pending: bool,
}

/// Complete multi-turn benchmark workload evaluated across A/B/C architectures.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkloadScenario {
    pub name: String,
    pub description: String,
    pub model: ModelId,
    pub budget_tokens: usize,
    pub chars_per_token: f64,
    pub tools: Vec<ToolDef>,
    pub tier0_core: Vec<(String, String)>,
    pub initial_mounts: Vec<MountedShardView>,
    pub steps: Vec<WorkloadStep>,
}

/// Recorded empirical metrics for one `(WorkloadScenario, BenchArchitecture)` run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScenarioMetrics {
    pub architecture: BenchArchitecture,
    pub total_billed_usd: f64,
    pub raw_input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub overall_cache_hit_ratio: f64,
    pub rebase_or_compaction_count: usize,
    pub context_overflow_count: usize,
    pub llm_calls: u64,
    pub task_solved: bool,
}

impl ScenarioMetrics {
    /// Total prompt tokens billed across all rates (`raw + cached + cache_write`).
    pub fn total_prompt_tokens(&self) -> u64 {
        self.raw_input_tokens + self.cached_input_tokens + self.cache_write_tokens
    }
}

/// Per-scenario comparison across all three architectures.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScenarioResult {
    pub scenario_name: String,
    pub description: String,
    pub model: ModelId,
    pub metrics: Vec<ScenarioMetrics>,
}

impl ScenarioResult {
    /// Look up metrics for a specific architecture.
    pub fn get(&self, arch: BenchArchitecture) -> Option<&ScenarioMetrics> {
        self.metrics.iter().find(|m| m.architecture == arch)
    }
}

/// Aggregate A/B/C comparison report across a suite of [`WorkloadScenario`]s.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComparisonReport {
    pub scenarios: Vec<ScenarioResult>,
}

impl ComparisonReport {
    /// Look up a scenario result by name.
    pub fn scenario(&self, name: &str) -> Option<&ScenarioResult> {
        self.scenarios.iter().find(|s| s.scenario_name == name)
    }

    /// Render a clean GitHub-flavored Markdown comparison table across all scenarios.
    pub fn to_markdown(&self) -> String {
        let mut out = String::from("# M2 Empirical A/B/C Benchmark Report\n\n");

        #[derive(Clone, Copy)]
        struct ArchTotals {
            usd: f64,
            raw: u64,
            cached: u64,
            write: u64,
            output: u64,
            rebases: usize,
            overflows: usize,
            solved: bool,
        }

        let mut totals: BTreeMap<BenchArchitecture, ArchTotals> = BTreeMap::new();

        for scenario in &self.scenarios {
            let _ = writeln!(
                out,
                "## Scenario: `{}` (`{}`)\n\n{}\n",
                scenario.scenario_name, scenario.model.model, scenario.description
            );
            out.push_str(
                "| Architecture | Billed USD | Raw Input | Cached Read | Cache Write | Output | Hit % | Rebase/Compact | Overflows | Solved |\n",
            );
            out.push_str("|---|---:|---:|---:|---:|---:|---:|---:|---:|:---:|\n");

            for m in &scenario.metrics {
                let _ = writeln!(
                    out,
                    "| {} | ${:.4} | {} | {} | {} | {} | {:.1}% | {} | {} | {} |",
                    m.architecture.label(),
                    m.total_billed_usd,
                    m.raw_input_tokens,
                    m.cached_input_tokens,
                    m.cache_write_tokens,
                    m.output_tokens,
                    m.overall_cache_hit_ratio * 100.0,
                    m.rebase_or_compaction_count,
                    m.context_overflow_count,
                    if m.task_solved { "yes" } else { "no" },
                );

                let entry = totals.entry(m.architecture).or_insert(ArchTotals {
                    usd: 0.0,
                    raw: 0,
                    cached: 0,
                    write: 0,
                    output: 0,
                    rebases: 0,
                    overflows: 0,
                    solved: true,
                });
                entry.usd += m.total_billed_usd;
                entry.raw += m.raw_input_tokens;
                entry.cached += m.cached_input_tokens;
                entry.write += m.cache_write_tokens;
                entry.output += m.output_tokens;
                entry.rebases += m.rebase_or_compaction_count;
                entry.overflows += m.context_overflow_count;
                entry.solved &= m.task_solved;
            }
            out.push('\n');
        }

        out.push_str("## Overall Totals\n\n");
        out.push_str(
            "| Architecture | Total USD | Raw Input | Cached Read | Cache Write | Output | Overall Hit % | Rebase/Compact | Overflows | All Solved |\n",
        );
        out.push_str("|---|---:|---:|---:|---:|---:|---:|---:|---:|:---:|\n");
        for (arch, t) in totals {
            let prompt_total = t.raw + t.cached + t.write;
            let hit = if prompt_total == 0 {
                0.0
            } else {
                (t.cached as f64 / prompt_total as f64) * 100.0
            };
            let _ = writeln!(
                out,
                "| {} | ${:.4} | {} | {} | {} | {} | {:.1}% | {} | {} | {} |",
                arch.label(),
                t.usd,
                t.raw,
                t.cached,
                t.write,
                t.output,
                hit,
                t.rebases,
                t.overflows,
                if t.solved { "yes" } else { "no" },
            );
        }

        out
    }
}

/// Run the full A/B/C empirical benchmark across `scenarios`.
pub fn run_ab_benchmark(scenarios: &[WorkloadScenario]) -> ComparisonReport {
    let results = scenarios
        .iter()
        .map(|scenario| {
            let metrics = BenchArchitecture::ALL
                .into_iter()
                .map(|arch| run_single_architecture(scenario, arch))
                .collect();
            ScenarioResult {
                scenario_name: scenario.name.clone(),
                description: scenario.description.clone(),
                model: scenario.model.clone(),
                metrics,
            }
        })
        .collect();
    ComparisonReport { scenarios: results }
}

/// Run the benchmark across all built-in canonical scenarios.
pub fn run_canonical_benchmark() -> ComparisonReport {
    run_ab_benchmark(&canonical_scenarios())
}

/// Run the benchmark across all built-in canonical scenarios for `model`.
pub fn run_canonical_benchmark_for_model(model: ModelId) -> ComparisonReport {
    run_ab_benchmark(&canonical_scenarios_for_model(model))
}

/// Per-model aggregate A/B/C comparison across all canonical scenarios.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelMatrixRow {
    pub model_label: String,
    pub model: ModelId,
    pub linear_usd: f64,
    pub naive_usd: f64,
    pub cache_aware_usd: f64,
    pub savings_vs_linear_pct: f64,
    pub speedup_cost_factor_vs_linear: f64,
    pub linear_prompt_tokens: u64,
    pub cache_aware_prompt_tokens: u64,
    pub prompt_token_reduction_factor: f64,
    pub cache_aware_hit_pct: f64,
}

/// Cross-provider multi-model pricing and cache-spec comparison matrix.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MultiModelMatrixReport {
    pub rows: Vec<ModelMatrixRow>,
}

impl MultiModelMatrixReport {
    /// Render a GitHub-flavored Markdown comparison table across all evaluated models.
    pub fn to_markdown(&self) -> String {
        let mut out = String::from("# M2 Multi-Model Pricing & Cache-Spec Matrix\n\n");
        out.push_str(
            "| Model | Linear USD | Naive USD | agathodaemon USD | Saved % | Cost Factor | Linear Tokens | agathodaemon Tokens | Token Reduction | KV Hit % |\n",
        );
        out.push_str("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n");
        for row in &self.rows {
            let _ = writeln!(
                out,
                "| {} | ${:.4} | ${:.4} | ${:.4} | {:.1}% | {:.2}x | {} | {} | {:.2}x | {:.1}% |",
                row.model_label,
                row.linear_usd,
                row.naive_usd,
                row.cache_aware_usd,
                row.savings_vs_linear_pct,
                row.speedup_cost_factor_vs_linear,
                row.linear_prompt_tokens,
                row.cache_aware_prompt_tokens,
                row.prompt_token_reduction_factor,
                row.cache_aware_hit_pct,
            );
        }
        out
    }
}

/// Evaluate 6 representative cross-provider models across all 3 canonical scenarios.
pub fn run_multi_model_matrix() -> MultiModelMatrixReport {
    let models = [
        (
            "gemini-2.5-flash-lite",
            ModelId::new(ProviderId::Gemini, "gemini-2.5-flash-lite"),
        ),
        (
            "gemini-2.5-flash",
            ModelId::new(ProviderId::Gemini, "gemini-2.5-flash"),
        ),
        (
            "gemini-2.5-pro",
            ModelId::new(ProviderId::Gemini, "gemini-2.5-pro"),
        ),
        (
            "claude-sonnet-4-6",
            ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-6"),
        ),
        ("gpt-4.1", ModelId::new(ProviderId::OpenAi, "gpt-4.1")),
        (
            "deepseek-r1 (synthetic)",
            ModelId::new(ProviderId::Synthetic, "deepseek-r1"),
        ),
    ];

    let rows = models
        .into_iter()
        .map(|(label, model)| {
            let report = run_canonical_benchmark_for_model(model.clone());
            let mut linear_usd = 0.0;
            let mut naive_usd = 0.0;
            let mut cache_aware_usd = 0.0;
            let mut linear_prompt_tokens = 0_u64;
            let mut cache_aware_prompt_tokens = 0_u64;
            let mut cache_aware_cached_tokens = 0_u64;

            for scenario in &report.scenarios {
                if let Some(m) = scenario.get(BenchArchitecture::LinearTranscript) {
                    linear_usd += m.total_billed_usd;
                    linear_prompt_tokens += m.total_prompt_tokens();
                }
                if let Some(m) = scenario.get(BenchArchitecture::NaivePresent) {
                    naive_usd += m.total_billed_usd;
                }
                if let Some(m) = scenario.get(BenchArchitecture::CacheAwarePresent) {
                    cache_aware_usd += m.total_billed_usd;
                    cache_aware_prompt_tokens += m.total_prompt_tokens();
                    cache_aware_cached_tokens += m.cached_input_tokens;
                }
            }

            let savings_vs_linear_pct = if linear_usd > 0.0 {
                ((linear_usd - cache_aware_usd) / linear_usd) * 100.0
            } else {
                0.0
            };
            let speedup_cost_factor_vs_linear = if cache_aware_usd > 0.0 {
                linear_usd / cache_aware_usd
            } else {
                0.0
            };
            let prompt_token_reduction_factor = if cache_aware_prompt_tokens > 0 {
                linear_prompt_tokens as f64 / cache_aware_prompt_tokens as f64
            } else {
                0.0
            };
            let cache_aware_hit_pct = if cache_aware_prompt_tokens > 0 {
                (cache_aware_cached_tokens as f64 / cache_aware_prompt_tokens as f64) * 100.0
            } else {
                0.0
            };

            ModelMatrixRow {
                model_label: label.to_string(),
                model,
                linear_usd,
                naive_usd,
                cache_aware_usd,
                savings_vs_linear_pct,
                speedup_cost_factor_vs_linear,
                linear_prompt_tokens,
                cache_aware_prompt_tokens,
                prompt_token_reduction_factor,
                cache_aware_hit_pct,
            }
        })
        .collect();

    MultiModelMatrixReport { rows }
}

fn run_single_architecture(
    scenario: &WorkloadScenario,
    arch: BenchArchitecture,
) -> ScenarioMetrics {
    match arch {
        BenchArchitecture::LinearTranscript => run_linear_transcript(scenario),
        BenchArchitecture::NaivePresent => run_naive_present(scenario),
        BenchArchitecture::CacheAwarePresent => run_cache_aware_present(scenario),
    }
}

// ============================================================================
// Architecture A: LinearTranscript
// ============================================================================

/// The ordinary append-only harness of architecture A: full tool list and system text on every
/// call, every exchange kept (raw tool output included), compaction to a summary at
/// [`LINEAR_COMPACTION_RATIO_PCT`] percent of the window, provider prompt caching through a
/// [`PrefixCacheSimulator`]. The benchmark drives it with synthetic scenarios; the live
/// shadow baseline of `/agatho` (`telemetry::baseline`) drives the very same code with the real
/// session's sizes, so the two cannot drift apart.
pub(crate) struct LinearHarness {
    pub(crate) sim: PrefixCacheSimulator,
    pub(crate) cpt: f64,
    pub(crate) model: ModelId,
    pub(crate) tools: Vec<ToolDef>,
    pub(crate) system_text: String,
    pub(crate) exchanges: Vec<StreamExchange>,
    pub(crate) budget_tokens: usize,
    pub(crate) compaction_threshold: usize,
    pub(crate) compaction_count: usize,
    pub(crate) overflow_count: usize,
    pub(crate) task_solved: bool,
}

impl LinearHarness {
    pub(crate) fn new(
        sim: PrefixCacheSimulator,
        cpt: f64,
        tools: Vec<ToolDef>,
        system_text: String,
        budget_tokens: usize,
    ) -> Self {
        Self {
            model: sim.model().clone(),
            sim,
            cpt: sanitize_cpt(cpt),
            tools,
            system_text,
            exchanges: Vec::new(),
            budget_tokens,
            compaction_threshold: (budget_tokens * LINEAR_COMPACTION_RATIO_PCT) / 100,
            compaction_count: 0,
            overflow_count: 0,
            task_solved: true,
        }
    }

    /// One LLM call over the current transcript: build the prompt, compact it first when it is
    /// over the threshold (paying a summarisation call), then step the cache simulator with
    /// `delay_ms` of idle time and `output_tokens` of output. `delay_ms` is left at what the
    /// next call of the same turn should use (the benchmark's own convention).
    pub(crate) fn call(&mut self, delay_ms: &mut u64, output_tokens: u64) {
        let prompt = build_linear_prompt(
            &self.tools,
            &self.system_text,
            &self.exchanges,
            &self.model,
            self.sim.spec(),
            self.cpt,
        );
        let prompt = maybe_compact_linear(
            prompt,
            &mut self.sim,
            delay_ms,
            &self.tools,
            &self.system_text,
            &mut self.exchanges,
            &self.model,
            self.cpt,
            self.compaction_threshold,
            self.budget_tokens,
            &mut self.compaction_count,
            &mut self.overflow_count,
            &mut self.task_solved,
        );
        self.sim.step(&prompt, *delay_ms, output_tokens);
    }
}

fn run_linear_transcript(scenario: &WorkloadScenario) -> ScenarioMetrics {
    let sim = PrefixCacheSimulator::new(scenario.model.clone());
    let system_text = build_linear_system_text(&scenario.tier0_core, &scenario.initial_mounts);
    let mut h = LinearHarness::new(
        sim,
        scenario.chars_per_token,
        scenario.tools.clone(),
        system_text,
        scenario.budget_tokens,
    );
    let cpt = h.cpt;
    let mut now_ms = 0u64;

    for (seq, step) in (1u64..).zip(&scenario.steps) {
        now_ms = now_ms.saturating_add(step.delay_ms);

        // Append new user prompt as a fresh exchange.
        h.exchanges.push(StreamExchange {
            node: None,
            seq,
            source: InputSource::InteractiveUser,
            user_text: step.user_prompt.clone(),
            pre_turn_context: step.pre_turn_context.clone(),
            images: Vec::new(),
            taint: TaintLevel::TrustedUser,
            steps: Vec::new(),
            outcome: TurnOutcome::Completed,
            timestamp_ms: now_ms,
        });

        // First call of the turn.
        let mut delay_for_next = step.delay_ms;
        if !step.tool_calls.is_empty() {
            let tool_call_tokens = 120u64;
            h.call(&mut delay_for_next, tool_call_tokens);
            delay_for_next = 250;

            let blocks: Vec<ContentBlock> = step
                .tool_calls
                .iter()
                .map(|tc| {
                    ContentBlock::ToolUse(ToolCall {
                        id: tc.call_id.clone(),
                        name: tc.tool_name.clone(),
                        arguments: tc.arguments.clone(),
                        malformed: None,
                        repaired: false,
                    })
                })
                .collect();
            let tool_results: Vec<ToolResult> = step
                .tool_calls
                .iter()
                .map(|tc| ToolResult {
                    tool_call_id: tc.call_id.clone(),
                    content: tc.raw_output.clone(),
                    is_error: tc.is_error,
                    taint: tc.taint,
                })
                .collect();

            if let Some(last) = h.exchanges.last_mut() {
                last.steps.push(AssistantStep {
                    model: scenario.model.clone(),
                    blocks,
                    tool_results,
                    post_tool_notices: Vec::new(),
                });
            }
        }

        // Second (or sole) call of the turn: produce assistant reply.
        h.call(&mut delay_for_next, step.output_tokens);

        if let Some(last) = h.exchanges.last_mut() {
            last.steps.push(AssistantStep {
                model: scenario.model.clone(),
                blocks: vec![ContentBlock::Text {
                    text: step.assistant_reply.clone(),
                }],
                tool_results: Vec::new(),
                post_tool_notices: Vec::new(),
            });
        }

        // Spawned subagents inherit the parent's bloated linear transcript/summary!
        for sub in &step.spawn_subagents {
            let spec = h.sim.spec().clone();
            let (sub_compactions, sub_overflows, sub_solved) = run_linear_subagent(
                scenario,
                sub,
                &h.system_text,
                &h.exchanges,
                &spec,
                cpt,
                h.compaction_threshold,
                &mut h.sim,
            );
            h.compaction_count += sub_compactions;
            h.overflow_count += sub_overflows;
            h.task_solved &= sub_solved;
        }
    }

    metrics_from_ledger(
        BenchArchitecture::LinearTranscript,
        h.sim.ledger(),
        h.compaction_count,
        h.overflow_count,
        h.task_solved,
    )
}

#[allow(clippy::too_many_arguments)]
fn maybe_compact_linear(
    mut prompt: SimulatedPrompt,
    sim: &mut PrefixCacheSimulator,
    delay_ms: &mut u64,
    tools: &[ToolDef],
    system_text: &str,
    exchanges: &mut Vec<StreamExchange>,
    model: &ModelId,
    cpt: f64,
    compaction_threshold: usize,
    budget_tokens: usize,
    compaction_count: &mut usize,
    overflow_count: &mut usize,
    task_solved: &mut bool,
) -> SimulatedPrompt {
    if prompt.total_tokens() as usize <= compaction_threshold || exchanges.len() <= 1 {
        return prompt;
    }

    // Pay a summarization LLM call over the current oversized transcript.
    sim.step(&prompt, *delay_ms, LINEAR_COMPACTION_OUTPUT_TOKENS);
    *delay_ms = 200;
    *compaction_count += 1;

    let keep_count = LINEAR_COMPACTION_KEEP_TURNS.min(exchanges.len());
    let split_at = exchanges.len().saturating_sub(keep_count);
    let summary_text = format!(
        "[compacted_linear_summary of {} prior exchanges]\n{}",
        split_at,
        "Summarized linear chat state, retained decisions, and prior edits. ".repeat(
            (LINEAR_COMPACTION_SUMMARY_CHARS / 66).max(1)
        )
    );
    let summary_exchange = StreamExchange {
        node: None,
        seq: 0,
        source: InputSource::InteractiveUser,
        user_text: summary_text,
        pre_turn_context: None,
        images: Vec::new(),
        taint: TaintLevel::TrustedUser,
        steps: vec![AssistantStep {
            model: model.clone(),
            blocks: vec![ContentBlock::Text {
                text: "Understood, continuing from compacted transcript summary.".into(),
            }],
            tool_results: Vec::new(),
            post_tool_notices: Vec::new(),
        }],
        outcome: TurnOutcome::Completed,
        timestamp_ms: 0,
    };

    let mut compacted = vec![summary_exchange];
    compacted.extend(exchanges.drain(split_at..));
    *exchanges = compacted;

    prompt = build_linear_prompt(tools, system_text, exchanges, model, sim.spec(), cpt);
    while prompt.total_tokens() as usize > budget_tokens && exchanges.len() > 1 {
        exchanges.remove(0);
        prompt = build_linear_prompt(tools, system_text, exchanges, model, sim.spec(), cpt);
    }
    if prompt.total_tokens() as usize > budget_tokens {
        *overflow_count += 1;
        *task_solved = false;
    }
    prompt
}

#[allow(clippy::too_many_arguments)]
fn run_linear_subagent(
    scenario: &WorkloadScenario,
    sub: &SubagentTask,
    system_text: &str,
    parent_exchanges: &[StreamExchange],
    spec: &ProviderCacheSpec,
    cpt: f64,
    compaction_threshold: usize,
    parent_sim: &mut PrefixCacheSimulator,
) -> (usize, usize, bool) {
    // Subagent starts its own provider call stream, inheriting the parent's linear context.
    let mut sub_sim = PrefixCacheSimulator::with_spec(
        scenario.model.clone(),
        spec.clone(),
        *parent_sim.pricing(),
    );
    let mut sub_exchanges = parent_exchanges.to_vec();
    let base_seq = sub_exchanges.last().map_or(1, |e| e.seq + 1);
    let mut compactions = 0usize;
    let mut overflows = 0usize;
    let mut solved = true;

    for (seq, t) in (base_seq..).zip(0..sub.turns) {
        let user_text = if t == 0 {
            format!("[subagent:{}:{}] {}", sub.role, sub.id, sub.task_prompt)
        } else {
            format!("[subagent:{} turn {}] continue task", sub.id, t + 1)
        };
        sub_exchanges.push(StreamExchange {
            node: None,
            seq,
            source: InputSource::InteractiveUser,
            user_text,
            pre_turn_context: None,
            images: Vec::new(),
            taint: TaintLevel::TrustedUser,
            steps: Vec::new(),
            outcome: TurnOutcome::Completed,
            timestamp_ms: seq,
        });

        let mut delay = 500;
        let prompt = build_linear_prompt(
            &scenario.tools,
            system_text,
            &sub_exchanges,
            &scenario.model,
            spec,
            cpt,
        );
        let prompt = maybe_compact_linear(
            prompt,
            &mut sub_sim,
            &mut delay,
            &scenario.tools,
            system_text,
            &mut sub_exchanges,
            &scenario.model,
            cpt,
            compaction_threshold,
            scenario.budget_tokens,
            &mut compactions,
            &mut overflows,
            &mut solved,
        );
        let (usage, cost) = sub_sim.step_with_cost(&prompt, delay, 100);
        record_external_usage(parent_sim, usage, cost);

        if let Some(last) = sub_exchanges.last_mut() {
            last.steps.push(AssistantStep {
                model: scenario.model.clone(),
                blocks: vec![ContentBlock::ToolUse(ToolCall {
                    id: format!("{}_tc_{t}", sub.id),
                    name: "bash".into(),
                    arguments: serde_json::json!({"cmd": "check"}),
                    malformed: None,
                    repaired: false,
                })],
                tool_results: vec![ToolResult {
                    tool_call_id: format!("{}_tc_{t}", sub.id),
                    content: sub.raw_tool_output_per_turn.clone(),
                    is_error: false,
                    taint: TaintLevel::LocalRepo,
                }],
                post_tool_notices: Vec::new(),
            });
        }

        let mut delay2 = 200;
        let prompt2 = build_linear_prompt(
            &scenario.tools,
            system_text,
            &sub_exchanges,
            &scenario.model,
            spec,
            cpt,
        );
        let prompt2 = maybe_compact_linear(
            prompt2,
            &mut sub_sim,
            &mut delay2,
            &scenario.tools,
            system_text,
            &mut sub_exchanges,
            &scenario.model,
            cpt,
            compaction_threshold,
            scenario.budget_tokens,
            &mut compactions,
            &mut overflows,
            &mut solved,
        );
        let (usage2, cost2) = sub_sim.step_with_cost(&prompt2, delay2, sub.output_tokens_per_turn);
        record_external_usage(parent_sim, usage2, cost2);

        if let Some(last) = sub_exchanges.last_mut() {
            last.steps.push(AssistantStep {
                model: scenario.model.clone(),
                blocks: vec![ContentBlock::Text {
                    text: format!("Subagent {} step {} complete.", sub.id, t + 1),
                }],
                tool_results: Vec::new(),
                post_tool_notices: Vec::new(),
            });
        }
    }

    (compactions, overflows, solved)
}

pub(crate) fn build_linear_system_text(tier0_core: &[(String, String)], mounts: &[MountedShardView]) -> String {
    let mut parts = Vec::new();
    for (k, v) in tier0_core {
        parts.push(format!("[{k}]\n{v}"));
    }
    for m in mounts {
        parts.push(render_mount_text(m));
    }
    parts.join("\n\n")
}

/// Whether the ordinary harness puts a cache breakpoint after its system text: the provider
/// takes explicit breakpoints and the text is long enough to be cached at all.
pub(crate) fn linear_system_breakpoint(spec: &ProviderCacheSpec, system_tokens: u64) -> bool {
    spec.supports_explicit_breakpoints && system_tokens >= spec.min_cache_tokens as u64
}

/// The message index the ordinary harness puts its rolling breakpoint on (the one before the
/// last, so the prefix of the next call is cached), for a transcript of `msg_count` messages.
pub(crate) fn linear_rolling_breakpoint(spec: &ProviderCacheSpec, msg_count: usize) -> Option<usize> {
    (spec.supports_explicit_breakpoints && msg_count >= 3).then(|| msg_count - 2)
}

/// The real prompt of the ordinary harness (`agd eval` arm B), laid out by the very rules of
/// [`build_linear_prompt`]: full tool list, one system block, every exchange projected to wire
/// messages, breakpoints from [`linear_system_breakpoint`] and [`linear_rolling_breakpoint`].
/// `extra_tail` is appended as a final user message (a compaction request) after the
/// breakpoints are placed.
pub(crate) fn build_linear_plan(
    tools: &[ToolDef],
    system_text: &str,
    exchanges: &[StreamExchange],
    model: &ModelId,
    spec: &ProviderCacheSpec,
    cpt: f64,
    extra_tail: Option<&str>,
) -> PromptPlan {
    use agd_core::resolve::SystemBlock;
    use agd_core::wire::CacheBreakpoint;
    let opts = WireOptions::new(model.clone());
    let mut messages = project_exchanges(exchanges, &opts).unwrap_or_default();
    let sys_tokens = estimate_tokens_str(system_text, cpt) as u64;
    let bp1 = linear_system_breakpoint(spec, sys_tokens);
    let bp3 = linear_rolling_breakpoint(spec, messages.len());
    if let Some(idx) = bp3 {
        messages[idx].cache_breakpoint = Some(CacheBreakpoint::RollingTier2);
    }
    if let Some(tail) = extra_tail {
        messages.push(WireMessage::new(
            MessageRole::User,
            vec![ContentBlock::Text { text: tail.to_string() }],
        ));
    }
    let system_blocks = if system_text.is_empty() {
        Vec::new()
    } else {
        vec![SystemBlock {
            text: system_text.to_string(),
            cache_breakpoint: bp1.then_some(CacheBreakpoint::Tier0),
        }]
    };
    let mut plan = PromptPlan {
        tools: tools.to_vec(),
        system_blocks,
        messages,
        estimated_tokens: 0,
        effective_taint: TaintLevel::TrustedUser,
        rebase_trigger: RebaseTrigger::None,
        manifest: String::new(),
        bp1_active: bp1,
        bp2_active: false,
        bp3_message_index: bp3,
    };
    plan.estimated_tokens = ceil_tokens(plan.char_count(), cpt);
    plan
}

fn build_linear_prompt(
    tools: &[ToolDef],
    system_text: &str,
    exchanges: &[StreamExchange],
    model: &ModelId,
    spec: &ProviderCacheSpec,
    cpt: f64,
) -> SimulatedPrompt {
    let mut blocks = vec![build_tools_block(tools, cpt)];

    let sys_tokens = estimate_tokens_str(system_text, cpt) as u64;
    let bp1 = linear_system_breakpoint(spec, sys_tokens);
    blocks.push(CacheBlock {
        label: "linear_system".into(),
        bytes: system_text.as_bytes().to_vec(),
        tokens: sys_tokens,
        breakpoint: bp1,
    });

    let opts = WireOptions::new(model.clone());
    let wire_msgs = project_exchanges(exchanges, &opts).unwrap_or_default();
    let msg_len = wire_msgs.len();
    for (idx, msg) in wire_msgs.iter().enumerate() {
        let is_penultimate = linear_rolling_breakpoint(spec, msg_len) == Some(idx);
        blocks.push(build_wire_message_block(
            &format!("linear_msg_{idx}"),
            msg,
            cpt,
            is_penultimate,
        ));
    }

    SimulatedPrompt { blocks }
}

// ============================================================================
// Architecture B: NaivePresent
// ============================================================================

fn run_naive_present(scenario: &WorkloadScenario) -> ScenarioMetrics {
    let mut sim = PrefixCacheSimulator::new(scenario.model.clone());
    let cpt = sanitize_cpt(scenario.chars_per_token);
    let mut mounts = scenario.initial_mounts.clone();
    let mut exchanges: Vec<StreamExchange> = Vec::new();
    let mut now_ms = 0u64;
    let mut eviction_count = 0usize;
    let mut overflow_count = 0usize;
    let mut task_solved = true;

    for (seq, step) in (1u64..).zip(&scenario.steps) {
        now_ms = now_ms.saturating_add(step.delay_ms);

        if let Some(new_mounts) = &step.focus_switch_mounts {
            mounts = new_mounts.clone();
        }
        apply_shard_updates_in_place(&mut mounts, &step.shard_updates, now_ms);

        // Eject stale tool outputs directly from older exchanges (mutating earlier messages!).
        eject_stale_tool_outputs(&mut exchanges, NAIVE_TOOL_RETENTION_TURNS);

        exchanges.push(StreamExchange {
            node: None,
            seq,
            source: InputSource::InteractiveUser,
            user_text: step.user_prompt.clone(),
            pre_turn_context: step.pre_turn_context.clone(),
            images: Vec::new(),
            taint: TaintLevel::TrustedUser,
            steps: Vec::new(),
            outcome: TurnOutcome::Completed,
            timestamp_ms: now_ms,
        });

        let mut delay_for_next = step.delay_ms;
        if !step.tool_calls.is_empty() {
            let prompt = build_naive_prompt(
                &scenario.tools,
                &scenario.tier0_core,
                &mounts,
                &exchanges,
                &scenario.model,
                sim.spec(),
                cpt,
            );
            let prompt = enforce_naive_budget(
                prompt,
                &scenario.tools,
                &scenario.tier0_core,
                &mounts,
                &mut exchanges,
                &scenario.model,
                sim.spec(),
                cpt,
                scenario.budget_tokens,
                &mut eviction_count,
                &mut overflow_count,
                &mut task_solved,
            );
            sim.step(&prompt, delay_for_next, 120);
            delay_for_next = 250;

            // NaivePresent mutates Tier 1 shards immediately in-place on reads & edits!
            for tc in &step.tool_calls {
                match &tc.kind {
                    SimulatedToolKind::FileRead { relpath, content } => {
                        upsert_mount_entry(
                            &mut mounts,
                            "repo",
                            ShardId::Project("default".into()),
                            format!("observed/{relpath}"),
                            Prop::Text,
                            content.clone(),
                            now_ms,
                        );
                    }
                    SimulatedToolKind::FileEdit {
                        relpath,
                        diff_summary,
                        note,
                    } => {
                        upsert_mount_entry(
                            &mut mounts,
                            "repo",
                            ShardId::Project("default".into()),
                            format!("observed/{relpath}"),
                            Prop::Text,
                            diff_summary.clone(),
                            now_ms,
                        );
                        if let Some(note_text) = note {
                            upsert_mount_entry(
                                &mut mounts,
                                "repo",
                                ShardId::Project("default".into()),
                                format!("notes/{relpath}"),
                                Prop::Text,
                                note_text.clone(),
                                now_ms,
                            );
                        }
                    }
                    SimulatedToolKind::CommandLog | SimulatedToolKind::Search => {}
                }
            }

            let blocks: Vec<ContentBlock> = step
                .tool_calls
                .iter()
                .map(|tc| {
                    ContentBlock::ToolUse(ToolCall {
                        id: tc.call_id.clone(),
                        name: tc.tool_name.clone(),
                        arguments: tc.arguments.clone(),
                        malformed: None,
                        repaired: false,
                    })
                })
                .collect();
            let tool_results: Vec<ToolResult> = step
                .tool_calls
                .iter()
                .map(|tc| ToolResult {
                    tool_call_id: tc.call_id.clone(),
                    content: tc.raw_output.clone(),
                    is_error: tc.is_error,
                    taint: tc.taint,
                })
                .collect();
            if let Some(last) = exchanges.last_mut() {
                last.steps.push(AssistantStep {
                    model: scenario.model.clone(),
                    blocks,
                    tool_results,
                    post_tool_notices: Vec::new(),
                });
            }
        }

        let prompt = build_naive_prompt(
            &scenario.tools,
            &scenario.tier0_core,
            &mounts,
            &exchanges,
            &scenario.model,
            sim.spec(),
            cpt,
        );
        let prompt = enforce_naive_budget(
            prompt,
            &scenario.tools,
            &scenario.tier0_core,
            &mounts,
            &mut exchanges,
            &scenario.model,
            sim.spec(),
            cpt,
            scenario.budget_tokens,
            &mut eviction_count,
            &mut overflow_count,
            &mut task_solved,
        );
        sim.step(&prompt, delay_for_next, step.output_tokens);

        if let Some(last) = exchanges.last_mut() {
            last.steps.push(AssistantStep {
                model: scenario.model.clone(),
                blocks: vec![ContentBlock::Text {
                    text: step.assistant_reply.clone(),
                }],
                tool_results: Vec::new(),
                post_tool_notices: Vec::new(),
            });
        }

        for sub in &step.spawn_subagents {
            let (sub_evict, sub_overflow, sub_solved) =
                run_naive_subagent(scenario, sub, &mounts, &exchanges, cpt, &mut sim);
            eviction_count += sub_evict;
            overflow_count += sub_overflow;
            task_solved &= sub_solved;
        }
    }

    metrics_from_ledger(
        BenchArchitecture::NaivePresent,
        sim.ledger(),
        eviction_count,
        overflow_count,
        task_solved,
    )
}

fn run_naive_subagent(
    scenario: &WorkloadScenario,
    sub: &SubagentTask,
    parent_mounts: &[MountedShardView],
    parent_exchanges: &[StreamExchange],
    cpt: f64,
    parent_sim: &mut PrefixCacheSimulator,
) -> (usize, usize, bool) {
    let mut sub_sim = PrefixCacheSimulator::with_spec(
        scenario.model.clone(),
        parent_sim.spec().clone(),
        *parent_sim.pricing(),
    );
    let mut mounts = parent_mounts.to_vec();
    let keep = 2.min(parent_exchanges.len());
    let mut sub_exchanges: Vec<StreamExchange> = parent_exchanges
        .iter()
        .skip(parent_exchanges.len().saturating_sub(keep))
        .cloned()
        .collect();
    let base_seq = sub_exchanges.last().map_or(1, |e| e.seq + 1);
    let mut evictions = 0usize;
    let mut overflows = 0usize;
    let mut solved = true;

    for (seq, t) in (base_seq..).zip(0..sub.turns) {
        // NaivePresent updates mounted shard in-place on every subagent turn.
        upsert_mount_entry(
            &mut mounts,
            "subagent_state",
            ShardId::Agent(sub.id.clone()),
            format!("progress/step_{t}"),
            Prop::Text,
            format!("step {t}: {}", sub.surgical_slice),
            (t + 1) as u64,
        );
        eject_stale_tool_outputs(&mut sub_exchanges, 1);

        sub_exchanges.push(StreamExchange {
            node: None,
            seq,
            source: InputSource::InteractiveUser,
            user_text: if t == 0 {
                sub.task_prompt.clone()
            } else {
                format!("step {}", t + 1)
            },
            pre_turn_context: None,
            images: Vec::new(),
            taint: TaintLevel::TrustedUser,
            steps: Vec::new(),
            outcome: TurnOutcome::Completed,
            timestamp_ms: seq,
        });

        let p1 = build_naive_prompt(
            &scenario.tools,
            &scenario.tier0_core,
            &mounts,
            &sub_exchanges,
            &scenario.model,
            sub_sim.spec(),
            cpt,
        );
        let p1 = enforce_naive_budget(
            p1,
            &scenario.tools,
            &scenario.tier0_core,
            &mounts,
            &mut sub_exchanges,
            &scenario.model,
            sub_sim.spec(),
            cpt,
            scenario.budget_tokens,
            &mut evictions,
            &mut overflows,
            &mut solved,
        );
        let (u1, c1) = sub_sim.step_with_cost(&p1, 500, 100);
        record_external_usage(parent_sim, u1, c1);

        if let Some(last) = sub_exchanges.last_mut() {
            last.steps.push(AssistantStep {
                model: scenario.model.clone(),
                blocks: vec![ContentBlock::ToolUse(ToolCall {
                    id: format!("{}_naive_tc_{t}", sub.id),
                    name: "bash".into(),
                    arguments: serde_json::json!({"cmd": "test"}),
                    malformed: None,
                    repaired: false,
                })],
                tool_results: vec![ToolResult {
                    tool_call_id: format!("{}_naive_tc_{t}", sub.id),
                    content: sub.raw_tool_output_per_turn.clone(),
                    is_error: false,
                    taint: TaintLevel::LocalRepo,
                }],
                post_tool_notices: Vec::new(),
            });
        }

        let p2 = build_naive_prompt(
            &scenario.tools,
            &scenario.tier0_core,
            &mounts,
            &sub_exchanges,
            &scenario.model,
            sub_sim.spec(),
            cpt,
        );
        let p2 = enforce_naive_budget(
            p2,
            &scenario.tools,
            &scenario.tier0_core,
            &mounts,
            &mut sub_exchanges,
            &scenario.model,
            sub_sim.spec(),
            cpt,
            scenario.budget_tokens,
            &mut evictions,
            &mut overflows,
            &mut solved,
        );
        let (u2, c2) = sub_sim.step_with_cost(&p2, 200, sub.output_tokens_per_turn);
        record_external_usage(parent_sim, u2, c2);

        if let Some(last) = sub_exchanges.last_mut() {
            last.steps.push(AssistantStep {
                model: scenario.model.clone(),
                blocks: vec![ContentBlock::Text {
                    text: format!("Subagent {} turn {} done.", sub.id, t + 1),
                }],
                tool_results: Vec::new(),
                post_tool_notices: Vec::new(),
            });
        }
    }

    (evictions, overflows, solved)
}

fn eject_stale_tool_outputs(exchanges: &mut [StreamExchange], retain_recent: usize) {
    let cutoff = exchanges.len().saturating_sub(retain_recent);
    for ex in exchanges.iter_mut().take(cutoff) {
        for step in &mut ex.steps {
            for tr in &mut step.tool_results {
                if tr.content.len() > 256 {
                    tr.content = format!("[ejected_stale_tool_output len={}]", tr.content.len());
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn enforce_naive_budget(
    mut prompt: SimulatedPrompt,
    tools: &[ToolDef],
    tier0_core: &[(String, String)],
    mounts: &[MountedShardView],
    exchanges: &mut Vec<StreamExchange>,
    model: &ModelId,
    spec: &ProviderCacheSpec,
    cpt: f64,
    budget_tokens: usize,
    eviction_count: &mut usize,
    overflow_count: &mut usize,
    task_solved: &mut bool,
) -> SimulatedPrompt {
    let hard_limit = (budget_tokens * 85) / 100;
    if prompt.total_tokens() as usize <= hard_limit {
        return prompt;
    }
    while prompt.total_tokens() as usize > hard_limit && exchanges.len() > 1 {
        exchanges.remove(0);
        *eviction_count += 1;
        prompt = build_naive_prompt(tools, tier0_core, mounts, exchanges, model, spec, cpt);
    }
    if prompt.total_tokens() as usize > budget_tokens {
        *overflow_count += 1;
        *task_solved = false;
    }
    prompt
}

fn build_naive_prompt(
    tools: &[ToolDef],
    tier0_core: &[(String, String)],
    mounts: &[MountedShardView],
    exchanges: &[StreamExchange],
    model: &ModelId,
    spec: &ProviderCacheSpec,
    cpt: f64,
) -> SimulatedPrompt {
    let mut blocks = vec![build_tools_block(tools, cpt)];

    let tier0_text = render_tier0_text(tier0_core);
    let tier0_tokens = estimate_tokens_str(&tier0_text, cpt) as u64;
    let bp1 = spec.supports_explicit_breakpoints && tier0_tokens >= spec.min_cache_tokens as u64;
    if !tier0_text.is_empty() {
        blocks.push(CacheBlock {
            label: "naive_tier0".into(),
            bytes: tier0_text.into_bytes(),
            tokens: tier0_tokens,
            breakpoint: bp1,
        });
    }

    if !mounts.is_empty() {
        let tier1_text = mounts
            .iter()
            .map(render_mount_text)
            .collect::<Vec<_>>()
            .join("\n\n");
        let tier1_tokens = estimate_tokens_str(&tier1_text, cpt) as u64;
        let bp2 =
            spec.supports_explicit_breakpoints && tier1_tokens >= spec.min_cache_tokens as u64;
        blocks.push(CacheBlock {
            label: "naive_tier1_mutating".into(),
            bytes: tier1_text.into_bytes(),
            tokens: tier1_tokens,
            breakpoint: bp2,
        });
    }

    // NaivePresent omits Rolling BP 3 on Tier 2 messages.
    let opts = WireOptions::new(model.clone());
    let wire_msgs = project_exchanges(exchanges, &opts).unwrap_or_default();
    for (idx, msg) in wire_msgs.iter().enumerate() {
        blocks.push(build_wire_message_block(
            &format!("naive_msg_{idx}"),
            msg,
            cpt,
            false,
        ));
    }

    SimulatedPrompt { blocks }
}

// ============================================================================
// Architecture C: CacheAwarePresent (full `agd_core::resolve::Resolve`)
// ============================================================================

fn run_cache_aware_present(scenario: &WorkloadScenario) -> ScenarioMetrics {
    let mut sim = PrefixCacheSimulator::new(scenario.model.clone());
    let resolve = Resolve::new(cache_policy_for_spec(sim.spec()));
    let elision_cfg = ElisionConfig {
        max_bytes: 2_048,
        head_lines: 12,
        tail_lines: 16,
        max_diagnostic_lines: 20,
        off: false,
        full_bytes: 0,
        strip_build_noise: false,
    };
    let cpt = sanitize_cpt(scenario.chars_per_token);

    let mut input = MaterializeInput {
        tier1_preface: None,
        now_ms: 0,
        last_turn_ms: None,
        target_model: scenario.model.clone(),
        last_model: None,
        supports_vision: sim.spec().supports_vision,
        budget_tokens: scenario.budget_tokens,
        chars_per_token: cpt,
        frozen_tools: compact_bank0_tools(&scenario.tools),
        tier0_core: scenario.tier0_core.clone(),
        tier1_mounts: scenario.initial_mounts.clone(),
        tier1_stale_tokens: 0,
        max_single_file_diffs: None,
        security_ejection_pending: false,
        wake_pending: false,
        focus_switched: false,
        clean_requested: false,
        tier2_exchanges: Vec::new(),
        unmount_tombstones: Vec::new(),
        partial_gaps: Vec::new(),
        absent_gaps: Vec::new(),
    };

    let mut pending_mount_updates: Vec<ShardUpdate> = Vec::new();
    let mut staged_focus_mounts: Option<Vec<MountedShardView>> = None;
    let mut staged_observed: BTreeMap<String, String> = BTreeMap::new();
    let mut epoch_read_hashes: BTreeMap<String, [u8; 32]> = BTreeMap::new();
    let mut file_diff_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut rebase_count = 0usize;
    let mut overflow_count = 0usize;
    let mut task_solved = true;

    for (seq, step) in (1u64..).zip(&scenario.steps) {
        input.now_ms = input.now_ms.saturating_add(step.delay_ms);
        input.wake_pending = step.wake_pending;
        input.clean_requested = step.clean_requested;
        input.security_ejection_pending = step.security_ejection_pending;

        if let Some(new_mounts) = &step.focus_switch_mounts {
            staged_focus_mounts = Some(new_mounts.clone());
            input.focus_switched = true;
        }

        for upd in &step.shard_updates {
            if upd.mark_stale {
                if let Some(mount) = input
                    .tier1_mounts
                    .iter_mut()
                    .find(|m| m.mount_name == upd.mount_name)
                {
                    mount.stale = true;
                }
                input.tier1_stale_tokens += estimate_tokens_str(&upd.content, cpt);
            } else {
                // Stage update for next rebase rather than mutating pinned Tier 1 mid-epoch!
                pending_mount_updates.push(upd.clone());
                input.tier1_stale_tokens += estimate_tokens_str(&upd.content, cpt) / 4;
            }
        }

        // Evaluate 3-trigger rebase policy BEFORE appending the new turn, so Free/Hard/Hysteresis
        // rebases rewrite Tier 1 + Tier 2 cleanly without wasting a mid-epoch write.
        let pre_trigger = resolve.evaluate_rebase(&input);
        if pre_trigger.needs_rebase() {
            apply_cache_aware_rebase(
                &pre_trigger,
                &mut input,
                &mut staged_focus_mounts,
                &mut pending_mount_updates,
                &mut staged_observed,
                &mut epoch_read_hashes,
                &mut file_diff_counts,
            );
            rebase_count += 1;
        }

        input.tier2_exchanges.push(StreamExchange {
            node: None,
            seq,
            source: InputSource::InteractiveUser,
            user_text: step.user_prompt.clone(),
            pre_turn_context: step.pre_turn_context.clone(),
            images: Vec::new(),
            taint: TaintLevel::TrustedUser,
            steps: Vec::new(),
            outcome: TurnOutcome::Completed,
            timestamp_ms: input.now_ms,
        });

        let call2_delay = if !step.tool_calls.is_empty() {
            let plan1 = materialize_with_overflow_recovery(
                &resolve,
                &mut input,
                &mut rebase_count,
                &mut overflow_count,
                &mut task_solved,
            );
            if let Some(plan) = plan1 {
                if plan.rebase_trigger != RebaseTrigger::None {
                    epoch_read_hashes.clear();
                }
                let sim_prompt = prompt_plan_to_simulated(&plan, input.chars_per_token);
                sim.step(&sim_prompt, step.delay_ms, 120);
                input.last_turn_ms = Some(input.now_ms);
                input.last_model = Some(input.target_model.clone());
            }

            let mut blocks = Vec::new();
            let mut tool_results = Vec::new();
            let mut post_tool_notices = Vec::new();

            for tc in &step.tool_calls {
                blocks.push(ContentBlock::ToolUse(ToolCall {
                    id: tc.call_id.clone(),
                    name: tc.tool_name.clone(),
                    arguments: tc.arguments.clone(),
                    malformed: None,
                    repaired: false,
                }));

                // Proactive deterministic elision + unchanged_residual receipt before entering Tier 2!
                let result_content = match &tc.kind {
                    SimulatedToolKind::FileRead { relpath, content } => {
                        let digest = *blake3::hash(content.as_bytes()).as_bytes();
                        if epoch_read_hashes.get(relpath) == Some(&digest) {
                            let hex = blake3::Hash::from_bytes(digest).to_hex();
                            format!(
                                "[unchanged_residual path={relpath} blake3={} bytes={}]",
                                &hex[..12],
                                content.len()
                            )
                        } else {
                            epoch_read_hashes.insert(relpath.clone(), digest);
                            let slice_elided = elide_tool_output(content, Some(0), &elision_cfg);
                            staged_observed.insert(relpath.clone(), slice_elided.content);
                            elide_tool_output(&tc.raw_output, tc.exit_code, &elision_cfg).content
                        }
                    }
                    SimulatedToolKind::FileEdit {
                        relpath,
                        diff_summary,
                        note,
                    } => {
                        epoch_read_hashes.remove(relpath);
                        let count = file_diff_counts.entry(relpath.clone()).or_insert(0);
                        *count += 1;
                        let current_max = input
                            .max_single_file_diffs
                            .as_ref()
                            .map_or(0, |(_, c)| *c);
                        if *count > current_max {
                            input.max_single_file_diffs = Some((relpath.clone(), *count));
                        }
                        staged_observed.insert(relpath.clone(), diff_summary.clone());
                        post_tool_notices.push(format!("[turn_diff {relpath}] {diff_summary}"));
                        if let Some(note_text) = note {
                            pending_mount_updates.push(ShardUpdate {
                                mount_name: "repo".into(),
                                shard: ShardId::Project("default".into()),
                                entry_key: format!("notes/{relpath}"),
                                entry_prop: Prop::Text,
                                content: note_text.clone(),
                                pinned: false,
                                mark_stale: false,
                            });
                        }
                        elide_tool_output(&tc.raw_output, tc.exit_code, &elision_cfg).content
                    }
                    SimulatedToolKind::CommandLog | SimulatedToolKind::Search => {
                        elide_tool_output(&tc.raw_output, tc.exit_code, &elision_cfg).content
                    }
                };

                tool_results.push(ToolResult {
                    tool_call_id: tc.call_id.clone(),
                    content: result_content,
                    is_error: tc.is_error,
                    taint: tc.taint,
                });
            }

            if let Some(last) = input.tier2_exchanges.last_mut() {
                last.steps.push(AssistantStep {
                    model: scenario.model.clone(),
                    blocks,
                    tool_results,
                    post_tool_notices,
                });
            }

            input.now_ms = input.now_ms.saturating_add(250);
            250
        } else {
            step.delay_ms
        };

        let plan2 = materialize_with_overflow_recovery(
            &resolve,
            &mut input,
            &mut rebase_count,
            &mut overflow_count,
            &mut task_solved,
        );
        if let Some(plan) = plan2 {
            if plan.rebase_trigger != RebaseTrigger::None {
                epoch_read_hashes.clear();
            }
            let sim_prompt = prompt_plan_to_simulated(&plan, input.chars_per_token);
            sim.step(&sim_prompt, call2_delay, step.output_tokens);
            input.last_turn_ms = Some(input.now_ms);
            input.last_model = Some(input.target_model.clone());
        }

        if let Some(last) = input.tier2_exchanges.last_mut() {
            last.steps.push(AssistantStep {
                model: scenario.model.clone(),
                blocks: vec![ContentBlock::Text {
                    text: step.assistant_reply.clone(),
                }],
                tool_results: Vec::new(),
                post_tool_notices: Vec::new(),
            });
        }

        // Spawn isolated subagents with surgical shard cuts (~6k tokens instead of 80k linear!).
        for sub in &step.spawn_subagents {
            let (sub_rebases, sub_overflows, sub_solved) =
                run_cache_aware_subagent(scenario, sub, &input, &resolve, &elision_cfg, &mut sim);
            rebase_count += sub_rebases;
            overflow_count += sub_overflows;
            task_solved &= sub_solved;

            if let Some(last) = input.tier2_exchanges.last_mut() {
                last.steps.push(AssistantStep {
                    model: scenario.model.clone(),
                    blocks: vec![ContentBlock::Text {
                        text: format!("[subagent_result:{}] completed {}", sub.id, sub.role),
                    }],
                    tool_results: Vec::new(),
                    post_tool_notices: Vec::new(),
                });
            }
        }
    }

    metrics_from_ledger(
        BenchArchitecture::CacheAwarePresent,
        sim.ledger(),
        rebase_count,
        overflow_count,
        task_solved,
    )
}

fn run_cache_aware_subagent(
    scenario: &WorkloadScenario,
    sub: &SubagentTask,
    parent_input: &MaterializeInput,
    resolve: &Resolve,
    elision_cfg: &ElisionConfig,
    parent_sim: &mut PrefixCacheSimulator,
) -> (usize, usize, bool) {
    let mut sub_sim = PrefixCacheSimulator::with_spec(
        scenario.model.clone(),
        parent_sim.spec().clone(),
        *parent_sim.pricing(),
    );

    // Build a surgical shard cut containing ONLY the requested mounts + surgical slice.
    let mut surgical_mounts: Vec<MountedShardView> = parent_input
        .tier1_mounts
        .iter()
        .filter(|m| sub.target_mounts.contains(&m.mount_name))
        .cloned()
        .collect();
    surgical_mounts.push(MountedShardView {
        mount_name: format!("agent_{}", sub.id),
        shard: ShardId::Agent(sub.id.clone()),
        pinned_time: parent_input.now_ms,
        pinned: true,
        taint: TaintLevel::TrustedUser,
        stale: false,
        entries: vec![ShardEntry {
            key: "task/cut".into(),
            prop: Prop::Summary,
            content: sub.surgical_slice.clone(),
            blake3_hex: None,
        }],
    });

    let mut sub_input = MaterializeInput {
        tier1_preface: None,
        now_ms: 0,
        last_turn_ms: None,
        target_model: scenario.model.clone(),
        last_model: None,
        supports_vision: parent_input.supports_vision,
        budget_tokens: scenario.budget_tokens,
        chars_per_token: parent_input.chars_per_token,
        frozen_tools: compact_bank0_tools(&scenario.tools),
        tier0_core: scenario.tier0_core.clone(),
        tier1_mounts: surgical_mounts,
        tier1_stale_tokens: 0,
        max_single_file_diffs: None,
        security_ejection_pending: false,
        wake_pending: false,
        focus_switched: false,
        clean_requested: false,
        tier2_exchanges: Vec::new(),
        unmount_tombstones: Vec::new(),
        partial_gaps: Vec::new(),
        absent_gaps: Vec::new(),
    };

    let mut rebases = 0usize;
    let mut overflows = 0usize;
    let mut solved = true;

    for t in 0..sub.turns {
        sub_input.now_ms += 500;
        sub_input.tier2_exchanges.push(StreamExchange {
            node: None,
            seq: (t + 1) as u64,
            source: InputSource::InteractiveUser,
            user_text: if t == 0 {
                format!("[subagent:{}:{}] {}", sub.role, sub.id, sub.task_prompt)
            } else {
                format!("step {}", t + 1)
            },
            pre_turn_context: None,
            images: Vec::new(),
            taint: TaintLevel::TrustedUser,
            steps: Vec::new(),
            outcome: TurnOutcome::Completed,
            timestamp_ms: sub_input.now_ms,
        });

        if let Some(p1) = materialize_with_overflow_recovery(
            resolve,
            &mut sub_input,
            &mut rebases,
            &mut overflows,
            &mut solved,
        ) {
            let sim_p1 = prompt_plan_to_simulated(&p1, sub_input.chars_per_token);
            let (u1, c1) = sub_sim.step_with_cost(&sim_p1, 500, 100);
            record_external_usage(parent_sim, u1, c1);
            sub_input.last_turn_ms = Some(sub_input.now_ms);
            sub_input.last_model = Some(sub_input.target_model.clone());
        }

        let elided = elide_tool_output(&sub.raw_tool_output_per_turn, Some(0), elision_cfg);
        if let Some(last) = sub_input.tier2_exchanges.last_mut() {
            last.steps.push(AssistantStep {
                model: scenario.model.clone(),
                blocks: vec![ContentBlock::ToolUse(ToolCall {
                    id: format!("{}_aex_tc_{t}", sub.id),
                    name: "bash".into(),
                    arguments: serde_json::json!({"cmd": "check"}),
                    malformed: None,
                    repaired: false,
                })],
                tool_results: vec![ToolResult {
                    tool_call_id: format!("{}_aex_tc_{t}", sub.id),
                    content: elided.content,
                    is_error: false,
                    taint: TaintLevel::LocalRepo,
                }],
                post_tool_notices: Vec::new(),
            });
        }

        sub_input.now_ms += 200;
        if let Some(p2) = materialize_with_overflow_recovery(
            resolve,
            &mut sub_input,
            &mut rebases,
            &mut overflows,
            &mut solved,
        ) {
            let sim_p2 = prompt_plan_to_simulated(&p2, sub_input.chars_per_token);
            let (u2, c2) = sub_sim.step_with_cost(&sim_p2, 200, sub.output_tokens_per_turn);
            record_external_usage(parent_sim, u2, c2);
            sub_input.last_turn_ms = Some(sub_input.now_ms);
            sub_input.last_model = Some(sub_input.target_model.clone());
        }

        if let Some(last) = sub_input.tier2_exchanges.last_mut() {
            last.steps.push(AssistantStep {
                model: scenario.model.clone(),
                blocks: vec![ContentBlock::Text {
                    text: format!("Subagent {} turn {} done.", sub.id, t + 1),
                }],
                tool_results: Vec::new(),
                post_tool_notices: Vec::new(),
            });
        }
    }

    (rebases, overflows, solved)
}

fn compact_bank0_tools(tools: &[ToolDef]) -> Vec<ToolDef> {
    tools
        .iter()
        .map(|t| {
            let compact_desc = match t.name.as_str() {
                "bash" => "Run sandboxed shell cmd.".to_string(),
                "hashline_edit" => "Apply line-hash file edits.".to_string(),
                "read_file" => "Read file slice.".to_string(),
                "rg" => "Ripgrep repo search.".to_string(),
                _ => {
                    let chars: Vec<char> = t.description.chars().collect();
                    if chars.len() <= 24 {
                        t.description.clone()
                    } else {
                        let target_len = ((chars.len() * 3) / 5).max(16);
                        chars.into_iter().take(target_len).collect()
                    }
                }
            };
            ToolDef {
                name: t.name.clone(),
                description: compact_desc,
                input_schema: t.input_schema.clone(),
            }
        })
        .collect()
}

fn apply_cache_aware_rebase(
    trigger: &RebaseTrigger,
    input: &mut MaterializeInput,
    staged_focus_mounts: &mut Option<Vec<MountedShardView>>,
    pending_mount_updates: &mut Vec<ShardUpdate>,
    staged_observed: &mut BTreeMap<String, String>,
    epoch_read_hashes: &mut BTreeMap<String, [u8; 32]>,
    file_diff_counts: &mut BTreeMap<String, usize>,
) {
    if let Some(new_mounts) = staged_focus_mounts.take() {
        input.tier1_mounts = new_mounts;
    }

    if matches!(trigger, RebaseTrigger::HardSecurityEjection) {
        input
            .tier1_mounts
            .retain(|m| m.taint != TaintLevel::UntrustedExternal);
        input
            .tier2_exchanges
            .retain(|ex| ex.taint != TaintLevel::UntrustedExternal);
    }

    // Apply staged shard updates & promoted observed/* slices into time-pinned Tier 1.
    apply_shard_updates_in_place(&mut input.tier1_mounts, pending_mount_updates, input.now_ms);
    pending_mount_updates.clear();

    for (relpath, slice) in std::mem::take(staged_observed) {
        upsert_mount_entry(
            &mut input.tier1_mounts,
            "repo",
            ShardId::Project("default".into()),
            format!("observed/{relpath}"),
            Prop::Text,
            slice,
            input.now_ms,
        );
    }

    for mount in &mut input.tier1_mounts {
        mount.pinned_time = input.now_ms;
        mount.stale = false;
    }

    // Drop completed bulky tool dumps, PreTurn deltas, folded TurnDiffs, and tombstones from Tier 2,
    // preserving compact summaries of the most recent 2 exchanges for continuity.
    let keep = 2.min(input.tier2_exchanges.len());
    let start = input.tier2_exchanges.len().saturating_sub(keep);
    let mut compacted = Vec::with_capacity(keep);
    for ex in input.tier2_exchanges.drain(start..) {
        let final_reply = ex
            .steps
            .iter()
            .rev()
            .find_map(|s| {
                s.blocks.iter().find_map(|b| match b {
                    ContentBlock::Text { text } if !text.is_empty() => Some(text.clone()),
                    _ => None,
                })
            })
            .unwrap_or_else(|| "Completed.".to_string());
        compacted.push(StreamExchange {
            node: None,
            seq: ex.seq,
            source: ex.source,
            user_text: ex.user_text,
            pre_turn_context: None,
            images: Vec::new(),
            taint: ex.taint,
            steps: vec![AssistantStep {
                model: input.target_model.clone(),
                blocks: vec![ContentBlock::Text { text: final_reply }],
                tool_results: Vec::new(),
                post_tool_notices: Vec::new(),
            }],
            outcome: TurnOutcome::Completed,
            timestamp_ms: ex.timestamp_ms,
        });
    }
    input.tier2_exchanges = compacted;

    input.unmount_tombstones.clear();
    input.tier1_stale_tokens = 0;
    input.max_single_file_diffs = None;
    epoch_read_hashes.clear();
    file_diff_counts.clear();
    input.wake_pending = false;
    input.clean_requested = false;
    input.focus_switched = false;
    input.security_ejection_pending = false;
}

fn materialize_with_overflow_recovery(
    resolve: &Resolve,
    input: &mut MaterializeInput,
    rebase_count: &mut usize,
    overflow_count: &mut usize,
    task_solved: &mut bool,
) -> Option<PromptPlan> {
    match resolve.materialize(input) {
        Ok(plan) if plan.estimated_tokens <= input.budget_tokens => Some(plan),
        Ok(plan) => {
            *rebase_count += 1;
            match resolve.shrink_for_overflow(input, plan.estimated_tokens, plan.estimated_tokens) {
                Ok(recovered) => Some(recovered),
                Err(_) => {
                    *overflow_count += 1;
                    *task_solved = false;
                    None
                }
            }
        }
        Err(_) => {
            *overflow_count += 1;
            *task_solved = false;
            None
        }
    }
}

/// Convert a [`PromptPlan`] materialized by `agd_core::resolve::Resolve` into a
/// [`SimulatedPrompt`] preserving frozen `tools[]`, Tier 0 BP 1, Tier 1 BP 2, and
/// content-stable Tier 2 messages with Rolling BP 3.
pub fn prompt_plan_to_simulated(plan: &PromptPlan, chars_per_token: f64) -> SimulatedPrompt {
    let cpt = sanitize_cpt(chars_per_token);
    let mut blocks = vec![build_tools_block(&plan.tools, cpt)];

    for (idx, sb) in plan.system_blocks.iter().enumerate() {
        blocks.push(CacheBlock {
            label: format!("tier0_{idx}"),
            bytes: sb.text.as_bytes().to_vec(),
            tokens: estimate_tokens_str(&sb.text, cpt) as u64,
            breakpoint: sb.cache_breakpoint.is_some(),
        });
    }

    for (idx, msg) in plan.messages.iter().enumerate() {
        let label = if msg.role == MessageRole::System {
            format!("tier1_{idx}")
        } else {
            format!("tier2_{idx}")
        };
        blocks.push(build_wire_message_block(
            &label,
            msg,
            cpt,
            msg.cache_breakpoint.is_some(),
        ));
    }

    SimulatedPrompt { blocks }
}

// ============================================================================
// Shared Prompt & Accounting Helpers
// ============================================================================

fn cache_policy_for_spec(spec: &ProviderCacheSpec) -> CachePolicy {
    CachePolicy {
        min_tier0_tokens: spec.min_cache_tokens,
        min_tier1_tokens: spec.min_cache_tokens,
        provider_ttl_ms: spec.cache_ttl_ms,
        supports_explicit_breakpoints: spec.supports_explicit_breakpoints,
        supports_rolling_bp3: spec.supports_rolling_bp3,
        ..CachePolicy::default()
    }
}

pub(crate) fn sanitize_cpt(cpt: f64) -> f64 {
    if cpt.is_finite() && cpt > 0.0 {
        cpt.clamp(MIN_CHARS_PER_TOKEN, MAX_CHARS_PER_TOKEN)
    } else {
        4.0
    }
}

fn ceil_tokens(chars: usize, cpt: f64) -> usize {
    if chars == 0 {
        0
    } else {
        ((chars as f64) / cpt).ceil() as usize
    }
}

fn estimate_tokens_str(text: &str, cpt: f64) -> usize {
    ceil_tokens(text.chars().count(), cpt)
}

fn build_tools_block(tools: &[ToolDef], cpt: f64) -> CacheBlock {
    let tokens: u64 = tools
        .iter()
        .map(|t| {
            let schema_str = t.input_schema.to_string();
            let chars = t.name.chars().count()
                + t.description.chars().count()
                + schema_str.chars().count();
            ceil_tokens(chars, cpt) as u64
        })
        .sum();
    let json_val = serde_json::to_value(tools).unwrap_or(serde_json::Value::Null);
    CacheBlock {
        label: "tools".into(),
        bytes: canonical_json_bytes(&json_val),
        tokens,
        breakpoint: false,
    }
}

fn build_wire_message_block(
    label: &str,
    msg: &WireMessage,
    cpt: f64,
    breakpoint: bool,
) -> CacheBlock {
    let tokens: u64 = msg
        .blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text } => estimate_tokens_str(text, cpt) as u64,
            ContentBlock::Reasoning(blob) => estimate_tokens_str(&blob.payload, cpt) as u64,
            ContentBlock::ToolUse(call) => {
                let args = call.arguments.to_string();
                let chars = call.id.chars().count()
                    + call.name.chars().count()
                    + args.chars().count();
                ceil_tokens(chars, cpt) as u64
            }
            ContentBlock::ToolResult(tr) => {
                let chars = tr.tool_call_id.chars().count() + tr.content.chars().count();
                ceil_tokens(chars, cpt) as u64
            }
            ContentBlock::Image(img) => {
                if img.width == 0 || img.height == 0 {
                    85
                } else {
                    ((img.width as u64 * img.height as u64) / 750).clamp(85, 1600)
                }
            }
        })
        .sum();

    // Serialize `(role, blocks)` canonically WITHOUT `cache_breakpoint`, so advancing Rolling BP 3
    // never alters the cached prefix bytes of earlier messages.
    let payload = serde_json::json!({
        "role": msg.role,
        "blocks": msg.blocks,
    });
    CacheBlock {
        label: label.to_string(),
        bytes: canonical_json_bytes(&payload),
        tokens,
        breakpoint,
    }
}

fn render_tier0_text(core: &[(String, String)]) -> String {
    core.iter()
        .filter(|(k, v)| !k.is_empty() || !v.is_empty())
        .map(|(k, v)| {
            if k.is_empty() {
                v.clone()
            } else {
                format!("[{k}]\n{v}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn render_mount_text(mount: &MountedShardView) -> String {
    let mut out = format!(
        "[mount:{} shard={} t={}]",
        mount.mount_name,
        mount.shard.slug(),
        mount.pinned_time
    );
    for entry in &mount.entries {
        let _ = write!(
            out,
            "\n- {} ({}): {}",
            entry.key,
            entry.prop.as_str(),
            entry.content
        );
    }
    out
}

fn apply_shard_updates_in_place(
    mounts: &mut Vec<MountedShardView>,
    updates: &[ShardUpdate],
    now_ms: u64,
) {
    for upd in updates {
        upsert_mount_entry(
            mounts,
            &upd.mount_name,
            upd.shard.clone(),
            upd.entry_key.clone(),
            upd.entry_prop.clone(),
            upd.content.clone(),
            now_ms,
        );
        if let Some(m) = mounts.iter_mut().find(|m| m.mount_name == upd.mount_name) {
            m.pinned = m.pinned || upd.pinned;
            m.stale = upd.mark_stale;
        }
    }
}

fn upsert_mount_entry(
    mounts: &mut Vec<MountedShardView>,
    mount_name: &str,
    shard: ShardId,
    key: String,
    prop: Prop,
    content: String,
    now_ms: u64,
) {
    if let Some(mount) = mounts.iter_mut().find(|m| m.mount_name == mount_name) {
        if let Some(entry) = mount.entries.iter_mut().find(|e| e.key == key && e.prop == prop) {
            entry.content = content;
        } else {
            mount.entries.push(ShardEntry {
                key,
                prop,
                content,
                blake3_hex: None,
            });
        }
        mount.pinned_time = now_ms;
    } else {
        mounts.push(MountedShardView {
            mount_name: mount_name.to_string(),
            shard: shard.clone(),
            pinned_time: now_ms,
            pinned: false,
            taint: shard.default_taint(),
            stale: false,
            entries: vec![ShardEntry {
                key,
                prop,
                content,
                blake3_hex: None,
            }],
        });
    }
}

fn record_external_usage(parent_sim: &mut PrefixCacheSimulator, usage: UsageReport, _cost: f64) {
    parent_sim.accumulate_subagent_usage(usage);
}

impl PrefixCacheSimulator {
    fn accumulate_subagent_usage(&mut self, usage: UsageReport) {
        self.ledger
            .record_with_pricing(&self.model, usage, &self.pricing);
    }
}

fn metrics_from_ledger(
    architecture: BenchArchitecture,
    ledger: &CostLedger,
    rebase_or_compaction_count: usize,
    context_overflow_count: usize,
    task_solved: bool,
) -> ScenarioMetrics {
    let u = ledger.total_usage();
    ScenarioMetrics {
        architecture,
        total_billed_usd: ledger.total_cost_usd(),
        raw_input_tokens: u.input_tokens,
        cached_input_tokens: u.cached_input_tokens,
        cache_write_tokens: u.cache_write_tokens,
        output_tokens: u.output_tokens,
        overall_cache_hit_ratio: u.cache_hit_ratio(),
        rebase_or_compaction_count,
        context_overflow_count,
        llm_calls: ledger.call_count(),
        task_solved,
    }
}

// ============================================================================
// Canonical Benchmark Scenarios
// ============================================================================

/// Built-in canonical M2 workloads validating `Resolve`, deterministic elision,
/// surgical subagent shard cuts, and Free TTL rebase.
pub fn canonical_scenarios() -> Vec<WorkloadScenario> {
    vec![
        multi_file_refactor_20_turns(),
        cross_project_shard_switch(),
        long_horizon_idle_ttl(),
    ]
}

/// Built-in canonical M2 workloads configured to run against `model`.
pub fn canonical_scenarios_for_model(model: ModelId) -> Vec<WorkloadScenario> {
    let mut scenarios = canonical_scenarios();
    for s in &mut scenarios {
        s.model = model.clone();
    }
    scenarios
}

fn default_tools() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "bash".into(),
            description: "Execute sandboxed shell commands in the active repository worktree.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "cmd": { "type": "string" } },
                "required": ["cmd"]
            }),
        },
        ToolDef {
            name: "hashline_edit".into(),
            description: "Apply line-hash verified edits to files on disk.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "edits": { "type": "array" }
                },
                "required": ["path", "edits"]
            }),
        },
        ToolDef {
            name: "read_file".into(),
            description: "Read a file slice from disk with provenance tracking.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }),
        },
        ToolDef {
            name: "rg".into(),
            description: "Fast ripgrep search across the live repository.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "pattern": { "type": "string" } },
                "required": ["pattern"]
            }),
        },
    ]
}

fn default_tier0_core() -> Vec<(String, String)> {
    let identity = "You are the agathodaemon Continuum engineering agent. Follow wire state machine \
        invariants, preserve deterministic vs stochastic separation, verify patches with cargo test, \
        and never corrupt cryptographic hashes or signatures. ".repeat(30);
    vec![("core/identity".into(), identity)]
}

fn synthetic_cargo_test_log(turn: usize, failing: bool) -> String {
    let mut lines = Vec::with_capacity(280);
    lines.push(format!("   Running `cargo test --workspace` (iteration {turn})"));
    for i in 1..=260 {
        if failing && i == 140 {
            lines.push(format!("error[E0308]: mismatched types in src/router.rs:{}", 40 + turn));
        } else if failing && i == 141 {
            lines.push(format!(" --> src/router.rs:{}:17", 40 + turn));
        } else if failing && i == 142 {
            lines.push("test router::tests::dispatch_preserves_taint ... FAILED".into());
        } else {
            lines.push(format!(
                "test module_{:03}::case_{:03} ... ok (checked 64 invariants and cache keys in 0.01s)",
                i / 10,
                i
            ));
        }
    }
    if failing {
        lines.push("test result: FAILED. 259 passed; 1 failed; 0 ignored".into());
    } else {
        lines.push("test result: ok. 260 passed; 0 failed; 0 ignored".into());
    }
    lines.join("\n")
}

fn synthetic_source_file(path: &str, seed: usize) -> String {
    (1..=110)
        .map(|line| {
            format!(
                "// {path}:{line:03} seed={seed} invariant verification and cache-aware handler logic"
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn make_project_mount(mount_name: &str, project_id: &str, summary_repeat: usize) -> MountedShardView {
    MountedShardView {
        mount_name: mount_name.into(),
        shard: ShardId::Project(project_id.into()),
        pinned_time: 1,
        pinned: true,
        taint: TaintLevel::LocalRepo,
        stale: false,
        entries: vec![
            ShardEntry {
                key: "meta/overview".into(),
                prop: Prop::Meta,
                content: format!(
                    "Project {project_id}: Rust workspace with deterministic core and async daemon. {}",
                    "Architecture decision: keep Tier 0 and Tier 1 stable within cache epochs. "
                        .repeat(summary_repeat)
                ),
                blake3_hex: None,
            },
            ShardEntry {
                key: "decisions/0001".into(),
                prop: Prop::Summary,
                content: format!(
                    "Pin tools[] and system blocks; route bulky test logs through deterministic elision. {}",
                    "Keep observed file slices indexed by blake3 digest. ".repeat(summary_repeat)
                ),
                blake3_hex: None,
            },
        ],
    }
}

/// Canonical Scenario 1: 20-turn multi-file coding & test refactor loop.
pub fn multi_file_refactor_20_turns() -> WorkloadScenario {
    let model = ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-6");
    let files = [
        "src/router.rs",
        "src/wire.rs",
        "src/policy.rs",
        "src/cache.rs",
    ];
    let mut steps = Vec::with_capacity(20);

    for turn in 1..=20usize {
        let target_file = files[(turn - 1) % files.len()];
        let mut tool_calls = Vec::new();

        // Periodically read source files (causing repeated file reads in LinearTranscript).
        if turn % 2 == 1 {
            tool_calls.push(SimulatedToolCall {
                call_id: format!("read_{turn}"),
                tool_name: "read_file".into(),
                arguments: serde_json::json!({"path": target_file}),
                raw_output: synthetic_source_file(target_file, turn),
                exit_code: Some(0),
                is_error: false,
                taint: TaintLevel::LocalRepo,
                kind: SimulatedToolKind::FileRead {
                    relpath: target_file.into(),
                    content: synthetic_source_file(target_file, turn),
                },
            });
        }

        // Apply file edits on turns 2..=18 (accumulating >5 diffs on src/router.rs to exercise
        // HardFileDiffDrift rebase).
        if (2..=18).contains(&turn) {
            let edit_file = if turn % 3 == 0 {
                "src/router.rs"
            } else {
                target_file
            };
            tool_calls.push(SimulatedToolCall {
                call_id: format!("edit_{turn}"),
                tool_name: "hashline_edit".into(),
                arguments: serde_json::json!({"path": edit_file, "line": 40 + turn}),
                raw_output: format!("Applied edit to {edit_file} at line {}", 40 + turn),
                exit_code: Some(0),
                is_error: false,
                taint: TaintLevel::LocalRepo,
                kind: SimulatedToolKind::FileEdit {
                    relpath: edit_file.into(),
                    diff_summary: format!("updated dispatch guard at line {}", 40 + turn),
                    note: (turn % 5 == 0)
                        .then(|| format!("Decision note turn {turn}: guard validated")),
                },
            });
        }

        // Run large cargo test logs on even turns (10 bulky logs total).
        if turn % 2 == 0 {
            let failing = turn < 16;
            tool_calls.push(SimulatedToolCall {
                call_id: format!("test_{turn}"),
                tool_name: "bash".into(),
                arguments: serde_json::json!({"cmd": "cargo test --workspace"}),
                raw_output: synthetic_cargo_test_log(turn, failing),
                exit_code: Some(if failing { 101 } else { 0 }),
                is_error: failing,
                taint: TaintLevel::LocalRepo,
                kind: SimulatedToolKind::CommandLog,
            });
        }

        steps.push(WorkloadStep {
            label: format!("refactor_turn_{turn:02}"),
            delay_ms: 8_000,
            user_prompt: format!(
                "Turn {turn}: inspect {target_file}, refine the error handling, and verify tests."
            ),
            pre_turn_context: Some(format!("[pre_turn] active_branch=refactor-m2 turn={turn}")),
            tool_calls,
            assistant_reply: format!(
                "Completed refactor iteration {turn} on {target_file}; diagnostic status reviewed."
            ),
            output_tokens: 220,
            shard_updates: Vec::new(),
            focus_switch_mounts: None,
            spawn_subagents: Vec::new(),
            wake_pending: false,
            clean_requested: false,
            security_ejection_pending: false,
        });
    }

    WorkloadScenario {
        name: "multi_file_refactor_20_turns".into(),
        description: "20-turn coding loop with large test logs, repeated file reads, and frequent edits."
            .into(),
        model,
        budget_tokens: 80_000,
        chars_per_token: 4.0,
        tools: default_tools(),
        tier0_core: default_tier0_core(),
        initial_mounts: vec![make_project_mount("repo", "agathodaemon", 40)],
        steps,
    }
}

/// Canonical Scenario 2: Switching across 3 projects + spawning 4 scoped subagents.
pub fn cross_project_shard_switch() -> WorkloadScenario {
    let model = ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-6");
    let projects = [
        ("alpha", "project_alpha", "src/engine.rs"),
        ("beta", "project_beta", "src/indexer.rs"),
        ("gamma", "project_gamma", "src/sandbox.rs"),
    ];

    let mut steps = Vec::new();
    for (p_idx, (mount_name, proj_id, file_path)) in projects.iter().enumerate() {
        for sub_turn in 1..=4usize {
            let global_turn = p_idx * 4 + sub_turn;
            let focus_switch_mounts = (sub_turn == 1 && p_idx > 0)
                .then(|| vec![make_project_mount(mount_name, proj_id, 45)]);

            let mut tool_calls = vec![
                SimulatedToolCall {
                    call_id: format!("xp_read_{global_turn}"),
                    tool_name: "read_file".into(),
                    arguments: serde_json::json!({"path": file_path}),
                    raw_output: synthetic_source_file(file_path, global_turn),
                    exit_code: Some(0),
                    is_error: false,
                    taint: TaintLevel::LocalRepo,
                    kind: SimulatedToolKind::FileRead {
                        relpath: (*file_path).into(),
                        content: synthetic_source_file(file_path, global_turn),
                    },
                },
                SimulatedToolCall {
                    call_id: format!("xp_test_{global_turn}"),
                    tool_name: "bash".into(),
                    arguments: serde_json::json!({"cmd": "cargo test"}),
                    raw_output: synthetic_cargo_test_log(global_turn, sub_turn < 4),
                    exit_code: Some(if sub_turn < 4 { 101 } else { 0 }),
                    is_error: sub_turn < 4,
                    taint: TaintLevel::LocalRepo,
                    kind: SimulatedToolKind::CommandLog,
                },
            ];

            if sub_turn >= 2 {
                tool_calls.push(SimulatedToolCall {
                    call_id: format!("xp_edit_{global_turn}"),
                    tool_name: "hashline_edit".into(),
                    arguments: serde_json::json!({"path": file_path}),
                    raw_output: format!("Patched {file_path} in {proj_id}"),
                    exit_code: Some(0),
                    is_error: false,
                    taint: TaintLevel::LocalRepo,
                    kind: SimulatedToolKind::FileEdit {
                        relpath: (*file_path).into(),
                        diff_summary: format!("fixed {proj_id} boundary on turn {global_turn}"),
                        note: None,
                    },
                });
            }

            let spawn_subagents = if global_turn == 12 {
                vec![
                    SubagentTask {
                        id: "sub_alpha_verify".into(),
                        role: "verifier".into(),
                        task_prompt: "Verify alpha invariants and run targeted tests.".into(),
                        target_mounts: vec!["alpha".into()],
                        surgical_slice: "Verify engine.rs dispatch table and boundary guards.".into(),
                        turns: 3,
                        raw_tool_output_per_turn: synthetic_cargo_test_log(101, false),
                        output_tokens_per_turn: 180,
                    },
                    SubagentTask {
                        id: "sub_beta_audit".into(),
                        role: "explore".into(),
                        task_prompt: "Audit beta indexer hash stability.".into(),
                        target_mounts: vec!["beta".into()],
                        surgical_slice: "Check blake3 key stability in indexer.rs.".into(),
                        turns: 3,
                        raw_tool_output_per_turn: synthetic_cargo_test_log(102, false),
                        output_tokens_per_turn: 180,
                    },
                    SubagentTask {
                        id: "sub_gamma_patch".into(),
                        role: "coder".into(),
                        task_prompt: "Harden gamma sandbox credential bind mounts.".into(),
                        target_mounts: vec!["gamma".into()],
                        surgical_slice: "Ensure /dev/null bind mounts cover ~/.ssh and ~/.aws.".into(),
                        turns: 3,
                        raw_tool_output_per_turn: synthetic_cargo_test_log(103, false),
                        output_tokens_per_turn: 180,
                    },
                    SubagentTask {
                        id: "sub_cross_docs".into(),
                        role: "verifier".into(),
                        task_prompt: "Cross-check all three module contracts.".into(),
                        target_mounts: vec!["gamma".into()],
                        surgical_slice: "Confirm wire and policy contracts match across crates.".into(),
                        turns: 3,
                        raw_tool_output_per_turn: synthetic_cargo_test_log(104, false),
                        output_tokens_per_turn: 180,
                    },
                ]
            } else {
                Vec::new()
            };

            steps.push(WorkloadStep {
                label: format!("project_{mount_name}_t{sub_turn}"),
                delay_ms: 10_000,
                user_prompt: format!(
                    "Work on {proj_id} ({file_path}) step {sub_turn}: inspect, patch, and test."
                ),
                pre_turn_context: None,
                tool_calls,
                assistant_reply: format!("Updated {proj_id} ({file_path}) on step {sub_turn}."),
                output_tokens: 200,
                shard_updates: Vec::new(),
                focus_switch_mounts,
                spawn_subagents,
                wake_pending: false,
                clean_requested: false,
                security_ejection_pending: false,
            });
        }
    }

    WorkloadScenario {
        name: "cross_project_shard_switch".into(),
        description:
            "Switches focus across 3 projects and spawns 4 scoped subagents (surgical shard cut vs linear inheritance)."
                .into(),
        model,
        budget_tokens: 150_000,
        chars_per_token: 4.0,
        tools: default_tools(),
        tier0_core: default_tier0_core(),
        initial_mounts: vec![make_project_mount("alpha", "project_alpha", 45)],
        steps,
    }
}

/// Canonical Scenario 3: Multi-session continuity across >5-min idle pauses (Free TTL rebase).
pub fn long_horizon_idle_ttl() -> WorkloadScenario {
    let model = ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-6");
    let mut steps = Vec::new();

    for session in 0..4usize {
        for turn in 1..=5usize {
            let global_turn = session * 5 + turn;
            // First turn of sessions 1..=3 occurs after a 10-minute idle pause (> 300s Anthropic TTL).
            let delay_ms = if session > 0 && turn == 1 {
                600_000
            } else {
                12_000
            };

            let tool_calls = vec![
                SimulatedToolCall {
                    call_id: format!("ttl_read_{global_turn}"),
                    tool_name: "read_file".into(),
                    arguments: serde_json::json!({"path": "src/daemon.rs"}),
                    raw_output: synthetic_source_file("src/daemon.rs", global_turn),
                    exit_code: Some(0),
                    is_error: false,
                    taint: TaintLevel::LocalRepo,
                    kind: SimulatedToolKind::FileRead {
                        relpath: "src/daemon.rs".into(),
                        content: synthetic_source_file("src/daemon.rs", global_turn),
                    },
                },
                SimulatedToolCall {
                    call_id: format!("ttl_edit_{global_turn}"),
                    tool_name: "hashline_edit".into(),
                    arguments: serde_json::json!({"path": "src/daemon.rs"}),
                    raw_output: format!("Edited src/daemon.rs on turn {global_turn}"),
                    exit_code: Some(0),
                    is_error: false,
                    taint: TaintLevel::LocalRepo,
                    kind: SimulatedToolKind::FileEdit {
                        relpath: "src/daemon.rs".into(),
                        diff_summary: format!("daemon loop refinement {global_turn}"),
                        note: None,
                    },
                },
                SimulatedToolCall {
                    call_id: format!("ttl_test_{global_turn}"),
                    tool_name: "bash".into(),
                    arguments: serde_json::json!({"cmd": "cargo test -p agd-runtime"}),
                    raw_output: synthetic_cargo_test_log(global_turn, turn < 5),
                    exit_code: Some(if turn < 5 { 101 } else { 0 }),
                    is_error: turn < 5,
                    taint: TaintLevel::LocalRepo,
                    kind: SimulatedToolKind::CommandLog,
                },
            ];

            steps.push(WorkloadStep {
                label: format!("session_{session}_turn_{turn}"),
                delay_ms,
                user_prompt: format!(
                    "Session {session} turn {turn}: resume daemon lifecycle work and verify tests."
                ),
                pre_turn_context: Some(format!("[pre_turn] session={session} turn={turn}")),
                tool_calls,
                assistant_reply: format!("Session {session} turn {turn} verified."),
                output_tokens: 210,
                shard_updates: Vec::new(),
                focus_switch_mounts: None,
                spawn_subagents: Vec::new(),
                wake_pending: false,
                clean_requested: false,
                security_ejection_pending: false,
            });
        }
    }

    WorkloadScenario {
        name: "long_horizon_idle_ttl".into(),
        description:
            "Multi-session continuity across >5-minute idle pauses exercising Free TTL rebase."
                .into(),
        model,
        budget_tokens: 100_000,
        chars_per_token: 4.0,
        tools: default_tools(),
        tier0_core: default_tier0_core(),
        initial_mounts: vec![make_project_mount("repo", "agathodaemon_daemon", 40)],
        steps,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The real prompt of the ordinary harness (`agd eval` arm B) has the layout and the cache
    /// breakpoints of the benchmark's architecture A: one definition of "ordinary harness".
    #[test]
    fn the_real_linear_plan_has_the_breakpoints_of_the_benchmark_prompt() {
        let model = ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-5");
        let spec = ProviderCacheSpec::for_model(&model);
        let tools = default_tools();
        let system = "s".repeat(8_000);
        let mut exchanges = Vec::new();
        for seq in 1..=4u64 {
            exchanges.push(StreamExchange {
                node: None,
                seq,
                source: InputSource::InteractiveUser,
                user_text: format!("question {seq}"),
                pre_turn_context: None,
                images: Vec::new(),
                taint: TaintLevel::TrustedUser,
                steps: vec![AssistantStep {
                    model: model.clone(),
                    blocks: vec![ContentBlock::Text { text: format!("answer {seq}") }],
                    tool_results: Vec::new(),
                    post_tool_notices: Vec::new(),
                }],
                outcome: TurnOutcome::Completed,
                timestamp_ms: 0,
            });
        }
        let sim = build_linear_prompt(&tools, &system, &exchanges, &model, &spec, 4.0);
        let plan = build_linear_plan(&tools, &system, &exchanges, &model, &spec, 4.0, None);
        // blocks: tools, system, then one per message
        assert_eq!(sim.blocks[1].breakpoint, plan.bp1_active);
        let sim_bp3: Vec<usize> = sim.blocks[2..].iter().enumerate().filter(|(_, b)| b.breakpoint).map(|(i, _)| i).collect();
        assert_eq!(sim_bp3, plan.bp3_message_index.into_iter().collect::<Vec<_>>());
        assert_eq!(plan.messages.len(), sim.blocks.len() - 2);
        assert!(plan.bp1_active && plan.bp3_message_index == Some(plan.messages.len() - 2));
        assert_eq!(plan.tools.len(), tools.len());
        let tail = build_linear_plan(&tools, &system, &exchanges, &model, &spec, 4.0, Some("summarise"));
        assert_eq!(tail.messages.len(), plan.messages.len() + 1);
        assert_eq!(tail.bp3_message_index, plan.bp3_message_index, "the tail does not move the breakpoint");
    }
    use agd_core::pricing::UsageReportExt;

    fn approx_eq(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-9, "expected {b}, got {a}");
    }

    #[test]
    fn prefix_cache_simulator_models_bp_hits_prefix_mutations_and_ttl_expiry() {
        let model = ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-6");
        let mut sim = PrefixCacheSimulator::new(model);

        let tools = CacheBlock {
            label: "tools".into(),
            bytes: b"frozen-tools-schema".to_vec(),
            tokens: 400,
            breakpoint: false,
        };
        let tier0 = CacheBlock {
            label: "tier0".into(),
            bytes: b"core-identity-system-prompt".to_vec(),
            tokens: 1_200, // cumulative = 1600 >= 1024 -> BP1 active
            breakpoint: true,
        };
        let tier1_v1 = CacheBlock {
            label: "tier1".into(),
            bytes: b"pinned-project-shard-v1".to_vec(),
            tokens: 2_000, // cumulative = 3600 -> BP2 active
            breakpoint: true,
        };
        let m1 = CacheBlock {
            label: "u1".into(),
            bytes: b"user-turn-1".to_vec(),
            tokens: 200,
            breakpoint: false,
        };
        let m2 = CacheBlock {
            label: "a1".into(),
            bytes: b"assistant-turn-1".to_vec(),
            tokens: 300,
            breakpoint: true, // Rolling BP3 at cumulative = 4100
        };
        let m3 = CacheBlock {
            label: "u2".into(),
            bytes: b"user-turn-2".to_vec(),
            tokens: 200,
            breakpoint: false,
        };

        // Call 1 (CacheAware): writes BP1+BP2 (3600), uncached tail u1 (200).
        let u_turn1 = sim.step(
            &SimulatedPrompt {
                blocks: vec![tools.clone(), tier0.clone(), tier1_v1.clone(), m1.clone()],
            },
            0,
            100,
        );
        assert_eq!(u_turn1.cached_input_tokens, 0);
        assert_eq!(u_turn1.cache_write_tokens, 3_600);
        assert_eq!(u_turn1.input_tokens, 200);

        // Call 2 (CacheAware): Tier 0/1 pinned, Rolling BP3 set on a1 -> hits BP2 (3600), writes 500, uncached 200.
        let u_turn2 = sim.step(
            &SimulatedPrompt {
                blocks: vec![
                    tools.clone(),
                    tier0.clone(),
                    tier1_v1.clone(),
                    m1.clone(),
                    m2.clone(),
                    m3.clone(),
                ],
            },
            10_000,
            100,
        );
        assert_eq!(u_turn2.cached_input_tokens, 3_600);
        assert_eq!(u_turn2.cache_write_tokens, 500);
        assert_eq!(u_turn2.input_tokens, 200);

        // Call 3 (CacheAware): Rolling BP3 advances off a1 (`breakpoint: false` on a1) onto a2 ->
        // a1 content bytes stay identical so it STILL hits the 4100-token prefix!
        let mut m2_unpinned_bp = m2.clone();
        m2_unpinned_bp.breakpoint = false;
        let m4 = CacheBlock {
            label: "a2".into(),
            bytes: b"assistant-turn-2".to_vec(),
            tokens: 300,
            breakpoint: true, // cumulative = 4600
        };
        let m5 = CacheBlock {
            label: "u3".into(),
            bytes: b"user-turn-3".to_vec(),
            tokens: 200,
            breakpoint: false,
        };
        let u_turn3 = sim.step(
            &SimulatedPrompt {
                blocks: vec![
                    tools.clone(),
                    tier0.clone(),
                    tier1_v1,
                    m1.clone(),
                    m2_unpinned_bp.clone(),
                    m3.clone(),
                    m4.clone(),
                    m5.clone(),
                ],
            },
            10_000,
            100,
        );
        assert_eq!(u_turn3.cached_input_tokens, 4_100);
        assert_eq!(u_turn3.cache_write_tokens, 500);
        assert_eq!(u_turn3.input_tokens, 200);

        // Call 4 (NaivePresent mutation): mutating Tier 1 in-place invalidates BP2 & all Tier 2!
        // Only BP1 (tools + tier0 = 1600) hits; mutated Tier 1 (2000) rewrites at 1.25x,
        // and without Rolling BP3 all Tier 2 messages (1200) pay 1.0x uncached input!
        let tier1_mutated = CacheBlock {
            label: "tier1".into(),
            bytes: b"mutated-project-shard-v2".to_vec(),
            tokens: 2_000,
            breakpoint: true,
        };
        let mut m4_no_bp = m4;
        m4_no_bp.breakpoint = false;
        let u_naive_miss = sim.step(
            &SimulatedPrompt {
                blocks: vec![
                    tools.clone(),
                    tier0.clone(),
                    tier1_mutated.clone(),
                    m1.clone(),
                    m2_unpinned_bp.clone(),
                    m3.clone(),
                    m4_no_bp.clone(),
                    m5.clone(),
                ],
            },
            10_000,
            100,
        );
        assert_eq!(u_naive_miss.cached_input_tokens, 1_600);
        assert_eq!(u_naive_miss.cache_write_tokens, 2_000);
        assert_eq!(u_naive_miss.input_tokens, 1_200);

        // Call 5: >5-minute idle pause expires TTL -> 0 cached reads!
        let u_expired = sim.step(
            &SimulatedPrompt {
                blocks: vec![tools, tier0, tier1_mutated, m1, m2_unpinned_bp, m3, m4_no_bp, m5],
            },
            305_000,
            100,
        );
        assert_eq!(u_expired.cached_input_tokens, 0);
        assert_eq!(u_expired.cache_write_tokens, 3_600);
        assert_eq!(u_expired.input_tokens, 1_200);

        // Verify USD ledger consistency with ModelPricing::for_model.
        let pricing = ModelPricing::for_model(sim.model());
        let expected_turn3_cost = u_turn3.cost_usd(&pricing);
        approx_eq(
            expected_turn3_cost,
            (4_100.0 * 0.30 + 500.0 * 3.75 + 200.0 * 3.0 + 100.0 * 15.0) / 1_000_000.0,
        );
    }

    #[test]
    fn prefix_cache_simulator_supports_automatic_prefix_matching() {
        let model = ModelId::new(ProviderId::OpenAi, "gpt-5");
        let mut sim = PrefixCacheSimulator::new(model);

        let b0 = CacheBlock {
            label: "sys".into(),
            bytes: b"stable-prefix".to_vec(),
            tokens: 1_500,
            breakpoint: false,
        };
        let b1 = CacheBlock {
            label: "u1".into(),
            bytes: b"hello".to_vec(),
            tokens: 200,
            breakpoint: false,
        };
        let b2 = CacheBlock {
            label: "a1".into(),
            bytes: b"world".to_vec(),
            tokens: 300,
            breakpoint: false,
        };

        let u1 = sim.step(
            &SimulatedPrompt {
                blocks: vec![b0.clone(), b1.clone()],
            },
            0,
            50,
        );
        assert_eq!(u1.cached_input_tokens, 0);
        assert_eq!(u1.cache_write_tokens, 0);
        assert_eq!(u1.input_tokens, 1_700);

        let u2 = sim.step(
            &SimulatedPrompt {
                blocks: vec![b0, b1, b2],
            },
            5_000,
            50,
        );
        assert_eq!(u2.cached_input_tokens, 1_700);
        assert_eq!(u2.cache_write_tokens, 0);
        assert_eq!(u2.input_tokens, 300);
    }

    #[test]
    fn cache_aware_present_beats_linear_and_naive_on_canonical_scenarios() {
        let report = run_canonical_benchmark();
        assert_eq!(report.scenarios.len(), 3);

        // 1. 20-turn multi-file refactor: CacheAwarePresent strictly cheaper than both Linear and Naive.
        let refactor = report.scenario("multi_file_refactor_20_turns").unwrap();
        let lin = refactor.get(BenchArchitecture::LinearTranscript).unwrap();
        let naive = refactor.get(BenchArchitecture::NaivePresent).unwrap();
        let cache_aware = refactor.get(BenchArchitecture::CacheAwarePresent).unwrap();

        assert!(cache_aware.task_solved);
        assert_eq!(cache_aware.context_overflow_count, 0);
        assert!(
            cache_aware.total_billed_usd < lin.total_billed_usd,
            "expected CacheAware (${:.4}) < Linear (${:.4})",
            cache_aware.total_billed_usd,
            lin.total_billed_usd
        );
        assert!(
            cache_aware.total_billed_usd < naive.total_billed_usd,
            "expected CacheAware (${:.4}) < Naive (${:.4})",
            cache_aware.total_billed_usd,
            naive.total_billed_usd
        );
        assert!(
            cache_aware.overall_cache_hit_ratio > naive.overall_cache_hit_ratio,
            "expected CacheAware hit ratio ({:.3}) > Naive ({:.3})",
            cache_aware.overall_cache_hit_ratio,
            naive.overall_cache_hit_ratio
        );
        assert!(
            cache_aware.rebase_or_compaction_count >= 1,
            "expected HardFileDiffDrift or context rebase during 20-turn refactor"
        );

        // 2. Cross-project shard switch + 4 scoped subagents: surgical shard cut beats 80k inheritance & naive.
        let xproj = report.scenario("cross_project_shard_switch").unwrap();
        let lin_xp = xproj.get(BenchArchitecture::LinearTranscript).unwrap();
        let naive_xp = xproj.get(BenchArchitecture::NaivePresent).unwrap();
        let ca_xp = xproj.get(BenchArchitecture::CacheAwarePresent).unwrap();

        assert!(ca_xp.task_solved);
        assert_eq!(ca_xp.context_overflow_count, 0);
        assert!(
            ca_xp.total_billed_usd < lin_xp.total_billed_usd,
            "expected CacheAware (${:.4}) < Linear (${:.4}) on cross-project subagents",
            ca_xp.total_billed_usd,
            lin_xp.total_billed_usd
        );
        assert!(
            ca_xp.total_billed_usd < naive_xp.total_billed_usd,
            "expected CacheAware (${:.4}) < Naive (${:.4}) on cross-project subagents",
            ca_xp.total_billed_usd,
            naive_xp.total_billed_usd
        );
        assert!(
            ca_xp.rebase_or_compaction_count >= 2,
            "expected FreeFocusSwitch rebases on cross-project switches"
        );

        // 3. Long-horizon idle TTL: Free TTL rebase cleans bulky dumps between sessions.
        let ttl = report.scenario("long_horizon_idle_ttl").unwrap();
        let lin_ttl = ttl.get(BenchArchitecture::LinearTranscript).unwrap();
        let naive_ttl = ttl.get(BenchArchitecture::NaivePresent).unwrap();
        let ca_ttl = ttl.get(BenchArchitecture::CacheAwarePresent).unwrap();

        assert!(ca_ttl.task_solved);
        assert_eq!(ca_ttl.context_overflow_count, 0);
        assert!(ca_ttl.rebase_or_compaction_count >= 3);
        assert!(
            ca_ttl.total_billed_usd < lin_ttl.total_billed_usd,
            "expected CacheAware (${:.4}) < Linear (${:.4}) on idle TTL",
            ca_ttl.total_billed_usd,
            lin_ttl.total_billed_usd
        );
        assert!(
            ca_ttl.total_billed_usd < naive_ttl.total_billed_usd,
            "expected CacheAware (${:.4}) < Naive (${:.4}) on idle TTL",
            ca_ttl.total_billed_usd,
            naive_ttl.total_billed_usd
        );

        // Verify markdown report generation includes all scenarios and architectures.
        let md = report.to_markdown();
        assert!(md.contains("multi_file_refactor_20_turns"));
        assert!(md.contains("cross_project_shard_switch"));
        assert!(md.contains("long_horizon_idle_ttl"));
        assert!(md.contains("A: LinearTranscript"));
        assert!(md.contains("B: NaivePresent"));
        assert!(md.contains("C: CacheAwarePresent"));
    }

    #[test]
    fn canonical_benchmark_for_model_and_multi_model_matrix() {
        let flash_lite = ModelId::new(ProviderId::Gemini, "gemini-2.5-flash-lite");
        let report = run_canonical_benchmark_for_model(flash_lite.clone());
        assert_eq!(report.scenarios.len(), 3);
        for scenario in &report.scenarios {
            assert_eq!(scenario.model, flash_lite);
            let lin = scenario.get(BenchArchitecture::LinearTranscript).unwrap();
            let ca = scenario.get(BenchArchitecture::CacheAwarePresent).unwrap();
            assert!(ca.task_solved);
            assert!(ca.total_billed_usd < lin.total_billed_usd);
        }

        let matrix = run_multi_model_matrix();
        assert_eq!(matrix.rows.len(), 6);
        for row in &matrix.rows {
            assert!(
                row.cache_aware_usd < row.linear_usd,
                "expected cache_aware_usd (${:.4}) < linear_usd (${:.4}) for {}",
                row.cache_aware_usd,
                row.linear_usd,
                row.model_label
            );
            assert!(
                row.prompt_token_reduction_factor > 5.0,
                "expected prompt_token_reduction_factor ({:.2}) > 5.0 for {}",
                row.prompt_token_reduction_factor,
                row.model_label
            );
        }

        let md = matrix.to_markdown();
        assert!(md.contains("gemini-2.5-flash-lite"));
        assert!(md.contains("claude-sonnet-4-6"));
        assert!(md.contains("gpt-4.1"));
        assert!(md.contains("deepseek-r1 (synthetic)"));
    }

    #[test]
    fn cache_aware_present_uses_compact_bank0_tools_and_unchanged_residual_receipts() {
        let full_tools = default_tools();
        let compact_tools = compact_bank0_tools(&full_tools);
        assert_eq!(full_tools.len(), compact_tools.len());
        let full_chars: usize = full_tools.iter().map(|t| t.description.len()).sum();
        let compact_chars: usize = compact_tools.iter().map(|t| t.description.len()).sum();
        assert!(compact_chars * 10 <= full_chars * 6);

        let same_file = synthetic_source_file("src/lib.rs", 1);
        let edited_file = synthetic_source_file("src/lib.rs", 2);
        let mk_read = |id: &str, content: &str| SimulatedToolCall {
            call_id: id.into(),
            tool_name: "read_file".into(),
            arguments: serde_json::json!({ "path": "src/lib.rs" }),
            raw_output: content.to_string(),
            exit_code: Some(0),
            is_error: false,
            taint: TaintLevel::LocalRepo,
            kind: SimulatedToolKind::FileRead {
                relpath: "src/lib.rs".into(),
                content: content.to_string(),
            },
        };

        let scenario = WorkloadScenario {
            name: "residual_dedup".into(),
            description: "Repeated read within epoch emits unchanged_residual until edit or rebase".into(),
            model: ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-6"),
            budget_tokens: 80_000,
            chars_per_token: 4.0,
            tools: full_tools,
            tier0_core: default_tier0_core(),
            initial_mounts: vec![make_project_mount("repo", "proj", 40)],
            steps: vec![
                WorkloadStep {
                    label: "read1".into(),
                    delay_ms: 5_000,
                    user_prompt: "read 1".into(),
                    pre_turn_context: None,
                    tool_calls: vec![mk_read("r1", &same_file)],
                    assistant_reply: "ok 1".into(),
                    output_tokens: 50,
                    shard_updates: Vec::new(),
                    focus_switch_mounts: None,
                    spawn_subagents: Vec::new(),
                    wake_pending: false,
                    clean_requested: false,
                    security_ejection_pending: false,
                },
                WorkloadStep {
                    label: "read2_same".into(),
                    delay_ms: 5_000,
                    user_prompt: "read 2".into(),
                    pre_turn_context: None,
                    tool_calls: vec![mk_read("r2", &same_file)],
                    assistant_reply: "ok 2".into(),
                    output_tokens: 50,
                    shard_updates: Vec::new(),
                    focus_switch_mounts: None,
                    spawn_subagents: Vec::new(),
                    wake_pending: false,
                    clean_requested: false,
                    security_ejection_pending: false,
                },
                WorkloadStep {
                    label: "edit_and_read3".into(),
                    delay_ms: 5_000,
                    user_prompt: "edit then read 3".into(),
                    pre_turn_context: None,
                    tool_calls: vec![
                        SimulatedToolCall {
                            call_id: "e1".into(),
                            tool_name: "hashline_edit".into(),
                            arguments: serde_json::json!({ "path": "src/lib.rs" }),
                            raw_output: "edited".into(),
                            exit_code: Some(0),
                            is_error: false,
                            taint: TaintLevel::LocalRepo,
                            kind: SimulatedToolKind::FileEdit {
                                relpath: "src/lib.rs".into(),
                                diff_summary: "updated".into(),
                                note: None,
                            },
                        },
                        mk_read("r3", &edited_file),
                    ],
                    assistant_reply: "ok 3".into(),
                    output_tokens: 50,
                    shard_updates: Vec::new(),
                    focus_switch_mounts: None,
                    spawn_subagents: Vec::new(),
                    wake_pending: false,
                    clean_requested: false,
                    security_ejection_pending: false,
                },
            ],
        };

        let naive = run_naive_present(&scenario);
        let ca = run_cache_aware_present(&scenario);
        assert!(ca.task_solved);
        assert!(ca.total_billed_usd < naive.total_billed_usd);
        assert!(ca.raw_input_tokens + ca.cache_write_tokens < naive.raw_input_tokens + naive.cache_write_tokens);
    }
}
