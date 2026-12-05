//! `/agatho` and `/context`: the state of the agatho overlay and the pure text of both.
//!
//! Wording mirrors the plain-text renderer of `agd agatho` / `agd context`: savings are worded
//! (`est. 68% less than an append-only harness`), never signed, and every estimated figure is
//! marked `est.` (AGATHO-METRICS.md section 1). Nothing here reads a clock or does I/O.

use agd_client::ContextSnapshot;
use agd_proto::{AgathoReport, AgathoWindow, FigureKind, MIN_CONFIDENT_CALLS};
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::markdown::{text_width, wrap_plain};
use crate::theme::Theme;

/// What the agatho overlay holds: the window asked for and where the answer is.
#[derive(Debug, Clone)]
pub struct AgathoView {
    pub window: AgathoWindow,
    pub state: AgathoState,
}

#[derive(Debug, Clone)]
pub enum AgathoState {
    /// The request is out.
    Loading,
    Ready(Box<AgathoReport>),
    Failed(String),
}

/// The window after `w`: turn, hour, day, week, all, turn, ...
pub fn next_window(w: AgathoWindow) -> AgathoWindow {
    let all = AgathoWindow::ALL;
    let i = all.iter().position(|x| *x == w).unwrap_or(0);
    all[(i + 1) % all.len()]
}

/// The five windows with a short description, for completion after `/agatho `.
pub const WINDOW_CHOICES: &[(&str, &str)] = &[
    ("turn", "the most recent turn"),
    ("hour", "the last 60 minutes"),
    ("day", "the last 24 hours (default)"),
    ("week", "the last 7 days"),
    ("all", "everything recorded"),
];

// ---------------------------------------------------------------------------- formatting

/// `6200` -> `6.2k`, `128000` -> `128k`, `950` -> `950`.
pub fn fmt_tokens(n: u64) -> String {
    let text = if n < 1000 {
        n.to_string()
    } else if n < 100_000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else if n < 1_000_000 {
        format!("{}k", (n as f64 / 1000.0).round() as u64)
    } else {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    };
    // `41.0k` reads as `41k`.
    text.replace(".0k", "k").replace(".0M", "M")
}

fn fmt_ms(ms: u64) -> String {
    if ms < 100 {
        format!("{ms}ms")
    } else if ms < 10_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else if ms < 60_000 {
        format!("{}s", (ms as f64 / 1000.0).round() as u64)
    } else if ms < 3_600_000 {
        format!("{}m {:02}s", ms / 60_000, (ms % 60_000) / 1000)
    } else {
        format!("{}h {:02}m", ms / 3_600_000, (ms % 3_600_000) / 60_000)
    }
}

pub(crate) fn fmt_usd(v: f64) -> String {
    if v != 0.0 && v.abs() < 0.0001 {
        format!("${v:.6}")
    } else {
        format!("${v:.4}")
    }
}

/// A saving in percent (positive = cheaper than the baseline, as on the wire) in words:
/// `64% less`, `28% more`, `the same`, `<1% less` / `<1% more` when it rounds to nothing.
pub fn saving_words(percent_saved: f64) -> String {
    if percent_saved == 0.0 || percent_saved.is_nan() {
        return "the same".to_string();
    }
    let rounded = percent_saved.abs().round() as u64;
    let amount = if rounded == 0 {
        "<1%".to_string()
    } else {
        format!("{rounded}%")
    };
    let direction = if percent_saved > 0.0 { "less" } else { "more" };
    format!("{amount} {direction}")
}

/// A difference in percentage points in words: `3.0 pts better`, `2.0 pts worse`, `level`.
fn points_words(pts: f64) -> String {
    if pts == 0.0 || pts.is_nan() {
        return "level".to_string();
    }
    let dir = if pts > 0.0 { "better" } else { "worse" };
    format!("{:.1} pts {dir}", pts.abs())
}

