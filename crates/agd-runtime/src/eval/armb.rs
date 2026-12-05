//! Arm B of `agd eval`: a plain append-only loop, the "ordinary harness".
//!
//! It makes **real provider calls** through the same [`ModelRouter`] (so the same dialect, the
//! same provider prompt caching, the same ledger and call observer) and **really executes the
//! tools** through the same [`ToolExecutor`] implementations as arm A, only with the context
//! policy of an ordinary harness. One definition of "ordinary harness" is shared with the shadow
//! baseline of `/agatho` and `agd bench`: the prompt layout and breakpoints come from
//! [`crate::bench::build_linear_plan`], the compaction constants from `bench.rs`, the output cap
//! from [`crate::telemetry::baseline::TOOL_OUTPUT_CAP_CHARS`].
//!
//! # What it does
//!
//! * the full tool list and the system text on **every** call;
//! * every message and **raw** tool output kept, append-only; a tool output is cut at
//!   [`TOOL_OUTPUT_CAP_CHARS`] characters (the head is kept, a marker says how much was cut);
//! * provider prompt caching the conventional way: a breakpoint after the system text when it is
//!   long enough, a rolling breakpoint on the message before the last (so each call's prefix is
//!   cached for the next);
//! * compaction to a summary when the estimated prompt reaches [`LINEAR_COMPACTION_RATIO_PCT`]
//!   percent of the window: one real summarisation call over the whole transcript (output limited
//!   to [`LINEAR_COMPACTION_OUTPUT_TOKENS`], text limited to [`LINEAR_COMPACTION_SUMMARY_CHARS`]),
//!   after which the task prompt, the summary and the last [`LINEAR_COMPACTION_KEEP_TURNS`] steps
//!   remain. (Tasks are a single prompt, so the "turns" an ordinary harness keeps are steps here.)
//!
//! # What it does not do
//!
//! No elision beyond the cap, no residual reads, no delta outputs (it sends
//! `RawToolOutput::content`, never `model_text`, and the tool suite runs with
//! `with_plain_outputs()`), no tiers, no rebase, no memory, no decider, no deferred tools.
//!
//! # Retry policy (same as the mind's engine)
//!
//! A provider context overflow is retried up to [`MAX_OVERFLOW_RETRIES`] times after dropping
//! the older steps; every other provider error ends the run as an error. There is no retry on
//! HTTP errors in either arm.

use std::sync::Arc;

use agd_core::pricing::{ModelPricing, ProviderCacheSpec, UsageReport, UsageReportExt};
use agd_core::policy::Principal;
use agd_core::schema::{
    AssistantStep, ContentBlock, InputSource, ModelId, StreamExchange, TaintLevel, ToolDef, ToolResult,
    TurnOutcome,
};
use agd_providers::{GenerateOptions, ModelRouter, ProviderError, StopReason};
use agd_providers::router::CallerRole;

use crate::bench::{
    LINEAR_COMPACTION_KEEP_TURNS, LINEAR_COMPACTION_OUTPUT_TOKENS, LINEAR_COMPACTION_RATIO_PCT,
    LINEAR_COMPACTION_SUMMARY_CHARS, build_linear_plan, sanitize_cpt,
};
use crate::engine::{ToolExecutionContext, ToolExecutor};
pub use crate::telemetry::baseline::TOOL_OUTPUT_CAP_CHARS;

/// Context-overflow retries, as in the mind's engine (`TurnEngineConfig::max_overflow_retries`).
pub const MAX_OVERFLOW_RETRIES: usize = 3;

/// The request appended to the transcript for the summarisation call.
pub const COMPACTION_REQUEST: &str = "Summarise the work so far for yourself so that you can continue it: the task, what you found, what you changed, what is still to do. Be concrete (file names, test results). Reply with the summary only.";

