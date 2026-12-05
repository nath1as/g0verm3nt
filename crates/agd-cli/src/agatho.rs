//! Plain-text renderers for `agd context` and `agd agatho` (the layouts of GOLEM-UX.md 4.3 and
//! AGATHO-METRICS.md section 5, without colour).

use agd_proto::{AgathoReport, AgathoWindow, FigureKind};

/// `6200` -> `6.2k`, `128000` -> `128k`, `950` -> `950`.
pub fn fmt_tokens(n: u64) -> String {
    if n < 1000 {
        n.to_string()
    } else if n < 100_000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else if n < 1_000_000 {
        format!("{}k", (n as f64 / 1000.0).round() as u64)
    } else {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    }
}

fn fmt_chars(n: u64) -> String {
    fmt_tokens(n)
}

fn fmt_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else if ms < 3_600_000 {
        format!("{}m {:02}s", ms / 60_000, (ms % 60_000) / 1000)
    } else {
        format!("{}h {:02}m", ms / 3_600_000, (ms % 3_600_000) / 60_000)
    }
}

fn fmt_usd(v: f64) -> String {
    if v != 0.0 && v.abs() < 0.0001 {
        format!("${v:.6}")
    } else {
        format!("${v:.4}")
    }
}

fn reason_words(reason: &str) -> &str {
    match reason {
        "free_ttl_expired" => "cache expired",
        "free_wake" => "wake",
        "free_focus_switch" => "focus switch",
        "free_model_switch" => "model switch",
        "free_clean" => "untrusted content dropped",
        "hard_security_ejection" => "security",
        "hard_context_margin" => "context margin",
        "hard_file_diff_drift" => "files changed",
        "hysteresis_waste" | "hysteresis" => "memory churn",
        other => other,
    }
}

/// The `/context` block.
pub fn render_context(
    budget_tokens: u64,
    used_tokens: u64,
    parts: &[agd_proto::ContextPart],
    last_rebase: Option<&agd_proto::ContextRebase>,
    last_cache_hit_pct: Option<f64>,
    untrusted_sources: u32,
    estimated: bool,
    split_estimated: bool,
) -> String {
    let tilde = if estimated { "~" } else { "" };
    let part_tilde = if split_estimated { "~" } else { "" };
    let pct = if budget_tokens > 0 {
        (used_tokens as f64 * 100.0 / budget_tokens as f64).round() as u64
    } else {
        0
    };
    let mut out = format!(
        " context · {tilde}{pct}% of {} tokens\n",
        fmt_tokens(budget_tokens)
    );
    let width = 30usize;
    let filled = if budget_tokens > 0 {
        ((used_tokens as f64 / budget_tokens as f64) * width as f64).round() as usize
    } else {
        0
    }
    .min(width);
    out.push_str(&format!(
        "   {}{}\n",
        "█".repeat(filled),
        "░".repeat(width - filled)
    ));
    for p in parts {
        out.push_str(&format!("   {:<24} {part_tilde}{}\n", p.label, fmt_tokens(p.tokens)));
    }
    let rebuilt = match last_rebase {
        Some(r) => format!(
            "last rebuilt {} ago ({})",
            fmt_ms(r.age_ms),
            reason_words(&r.reason)
        ),
        None => "not rebuilt since start".to_string(),
    };
    let hit = match last_cache_hit_pct {
        Some(h) => format!("cache hit {}% on the last call", h.round() as u64),
        None => "no call yet".to_string(),
    };
    out.push_str(&format!(" {rebuilt} · {hit}\n"));
    if untrusted_sources == 0 {
        out.push_str(" untrusted content: none\n");
    } else {
        out.push_str(&format!(" untrusted content: {untrusted_sources} source(s)\n"));
    }
    out
}

/// A saving in percent (positive = cheaper than the baseline, as on the wire) in words:
/// `64% less`, `28% more`, `the same` when exactly equal, `<1% less` or `<1% more` when a
/// difference rounds to nothing.
pub fn saving_words(percent_saved: f64) -> String {
    if percent_saved == 0.0 || percent_saved.is_nan() {
        return "the same".to_string();
    }
    let rounded = percent_saved.abs().round() as u64;
    let amount = if rounded == 0 { "<1%".to_string() } else { format!("{rounded}%") };
    let direction = if percent_saved > 0.0 { "less" } else { "more" };
    format!("{amount} {direction}")
}

