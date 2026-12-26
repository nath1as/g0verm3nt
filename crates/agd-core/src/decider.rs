//! 3-tier non-generating `TurnDecider` for routing, Bank-1 tool activation, and shard mounting.
//!
//! - Tier 1 (`StaticDecider`): zero-token deterministic feature extraction over the prompt and
//!   recall candidates.
//! - Tier 2 (`Tier2ClassifierPrompt`): constrained single-line JSON classifier prompt & tolerant
//!   parser for ambiguous prompts (`needs_tier2_probe == true`).
//! - Tier 3 (`EpistemologicalGate`): invariant safety & expected-loss gating (untrusted taint
//!   isolation, subagent spawn crossover threshold, and low-confidence fallback).

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::schema::TaintLevel;

/// Model capability tier selected for executing a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelTierChoice {
    Fast,
    Standard,
    Deep,
}

/// Execution strategy selected for a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStrategy {
    DirectInline,
    BatchEditVerify,
    DelegateExplore,
    DelegateSwarm,
}

/// Which decider tier produced the final routing decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeciderTier {
    StaticTier1,
    EmpiricalModelTier2,
    EpistemologicalGateTier3,
}

/// Snapshot of turn features supplied to the 3-tier `TurnDecider`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeciderInput {
    pub user_text: String,
    pub effective_taint: TaintLevel,
    pub mounted_shards: Vec<String>,
    /// Candidate shards as `(shard_slug, score_bps)` where `score_bps` is in `0..=10_000`.
    pub recall_candidates: Vec<(String, u16)>,
    pub estimated_context_tokens: usize,
}

/// Concrete routing, mount, and Bank-1 activation plan for a turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingDecision {
    pub model_tier: ModelTierChoice,
    pub strategy: ExecutionStrategy,
    pub mount_shards: Vec<String>,
    pub activate_bank1_tools: Vec<String>,
    /// Confidence in basis points (`0..=10_000`).
    pub confidence_bps: u16,
    pub decided_by: DeciderTier,
    pub needs_tier2_probe: bool,
    pub rationale: String,
}

/// Tier 1 zero-token deterministic feature decider.
pub struct StaticDecider;

impl StaticDecider {
    /// Evaluate `input` deterministically without any model call.
    pub fn evaluate(input: &DeciderInput) -> RoutingDecision {
        let trimmed = input.user_text.trim();
        let lower = trimmed.to_ascii_lowercase();

        let activate_bank1_tools = detect_bank1_tools(&lower);
        let mount_shards = select_mount_candidates(input);
        let file_refs = extract_distinct_file_refs(trimmed);

        let has_swarm = contains_word(&lower, "swarm") || lower.contains("parallel workers");
        let has_explore_kw = lower.contains("architecture")
            || lower.contains("across all crates")
            || lower.contains("audit entire")
            || lower.contains("entire codebase")
            || lower.contains("whole codebase");
        let has_deep_kw = contains_word(&lower, "deep")
            || contains_word(&lower, "prove")
            || contains_word(&lower, "redesign")
            || lower.contains("security audit")
            || lower.contains("root cause")
            || lower.contains("race condition")
            || contains_word(&lower, "deadlock")
            || contains_word(&lower, "diagnose");
        let has_refactor_kw = contains_word(&lower, "refactor")
            || contains_word(&lower, "refactoring")
            || contains_word(&lower, "restructure")
            || lower.contains("multi-file")
            || lower.contains("across multiple files")
            || lower.contains("across files")
            || lower.contains("across modules")
            || lower.contains("across crates");
        let has_bugfix_kw = contains_word(&lower, "fix")
            || contains_word(&lower, "bugfix")
            || contains_word(&lower, "test")
            || contains_word(&lower, "tests")
            || contains_word(&lower, "bug")
            || contains_word(&lower, "bugs")
            || contains_word(&lower, "failing")
            || contains_word(&lower, "clippy")
            || lower.contains("test-run");
        let is_clear_readonly_lookup = is_readonly_lookup_prompt(&lower)
            && file_refs.len() <= 1
            && trimmed.chars().count() < 240;
        let large_or_cross_crate = file_refs.len() > 2
            || lower.contains("across crates")
            || lower.contains("across modules")
            || lower.contains("multi-file")
            || spans_multiple_crates(&file_refs);

        let features = crate::aessence_engine::RouteFeatures {
            prompt_len: trimmed.chars().count() as i64,
            file_refs: file_refs.len() as i64,
            is_untrusted: input.effective_taint == TaintLevel::UntrustedExternal,
            explicit_delegation: contains_word(&lower, "subagent")
                || contains_word(&lower, "subagents")
                || contains_word(&lower, "swarm"),
            has_swarm,
            has_explore: has_explore_kw,
            has_deep: has_deep_kw,
            has_refactor: has_refactor_kw,
            has_bugfix: has_bugfix_kw,
            large_or_cross_crate,
            readonly_lookup: is_clear_readonly_lookup,
            confidence_bps: 0,
        };

        let aesp = crate::aessence_engine::default_route_program()
            .eval_static(&features)
            .expect("built-in .aesp route program must evaluate");

        let model_tier = match aesp.tier.as_str() {
            "deep" => ModelTierChoice::Deep,
            "fast" => ModelTierChoice::Fast,
            _ => ModelTierChoice::Standard,
        };
        let (strategy, confidence_bps, needs_tier2_probe, mut rationale) = match aesp.strategy.as_str() {
            "swarm" => (
                ExecutionStrategy::DelegateSwarm,
                aesp.confidence_bps,
                aesp.needs_probe,
                "explicit swarm request".to_string(),
            ),
            "explore" if file_refs.len() >= 4 || has_explore_kw => (
                ExecutionStrategy::DelegateExplore,
                aesp.confidence_bps,
                aesp.needs_probe,
                format!(
                    "broad codebase scope ({} file refs, explore_kw={has_explore_kw})",
                    file_refs.len()
                ),
            ),
            "explore" => (
                ExecutionStrategy::DelegateExplore,
                aesp.confidence_bps,
                aesp.needs_probe,
                "deep reasoning / design / audit keyword detected".to_string(),
            ),
            "batch" if has_deep_kw => (
                ExecutionStrategy::BatchEditVerify,
                aesp.confidence_bps,
                aesp.needs_probe,
                "deep reasoning / design / audit keyword detected".to_string(),
            ),
            "batch" if has_refactor_kw => (
                ExecutionStrategy::BatchEditVerify,
                aesp.confidence_bps,
                aesp.needs_probe,
                format!("refactor / multi-file change ({} file refs)", file_refs.len()),
            ),
            "batch" if has_bugfix_kw => (
                ExecutionStrategy::BatchEditVerify,
                aesp.confidence_bps,
                aesp.needs_probe,
                format!("targeted bugfix/test-fix ({} file refs)", file_refs.len()),
            ),
            "inline" if trimmed.chars().count() < 120 && file_refs.len() <= 1 => (
                ExecutionStrategy::DirectInline,
                aesp.confidence_bps,
                aesp.needs_probe,
                "short direct greeting/status/recall".to_string(),
            ),
            "inline" => (
                ExecutionStrategy::DirectInline,
                aesp.confidence_bps,
                aesp.needs_probe,
                "clear read-only/lookup request".to_string(),
            ),
            _ => (
                ExecutionStrategy::BatchEditVerify,
                aesp.confidence_bps,
                aesp.needs_probe,
                "ambiguous medium/long prompt requires tier2 probe".to_string(),
            ),
        };
        if aesp.clash {
            rationale.push_str("; aessence routing clash detected");
        }

        RoutingDecision {
            model_tier,
            strategy,
            mount_shards,
            activate_bank1_tools,
            confidence_bps,
            decided_by: DeciderTier::StaticTier1,
            needs_tier2_probe,
            rationale,
        }
    }

