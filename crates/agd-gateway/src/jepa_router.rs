//! Sub-millisecond offline-calibrated structural difficulty & JEPA/VoE tier router.
//!
//! Uses `agd_runtime::jepa_planner::CodeJepaWorldModel` (loaded once from
//! `AGD_JEPA_ROUTER_PATH` if present, otherwise `pretrained_default()`) with zero customer
//! data retention or online tenant training.

use std::path::Path;
use std::sync::OnceLock;

use agd_runtime::jepa_planner::{
    CodeJepaWorldModel, CodeStateFeatures, RepairAction, TrajectoryStep,
};
use serde_json::Value;

/// 3-regime routing action produced strictly in volatile RAM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoutingRegime {
    /// High-confidence routine request: stream directly from fast tier with 0 ms speculative buffer.
    PureFast,
    /// Borderline request: try fast tier under speculative syntax/tool verification and escalate on failure.
    SpeculativeDraft,
    /// Complex/risky/error request: skip fast tier and go straight to the frontier/standard model.
    DirectStandard,
}

/// Live provider cache-pricing descriptor for cache-aware egress arbitrage.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderPricing {
    pub provider_id: &'static str,
    pub input_usd_per_mtok: f64,
    pub cached_input_usd_per_mtok: f64,
    pub output_usd_per_mtok: f64,
    pub zdr_supported: bool,
}

/// Select the cheapest eligible provider given the session's observed `cache_hit_ratio`
/// and `out_to_in_ratio`, enforcing ZDR eligibility when `require_zdr` is `true`.
/// Returns `(selected_provider, effective_usd_per_mtok_input)`.
pub fn select_cheapest_provider<'a>(
    candidates: &'a [ProviderPricing],
    cache_hit_ratio: f64,
    out_to_in_ratio: f64,
    require_zdr: bool,
) -> Option<(&'a ProviderPricing, f64)> {
    let h = cache_hit_ratio.clamp(0.0, 1.0);
    let r = if out_to_in_ratio.is_finite() && out_to_in_ratio >= 0.0 {
        out_to_in_ratio
    } else {
        0.0
    };
    let mut best: Option<(&'a ProviderPricing, f64)> = None;
    for p in candidates {
        if require_zdr && !p.zdr_supported {
            continue;
        }
        if !p.input_usd_per_mtok.is_finite()
            || !p.cached_input_usd_per_mtok.is_finite()
            || !p.output_usd_per_mtok.is_finite()
            || p.input_usd_per_mtok < 0.0
            || p.cached_input_usd_per_mtok < 0.0
            || p.output_usd_per_mtok < 0.0
        {
            continue;
        }
        let eff = (1.0 - h) * p.input_usd_per_mtok
            + h * p.cached_input_usd_per_mtok
            + r * p.output_usd_per_mtok;
        if best.is_none_or(|(_, best_eff)| eff < best_eff) {
            best = Some((p, eff));
        }
    }
    best
}

/// Continuous reasoning-effort band mapped from `voe_score`, turn depth, and contract state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReasoningBand {
    Minimal,
    Low,
    Medium,
    High,
}

impl ReasoningBand {
    /// OpenAI `reasoning_effort` / Responses `reasoning.effort` wire value.
    pub fn openai_effort(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    /// Anthropic extended thinking budget: `Some(0)` disables thinking (`type: "disabled"`),
    /// `Some(n)` caps `budget_tokens`, `None` keeps caller's full budget.
    pub fn anthropic_budget_tokens(self) -> Option<u64> {
        match self {
            Self::Minimal => Some(0),
            Self::Low => Some(1_024),
            Self::Medium => Some(4_096),
            Self::High => None,
        }
    }
}

/// Live multi-upstream provider entry for cache-hit-aware ZDR arbitrage.
#[derive(Clone, Debug, PartialEq)]
pub struct UpstreamProviderEntry {
    pub provider_id: String,
    pub endpoint_url: String,
    pub api_key: Option<zeroize::Zeroizing<String>>,
    pub input_usd_per_mtok: f64,
    pub cached_input_usd_per_mtok: f64,
    pub output_usd_per_mtok: f64,
    pub zdr_supported: bool,
}

/// Select the cheapest eligible live upstream endpoint for the tenant's EMA cache hit ratio.
pub fn select_best_upstream_provider<'a>(
    providers: &'a [UpstreamProviderEntry],
    cache_hit_ratio: f64,
    out_to_in_ratio: f64,
    require_zdr: bool,
) -> Option<(&'a UpstreamProviderEntry, f64)> {
    let h = cache_hit_ratio.clamp(0.0, 1.0);
    let r = if out_to_in_ratio.is_finite() && out_to_in_ratio >= 0.0 {
        out_to_in_ratio
    } else {
        0.0
    };
    let mut best: Option<(&'a UpstreamProviderEntry, f64)> = None;
    for p in providers {
        if require_zdr && !p.zdr_supported {
            continue;
        }
        if !p.input_usd_per_mtok.is_finite()
            || !p.cached_input_usd_per_mtok.is_finite()
            || !p.output_usd_per_mtok.is_finite()
            || p.input_usd_per_mtok < 0.0
            || p.cached_input_usd_per_mtok < 0.0
            || p.output_usd_per_mtok < 0.0
        {
            continue;
        }
        let eff = (1.0 - h) * p.input_usd_per_mtok
            + h * p.cached_input_usd_per_mtok
            + r * p.output_usd_per_mtok;
        if best.is_none_or(|(_, best_eff)| eff < best_eff) {
            best = Some((p, eff));
        }
    }
    best
}

/// Internal Model Principle disturbance classifier mapping recurring runtime disturbances
/// to minimum required reasoning effort (`Francis & Wonham, 1976`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisturbanceMode {
    Nominal,
    SyntaxDrift,
    ContractFrustration,
    LoopOscillation,
    ContextPressure,
}

impl DisturbanceMode {
    pub fn min_reasoning_band(self) -> ReasoningBand {
        match self {
            Self::Nominal => ReasoningBand::Minimal,
            Self::SyntaxDrift | Self::ContextPressure => ReasoningBand::Medium,
            Self::ContractFrustration | Self::LoopOscillation => ReasoningBand::High,
        }
    }
}

/// Routing decision produced in `< 0.2 ms` strictly in volatile RAM.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RouterDecision {
    pub use_fast: bool,
    pub regime: RoutingRegime,
    pub reasoning_band: ReasoningBand,
    pub disturbance_mode: DisturbanceMode,
    pub confidence: f32,
    pub voe_score: f32,
}

/// Extracted structural complexity features of one incoming API request.
#[derive(Clone, Debug, Default)]
pub struct RequestFeatures {
    pub turn_count: usize,
    pub total_chars: usize,
    pub tool_count: usize,
    pub code_snippet_count: usize,
    pub belnap_both_count: usize,
    pub belnap_neither_count: usize,
    pub error_severity: f32,
    pub deep_cue_score: f32,
    pub repeat_loop: bool,
    pub has_log_or_traceback: bool,
}

fn world_model() -> &'static CodeJepaWorldModel {
    static MODEL: OnceLock<CodeJepaWorldModel> = OnceLock::new();
    MODEL.get_or_init(|| {
        if let Ok(path) = std::env::var("AGD_JEPA_ROUTER_PATH")
            && !path.is_empty()
        {
            return CodeJepaWorldModel::load_or_default(Path::new(&path));
        }
        CodeJepaWorldModel::pretrained_default()
    })
}

fn collect_text(v: &Value, out: &mut String, cap: usize) {
    if out.len() >= cap {
        return;
    }
    match v {
        Value::String(s) => {
            let take = (cap - out.len()).min(s.len());
            out.push_str(&s[..s.floor_char_boundary(take)]);
            out.push('\n');
        }
        Value::Array(arr) => {
            for item in arr {
                collect_text(item, out, cap);
                if out.len() >= cap {
                    break;
                }
            }
        }
        Value::Object(obj) => {
            if let Some(s) = obj.get("text").and_then(Value::as_str) {
                let take = (cap - out.len()).min(s.len());
                out.push_str(&s[..s.floor_char_boundary(take)]);
                out.push('\n');
            }
            if let Some(c) = obj.get("content") {
                collect_text(c, out, cap);
            }
            if let Some(o) = obj.get("output") {
                collect_text(o, out, cap);
            }
        }
        _ => {}
    }
}

fn val_len(v: &Value) -> usize {
    match v {
        Value::String(s) => s.len(),
        Value::Array(arr) => arr.iter().map(val_len).sum(),
        Value::Object(obj) => {
            obj.get("text").and_then(Value::as_str).map_or(0, str::len)
                + obj.get("content").map_or(0, val_len)
                + obj.get("output").map_or(0, val_len)
        }
        _ => 0,
    }
}

fn infer_hint(text: &str) -> Option<&'static str> {
    if text.contains("fn ") && (text.contains("->") || text.contains("pub fn ")) {
        Some("ctx.rs")
    } else if text.contains("def ") && text.contains(':') {
        Some("ctx.py")
    } else if text.contains("function ") || text.contains("export ") {
        Some("ctx.ts")
    } else if text.contains("func ") && text.contains('{') {
        Some("ctx.go")
    } else {
        None
    }
}

fn collect_tool_call_meta(
    items: &[Value],
) -> std::collections::HashMap<String, (String, Option<String>)> {
    let extract_path = |v: &Value| -> Option<String> {
        ["path", "file_path", "filename"]
            .into_iter()
            .find_map(|k| v.get(k).and_then(Value::as_str))
            .map(str::to_string)
    };
    let mut map = std::collections::HashMap::new();
    for m in items {
        if let Some(tcs) = m.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                if let Some(id) = tc.get("id").and_then(Value::as_str)
                    && let Some(name) = tc.pointer("/function/name").and_then(Value::as_str)
                {
                    let path = tc
                        .pointer("/function/arguments")
                        .and_then(Value::as_str)
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        .and_then(|v| extract_path(&v));
                    map.insert(id.to_string(), (name.to_ascii_lowercase(), path));
                }
            }
        }
        if let Some(blocks) = m.get("content").and_then(Value::as_array) {
            for b in blocks {
                if b.get("type").and_then(Value::as_str) == Some("tool_use")
                    && let Some(id) = b.get("id").and_then(Value::as_str)
                    && let Some(name) = b.get("name").and_then(Value::as_str)
                {
                    let path = b.get("input").and_then(extract_path);
                    map.insert(id.to_string(), (name.to_ascii_lowercase(), path));
                }
            }
        }
        if m.get("type").and_then(Value::as_str) == Some("function_call")
            && let Some(id) = m
                .get("call_id")
                .or_else(|| m.get("id"))
                .and_then(Value::as_str)
            && let Some(name) = m.get("name").and_then(Value::as_str)
        {
            let path = m
                .get("arguments")
                .and_then(Value::as_str)
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .and_then(|v| extract_path(&v));
            map.insert(id.to_string(), (name.to_ascii_lowercase(), path));
        }
    }
    map
}

fn is_readonly_file_or_list_tool(name: &str, path: Option<&str>) -> bool {
    match name {
        "list_files" | "ls" | "list_dir" => true,
        "read_file" | "read" | "view_file" | "get_file" | "open_file" => {
            path.is_none_or(|p| !p.to_ascii_lowercase().ends_with(".log"))
        }
        _ => false,
    }
}

