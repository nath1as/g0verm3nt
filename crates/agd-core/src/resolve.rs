//! Cache-Aware Materializer (`Resolve`) for Tier 0 / Tier 1 / Tier 2 prompts.
//!
//! Projects frozen `tools[]`, Tier 0 core identity, time-pinned Tier 1 mounted shards,
//! and epoch-immutable Tier 2 exchanges into a [`PromptPlan`] with explicit cache
//! breakpoints (BP 1, BP 2, Rolling BP 3), scoped taint, 3-trigger rebase evaluation,
//! and reactive `413` / `ContextOverflow` recalibration + shrinking.

use std::collections::HashSet;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::schema::{
    ContentBlock, CoreError, ImageAttachment, MessageRole, ModelId, MountedShardView, Prop,
    Result, StreamExchange, TaintLevel, ToolDef,
};
use crate::wire::{
    CacheBreakpoint, WireMessage, WireOptions, project_exchanges, validate_wire_messages,
};

const DEFAULT_RECENT_IMAGE_EXCHANGES: usize = 2;
pub const MIN_CHARS_PER_TOKEN: f64 = 1.5;
pub const MAX_CHARS_PER_TOKEN: f64 = 8.0;

/// Policy parameters governing KV-cache breakpoint gating and rebase hysteresis.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CachePolicy {
    pub min_tier0_tokens: usize,
    pub min_tier1_tokens: usize,
    pub provider_ttl_ms: u64,
    pub supports_explicit_breakpoints: bool,
    pub supports_rolling_bp3: bool,
    pub waste_rebase_ratio: f64,
    pub max_file_diffs_before_rebase: usize,
}

impl Default for CachePolicy {
    fn default() -> Self {
        Self {
            min_tier0_tokens: 1024,
            min_tier1_tokens: 1024,
            provider_ttl_ms: 300_000,
            supports_explicit_breakpoints: true,
            supports_rolling_bp3: true,
            waste_rebase_ratio: 0.35,
            max_file_diffs_before_rebase: 5,
        }
    }
}

/// Three-trigger rebase classification: Free (zero-waste), Hard (mandatory), Hysteresis (churn-bounded).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RebaseTrigger {
    None,
    FreeTtlExpired,
    FreeWake,
    FreeFocusSwitch,
    FreeModelSwitch,
    FreeClean,
    HardSecurityEjection,
    HardContextMargin,
    HardFileDiffDrift { path: String, count: usize },
    HysteresisWaste { stale_ratio: f64 },
    Hysteresis { stale_tokens: usize, threshold_tokens: usize },
}

impl RebaseTrigger {
    /// Whether any rebase is recommended or required.
    pub fn needs_rebase(&self) -> bool {
        !matches!(self, Self::None)
    }

    /// Whether this trigger represents an immediate hard rebase.
    pub fn is_hard(&self) -> bool {
        matches!(
            self,
            Self::HardSecurityEjection
                | Self::HardContextMargin
                | Self::HardFileDiffDrift { .. }
        )
    }

    /// Whether this trigger represents a free rebase (already invalidated or zero-cost).
    pub fn is_free(&self) -> bool {
        matches!(
            self,
            Self::FreeTtlExpired
                | Self::FreeWake
                | Self::FreeFocusSwitch
                | Self::FreeModelSwitch
                | Self::FreeClean
        )
    }
}

/// Snapshot of active Continuum state materialized into a provider-neutral [`PromptPlan`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MaterializeInput {
    pub now_ms: u64,
    pub last_turn_ms: Option<u64>,
    pub target_model: ModelId,
    pub last_model: Option<ModelId>,
    pub supports_vision: bool,
    pub budget_tokens: usize,
    pub chars_per_token: f64,
    pub frozen_tools: Vec<ToolDef>,
    pub tier0_core: Vec<(String, String)>,
    /// Stable text placed at the head of the Tier 1 message, before the mounts (the index of
    /// secrets the mind may use by name). It changes only when its content changes, so a turn
    /// without a change keeps every earlier cache breakpoint identical; a change invalidates
    /// Tier 1 and what follows, not Tier 0. `None` adds nothing.
    #[serde(default)]
    pub tier1_preface: Option<String>,
    pub tier1_mounts: Vec<MountedShardView>,
    pub tier1_stale_tokens: usize,
    pub max_single_file_diffs: Option<(String, usize)>,
    pub security_ejection_pending: bool,
    pub wake_pending: bool,
    pub focus_switched: bool,
    pub clean_requested: bool,
    pub tier2_exchanges: Vec<StreamExchange>,
    pub unmount_tombstones: Vec<String>,
    pub partial_gaps: Vec<String>,
    pub absent_gaps: Vec<String>,
}

/// System prompt segment with optional KV-cache breakpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemBlock {
    pub text: String,
    pub cache_breakpoint: Option<CacheBreakpoint>,
}

/// Materialized prompt ready for dialect encoding and token/taint accounting.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PromptPlan {
    pub tools: Vec<ToolDef>,
    pub system_blocks: Vec<SystemBlock>,
    pub messages: Vec<WireMessage>,
    pub estimated_tokens: usize,
    pub effective_taint: TaintLevel,
    pub rebase_trigger: RebaseTrigger,
    pub manifest: String,
    pub bp1_active: bool,
    pub bp2_active: bool,
    pub bp3_message_index: Option<usize>,
}

/// Estimated prompt tokens of a [`PromptPlan`] split by what they are made of. Numbers only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanBreakdown {
    /// Tool definitions.
    pub tools: usize,
    /// Tier 0: the system blocks.
    pub tier0: usize,
    /// Tier 1: the leading system-role message(s), the mounted shards.
    pub tier1: usize,
    /// Tier 2 text, reasoning and tool-call blocks (everything but tool results and images).
    pub conversation: usize,
    /// Tier 2 tool results and images.
    pub tool_results: usize,
}

impl PlanBreakdown {
    pub fn total(&self) -> usize {
        self.tools + self.tier0 + self.tier1 + self.conversation + self.tool_results
    }
}

impl PromptPlan {
    /// Characters of the whole prompt (tools, system blocks, messages), counted by the same
    /// rules as the token estimators. Images count none. Numbers only; used to calibrate the
    /// characters-per-token ratio against provider-reported usage.
    pub fn char_count(&self) -> usize {
        let tools: usize = self
            .tools
            .iter()
            .map(|t| {
                t.name.chars().count()
                    + t.description.chars().count()
                    + t.input_schema.to_string().chars().count()
            })
            .sum();
        let system: usize = self.system_blocks.iter().map(|b| b.text.chars().count()).sum();
        let messages: usize = self
            .messages
            .iter()
            .flat_map(|m| m.blocks.iter())
            .map(|block| match block {
                ContentBlock::Text { text } => text.chars().count(),
                ContentBlock::Reasoning(blob) => blob.payload.chars().count(),
                ContentBlock::ToolUse(call) => {
                    call.id.chars().count()
                        + call.name.chars().count()
                        + call.arguments.to_string().chars().count()
                }
                ContentBlock::ToolResult(tr) => {
                    tr.tool_call_id.chars().count() + tr.content.chars().count()
                }
                ContentBlock::Image(_) => 0,
            })
            .sum();
        tools + system + messages
    }