    /// Evaluate `input` using a custom compiled `.aesp` [`crate::aessence_engine::AespRouteProgram`].
    pub fn evaluate_with_aesp(
        input: &DeciderInput,
        program: &crate::aessence_engine::AespRouteProgram,
    ) -> std::result::Result<RoutingDecision, String> {
        let trimmed = input.user_text.trim();
        let lower = trimmed.to_ascii_lowercase();
        let file_refs = extract_distinct_file_refs(trimmed);
        let features = crate::aessence_engine::RouteFeatures {
            prompt_len: trimmed.chars().count() as i64,
            file_refs: file_refs.len() as i64,
            is_untrusted: input.effective_taint == TaintLevel::UntrustedExternal,
            explicit_delegation: contains_word(&lower, "subagent")
                || contains_word(&lower, "subagents")
                || contains_word(&lower, "swarm"),
            has_swarm: contains_word(&lower, "swarm") || lower.contains("parallel workers"),
            has_explore: lower.contains("architecture")
                || lower.contains("across all crates")
                || lower.contains("audit entire")
                || lower.contains("entire codebase")
                || lower.contains("whole codebase"),
            has_deep: contains_word(&lower, "deep")
                || contains_word(&lower, "prove")
                || contains_word(&lower, "redesign")
                || lower.contains("security audit")
                || lower.contains("root cause")
                || lower.contains("race condition")
                || contains_word(&lower, "deadlock")
                || contains_word(&lower, "diagnose"),
            has_refactor: contains_word(&lower, "refactor")
                || contains_word(&lower, "refactoring")
                || contains_word(&lower, "restructure")
                || lower.contains("multi-file")
                || lower.contains("across multiple files")
                || lower.contains("across files")
                || lower.contains("across modules")
                || lower.contains("across crates"),
            has_bugfix: contains_word(&lower, "fix")
                || contains_word(&lower, "bugfix")
                || contains_word(&lower, "test")
                || contains_word(&lower, "tests")
                || contains_word(&lower, "bug")
                || contains_word(&lower, "bugs")
                || contains_word(&lower, "failing")
                || contains_word(&lower, "clippy")
                || lower.contains("test-run"),
            large_or_cross_crate: file_refs.len() > 2
                || lower.contains("across crates")
                || lower.contains("across modules")
                || lower.contains("multi-file")
                || spans_multiple_crates(&file_refs),
            readonly_lookup: is_readonly_lookup_prompt(&lower)
                && file_refs.len() <= 1
                && trimmed.chars().count() < 240,
            confidence_bps: 0,
        };
        let aesp = program.eval_static(&features)?;
        let model_tier = match aesp.tier.as_str() {
            "deep" => ModelTierChoice::Deep,
            "fast" => ModelTierChoice::Fast,
            _ => ModelTierChoice::Standard,
        };
        let strategy = match aesp.strategy.as_str() {
            "swarm" => ExecutionStrategy::DelegateSwarm,
            "explore" => ExecutionStrategy::DelegateExplore,
            "inline" => ExecutionStrategy::DirectInline,
            _ => ExecutionStrategy::BatchEditVerify,
        };
        let rationale = if aesp.clash {
            "custom .aesp route; clash detected".to_string()
        } else {
            "custom .aesp route".to_string()
        };
        Ok(RoutingDecision {
            model_tier,
            strategy,
            mount_shards: select_mount_candidates(input),
            activate_bank1_tools: detect_bank1_tools(&lower),
            confidence_bps: aesp.confidence_bps,
            decided_by: DeciderTier::StaticTier1,
            needs_tier2_probe: aesp.needs_probe,
            rationale,
        })
    }
}

/// Tier 2 non-generating constrained classifier prompt builder and parser.
pub struct Tier2ClassifierPrompt;

#[derive(Deserialize)]
struct Tier2RawJson {
    tier: String,
    strategy: String,
    #[serde(default)]
    mounts: Vec<String>,
    #[serde(default)]
    tools: Vec<String>,
    conf: Option<u16>,
    rationale: Option<String>,
}