#[derive(Debug, Clone)]
pub struct PlainConfig {
    /// The router alias of the model.
    pub alias: String,
    pub model: ModelId,
    /// The window of the model in tokens (compaction happens at 80% of it).
    pub window_tokens: usize,
    pub tool_cap_chars: usize,
    /// LLM calls of the task (compaction calls are not counted, they are paid for).
    pub max_steps: usize,
    pub system_text: String,
    pub generate: GenerateOptions,
    pub max_overflow_retries: usize,
    pub cache_spec: ProviderCacheSpec,
    /// Prices, to meter the run's own spend against `max_run_usd`.
    pub pricing: ModelPricing,
    /// The run stops cleanly once its own calls cost this much.
    pub max_run_usd: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlainOutcome {
    /// The model answered without asking for a tool.
    Completed,
    /// `max_steps` calls were made and the model still wanted tools.
    StepLimit,
    /// The run's share of the spending cap was used up.
    CostCap,
    /// A provider error that is not a retried context overflow.
    ProviderError(String),
}

impl PlainOutcome {
    pub fn turn_outcome(&self) -> TurnOutcome {
        match self {
            PlainOutcome::Completed => TurnOutcome::Completed,
            PlainOutcome::StepLimit | PlainOutcome::CostCap => TurnOutcome::BudgetExhausted,
            PlainOutcome::ProviderError(_) => TurnOutcome::InterruptedByCrash,
        }
    }
}

/// One LLM call of the loop.
#[derive(Debug, Clone, PartialEq)]
pub struct CallLog {
    /// `step` or `compaction`.
    pub kind: &'static str,
    pub usage: UsageReport,
    pub est_prompt_tokens: usize,
    pub messages: usize,
}

#[derive(Debug, Clone)]
pub struct PlainRun {
    pub outcome: PlainOutcome,
    /// LLM calls that were steps (not compactions).
    pub steps: usize,
    pub compactions: usize,
    pub overflow_retries: usize,
    pub tool_calls: usize,
    pub tool_errors: usize,
    /// Tool outputs that were cut at the cap.
    pub capped_outputs: usize,
    pub final_text: String,
    pub calls: Vec<CallLog>,
}

pub struct PlainLoop {
    cfg: PlainConfig,
    router: Arc<ModelRouter>,
    tools: Vec<ToolDef>,
    executor: Arc<dyn ToolExecutor>,
    exchanges: Vec<StreamExchange>,
    cpt: f64,
    seq: u64,
}

fn cap_output(content: &str, cap: usize) -> (String, bool) {
    let n = content.chars().count();
    if n <= cap {
        return (content.to_string(), false);
    }
    let head: String = content.chars().take(cap).collect();
    (format!("{head}\n[output cut at {cap} characters; {} more omitted]", n - cap), true)
}

impl PlainLoop {
    pub fn new(cfg: PlainConfig, router: Arc<ModelRouter>, tools: Vec<ToolDef>, executor: Arc<dyn ToolExecutor>) -> Self {
        Self { cfg, router, tools, executor, exchanges: Vec::new(), cpt: 4.0, seq: 0 }
    }

    /// The transcript as the next call would send it (tests and diagnostics).
    pub fn exchanges(&self) -> &[StreamExchange] {
        &self.exchanges
    }

    pub fn tools(&self) -> &[ToolDef] {
        &self.tools
    }

    fn compaction_threshold(&self) -> usize {
        self.cfg.window_tokens * LINEAR_COMPACTION_RATIO_PCT / 100
    }

    fn plan(&self, tail: Option<&str>) -> agd_core::resolve::PromptPlan {
        build_linear_plan(&self.tools, &self.cfg.system_text, &self.exchanges, &self.cfg.model, &self.cfg.cache_spec, self.cpt, tail)
    }

    async fn call(&mut self, plan: &agd_core::resolve::PromptPlan, opts: &GenerateOptions) -> Result<agd_providers::DialectResponse, ProviderError> {
        let mut sink = |_ev: agd_providers::StreamEvent| {};
        let resp = self.router.generate(&self.cfg.alias, CallerRole::Continuum, plan, opts, &mut sink).await?;
        let tokens = resp.usage.total_prompt_tokens();
        if tokens > 0 {
            self.cpt = sanitize_cpt(plan.char_count() as f64 / tokens as f64);
        }
        Ok(resp)
    }

    /// Replace everything but the last [`LINEAR_COMPACTION_KEEP_TURNS`] steps by `summary`.
    fn apply_summary(&mut self, summary: &str) {
        let Some(ex) = self.exchanges.last_mut() else { return };
        let keep = LINEAR_COMPACTION_KEEP_TURNS.min(ex.steps.len());
        let split = ex.steps.len() - keep;
        if split == 0 {
            return;
        }
        let kept: Vec<AssistantStep> = ex.steps.drain(split..).collect();
        let original = ex.user_text.clone();
        ex.user_text = format!("{original}\n\n[compacted summary of {split} earlier steps]\n{summary}");
        ex.steps = kept;
    }

    fn compactable(&self) -> bool {
        self.exchanges.last().is_some_and(|e| e.steps.len() > LINEAR_COMPACTION_KEEP_TURNS)
    }