    /// The texts of tier 0 (the system blocks) followed by those of the leading system-role
    /// messages (tier 1): what an ordinary harness would put in its system text.
    pub fn system_texts(&self) -> impl Iterator<Item = &str> {
        let tier0 = self.system_blocks.iter().map(|b| b.text.as_str());
        let tier1 = self
            .messages
            .iter()
            .take_while(|m| m.role == MessageRole::System)
            .flat_map(|m| m.blocks.iter())
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            });
        tier0.chain(tier1)
    }

    /// Split this plan's estimated tokens into tools, tier 0, tier 1 and tier 2 (the latter in
    /// conversation and tool results) using `chars_per_token`, the same estimator the
    /// materializer used. Tier 1 is the run of system-role messages at the start of `messages`.
    pub fn breakdown(&self, chars_per_token: f64) -> PlanBreakdown {
        let cpt = sanitize_chars_per_token(chars_per_token);
        let mut out = PlanBreakdown {
            tools: self.tools.iter().map(|t| estimate_tool_tokens(t, cpt)).sum(),
            tier0: self
                .system_blocks
                .iter()
                .map(|b| estimate_tokens_str(&b.text, cpt))
                .sum(),
            ..PlanBreakdown::default()
        };
        let mut in_tier1 = true;
        for msg in &self.messages {
            if in_tier1 && msg.role == MessageRole::System {
                out.tier1 += estimate_message_tokens(msg, cpt);
                continue;
            }
            in_tier1 = false;
            for block in &msg.blocks {
                let single = WireMessage {
                    role: msg.role,
                    blocks: vec![block.clone()],
                    cache_breakpoint: None,
                };
                let tokens = estimate_message_tokens(&single, cpt);
                match block {
                    ContentBlock::ToolResult(_) | ContentBlock::Image(_) => out.tool_results += tokens,
                    _ => out.conversation += tokens,
                }
            }
        }
        out
    }
}

/// Alias matching architectural naming (`Resolve` / `Materializer`).
pub type Materializer = Resolve;

struct MaterializedCore {
    system_blocks: Vec<SystemBlock>,
    messages: Vec<WireMessage>,
    estimated_tokens: usize,
    manifest: String,
    tier1_msg_count: usize,
    bp1_active: bool,
    bp2_active: bool,
}

/// Cache-aware prompt materializer implementing Tier 0/1/2 layout and 3-trigger rebase policy.
#[derive(Debug, Clone, Default)]
pub struct Resolve {
    policy: CachePolicy,
}

impl Resolve {
    /// Construct a materializer governed by `policy`.
    pub fn new(policy: CachePolicy) -> Self {
        Self { policy }
    }

    /// Inspect the active [`CachePolicy`].
    pub fn policy(&self) -> &CachePolicy {
        &self.policy
    }

    /// Evaluate the 3-trigger rebase policy for `input` without mutating it.
    pub fn evaluate_rebase(&self, input: &MaterializeInput) -> RebaseTrigger {
        let cpt = sanitize_chars_per_token(input.chars_per_token);
        let core = self
            .build_materialized_core(input, cpt, false)
            .expect("non-strict wire projection cannot fail");
        self.evaluate_rebase_with_counts(input, core.estimated_tokens, cpt)
    }

    /// Project `input` into a cache-aware [`PromptPlan`].
    pub fn materialize(&self, input: &MaterializeInput) -> Result<PromptPlan> {
        let cpt = sanitize_chars_per_token(input.chars_per_token);
        let mut core = self.build_materialized_core(input, cpt, true)?;

        validate_wire_messages(&core.messages)?;

        let tier2_msg_count = core.messages.len() - core.tier1_msg_count;
        let bp3_message_index = if self.policy.supports_rolling_bp3 && tier2_msg_count >= 3 {
            let idx = core.messages.len() - 2;
            core.messages[idx].cache_breakpoint = Some(CacheBreakpoint::RollingTier2);
            Some(idx)
        } else {
            None
        };

        let effective_taint = compute_materialized_taint(
            &input.tier1_mounts,
            &input.tier2_exchanges,
            &core.messages[core.tier1_msg_count..],
        );

        let rebase_trigger = self.evaluate_rebase_with_counts(input, core.estimated_tokens, cpt);
        let tools = if input.target_model.provider == crate::schema::ProviderId::Local {
            input
                .frozen_tools
                .iter()
                .map(crate::schema::compact_tool_def)
                .collect()
        } else {
            input.frozen_tools.clone()
        };

        Ok(PromptPlan {
            tools,
            system_blocks: core.system_blocks,
            messages: core.messages,
            estimated_tokens: core.estimated_tokens,
            effective_taint,
            rebase_trigger,
            manifest: core.manifest,
            bp1_active: core.bp1_active,
            bp2_active: core.bp2_active,
            bp3_message_index,
        })
    }

    fn build_materialized_core(
        &self,
        input: &MaterializeInput,
        cpt: f64,
        strict_wire: bool,
    ) -> Result<MaterializedCore> {
        let tier0_text = render_tier0(&input.tier0_core);
        let tier0_tokens = estimate_tokens_str(&tier0_text, cpt);
        let bp1_active = self.policy.supports_explicit_breakpoints
            && !tier0_text.is_empty()
            && tier0_tokens >= self.policy.min_tier0_tokens;
        let system_blocks = if tier0_text.is_empty() {
            Vec::new()
        } else {
            vec![SystemBlock {
                text: tier0_text,
                cache_breakpoint: bp1_active.then_some(CacheBreakpoint::Tier0),
            }]
        };

        let mut messages = Vec::new();
        let preface = input.tier1_preface.as_deref().filter(|p| !p.is_empty());
        let has_tier1 = !input.tier1_mounts.is_empty() || preface.is_some();
        let tier1_text = match preface {
            Some(p) if input.tier1_mounts.is_empty() => p.to_string(),
            Some(p) => format!("{p}\n\n{}", render_tier1(&input.tier1_mounts)),
            None => render_tier1(&input.tier1_mounts),
        };
        let tier1_tokens = if has_tier1 {
            estimate_tokens_str(&tier1_text, cpt)
        } else {
            0
        };
        let bp2_active = self.policy.supports_explicit_breakpoints
            && has_tier1
            && tier1_tokens >= self.policy.min_tier1_tokens;

        if has_tier1 {
            messages.push(WireMessage {
                role: MessageRole::System,
                blocks: vec![ContentBlock::Text { text: tier1_text }],
                cache_breakpoint: bp2_active.then_some(CacheBreakpoint::Tier1),
            });
        }

        let mut wire_opts = WireOptions::new(input.target_model.clone());
        wire_opts.supports_vision = input.supports_vision;
        wire_opts.max_recent_image_exchanges = DEFAULT_RECENT_IMAGE_EXCHANGES;

        let tier2_msgs = if strict_wire {
            project_exchanges(&input.tier2_exchanges, &wire_opts)?
        } else {
            project_exchanges(&input.tier2_exchanges, &wire_opts).unwrap_or_default()
        };
        messages.extend(tier2_msgs);

        let manifest = render_manifest(&input.partial_gaps, &input.absent_gaps);
        append_epoch_tail_notices(&mut messages, &input.unmount_tombstones, &manifest);

        let tools_tokens: usize = if input.target_model.provider == crate::schema::ProviderId::Local {
            input
                .frozen_tools
                .iter()
                .map(|t| estimate_tool_tokens(&crate::schema::compact_tool_def(t), cpt))
                .sum()
        } else {
            input
                .frozen_tools
                .iter()
                .map(|t| estimate_tool_tokens(t, cpt))
                .sum()
        };
        let messages_tokens: usize = messages
            .iter()
            .map(|m| estimate_message_tokens(m, cpt))
            .sum();
        let estimated_tokens = tools_tokens + tier0_tokens + messages_tokens;

        Ok(MaterializedCore {
            system_blocks,
            messages,
            estimated_tokens,
            manifest,
            tier1_msg_count: usize::from(has_tier1),
            bp1_active,
            bp2_active,
        })
    }