fn is_synthetic_bootstrap_assistant_msg(msg: &Value) -> bool {
    if msg.get("role").and_then(Value::as_str) != Some("assistant") {
        return false;
    }
    let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) else {
        return false;
    };
    !tcs.is_empty()
        && tcs.iter().all(|tc| {
            tc.get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| id.starts_with("call_scout_") || id.starts_with("call_boot_"))
        })
}

fn is_stub_only_not_implemented(txt: &str) -> bool {
    txt.contains("NotImplementedError")
        && !txt.contains("AssertionError")
        && !txt.contains("SyntaxError")
        && !txt.contains("TypeError")
        && !txt.contains("NameError")
        && !txt.contains("error[")
        && !txt.contains("panicked at")
}

/// Extract structural difficulty signals from an OpenAI Chat, OpenAI Responses, or Anthropic
/// Messages JSON request.
pub fn extract_request_features(req_json: &Value) -> RequestFeatures {
    let items = req_json
        .get("messages")
        .and_then(Value::as_array)
        .or_else(|| req_json.get("input").and_then(Value::as_array));

    let tool_count = req_json
        .get("tools")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);

    let Some(items) = items else {
        return RequestFeatures {
            tool_count,
            ..RequestFeatures::default()
        };
    };

    let tool_meta = collect_tool_call_meta(items);

    let mut turn_count = 0usize;
    let mut prev_was_tool = false;
    for m in items {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        let mtype = m.get("type").and_then(Value::as_str).unwrap_or("");
        let is_tool = role == "tool" || mtype == "function_call_output";
        if !(is_tool && prev_was_tool) {
            turn_count += 1;
        }
        prev_was_tool = is_tool;
    }
    let total_chars: usize = items
        .iter()
        .map(|m| {
            m.get("content").map_or(0, val_len) + m.get("output").map_or(0, val_len)
        })
        .sum();

    let mut latest_user = String::new();
    let mut latest_any_tool = String::new();
    let mut latest_exec_tool = String::new();
    let mut tool_error_sigs: Vec<Option<String>> = Vec::new();
    let mut snippets: Vec<(&'static str, String)> = Vec::new();
    let mut code_snippet_count = 0usize;

    const RUNTIME_TEST_MARKERS: &[&str] = &[
        "Traceback",
        "FAILED",
        "TypeError",
        "NameError",
        "AssertionError",
        "assert",
    ];
    const USER_TEST_FAIL_MARKERS: &[&str] = &[
        "AssertionError",
        "FAILED",
        "Traceback",
        "TypeError",
        "NameError",
        "assertion failed",
    ];
    const COMPILE_PANIC_MARKERS: &[&str] = &["error[", "error TS", "SyntaxError", "panic"];
    const RUST_TEST_ASSERT_CUES: &[&str] = &[
        "assertion",
        "left:",
        "right:",
        "test result: FAILED",
    ];

    let error_signature = |txt: &str| -> Option<String> {
        for line in txt.lines() {
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            if t.contains("SUMMARY")
                || t.contains("FAILED")
                || t.contains("AssertionError")
                || t.contains("TypeError")
                || t.contains("NameError")
                || t.contains("Traceback")
                || t.contains("panicked at")
                || t.contains("assertion")
            {
                return Some(t.chars().take(120).collect());
            }
        }
        None
    };

    for m in items {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        let mtype = m.get("type").and_then(Value::as_str).unwrap_or("");
        if role == "tool" || mtype == "function_call_output" {
            let mut txt = String::new();
            if let Some(c) = m.get("content") {
                collect_text(c, &mut txt, 8_192);
            }
            if let Some(o) = m.get("output") {
                collect_text(o, &mut txt, 8_192);
            }
            if let Some(h) = infer_hint(&txt) {
                code_snippet_count += 1;
                if snippets.len() < 4 {
                    snippets.push((h, txt.clone()));
                }
            }
            let call_id = m
                .get("tool_call_id")
                .or_else(|| m.get("call_id"))
                .and_then(Value::as_str);
            let is_readonly = call_id
                .and_then(|id| tool_meta.get(id))
                .is_some_and(|(name, path)| is_readonly_file_or_list_tool(name, path.as_deref()));
            if !is_readonly {
                if !is_stub_only_not_implemented(&txt) {
                    tool_error_sigs.push(error_signature(&txt));
                }
                latest_exec_tool = txt.clone();
            }
            latest_any_tool = txt;
        } else if role == "user" {
            let mut txt = String::new();
            if let Some(blocks) = m.get("content").and_then(Value::as_array) {
                let mut saw_tool_result = false;
                for b in blocks {
                    if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                        saw_tool_result = true;
                        let mut tr_txt = String::new();
                        if let Some(c) = b.get("content") {
                            collect_text(c, &mut tr_txt, 8_192);
                        }
                        if let Some(h) = infer_hint(&tr_txt) {
                            code_snippet_count += 1;
                            if snippets.len() < 4 {
                                snippets.push((h, tr_txt.clone()));
                            }
                        }
                        let tid = b.get("tool_use_id").and_then(Value::as_str);
                        let is_readonly = tid
                            .and_then(|id| tool_meta.get(id))
                            .is_some_and(|(name, path)| {
                                is_readonly_file_or_list_tool(name, path.as_deref())
                            });
                        if !is_readonly {
                            if !is_stub_only_not_implemented(&tr_txt) {
                                tool_error_sigs.push(error_signature(&tr_txt));
                            }
                            latest_exec_tool = tr_txt.clone();
                        }
                        latest_any_tool = tr_txt;
                    } else {
                        collect_text(b, &mut txt, 4_096);
                    }
                }
                if !saw_tool_result && let Some(h) = infer_hint(&txt) {
                    code_snippet_count += 1;
                    if snippets.len() < 4 {
                        snippets.push((h, txt.clone()));
                    }
                }
                if !txt.is_empty() {
                    latest_user = txt;
                }
            } else {
                if let Some(c) = m.get("content") {
                    collect_text(c, &mut txt, 4_096);
                }
                if let Some(h) = infer_hint(&txt) {
                    code_snippet_count += 1;
                    if snippets.len() < 4 {
                        snippets.push((h, txt.clone()));
                    }
                }
                latest_user = txt;
            }
        }
    }

    let latest_exec_is_stub = is_stub_only_not_implemented(&latest_exec_tool);
    let latest_sig = if latest_exec_is_stub {
        None
    } else {
        error_signature(&latest_exec_tool)
    };
    let prior_same_error_turns = if let Some(ref sig) = latest_sig {
        tool_error_sigs
            .iter()
            .rev()
            .skip(1)
            .filter(|s| s.as_deref() == Some(sig.as_str()))
            .count()
    } else {
        0
    };

    let (mut belnap_both_count, mut belnap_neither_count) = (0usize, 0usize);
    if !snippets.is_empty() && snippets.len() <= 4 && total_chars <= 24_000 {
        let refs: Vec<(&str, &str)> = snippets
            .iter()
            .map(|(h, s)| (*h, s.as_str()))
            .collect();
        let report = aessence::code_epistemology::check_belnap_contracts(&refs);
        for f in report.findings {
            match f.status.belnap_label() {
                "Both" => belnap_both_count += 1,
                "Neither" => belnap_neither_count += 1,
                _ => {}
            }
        }
    }

    let exec_for_errors = if latest_exec_is_stub {
        ""
    } else {
        latest_exec_tool.as_str()
    };
    let has_hard_compile_err = ["error[", "error TS", "SyntaxError"]
        .iter()
        .any(|pat| latest_user.contains(pat) || exec_for_errors.contains(pat));
    let has_panic = latest_user.contains("panic") || exec_for_errors.contains("panic");
    let is_rust_test_assert_panic = has_panic
        && !has_hard_compile_err
        && RUST_TEST_ASSERT_CUES
            .iter()
            .any(|cue| exec_for_errors.contains(cue));
    let has_compile_panic = has_hard_compile_err
        || (has_panic && !is_rust_test_assert_panic)
        || COMPILE_PANIC_MARKERS
            .iter()
            .any(|pat| *pat != "panic" && latest_user.contains(pat));
    let has_runtime_test_fail = is_rust_test_assert_panic
        || USER_TEST_FAIL_MARKERS
            .iter()
            .any(|pat| latest_user.contains(pat))
        || RUNTIME_TEST_MARKERS
            .iter()
            .any(|pat| exec_for_errors.contains(pat))
        || (exec_for_errors.contains("SUMMARY")
            && exec_for_errors.to_ascii_lowercase().contains("failed"));
    let error_severity = if has_compile_panic {
        1.0
    } else if has_runtime_test_fail {
        if prior_same_error_turns == 0 && turn_count < 10 {
            0.55
        } else {
            1.0
        }
    } else if exec_for_errors.contains("warning:") {
        0.35
    } else {
        0.0
    };

    let user_lower = latest_user.to_ascii_lowercase();
    const DEEP_CUES: &[&str] = &[
        "architect",
        "refactor",
        "migrate",
        "security",
        "audit",
        "proof",
        "design",
        "debug",
        "deadlock",
        "concurrency",
        "borrow checker",
        "lifetime",
    ];
    let is_real_debug_cue = |lower: &str| -> bool {
        let mut search = lower;
        let mut saw_real = false;
        while let Some(pos) = search.find("debug") {
            let after = &search[pos + "debug".len()..];
            let is_noisy_desc = [
                " output",
                " log",
                " noise",
                " print",
                " message",
            ]
            .iter()
            .any(|suf| after.starts_with(suf));
            if !is_noisy_desc {
                saw_real = true;
                break;
            }
            search = after;
        }
        saw_real
    };
    let cue_hits = DEEP_CUES
        .iter()
        .filter(|cue| {
            if **cue == "debug" {
                is_real_debug_cue(&user_lower)
            } else {
                user_lower.contains(**cue)
            }
        })
        .count();
    let is_trivial_rename =
        user_lower.contains("rename") && user_lower.len() < 80 && error_severity == 0.0;
    let deep_cue_score = if is_trivial_rename && cue_hits == 0 {
        0.0
    } else {
        (cue_hits as f32).min(2.0) * 0.5
    };

    let repeat_loop =
        latest_any_tool.contains("[Loop detected:") || latest_any_tool.contains("<conflict_oscillation>");
    let latest_tool_l = latest_any_tool.to_ascii_lowercase();
    let has_log_or_traceback = user_lower.contains(".log")
        || latest_tool_l.contains("telemetry/debug log lines elided")
        || latest_tool_l.contains("traceback (most recent call last)");

    RequestFeatures {
        turn_count,
        total_chars,
        tool_count,
        code_snippet_count,
        belnap_both_count,
        belnap_neither_count,
        error_severity,
        deep_cue_score,
        repeat_loop,
        has_log_or_traceback,
    }
}

/// Evaluate whether `req_json` can be safely routed to the faster/cheaper model tier.
pub fn route_request(req_json: &Value) -> RouterDecision {
    route_request_calibrated(req_json, None, None)
}