/// The plain words for a rebase trigger kind; unknown kinds as given, underscores replaced.
pub fn reason_words(reason: &str) -> String {
    match reason {
        "free_ttl_expired" => "cache expired".into(),
        "free_wake" => "wake".into(),
        "free_focus_switch" => "focus switch".into(),
        "free_model_switch" => "model switch".into(),
        "free_clean" => "untrusted content dropped".into(),
        "hard_security_ejection" => "security".into(),
        "hard_context_margin" => "context margin".into(),
        "hard_file_diff_drift" => "files changed".into(),
        "hysteresis_waste" | "hysteresis" => "memory churn".into(),
        other => other.replace('_', " "),
    }
}

fn age_words(ms: u64) -> String {
    let s = ms / 1000;
    if s < 10 {
        "just now".to_string()
    } else if s < 60 {
        format!("{s} s ago")
    } else if s < 3600 {
        format!("{} min ago", s / 60)
    } else if s < 86_400 {
        format!("{} h ago", s / 3600)
    } else {
        format!("{} days ago", s / 86_400)
    }
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn ratio(n: u64, of: u64) -> String {
    format!("{n} of {of}")
}

fn pct_opt(v: Option<f64>) -> String {
    v.map_or("-".to_string(), |p| format!("{}%", p.round() as i64))
}

// ---------------------------------------------------------------------------- /context

/// The `/context` block (GOLEM-UX.md 4.3) as plain lines for the transcript.
pub fn context_lines(c: &ContextSnapshot, ascii: bool) -> Vec<String> {
    let tilde = if c.estimated { "~" } else { "" };
    let part_tilde = if c.split_estimated { "~" } else { "" };
    let pct = if c.budget_tokens > 0 {
        (c.used_tokens as f64 * 100.0 / c.budget_tokens as f64).round() as u64
    } else {
        0
    };
    let mut out = vec![format!(
        " context · {tilde}{pct}% of {} tokens",
        fmt_tokens(c.budget_tokens)
    )];
    let width = 30usize;
    let filled = if c.budget_tokens > 0 {
        ((c.used_tokens as f64 / c.budget_tokens as f64) * width as f64).round() as usize
    } else {
        0
    }
    .min(width);
    let (on, off) = if ascii { ("#", "-") } else { ("█", "░") };
    out.push(format!(
        "   {}{}",
        on.repeat(filled),
        off.repeat(width - filled)
    ));
    for p in &c.parts {
        out.push(format!(
            "   {:<23}{:>6}",
            p.label,
            format!("{part_tilde}{}", fmt_tokens(p.tokens))
        ));
    }
    let rebuilt = match &c.last_rebase {
        Some(r) => format!(
            "last rebuilt {} ({})",
            age_words(r.age_ms),
            reason_words(&r.reason)
        ),
        None => "not rebuilt since start".to_string(),
    };
    let hit = match c.last_cache_hit_pct {
        Some(h) => format!("cache hit {}% on the last call", h.round() as u64),
        None => "no call yet".to_string(),
    };
    out.push(format!(" {rebuilt} · {hit}"));
    out.push(match c.untrusted_sources {
        0 => " untrusted content: none".to_string(),
        n => format!(
            " untrusted content: {}",
            plural(n.into(), "source", "sources")
        ),
    });
    out
}

// ---------------------------------------------------------------------------- /agatho overlay

fn heading(text: &str, note: Option<&str>, theme: &Theme) -> Line<'static> {
    let mut spans = vec![Span::styled(text.to_string(), theme.bold())];
    if let Some(n) = note {
        spans.push(Span::styled(format!("  {n}"), theme.dim()));
    }
    Line::from(spans)
}

/// `  label  value`, the value wrapped under itself to `width` columns.
fn kv(label: &str, label_w: usize, value: &str, width: usize, vstyle: Style) -> Vec<Line<'static>> {
    let prefix = format!("  {label:<label_w$} ");
    let room = width.saturating_sub(text_width(&prefix)).max(8);
    wrap_plain(value, room)
        .into_iter()
        .enumerate()
        .map(|(i, part)| {
            let head = if i == 0 {
                prefix.clone()
            } else {
                " ".repeat(text_width(&prefix))
            };
            Line::from(vec![Span::raw(head), Span::styled(part, vstyle)])
        })
        .collect()
}