    /// Recover from a provider `413` / `ContextOverflow` error by recalibrating `chars_per_token`,
    /// evicting oldest Tier 2 exchanges and unpinned non-essential Tier 1 entries down to fit
    /// `input.budget_tokens`, and marking a hard rebase.
    pub fn shrink_for_overflow(
        &self,
        input: &mut MaterializeInput,
        actual_tokens: usize,
        estimated_tokens: usize,
    ) -> Result<PromptPlan> {
        let old_cpt = sanitize_chars_per_token(input.chars_per_token);
        let raw_new_cpt = if actual_tokens > 0 && estimated_tokens > 0 {
            old_cpt * (estimated_tokens as f64 / actual_tokens as f64)
        } else if actual_tokens > 0 {
            MIN_CHARS_PER_TOKEN
        } else {
            old_cpt
        };
        let new_cpt = raw_new_cpt.clamp(MIN_CHARS_PER_TOKEN, MAX_CHARS_PER_TOKEN);
        input.chars_per_token = new_cpt;

        // If clamping at `MIN_CHARS_PER_TOKEN` capped the recalibration, preserve the residual
        // under-estimation factor when checking whether we still risk overflowing the provider.
        let clamp_residual_scale = if raw_new_cpt > 0.0 && new_cpt > raw_new_cpt {
            new_cpt / raw_new_cpt
        } else {
            1.0
        };

        let mut plan = self.materialize(input)?;
        let adjusted_need = |tokens: usize| -> usize {
            ((tokens as f64) * clamp_residual_scale).ceil() as usize
        };

        // 1. Drop oldest Tier 2 exchanges (preserving the newest exchange when possible).
        while adjusted_need(plan.estimated_tokens) > input.budget_tokens
            && input.tier2_exchanges.len() > 1
        {
            input.tier2_exchanges.remove(0);
            plan = self.materialize(input)?;
        }

        // 2. Hard rebase clears epoch-immutable Tier 2 tombstones and Tier 1 waste accounting.
        if adjusted_need(plan.estimated_tokens) > input.budget_tokens
            && (!input.unmount_tombstones.is_empty() || input.tier1_stale_tokens > 0)
        {
            input.unmount_tombstones.clear();
            input.tier1_stale_tokens = 0;
            plan = self.materialize(input)?;
        }

        // 3. Drop unpinned non-essential Tier 1 entries, then unpinned Tier 1 mounts.
        while adjusted_need(plan.estimated_tokens) > input.budget_tokens
            && drop_one_unpinned_tier1_entry(&mut input.tier1_mounts)
        {
            plan = self.materialize(input)?;
        }

        if adjusted_need(plan.estimated_tokens) > input.budget_tokens {
            return Err(CoreError::BudgetExceeded {
                needed: adjusted_need(plan.estimated_tokens),
                budget: input.budget_tokens,
            });
        }

        // Hard rebase clears stale waste and marks the plan with a hard trigger.
        input.tier1_stale_tokens = 0;
        if !plan.rebase_trigger.is_hard() {
            plan.rebase_trigger = RebaseTrigger::HardContextMargin;
        }
        Ok(plan)
    }

    fn evaluate_rebase_with_counts(
        &self,
        input: &MaterializeInput,
        estimated_tokens: usize,
        cpt: f64,
    ) -> RebaseTrigger {
        // 1. Immediate Hard triggers.
        if input.security_ejection_pending {
            return RebaseTrigger::HardSecurityEjection;
        }
        if (estimated_tokens as u128) * 100 > (input.budget_tokens as u128) * 85 {
            return RebaseTrigger::HardContextMargin;
        }
        if let Some((path, count)) = &input.max_single_file_diffs
            && *count > self.policy.max_file_diffs_before_rebase
        {
            return RebaseTrigger::HardFileDiffDrift {
                path: path.clone(),
                count: *count,
            };
        }

        // 2. Free triggers (already expired or explicitly reset).
        if input.wake_pending {
            return RebaseTrigger::FreeWake;
        }
        if input.clean_requested {
            return RebaseTrigger::FreeClean;
        }
        if input.focus_switched {
            return RebaseTrigger::FreeFocusSwitch;
        }
        if let Some(last_model) = &input.last_model
            && last_model != &input.target_model
        {
            return RebaseTrigger::FreeModelSwitch;
        }
        if let Some(last_turn_ms) = input.last_turn_ms
            && input.now_ms.saturating_sub(last_turn_ms) > self.policy.provider_ttl_ms
        {
            return RebaseTrigger::FreeTtlExpired;
        }

        // 3. Empirical hysteresis over Tier 1 stale/tombstoned waste.
        let mut active_tier1_tokens = 0usize;
        let mut stale_mount_tokens = 0usize;
        for mount in &input.tier1_mounts {
            let tokens = estimate_tokens_str(&render_mount(mount), cpt);
            active_tier1_tokens += tokens;
            if mount.stale {
                stale_mount_tokens += tokens;
            }
        }
        let total_stale = stale_mount_tokens + input.tier1_stale_tokens;
        let total_tier1_footprint = active_tier1_tokens + input.tier1_stale_tokens;
        if total_tier1_footprint > 0 {
            let stale_ratio = total_stale as f64 / total_tier1_footprint as f64;
            if stale_ratio >= self.policy.waste_rebase_ratio {
                return RebaseTrigger::HysteresisWaste { stale_ratio };
            }
        }

        // 4. Provider-price Ski-Rental optimal rebase over dead Tier 2 tokens.
        let dead_tier2 = estimate_dead_tier2_tokens(&input.tier2_exchanges, cpt);
        if dead_tier2 >= 2_048 {
            let pricing = crate::pricing::ModelPricing::for_model(&input.target_model);
            let cache_ratio = if pricing.input_per_mtok_usd > 0.0 {
                (pricing.cached_input_per_mtok_usd / pricing.input_per_mtok_usd).clamp(0.05, 1.0)
            } else {
                0.1
            };
            let live_tokens = estimated_tokens.saturating_sub(dead_tier2);
            if 6.0 * (dead_tier2 as f64) * cache_ratio
                > (live_tokens as f64) * (1.0 - cache_ratio)
            {
                return RebaseTrigger::Hysteresis {
                    stale_tokens: dead_tier2,
                    threshold_tokens: 2_048,
                };
            }
        }

        RebaseTrigger::None
    }
}