impl Tier2ClassifierPrompt {
    /// Build `(system_prompt, user_payload)` for a constrained `max_tokens = 64, temperature = 0.0`
    /// classifier call that emits ONLY a single compact JSON object.
    pub fn build_classifier_prompt(input: &DeciderInput) -> (String, String) {
        let system_prompt = concat!(
            "You are a non-generating turn routing classifier. ",
            "Output ONLY one compact single-line JSON object and no prose or markdown fences:\n",
            "{\"tier\":\"fast|standard|deep\",\"strategy\":\"inline|batch|explore|swarm\",",
            "\"mounts\":[],\"tools\":[],\"conf\":8500}\n",
            "Rules:\n",
            "- tier: fast (routine coding, function implementation, test/log debugging, or 1-3 file changes — escalation covers hard failures), standard (large multi-module work), deep (architecture/proofs/security audit)\n",
            "- strategy: inline (direct answer), batch (edit+verify), explore (broad read/audit), swarm (explicit multi-worker)\n",
            "- mounts: up to 2 unmounted non-external shard slugs from recall_candidates with high relevance\n",
            "- tools: subset of [\"preview_edit\",\"swarm_run\",\"intention_set\",\"intention_list\",\"intention_cancel\"]\n",
            "- conf: integer confidence in 0..=10000"
        )
        .to_string();

        let user_payload = serde_json::json!({
            "user_text": input.user_text,
            "effective_taint": input.effective_taint,
            "mounted_shards": input.mounted_shards,
            "recall_candidates": input.recall_candidates,
            "estimated_context_tokens": input.estimated_context_tokens,
        })
        .to_string();

        (system_prompt, user_payload)
    }

    /// Tolerantly parse the Tier 2 single-line JSON response (stripping optional code fences and
    /// surrounding whitespace) into a [`RoutingDecision`]. Returns `None` if malformed.
    pub fn parse_tier2_choice(raw: &str, fallback: &RoutingDecision) -> Option<RoutingDecision> {
        let cleaned = strip_code_fences(raw);
        if cleaned.is_empty() {
            return None;
        }

        let parsed: Tier2RawJson = serde_json::from_str(cleaned).ok()?;
        let model_tier = match parsed.tier.trim().to_ascii_lowercase().as_str() {
            "fast" => ModelTierChoice::Fast,
            "standard" => ModelTierChoice::Standard,
            "deep" => ModelTierChoice::Deep,
            _ => return None,
        };
        let strategy = match parsed.strategy.trim().to_ascii_lowercase().as_str() {
            "inline" | "direct_inline" => ExecutionStrategy::DirectInline,
            "batch" | "batch_edit_verify" => ExecutionStrategy::BatchEditVerify,
            "explore" | "delegate_explore" => ExecutionStrategy::DelegateExplore,
            "swarm" | "delegate_swarm" => ExecutionStrategy::DelegateSwarm,
            _ => return None,
        };

        let mut mount_shards = Vec::new();
        for slug in parsed.mounts {
            let s = slug.trim();
            if !s.is_empty()
                && !s.starts_with("external:")
                && !mount_shards.iter().any(|existing| existing == s)
            {
                mount_shards.push(s.to_string());
            }
        }

        let mut activate_bank1_tools = Vec::new();
        for tool in parsed.tools {
            let t = tool.trim();
            if !t.is_empty() && !activate_bank1_tools.iter().any(|existing| existing == t) {
                activate_bank1_tools.push(t.to_string());
            }
        }

        let confidence_bps = parsed.conf.unwrap_or(fallback.confidence_bps).min(10_000);
        let rationale = parsed
            .rationale
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| "tier2 empirical classifier".to_string());

        Some(RoutingDecision {
            model_tier,
            strategy,
            mount_shards,
            activate_bank1_tools,
            confidence_bps,
            decided_by: DeciderTier::EmpiricalModelTier2,
            needs_tier2_probe: false,
            rationale,
        })
    }
}

/// Tier 3 epistemological, taint-safety, and expected-loss crossover gate.
pub struct EpistemologicalGate;

impl EpistemologicalGate {
    /// Enforce safety invariants, subagent crossover bounds, and low-confidence fallback on a
    /// candidate decision from Tier 1 or Tier 2.
    pub fn apply(input: &DeciderInput, mut candidate: RoutingDecision) -> RoutingDecision {
        let mut gate_notes: Vec<&'static str> = Vec::new();
        let lower = input.user_text.to_ascii_lowercase();
        let file_refs = extract_distinct_file_refs(&input.user_text);
        let explicit_delegation = contains_word(&lower, "subagent")
            || contains_word(&lower, "subagents")
            || contains_word(&lower, "swarm");
        let gate_flags = crate::aessence_engine::default_route_program()
            .eval_gate(&crate::aessence_engine::RouteFeatures {
                is_untrusted: input.effective_taint == TaintLevel::UntrustedExternal,
                file_refs: file_refs.len() as i64,
                explicit_delegation,
                confidence_bps: candidate.confidence_bps as i64,
                ..Default::default()
            })
            .expect("built-in .aesp gate must evaluate");

        // 1. Taint safety invariant for untrusted external inputs.
        if gate_flags.strip_taint {
            let before_tools = candidate.activate_bank1_tools.len();
            candidate.activate_bank1_tools.retain(|tool| {
                !matches!(
                    tool.as_str(),
                    "swarm_run" | "intention_set" | "intention_cancel"
                )
            });
            if candidate.activate_bank1_tools.len() != before_tools {
                gate_notes.push("taint gate stripped restricted bank1 tools");
            }
            if !candidate.mount_shards.is_empty() {
                candidate.mount_shards.clear();
                gate_notes.push("taint gate cleared mount_shards");
            }
            if candidate.strategy == ExecutionStrategy::DelegateSwarm {
                candidate.strategy = ExecutionStrategy::DirectInline;
                gate_notes.push("taint gate downgraded swarm to inline");
            }
        }

        // 2. Expected-loss subagent crossover gate: 1-2 explicit files without explicit
        //    `subagent` / `swarm` mention should run directly via BatchEditVerify.
        if matches!(
            candidate.strategy,
            ExecutionStrategy::DelegateExplore | ExecutionStrategy::DelegateSwarm
        ) && gate_flags.crossover_batch
        {
            candidate.strategy = ExecutionStrategy::BatchEditVerify;
            gate_notes.push("crossover gate overrode delegation for 1-2 files");
        }

        // 3. Low-confidence / OOD fallback.
        if gate_flags.low_conf_fallback {
            candidate.model_tier = ModelTierChoice::Standard;
            candidate.strategy = ExecutionStrategy::BatchEditVerify;
            gate_notes.push("low-confidence fallback to standard batch");
        }

        if !gate_notes.is_empty() {
            candidate.decided_by = DeciderTier::EpistemologicalGateTier3;
            let joined = gate_notes.join("; ");
            if candidate.rationale.is_empty() {
                candidate.rationale = joined;
            } else {
                candidate.rationale = format!("{}; {joined}", candidate.rationale);
            }
        }

        candidate
    }
}