    /// Run the task prompt to the end: tool loop until the model answers without a tool, the
    /// step limit, or an error.
    pub async fn run(&mut self, user_prompt: &str) -> PlainRun {
        self.seq += 1;
        self.exchanges.push(StreamExchange {
            node: None,
            seq: self.seq,
            source: InputSource::InteractiveUser,
            user_text: user_prompt.to_string(),
            pre_turn_context: None,
            images: Vec::new(),
            taint: TaintLevel::TrustedUser,
            steps: Vec::new(),
            outcome: TurnOutcome::Completed,
            timestamp_ms: 0,
        });
        let mut run = PlainRun {
            outcome: PlainOutcome::Completed,
            steps: 0,
            compactions: 0,
            overflow_retries: 0,
            tool_calls: 0,
            tool_errors: 0,
            capped_outputs: 0,
            final_text: String::new(),
            calls: Vec::new(),
        };
        let mut overflow_budget = self.cfg.max_overflow_retries;
        loop {
            if run.steps >= self.cfg.max_steps {
                run.outcome = PlainOutcome::StepLimit;
                return run;
            }
            let spent: f64 = run.calls.iter().map(|c| c.usage.cost_usd(&self.cfg.pricing)).sum();
            if spent >= self.cfg.max_run_usd {
                run.outcome = PlainOutcome::CostCap;
                return run;
            }
            // Compaction at the threshold: a real summarisation call over the whole transcript.
            let mut plan = self.plan(None);
            if plan.estimated_tokens > self.compaction_threshold() && self.compactable() {
                let ask = self.plan(Some(COMPACTION_REQUEST));
                let mut opts = self.cfg.generate.clone();
                opts.max_output_tokens = u32::try_from(LINEAR_COMPACTION_OUTPUT_TOKENS).unwrap_or(1_200);
                match self.call(&ask, &opts).await {
                    Ok(resp) => {
                        run.calls.push(CallLog { kind: "compaction", usage: resp.usage, est_prompt_tokens: ask.estimated_tokens, messages: ask.messages.len() });
                        let text: String = resp
                            .blocks
                            .iter()
                            .filter_map(|b| if let ContentBlock::Text { text } = b { Some(text.as_str()) } else { None })
                            .collect::<Vec<_>>()
                            .join("\n");
                        let summary: String = text.chars().take(LINEAR_COMPACTION_SUMMARY_CHARS).collect();
                        self.apply_summary(&summary);
                        run.compactions += 1;
                        plan = self.plan(None);
                    }
                    Err(e) => {
                        run.outcome = PlainOutcome::ProviderError(e.to_string());
                        return run;
                    }
                }
            }
            let result = self.call(&plan, &self.cfg.generate.clone()).await;
            let resp = match result {
                Ok(r) => r,
                Err(ProviderError::ContextOverflow { .. }) if overflow_budget > 0 && self.compactable() => {
                    overflow_budget -= 1;
                    run.overflow_retries += 1;
                    self.apply_summary("[earlier steps were dropped because the provider reported the context was full]");
                    continue;
                }
                Err(e) => {
                    run.outcome = PlainOutcome::ProviderError(e.to_string());
                    return run;
                }
            };
            run.steps += 1;
            run.calls.push(CallLog { kind: "step", usage: resp.usage, est_prompt_tokens: plan.estimated_tokens, messages: plan.messages.len() });
            let uses: Vec<_> = resp
                .blocks
                .iter()
                .filter_map(|b| if let ContentBlock::ToolUse(c) = b { Some(c.clone()) } else { None })
                .collect();
            let text: String = resp
                .blocks
                .iter()
                .filter_map(|b| if let ContentBlock::Text { text } = b { Some(text.as_str()) } else { None })
                .collect::<Vec<_>>()
                .join("\n");
            let mut step = AssistantStep {
                model: self.cfg.model.clone(),
                blocks: resp.blocks.clone(),
                tool_results: Vec::new(),
                post_tool_notices: Vec::new(),
            };
            if uses.is_empty() {
                run.final_text = text;
                if let Some(ex) = self.exchanges.last_mut() {
                    ex.steps.push(step);
                }
                run.outcome = if matches!(resp.stop_reason, StopReason::MaxTokens) && run.final_text.is_empty() {
                    PlainOutcome::ProviderError("the model stopped at the output limit without an answer".into())
                } else {
                    PlainOutcome::Completed
                };
                return run;
            }
            for call in &uses {
                run.tool_calls += 1;
                let (content, is_error) = if call.malformed.is_some() {
                    ("the arguments of this tool call were not a JSON object".to_string(), true)
                } else {
                    let ctx = ToolExecutionContext {
                        principal: Principal::Continuum,
                        taint: TaintLevel::LocalRepo,
                        sandbox: None,
                        tool_call_id: call.id.clone(),
                        approval: None,
                    };
                    match self.executor.execute(&call.name, call.arguments.clone(), &ctx).await {
                        // The raw output, never `model_text`: an ordinary harness has no deltas.
                        Ok(out) => (out.content, out.is_error),
                        Err(e) => (e.to_string(), true),
                    }
                };
                if is_error {
                    run.tool_errors += 1;
                }
                let (content, capped) = cap_output(&content, self.cfg.tool_cap_chars);
                run.capped_outputs += usize::from(capped);
                step.tool_results.push(ToolResult { tool_call_id: call.id.clone(), content, is_error, taint: TaintLevel::LocalRepo });
            }
            if let Some(ex) = self.exchanges.last_mut() {
                ex.steps.push(step);
            }
        }
    }
}