/// Detect a post-green final summary turn: at least one edit/write tool call occurred
/// and the latest message is a clean passing check/test tool output with zero failures.
pub fn is_post_green_summary_turn(req_json: &Value) -> bool {
    if is_high_risk_fast_tier_task(req_json) {
        return false;
    }
    let Some(msgs) = req_json.get("messages").and_then(Value::as_array) else {
        return false;
    };
    let prompt_low = msgs
        .iter()
        .find_map(|m| {
            if m.get("role").and_then(Value::as_str) == Some("user") {
                m.get("content").and_then(Value::as_str)
            } else {
                None
            }
        })
        .unwrap_or("")
        .to_ascii_lowercase();
    if prompt_low.contains("write the tests yourself")
        || prompt_low.contains("will be run")
        || prompt_low.contains("more cases will be checked")
    {
        return false;
    }
    if msgs.len() < 4 {
        return false;
    }
    let Some(last) = msgs.last() else {
        return false;
    };
    if last.get("role").and_then(Value::as_str) != Some("tool") {
        return false;
    }
    let last_txt = last.get("content").and_then(Value::as_str).unwrap_or("");
    if last_txt.contains("FAIL")
        || last_txt.contains("Traceback")
        || last_txt.contains("ERROR")
        || last_txt.contains("skipped")
        || last_txt.to_ascii_lowercase().contains("error:")
    {
        return false;
    }
    let is_green = (last_txt.contains("[exit 0]")
        && (last_txt.contains("OK")
            || last_txt.contains("passed")
            || last_txt.contains("test result: ok.")))
        || (last_txt.contains("Ran ") && last_txt.contains("\nOK"))
        || last_txt.contains("test result: ok.");
    if !is_green {
        return false;
    }
    msgs.iter().any(|m| {
        m.get("role").and_then(Value::as_str) == Some("assistant")
            && m.get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|tcs| {
                    tcs.iter().any(|tc| {
                        let name = tc
                            .pointer("/function/name")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        matches!(
                            name,
                            "edit_file" | "write_file" | "replace" | "str_replace" | "patch" | "apply_patch"
                        )
                    })
                })
    })
}

/// Detect a first-attempt greenfield implementation request accompanied by visible tests
/// (`NotImplementedError`, `todo!()`, or `"implement "`), safe to speculate on Tier-1 fast tier.
pub fn is_greenfield_impl_with_tests(req_json: &Value, features: &RequestFeatures) -> bool {
    if features.total_chars > 24_000 {
        return false;
    }
    if features.turn_count > 4
        && crate::api_limits_v11::has_real_assistant_turn(
            req_json,
            crate::openai_proxy::UsageDialect::OpenAi,
        )
    {
        return false;
    }
    let Some(msgs) = req_json.get("messages").and_then(Value::as_array) else {
        return false;
    };
    let has_prior_edit = msgs.iter().any(|m| {
        m.get("role").and_then(Value::as_str) == Some("assistant")
            && m.get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|tcs| {
                    tcs.iter().any(|tc| {
                        let name = tc
                            .pointer("/function/name")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        matches!(
                            name,
                            "edit_file" | "write_file" | "replace" | "str_replace" | "patch" | "apply_patch"
                        )
                    })
                })
    });
    if has_prior_edit {
        return false;
    }
    let prompt_low = msgs
        .iter()
        .find_map(|m| {
            if m.get("role").and_then(Value::as_str) == Some("user") {
                m.get("content").and_then(Value::as_str)
            } else {
                None
            }
        })
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_complex_cli = prompt_low.contains("argv")
        || prompt_low.contains("conventions.md")
        || prompt_low.contains("write the tests yourself")
        || prompt_low.contains("command line");
    if is_complex_cli {
        return false;
    }
    let has_rust_file = msgs.iter().any(|m| {
        m.get("role").and_then(Value::as_str) == Some("assistant")
            && m.get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|tcs| {
                    tcs.iter().any(|tc| {
                        tc.pointer("/function/arguments")
                            .and_then(Value::as_str)
                            .is_some_and(|a| a.to_ascii_lowercase().contains(".rs"))
                    })
                })
    });
    if has_rust_file {
        return false;
    }
    let has_tool_failure = msgs.iter().any(|m| {
        m.get("role").and_then(Value::as_str) == Some("tool")
            && m.get("content").and_then(Value::as_str).is_some_and(|s| {
                let is_stub_only = s.contains("NotImplementedError")
                    && !s.contains("AssertionError")
                    && !s.contains("SyntaxError")
                    && !s.contains("TypeError")
                    && !s.contains("NameError");
                !is_stub_only
                    && (s.contains("Traceback")
                        || s.contains("FAILED ")
                        || s.contains("AssertionError")
                        || s.contains("panicked at")
                        || s.contains("error[E"))
            })
    });
    if has_tool_failure {
        return false;
    }
    let asks_impl = prompt_low.contains("notimplementederror")
        || prompt_low.contains("todo!()")
        || prompt_low.contains("implement ")
        || prompt_low.contains("add to ")
        || prompt_low.contains("complete ");
    if !asks_impl {
        return false;
    }
    let has_test_in_args = msgs.iter().any(|m| {
        m.get("role").and_then(Value::as_str) == Some("assistant")
            && m.get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|tcs| {
                    tcs.iter().any(|tc| {
                        tc.pointer("/function/arguments")
                            .and_then(Value::as_str)
                            .is_some_and(|a| {
                                let al = a.to_ascii_lowercase();
                                al.contains("test_") || al.contains("_test.") || al.contains("tests/")
                            })
                    })
                })
    });
    let has_test_in_listing = msgs.iter().any(|m| {
        m.get("role").and_then(Value::as_str) == Some("tool")
            && m.get("content").and_then(Value::as_str).is_some_and(|s| {
                s.lines().any(|l| {
                    let tl = l.trim().to_ascii_lowercase();
                    !tl.contains(' ')
                        && (tl.starts_with("test_")
                            || tl.contains("/test_")
                            || tl.ends_with("_test.py")
                            || tl.ends_with("_test.rs"))
                })
            })
    });
    has_test_in_args || has_test_in_listing
}

/// Detect a Turn-1 spec-guided first draft (no prior real assistant turn, no tool failure,
/// at least one `.md` specification file read, and a visible test file), safe to speculate on Tier-1.
pub fn is_spec_guided_first_draft(req_json: &Value, features: &RequestFeatures) -> bool {
    if features.total_chars > 24_000 {
        return false;
    }
    if crate::api_limits_v11::has_real_assistant_turn(
        req_json,
        crate::openai_proxy::UsageDialect::OpenAi,
    ) {
        return false;
    }
    let Some(msgs) = req_json.get("messages").and_then(Value::as_array) else {
        return false;
    };
    let prompt_low = msgs
        .iter()
        .find_map(|m| {
            if m.get("role").and_then(Value::as_str) == Some("user") {
                m.get("content").and_then(Value::as_str)
            } else {
                None
            }
        })
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_complex_cli = prompt_low.contains("argv")
        || prompt_low.contains("conventions.md")
        || prompt_low.contains("write the tests yourself")
        || prompt_low.contains("command line");
    if is_complex_cli {
        return false;
    }
    let has_rust_file = msgs.iter().any(|m| {
        m.get("role").and_then(Value::as_str) == Some("assistant")
            && m.get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|tcs| {
                    tcs.iter().any(|tc| {
                        tc.pointer("/function/arguments")
                            .and_then(Value::as_str)
                            .is_some_and(|a| a.to_ascii_lowercase().contains(".rs"))
                    })
                })
    });
    if has_rust_file {
        return false;
    }
    let has_tool_failure = msgs.iter().any(|m| {
        m.get("role").and_then(Value::as_str) == Some("tool")
            && m.get("content").and_then(Value::as_str).is_some_and(|s| {
                let is_stub_only = s.contains("NotImplementedError")
                    && !s.contains("AssertionError")
                    && !s.contains("SyntaxError")
                    && !s.contains("TypeError")
                    && !s.contains("NameError");
                !is_stub_only
                    && (s.contains("Traceback")
                        || s.contains("FAILED ")
                        || s.contains("AssertionError")
                        || s.contains("panicked at")
                        || s.contains("error[E"))
            })
    });
    if has_tool_failure {
        return false;
    }
    let has_md_read = msgs.iter().any(|m| {
        m.get("role").and_then(Value::as_str) == Some("assistant")
            && m.get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|tcs| {
                    tcs.iter().any(|tc| {
                        tc.pointer("/function/arguments")
                            .and_then(Value::as_str)
                            .is_some_and(|a| a.to_ascii_lowercase().contains(".md"))
                    })
                })
    });
    if !has_md_read {
        return false;
    }
    msgs.iter().any(|m| {
        (m.get("role").and_then(Value::as_str) == Some("assistant")
            && m.get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|tcs| {
                    tcs.iter().any(|tc| {
                        tc.pointer("/function/arguments")
                            .and_then(Value::as_str)
                            .is_some_and(|a| {
                                let al = a.to_ascii_lowercase();
                                al.contains("test_") || al.contains("_test.") || al.contains("tests/")
                            })
                    })
                }))
            || (m.get("role").and_then(Value::as_str) == Some("tool")
                && m.get("content").and_then(Value::as_str).is_some_and(|s| {
                    s.lines().any(|l| {
                        let tl = l.trim().to_ascii_lowercase();
                        !tl.contains(' ')
                            && (tl.starts_with("test_")
                                || tl.contains("/test_")
                                || tl.ends_with("_test.py")
                                || tl.ends_with("_test.rs"))
                    })
                }))
    })
}

/// Identify high-risk Rust or complex CLI/specification tasks that should go directly
/// to the standard tier rather than falling through to low-spread fast-tier speculation.
pub fn is_high_risk_fast_tier_task(req_json: &Value) -> bool {
    let Some(msgs) = req_json.get("messages").and_then(Value::as_array) else {
        return false;
    };
    let prompt_low = msgs
        .iter()
        .find_map(|m| {
            if m.get("role").and_then(Value::as_str) == Some("user") {
                m.get("content").and_then(Value::as_str)
            } else {
                None
            }
        })
        .unwrap_or("")
        .to_ascii_lowercase();
    if prompt_low.contains("argv")
        || prompt_low.contains("conventions.md")
        || prompt_low.contains("write the tests yourself")
        || prompt_low.contains("command line")
    {
        return true;
    }
    let max_listing_files = msgs
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
        .filter_map(|m| m.get("content").and_then(Value::as_str))
        .map(|txt| {
            txt.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.contains(' ') && (l.contains('/') || l.contains('.')))
                .count()
        })
        .max()
        .unwrap_or(0);
    if max_listing_files > 40 {
        return true;
    }
    if max_listing_files > 20
        && msgs.iter().any(|m| {
            m.get("role").and_then(Value::as_str) == Some("assistant")
                && m.get("tool_calls")
                    .and_then(Value::as_array)
                    .is_some_and(|tcs| {
                        tcs.iter().any(|tc| {
                            tc.pointer("/function/arguments")
                                .and_then(Value::as_str)
                                .is_some_and(|a| a.to_ascii_lowercase().contains("pytest"))
                        })
                    })
        })
    {
        return true;
    }
    msgs.iter().any(|m| {
        m.get("role").and_then(Value::as_str) == Some("assistant")
            && m.get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|tcs| {
                    tcs.iter().any(|tc| {
                        tc.pointer("/function/arguments")
                            .and_then(Value::as_str)
                            .is_some_and(|a| a.to_ascii_lowercase().contains(".rs"))
                    })
                })
    })
}