/// The per-turn routing decision as an apperception [`Question`](crate::apperception::Question)
/// of kind `route`: the three tiers of this module under the common interface. Tier 1 is the
/// rules, tier 2 the responder (the router-model classifier call), tier 3 the gate applied to
/// whichever answer is taken. The closed answer set is a model tier, a strategy and a subset
/// of the Bank-1 tools; the cautious choice is the rules' own ambiguous answer (standard tier,
/// edit-and-verify), which the gate also enforces below [`ROUTE_SURE_BPS`].
#[derive(Debug, Clone)]
pub struct RouteQuestion {
    pub input: DeciderInput,
}

/// Rules' confidence (basis points) at which the routing decision needs no classifier. The
/// static decider answers either at 8 500 or more, or at 5 000 when it flags the prompt as
/// ambiguous; the gate's low-confidence floor is 5 500.
pub const ROUTE_SURE_BPS: u16 = 5_500;

impl crate::apperception::Question for RouteQuestion {
    type Choice = RoutingDecision;

    fn kind(&self) -> &'static str {
        crate::apperception::KIND_ROUTE
    }

    fn sure_at_bps(&self) -> u16 {
        ROUTE_SURE_BPS
    }

    fn rules(&self) -> crate::apperception::RuleAnswer<RoutingDecision> {
        let choice = StaticDecider::evaluate(&self.input);
        crate::apperception::RuleAnswer {
            confidence_bps: choice.confidence_bps,
            choice,
        }
    }

    fn prompt(&self) -> Option<crate::apperception::Prompt> {
        let (system, user) = Tier2ClassifierPrompt::build_classifier_prompt(&self.input);
        Some(crate::apperception::Prompt { system, user })
    }

    fn parse(
        &self,
        raw: &str,
        rules: &crate::apperception::RuleAnswer<RoutingDecision>,
    ) -> Option<crate::apperception::ModelAnswer<RoutingDecision>> {
        let choice = Tier2ClassifierPrompt::parse_tier2_choice(raw, &rules.choice)?;
        Some(crate::apperception::ModelAnswer {
            confidence_bps: choice.confidence_bps,
            choice,
        })
    }

    fn cautious(
        &self,
        rules: &crate::apperception::RuleAnswer<RoutingDecision>,
    ) -> RoutingDecision {
        rules.choice.clone()
    }

    fn settle(&self, choice: RoutingDecision) -> RoutingDecision {
        EpistemologicalGate::apply(&self.input, choice)
    }

    fn record_inputs(&self) -> serde_json::Value {
        serde_json::json!({
            "request": self.input.user_text,
            "taint": self.input.effective_taint,
        })
    }

    fn record_options(&self) -> serde_json::Value {
        serde_json::json!({
            "tier": ["fast", "standard", "deep"],
            "strategy": ["inline", "batch", "explore", "swarm"],
            "tools": ["preview_edit", "swarm_run", "intention_set", "intention_list", "intention_cancel"],
        })
    }

    fn record_choice(&self, choice: &RoutingDecision) -> serde_json::Value {
        serde_json::json!({
            "tier": choice.model_tier,
            "strategy": choice.strategy,
            "tools": choice.activate_bank1_tools,
            "mounts": choice.mount_shards.len(),
            "decided_by": choice.decided_by,
        })
    }
}

fn detect_bank1_tools(lower: &str) -> Vec<String> {
    let mut tools = Vec::new();
    if lower.contains("preview_edit") || contains_word(lower, "speculative") {
        tools.push("preview_edit".to_string());
    }
    if contains_word(lower, "swarm") || lower.contains("parallel workers") {
        tools.push("swarm_run".to_string());
    }
    if contains_word(lower, "intention")
        || contains_word(lower, "intentions")
        || contains_word(lower, "schedule")
        || contains_word(lower, "scheduled")
        || contains_word(lower, "cron")
        || contains_word(lower, "remind")
        || contains_word(lower, "reminder")
    {
        tools.push("intention_set".to_string());
        tools.push("intention_list".to_string());
        tools.push("intention_cancel".to_string());
    }
    if lower.contains("aessence")
        || contains_word(lower, "invariant")
        || contains_word(lower, "invariants")
        || contains_word(lower, "clarify")
        || contains_word(lower, "contradiction")
        || contains_word(lower, "clash")
        || lower.contains("truth table")
        || lower.contains("policy rule")
    {
        tools.push("aessence_reason".to_string());
    }
    tools
}

fn select_mount_candidates(input: &DeciderInput) -> Vec<String> {
    let mounted: HashSet<&str> = input.mounted_shards.iter().map(String::as_str).collect();
    let mut eligible: Vec<(&str, u16)> = input
        .recall_candidates
        .iter()
        .filter_map(|(slug, score)| {
            let trimmed = slug.trim();
            if trimmed.is_empty()
                || trimmed.starts_with("external:")
                || mounted.contains(trimmed)
                || *score < 6_500
            {
                None
            } else {
                Some((trimmed, *score))
            }
        })
        .collect();

    eligible.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));

    let mut chosen = Vec::new();
    for (slug, _) in eligible {
        if !chosen.iter().any(|existing| existing == slug) {
            chosen.push(slug.to_string());
            if chosen.len() >= 2 {
                break;
            }
        }
    }
    chosen
}

fn extract_distinct_file_refs(text: &str) -> Vec<String> {
    let mut refs = Vec::new();
    for raw_tok in text.split_whitespace() {
        let mut tok = raw_tok.trim_matches(|c: char| {
            matches!(
                c,
                '`' | '\'' | '"' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | '?' | '!' | ':'
            )
        });
        tok = tok.trim_end_matches('.');
        if tok.is_empty() {
            continue;
        }
        // Strip optional `:line[:col]` suffix from tokens like `src/main.rs:42:5`.
        if let Some((head, tail)) = tok.split_once(':')
            && !tail.is_empty()
            && tail.split(':').all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
        {
            tok = head;
        }
        tok = tok.strip_prefix("./").unwrap_or(tok);

        if is_path_like_token(tok) && !refs.iter().any(|existing| existing == tok) {
            refs.push(tok.to_string());
        }
    }
    refs
}