fn normalize_tier2_path(raw: &str) -> String {
    let trimmed = raw.trim().replace('\\', "/");
    let mut rel = trimmed.as_str();
    while let Some(rest) = rel.strip_prefix("./") {
        rel = rest;
    }
    rel.to_string()
}

fn collect_edit_targets(tool_name: &str, args: &serde_json::Value) -> Vec<String> {
    match tool_name {
        "fs_write" | "fs_edit_hashline" => args
            .get("path")
            .and_then(serde_json::Value::as_str)
            .map(normalize_tier2_path)
            .filter(|s| !s.is_empty())
            .into_iter()
            .collect(),
        "apply_patch" => {
            let cwd = args
                .get("cwd")
                .and_then(serde_json::Value::as_str)
                .map(normalize_tier2_path)
                .filter(|s| !s.is_empty() && s != ".");
            let mut paths = Vec::new();
            if let Some(patch) = args.get("patch").and_then(serde_json::Value::as_str) {
                for line in patch.lines() {
                    if let Some(rest) = line.strip_prefix("+++ ") {
                        let raw = rest.split('\t').next().unwrap_or(rest).trim();
                        let unquoted = raw.trim_matches('"');
                        if unquoted.is_empty() || unquoted == "/dev/null" {
                            continue;
                        }
                        let stripped = unquoted.strip_prefix("b/").unwrap_or(unquoted);
                        let norm = normalize_tier2_path(stripped);
                        if norm.is_empty() {
                            continue;
                        }
                        if let Some(prefix) = &cwd {
                            paths.push(format!("{}/{}", prefix.trim_end_matches('/'), norm));
                        } else {
                            paths.push(norm);
                        }
                    }
                }
            }
            paths
        }
        _ => Vec::new(),
    }
}

fn estimate_dead_tier2_tokens(exchanges: &[StreamExchange], cpt: f64) -> usize {
    let mut edited_paths: HashSet<String> = HashSet::new();
    let mut dead_tokens = 0usize;
    let total = exchanges.len();

    for (ex_idx, ex) in exchanges.iter().enumerate().rev() {
        let is_newest_exchange = ex_idx + 1 == total;
        for step in ex.steps.iter().rev() {
            let calls: Vec<&crate::schema::ToolCall> = step
                .blocks
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolUse(call) => Some(call),
                    _ => None,
                })
                .collect();

            for call in calls.into_iter().rev() {
                let Some(tr) = step
                    .tool_results
                    .iter()
                    .find(|tr| tr.tool_call_id == call.id)
                else {
                    continue;
                };
                if tr.is_error {
                    continue;
                }

                if call.name == "fs_read"
                    && !tr.content.starts_with("[superseded_read")
                    && !tr.content.starts_with("[unchanged_residual]")
                    && let Some(raw_path) =
                        call.arguments.get("path").and_then(serde_json::Value::as_str)
                {
                    let norm = normalize_tier2_path(raw_path);
                    if !norm.is_empty() && edited_paths.contains(&norm) {
                        dead_tokens += estimate_tokens_str(&tr.content, cpt);
                    }
                } else if call.name == "bash"
                    && !is_newest_exchange
                    && tr.content.starts_with("[exit_code: 0]")
                    && tr.content.len() > 200
                    && !tr.content.starts_with("[exit_code: 0] [archived")
                {
                    dead_tokens += estimate_tokens_str(&tr.content, cpt);
                }

                for path in collect_edit_targets(&call.name, &call.arguments) {
                    edited_paths.insert(path);
                }
            }
        }
    }

    dead_tokens
}

fn sanitize_chars_per_token(cpt: f64) -> f64 {
    if cpt.is_finite() && cpt > 0.0 {
        cpt.clamp(MIN_CHARS_PER_TOKEN, MAX_CHARS_PER_TOKEN)
    } else {
        4.0
    }
}

fn ceil_tokens(chars: usize, chars_per_token: f64) -> usize {
    if chars == 0 {
        0
    } else {
        ((chars as f64) / chars_per_token).ceil() as usize
    }
}

fn estimate_tokens_str(text: &str, chars_per_token: f64) -> usize {
    ceil_tokens(text.chars().count(), chars_per_token)
}

fn estimate_image_tokens(img: &ImageAttachment) -> usize {
    if img.width == 0 || img.height == 0 {
        return 85;
    }
    let area = (img.width as usize).saturating_mul(img.height as usize);
    (area / 750).clamp(85, 1600)
}

fn estimate_tool_tokens(tool: &ToolDef, chars_per_token: f64) -> usize {
    let schema_str = tool.input_schema.to_string();
    let total_chars = tool.name.chars().count()
        + tool.description.chars().count()
        + schema_str.chars().count();
    ceil_tokens(total_chars, chars_per_token)
}

fn estimate_message_tokens(msg: &WireMessage, chars_per_token: f64) -> usize {
    msg.blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text } => estimate_tokens_str(text, chars_per_token),
            ContentBlock::Reasoning(blob) => estimate_tokens_str(&blob.payload, chars_per_token),
            ContentBlock::ToolUse(call) => {
                let args = call.arguments.to_string();
                let chars = call.id.chars().count()
                    + call.name.chars().count()
                    + args.chars().count();
                ceil_tokens(chars, chars_per_token)
            }
            ContentBlock::ToolResult(tr) => {
                let chars = tr.tool_call_id.chars().count() + tr.content.chars().count();
                ceil_tokens(chars, chars_per_token)
            }
            ContentBlock::Image(img) => estimate_image_tokens(img),
        })
        .sum()
}

fn render_tier0(core: &[(String, String)]) -> String {
    let mut parts = Vec::new();
    for (key, text) in core {
        if key.is_empty() && text.is_empty() {
            continue;
        }
        if key.is_empty() {
            parts.push(text.clone());
        } else {
            parts.push(format!("[{key}]\n{text}"));
        }
    }
    parts.join("\n\n")
}