/// Indented prose wrapped to `width`.
fn prose(text: &str, indent: usize, width: usize, style: Style) -> Vec<Line<'static>> {
    let pad = " ".repeat(indent);
    wrap_plain(text, width.saturating_sub(indent).max(8))
        .into_iter()
        .map(|l| Line::from(Span::styled(format!("{pad}{l}"), style)))
        .collect()
}

fn line_width(l: &Line<'_>) -> usize {
    l.spans.iter().map(|s| text_width(&s.content)).sum()
}

/// Two blocks side by side; the left one padded to `left_w` columns.
fn side_by_side(
    left: Vec<Line<'static>>,
    right: Vec<Line<'static>>,
    left_w: usize,
) -> Vec<Line<'static>> {
    let n = left.len().max(right.len());
    let mut l = left.into_iter();
    let mut r = right.into_iter();
    (0..n)
        .map(|_| {
            let mut spans: Vec<Span<'static>> = Vec::new();
            let lw = match l.next() {
                Some(line) => {
                    let w = line_width(&line);
                    spans.extend(line.spans);
                    w
                }
                None => 0,
            };
            if let Some(line) = r.next() {
                spans.push(Span::raw(" ".repeat(left_w.saturating_sub(lw) + 2)));
                spans.extend(line.spans);
            }
            Line::from(spans)
        })
        .collect()
}

fn cost_block(r: &AgathoReport, w: usize, theme: &Theme) -> Vec<Line<'static>> {
    let c = &r.cost;
    let plain = Style::new();
    let mut out = vec![heading("COST", None, theme)];
    out.extend(kv("billed", 16, &fmt_usd(c.billed_usd), w, plain));
    out.extend(kv(
        "input",
        16,
        &format!("{} tokens", fmt_tokens(c.input_tokens)),
        w,
        plain,
    ));
    out.extend(kv(
        "cached read",
        16,
        &format!("{} tokens", fmt_tokens(c.cached_read_tokens)),
        w,
        plain,
    ));
    out.extend(kv(
        "output",
        16,
        &format!("{} tokens", fmt_tokens(c.output_tokens)),
        w,
        plain,
    ));
    if let Some(source) = &c.price_source {
        out.extend(kv("prices", 16, source, w, theme.dim()));
    }
    out
}

fn cache_block(r: &AgathoReport, w: usize, theme: &Theme) -> Vec<Line<'static>> {
    let k = &r.cache;
    let plain = Style::new();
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
    let mut out = vec![heading("CACHE", None, theme)];
    out.extend(kv("hit rate", 16, &pct_opt(k.hit_rate_pct), w, plain));
    out.extend(kv(
        "after a rebase",
        16,
        &pct_opt(k.after_rebase_hit_pct),
        w,
        plain,
    ));
    out.extend(kv(
        "rebases",
        16,
        &format!("{}{triggers}", k.rebases),
        w,
        plain,
    ));
    out
}