/// Extract up to `max_files` distinct, clean workspace-relative file paths mentioned in `text`,
/// preserving first-seen order.
pub fn extract_workspace_file_candidates(text: &str, max_files: usize) -> Vec<String> {
    if max_files == 0 {
        return Vec::new();
    }

    let mut candidates = Vec::new();
    for raw_tok in text.split_whitespace() {
        let mut tok = raw_tok.trim();
        loop {
            let next = tok
                .trim_matches(|c: char| {
                    matches!(
                        c,
                        '`' | '\''
                            | '"'
                            | '('
                            | ')'
                            | '['
                            | ']'
                            | '{'
                            | '}'
                            | ','
                            | ';'
                            | '?'
                            | '!'
                            | ':'
                    )
                })
                .trim_end_matches('.');
            if next.len() == tok.len() {
                break;
            }
            tok = next;
        }
        if tok.is_empty() || tok.contains("://") {
            continue;
        }

        // Strip optional `:line` / `:line:col` numeric suffixes.
        if let Some((head, tail)) = tok.split_once(':')
            && !tail.is_empty()
            && tail
                .split(':')
                .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
        {
            tok = head;
        }

        while let Some(rest) = tok.strip_prefix("./") {
            tok = rest;
        }

        if is_clean_workspace_file_candidate(tok)
            && !candidates.iter().any(|existing| existing == tok)
        {
            candidates.push(tok.to_string());
            if candidates.len() >= max_files {
                break;
            }
        }
    }
    candidates
}

fn is_clean_workspace_file_candidate(tok: &str) -> bool {
    if tok.is_empty()
        || tok.starts_with('/')
        || tok.starts_with('~')
        || tok.contains("://")
        || tok.contains('*')
        || tok.contains('?')
    {
        return false;
    }
    if tok.split('/').any(|seg| seg == "..") {
        return false;
    }

    let lower = tok.to_ascii_lowercase();
    if ["project:", "topic:", "external:", "agent:", "swarm:"]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return false;
    }

    if crate::policy::is_credential_path(tok) {
        return false;
    }
    let segments: Vec<&str> = lower.split('/').filter(|seg| !seg.is_empty()).collect();
    if segments
        .iter()
        .any(|seg| *seg == ".env" || seg.starts_with(".env.") || *seg == ".ssh")
    {
        return false;
    }
    let file_name = segments.last().copied().unwrap_or("");
    if file_name.is_empty()
        || file_name == "."
        || file_name == ".."
        || file_name == "id_rsa"
        || file_name.starts_with("id_rsa.")
        || file_name.contains("credentials")
        || file_name.ends_with(".pem")
        || file_name.ends_with(".key")
    {
        return false;
    }

    if tok.contains('/') {
        return !file_name.ends_with('.')
            && file_name.contains('.')
            && file_name.chars().any(|c| c.is_ascii_alphanumeric())
            && tok.chars().any(|c| c.is_ascii_alphabetic());
    }

    const COMMON_EXTS: &[&str] = &[
        ".rs", ".py", ".ts", ".tsx", ".js", ".jsx", ".go", ".c", ".h", ".cpp", ".toml", ".json",
        ".yaml", ".yml", ".md", ".sh", ".sql",
    ];
    COMMON_EXTS
        .iter()
        .any(|ext| lower.ends_with(ext) && tok.len() > ext.len())
}

/// Select the lean Micro-Bank-0 core coding tool subset for the epoch, or return `None` to keep
/// the full 15-tool Bank-0 when shard/mount/eject/MCP/desktop/patch keywords appear.
pub fn select_epoch_bank0_tools(
    input: &DeciderInput,
    decision: &RoutingDecision,
) -> Option<Vec<&'static str>> {
    let lower = input.user_text.to_ascii_lowercase();
    let needs_full_bank0 = lower.contains("apply_patch")
        || lower.contains("unified diff")
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|tok| {
                matches!(
                    tok,
                    "mount"
                        | "mounts"
                        | "mounted"
                        | "mounting"
                        | "unmount"
                        | "unmounts"
                        | "unmounted"
                        | "unmounting"
                        | "refresh"
                        | "refreshes"
                        | "refreshed"
                        | "refreshing"
                        | "eject"
                        | "ejects"
                        | "ejected"
                        | "ejecting"
                        | "mcp"
                        | "deferred"
                        | "window"
                        | "windows"
                        | "desktop"
                        | "desktops"
                        | "click"
                        | "clicks"
                        | "clicked"
                        | "clicking"
                )
            });

    if needs_full_bank0 {
        return None;
    }

    let mut tools = vec![
        "fs_read",
        "fs_edit_hashline",
        "fs_write",
        "search_code",
        "bash",
        "tool_search",
    ];
    let needs_memory_tools = !input.mounted_shards.is_empty()
        || !input.recall_candidates.is_empty()
        || lower.split(|c: char| !c.is_ascii_alphanumeric()).any(|tok| {
            matches!(
                tok,
                "shard" | "recall" | "remember" | "memory" | "note" | "notes"
            )
        });
    if needs_memory_tools {
        tools.push("shard_write");
        tools.push("shard_recall");
    }
    if matches!(
        decision.strategy,
        ExecutionStrategy::DelegateExplore | ExecutionStrategy::DelegateSwarm
    ) || lower.contains("subagent")
    {
        tools.push("subagent_spawn");
    }

    Some(tools)
}

fn spans_multiple_crates(file_refs: &[String]) -> bool {
    let mut first_crate: Option<&str> = None;
    for path in file_refs {
        if let Some(rest) = path.strip_prefix("crates/") {
            let crate_name = rest.split('/').next().unwrap_or(rest);
            if !crate_name.is_empty() {
                match first_crate {
                    None => first_crate = Some(crate_name),
                    Some(prev) if prev != crate_name => return true,
                    Some(_) => {}
                }
            }
        }
    }
    false
}