fn ratio(n: u64, of: u64) -> String {
    format!("{n} of {of}")
}

fn pct_opt(v: Option<f64>) -> String {
    v.map_or("-".to_string(), |p| format!("{}%", p.round() as i64))
}

fn two_cols(left: &[String], right: &[String], left_width: usize) -> String {
    let mut out = String::new();
    for i in 0..left.len().max(right.len()) {
        let l = left.get(i).map_or("", String::as_str);
        let r = right.get(i).map_or("", String::as_str);
        if r.is_empty() {
            out.push_str(l.trim_end());
        } else {
            out.push_str(&format!("{l:<left_width$}{r}"));
        }
        out.push('\n');
    }
    out
}

/// The `/agatho` report as plain text.
pub fn render_agatho(r: &AgathoReport) -> String {
    let span = match (r.first_ms, r.last_ms) {
        (Some(f), Some(l)) if l > f => format!(" · {}", fmt_ms(l - f)),
        _ => String::new(),
    };
    let mut out = format!(
        " agatho · {} · {} calls · {} turns{span}\n\n",
        r.window.as_str(),
        r.calls,
        r.turns
    );

    let c = &r.cost;
    let mut cost_col = vec![
        "COST".to_string(),
        format!("  billed            {}", fmt_usd(c.billed_usd)),
        format!("  input             {} tokens", fmt_tokens(c.input_tokens)),
        format!("  cached read       {} tokens", fmt_tokens(c.cached_read_tokens)),
        format!("  output            {} tokens", fmt_tokens(c.output_tokens)),
    ];
    if let Some(source) = &c.price_source {
        cost_col.push(format!("  prices            {source}"));
    }
    let k = &r.cache;
    let triggers = if k.rebases_by_trigger.is_empty() {
        String::new()
    } else {
        format!(
            " ({})",
            k.rebases_by_trigger
                .iter()
                .map(|t| format!("{} {}", reason_words(&t.trigger), t.count))
                .collect::<Vec<_>>()
                .join(" · ")
        )
    };
    let cache_col = vec![
        "CACHE".to_string(),
        format!("  hit rate           {}", pct_opt(k.hit_rate_pct)),
        format!("  after a rebase     {}", pct_opt(k.after_rebase_hit_pct)),
        format!("  rebases            {}{triggers}", k.rebases),
    ];
    out.push_str(&two_cols(&cost_col, &cache_col, 40));
    out.push('\n');

    let s = &r.savings;
    out.push_str("SAVINGS  est. vs an append-only harness with caching\n");
    if s.figures.is_empty() {
        out.push_str("  no estimate for this window\n");
    }
    for f in &s.figures {
        let kind = match f.kind {
            FigureKind::Measured => "",
            FigureKind::Estimated => "est. ",
            FigureKind::Verified => "verified ",
        };
        let detail = if f.unit == "usd" {
            format!("  ({} vs {})", fmt_usd(f.actual), fmt_usd(f.baseline))
        } else {
            String::new()
        };
        let words = saving_words(f.percent);
        let than = if words == "the same" {
            ""
        } else if f.name.ends_with("vs_uncached") {
            " than an uncached append-only harness"
        } else {
            " than an append-only harness"
        };
        out.push_str(&format!(
            "  {:<17} {kind}{words}{than}{detail}\n",
            f.name.replace('_', " "),
        ));
    }
    out.push_str(&format!("  based on {} call(s)", s.calls));
    if s.small_sample {
        out.push_str("; fewer than 50 replayed parent calls, treat as indicative");
    }
    out.push('\n');
    if !s.assumptions.is_empty() {
        out.push_str(&format!("  assumptions: {}\n", s.assumptions.join(" · ")));
    }
    out.push('\n');

    let x = &r.context;
    let q = &r.quality;
    let mut ctx_col = vec![
        "CONTEXT".to_string(),
        format!(
            "  tool output trimmed   {} → {} chars",
            fmt_chars(x.tool_output_raw_chars),
            fmt_chars(x.tool_output_kept_chars)
        ),
        format!("  re-read after trim    {}", ratio(x.rereads_after_elision, x.elided_outputs)),
        format!("  overflow recoveries   {}", x.overflow_recoveries),
    ];
    if x.delta_answers > 0 {
        ctx_col.push(format!("  repeats as deltas     {}", x.delta_answers));
    }
    let mut quality_col = vec![
        "QUALITY SIGNALS".to_string(),
        format!("  turns completed      {}", ratio(q.turns_completed, q.turns)),
        format!("  tool errors          {}", ratio(q.tool_errors, q.tool_calls)),
        format!("  edit failures        {}", ratio(q.edits_attempted - q.edits_applied, q.edits_attempted)),
        format!("  verify passed        {}", ratio(q.verify_passed, q.verify_runs)),
        format!("  interventions        {}", q.interventions),
    ];
    if q.malformed_tool_calls > 0 || q.repaired_tool_calls > 0 {
        let repaired = if q.repaired_tool_calls > 0 {
            format!(" ({} repaired)", q.repaired_tool_calls)
        } else {
            String::new()
        };
        quality_col.push(format!("  malformed tool calls {}{repaired}", q.malformed_tool_calls));
    }
    out.push_str(&two_cols(&ctx_col, &quality_col, 40));
    out.push('\n');

    let l = &r.latency;
    let lat = |m: Option<u64>, p: Option<u64>| match (m, p) {
        (Some(m), Some(p)) => format!("{} median · {} p95", fmt_ms(m), fmt_ms(p)),
        _ => "-".to_string(),
    };
    let lat_col = vec![
        "LATENCY".to_string(),
        format!("  first token   {}", lat(l.first_token_median_ms, l.first_token_p95_ms)),
        format!("  turn          {}", lat(l.turn_median_ms, l.turn_p95_ms)),
    ];
    let ver_col = match &r.verified {
        Some(v) => vec![
            "VERIFIED".to_string(),
            format!("  {} · {} · {} tasks", v.date, v.model, v.tasks),
            format!(
                "  cost {} [{}, {}] · solve {:+.1} pts [{:+.1}, {:+.1}]",
                saving_words(v.cost_saving_pct),
                saving_words(v.cost_saving_ci[0]),
                saving_words(v.cost_saving_ci[1]),
                v.solve_diff_pts,
                v.solve_diff_ci[0],
                v.solve_diff_ci[1]
            ),
            format!(
                "  claim {}",
                match v.detail.as_ref().map(|d| d.verdict.as_str()).filter(|d| !d.is_empty()) {
                    Some("inconclusive") => "inconclusive",
                    _ if v.claim_supported => "supported",
                    _ => "not supported",
                }
            ),
        ],
        None => vec![
            "VERIFIED".to_string(),
            "  none yet: run `agd eval` (see docs)".to_string(),
        ],
    };
    out.push_str(&two_cols(&lat_col, &ver_col, 40));

    if r.apperception.iter().any(|d| d.asked > 0 || d.outcomes > 0) {
        out.push_str("\nAPPERCEPTION  the small decider, per question\n");
        for d in r.apperception.iter().filter(|d| d.asked > 0 || d.outcomes > 0) {
            let misses = if d.deadline_misses > 0 {
                format!(" ({} deadline misses)", d.deadline_misses)
            } else {
                String::new()
            };
            out.push_str(&format!(
                "  {:<11} {} asked · rules {} · model {} · fallback {}{misses} · {}\n",
                d.kind,
                d.asked,
                d.by_rules,
                d.by_model,
                d.by_fallback,
                lat(d.latency_median_ms, d.latency_p95_ms),
            ));
            if d.outcomes > 0 {
                out.push_str(&format!(
                    "              outcomes {}: completed {} · tool errors {} · stop-blocked {} · interventions {} · re-runs {}\n",
                    d.outcomes,
                    d.completed,
                    d.with_tool_errors,
                    d.with_stop_blocked,
                    d.with_interventions,
                    d.reruns,
                ));
            }
        }
    }

    if !r.notes.is_empty() {
        out.push('\n');
        for n in &r.notes {
            out.push_str(&format!(" note: {n}\n"));
        }
    }
    out
}