/// Extract a multi-step `(CodeStateFeatures, RepairAction)` trajectory from OpenAI `messages`
/// for observed Violation-of-Expectation (`delta_voe`) surprise scoring.
pub fn extract_trajectory_steps(req_json: &Value) -> Vec<TrajectoryStep> {
    let Some(msgs) = req_json.get("messages").and_then(Value::as_array) else {
        return Vec::new();
    };
    let tool_meta = collect_tool_call_meta(msgs);
    let mut steps: Vec<TrajectoryStep> = Vec::new();
    let mut cur_action = RepairAction::ZeroTokenCompile;
    let mut has_action = false;
    let mut in_synthetic_turn = false;
    let mut cur_fail = 0.0f32;
    let mut cur_comp = 0.0f32;
    let mut cur_sig: Option<String> = None;
    let mut seen_sigs: Vec<String> = Vec::new();
    let mut turn_idx = 0usize;

    let flush = |steps: &mut Vec<TrajectoryStep>,
                 seen_sigs: &mut Vec<String>,
                 action: RepairAction,
                 fail: f32,
                 comp: f32,
                 sig: Option<String>,
                 t_idx: usize| {
        let repeated = match &sig {
            Some(s) if seen_sigs.contains(s) => 1.0,
            _ => 0.0,
        };
        if let Some(s) = sig {
            seen_sigs.push(s);
        }
        let diag_bucket = if comp > 0.0 {
            1
        } else if fail > 0.0 {
            2
        } else {
            0
        };
        steps.push(TrajectoryStep {
            state: CodeStateFeatures {
                num_fns: 4.0,
                num_sites: (t_idx as f32).min(16.0),
                failing_tests: fail.min(8.0),
                compile_errors: comp.min(8.0),
                truncated: 0.0,
                repeated_fp: repeated,
                diag_bucket,
            },
            action,
        });
    };

    for m in msgs {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "assistant" {
            if is_synthetic_bootstrap_assistant_msg(m) {
                in_synthetic_turn = true;
                continue;
            }
            in_synthetic_turn = false;
            if has_action {
                flush(
                    &mut steps,
                    &mut seen_sigs,
                    cur_action,
                    cur_fail,
                    cur_comp,
                    cur_sig.take(),
                    turn_idx,
                );
                cur_fail = 0.0;
                cur_comp = 0.0;
            }
            turn_idx += 1;
            has_action = true;
            cur_action = RepairAction::ZeroTokenCompile;
            if let Some(tcs) = m.get("tool_calls").and_then(Value::as_array) {
                for tc in tcs {
                    let name = tc
                        .pointer("/function/name")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if matches!(name, "write_file" | "write") {
                        cur_action = RepairAction::FullRewrite;
                    } else if matches!(
                        name,
                        "edit_file" | "replace" | "str_replace" | "patch" | "apply_patch"
                    ) && cur_action != RepairAction::FullRewrite
                    {
                        cur_action = RepairAction::FindReplPatch;
                    }
                }
            }
        } else if role == "tool" && has_action && !in_synthetic_turn {
            let is_readonly = m
                .get("tool_call_id")
                .and_then(Value::as_str)
                .and_then(|id| tool_meta.get(id))
                .is_some_and(|(name, path)| is_readonly_file_or_list_tool(name, path.as_deref()));
            if is_readonly {
                continue;
            }
            let txt = m.get("content").and_then(Value::as_str).unwrap_or("");
            if is_stub_only_not_implemented(txt) {
                continue;
            }
            for line in txt.lines() {
                let t = line.trim();
                if t.contains("error[E") || t.contains("SyntaxError") || t.contains("error TS") {
                    cur_comp += 1.0;
                    if cur_sig.is_none() {
                        cur_sig = Some(t.chars().take(64).collect());
                    }
                } else if t.contains("FAILED ")
                    || t.starts_with("FAIL:")
                    || t.contains("AssertionError")
                    || t.contains("panicked at")
                {
                    cur_fail += 1.0;
                    if cur_sig.is_none() {
                        cur_sig = Some(t.chars().take(64).collect());
                    }
                }
            }
        }
    }
    if has_action {
        flush(
            &mut steps,
            &mut seen_sigs,
            cur_action,
            cur_fail,
            cur_comp,
            cur_sig.take(),
            turn_idx,
        );
    }
    steps
}

/// Evaluate routing with optional content-free online self-calibration (`OnlineRouterCalibrator`).
/// Hard safety gates (`repeat_loop`, `turn_count >= 10`, `total_chars > 24_000`, `error_severity >= 1.0`,
/// `deep_cue_score >= 0.5`, `belnap_both_count > 0`) are never relaxed.
pub fn route_request_calibrated(
    req_json: &Value,
    calibrator: Option<&crate::api_limits_v6::OnlineRouterCalibrator>,
    fast_model: Option<&str>,
) -> RouterDecision {
    let f = extract_request_features(req_json);

    let state = CodeStateFeatures {
        num_fns: (f.code_snippet_count as f32 * 2.0 + 1.0).min(16.0),
        num_sites: (f.turn_count as f32).min(16.0),
        failing_tests: (f.belnap_both_count as f32 + f.error_severity).min(8.0),
        compile_errors: f.error_severity * 2.0,
        truncated: 0.0,
        repeated_fp: if f.repeat_loop { 1.0 } else { 0.0 },
        diag_bucket: if f.error_severity > 0.0 {
            3
        } else if f.belnap_both_count > 0 {
            5
        } else {
            0
        },
    };
    let goal = CodeStateFeatures::green_goal();
    let ranked = world_model().rank_actions_to_goal(
        &state,
        &goal,
        &[
            RepairAction::ZeroTokenCompile,
            RepairAction::FindReplPatch,
            RepairAction::FullRewrite,
        ],
    );
    let top_energy = ranked.first().map_or(0.0, |(_, e)| *e);
    let voe_score = world_model().voe_score(&state, RepairAction::FindReplPatch, &goal);

    let trajectory = extract_trajectory_steps(req_json);
    let voe_rep_opt = if trajectory.len() >= 2 {
        Some(world_model().trajectory_voe_surprise(
            &trajectory[..trajectory.len() - 1],
            &trajectory[trajectory.len() - 1].state,
            0.08,
        ))
    } else {
        None
    };
    let voe_violation = voe_rep_opt.as_ref().is_some_and(|r| r.is_violation);
    let effective_voe = voe_rep_opt.as_ref().map_or(voe_score, |r| {
        r.delta_voe.max(0.0) + r.context_drift
    });

    let disturbance_mode = if f.repeat_loop {
        DisturbanceMode::LoopOscillation
    } else if f.belnap_both_count > 0 || voe_violation {
        DisturbanceMode::ContractFrustration
    } else if f.error_severity >= 1.0 {
        DisturbanceMode::SyntaxDrift
    } else if f.turn_count >= 10 || f.total_chars > 24_000 {
        DisturbanceMode::ContextPressure
    } else {
        DisturbanceMode::Nominal
    };

    // Post-green summary turns only emit a brief completion reply -> safe on Tier-1 fast tier.
    if !f.repeat_loop && !voe_violation && is_post_green_summary_turn(req_json) {
        return RouterDecision {
            use_fast: true,
            regime: RoutingRegime::PureFast,
            reasoning_band: ReasoningBand::Minimal,
            disturbance_mode: DisturbanceMode::Nominal,
            confidence: 0.96,
            voe_score: effective_voe,
        };
    }

    // First-attempt greenfield or spec-guided implementations with visible tests speculate on Tier-1 fast tier.
    let high_risk = is_high_risk_fast_tier_task(req_json);
    if !f.repeat_loop
        && !voe_violation
        && !high_risk
        && (is_greenfield_impl_with_tests(req_json, &f)
            || is_spec_guided_first_draft(req_json, &f))
    {
        return RouterDecision {
            use_fast: true,
            regime: RoutingRegime::PureFast,
            reasoning_band: ReasoningBand::Low,
            disturbance_mode: DisturbanceMode::Nominal,
            confidence: 0.90,
            voe_score: effective_voe,
        };
    }

    // Hard safety gates for frontier/standard tier.
    let must_escalate = f.repeat_loop
        || voe_violation
        || f.turn_count >= 10
        || f.total_chars > 24_000
        || f.error_severity >= 1.0
        || f.deep_cue_score >= 0.5
        || f.belnap_both_count > 0
        || high_risk;

    if must_escalate {
        return RouterDecision {
            use_fast: false,
            regime: RoutingRegime::DirectStandard,
            reasoning_band: ReasoningBand::High,
            disturbance_mode,
            confidence: (0.85 + (0.14 * (1.0 - (-effective_voe).exp()))).clamp(0.0, 0.99),
            voe_score: effective_voe,
        };
    }

    // Cost-quality frontier score (low blast radius + low VoE energy => safe for fast tier).
    let blast_penalty = (f.turn_count as f32 / 12.0) * 0.25
        + (f.total_chars as f32 / 24_000.0) * 0.25
        + (f.tool_count as f32 / 60.0).min(0.20)
        + (f.belnap_neither_count as f32 * 0.05).min(0.15)
        + f.error_severity * 0.30
        + top_energy.clamp(0.0, 0.5) * 0.10;
    let fast_confidence = (1.0 - blast_penalty).clamp(0.0, 0.99);

    let delta = match (calibrator, fast_model) {
        (Some(cal), Some(m)) => cal.threshold_delta(m, crate::api_limits_v6::feature_bucket(&f)),
        _ => 0.0,
    };
    let pure_thr = (0.65 + delta).clamp(0.50, 0.90);
    let draft_thr = (0.35 + delta).clamp(0.20, 0.65);

    let regime = if f.error_severity >= 0.5 && fast_confidence >= draft_thr {
        // First-attempt runtime test failures always run under speculative verification.
        RoutingRegime::SpeculativeDraft
    } else if fast_confidence >= pure_thr {
        RoutingRegime::PureFast
    } else if fast_confidence >= draft_thr {
        RoutingRegime::SpeculativeDraft
    } else {
        RoutingRegime::DirectStandard
    };

    let base_band = if f.error_severity >= 1.0 || f.deep_cue_score >= 0.5 || f.repeat_loop {
        ReasoningBand::High
    } else if f.turn_count >= 6 || f.error_severity > 0.0 || f.total_chars > 12_000 {
        ReasoningBand::Medium
    } else if voe_score >= 0.15 || f.code_snippet_count > 0 {
        ReasoningBand::Low
    } else {
        ReasoningBand::Minimal
    };
    let min_band = disturbance_mode.min_reasoning_band();
    let band_rank = |b: ReasoningBand| match b {
        ReasoningBand::Minimal => 0,
        ReasoningBand::Low => 1,
        ReasoningBand::Medium => 2,
        ReasoningBand::High => 3,
    };
    let reasoning_band = if band_rank(min_band) > band_rank(base_band) {
        min_band
    } else {
        base_band
    };

    RouterDecision {
        use_fast: regime != RoutingRegime::DirectStandard,
        regime,
        reasoning_band,
        disturbance_mode,
        confidence: fast_confidence,
        voe_score,
    }
}

