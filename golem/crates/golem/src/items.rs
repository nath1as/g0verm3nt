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

pub(crate) fn truncate(text: &str, width: usize, ellipsis: &str) -> String {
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

/// Borders are display decoration. Vim skips the caps and ignores the left gutter.
pub fn is_frame_cap(line: &Line<'_>) -> bool {
    rowmark::mark_of(line) == Mark::Skip
        && line.spans.len() == 1
        && rowmark::is_gutter(&line.spans[0])
}

fn framed(
    label: &str,
    mut body: Vec<Line<'static>>,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    if width < label.len() + 6 {
        return body;
    }
    let b = theme.glyphs.border;
    let cap = |text| {
        rowmark::marked(
            Line::from(rowmark::gutter(Span::styled(text, theme.dim()))),
            Mark::Skip,
        )
    };
    let top = format!(
        "{}{} {label} {}{}",
        b.top_left,
        b.horizontal_top,
        b.horizontal_top.repeat(width - label.len() - 5),
        b.top_right
    );
    let bottom = format!(
        "{}{}{}",
        b.bottom_left,
        b.horizontal_bottom.repeat(width - 2),
        b.bottom_right
    );
    for line in &mut body {
        let edge = rowmark::gutter(Span::styled(b.vertical_left, theme.dim()));
        if let Some(first) = line.spans.first_mut() {
            *first = edge;
        } else {
            line.spans.push(edge);
        }
    }
    body.insert(0, cap(top));
    body.push(cap(bottom));
    body
}

/// Attach worker activity inside a response's bottom border. Tool-only delegations
/// get their own frame so a later response cannot take ownership of them.
pub(crate) fn task_state(status: &str) -> &str {
    match status {
        "completed" => "[x] Completed",
        "blocked" | "waiting" => "[!] Blocked",
        "failed" => "[!] Failed",
        "cancelled" => "[-] Cancelled",
        "budget exhausted" => "[!] Budget exhausted",
        "in_progress" => "[>] In progress",
        other => other,
    }
}

pub(crate) fn question_card(
    text: &str,
    folded: bool,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let clean = scrub(text);
    let room = width.saturating_sub(4).max(1);
    let text = if folded {
        truncate(&clean.replace('\n', " "), room, theme.glyphs.ellipsis)
    } else {
        clean
    };
    let rows = crate::markdown::wrap_plain(&text, room)
        .into_iter()
        .map(|line| {
            Line::from(vec![
                rowmark::gutter(Span::raw(" ")),
                Span::styled(format!(" {line}"), theme.accent()),
            ])
        })
        .collect();
    let label = if folded {
        "Question [+]"
    } else if width >= 22 {
        "Pending question"
    } else {
        "Question"
    };
    let mut lines = framed(label, rows, width, theme);
    if let Some(cap) = lines.last_mut().filter(|l| is_frame_cap(l)) {
        let b = theme.glyphs.border;
        let hint = " F2 answer ";
        cap.spans[0].content = format!(
            "{}{}{}{}",
            b.bottom_left,
            b.horizontal_bottom
                .repeat(width.saturating_sub(hint.len() + 2)),
            hint,
            b.bottom_right
        )
        .into();
    }
    lines
}

pub(crate) fn task_footer(
    mut body: Vec<Line<'static>>,
    tasks: &[agd_proto::TaskActivity],
    workers: &[agd_proto::WorkerActivity],
    selected: bool,
    focus: Option<&crate::transcript::ChildNode>,
    collapsed: &std::collections::HashSet<crate::transcript::ChildNode>,
    width: usize,
    theme: &Theme,
) -> (Vec<Line<'static>>, Vec<crate::transcript::ChildRows>) {
    use crate::transcript::{ChildNode, ChildRows};
    let bottom = body
        .last()
        .is_some_and(is_frame_cap)
        .then(|| body.pop().unwrap());
    let wraps = bottom.is_none() && width >= "Tasks".len() + 6;
    let edge = if bottom.is_some() {
        theme.glyphs.border.vertical_left
    } else {
        " "
    };
    let row = |text: String, depth: usize, style| {
        let pad = 2 + (depth * 2).min(width.saturating_sub(14));
        let clean = scrub(&text)
            .lines()
            .next()
            .unwrap_or("")
            .trim_end()
            .to_owned();
        let short = truncate(&clean, width.saturating_sub(pad + 2), theme.glyphs.ellipsis);
        Line::from(vec![
            rowmark::gutter(Span::styled(edge, theme.dim())),
            Span::styled(format!("{}{short}", " ".repeat(pad)), style),
        ])
    };
    let mut ranges = Vec::new();
    let mut children = std::collections::HashMap::<&str, Vec<usize>>::new();
    let ids: std::collections::HashSet<_> = tasks.iter().map(|t| t.id.as_str()).collect();
    let mut roots = Vec::new();
    for (i, t) in tasks.iter().enumerate() {
        if let Some(parent) = t.parent_id.as_deref().filter(|p| ids.contains(*p)) {
            children.entry(parent).or_default().push(i);
        } else {
            roots.push(i);
        }
    }
    if let Some(focus) = focus {
        roots = match focus {
            ChildNode::Task(id) => tasks.iter().position(|t| t.id == *id).into_iter().collect(),
            ChildNode::Worker(_) | ChildNode::Question(_) => Vec::new(),
        };
    }
    let mut stack: Vec<_> = roots.into_iter().rev().map(|i| (i, 0)).collect();
    while let Some((i, depth)) = stack.pop() {
        let task = &tasks[i];
        let key = ChildNode::Task(task.id.clone());
        let closed = collapsed.contains(&key) && focus != Some(&key);
        let start = body.len();
        let marker = if closed { "[+] " } else { "" };
        if focus != Some(&key) {
            body.push(row(
                format!("{marker}{} · {}", task_state(&task.status), task.title),
                depth,
                theme.bold(),
            ));
        } else {
            body.push(row(task_state(&task.status).into(), depth, theme.bold()));
        }
        if !closed {
            if let Some(result) = &task.result {
                body.push(row(result.clone(), depth + 1, theme.dim()));
            }
            if let Some(kids) = children.get(task.id.as_str()) {
                stack.extend(kids.iter().rev().map(|&i| (i, depth + 1)));
            }
        }
        ranges.push(ChildRows {
            start: start + usize::from(wraps),
            end: body.len() + usize::from(wraps),
            node: key,
        });
    }
    for w in workers {
        let start = body.len();
        let key = ChildNode::Worker(if w.run_id.is_empty() {
            w.id.clone()
        } else {
            w.run_id.clone()
        });
        if focus.is_some_and(|node| *node != key) {
            continue;
        }
        let closed = collapsed.contains(&key) && focus != Some(&key);
        let marker = if closed { "[+] " } else { "" };
        let state = task_state(w.outcome.as_deref().unwrap_or("in_progress"));
        if focus != Some(&key) {
            body.push(row(
                format!("{marker}{state} · {}", w.task),
                0,
                theme.bold(),
            ));
        } else {
            body.push(row(state.into(), 0, theme.bold()));
        }
        if !closed {
            let name = crate::activity::worker_name(w);
            let phase = crate::activity::worker_phase(w);
            let tokens = w.usage.map_or_else(
                || "tokens pending".to_owned(),
                |usage| {
                    format!(
                        "{} in · {} out",
                        usage.total_prompt_tokens(),
                        usage.output_tokens
                    )
                },
            );
            let result = w
                .latest_result
                .as_deref()
                .map(|r| format!(" · {r}"))
                .unwrap_or_default();
            body.push(row(
                format!("{name} · {phase} · {tokens}{result}"),
                1,
                theme.dim(),
            ));
            if selected {
                for p in &w.progress {
                    body.push(row(
                        format!("Step {} · {}", p.step, p.detail),
                        2,
                        theme.dim(),
                    ));
                }
            }
        }
        ranges.push(ChildRows {
            start: start + usize::from(wraps),
            end: body.len() + usize::from(wraps),
            node: key,
        });
    }
    if let Some(bottom) = bottom {
        body.push(bottom);
    } else {
        body = framed("Tasks", body, width, theme);
    }
    (body, ranges)
}