fn savings_block(r: &AgathoReport, w: usize, theme: &Theme) -> Vec<Line<'static>> {
    let s = &r.savings;
    let mut out = vec![heading(
        "SAVINGS",
        Some("est. vs an append-only harness with caching"),
        theme,
    )];
    if s.figures.is_empty() {
        out.push(Line::from(Span::styled(
            "  no estimate for this window",
            theme.dim(),
        )));
    }
    for f in &s.figures {
        let words = saving_words(f.percent);
        let than = if words == "the same" {
            ""
        } else if f.name.ends_with("vs_uncached") {
            " than an uncached append-only harness"
        } else {
            " than an append-only harness"
        };
        let detail = if f.unit == "usd" {
            format!(" ({} vs {})", fmt_usd(f.actual), fmt_usd(f.baseline))
        } else {
            String::new()
        };
        let (kind, kind_style) = match f.kind {
            FigureKind::Measured => ("", Style::new()),
            FigureKind::Estimated => ("est. ", theme.accent()),
            FigureKind::Verified => ("verified ", theme.ok()),
        };
        let label = f.name.replace('_', " ");
        let prefix = format!("  {label:<17} ");
        let room = w.saturating_sub(text_width(&prefix)).max(8);
        let text = format!("{kind}{words}{than}{detail}");
        for (i, part) in wrap_plain(&text, room).into_iter().enumerate() {
            let head = if i == 0 {
                prefix.clone()
            } else {
                " ".repeat(text_width(&prefix))
            };
            let mut spans = vec![Span::raw(head)];
            match (i, part.strip_prefix(kind)) {
                (0, Some(rest)) if !kind.is_empty() => {
                    spans.push(Span::styled(kind.to_string(), kind_style));
                    spans.push(Span::raw(rest.to_string()));
                }
                _ => spans.push(Span::raw(part)),
            }
            out.push(Line::from(spans));
        }
    }
    let mut basis = format!("  based on {}", plural(s.calls, "call", "calls"));
    if s.small_sample {
        basis.push_str(&format!(
            "; fewer than {MIN_CONFIDENT_CALLS} replayed parent calls, treat as indicative"
        ));
    }
    let basis_style = if s.small_sample {
        theme.warn()
    } else {
        theme.dim()
    };
    out.extend(prose(&basis, 0, w, basis_style));
    if !s.assumptions.is_empty() {
        out.extend(prose(
            &format!("assumptions: {}", s.assumptions.join(" · ")),
            2,
            w,
            theme.dim(),
        ));
    }
    out
}

fn context_block(r: &AgathoReport, w: usize, theme: &Theme) -> Vec<Line<'static>> {
    let x = &r.context;
    let plain = Style::new();
    let mut out = vec![heading("CONTEXT", None, theme)];
    out.extend(kv(
        "tool output trimmed",
        20,
        &format!(
            "{} → {} chars",
            fmt_tokens(x.tool_output_raw_chars),
            fmt_tokens(x.tool_output_kept_chars)
        ),
        w,
        plain,
    ));
    out.extend(kv(
        "re-read after trim",
        20,
        &ratio(x.rereads_after_elision, x.elided_outputs),
        w,
        plain,
    ));
    out.extend(kv(
        "overflow recoveries",
        20,
        &x.overflow_recoveries.to_string(),
        w,
        plain,
    ));
    if x.delta_answers > 0 {
        out.extend(kv(
            "repeats as deltas",
            20,
            &x.delta_answers.to_string(),
            w,
            plain,
        ));
    }
    out
}

fn quality_block(r: &AgathoReport, w: usize, theme: &Theme) -> Vec<Line<'static>> {
    let q = &r.quality;
    let plain = Style::new();
    let mut out = vec![heading("QUALITY SIGNALS", None, theme)];
    out.extend(kv(
        "turns completed",
        17,
        &ratio(q.turns_completed, q.turns),
        w,
        plain,
    ));
    out.extend(kv(
        "tool errors",
        17,
        &ratio(q.tool_errors, q.tool_calls),
        w,
        plain,
    ));
    out.extend(kv(
        "edit failures",
        17,
        &ratio(
            q.edits_attempted.saturating_sub(q.edits_applied),
            q.edits_attempted,
        ),
        w,
        plain,
    ));
    out.extend(kv(
        "verify passed",
        17,
        &ratio(q.verify_passed, q.verify_runs),
        w,
        plain,
    ));
    out.extend(kv(
        "interventions",
        17,
        &q.interventions.to_string(),
        w,
        plain,
    ));
    if q.malformed_tool_calls > 0 || q.repaired_tool_calls > 0 {
        let repaired = if q.repaired_tool_calls > 0 {
            format!(" ({} repaired)", q.repaired_tool_calls)
        } else {
            String::new()
        };
        out.extend(kv(
            "malformed tool calls",
            20,
            &format!("{}{repaired}", q.malformed_tool_calls),
            w,
            plain,
        ));
    }
    out
}

