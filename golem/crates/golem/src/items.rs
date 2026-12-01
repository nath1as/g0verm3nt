//! Turns one transcript item into styled, width-wrapped terminal lines.
//!
//! Every line starts with the one-column left margin. Text that came from the server is
//! scrubbed of control characters first: a hostile text must not be able to move the cursor
//! or change the terminal's state.

use agd_proto::{
    NoticeKind, SubmitQueueMode, ToolStatus, TranscriptItem, TurnOutcome, UsageReport,
};
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::markdown::{render_markdown, text_width, wrap_plain, wrap_spans_marked};
use crate::rowmark::{self, Mark};
use crate::theme::Theme;

/// Longest local-output block shown without unfolding.
pub const LOCAL_FOLD_LINES: usize = 30;

/// Replace control and bidi-override characters (keeping newlines and tabs).
pub fn scrub(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\n' => '\n',
            '\t' => ' ',
            c if c.is_control() => '?',
            '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}' => '?',
            c => c,
        })
        .collect()
}

fn truncate(text: &str, width: usize, ellipsis: &str) -> String {
    if text_width(text) <= width {
        return text.to_string();
    }
    let keep = width.saturating_sub(text_width(ellipsis));
    let mut out = String::new();
    let mut w = 0;
    for ch in text.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw > keep {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push_str(ellipsis);
    out
}

/// `{"path":"src/x.rs"}` shows as `src/x.rs`; several fields as `k=v, k=v`. Anything that is not
/// a JSON object (or was cut at 200 characters) is shown as it is.
pub fn compact_args(preview: &str) -> String {
    let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(preview)
    else {
        return flat(preview);
    };
    let show = |v: &serde_json::Value| match v {
        serde_json::Value::String(s) => flat(s),
        other => other.to_string(),
    };
    match map.len() {
        0 => String::new(),
        1 => map.values().next().map(show).unwrap_or_default(),
        _ => map
            .iter()
            .map(|(k, v)| format!("{k}={}", show(v)))
            .collect::<Vec<_>>()
            .join(", "),
    }
}

fn margin() -> Span<'static> {
    rowmark::gutter(Span::raw(" "))
}

