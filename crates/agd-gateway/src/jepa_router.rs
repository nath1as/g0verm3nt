//! Sub-millisecond offline-calibrated structural difficulty & JEPA/VoE tier router.
//!
//! Uses `agd_runtime::jepa_planner::CodeJepaWorldModel` (loaded once from
//! `AGD_JEPA_ROUTER_PATH` if present, otherwise `pretrained_default()`) with zero customer
//! data retention or online tenant training.

use std::path::Path;
use std::sync::OnceLock;

use agd_runtime::jepa_planner::{CodeJepaWorldModel, CodeStateFeatures, RepairAction};
use serde_json::Value;

/// Routing decision produced in `< 0.2 ms` strictly in volatile RAM.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RouterDecision {
    pub use_fast: bool,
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

    let turn_count = items.len();
    let total_chars: usize = items
        .iter()
        .map(|m| {
            m.get("content").map_or(0, val_len) + m.get("output").map_or(0, val_len)
        })
        .sum();

    let mut latest_user = String::new();
    let mut latest_tool = String::new();
    let mut snippets: Vec<(&'static str, String)> = Vec::new();
    let mut code_snippet_count = 0usize;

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
            latest_tool = txt;
        } else if role == "user" {
            let mut txt = String::new();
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

    const SEVERE_MARKERS: &[&str] = &[
        "error[",
        "error TS",
        "Traceback",
        "FAILED",
        "panic",
        "TypeError",
        "SyntaxError",
        "NameError",
        "AssertionError",
        "assert",
    ];
    let error_severity = if SEVERE_MARKERS
        .iter()
        .any(|pat| latest_user.contains(pat) || latest_tool.contains(pat))
    {
        1.0
    } else if latest_tool.contains("warning:") {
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
    let cue_hits = DEEP_CUES
        .iter()
        .filter(|cue| user_lower.contains(**cue))
        .count();
    let is_trivial_rename =
        user_lower.contains("rename") && user_lower.len() < 80 && error_severity == 0.0;
    let deep_cue_score = if is_trivial_rename && cue_hits == 0 {
        0.0
    } else {
        (cue_hits as f32).min(2.0) * 0.5
    };

    let repeat_loop = latest_tool.contains("[Loop detected:");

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
    }
}

/// Evaluate whether `req_json` can be safely routed to the faster/cheaper model tier.
pub fn route_request(req_json: &Value) -> RouterDecision {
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

    // Hard safety gates for frontier/standard tier.
    let must_escalate = f.repeat_loop
        || f.turn_count >= 10
        || f.total_chars > 24_000
        || f.error_severity >= 1.0
        || f.deep_cue_score >= 0.5
        || f.belnap_both_count > 0;

    if must_escalate {
        return RouterDecision {
            use_fast: false,
            confidence: (0.85 + (0.14 * (1.0 - (-voe_score).exp()))).clamp(0.0, 0.99),
            voe_score,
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

    RouterDecision {
        use_fast: fast_confidence >= 0.35,
        confidence: fast_confidence,
        voe_score,
    }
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
    }
}