fn render_mount(mount: &MountedShardView) -> String {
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

fn render_tier1(mounts: &[MountedShardView]) -> String {
    mounts
        .iter()
        .map(render_mount)
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn render_manifest(partial_gaps: &[String], absent_gaps: &[String]) -> String {
    if partial_gaps.is_empty() && absent_gaps.is_empty() {
        return String::new();
    }
    let mut lines = vec!["[manifest]".to_string()];
    if !partial_gaps.is_empty() {
        lines.push(format!("partial: {}", partial_gaps.join(", ")));
    }
    if !absent_gaps.is_empty() {
        lines.push(format!("absent: {}", absent_gaps.join(", ")));
    }
    lines.join("\n")
}

fn append_epoch_tail_notices(
    messages: &mut Vec<WireMessage>,
    unmount_tombstones: &[String],
    manifest: &str,
) {
    let mut extra_blocks = Vec::new();
    for tomb in unmount_tombstones {
        if !tomb.is_empty() {
            extra_blocks.push(ContentBlock::Text {
                text: format!("[unmount_tombstone] {tomb}"),
            });
        }
    }
    if !manifest.is_empty() {
        extra_blocks.push(ContentBlock::Text {
            text: manifest.to_string(),
        });
    }
    if extra_blocks.is_empty() {
        return;
    }

    match messages.last_mut() {
        Some(last) if last.role == MessageRole::User => {
            last.blocks.extend(extra_blocks);
        }
        _ => {
            messages.push(WireMessage::new(MessageRole::User, extra_blocks));
        }
    }
}

fn compute_materialized_taint(
    tier1_mounts: &[MountedShardView],
    tier2_exchanges: &[StreamExchange],
    tier2_messages: &[WireMessage],
) -> TaintLevel {
    let mut taint = TaintLevel::TrustedUser;
    for mount in tier1_mounts {
        taint = taint.join(mount.taint);
    }
    for exchange in tier2_exchanges {
        taint = taint.join(exchange.taint);
    }
    for msg in tier2_messages {
        for block in &msg.blocks {
            if let ContentBlock::ToolResult(tr) = block {
                taint = taint.join(tr.taint);
            }
        }
    }
    taint
}

fn drop_one_unpinned_tier1_entry(mounts: &mut Vec<MountedShardView>) -> bool {
    let Some(idx) = mounts.iter().position(|m| !m.pinned) else {
        return false;
    };
    if mounts[idx].entries.is_empty() {
        mounts.remove(idx);
        return true;
    }
    // Prefer dropping non-derived / bulky entries before summaries/maps/metadata.
    let non_essential_pos = mounts[idx]
        .entries
        .iter()
        .position(|e| !e.prop.is_derived() && e.prop != Prop::Meta);
    let drop_pos = non_essential_pos.unwrap_or(0);
    mounts[idx].entries.remove(drop_pos);
    if mounts[idx].entries.is_empty() {
        mounts.remove(idx);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{
        AssistantStep, InputSource, ProviderId, ShardEntry, ShardId, ToolCall, ToolResult,
        TurnOutcome,
    };

    fn sonnet() -> ModelId {
        ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-6")
    }

    #[test]
    fn plan_breakdown_splits_the_estimate_into_tools_tiers_and_tool_results() {
        let mut input = base_input();
        input.tier2_exchanges = vec![StreamExchange {
            node: None,
            seq: 1,
            source: InputSource::InteractiveUser,
            user_text: "u".repeat(400),
            pre_turn_context: None,
            images: Vec::new(),
            taint: TaintLevel::TrustedUser,
            steps: vec![AssistantStep {
                model: sonnet(),
                blocks: vec![ContentBlock::ToolUse(ToolCall {
                    id: "t1".into(),
                    name: "bash".into(),
                    arguments: serde_json::json!({"cmd": "ls"}),
                    malformed: None,
                    repaired: false,
                })],
                tool_results: vec![ToolResult {
                    tool_call_id: "t1".into(),
                    content: "o".repeat(4_000),
                    is_error: false,
                    taint: TaintLevel::LocalRepo,
                }],
                post_tool_notices: Vec::new(),
            }],
            outcome: TurnOutcome::Completed,
            timestamp_ms: 0,
        }];
        let plan = Resolve::default().materialize(&input).unwrap();
        let b = plan.breakdown(input.chars_per_token);
        assert_eq!(b.total(), plan.estimated_tokens);
        assert!(b.tools > 0 && b.tier0 >= 1_050 && b.tier1 >= 1_050);
        assert!(b.tool_results >= 1_000, "{b:?}");
        assert!(b.conversation >= 100 && b.conversation < b.tool_results);
        assert!(plan.char_count() > 4_000 + 4_200);
        assert!(plan.system_texts().count() >= 2);
    }

    fn base_input() -> MaterializeInput {
        MaterializeInput {
            tier1_preface: None,
            now_ms: 100_000,
            last_turn_ms: Some(90_000),
            target_model: sonnet(),
            last_model: Some(sonnet()),
            supports_vision: true,
            budget_tokens: 100_000,
            chars_per_token: 4.0,
            frozen_tools: vec![ToolDef {
                name: "bash".into(),
                description: "run cmd".into(),
                input_schema: serde_json::json!({"type": "object"}),
            }],
            tier0_core: vec![("identity".into(), "x".repeat(4_200))],
            tier1_mounts: vec![MountedShardView {
                mount_name: "repo".into(),
                shard: ShardId::Project("abc".into()),
                pinned_time: 5,
                pinned: false,
                taint: TaintLevel::LocalRepo,
                stale: false,
                entries: vec![ShardEntry {
                    key: "notes/arch".into(),
                    prop: Prop::Text,
                    content: "y".repeat(4_200),
                    blake3_hex: None,
                }],
            }],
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
        }
    }

    fn text_exchange(seq: u64, user: &str, assistant: Option<&str>, taint: TaintLevel) -> StreamExchange {
        let mut steps = Vec::new();
        if let Some(reply) = assistant {
            steps.push(AssistantStep {
                model: sonnet(),
                blocks: vec![ContentBlock::Text {
                    text: reply.to_string(),
                }],
                tool_results: Vec::new(),
                post_tool_notices: Vec::new(),
            });
        }
        StreamExchange {
            node: None,
            seq,
            source: InputSource::InteractiveUser,
            user_text: user.to_string(),
            pre_turn_context: None,
            images: Vec::new(),
            taint,
            steps,
            outcome: TurnOutcome::Completed,
            timestamp_ms: 90_000 + seq,
        }
    }

    #[test]
    fn three_trigger_rebase_evaluator_covers_hard_free_and_hysteresis() {
        let resolve = Resolve::default();

        // Baseline: no rebase
        let mut input = base_input();
        assert_eq!(resolve.evaluate_rebase(&input), RebaseTrigger::None);

        // Hysteresis waste below threshold -> None; above threshold (0.35) -> HysteresisWaste
        input.tier1_stale_tokens = 200; // ~200 / (1060 + 200) < 0.35
        assert_eq!(resolve.evaluate_rebase(&input), RebaseTrigger::None);
        input.tier1_stale_tokens = 800; // ~800 / (1060 + 800) > 0.35
        assert!(matches!(
            resolve.evaluate_rebase(&input),
            RebaseTrigger::HysteresisWaste { .. }
        ));
        input.tier1_stale_tokens = 0;

        // Free triggers
        input.last_turn_ms = Some(100_000);
        input.now_ms = 500_000; // > 300_000 TTL
        assert_eq!(resolve.evaluate_rebase(&input), RebaseTrigger::FreeTtlExpired);
        input.now_ms = 110_000;

        input.last_model = Some(ModelId::new(ProviderId::OpenAi, "gpt-5"));
        assert_eq!(resolve.evaluate_rebase(&input), RebaseTrigger::FreeModelSwitch);
        input.last_model = Some(sonnet());

        input.focus_switched = true;
        assert_eq!(resolve.evaluate_rebase(&input), RebaseTrigger::FreeFocusSwitch);
        input.focus_switched = false;

        input.clean_requested = true;
        assert_eq!(resolve.evaluate_rebase(&input), RebaseTrigger::FreeClean);
        input.clean_requested = false;

        input.wake_pending = true;
        assert_eq!(resolve.evaluate_rebase(&input), RebaseTrigger::FreeWake);
        input.wake_pending = false;

        // Hard triggers take precedence over free triggers
        input.wake_pending = true;
        input.max_single_file_diffs = Some(("src/lib.rs".into(), 6));
        assert_eq!(
            resolve.evaluate_rebase(&input),
            RebaseTrigger::HardFileDiffDrift {
                path: "src/lib.rs".into(),
                count: 6
            }
        );

        input.budget_tokens = 1000; // estimated > 85% of 1000
        assert_eq!(resolve.evaluate_rebase(&input), RebaseTrigger::HardContextMargin);

        input.security_ejection_pending = true;
        assert_eq!(
            resolve.evaluate_rebase(&input),
            RebaseTrigger::HardSecurityEjection
        );
    }

    #[test]
    fn bp1_and_bp2_gate_on_min_tokens_and_capability() {
        let resolve = Resolve::default();
        let mut input = base_input();

        // Below min_tier0_tokens (1024)
        input.tier0_core = vec![("identity".into(), "short".into())];
        let plan_small_t0 = resolve.materialize(&input).unwrap();
        assert!(!plan_small_t0.bp1_active);
        assert_eq!(plan_small_t0.system_blocks[0].cache_breakpoint, None);
        assert!(plan_small_t0.bp2_active);
        assert_eq!(
            plan_small_t0.messages[0].cache_breakpoint,
            Some(CacheBreakpoint::Tier1)
        );

        // Above min_tier0_tokens
        input.tier0_core = vec![("identity".into(), "x".repeat(4_200))];
        let plan_big_t0 = resolve.materialize(&input).unwrap();
        assert!(plan_big_t0.bp1_active);
        assert_eq!(
            plan_big_t0.system_blocks[0].cache_breakpoint,
            Some(CacheBreakpoint::Tier0)
        );

        // Disabled explicit breakpoints
        let no_bp_resolve = Resolve::new(CachePolicy {
            supports_explicit_breakpoints: false,
            ..CachePolicy::default()
        });
        let plan_no_bp = no_bp_resolve.materialize(&input).unwrap();
        assert!(!plan_no_bp.bp1_active);
        assert!(!plan_no_bp.bp2_active);
        assert_eq!(plan_no_bp.system_blocks[0].cache_breakpoint, None);
        assert_eq!(plan_no_bp.messages[0].cache_breakpoint, None);
    }

    #[test]
    fn rolling_bp3_and_epoch_prefix_stability_across_turns() {
        let resolve = Resolve::default();
        let mut input = base_input();

        // Turn 1 in progress: [Tier1, U1] -> only 1 Tier 2 msg (<3), no BP 3
        input
            .tier2_exchanges
            .push(text_exchange(1, "hello", None, TaintLevel::TrustedUser));
        let p1 = resolve.materialize(&input).unwrap();
        assert_eq!(p1.bp3_message_index, None);

        // Turn 2 starts: [Tier1, U1, A1, U2] -> 3 Tier 2 msgs -> BP 3 on index 2 (A1)
        input.tier2_exchanges[0] =
            text_exchange(1, "hello", Some("hi there"), TaintLevel::TrustedUser);
        input
            .tier2_exchanges
            .push(text_exchange(2, "next", None, TaintLevel::TrustedUser));
        let p2 = resolve.materialize(&input).unwrap();
        assert_eq!(p2.bp3_message_index, Some(2));
        assert_eq!(
            p2.messages[2].cache_breakpoint,
            Some(CacheBreakpoint::RollingTier2)
        );

        // Turn 3 starts: [Tier1, U1, A1, U2, A2, U3] -> BP 3 rolls to index 4 (A2)
        input.tier2_exchanges[1] =
            text_exchange(2, "next", Some("done"), TaintLevel::TrustedUser);
        input
            .tier2_exchanges
            .push(text_exchange(3, "third", None, TaintLevel::TrustedUser));
        let p3 = resolve.materialize(&input).unwrap();
        assert_eq!(p3.bp3_message_index, Some(4));
        assert_eq!(
            p3.messages[4].cache_breakpoint,
            Some(CacheBreakpoint::RollingTier2)
        );
        assert_eq!(p3.messages[2].cache_breakpoint, None);

        // Verify Tier 0, Tier 1, and Turn 1..=2 message payloads are byte-identical!
        assert_eq!(
            serde_json::to_vec(&p2.tools).unwrap(),
            serde_json::to_vec(&p3.tools).unwrap()
        );
        assert_eq!(
            serde_json::to_vec(&p2.system_blocks).unwrap(),
            serde_json::to_vec(&p3.system_blocks).unwrap()
        );
        assert_eq!(
            serde_json::to_vec(&p2.messages[0]).unwrap(),
            serde_json::to_vec(&p3.messages[0]).unwrap()
        );
        for (m2, m3) in p2.messages[1..=3].iter().zip(&p3.messages[1..=3]) {
            assert_eq!(m2.role, m3.role);
            assert_eq!(
                serde_json::to_vec(&m2.blocks).unwrap(),
                serde_json::to_vec(&m3.blocks).unwrap()
            );
        }
    }

    #[test]
    fn the_secret_index_lives_at_the_head_of_tier1_and_a_change_invalidates_only_tier1_onwards() {
        let resolve = Resolve::default();
        let index = |text: &str| Some(format!("[secrets]\n- {text}"));

        let mut base = base_input();
        base.tier2_exchanges =
            vec![text_exchange(1, "hello", Some("hi"), TaintLevel::TrustedUser)];
        let without = resolve.materialize(&base).unwrap();

        // With an index: it is the head of the first (system-role) message, Tier 1; Tier 0 and
        // the tools are untouched.
        let mut a = base.clone();
        a.tier1_preface = index("GITHUB_TOKEN: gh");
        let pa = resolve.materialize(&a).unwrap();
        let ContentBlock::Text { text } = &pa.messages[0].blocks[0] else {
            panic!("tier 1 is a text message");
        };
        assert_eq!(pa.messages[0].role, MessageRole::System);
        assert!(text.starts_with("[secrets]\n- GITHUB_TOKEN: gh\n\n[mount:repo"), "{text}");
        assert_eq!(
            serde_json::to_vec(&pa.system_blocks).unwrap(),
            serde_json::to_vec(&without.system_blocks).unwrap(),
            "Tier 0 must not change"
        );
        assert_eq!(
            serde_json::to_vec(&pa.tools).unwrap(),
            serde_json::to_vec(&without.tools).unwrap()
        );

        // A turn without a change of the index keeps every earlier breakpoint byte-identical.
        let mut a2 = a.clone();
        a2.tier2_exchanges
            .push(text_exchange(2, "next", None, TaintLevel::TrustedUser));
        let pa2 = resolve.materialize(&a2).unwrap();
        assert_eq!(
            serde_json::to_vec(&pa.system_blocks).unwrap(),
            serde_json::to_vec(&pa2.system_blocks).unwrap()
        );
        assert_eq!(
            serde_json::to_vec(&pa.messages[0]).unwrap(),
            serde_json::to_vec(&pa2.messages[0]).unwrap(),
            "Tier 1 (with its breakpoint) must not change"
        );

        // A change of the index changes Tier 1 only (and so what follows it), not Tier 0.
        let mut b = a.clone();
        b.tier1_preface = index("GITHUB_TOKEN: gh\n- NPM_TOKEN: npm");
        let pb = resolve.materialize(&b).unwrap();
        assert_ne!(
            serde_json::to_vec(&pa.messages[0]).unwrap(),
            serde_json::to_vec(&pb.messages[0]).unwrap()
        );
        assert_eq!(
            serde_json::to_vec(&pa.system_blocks).unwrap(),
            serde_json::to_vec(&pb.system_blocks).unwrap()
        );

        // No index, no text: the prompt is what it was before.
        assert_eq!(
            serde_json::to_vec(&without.messages).unwrap(),
            serde_json::to_vec(&resolve.materialize(&base).unwrap().messages).unwrap()
        );
        // An index alone (no mounts) still makes a Tier 1 message.
        let mut only = base.clone();
        only.tier1_mounts.clear();
        only.tier1_preface = index("X: y");
        let po = resolve.materialize(&only).unwrap();
        assert_eq!(po.messages[0].role, MessageRole::System);
    }

    #[test]
    fn effective_taint_is_scoped_strictly_to_materialized_tier1_and_tier2() {
        let resolve = Resolve::default();
        let mut input = base_input();
        input.tier1_mounts[0].taint = TaintLevel::TrustedUser;
        input.tier2_exchanges.push(StreamExchange {
            node: None,
            seq: 1,
            source: InputSource::InteractiveUser,
            user_text: "fetch web".into(),
            pre_turn_context: None,
            images: Vec::new(),
            taint: TaintLevel::TrustedUser,
            steps: vec![AssistantStep {
                model: sonnet(),
                blocks: vec![ContentBlock::ToolUse(ToolCall {
                    id: "t1".into(),
                    name: "fetch".into(),
                    arguments: serde_json::json!({}),
                    malformed: None,
                    repaired: false,
                })],
                tool_results: vec![ToolResult {
                    tool_call_id: "t1".into(),
                    content: "untrusted body".into(),
                    is_error: false,
                    taint: TaintLevel::UntrustedExternal,
                }],
                post_tool_notices: Vec::new(),
            }],
            outcome: TurnOutcome::Completed,
            timestamp_ms: 91_000,
        });

        let p_tainted = resolve.materialize(&input).unwrap();
        assert_eq!(p_tainted.effective_taint, TaintLevel::UntrustedExternal);

        // Simulate `/clean` ejecting tainted Tier 2 exchange while History still has it elsewhere.
        input.tier2_exchanges.clear();
        let p_clean = resolve.materialize(&input).unwrap();
        assert_eq!(p_clean.effective_taint, TaintLevel::TrustedUser);
    }

    #[test]
    fn reactive_413_shrink_recalibrates_and_preserves_pinned_tier1() {
        let resolve = Resolve::default();
        let mut input = base_input();
        input.tier0_core = vec![("identity".into(), "id".into())];
        input.tier1_mounts = vec![
            MountedShardView {
                mount_name: "pinned_spec".into(),
                shard: ShardId::Topic("core".into()),
                pinned_time: 1,
                pinned: true,
                taint: TaintLevel::TrustedUser,
                stale: false,
                entries: vec![ShardEntry {
                    key: "brief".into(),
                    prop: Prop::Summary,
                    content: "keep me".into(),
                    blake3_hex: None,
                }],
            },
            MountedShardView {
                mount_name: "bulky_unpinned".into(),
                shard: ShardId::Project("repo".into()),
                pinned_time: 2,
                pinned: false,
                taint: TaintLevel::LocalRepo,
                stale: false,
                entries: vec![ShardEntry {
                    key: "raw/log".into(),
                    prop: Prop::Raw,
                    content: "z".repeat(4_000),
                    blake3_hex: None,
                }],
            },
        ];
        input.tier2_exchanges = vec![
            text_exchange(1, &"old ".repeat(500), Some("ok"), TaintLevel::TrustedUser),
            text_exchange(2, "current prompt", None, TaintLevel::TrustedUser),
        ];

        let initial = resolve.materialize(&input).unwrap();
        // Set tight budget that forces recalibration + shrinking of oldest Tier 2 & unpinned Tier 1.
        input.budget_tokens = 250;
        let actual_tokens = initial.estimated_tokens * 2; // provider reports 2x token density

        let recovered = resolve
            .shrink_for_overflow(&mut input, actual_tokens, initial.estimated_tokens)
            .unwrap();

        assert!((input.chars_per_token - 2.0).abs() < 1e-6);
        assert!(recovered.estimated_tokens <= input.budget_tokens);
        assert!(recovered.rebase_trigger.is_hard());
        assert_eq!(input.tier2_exchanges.len(), 1);
        assert_eq!(input.tier2_exchanges[0].seq, 2);
        // Pinned mount survives, bulky unpinned mount was evicted.
        assert_eq!(input.tier1_mounts.len(), 1);
        assert_eq!(input.tier1_mounts[0].mount_name, "pinned_spec");
    }

    #[test]
    fn manifest_tombstones_stale_mount_hysteresis_and_clamp_bounds() {
        let resolve = Resolve::default();
        let mut input = base_input();
        input.tier1_mounts[0].stale = true; // 100% of Tier 1 is stale
        input.unmount_tombstones = vec!["unmounted topic:old".into()];
        input.partial_gaps = vec!["src/big.rs (truncated)".into()];
        input.absent_gaps = vec!["docs/missing.md".into()];
        input.tier2_exchanges.push(text_exchange(
            1,
            "inspect",
            None,
            TaintLevel::TrustedUser,
        ));

        let plan = resolve.materialize(&input).unwrap();
        assert!(matches!(
            plan.rebase_trigger,
            RebaseTrigger::HysteresisWaste { stale_ratio } if stale_ratio >= 0.99
        ));
        assert!(plan.manifest.contains("partial: src/big.rs (truncated)"));
        assert!(plan.manifest.contains("absent: docs/missing.md"));
        let last_msg = plan.messages.last().unwrap();
        assert_eq!(last_msg.role, MessageRole::User);
        assert!(last_msg.blocks.iter().any(|b| matches!(
            b,
            ContentBlock::Text { text } if text.contains("[unmount_tombstone] unmounted topic:old")
        )));

        // Verify chars_per_token clamps safely to [1.5, 8.0] and BudgetExceeded fires when pinned content overflows.
        let mut tiny_budget = base_input();
        tiny_budget.tier1_mounts[0].pinned = true;
        tiny_budget.budget_tokens = 10;
        let err = resolve
            .shrink_for_overflow(&mut tiny_budget, 10_000, 1_000)
            .unwrap_err();
        assert!((tiny_budget.chars_per_token - 1.5).abs() < 1e-6);
        assert!(matches!(err, CoreError::BudgetExceeded { .. }));
    }

    fn tool_exchange(
        seq: u64,
        call_id: &str,
        tool_name: &str,
        arguments: serde_json::Value,
        result_content: String,
        is_error: bool,
    ) -> StreamExchange {
        StreamExchange {
            node: None,
            seq,
            source: InputSource::InteractiveUser,
            user_text: format!("step {seq}"),
            pre_turn_context: None,
            images: Vec::new(),
            taint: TaintLevel::LocalRepo,
            steps: vec![AssistantStep {
                model: sonnet(),
                blocks: vec![ContentBlock::ToolUse(ToolCall {
                    id: call_id.to_string(),
                    name: tool_name.to_string(),
                    arguments,
                    malformed: None,
                    repaired: false,
                })],
                tool_results: vec![ToolResult {
                    tool_call_id: call_id.to_string(),
                    content: result_content,
                    is_error,
                    taint: TaintLevel::LocalRepo,
                }],
                post_tool_notices: Vec::new(),
            }],
            outcome: TurnOutcome::Completed,
            timestamp_ms: 90_000 + seq,
        }
    }

    #[test]
    fn ski_rental_rebase_triggers_when_superseded_reads_exceed_breakeven() {
        let resolve = Resolve::default();
        let mut input = base_input();
        input.budget_tokens = 200_000;
        input.tier0_core = vec![("identity".into(), "x".repeat(400))];
        input.tier1_mounts = Vec::new();

        // Superseded `fs_read` of ~3,000 tokens (12,000 chars @ 4 chars/token) plus an older
        // passing `bash` log of ~1,000 tokens (4,000 chars), followed by an `apply_patch` edit.
        // Total dead Tier 2 ~= 4,000 tokens (>= 2,048), while live tokens are ~200.
        // On Anthropic Sonnet (cache_ratio = 0.10): 6 * 4000 * 0.10 = 2400 > 200 * 0.90 = 180.
        input.tier2_exchanges = vec![
            tool_exchange(
                1,
                "c1",
                "fs_read",
                serde_json::json!({ "path": "src/parser.rs" }),
                "a".repeat(12_000),
                false,
            ),
            tool_exchange(
                2,
                "c2",
                "bash",
                serde_json::json!({ "command": "cargo test" }),
                format!("[exit_code: 0]\n{}", "ok\n".repeat(1_330)),
                false,
            ),
            tool_exchange(
                3,
                "c3",
                "apply_patch",
                serde_json::json!({
                    "patch": "--- a/src/parser.rs\n+++ b/src/parser.rs\n@@ -1 +1 @@\n-old\n+new\n"
                }),
                "patched".to_string(),
                false,
            ),
        ];

        let trigger = resolve.evaluate_rebase(&input);
        assert!(
            matches!(
                trigger,
                RebaseTrigger::Hysteresis {
                    stale_tokens,
                    threshold_tokens: 2_048,
                } if stale_tokens >= 3_900
            ),
            "expected Hysteresis trigger, got {trigger:?}"
        );
        assert!(trigger.needs_rebase());
        assert!(!trigger.is_hard());
        assert!(!trigger.is_free());

        // When live prefix is much larger than dead Tier 2 (below Anthropic breakeven), do not rebase.
        input.tier0_core = vec![("identity".into(), "x".repeat(40_000))]; // ~10,000 live tokens
        assert_eq!(resolve.evaluate_rebase(&input), RebaseTrigger::None);

        // On OpenAI gpt-4o (cache_ratio = 0.50), the higher cached-input rate shifts breakeven lower:
        // 6 * 4000 * 0.50 = 12000 > 10000 * 0.50 = 5000 -> triggers rebase.
        input.target_model = ModelId::new(ProviderId::OpenAi, "gpt-4o");
        input.last_model = Some(input.target_model.clone());
        assert!(matches!(
            resolve.evaluate_rebase(&input),
            RebaseTrigger::Hysteresis {
                threshold_tokens: 2_048,
                ..
            }
        ));
    }

    #[test]
    fn local_provider_compacts_tool_schemas_deterministically() {
        let resolve = Resolve::default();
        let verbose_tool = crate::schema::ToolDef {
            name: "bash".into(),
            description: "Run a shell command in the workspace. Extra verbose guidance that wastes local context budget across every turn.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "required": ["command"],
                "properties": {
                    "command": { "type": "string", "description": "Shell command line to run in the sandboxed workspace." },
                    "cwd": { "type": "string", "description": "Optional working directory override." }
                }
            }),
        };
        let mut cloud_input = base_input();
        cloud_input.target_model = ModelId::new(ProviderId::Anthropic, "claude-sonnet-4");
        cloud_input.frozen_tools = vec![verbose_tool.clone()];
        let cloud_plan = resolve.materialize(&cloud_input).unwrap();

        let mut local_input = base_input();
        local_input.target_model = ModelId::new(ProviderId::Local, "qwen4");
        local_input.frozen_tools = vec![verbose_tool];
        let local_plan = resolve.materialize(&local_input).unwrap();
        let local_plan2 = resolve.materialize(&local_input).unwrap();

        assert_eq!(local_plan.tools, local_plan2.tools);
        let cloud_bytes = serde_json::to_string(&cloud_plan.tools).unwrap().len();
        let local_bytes = serde_json::to_string(&local_plan.tools).unwrap().len();
        assert!(local_bytes < cloud_bytes, "{local_bytes} should be < {cloud_bytes}");
        assert_eq!(local_plan.tools[0].input_schema["required"], serde_json::json!(["command"]));
        assert!(cloud_plan.tools[0].description.contains("Extra verbose"));
    }
}