type Row = (Vec<Span<'static>>, Mark);

/// Wrap one paragraph of spans; the first row stands for itself, the rest continue it.
fn wrapped(spans: &[Span<'static>], width: usize) -> Vec<Row> {
    wrap_spans_marked(spans, width)
}

/// `first` before the first line of `body` and `rest_indent` columns of space before the rest.
fn prefixed(first: Vec<Span<'static>>, body: Vec<Row>, indent: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    for (i, (spans, mark)) in body.into_iter().enumerate() {
        let mut line = vec![margin()];
        if i == 0 {
            line.extend(first.iter().cloned().map(rowmark::gutter));
        } else {
            line.push(rowmark::gutter(Span::raw(" ".repeat(indent))));
        }
        line.extend(spans);
        out.push(rowmark::marked(Line::from(line), mark));
    }
    if out.is_empty() {
        let mut line = vec![margin()];
        line.extend(first.into_iter().map(rowmark::gutter));
        out.push(Line::from(line));
    }
    out
}

fn tag_prefix(text: &str, source: &str) -> (Option<String>, String) {
    // A leading `[tag] ` is shown dim; when the text carries it already it is not printed twice.
    let tag = text
        .strip_prefix('[')
        .and_then(|rest| rest.split_once("] "))
        .filter(|(t, _)| !t.is_empty() && t.len() <= 32 && !t.contains(char::is_whitespace));
    match tag {
        Some((t, rest)) => (Some(format!("[{t}] ")), rest.to_string()),
        None if source != "user" && !source.is_empty() => {
            (Some(format!("[{source}] ")), text.to_string())
        }
        None => (None, text.to_string()),
    }
}

pub fn user_lines(
    text: &str,
    source: &str,
    mode: SubmitQueueMode,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let text = scrub(text);
    let (tag, rest) = tag_prefix(&text, &scrub(source));
    let glyph = if mode == SubmitQueueMode::Steer {
        format!("{} steer ", theme.glyphs.steer)
    } else {
        "> ".to_string()
    };
    let indent = text_width(&glyph);
    let avail = width.saturating_sub(indent + 2).max(4);
    let mut body: Vec<Row> = Vec::new();
    for (i, para) in rest.split('\n').enumerate() {
        let mut spans = Vec::new();
        if i == 0
            && let Some(tag) = &tag
        {
            spans.push(Span::styled(tag.clone(), theme.dim()));
        }
        spans.push(Span::styled(para.to_string(), theme.bold()));
        body.extend(wrapped(&spans, avail));
    }
    let first = vec![Span::styled(glyph, theme.bold())];
    prefixed(first, body, indent)
}

pub fn tool_bullet(status: ToolStatus, theme: &Theme) -> Style {
    match status {
        ToolStatus::Running => theme.running(),
        ToolStatus::Ok => theme.ok(),
        ToolStatus::Error => theme.error(),
    }
}

fn notice_glyph(kind: NoticeKind, theme: &Theme) -> (&'static str, Style) {
    let g = &theme.glyphs;
    match kind {
        NoticeKind::StopBlocked => (g.warn, theme.warn()),
        NoticeKind::Steer => (g.steer, theme.dim()),
        NoticeKind::Rebase => (g.rebase, theme.dim()),
        NoticeKind::ModelChanged => (g.model, theme.dim()),
        NoticeKind::Attention => (g.warn, theme.dim()),
        NoticeKind::Info => (g.sep, theme.dim()),
        NoticeKind::Error => (g.warn, theme.error()),
    }
}

pub fn notice_lines(
    kind: NoticeKind,
    text: &str,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let (glyph, gstyle) = notice_glyph(kind, theme);
    let text = scrub(text);
    let text = if kind == NoticeKind::Steer {
        format!("steer: {text}")
    } else {
        text
    };
    let style = if kind == NoticeKind::Error {
        theme.error()
    } else {
        theme.dim()
    };
    let avail = width.saturating_sub(4).max(4);
    let body: Vec<Row> = text
        .split('\n')
        .flat_map(|p| wrapped(&[Span::styled(p.to_string(), style)], avail))
        .collect();
    prefixed(vec![Span::styled(format!("{glyph} "), gstyle)], body, 2)
}

#[allow(clippy::too_many_arguments)]
pub fn tool_lines(
    name: &str,
    args: Option<&str>,
    status: ToolStatus,
    summary: Option<&str>,
    expanded: bool,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let bullet = Span::styled(
        format!("{} ", theme.glyphs.bullet),
        tool_bullet(status, theme),
    );
    let name = scrub(name);
    let args = args.map(|a| scrub(&compact_args(a))).unwrap_or_default();
    let avail = width.saturating_sub(4).max(8);
    let mut lines;
    if expanded {
        let full = format!("{name}({args})");
        let head = wrapped(&[Span::styled(full, theme.bold())], avail);
        lines = prefixed(vec![bullet], head, 2);
    } else {
        let room = avail.saturating_sub(text_width(&name) + 2);
        let shown = truncate(&args, room.max(4), theme.glyphs.ellipsis);
        let spans = vec![
            Span::styled(name, theme.bold()),
            Span::styled(format!("({shown})"), theme.dim()),
        ];
        lines = prefixed(vec![bullet], vec![(spans, Mark::Plain)], 2);
    }
    if let Some(summary) = summary.map(scrub).filter(|s| !s.trim().is_empty()) {
        let gl = format!("{} ", theme.glyphs.result);
        let room = width.saturating_sub(7).max(4);
        let body: Vec<Row> = if expanded {
            summary
                .split('\n')
                .flat_map(|p| wrapped(&[Span::styled(p.to_string(), theme.dim())], room))
                .collect()
        } else {
            let one = summary.lines().next().unwrap_or("");
            let more = summary.contains('\n') || text_width(one) > room;
            let shown = if more {
                truncate(one, room, theme.glyphs.ellipsis)
            } else {
                one.to_string()
            };
            vec![(vec![Span::styled(shown, theme.dim())], Mark::Plain)]
        };
        for (i, (spans, mark)) in body.into_iter().enumerate() {
            let mut line = vec![margin(), rowmark::gutter(Span::raw("  "))];
            if i == 0 {
                line.push(rowmark::gutter(Span::styled(gl.clone(), theme.dim())));
            } else {
                line.push(rowmark::gutter(Span::raw("  ")));
            }
            line.extend(spans);
            lines.push(rowmark::marked(Line::from(line), mark));
        }
    }
    lines
}

pub fn reasoning_lines(
    text: &str,
    duration_ms: u64,
    expanded: bool,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let label = if duration_ms >= 1000 {
        format!("Thought for {}s", (duration_ms + 500) / 1000)
    } else if duration_ms > 0 {
        "Thought for <1s".to_string()
    } else {
        "Thought".to_string()
    };
    let style = theme.dim().patch(theme.italic());
    let head = vec![Span::styled(label, style)];
    let mut lines = prefixed(
        vec![Span::styled(
            format!("{} ", theme.glyphs.reason),
            theme.dim(),
        )],
        vec![(head, Mark::Plain)],
        2,
    );
    if expanded {
        let avail = width.saturating_sub(4).max(4);
        for para in scrub(text).split('\n') {
            for (spans, mark) in wrapped(&[Span::styled(para.to_string(), style)], avail) {
                let mut line = vec![margin(), rowmark::gutter(Span::raw("   "))];
                line.extend(spans);
                lines.push(rowmark::marked(Line::from(line), mark));
            }
        }
    }
    lines
}

pub fn assistant_lines(text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let avail = width.saturating_sub(4).max(8);
    let md = render_markdown(&scrub(text), avail, theme);
    let body: Vec<Row> = md
        .into_iter()
        .map(|l| {
            let mark = rowmark::mark_of(&l);
            (l.spans, mark)
        })
        .collect();
    prefixed(
        vec![Span::raw(format!("{} ", theme.glyphs.bullet))],
        body,
        2,
    )
}

pub fn local_lines(
    lines: &[String],
    expanded: bool,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let avail = width.saturating_sub(4).max(4);
    let bar = |theme: &Theme| {
        rowmark::gutter(Span::styled(format!("{} ", theme.glyphs.bar), theme.dim()))
    };
    let mut out = Vec::new();
    let shown = if expanded {
        lines.len()
    } else {
        lines.len().min(LOCAL_FOLD_LINES)
    };
    for l in &lines[..shown] {
        let l = scrub(l);
        let pad = l.chars().take_while(|c| *c == ' ').count();
        let body = l.trim_start();
        let room = avail.saturating_sub(pad).max(4);
        // A line that fits keeps its spacing (aligned columns in `/context` and `/help`);
        // only a longer one is word-wrapped.
        let rows = if crate::markdown::text_width(body) <= room {
            vec![(vec![Span::raw(body.to_string())], rowmark::Mark::default())]
        } else {
            wrapped(&[Span::raw(body.to_string())], room)
        };
        for (spans, mark) in rows {
            let mut line = vec![margin(), bar(theme), Span::raw(" ".repeat(pad))];
            line.extend(spans);
            out.push(rowmark::marked(Line::from(line), mark));
        }
    }
    if shown < lines.len() {
        out.push(Line::from(vec![
            margin(),
            bar(theme),
            Span::styled(
                format!(
                    "{} {} more lines (za to unfold)",
                    theme.glyphs.ellipsis,
                    lines.len() - shown
                ),
                theme.dim(),
            ),
        ]));
    }
    if out.is_empty() {
        out.push(Line::from(vec![margin(), bar(theme)]));
    }
    out
}

pub fn compact_tokens(n: u64) -> String {
    if n >= 10_000 {
        format!("{}k", (n + 500) / 1000)
    } else if n >= 1000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

pub fn duration_text(ms: u64) -> String {
    if ms >= 60_000 {
        format!("{}m{:02}s", ms / 60_000, (ms % 60_000) / 1000)
    } else {
        format!("{:.1}s", ms as f64 / 1000.0)
    }
}

/// The usage summary of a finished turn: `1.9k in · 70 out · 63% cached · 3.2s`.
pub fn turn_summary(
    outcome: &TurnOutcome,
    usage: &UsageReport,
    duration_ms: u64,
    sep: &str,
) -> String {
    let mut parts = Vec::new();
    match outcome {
        TurnOutcome::Completed => {}
        TurnOutcome::BlockedByStop { .. } => parts.push("blocked by stop hook".to_string()),
        TurnOutcome::CancelledBySteer => parts.push("cancelled by steer".to_string()),
        TurnOutcome::InterruptedByCrash => parts.push("interrupted".to_string()),
        TurnOutcome::BudgetExhausted => parts.push("budget exhausted".to_string()),
    }
    let prompt = usage.total_prompt_tokens();
    if prompt > 0 || usage.output_tokens > 0 {
        parts.push(format!("{} in", compact_tokens(prompt)));
        parts.push(format!("{} out", compact_tokens(usage.output_tokens)));
        if prompt > 0 {
            parts.push(format!("{:.0}% cached", usage.cache_hit_ratio() * 100.0));
        }
    }
    if duration_ms > 0 {
        parts.push(duration_text(duration_ms));
    }
    parts.join(&format!(" {sep} "))
}

pub fn turn_end_lines(
    outcome: &TurnOutcome,
    usage: &UsageReport,
    duration_ms: u64,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let rule = theme.glyphs.rule;
    let summary = turn_summary(outcome, usage, duration_ms, theme.glyphs.sep);
    let text = if summary.is_empty() {
        rule.repeat(width.saturating_sub(2).clamp(1, 12))
    } else {
        let used = text_width(&summary) + 5;
        let fill = width.saturating_sub(used).min(width / 2);
        format!("{rule} {summary} {}", rule.repeat(fill.max(1)))
    };
    let shown = truncate(&text, width.saturating_sub(2).max(1), theme.glyphs.ellipsis);
    vec![Line::from(vec![margin(), Span::styled(shown, theme.dim())])]
}

pub fn item_lines(
    item: &TranscriptItem,
    expanded: bool,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    match item {
        TranscriptItem::User {
            text,
            source,
            queue_mode,
            ..
        } => user_lines(text, source, *queue_mode, width, theme),
        TranscriptItem::Assistant { text } => assistant_lines(text, width, theme),
        TranscriptItem::Reasoning { text, duration_ms } => {
            reasoning_lines(text, *duration_ms, expanded, width, theme)
        }
        TranscriptItem::Tool {
            name,
            args_preview,
            status,
            summary,
            ..
        } => tool_lines(
            name,
            args_preview.as_deref(),
            *status,
            summary.as_deref(),
            expanded,
            width,
            theme,
        ),
        TranscriptItem::Notice { kind, text } => notice_lines(*kind, text, width, theme),
        TranscriptItem::TurnEnd {
            outcome,
            usage,
            duration_ms,
            ..
        } => turn_end_lines(outcome, usage, *duration_ms, width, theme),
    }
}

/// The streaming tail: reasoning so far (its last three lines) and the partial answer.
pub fn live_reasoning_lines(text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let style = theme.dim().patch(theme.italic());
    let head = vec![Span::styled(
        "Thinking…".replace('…', theme.glyphs.ellipsis),
        style,
    )];
    let mut lines = prefixed(
        vec![Span::styled(
            format!("{} ", theme.glyphs.reason),
            theme.running(),
        )],
        vec![(head, Mark::Plain)],
        2,
    );
    let avail = width.saturating_sub(5).max(4);
    let wrapped: Vec<Vec<Span<'static>>> = scrub(text)
        .split('\n')
        .filter(|p| !p.trim().is_empty())
        .flat_map(|p| wrap_plain(p.trim(), avail))
        .map(|l| vec![Span::styled(l, style)])
        .collect();
    let skip = wrapped.len().saturating_sub(3);
    for spans in wrapped.into_iter().skip(skip) {
        let mut line = vec![margin(), rowmark::gutter(Span::raw("   "))];
        line.extend(spans);
        lines.push(Line::from(line));
    }
    lines
}

pub fn plain_text(line: &Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}