pub(crate) fn operation_finding(summary: &str) -> Option<&str> {
    summary.lines().next()?.strip_prefix("Result · ")
}

pub(crate) fn worker_finding(summary: &str) -> String {
    let text = summary.split_once(" · ").map_or(summary, |(_, text)| text);
    let snippets: Vec<_> = text
        .lines()
        .map(|line| {
            let line = line.trim();
            // Swarm summaries prefix each result with the worker's ID, role and outcome.
            let line = line
                .strip_prefix("- [")
                .and_then(|s| s.split_once("] "))
                .map_or(line, |(_, finding)| finding);
            line.strip_prefix("Question for parent:")
                .unwrap_or(line)
                .trim()
        })
        .collect();
    scrub(&snippets.join(" "))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn worker_snippet(
    summary: &str,
    status: ToolStatus,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let text = worker_finding(summary);
    let text = truncate(&text, width.saturating_sub(4), theme.glyphs.ellipsis);
    prefixed(
        vec![Span::styled(
            format!("{} ", theme.glyphs.result),
            tool_bullet(status, theme),
        )],
        vec![(vec![Span::styled(text, theme.dim())], Mark::Plain)],
        2,
    )
}

pub(crate) fn thread_lines(
    thread: &agd_proto::ConversationThread,
    expanded: bool,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let title = scrub(&thread.title).replace('\n', " ");
    let mut body = wrapped(
        &[Span::styled(title, theme.bold())],
        width.saturating_sub(4).max(1),
    );
    if let Some(summary) = thread
        .task_summary
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        body.extend(wrapped(
            &[Span::raw(scrub(summary).replace('\n', " "))],
            width.saturating_sub(4).max(1),
        ));
    }
    if thread.pending_question_count > 0 {
        body.push((
            vec![Span::styled(
                format!("Pending questions · {}", thread.pending_question_count),
                theme.warn(),
            )],
            Mark::Plain,
        ));
    }
    let state = if thread.running { "Running thread" } else { "Thread" };
    let disclosure = if expanded { "[-]" } else { "[+]" };
    framed(
        &format!("{state} {disclosure}"),
        prefixed(vec![Span::raw("  ")], body, 2),
        width,
        theme,
    )
}

pub fn user_lines(
    text: &str,
    source: &str,
    mode: SubmitQueueMode,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    labeled_user_lines(text, source, mode, width, theme, "You")
}

pub(crate) fn labeled_user_lines(
    text: &str, source: &str, mode: SubmitQueueMode, width: usize, theme: &Theme, label: &str,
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
    framed(label, prefixed(first, body, indent), width, theme)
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
        format!("Model notes · {}s", (duration_ms + 500) / 1000)
    } else if duration_ms > 0 {
        "Model notes · <1s".to_string()
    } else {
        "Model notes".to_string()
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
    framed(
        "Golem",
        prefixed(
            vec![Span::raw(format!("{} ", theme.glyphs.bullet))],
            body,
            2,
        ),
        width,
        theme,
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
    if n >= 1_000_000_000 {
        format!("{:.1}B", n as f64 / 1e9)
    } else if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1e6)
    } else if n >= 10_000 {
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
        TranscriptItem::Assistant { text, .. } => assistant_lines(text, width, theme),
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
    let head = vec![Span::styled("Model notes", style)];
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