/// Approximate commercial list pricing `(input, cached_input, output)` USD per 1M tokens.
pub fn estimate_model_price_usd_per_mtok(model: &str) -> Option<(f64, f64, f64)> {
    let m = model.to_ascii_lowercase();
    if m.contains("glm-5.3-flash") || m.contains("glm-4-flash") {
        Some((0.15, 0.04, 0.50))
    } else if m.contains("glm-5.3") {
        Some((1.40, 0.26, 4.40))
    } else if m.contains("deepseek-v4.1-flash") || m.contains("deepseek-v3") || m.contains("deepseek-chat") {
        Some((0.60, 0.03, 1.20))
    } else if m.contains("ergo") {
        Some((1.00, 0.03, 3.00))
    } else if m.contains("kimi-k3.1-pro") || m.contains("kimi-k2") {
        Some((2.00, 0.20, 10.00))
    } else if m.contains("opus") {
        Some((15.0, 1.50, 75.0))
    } else if m.contains("sonnet") {
        Some((3.0, 0.30, 15.0))
    } else if m.contains("haiku") {
        Some((0.80, 0.08, 4.0))
    } else if m.contains("gpt-5-mini") || m.contains("gpt-4o-mini") {
        Some((0.15, 0.04, 0.60))
    } else if m.contains("gpt-5") || m.contains("gpt-4o") {
        Some((2.50, 0.25, 10.0))
    } else if m.contains("qwen3-coder") || m.contains("qwen4") {
        Some((0.20, 0.02, 0.80))
    } else {
        None
    }
}

/// Return `true` when keeping a warm KV prefix on `std_model` is cheaper than
/// sending a cold uncached prefill to `fast_model`.
pub fn warm_standard_beats_cold_fast(std_model: &str, fast_model: &str) -> bool {
    if std_model == fast_model {
        return true;
    }
    let (Some((_, std_cached, std_out)), Some((fast_in, _, fast_out))) = (
        estimate_model_price_usd_per_mtok(std_model),
        estimate_model_price_usd_per_mtok(fast_model),
    ) else {
        return true;
    };
    std_cached < fast_in && (std_out / fast_out.max(0.01)) < 5.0
}

/// Return `true` when a high-spread Turn-1 high-risk codegen request should use
/// the Architect (Frontier spec) -> Editor (Fast/Tier-0 tool calls) split.
pub fn should_run_architect_editor_split(
    req_json: &Value,
    std_model: &str,
    fast_model: &str,
    features: &RequestFeatures,
    high_risk: bool,
    use_hosted_fast: bool,
) -> bool {
    if !high_risk || features.repeat_loop || features.total_chars > 12_000 {
        return false;
    }
    if std_model == fast_model && !use_hosted_fast {
        return false;
    }
    if !use_hosted_fast {
        let (Some((_, _, std_out)), Some((_, _, fast_out))) = (
            estimate_model_price_usd_per_mtok(std_model),
            estimate_model_price_usd_per_mtok(fast_model),
        ) else {
            return false;
        };
        if std_out / fast_out.max(0.01) < 5.0 {
            return false;
        }
    }
    if crate::api_limits_v11::has_real_assistant_turn(
        req_json,
        crate::openai_proxy::UsageDialect::OpenAi,
    ) {
        return false;
    }
    let has_edit_or_write_tool = req_json
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| {
            tools.iter().any(|t| {
                let name = t
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .or_else(|| t.get("name").and_then(Value::as_str))
                    .unwrap_or("")
                    .to_ascii_lowercase();
                matches!(name.as_str(), "edit_file" | "write_file" | "replace" | "str_replace")
            })
        });
    if !has_edit_or_write_tool {
        return false;
    }
    let Some(msgs) = req_json.get("messages").and_then(Value::as_array) else {
        return false;
    };
    let max_listing_files = msgs
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
        .filter_map(|m| m.get("content").and_then(Value::as_str))
        .map(|txt| {
            txt.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.contains(' ') && (l.contains('/') || l.contains('.')))
                .count()
        })
        .max()
        .unwrap_or(0);
    if max_listing_files > 20 {
        return false;
    }
    let prompt_low = msgs
        .iter()
        .find_map(|m| {
            if m.get("role").and_then(Value::as_str) == Some("user") {
                m.get("content").and_then(Value::as_str)
            } else {
                None
            }
        })
        .unwrap_or("")
        .to_ascii_lowercase();
    if use_hosted_fast
        && (features.total_chars > 10_000
            || prompt_low.contains(".rs")
            || prompt_low.contains("cargo "))
    {
        return false;
    }
    [
        "implement ",
        "complete ",
        "notimplementederror",
        "todo!()",
        "add ",
        "write ",
    ]
    .iter()
    .any(|kw| prompt_low.contains(kw))
}

/// Price-spread-aware cascade gate.
///
/// Against expensive frontier tiers (`out_spread >= 5x` or `in_spread >= 4x`), speculating on
/// `fast` pays off overwhelmingly. Against already-cheap standard tiers (e.g., DeepSeek-V4.1-Flash
/// at 2.4x GLM output and lower cached input), mid-session switching or multi-file speculative
/// drafts double cold prefills and lose money on escalation.
pub fn cascade_worth_speculating(
    std_model: &str,
    fast_model: &str,
    regime: RoutingRegime,
    features: &RequestFeatures,
    has_real_assistant: bool,
    est_prompt_tokens: u64,
) -> bool {
    if std_model == fast_model {
        return true;
    }
    let (Some((std_in, std_cached, std_out)), Some((fast_in, fast_cached, fast_out))) = (
        estimate_model_price_usd_per_mtok(std_model),
        estimate_model_price_usd_per_mtok(fast_model),
    ) else {
        return true;
    };
    let out_spread = std_out / fast_out.max(0.01);
    let in_spread = std_in / fast_in.max(0.01);
    let kv_switch_penalty = has_real_assistant && est_prompt_tokens >= 3_000;
    let multi_bug_loop = features.has_log_or_traceback && features.code_snippet_count >= 3;
    let allow_high_spread_turn1_spec =
        !has_real_assistant && out_spread >= 5.0 && features.error_severity < 1.0;
    if regime == RoutingRegime::SpeculativeDraft
        && (multi_bug_loop
            || kv_switch_penalty
            || (features.error_severity >= 0.5 && !allow_high_spread_turn1_spec))
    {
        return false;
    }
    if out_spread >= 5.0 || (in_spread >= 4.0 && std_cached > fast_cached) {
        return true;
    }
    // On Turn 1 (zero prior real assistant turns), there is no vendor KV-cache switch
    // penalty on the standard tier; on low-spread pairs only speculate when the prompt
    // is small and has few code snippets so Tier-1 doesn't trigger expensive retry loops.
    if !has_real_assistant
        && regime == RoutingRegime::PureFast
        && !features.has_log_or_traceback
        && in_spread >= 2.5
        && out_spread >= 2.0
        && est_prompt_tokens < 2_000
        && features.code_snippet_count <= 2
    {
        return true;
    }
    if has_real_assistant
        || features.has_log_or_traceback
        || features.code_snippet_count >= 3
        || est_prompt_tokens >= 2_000
    {
        return false;
    }
    if regime == RoutingRegime::SpeculativeDraft {
        let mut cf = [0.0f32; aessence::tiny_models::CASCADE_FEAT_DIM];
        cf[0] = (in_spread as f32).clamp(0.0, 10.0);
        cf[1] = (out_spread as f32).clamp(0.0, 10.0);
        cf[2] = 0.0;
        cf[3] = 0.5;
        cf[4] = (est_prompt_tokens as f32 / 4_000.0).clamp(0.0, 10.0);
        cf[5] = f32::from(u8::from(features.has_log_or_traceback));
        cf[6] = f32::from(u8::from(features.error_severity >= 0.5));
        cf[7] = (features.code_snippet_count as f32 / 10.0).clamp(0.0, 2.0);
        let (tier, _) = aessence::tiny_models::TinyCascadeRouter::pretrained_default().route(&cf);
        if tier == aessence::tiny_models::TierDecision::Tier2FrontierApi {
            return false;
        }
    }
    true
}