fn latency_block(r: &AgathoReport, w: usize, theme: &Theme) -> Vec<Line<'static>> {
    let l = &r.latency;
    let lat = |m: Option<u64>, p: Option<u64>| match (m, p) {
        (Some(m), Some(p)) => format!("{} median · {} p95", fmt_ms(m), fmt_ms(p)),
        _ => "-".to_string(),
    };
    let mut out = vec![heading("LATENCY", None, theme)];
    out.extend(kv(
        "first token",
        12,
        &lat(l.first_token_median_ms, l.first_token_p95_ms),
        w,
        Style::new(),
    ));
    out.extend(kv(
        "turn",
        12,
        &lat(l.turn_median_ms, l.turn_p95_ms),
        w,
        Style::new(),
    ));
    out
}

/// The small decider, per question kind. Empty (no heading either) when nothing was asked.
fn apperception_block(r: &AgathoReport, w: usize, theme: &Theme) -> Vec<Line<'static>> {
    let kinds: Vec<_> = r.apperception.iter().filter(|d| d.asked > 0 || d.outcomes > 0).collect();
    if kinds.is_empty() {
        return Vec::new();
    }
    let lat = |m: Option<u64>, p: Option<u64>| match (m, p) {
        (Some(m), Some(p)) => format!("{} median · {} p95", fmt_ms(m), fmt_ms(p)),
        _ => "-".to_string(),
    };
    let mut out = vec![heading("APPERCEPTION", Some("the small decider"), theme)];
    for d in kinds {
        let misses = if d.deadline_misses > 0 {
            format!(" ({} deadline misses)", d.deadline_misses)
        } else {
            String::new()
        };
        out.extend(kv(
            &d.kind,
            12,
            &format!(
                "{} asked · rules {} · model {} · fallback {}{misses} · {}",
                d.asked,
                d.by_rules,
                d.by_model,
                d.by_fallback,
                lat(d.latency_median_ms, d.latency_p95_ms)
            ),
            w,
            Style::new(),
        ));
        if d.outcomes > 0 {
            out.extend(kv(
                "",
                12,
                &format!(
                    "outcomes {}: completed {} · tool errors {} · stop-blocked {} · interventions {} · re-runs {}",
                    d.outcomes,
                    d.completed,
                    d.with_tool_errors,
                    d.with_stop_blocked,
                    d.with_interventions,
                    d.reruns
                ),
                w,
                Style::new(),
            ));
        }
    }
    out
}

fn verified_block(r: &AgathoReport, w: usize, theme: &Theme) -> Vec<Line<'static>> {
    let mut out = vec![heading("VERIFIED", None, theme)];
    let Some(v) = &r.verified else {
        out.extend(prose("none yet: run agd eval", 2, w, theme.dim()));
        return out;
    };
    out.extend(prose(
        &format!("{} · {}", v.date, v.model),
        2,
        w,
        Style::new(),
    ));
    out.extend(prose(
        &format!("{} tasks × {} repeats", v.tasks, v.repeats),
        2,
        w,
        Style::new(),
    ));
    let pct = |x: f64| format!("{}%", (x * 100.0).round() as i64);
    out.extend(kv(
        "solve rate",
        11,
        &format!(
            "{} vs {} for the plain loop ({} [{}, {}])",
            pct(v.solve_rate_a),
            pct(v.solve_rate_b),
            points_words(v.solve_diff_pts),
            points_words(v.solve_diff_ci[0]),
            points_words(v.solve_diff_ci[1]),
        ),
        w,
        Style::new(),
    ));
    out.extend(kv(
        "cost",
        11,
        &format!(
            "{} [{}, {}]",
            saving_words(v.cost_saving_pct),
            saving_words(v.cost_saving_ci[0]),
            saving_words(v.cost_saving_ci[1]),
        ),
        w,
        Style::new(),
    ));
    let (text, style) = if v.claim_supported {
        (
            format!("supported (no worse than {:.0} pts)", v.margin_pts),
            theme.ok(),
        )
    } else {
        ("not supported".to_string(), theme.warn())
    };
    out.extend(kv("claim", 11, &text, w, style));
    out
}