fn is_path_like_token(tok: &str) -> bool {
    if tok.is_empty() || tok.starts_with("http://") || tok.starts_with("https://") {
        return false;
    }
    let lower = tok.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "and/or" | "or/and" | "yes/no" | "true/false" | "on/off" | "in/out" | "read/write"
    ) {
        return false;
    }

    if tok.contains('/') {
        return tok.chars().any(|c| c.is_ascii_alphabetic());
    }

    for ext in [".rs", ".py", ".ts", ".go", ".toml", ".md"] {
        if lower.ends_with(ext) && tok.len() > ext.len() {
            return true;
        }
    }
    false
}

fn is_readonly_lookup_prompt(lower_text: &str) -> bool {
    const READONLY_PREFIXES: &[&str] = &[
        "read ",
        "show ",
        "list ",
        "find ",
        "grep ",
        "rg ",
        "search ",
        "cat ",
        "print ",
        "inspect ",
        "lookup ",
        "look up ",
        "summarize ",
        "explain ",
        "what is ",
        "where is ",
        "which ",
        "check ",
    ];
    const NON_READONLY_WORDS: &[&str] = &[
        "edit",
        "modify",
        "change",
        "update",
        "implement",
        "add",
        "remove",
        "delete",
        "write",
        "create",
        "rename",
        "replace",
        "migrate",
        "design",
        "compare",
        "tradeoff",
        "tradeoffs",
        "interact",
    ];
    READONLY_PREFIXES
        .iter()
        .any(|prefix| lower_text.starts_with(prefix))
        && !NON_READONLY_WORDS
            .iter()
            .any(|word| contains_word(lower_text, word))
}

fn contains_word(lower_text: &str, word: &str) -> bool {
    lower_text
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|tok| tok == word)
}