/// Parse a `--window` value.
pub fn parse_window(s: &str) -> Option<AgathoWindow> {
    AgathoWindow::parse(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_proto::{ContextPart, ContextRebase};

    #[test]
    fn token_formatting() {
        assert_eq!(fmt_tokens(950), "950");
        assert_eq!(fmt_tokens(6200), "6.2k");
        assert_eq!(fmt_tokens(128_000), "128k");
    }

    #[test]
    fn context_block_matches_the_spec_layout() {
        let parts: Vec<ContextPart> = [
            ("instructions", 6200),
            ("tools", 4100),
            ("memory", 11800),
            ("conversation", 18300),
            ("files and tool results", 12400),
        ]
        .iter()
        .map(|(l, t)| ContextPart { label: (*l).into(), tokens: *t })
        .collect();
        let text = render_context(
            128_000,
            52_800,
            &parts,
            Some(&ContextRebase { age_ms: 14 * 60_000, reason: "free_ttl_expired".into() }),
            Some(71.0),
            0,
            false,
            true,
        );
        assert!(text.starts_with(" context · 41% of 128k tokens\n"), "{text}");
        // The total is provider-reported (no `~`), the split is estimated (`~` on each part).
        assert!(text.contains("   instructions             ~6.2k\n"), "{text}");
        assert!(text.contains("   files and tool results   ~12.4k\n"), "{text}");
        assert!(text.contains("last rebuilt 14m 00s ago (cache expired) · cache hit 71% on the last call"));
        assert!(text.ends_with(" untrusted content: none\n"));
        let est = render_context(128_000, 52_800, &parts, None, None, 2, true, true);
        assert!(est.contains("~41%"));
        let exact = render_context(128_000, 52_800, &parts, None, None, 0, false, false);
        assert!(exact.contains("   instructions             6.2k\n") && !exact.contains('~'), "{exact}");
        assert!(est.contains("untrusted content: 2 source(s)"));
    }

    #[test]
    fn savings_are_worded_not_signed() {
        for (percent, words) in [
            (64.0, "64% less"),
            (-28.0, "28% more"),
            (0.0, "the same"),
            (0.3, "<1% less"),
            (-0.4, "<1% more"),
            (99.6, "100% less"),
            (-27.6, "28% more"),
        ] {
            assert_eq!(saving_words(percent), words, "{percent}");
        }
    }

    fn report_with(figs: &[(&str, f64, f64, f64, &str)]) -> AgathoReport {
        let mut r: AgathoReport = serde_json::from_value(serde_json::json!({
            "window": "day", "generated_ms": 0, "calls": 3, "turns": 1,
            "cost": {"billed_usd": 0.0, "input_tokens": 0, "cached_read_tokens": 0, "cache_write_tokens": 0,
                     "output_tokens": 0, "reasoning_tokens": 0, "pricing_known": true, "by_role": []},
            "cache": {"rebases": 0, "rebases_by_trigger": []},
            "context": {"tool_output_raw_chars": 0, "tool_output_kept_chars": 0, "elided_outputs": 0,
                        "rereads_after_elision": 0, "overflow_recoveries": 0, "avg_prompt_tokens": 0},
            "savings": {"figures": [], "actual_mind_usd": 0.0, "excluded_calls": 0, "excluded_usd": 0.0,
                        "calls": 3, "turns": 1, "small_sample": true, "assumptions": []},
            "quality": {"turns": 1, "turns_completed": 1, "turns_blocked": 0, "turns_failed": 0, "turns_overflowed": 0,
                        "tool_calls": 0, "tool_errors": 0, "tools": [], "edits_attempted": 0, "edits_applied": 0,
                        "edit_drift": 0, "edit_hashline_mismatch": 0, "verify_runs": 0, "verify_passed": 0,
                        "stop_blocked_retries": 0, "steers": 0, "approvals_asked": 0, "approvals_denied": 0,
                        "interventions": 0, "overflow_recoveries": 0},
            "latency": {}, "per_model": [], "notes": []
        }))
        .unwrap();
        r.savings.figures = figs
            .iter()
            .map(|(name, percent, actual, baseline, unit)| agd_proto::SavingFigure {
                name: (*name).into(),
                kind: FigureKind::Estimated,
                percent: *percent,
                actual: *actual,
                baseline: *baseline,
                unit: (*unit).into(),
            })
            .collect();
        r
    }

    #[test]
    fn the_cost_block_names_the_price_source_when_the_report_has_one() {
        let mut r = report_with(&[]);
        assert!(!render_agatho(&r).contains("prices  "));
        r.cost.price_source = Some("live catalogue 2026-12-01".into());
        assert!(render_agatho(&r).contains("  prices            live catalogue 2026-12-01"));
    }

    #[test]
    fn the_savings_lines_use_words_in_text_output() {
        let more = render_agatho(&report_with(&[
            ("cost", -30.30, 0.0043, 0.0033, "usd"),
            ("input_tokens", -12.0, 1120.0, 1000.0, "tokens"),
        ]));
        assert!(
            more.contains("  cost              est. 30% more than an append-only harness  ($0.0043 vs $0.0033)\n"),
            "{more}"
        );
        assert!(more.contains("  input tokens      est. 12% more than an append-only harness\n"), "{more}");
        let less = render_agatho(&report_with(&[
            ("cost", 64.0, 0.0012, 0.0033, "usd"),
            ("cost_vs_uncached", 80.0, 0.0012, 0.006, "usd"),
            ("input_tokens", 0.0, 1000.0, 1000.0, "tokens"),
        ]));
        assert!(less.contains("  cost              est. 64% less than an append-only harness  ($0.0012 vs $0.0033)\n"), "{less}");
        assert!(less.contains("  cost vs uncached  est. 80% less than an uncached append-only harness"), "{less}");
        assert!(less.contains("  input tokens      est. the same\n"), "{less}");
        for text in [&more, &less] {
            assert!(!text.contains("+") && !text.contains("−") && !text.contains("-6"), "{text}");
        }
    }

    #[test]
    fn delta_answers_and_malformed_calls_show_in_text_output_only_when_non_zero() {
        let mut r = report_with(&[]);
        let plain = render_agatho(&r);
        assert!(!plain.contains("repeats as deltas") && !plain.contains("malformed"), "{plain}");
        r.context.delta_answers = 4;
        r.quality.malformed_tool_calls = 2;
        r.quality.repaired_tool_calls = 1;
        let text = render_agatho(&r);
        assert!(text.contains("repeats as deltas     4"), "{text}");
        assert!(text.contains("malformed tool calls 2 (1 repaired)"), "{text}");
    }

    #[test]
    fn the_apperception_block_shows_in_text_output_only_when_non_zero() {
        // A report from a daemon that predates the field reads as "nothing asked".
        let mut r = report_with(&[]);
        assert!(r.apperception.is_empty());
        let plain = render_agatho(&r);
        assert!(!plain.contains("APPERCEPTION"), "{plain}");
        let json = serde_json::to_string(&r).unwrap();
        assert!(!json.contains("apperception"), "skipped when empty: {json}");

        r.apperception = vec![agd_proto::DecisionKindSection {
            kind: "route".into(),
            asked: 12,
            by_rules: 10,
            by_model: 1,
            by_fallback: 1,
            deadline_misses: 1,
            latency_median_ms: Some(3),
            latency_p95_ms: Some(900),
            outcomes: 11,
            completed: 10,
            with_tool_errors: 2,
            reruns: 1,
            ..agd_proto::DecisionKindSection::default()
        }];
        let text = render_agatho(&r);
        assert!(text.contains("APPERCEPTION"), "{text}");
        assert!(text.contains("route"), "{text}");
        assert!(text.contains("12 asked · rules 10 · model 1 · fallback 1 (1 deadline misses)"), "{text}");
        assert!(text.contains("outcomes 11: completed 10 · tool errors 2 · stop-blocked 0 · interventions 0 · re-runs 1"), "{text}");
    }
}