/// Additive 3-tier routing helper backed by `aessence::tiny_models` (`TinyCascadeRouter`
/// + `TinyToolPolicy`), strictly respecting oracle and price-spread guardrails.
#[allow(clippy::too_many_arguments)]
pub fn route_with_tiny_cascade(
    req_json: &Value,
    standard_model: &str,
    fast_model: &str,
    has_test_oracle: bool,
    has_listed_files: bool,
    has_read_target: bool,
    fast_fail_streak: u32,
    est_prompt_tokens: usize,
) -> (aessence::tiny_models::TierDecision, [f32; 3]) {
    let feats = extract_request_features(req_json);
    let (in_spread, out_spread) = match (
        estimate_model_price_usd_per_mtok(standard_model),
        estimate_model_price_usd_per_mtok(fast_model),
    ) {
        (Some((si, _, so)), Some((fi, _, fo))) if fi > 0.0 && fo > 0.0 => {
            ((si / fi) as f32, (so / fo) as f32)
        }
        _ => (1.0, 1.0),
    };
    let mut tf = [0.0f32; aessence::tiny_models::TOOL_FEAT_DIM];
    tf[0] = f32::from(u8::from(has_listed_files));
    tf[1] = f32::from(u8::from(has_read_target));
    tf[2] = f32::from(u8::from(feats.has_log_or_traceback));
    tf[6] = f32::from(u8::from(feats.code_snippet_count >= 3));
    let (_, policy_conf, _) =
        aessence::tiny_models::TinyToolPolicy::pretrained_default().predict(&tf);

    let mut cf = [0.0f32; aessence::tiny_models::CASCADE_FEAT_DIM];
    cf[0] = in_spread.clamp(0.0, 10.0);
    cf[1] = out_spread.clamp(0.0, 10.0);
    cf[2] = f32::from(u8::from(has_test_oracle));
    cf[3] = policy_conf;
    cf[4] = (est_prompt_tokens as f32 / 4_000.0).clamp(0.0, 10.0);
    cf[5] = f32::from(u8::from(feats.has_log_or_traceback));
    cf[6] = (fast_fail_streak as f32 / 3.0).clamp(0.0, 1.0);
    cf[7] = (feats.code_snippet_count as f32 / 10.0).clamp(0.0, 2.0);
    aessence::tiny_models::TinyCascadeRouter::pretrained_default().route(&cf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Instant;

    #[test]
    fn router_separates_routine_from_hard_and_runs_sub_millisecond() {
        let simple = json!({
            "model": "auto",
            "messages": [{ "role": "user", "content": "Rename foo to bar in a comment." }]
        });
        let d_simple = route_request(&simple);
        assert!(d_simple.use_fast, "expected fast tier: {d_simple:?}");

        let err_req = json!({
            "model": "auto",
            "messages": [
                { "role": "user", "content": "Fix it" },
                { "role": "tool", "content": "error[E0308]: mismatched types" }
            ]
        });
        assert!(!route_request(&err_req).use_fast);

        let loop_req = json!({
            "model": "auto",
            "messages": [
                { "role": "tool", "content": "ok\n[Loop detected: identical failing tool call repeated; change strategy before retrying.]" }
            ]
        });
        assert!(!route_request(&loop_req).use_fast);

        let t0 = Instant::now();
        for _ in 0..100 {
            let _ = route_request(&simple);
        }
        let avg_us = t0.elapsed().as_micros() / 100;
        assert!(avg_us < 2_000, "router too slow: avg {avg_us}us");
        assert_eq!(d_simple.regime, RoutingRegime::PureFast);
        assert_eq!(route_request(&err_req).regime, RoutingRegime::DirectStandard);

        let borderline = json!({
            "model": "auto",
            "tools": vec![json!({ "name": "t" }); 40],
            "messages": (0..8).map(|i| json!({
                "role": if i % 2 == 0 { "user" } else { "assistant" },
                "content": "x".repeat(1_500)
            })).collect::<Vec<_>>()
        });
        assert_eq!(
            route_request(&borderline).regime,
            RoutingRegime::SpeculativeDraft
        );

        let first_test_fail = json!({
            "model": "auto",
            "messages": [
                { "role": "user", "content": "Fix failing test" },
                { "role": "tool", "content": "AssertionError: 4 != 5" }
            ]
        });
        assert_eq!(
            route_request(&first_test_fail).regime,
            RoutingRegime::SpeculativeDraft
        );

        let second_test_fail = json!({
            "model": "auto",
            "messages": [
                { "role": "user", "content": "Fix failing test" },
                { "role": "tool", "content": "FAILED test_a" },
                { "role": "assistant", "content": "trying fix" },
                { "role": "tool", "content": "FAILED test_a" }
            ]
        });
        assert_eq!(
            route_request(&second_test_fail).regime,
            RoutingRegime::DirectStandard
        );

        // Parallel tool batch counts as 1 turn instead of N.
        let batch_req = json!({
            "model": "auto",
            "messages": [
                { "role": "system", "content": "Concise" },
                { "role": "user", "content": "Fix bug" },
                { "role": "assistant", "tool_calls": [
                    { "id": "s0", "function": { "name": "list_files", "arguments": "{}" } },
                    { "id": "s1", "function": { "name": "read_file", "arguments": "{\"path\":\"a.py\"}" } }
                ] },
                { "role": "tool", "tool_call_id": "s0", "content": "a.py" },
                { "role": "tool", "tool_call_id": "s1", "content": "1" },
                { "role": "tool", "tool_call_id": "s2", "content": "2" },
                { "role": "tool", "tool_call_id": "s3", "content": "3" },
                { "role": "tool", "tool_call_id": "s4", "content": "4" },
                { "role": "tool", "tool_call_id": "s5", "content": "5" },
                { "role": "tool", "tool_call_id": "s6", "content": "6" },
                { "role": "tool", "tool_call_id": "s7", "content": "7" }
            ]
        });
        assert_eq!(extract_request_features(&batch_req).turn_count, 4);

        // Rust unit-test assertion panic without compile error routes to SpeculativeDraft on first attempt.
        let rs_assert = json!({
            "model": "auto",
            "messages": [
                { "role": "user", "content": "Fix rounding" },
                { "role": "tool", "content": "thread 'tests::rounds' panicked at tests/r.rs:5:5:\nassertion `left == right` failed\n  left: 33\n right: 34\ntest result: FAILED. 1 passed; 1 failed" }
            ]
        });
        assert_eq!(route_request(&rs_assert).regime, RoutingRegime::SpeculativeDraft);

        // Progressing multi-suite failure (different signature) stays SpeculativeDraft.
        let progress_fail = json!({
            "model": "auto",
            "messages": [
                { "role": "user", "content": "Fix suites" },
                { "role": "tool", "content": "SUMMARY wrap=2 failed, csvline=skipped" },
                { "role": "assistant", "content": "edited wrap.py" },
                { "role": "tool", "content": "SUMMARY csvline=1 failed, versions=skipped" }
            ]
        });
        assert_eq!(route_request(&progress_fail).regime, RoutingRegime::SpeculativeDraft);
    }

    #[test]
    fn provider_cache_price_arbitrage_switches_winner_at_high_cache_hit() {
        let providers = [
            ProviderPricing {
                provider_id: "low-uncached",
                input_usd_per_mtok: 2.0,
                cached_input_usd_per_mtok: 1.5,
                output_usd_per_mtok: 8.0,
                zdr_supported: true,
            },
            ProviderPricing {
                provider_id: "deep-cache",
                input_usd_per_mtok: 3.0,
                cached_input_usd_per_mtok: 0.30,
                output_usd_per_mtok: 8.0,
                zdr_supported: true,
            },
            ProviderPricing {
                provider_id: "non-zdr-cheap",
                input_usd_per_mtok: 0.1,
                cached_input_usd_per_mtok: 0.01,
                output_usd_per_mtok: 0.5,
                zdr_supported: false,
            },
        ];
        let (cold, _) = select_cheapest_provider(&providers, 0.0, 0.05, true).unwrap();
        assert_eq!(cold.provider_id, "low-uncached");

        let (warm, eff) = select_cheapest_provider(&providers, 0.85, 0.05, true).unwrap();
        assert_eq!(warm.provider_id, "deep-cache");
        assert!(eff < 1.2, "expected deep-cache effective cost < 1.2, got {eff}");

        let (no_zdr, _) = select_cheapest_provider(&providers, 0.85, 0.05, false).unwrap();
        assert_eq!(no_zdr.provider_id, "non-zdr-cheap");

        let live = [
            UpstreamProviderEntry {
                provider_id: "cold-p".to_string(),
                endpoint_url: "https://cold.example.com/v1/chat/completions".to_string(),
                api_key: None,
                input_usd_per_mtok: 2.0,
                cached_input_usd_per_mtok: 1.5,
                output_usd_per_mtok: 8.0,
                zdr_supported: true,
            },
            UpstreamProviderEntry {
                provider_id: "warm-p".to_string(),
                endpoint_url: "https://warm.example.com/v1/chat/completions".to_string(),
                api_key: None,
                input_usd_per_mtok: 3.0,
                cached_input_usd_per_mtok: 0.30,
                output_usd_per_mtok: 8.0,
                zdr_supported: true,
            },
        ];
        assert_eq!(
            select_best_upstream_provider(&live, 0.1, 0.05, true)
                .unwrap()
                .0
                .provider_id,
            "cold-p"
        );
        assert_eq!(
            select_best_upstream_provider(&live, 0.9, 0.05, true)
                .unwrap()
                .0
                .provider_id,
            "warm-p"
        );
        assert_eq!(ReasoningBand::Minimal.openai_effort(), "minimal");
        assert_eq!(ReasoningBand::Minimal.anthropic_budget_tokens(), Some(0));
        assert_eq!(ReasoningBand::Low.anthropic_budget_tokens(), Some(1_024));
        assert_eq!(ReasoningBand::Medium.anthropic_budget_tokens(), Some(4_096));
        assert_eq!(ReasoningBand::High.anthropic_budget_tokens(), None);

        let osc = json!({
            "messages": [{ "role": "tool", "content": "<conflict_oscillation>flip</conflict_oscillation>" }]
        });
        assert_eq!(route_request(&osc).disturbance_mode, DisturbanceMode::LoopOscillation);
        let err = json!({
            "messages": [{ "role": "tool", "content": "error[E0308]: mismatched types" }]
        });
        assert_eq!(route_request(&err).disturbance_mode, DisturbanceMode::SyntaxDrift);
        let dup = json!({
            "messages": [{ "role": "tool", "content": "pub fn dup(x: i32) -> i32 { x }\npub fn dup(x: i32) -> i32 { x + 1 }\n" }]
        });
        assert_eq!(route_request(&dup).disturbance_mode, DisturbanceMode::ContractFrustration);
        let big = json!({
            "messages": [{ "role": "user", "content": "a".repeat(25_000) }]
        });
        assert_eq!(route_request(&big).disturbance_mode, DisturbanceMode::ContextPressure);
        let ok = json!({ "messages": [{ "role": "user", "content": "Rename x to y" }] });
        assert_eq!(route_request(&ok).disturbance_mode, DisturbanceMode::Nominal);
    }

    #[test]
    fn price_spread_cascade_gates_low_spread_mid_session_and_keeps_high_spread() {
        let feat_small = RequestFeatures {
            code_snippet_count: 1,
            error_severity: 0.0,
            ..Default::default()
        };
        let feat_multi = RequestFeatures {
            code_snippet_count: 4,
            error_severity: 0.5,
            ..Default::default()
        };
        // High spread (Kimi 20x output): allow clean low-severity speculative drafts,
        // block multi-bug/error/KV-prefix-thrash speculative drafts.
        assert!(!cascade_worth_speculating(
            "hf:moonshotai/Kimi-K3.1-Pro",
            "hf:zai-org/GLM-5.3-Flash",
            RoutingRegime::SpeculativeDraft,
            &feat_multi,
            true,
            5_000,
        ));
        assert!(cascade_worth_speculating(
            "hf:moonshotai/Kimi-K3.1-Pro",
            "hf:zai-org/GLM-5.3-Flash",
            RoutingRegime::SpeculativeDraft,
            &feat_small,
            false,
            900,
        ));
        // Low spread (DeepSeek-V4.1-Flash 2.4x output): allow Turn-1 PureFast single-file,
        // block mid-session switches and multi-file/error speculative drafts.
        assert!(cascade_worth_speculating(
            "hf:deepseek-ai/DeepSeek-V4.1-Flash-1214",
            "hf:zai-org/GLM-5.3-Flash",
            RoutingRegime::PureFast,
            &feat_small,
            false,
            900,
        ));
        assert!(!cascade_worth_speculating(
            "hf:deepseek-ai/DeepSeek-V4.1-Flash-1214",
            "hf:zai-org/GLM-5.3-Flash",
            RoutingRegime::PureFast,
            &feat_small,
            true,
            900,
        ));
        assert!(!cascade_worth_speculating(
            "hf:deepseek-ai/DeepSeek-V4.1-Flash-1214",
            "hf:zai-org/GLM-5.3-Flash",
            RoutingRegime::SpeculativeDraft,
            &feat_multi,
            false,
            3_000,
        ));
    }

    #[test]
    fn noisy_debug_output_does_not_force_deep_cue_and_log_guard_is_low_spread_only() {
        let noisy_prompt = json!({
            "messages": [{ "role": "user", "content": "run_tests.py prints a very large amount of debug output. Fix the failing suites." }]
        });
        let f_noisy = extract_request_features(&noisy_prompt);
        assert_eq!(f_noisy.deep_cue_score, 0.0);

        let real_debug = json!({
            "messages": [{ "role": "user", "content": "Please debug the race condition in the worker pool." }]
        });
        let f_real = extract_request_features(&real_debug);
        assert!(f_real.deep_cue_score >= 0.5);

        let log_feat = RequestFeatures {
            has_log_or_traceback: true,
            ..Default::default()
        };
        assert!(!cascade_worth_speculating(
            "hf:deepseek-ai/DeepSeek-V4.1-Flash-1214",
            "hf:zai-org/GLM-5.3-Flash",
            RoutingRegime::PureFast,
            &log_feat,
            false,
            800,
        ));
        assert!(cascade_worth_speculating(
            "hf:moonshotai/Kimi-K3.1-Pro",
            "hf:zai-org/GLM-5.3-Flash",
            RoutingRegime::PureFast,
            &log_feat,
            false,
            800,
        ));

        // Multi-file PureFast is still gated out on low-spread models once a real assistant turn occurred.
        let multi_pure = RequestFeatures {
            code_snippet_count: 4,
            ..Default::default()
        };
        assert!(!cascade_worth_speculating(
            "hf:deepseek-ai/DeepSeek-V4.1-Flash-1214",
            "hf:zai-org/GLM-5.3-Flash",
            RoutingRegime::PureFast,
            &multi_pure,
            true,
            900,
        ));
    }

    #[test]
    fn tiny_cascade_router_respects_oracle_and_spread_guards() {
        let req = json!({
            "messages": [{ "role": "user", "content": "fix traceback\nTraceback (most recent call last):\nKeyError: 'x'" }]
        });
        let (t_safe, _) = route_with_tiny_cascade(
            &req,
            "hf:deepseek-ai/DeepSeek-V4.1-Flash-1214",
            "hf:zai-org/GLM-5.3-Flash",
            false,
            true,
            true,
            2,
            2500,
        );
        assert_eq!(t_safe, aessence::tiny_models::TierDecision::Tier2FrontierApi);

        let simple = json!({ "messages": [{ "role": "user", "content": "rename helper" }] });
        let (t_opt, _) = route_with_tiny_cascade(
            &simple,
            "hf:moonshotai/Kimi-K3.1-Pro",
            "hf:zai-org/GLM-5.3-Flash",
            true,
            false,
            false,
            0,
            200,
        );
        assert_ne!(t_opt, aessence::tiny_models::TierDecision::Tier2FrontierApi);
    }

    #[test]
    fn high_spread_cascade_blocks_multi_bug_traceback_and_kv_prefix_thrash() {
        let feat_multi_tb = RequestFeatures {
            has_log_or_traceback: true,
            code_snippet_count: 5,
            ..Default::default()
        };
        assert!(!cascade_worth_speculating(
            "hf:moonshotai/Kimi-K3.1-Pro",
            "hf:zai-org/GLM-5.3-Flash",
            RoutingRegime::SpeculativeDraft,
            &feat_multi_tb,
            false,
            800,
        ));
        let feat_small = RequestFeatures {
            code_snippet_count: 1,
            ..Default::default()
        };
        assert!(!cascade_worth_speculating(
            "hf:moonshotai/Kimi-K3.1-Pro",
            "hf:zai-org/GLM-5.3-Flash",
            RoutingRegime::SpeculativeDraft,
            &feat_small,
            true,
            4_000,
        ));
        assert!(cascade_worth_speculating(
            "hf:moonshotai/Kimi-K3.1-Pro",
            "hf:zai-org/GLM-5.3-Flash",
            RoutingRegime::PureFast,
            &feat_small,
            false,
            800,
        ));
    }

    #[test]
    fn post_green_summary_turn_routes_to_fast_tier_even_on_long_sessions() {
        let mut msgs = vec![json!({ "role": "user", "content": "Fix all bugs across modules." })];
        for i in 0..12 {
            msgs.push(json!({
                "role": "assistant",
                "tool_calls": [{ "id": format!("e{i}"), "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"m.py\",\"old_string\":\"a\",\"new_string\":\"b\"}" } }]
            }));
            msgs.push(json!({ "role": "tool", "tool_call_id": format!("e{i}"), "content": "ok" }));
        }
        msgs.push(json!({
            "role": "assistant",
            "tool_calls": [{ "id": "b1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"python3 -m unittest -q\"}" } }]
        }));
        msgs.push(json!({ "role": "tool", "tool_call_id": "b1", "content": "[exit 0]\nRan 42 tests in 0.01s\nOK" }));
        let req = json!({ "messages": msgs });
        let dec = route_request(&req);
        assert!(dec.use_fast, "post-green summary should route to fast tier: {dec:?}");
        assert_eq!(dec.regime, RoutingRegime::PureFast);
        assert_eq!(dec.reasoning_band, ReasoningBand::Minimal);
    }

    #[test]
    fn greenfield_impl_with_visible_tests_routes_to_fast_tier_on_first_attempt() {
        let req = json!({
            "messages": [
                { "role": "user", "content": "Implement roman.py functions that raise NotImplementedError so test_roman.py passes." },
                { "role": "assistant", "tool_calls": [
                    { "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"roman.py\"}" } },
                    { "id": "r2", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"test_roman.py\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "r1", "content": "def to_roman(n): raise NotImplementedError" },
                { "role": "tool", "tool_call_id": "r2", "content": "def test_basic(): assert to_roman(1) == 'I'" }
            ]
        });
        let dec = route_request(&req);
        assert!(dec.use_fast, "expected Tier-1 speculation for greenfield impl with tests: {dec:?}");
        assert_eq!(dec.regime, RoutingRegime::PureFast);
        assert_eq!(dec.reasoning_band, ReasoningBand::Low);
    }

    #[test]
    fn spec_guided_first_draft_routes_to_fast_tier_and_abstains_after_failure() {
        let req = json!({
            "messages": [
                { "role": "user", "content": "Fix the bugs in analyze.py following FORMAT.md." },
                { "role": "assistant", "tool_calls": [
                    { "id": "call_scout_0", "type": "function", "function": { "name": "list_files", "arguments": "{}" } },
                    { "id": "call_scout_1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"FORMAT.md\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "call_scout_0", "content": "FORMAT.md\nanalyze.py\ntest_analyze.py" },
                { "role": "tool", "tool_call_id": "call_scout_1", "content": "# Format spec" }
            ]
        });
        let dec = route_request(&req);
        assert!(dec.use_fast, "expected Tier-1 speculation for spec-guided Turn 1: {dec:?}");
        assert_eq!(dec.regime, RoutingRegime::PureFast);

        let mut failed = req;
        failed["messages"].as_array_mut().unwrap().push(json!({
            "role": "tool",
            "tool_call_id": "b1",
            "content": "FAILED (failures=1)\nAssertionError: 1 != 2"
        }));
        let f_after = extract_request_features(&failed);
        assert!(!is_spec_guided_first_draft(&failed, &f_after));
    }

    #[test]
    fn spec_guided_first_draft_abstains_on_cli_conventions_prompt() {
        let req = json!({
            "messages": [
                { "role": "user", "content": "Complete `inventory_cli.py`: `main(argv, out=None)` follows `CONVENTIONS.md`. Write the tests yourself." },
                { "role": "assistant", "tool_calls": [
                    { "id": "s0", "type": "function", "function": { "name": "list_files", "arguments": "{}" } },
                    { "id": "s1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"CONVENTIONS.md\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "s0", "content": "CONVENTIONS.md\ninventory_cli.py\ntest_inventory.py" },
                { "role": "tool", "tool_call_id": "s1", "content": "# Conventions" }
            ]
        });
        let f = extract_request_features(&req);
        assert!(!is_spec_guided_first_draft(&req, &f));
    }

    #[test]
    fn route_request_escalates_rust_and_complex_cli_tasks_to_standard() {
        let cli_req = json!({
            "messages": [
                { "role": "user", "content": "Complete `inventory_cli.py`: `main(argv, out=None)` follows `CONVENTIONS.md`. Write the tests yourself." },
                { "role": "assistant", "tool_calls": [
                    { "id": "s0", "type": "function", "function": { "name": "list_files", "arguments": "{}" } }
                ]},
                { "role": "tool", "tool_call_id": "s0", "content": "CONVENTIONS.md\ninventory_cli.py" }
            ]
        });
        let dec_cli = route_request(&cli_req);
        assert!(!dec_cli.use_fast && dec_cli.regime == RoutingRegime::DirectStandard, "{dec_cli:?}");

        let rs_req = json!({
            "messages": [
                { "role": "user", "content": "Implement `parse` in `src/lib.rs`." },
                { "role": "assistant", "tool_calls": [
                    { "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"src/lib.rs\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "r1", "content": "pub fn parse() { todo!() }" }
            ]
        });
        let dec_rs = route_request(&rs_req);
        assert!(!dec_rs.use_fast && dec_rs.regime == RoutingRegime::DirectStandard, "{dec_rs:?}");
    }

    #[test]
    fn trajectory_voe_detects_unexpected_regression_and_escalates_before_repeat_loop() {
        let req = json!({
            "messages": [
                { "role": "user", "content": "Fix the bug in app.py." },
                { "role": "assistant", "tool_calls": [{ "id": "b1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"pytest -q\"}" } }] },
                { "role": "tool", "tool_call_id": "b1", "content": "FAILED test_a.py::test_1" },
                { "role": "assistant", "tool_calls": [{ "id": "e1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"app.py\",\"old_string\":\"a\",\"new_string\":\"b\"}" } }] },
                { "role": "tool", "tool_call_id": "e1", "content": "ok" },
                { "role": "assistant", "tool_calls": [{ "id": "b2", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"pytest -q\"}" } }] },
                { "role": "tool", "tool_call_id": "b2", "content": "FAILED test_a.py::test_1\nFAILED test_a.py::test_2\nFAILED test_a.py::test_3\nSyntaxError: bad syntax" }
            ]
        });
        let traj = extract_trajectory_steps(&req);
        assert!(traj.len() >= 2);
        let dec = route_request(&req);
        assert!(!dec.use_fast && dec.regime == RoutingRegime::DirectStandard, "{dec:?}");
        assert_eq!(dec.reasoning_band, ReasoningBand::High);
    }

    #[test]
    fn trajectory_voe_keeps_monotone_converging_session_nominal() {
        let req = json!({
            "messages": [
                { "role": "user", "content": "Fix the bug in app.py." },
                { "role": "assistant", "tool_calls": [{ "id": "b1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"pytest -q\"}" } }] },
                { "role": "tool", "tool_call_id": "b1", "content": "FAILED test_a.py::test_1\nFAILED test_a.py::test_2" },
                { "role": "assistant", "tool_calls": [{ "id": "e1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"app.py\",\"old_string\":\"a\",\"new_string\":\"b\"}" } }] },
                { "role": "tool", "tool_call_id": "e1", "content": "ok" },
                { "role": "assistant", "tool_calls": [{ "id": "b2", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"pytest -q\"}" } }] },
                { "role": "tool", "tool_call_id": "b2", "content": "[exit 0]\n2 passed" }
            ]
        });
        let traj = extract_trajectory_steps(&req);
        let rep = world_model().trajectory_voe_surprise(
            &traj[..traj.len() - 1],
            &traj[traj.len() - 1].state,
            0.08,
        );
        assert!(!rep.is_violation, "converging session should not violate VoE: {rep:?}");
    }

    #[test]
    fn cascade_speculates_on_turn1_pure_fast_with_multiple_snippets_only_before_real_assistant() {
        let feat_small = RequestFeatures {
            code_snippet_count: 2,
            ..RequestFeatures::default()
        };
        assert!(cascade_worth_speculating(
            "hf:deepseek-ai/DeepSeek-V4.1-Flash-1214",
            "hf:zai-org/GLM-5.3-Flash",
            RoutingRegime::PureFast,
            &feat_small,
            false,
            1_500,
        ));
        assert!(!cascade_worth_speculating(
            "hf:deepseek-ai/DeepSeek-V4.1-Flash-1214",
            "hf:zai-org/GLM-5.3-Flash",
            RoutingRegime::PureFast,
            &feat_small,
            true,
            1_500,
        ));
        let feat_large = RequestFeatures {
            code_snippet_count: 4,
            ..RequestFeatures::default()
        };
        assert!(!cascade_worth_speculating(
            "hf:deepseek-ai/DeepSeek-V4.1-Flash-1214",
            "hf:zai-org/GLM-5.3-Flash",
            RoutingRegime::PureFast,
            &feat_large,
            false,
            2_500,
        ));
        assert!(cascade_worth_speculating(
            "hf:moonshotai/Kimi-K3.1-Pro",
            "hf:zai-org/GLM-5.3-Flash",
            RoutingRegime::PureFast,
            &feat_large,
            false,
            2_500,
        ));
    }

    #[test]
    fn post_green_summary_abstains_on_uncovered_suite_and_high_risk_cli() {
        let req_uncovered = serde_json::json!({
            "messages": [
                { "role": "user", "content": "Complete `inventory_cli.py`: `main(argv, out=None)`. A test file `test_cli.py` will be run; write the tests yourself. Follow `CONVENTIONS.md`." },
                { "role": "assistant", "tool_calls": [{ "id": "e1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"inventory_cli.py\",\"old_string\":\"a\",\"new_string\":\"b\"}" } }] },
                { "role": "tool", "tool_call_id": "e1", "content": "ok" },
                { "role": "assistant", "tool_calls": [{ "id": "b1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"python3 -m unittest -q\"}" } }] },
                { "role": "tool", "tool_call_id": "b1", "content": "[exit 0]\nRan 8 tests in 0.01s\nOK" }
            ]
        });
        assert!(!is_post_green_summary_turn(&req_uncovered));
        let dec = route_request(&req_uncovered);
        assert!(!dec.use_fast, "uncovered high-risk CLI must stay on standard tier: {dec:?}");
    }

    #[test]
    fn large_repo_listing_escalates_to_standard() {
        let listing = (0..45)
            .map(|i| format!("src/pkg/mod_{i:02}.py"))
            .collect::<Vec<_>>()
            .join("\n");
        let req = serde_json::json!({
            "messages": [
                { "role": "user", "content": "Fix option parsing edge case." },
                { "role": "assistant", "tool_calls": [{ "id": "l1", "type": "function", "function": { "name": "list_files", "arguments": "{}" } }] },
                { "role": "tool", "tool_call_id": "l1", "content": listing }
            ]
        });
        let dec = route_request(&req);
        assert!(!dec.use_fast, "large repo listing (>40 files) must escalate to standard tier: {dec:?}");
    }

    #[test]
    fn large_repo_spec_guided_prompt_still_escalates_to_standard() {
        let listing = (0..45)
            .map(|i| format!("src/click/mod_{i:02}.py"))
            .collect::<Vec<_>>()
            .join("\n");
        let req = serde_json::json!({
            "messages": [
                { "role": "user", "content": "Accept a non-string value after an optional-value option" },
                { "role": "assistant", "tool_calls": [
                    { "id": "l1", "type": "function", "function": { "name": "list_files", "arguments": "{}" } },
                    { "id": "r1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"CHANGES.md\"}" } },
                    { "id": "r2", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"tests/test_options.py\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "l1", "content": listing },
                { "role": "tool", "tool_call_id": "r1", "content": "# Changes\n" },
                { "role": "tool", "tool_call_id": "r2", "content": "def test_opt(): pass\n" }
            ]
        });
        let dec = route_request(&req);
        assert!(!dec.use_fast, "large repo spec-guided draft must escalate to standard tier: {dec:?}");
    }

    #[test]
    fn greenfield_impl_survives_turn0_scout_and_turn1_boot_with_notimplemented_traceback() {
        let req_turn2 = serde_json::json!({
            "messages": [
                { "role": "system", "content": "Be concise." },
                { "role": "user", "content": "`roman.py` has two functions that raise NotImplementedError. Implement them so that `test_roman.py` passes." },
                { "role": "assistant", "tool_calls": [{ "id": "call_scout_0", "type": "function", "function": { "name": "list_files", "arguments": "{}" } }] },
                { "role": "tool", "tool_call_id": "call_scout_0", "content": "roman.py\ntest_roman.py" },
                { "role": "assistant", "tool_calls": [
                    { "id": "call_boot_0", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"python3 -m unittest -q\"}" } },
                    { "id": "call_boot_1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"roman.py\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "call_boot_0", "content": "[exit 1]\nTraceback (most recent call last):\n  File \"roman.py\", line 5, in to_roman\n    raise NotImplementedError\nNotImplementedError" },
                { "role": "tool", "tool_call_id": "call_boot_1", "content": "def to_roman(n):\n    raise NotImplementedError\n" }
            ]
        });
        let feat = extract_request_features(&req_turn2);
        assert_eq!(feat.turn_count, 6);
        assert!(is_greenfield_impl_with_tests(&req_turn2, &feat));
        let dec = route_request(&req_turn2);
        assert!(dec.use_fast, "post-bootstrap greenfield stub must route to fast tier: {dec:?}");

        let mut after_llm = req_turn2;
        after_llm["messages"].as_array_mut().unwrap().push(serde_json::json!({
            "role": "assistant",
            "tool_calls": [{ "id": "call_llm_1", "type": "function", "function": { "name": "edit_file", "arguments": "{\"path\":\"roman.py\",\"old_string\":\"a\",\"new_string\":\"b\"}" } }]
        }));
        let feat2 = extract_request_features(&after_llm);
        assert!(!is_greenfield_impl_with_tests(&after_llm, &feat2));
    }

    #[test]
    fn read_file_test_contents_and_bootstrap_turns_do_not_poison_router() {
        let req = serde_json::json!({
            "messages": [
                { "role": "system", "content": "Be concise." },
                { "role": "user", "content": "Complete `helper.py` so `test_helper.py` passes." },
                { "role": "assistant", "tool_calls": [{ "id": "call_scout_0", "type": "function", "function": { "name": "list_files", "arguments": "{}" } }] },
                { "role": "tool", "tool_call_id": "call_scout_0", "content": "helper.py\ntest_helper.py" },
                { "role": "assistant", "tool_calls": [
                    { "id": "call_boot_0", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"python3 -m unittest -q\"}" } },
                    { "id": "call_boot_1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"test_helper.py\"}" } }
                ]},
                { "role": "tool", "tool_call_id": "call_boot_0", "content": "[exit 1]\nTraceback (most recent call last):\n  File \"helper.py\", line 2, in f\n    raise NotImplementedError\nNotImplementedError" },
                { "role": "tool", "tool_call_id": "call_boot_1", "content": "def test_bad():\n    assert False\n    # AssertionError SyntaxError FAILED\n" }
            ]
        });
        let feat = extract_request_features(&req);
        assert_eq!(feat.error_severity, 0.0, "read_file test source must not set error_severity: {feat:?}");
        assert!(extract_trajectory_steps(&req).is_empty(), "synthetic bootstrap turns must emit 0 trajectory steps");
        let dec = route_request(&req);
        assert!(dec.use_fast && dec.regime == RoutingRegime::PureFast, "expected PureFast: {dec:?}");
    }

    #[test]
    fn warm_standard_price_gate_and_high_spread_turn1_spec() {
        assert!(warm_standard_beats_cold_fast(
            "hf:deepseek-ai/DeepSeek-V4.1-Flash",
            "hf:zai-org/GLM-5.3-Flash"
        ));
        assert!(!warm_standard_beats_cold_fast(
            "hf:moonshotai/Kimi-K3.1-Pro",
            "hf:zai-org/GLM-5.3-Flash"
        ));

        let feats = RequestFeatures {
            error_severity: 0.55,
            ..RequestFeatures::default()
        };
        assert!(cascade_worth_speculating(
            "hf:moonshotai/Kimi-K3.1-Pro",
            "hf:zai-org/GLM-5.3-Flash",
            RoutingRegime::SpeculativeDraft,
            &feats,
            false,
            1_500
        ));
        assert!(!cascade_worth_speculating(
            "hf:deepseek-ai/DeepSeek-V4.1-Flash",
            "hf:zai-org/GLM-5.3-Flash",
            RoutingRegime::SpeculativeDraft,
            &feats,
            false,
            1_500
        ));
    }

    #[test]
    fn architect_editor_split_triggers_only_on_high_spread_turn1_high_risk_codegen() {
        let req = serde_json::json!({
            "tools": [
                { "type": "function", "function": { "name": "edit_file", "parameters": { "type": "object", "properties": {} } } }
            ],
            "messages": [
                { "role": "user", "content": "Implement the CLI in `inventory_cli.py` using `argv`." },
                { "role": "assistant", "tool_calls": [{ "id": "call_scout_0", "type": "function", "function": { "name": "list_files", "arguments": "{}" } }] },
                { "role": "tool", "tool_call_id": "call_scout_0", "content": "inventory_cli.py\nCONVENTIONS.md\ntest_cli.py" }
            ]
        });
        let f = extract_request_features(&req);
        assert!(is_high_risk_fast_tier_task(&req));
        assert!(should_run_architect_editor_split(
            &req,
            "hf:moonshotai/Kimi-K3.1-Pro",
            "hf:zai-org/GLM-5.3-Flash",
            &f,
            true,
            false
        ));
        assert!(!should_run_architect_editor_split(
            &req,
            "hf:deepseek-ai/DeepSeek-V4.1-Flash",
            "hf:zai-org/GLM-5.3-Flash",
            &f,
            true,
            false
        ));
        assert!(should_run_architect_editor_split(
            &req,
            "hf:moonshotai/Kimi-K3.1-Pro",
            "local-gpu",
            &f,
            true,
            true
        ));
        let mut f_big = f.clone();
        f_big.total_chars = 12_001;
        assert!(!should_run_architect_editor_split(
            &req,
            "hf:moonshotai/Kimi-K3.1-Pro",
            "hf:zai-org/GLM-5.3-Flash",
            &f_big,
            true,
            false
        ));
        let req_rs = serde_json::json!({
            "tools": [
                { "type": "function", "function": { "name": "edit_file", "parameters": { "type": "object", "properties": {} } } }
            ],
            "messages": [
                { "role": "user", "content": "Implement the parser in `src/lib.rs` and run cargo test." },
                { "role": "assistant", "tool_calls": [{ "id": "call_scout_0", "type": "function", "function": { "name": "list_files", "arguments": "{}" } }] },
                { "role": "tool", "tool_call_id": "call_scout_0", "content": "Cargo.toml\nsrc/lib.rs" }
            ]
        });
        let f_rs = extract_request_features(&req_rs);
        assert!(!should_run_architect_editor_split(
            &req_rs,
            "hf:moonshotai/Kimi-K3.1-Pro",
            "local-gpu",
            &f_rs,
            true,
            true
        ));
        assert!(!should_run_architect_editor_split(
            &req,
            "hf:moonshotai/Kimi-K3.1-Pro",
            "hf:zai-org/GLM-5.3-Flash",
            &f,
            false,
            false
        ));
    }
}