fn strip_code_fences(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(after_open) = trimmed.strip_prefix("```") {
        let body = match after_open.find('\n') {
            Some(nl) => &after_open[nl + 1..],
            None => after_open,
        };
        if let Some(before_close) = body.strip_suffix("```") {
            return before_close.trim();
        }
        return body.trim();
    }
    trimmed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_input(user_text: &str) -> DeciderInput {
        DeciderInput {
            user_text: user_text.to_string(),
            effective_taint: TaintLevel::TrustedUser,
            mounted_shards: Vec::new(),
            recall_candidates: Vec::new(),
            estimated_context_tokens: 1_200,
        }
    }

    #[test]
    fn tier1_trivial_greeting_and_short_recall_route_fast_inline() {
        let d = StaticDecider::evaluate(&base_input("hey, status check?"));
        assert_eq!(d.model_tier, ModelTierChoice::Fast);
        assert_eq!(d.strategy, ExecutionStrategy::DirectInline);
        assert_eq!(d.confidence_bps, 9_000);
        assert_eq!(d.decided_by, DeciderTier::StaticTier1);
        assert!(!d.needs_tier2_probe);

        let r = StaticDecider::evaluate(&base_input("what is in crates/agd-core/src/elision.rs?"));
        assert_eq!(r.model_tier, ModelTierChoice::Fast);
        assert_eq!(r.strategy, ExecutionStrategy::DirectInline);
        assert!(!r.needs_tier2_probe);
    }

    #[test]
    fn tier1_targeted_bugfix_and_bank1_intents_and_mounts() {
        let mut input = base_input(
            "fix the failing test in crates/agd-core/src/elision.rs using speculative preview_edit and remind me later",
        );
        input.mounted_shards = vec!["topic:already_mounted".to_string()];
        input.recall_candidates = vec![
            ("external:web-scrape".to_string(), 9_900),
            ("topic:already_mounted".to_string(), 9_500),
            ("topic:elision-design".to_string(), 8_200),
            ("project:repo-1".to_string(), 6_500),
            ("topic:low-score".to_string(), 6_499),
            ("topic:third-choice".to_string(), 7_000),
        ];

        let d = StaticDecider::evaluate(&input);
        assert_eq!(d.model_tier, ModelTierChoice::Fast);
        assert_eq!(d.strategy, ExecutionStrategy::BatchEditVerify);
        assert_eq!(d.confidence_bps, 8_500);
        assert!(!d.needs_tier2_probe);
        assert_eq!(
            d.mount_shards,
            vec!["topic:elision-design".to_string(), "topic:third-choice".to_string()]
        );
        assert!(d.activate_bank1_tools.contains(&"preview_edit".to_string()));
        assert!(d.activate_bank1_tools.contains(&"intention_set".to_string()));
        assert!(d.activate_bank1_tools.contains(&"intention_list".to_string()));
        assert!(d.activate_bank1_tools.contains(&"intention_cancel".to_string()));
    }

    #[test]
    fn tier1_broad_explore_swarm_and_ambiguous_probe() {
        let broad = StaticDecider::evaluate(&base_input(
            "please inspect a.rs b.rs c.rs and d.rs to review the architecture",
        ));
        assert_eq!(broad.model_tier, ModelTierChoice::Standard);
        assert_eq!(broad.strategy, ExecutionStrategy::DelegateExplore);
        assert!(!broad.needs_tier2_probe);

        let deep_broad = StaticDecider::evaluate(&base_input(
            "perform a deep security audit across all crates",
        ));
        assert_eq!(deep_broad.model_tier, ModelTierChoice::Deep);
        assert_eq!(deep_broad.strategy, ExecutionStrategy::DelegateExplore);

        let swarm = StaticDecider::evaluate(&base_input(
            "run a swarm across crates/agd-core and crates/agd-runtime",
        ));
        assert_eq!(swarm.model_tier, ModelTierChoice::Standard);
        assert_eq!(swarm.strategy, ExecutionStrategy::DelegateSwarm);
        assert!(swarm.activate_bank1_tools.contains(&"swarm_run".to_string()));

        let ambiguous = StaticDecider::evaluate(&base_input(
            "I want us to thoughtfully evaluate the tradeoffs between several possible directions for handling multi-turn state synchronization before deciding how to proceed tomorrow morning",
        ));
        assert_eq!(ambiguous.confidence_bps, 5_000);
        assert!(ambiguous.needs_tier2_probe);
    }

    #[test]
    fn tier1_readonly_lookup_test_run_refactor_and_deep_debugging() {
        let lookup = StaticDecider::evaluate(&base_input(
            "read crates/agd-runtime/src/config.rs and summarize every environment variable override supported for the decider configuration",
        ));
        assert_eq!(lookup.model_tier, ModelTierChoice::Fast);
        assert_eq!(lookup.strategy, ExecutionStrategy::DirectInline);
        assert!(lookup.confidence_bps >= 5_500);
        assert!(!lookup.needs_tier2_probe);

        let test_run = StaticDecider::evaluate(&base_input(
            "run cargo test --offline -p agd-core decider",
        ));
        assert_eq!(test_run.model_tier, ModelTierChoice::Fast);
        assert_eq!(test_run.strategy, ExecutionStrategy::BatchEditVerify);
        assert!(test_run.confidence_bps >= 5_500);

        let refactor_local = StaticDecider::evaluate(&base_input(
            "refactor parse_duration out of cli.py into durations.py",
        ));
        assert_eq!(refactor_local.model_tier, ModelTierChoice::Fast);
        assert_eq!(refactor_local.strategy, ExecutionStrategy::BatchEditVerify);
        assert!(!refactor_local.needs_tier2_probe);

        let refactor = StaticDecider::evaluate(&base_input(
            "refactor crates/agd-core/src/decider.rs and crates/agd-runtime/src/daemon.rs to share tier resolution",
        ));
        assert_eq!(refactor.model_tier, ModelTierChoice::Standard);
        assert_eq!(refactor.strategy, ExecutionStrategy::BatchEditVerify);
        assert!(!refactor.needs_tier2_probe);

        let deep_debug = StaticDecider::evaluate(&base_input(
            "diagnose the root cause of the deadlock in crates/agd-runtime/src/daemon.rs",
        ));
        assert_eq!(deep_debug.model_tier, ModelTierChoice::Deep);
        assert!(!deep_debug.needs_tier2_probe);
    }

    #[test]
    fn tier2_prompt_and_tolerant_json_parser() {
        let input = base_input("evaluate tradeoff across modules");
        let fallback = StaticDecider::evaluate(&input);
        let (sys, user) = Tier2ClassifierPrompt::build_classifier_prompt(&input);
        assert!(sys.contains("\"tier\""));
        assert!(sys.contains("\"strategy\""));
        assert!(user.contains("evaluate tradeoff across modules"));

        // Valid single-line JSON.
        let parsed = Tier2ClassifierPrompt::parse_tier2_choice(
            r#"{"tier":"deep","strategy":"explore","mounts":["topic:arch","external:bad"],"tools":["preview_edit"],"conf":8800}"#,
            &fallback,
        )
        .expect("valid json should parse");
        assert_eq!(parsed.model_tier, ModelTierChoice::Deep);
        assert_eq!(parsed.strategy, ExecutionStrategy::DelegateExplore);
        assert_eq!(parsed.mount_shards, vec!["topic:arch".to_string()]);
        assert_eq!(parsed.activate_bank1_tools, vec!["preview_edit".to_string()]);
        assert_eq!(parsed.confidence_bps, 8_800);
        assert_eq!(parsed.decided_by, DeciderTier::EmpiricalModelTier2);
        assert!(!parsed.needs_tier2_probe);

        // Code-fenced JSON with whitespace.
        let fenced = Tier2ClassifierPrompt::parse_tier2_choice(
            "  ```json\n{\"tier\":\"fast\",\"strategy\":\"inline\",\"mounts\":[],\"tools\":[],\"conf\":9100}\n```  ",
            &fallback,
        )
        .expect("fenced json should parse");
        assert_eq!(fenced.model_tier, ModelTierChoice::Fast);
        assert_eq!(fenced.strategy, ExecutionStrategy::DirectInline);
        assert_eq!(fenced.confidence_bps, 9_100);

        // Malformed outputs return None.
        assert!(Tier2ClassifierPrompt::parse_tier2_choice("not json at all", &fallback).is_none());
        assert!(
            Tier2ClassifierPrompt::parse_tier2_choice(
                r#"{"tier":"galaxy","strategy":"inline"}"#,
                &fallback
            )
            .is_none()
        );
        assert!(
            Tier2ClassifierPrompt::parse_tier2_choice(
                r#"{"tier":"fast","strategy":"unknown"}"#,
                &fallback
            )
            .is_none()
        );
    }

    #[test]
    fn tier3_epistemological_gate_enforces_taint_crossover_and_confidence() {
        // 1. Taint safety invariant strips restricted tools, mounts, and downgrades swarm.
        let mut tainted_input = base_input("swarm schedule reminder");
        tainted_input.effective_taint = TaintLevel::UntrustedExternal;
        let candidate = RoutingDecision {
            model_tier: ModelTierChoice::Standard,
            strategy: ExecutionStrategy::DelegateSwarm,
            mount_shards: vec!["topic:secret".to_string()],
            activate_bank1_tools: vec![
                "preview_edit".to_string(),
                "swarm_run".to_string(),
                "intention_set".to_string(),
                "intention_list".to_string(),
                "intention_cancel".to_string(),
            ],
            confidence_bps: 8_500,
            decided_by: DeciderTier::EmpiricalModelTier2,
            needs_tier2_probe: false,
            rationale: "tier2".to_string(),
        };
        let gated_taint = EpistemologicalGate::apply(&tainted_input, candidate);
        assert_eq!(gated_taint.strategy, ExecutionStrategy::DirectInline);
        assert!(gated_taint.mount_shards.is_empty());
        assert_eq!(
            gated_taint.activate_bank1_tools,
            vec!["preview_edit".to_string(), "intention_list".to_string()]
        );
        assert_eq!(gated_taint.decided_by, DeciderTier::EpistemologicalGateTier3);

        // 2. Crossover gate overrides DelegateExplore when 1..=2 files and no subagent/swarm keyword.
        let two_file_input = base_input("update crates/agd-core/src/elision.rs and Cargo.toml");
        let explore_candidate = RoutingDecision {
            model_tier: ModelTierChoice::Standard,
            strategy: ExecutionStrategy::DelegateExplore,
            mount_shards: Vec::new(),
            activate_bank1_tools: Vec::new(),
            confidence_bps: 8_000,
            decided_by: DeciderTier::EmpiricalModelTier2,
            needs_tier2_probe: false,
            rationale: "explore".to_string(),
        };
        let gated_crossover = EpistemologicalGate::apply(&two_file_input, explore_candidate.clone());
        assert_eq!(gated_crossover.strategy, ExecutionStrategy::BatchEditVerify);
        assert_eq!(gated_crossover.decided_by, DeciderTier::EpistemologicalGateTier3);

        // Explicit `subagent` preserves DelegateExplore for 1-2 files.
        let explicit_subagent =
            base_input("use a subagent to inspect crates/agd-core/src/elision.rs");
        let kept_subagent = EpistemologicalGate::apply(&explicit_subagent, explore_candidate);
        assert_eq!(kept_subagent.strategy, ExecutionStrategy::DelegateExplore);
        assert_eq!(kept_subagent.decided_by, DeciderTier::EmpiricalModelTier2);

        // 3. Low-confidence (< 5_500) clamps to Standard + BatchEditVerify.
        let low_conf_input = base_input("unclear prompt");
        let low_conf_candidate = RoutingDecision {
            model_tier: ModelTierChoice::Fast,
            strategy: ExecutionStrategy::DirectInline,
            mount_shards: Vec::new(),
            activate_bank1_tools: Vec::new(),
            confidence_bps: 4_800,
            decided_by: DeciderTier::EmpiricalModelTier2,
            needs_tier2_probe: false,
            rationale: "low".to_string(),
        };
        let gated_low = EpistemologicalGate::apply(&low_conf_input, low_conf_candidate);
        assert_eq!(gated_low.model_tier, ModelTierChoice::Standard);
        assert_eq!(gated_low.strategy, ExecutionStrategy::BatchEditVerify);
        assert_eq!(gated_low.decided_by, DeciderTier::EpistemologicalGateTier3);
    }

    #[test]
    fn extract_workspace_file_candidates_strips_and_filters() {
        let text = "Inspect `repo_alpha/parser.py:12`, (\"src/lib.rs:42:5\"), Cargo.toml; \
                    ignore https://example.com/app.rs, /etc/passwd, ~/notes.md, ../escape.rs, \
                    src/*.rs, project:repo-1, topic:design.md, external:web.json, \
                    .env, config/.env.local, .ssh/id_rsa, aws/credentials.json, certs/tls.pem, \
                    keys/app.key, and/or, crates/agd-core, and repeat `repo_alpha/parser.py:99` \
                    plus schema.sql.";

        let got = extract_workspace_file_candidates(text, 10);
        assert_eq!(
            got,
            vec![
                "repo_alpha/parser.py".to_string(),
                "src/lib.rs".to_string(),
                "Cargo.toml".to_string(),
                "schema.sql".to_string(),
            ]
        );

        let capped = extract_workspace_file_candidates(text, 2);
        assert_eq!(
            capped,
            vec!["repo_alpha/parser.py".to_string(), "src/lib.rs".to_string()]
        );
        assert!(extract_workspace_file_candidates("src/lib.rs", 0).is_empty());
    }

    #[test]
    fn select_epoch_bank0_tools_returns_micro_set_or_none_on_keywords() {
        let coding_input = base_input("fix the bug in src/amount.rs and run tests");
        let batch_decision = RoutingDecision {
            model_tier: ModelTierChoice::Fast,
            strategy: ExecutionStrategy::BatchEditVerify,
            mount_shards: Vec::new(),
            activate_bank1_tools: Vec::new(),
            confidence_bps: 8_500,
            decided_by: DeciderTier::StaticTier1,
            needs_tier2_probe: false,
            rationale: "bugfix".to_string(),
        };
        let micro = select_epoch_bank0_tools(&coding_input, &batch_decision)
            .expect("normal coding prompt should use micro bank0");
        assert_eq!(
            micro,
            vec![
                "fs_read",
                "fs_edit_hashline",
                "fs_write",
                "search_code",
                "bash",
                "tool_search",
            ]
        );

        let mut mounted_input = coding_input.clone();
        mounted_input.mounted_shards.push("project:foo".to_string());
        let with_memory = select_epoch_bank0_tools(&mounted_input, &batch_decision)
            .expect("mounted shards should include shard tools");
        assert_eq!(
            with_memory,
            vec![
                "fs_read",
                "fs_edit_hashline",
                "fs_write",
                "search_code",
                "bash",
                "tool_search",
                "shard_write",
                "shard_recall",
            ]
        );

        let memory_kw_input = base_input("remember this note in project memory");
        let with_memory_kw = select_epoch_bank0_tools(&memory_kw_input, &batch_decision)
            .expect("memory keyword should include shard tools");
        assert!(with_memory_kw.contains(&"shard_write"));
        assert!(with_memory_kw.contains(&"shard_recall"));

        let mut explore_decision = batch_decision.clone();
        explore_decision.strategy = ExecutionStrategy::DelegateExplore;
        let with_subagent = select_epoch_bank0_tools(&coding_input, &explore_decision)
            .expect("explore strategy should include subagent_spawn");
        assert!(with_subagent.contains(&"subagent_spawn"));

        let subagent_prompt = base_input("spawn a subagent to check parser.py");
        let with_kw_subagent = select_epoch_bank0_tools(&subagent_prompt, &batch_decision)
            .expect("explicit subagent keyword should include subagent_spawn");
        assert!(with_kw_subagent.contains(&"subagent_spawn"));

        for kw_prompt in [
            "mount the project shard first",
            "unmount topic:old",
            "refresh mounted context",
            "eject untrusted shard",
            "call the mcp server",
            "check deferred tools",
            "focus the editor window",
            "take a desktop screenshot",
            "click the submit button",
            "edit with apply_patch",
            "apply this unified diff",
        ] {
            let input = base_input(kw_prompt);
            assert_eq!(
                select_epoch_bank0_tools(&input, &batch_decision),
                None,
                "expected full bank0 for prompt: {kw_prompt}"
            );
        }
    }
}
