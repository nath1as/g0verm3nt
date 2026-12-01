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
) -> String {
    let tilde = if estimated { "~" } else { "" };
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
        out.push_str(&format!("   {:<24} {tilde}{}\n", p.label, fmt_tokens(p.tokens)));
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
    let cost_col = vec![
        "COST".to_string(),
        format!("  billed            {}", fmt_usd(c.billed_usd)),
        format!("  input             {} tokens", fmt_tokens(c.input_tokens)),
        format!("  cached read       {} tokens", fmt_tokens(c.cached_read_tokens)),
        format!("  output            {} tokens", fmt_tokens(c.output_tokens)),
    ];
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
            format!("   ({} vs {})", fmt_usd(f.actual), fmt_usd(f.baseline))
        } else {
            String::new()
        };
        out.push_str(&format!(
            "  {:<17} {kind}{:+.0}%{detail}\n",
            f.name.replace('_', " "),
            -f.percent
        ));
    }
    out.push_str(&format!("  based on {} call(s)", s.calls));
    if s.small_sample {
        out.push_str("; fewer than 50, treat as indicative");
    }
    out.push('\n');
    if !s.assumptions.is_empty() {
        out.push_str(&format!("  assumptions: {}\n", s.assumptions.join(" · ")));
    }
    out.push('\n');

    let x = &r.context;
    let q = &r.quality;
    let ctx_col = vec![
        "CONTEXT".to_string(),
        format!(
            "  tool output trimmed   {} → {} chars",
            fmt_chars(x.tool_output_raw_chars),
            fmt_chars(x.tool_output_kept_chars)
        ),
        format!("  re-read after trim    {}", ratio(x.rereads_after_elision, x.elided_outputs)),
        format!("  overflow recoveries   {}", x.overflow_recoveries),
    ];
    let quality_col = vec![
        "QUALITY SIGNALS".to_string(),
        format!("  turns completed      {}", ratio(q.turns_completed, q.turns)),
        format!("  tool errors          {}", ratio(q.tool_errors, q.tool_calls)),
        format!("  edit failures        {}", ratio(q.edits_attempted - q.edits_applied, q.edits_attempted)),
        format!("  verify passed        {}", ratio(q.verify_passed, q.verify_runs)),
        format!("  interventions        {}", q.interventions),
    ];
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
                "  cost {:+.0}% [{:+.0}, {:+.0}] · solve {:+.1} pts [{:+.1}, {:+.1}]",
                -v.cost_saving_pct, -v.cost_saving_ci[1], -v.cost_saving_ci[0], v.solve_diff_pts,
                v.solve_diff_ci[0], v.solve_diff_ci[1]
            ),
            format!(
                "  claim {}",
                if v.claim_supported { "supported" } else { "not supported" }
            ),
        ],
        None => vec![
            "VERIFIED".to_string(),
            "  none yet: run `agd eval` (see docs)".to_string(),
        ],
    };
    out.push_str(&two_cols(&lat_col, &ver_col, 40));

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
        );
        assert!(text.starts_with(" context · 41% of 128k tokens\n"), "{text}");
        assert!(text.contains("   instructions             6.2k\n"), "{text}");
        assert!(text.contains("   files and tool results   12.4k\n"), "{text}");
        assert!(text.contains("last rebuilt 14m 00s ago (cache expired) · cache hit 71% on the last call"));
        assert!(text.ends_with(" untrusted content: none\n"));
        let est = render_context(128_000, 52_800, &parts, None, None, 2, true);
        assert!(est.contains("~41%"));
        assert!(est.contains("untrusted content: 2 source(s)"));
    }
}