/// The body of the agatho overlay: title and lines. `inner_w` is the usable width; `two_col`
/// puts COST beside CACHE, CONTEXT beside QUALITY SIGNALS and LATENCY beside VERIFIED.
pub fn overlay_lines(
    view: &AgathoView,
    inner_w: usize,
    two_col: bool,
    theme: &Theme,
) -> (String, Vec<Line<'static>>) {
    let window = view.window.as_str();
    match &view.state {
        AgathoState::Loading => (
            format!(" agatho · {window} "),
            vec![Line::from(Span::styled(
                format!("loading{}", theme.glyphs.ellipsis),
                theme.dim(),
            ))],
        ),
        AgathoState::Failed(msg) => {
            let mut lines = prose(msg, 0, inner_w, theme.error());
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(
                "r try again · w another window · q close",
                theme.dim(),
            )));
            (format!(" agatho · {window} "), lines)
        }
        AgathoState::Ready(r) => {
            let title = format!(
                " agatho · {} · {} · {} ",
                r.window.as_str(),
                plural(r.calls, "call", "calls"),
                plural(r.turns, "turn", "turns")
            );
            let mut out: Vec<Line<'static>> = Vec::new();
            if r.calls == 0 {
                out.push(Line::from(Span::styled(
                    "nothing recorded in this window",
                    theme.dim(),
                )));
                out.push(Line::default());
            }
            let col_w = inner_w.saturating_sub(2) / 2;
            let pair = |l: fn(&AgathoReport, usize, &Theme) -> Vec<Line<'static>>,
                        rr: fn(&AgathoReport, usize, &Theme) -> Vec<Line<'static>>|
             -> Vec<Line<'static>> {
                if two_col {
                    side_by_side(l(r, col_w, theme), rr(r, col_w, theme), col_w)
                } else {
                    let mut v = l(r, inner_w, theme);
                    v.push(Line::default());
                    v.extend(rr(r, inner_w, theme));
                    v
                }
            };
            out.extend(pair(cost_block, cache_block));
            out.push(Line::default());
            out.extend(savings_block(r, inner_w, theme));
            out.push(Line::default());
            out.extend(pair(context_block, quality_block));
            out.push(Line::default());
            out.extend(pair(latency_block, verified_block));
            let decider = apperception_block(r, inner_w, theme);
            if !decider.is_empty() {
                out.push(Line::default());
                out.extend(decider);
            }
            if !r.notes.is_empty() {
                out.push(Line::default());
                for n in &r.notes {
                    out.extend(prose(&format!("note: {n}"), 0, inner_w, theme.dim()));
                }
            }
            (title, out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_cycle_in_order_and_wrap() {
        let mut w = AgathoWindow::Day;
        let mut seen = Vec::new();
        for _ in 0..5 {
            w = next_window(w);
            seen.push(w.as_str());
        }
        assert_eq!(seen, ["week", "all", "turn", "hour", "day"]);
    }

    #[test]
    fn savings_are_words_not_signs() {
        assert_eq!(saving_words(68.0), "68% less");
        assert_eq!(saving_words(-28.0), "28% more");
        assert_eq!(saving_words(0.0), "the same");
        assert_eq!(saving_words(0.2), "<1% less");
        assert_eq!(saving_words(-0.2), "<1% more");
    }

    #[test]
    fn reasons_are_plain_words_and_unknown_ones_lose_their_underscores() {
        assert_eq!(reason_words("free_ttl_expired"), "cache expired");
        assert_eq!(reason_words("hard_file_diff_drift"), "files changed");
        assert_eq!(reason_words("brand_new_kind"), "brand new kind");
    }

    #[test]
    fn token_counts_are_compact() {
        assert_eq!(fmt_tokens(950), "950");
        assert_eq!(fmt_tokens(6200), "6.2k");
        assert_eq!(fmt_tokens(128_000), "128k");
        assert_eq!(fmt_tokens(196_000), "196k");
        assert_eq!(fmt_tokens(1_000_000), "1M");
        assert_eq!(fmt_tokens(41_000), "41k");
    }
}
