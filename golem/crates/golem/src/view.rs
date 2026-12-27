//! Drawing: the four regions (transcript, activity line, input box, status and message lines),
//! the command menu, the approval box and the overlays, on ratatui.
//!
//! [`draw`] takes `&mut App` only to update what drawing learns (the geometry scrolling keys
//! use, the wrap caches, the scroll position); it decides nothing about the app's behaviour.

mod connections;

use agd_proto::{TaintLevel, ToolStatus, TranscriptItem};
use ratatui::Frame;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use unicode_width::UnicodeWidthStr;

use crate::app::{App, Approval, BOX_SUBJECT_LINES, Focus, Mode, Overlay, PendingKind};
use crate::items::{self, compact_tokens, user_lines};
use crate::keymap::{self, HelpLine};
use crate::markdown::{hard_wrap, text_width, wrap_plain};
use crate::picker::PickerLine;
use crate::theme::Theme;
use crate::transcript::Item;
use crate::vim::edit::cols_on_row;

const MAX_INPUT_ROWS: usize = 8;
const MENU_ROWS: usize = 8;

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|s| text_width(&s.content)).sum()
}

fn short_home(path: &str) -> String {
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && path == home => "~".to_string(),
        Ok(home) if !home.is_empty() && path.starts_with(&format!("{home}/")) => {
            format!("~{}", &path[home.len()..])
        }
        _ => path.to_string(),
    }
}

/// `path` with the home directory shown as `~`.
pub fn tilde(path: &str) -> String {
    short_home(path)
}

fn spinner_frame(app: &App, theme: &Theme) -> &'static str {
    let ms = app
        .turn_started
        .map_or(0, |t| app.now.saturating_duration_since(t).as_millis());
    let frames = theme.glyphs.spinner;
    frames[(ms / 100) as usize % frames.len()]
}

// ---------------------------------------------------------------------------- welcome

pub(crate) fn welcome_lines(app: &App, theme: &Theme) -> Vec<Line<'static>> {
    let dim = theme.dim();
    let row = |spans: Vec<Span<'static>>| {
        let mut v = vec![Span::raw(" ")];
        v.extend(spans);
        Line::from(v)
    };
    let model = app.ambient.model.clone().unwrap_or_else(|| "n/a".into());
    let mut out = vec![
        Line::default(),
        row(vec![Span::styled(
            "golem",
            theme.accent().patch(theme.bold()),
        )]),
        row(vec![Span::styled("minds for hire", dim)]),
        Line::default(),
    ];
    let target = if app.conn.target.is_empty() {
        "the daemon".to_string()
    } else {
        app.conn.target.clone()
    };
    let version = if app.conn.version.is_empty() {
        String::new()
    } else {
        format!("v{} {} ", app.conn.version, theme.glyphs.sep)
    };
    out.push(row(vec![Span::styled(
        format!("{version}connected to {target}"),
        dim,
    )]));
    out.push(row(vec![
        Span::styled("model ", dim),
        Span::raw(model),
        Span::styled(format!(" {} workspace ", theme.glyphs.sep), dim),
        Span::raw(app.conn.workspace.clone()),
    ]));
    out.push(Line::default());
    out.push(row(vec![Span::styled("Tips", theme.bold())]));
    for tip in [
        "i to type a message, / for commands, g? for shortcuts",
        "esc for NORMAL: Vim motions, / searches, : runs a command",
        "alt-enter queues a follow-up while a turn is running",
    ] {
        out.push(row(vec![Span::styled(format!("  {tip}"), dim)]));
    }
    out
}

// ---------------------------------------------------------------------------- approval box

fn approval_box_lines(app: &App, a: &Approval, inner: usize, theme: &Theme) -> Vec<Line<'static>> {
    let dim = theme.dim();
    let mut lines: Vec<Line<'static>> =
        vec![Line::from(Span::styled(a.operation.clone(), theme.bold()))];
    let subject = wrap_plain(&a.subject, inner.saturating_sub(2).max(4));
    let truncated = app.approval_truncated();
    for l in subject.iter().take(BOX_SUBJECT_LINES) {
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(l.clone(), theme.accent()),
        ]));
    }
    if truncated {
        lines.push(Line::from(Span::styled(
            format!("  {} truncated, o opens it in full", theme.glyphs.ellipsis),
            theme.warn(),
        )));
    }
    for l in wrap_plain(&format!("why: {}", a.why), inner.max(4)) {
        lines.push(Line::from(Span::styled(l, dim)));
    }
    if a.taint != TaintLevel::TrustedUser {
        lines.push(Line::from(Span::styled(
            format!("context taint: {}", taint_word(a.taint)),
            theme.warn(),
        )));
    }
    lines.push(Line::default());
    let key = |k: &str, label: &str, live: bool| -> Vec<Span<'static>> {
        let ks = if live { theme.bold() } else { dim };
        vec![
            Span::styled(format!(" {k} "), ks),
            Span::styled(format!("{label}   "), if live { Style::new() } else { dim }),
        ]
    };
    let mut keys: Vec<Span<'static>> = Vec::new();
    if app.focus != Focus::Approval || !app.current_mode().is_command_mode() {
        let hint = if app.current_mode().is_typing() {
            "press esc, then y / n"
        } else {
            "ga to answer"
        };
        keys.push(Span::styled(hint, theme.warn()));
    } else {
        let live = !app.approval_keys_locked(app.now);
        if a.has_offered_answers() {
            for c in &a.answers {
                keys.extend(key(&c.answer.key().to_string(), c.answer.label(), live));
            }
        } else {
            keys.extend(key("y", "yes", live));
            keys.extend(key("n", "no", live));
        }
        if app.approvals.len() > 1 {
            keys.extend(key("]", "next", live));
            keys.extend(key("[", "prev", live));
        }
        if truncated {
            keys.extend(key("o", "open", live));
        }
    }
    lines.push(Line::from(keys));
    // An `a`, `A` or `N` that was pressed once: the exact rule it will create.
    if let Some((id, answer)) = &app.armed
        && *id == a.id
        && let Some(rule) = a.choice(*answer).and_then(|c| c.rule.as_ref())
    {
        let tail = format!(" ({} again applies, any other key cancels)", answer.key());
        for (i, l) in wrap_plain(&format!("will add: {rule}{tail}"), inner.max(8))
            .into_iter()
            .enumerate()
        {
            let style = if i == 0 { theme.warn() } else { dim };
            lines.push(Line::from(Span::styled(l, style)));
        }
    }
    lines
}

fn taint_word(t: TaintLevel) -> &'static str {
    match t {
        TaintLevel::TrustedUser => "trusted",
        TaintLevel::LocalRepo => "local repo",
        TaintLevel::UntrustedExternal => "untrusted external",
    }
}

// ---------------------------------------------------------------------------- status line

/// The daemon ledger includes worker calls and survives a frontend refresh.
fn usage_line(app: &App, width: usize, theme: &Theme) -> Line<'static> {
    let (label, scope) = if app.thread_overview() {
        ("Tokens across threads", "All")
    } else if app.thread_id.is_some() {
        ("Thread tokens", "Thread")
    } else {
        ("Total tokens", "Total")
    };
    let Some(usage) = app.ambient.total_usage else {
        return Line::styled(format!(" {label} pending"), theme.dim());
    };
    let input = compact_tokens(usage.total_prompt_tokens());
    let output = compact_tokens(usage.output_tokens);
    let mut meter = format!(" {label}  {input} in · {output} out");
    if text_width(&meter) > width {
        meter = if app.has_capability(agd_proto::CAPABILITY_THREADS) {
            format!(" {scope} · {} tok", compact_tokens(usage.total_tokens()))
        } else {
            format!(" {} tok", compact_tokens(usage.total_tokens()))
        };
    }
    if app.ambient.billed_usd > 0.0 {
        let amount = crate::agatho::fmt_usd(app.ambient.billed_usd);
        let price = format!(" · {amount}");
        if text_width(&meter) + text_width(&price) <= width {
            meter.push_str(&price);
            if text_width(&meter) + " metered".len() <= width {
                meter.push_str(" metered");
            }
        }
    }
    if usage.total_prompt_tokens() > 0 {
        let cache = format!(" · {:.0}% cached", app.ambient.kv_pct);
        if text_width(&meter) + text_width(&cache) <= width {
            meter.push_str(&cache);
        }
    }
    if let Some(pct) = app.ambient.savings_pct
        && pct > 0.5
    {
        let pill = format!(" · -{pct:.0}% saved");
        if text_width(&meter) + text_width(&pill) <= width {
            meter.push_str(&pill);
        }
    }
    Line::styled(meter.replace('·', theme.glyphs.sep), theme.dim())
}

struct Seg {
    spans: Vec<Span<'static>>,
    /// Higher is dropped first when the line is too narrow.
    drop_rank: u8,
}

fn status_line(app: &App, width: usize, theme: &Theme) -> Line<'static> {
    let dim = theme.dim();
    let mode = app.current_mode();
    let block = Span::styled(format!(" {} ", mode.label()), theme.mode_block(mode));
    let mut left: Vec<Seg> = Vec::new();
    // What the agent owns here: a red DANGERZONE block (never dropped), READONLY, and the lack
    // of a sandbox. Nothing extra in auto.
    if let Some(ps) = app.perms_status {
        use agd_permissions::Mode as PMode;
        match ps.mode {
            PMode::Dangerzone => left.push(Seg {
                spans: vec![Span::styled(
                    if ps.system {
                        " DANGERZONE · system "
                    } else {
                        " DANGERZONE "
                    },
                    theme
                        .error()
                        .patch(theme.bold())
                        .add_modifier(ratatui::style::Modifier::REVERSED),
                )],
                drop_rank: 0,
            }),
            PMode::Readonly => left.push(Seg {
                spans: vec![Span::styled(" READONLY ", theme.warn().patch(theme.bold()))],
                drop_rank: 0,
            }),
            PMode::Auto => {}
        }
        if ps.no_sandbox && ps.mode != PMode::Dangerzone {
            left.push(Seg {
                spans: vec![Span::styled("no sandbox", theme.warn())],
                drop_rank: 1,
            });
        }
    }
    if let Some(id) = app.thread_id.as_deref() {
        let title = app.threads.iter().find(|thread| thread.id == id).map(|thread| thread.title.as_str())
            .or_else(|| app.transcript.entries.iter().find_map(|entry| match &entry.item {
                Item::Daemon(TranscriptItem::User { text, .. }) => Some(text.as_str()),
                _ => None,
            })).unwrap_or("New conversation");
        let title = items::scrub(title).replace('\n', " ");
        let title = items::truncate(&title, (width / 3).clamp(8, 48), theme.glyphs.ellipsis);
        left.push(Seg { spans: vec![Span::styled(format!("Thread · {title}"), theme.accent())], drop_rank: 0 });
    }
    left.push(Seg {
        spans: vec![Span::raw(
            app.ambient
                .model
                .clone()
                .unwrap_or_else(|| "no model".into()),
        )],
        drop_rank: 3,
    });
    match app.ambient.taint {
        Some(TaintLevel::LocalRepo) => left.push(Seg {
            spans: vec![Span::styled("[local]", theme.warn())],
            drop_rank: 1,
        }),
        Some(TaintLevel::UntrustedExternal) => left.push(Seg {
            spans: vec![Span::styled("[untrusted]", theme.error())],
            drop_rank: 1,
        }),
        _ => {}
    }
    if !app.approvals.is_empty() {
        let n = app.approvals.len();
        left.push(Seg {
            spans: vec![Span::styled(
                format!("{n} approval{}", if n == 1 { "" } else { "s" }),
                theme.warn(),
            )],
            drop_rank: 0,
        });
    }
    if !app.conn.workspace.is_empty() {
        left.push(Seg {
            spans: vec![Span::styled(app.conn.workspace.clone(), dim)],
            drop_rank: 4,
        });
    }
    let mut right: Vec<Seg> = Vec::new();
    let g = &theme.glyphs;
    let conn = if app.reconnecting {
        Span::styled(
            format!("{} reconnecting…", g.dot_off).replace('…', g.ellipsis),
            theme.warn(),
        )
    } else if let Some(n) = &app.notice {
        Span::styled(format!("{} offline: {n}", g.dot_off), theme.error())
    } else {
        let label = if app.conn.short.is_empty() {
            "connected"
        } else {
            &app.conn.short
        };
        Span::styled(format!("{} {label}", g.dot_on), theme.ok())
    };
    right.push(Seg {
        spans: vec![conn],
        drop_rank: 0,
    });
    // Vim's showcmd: the keys of a command still being typed, at the right edge.
    let showcmd = app.pending_keys();
    if !showcmd.is_empty() {
        right.push(Seg {
            spans: vec![Span::styled(format!("{showcmd:>3}"), theme.bold())],
            drop_rank: 0,
        });
    }

    let build = |left: &[Seg], right: &[Seg]| -> (usize, usize) {
        let lw = text_width(&format!(" {} ", mode.label()))
            + left
                .iter()
                .map(|s| 2 + spans_width(&s.spans))
                .sum::<usize>();
        let rw = right.iter().map(|s| spans_width(&s.spans)).sum::<usize>()
            + right.len().saturating_sub(1) * 2;
        (lw, rw)
    };
    loop {
        let (lw, rw) = build(&left, &right);
        if lw + rw + 2 <= width {
            break;
        }
        // Drop the highest-ranked segment still present.
        let l_max = left.iter().map(|s| s.drop_rank).max();
        let r_max = right.iter().map(|s| s.drop_rank).max();
        match (l_max, r_max) {
            (Some(l), Some(r)) if l >= r && l > 0 => {
                let i = left.iter().position(|s| s.drop_rank == l).unwrap_or(0);
                left.remove(i);
            }
            (_, Some(r)) if r > 0 => {
                let i = right.iter().position(|s| s.drop_rank == r).unwrap_or(0);
                right.remove(i);
            }
            (Some(l), _) if l > 0 => {
                let i = left.iter().position(|s| s.drop_rank == l).unwrap_or(0);
                left.remove(i);
            }
            _ => break,
        }
    }
    let (lw, rw) = build(&left, &right);
    let mut spans = vec![block];
    for s in left {
        spans.push(Span::raw("  "));
        spans.extend(s.spans);
    }
    let gap = width.saturating_sub(lw + rw + 1);
    spans.push(Span::raw(" ".repeat(gap)));
    let n = right.len();
    for (i, s) in right.into_iter().enumerate() {
        spans.extend(s.spans);
        if i + 1 < n {
            spans.push(Span::raw("  "));
        }
    }
    Line::from(spans)
}

// ---------------------------------------------------------------------------- message line

fn hint_text(app: &App) -> String {
    let sep = " · ";
    if let Some(entry) = &app.secret {
        return match (entry.purpose(), entry.stage()) {
            (crate::tui::SecretPurpose::Named, crate::tui::SecretStage::Value) => {
                ["enter next: a description", "esc cancel"].join(sep)
            }
            (crate::tui::SecretPurpose::Named, crate::tui::SecretStage::Description) => {
                ["enter store (empty: no description)", "esc cancel"].join(sep)
            }
            _ => ["enter store the key", "esc cancel"].join(sep),
        };
    }
    if app.confirm.is_some() {
        return match app.confirm {
            Some(crate::app::Confirm::Undo { .. }) => {
                "y restore · any other key cancels".to_string()
            }
            _ => [
                "type the word, then enter",
                "esc cancel",
                "a paste cannot confirm",
            ]
            .join(sep),
        };
    }
    if app.picker.is_some() {
        return [
            "type to filter",
            "up/down choose",
            "enter select",
            "esc cancel",
        ]
        .join(sep);
    }
    if app.selected_run.is_some() {
        return "j/k select worker · enter inspect · esc return".into();
    }
    if app.thread_overview() && app.mode == Mode::Normal && app.focus == Focus::Transcript {
        return "j/k nodes · Enter read · i reply · a new thread".into();
    }
    match app.mode {
        Mode::Insert => {
            if !app.approvals.is_empty() {
                "approval needed · esc then y / n".to_string()
            } else if app.menu_open() {
                ["tab next", "enter select", "esc close menu"].join(sep)
            } else if matches!(app.node_reply, crate::app::NodeReply::Editing | crate::app::NodeReply::FromOverview) {
                "enter send · esc leave thread".into()
            } else {
                ["? shortcuts", "/ commands", "esc normal mode"].join(sep)
            }
        }
        Mode::Replace => ["type to replace", "backspace restores", "esc normal mode"].join(sep),
        Mode::Visual | Mode::VisualLine | Mode::VisualBlock => [
            "move to extend",
            "y yank",
            "d delete",
            "o other end",
            "iw ip objects",
            "esc leave",
        ]
        .join(sep),
        Mode::Normal => {
            if app.focus == Focus::Approval {
                let mut hint: Vec<String> = Vec::new();
                match app.current_approval() {
                    Some(a) if a.has_offered_answers() => {
                        for c in &a.answers {
                            hint.push(format!("{} {}", c.answer.key(), c.answer.label()));
                        }
                    }
                    _ => {
                        hint.push("y yes".to_string());
                        hint.push("n no".to_string());
                    }
                }
                if app.approval_truncated() {
                    hint.push("o open".to_string());
                }
                if app.approvals.len() > 1 {
                    hint.push("] [ others".to_string());
                }
                hint.push("esc leave".to_string());
                return hint.join(sep);
            }
            if !app.approvals.is_empty() {
                return "approval needed · ga".to_string();
            }
            if app.focus == Focus::Transcript && !app.transcript.entries.is_empty() && app.search.is_none() {
                let insert = if app.has_capability(agd_proto::CAPABILITY_THREADS) { "i open thread" } else { "i type" };
                return ["j/k nodes", "space fold", insert, "enter properties"].join(sep);
            }
            if let Some(s) = &app.search {
                let c = s.cur.map_or(0, |c| c + 1);
                let p = if app.search_forward() { '/' } else { '?' };
                return format!(
                    "{p}{} [{c}/{}] · n next · N previous · esc clear",
                    s.query,
                    s.matches.len()
                );
            }
            [
                "j/k move",
                "w/b words",
                "v visual",
                "y yank",
                "/ search",
                ": command",
                "i insert",
                "g? help",
            ]
            .join(sep)
        }
        Mode::Command => ["tab complete", "enter run", "esc cancel"].join(sep),
        Mode::Search => ["enter keep", "esc cancel"].join(sep),
        Mode::Secret | Mode::Confirm => String::new(),
    }
}

/// Lines of the message area (1 to 3) and the cursor column when a line is being typed.
fn message_lines(
    app: &App,
    width: usize,
    theme: &Theme,
) -> (Vec<Line<'static>>, Option<(usize, usize)>) {
    let w = width.max(4);
    match app.current_mode() {
        Mode::Command => {
            let text = format!(":{}", app.cmdline.text());
            let col = text_width(&format!(":{}", &app.cmdline.text()[..app.cmdline.cursor()]));
            return (vec![Line::from(Span::raw(text))], Some((0, col)));
        }
        Mode::Search => {
            let q = app.cmdline.text();
            let p = if app.search_forward() { '/' } else { '?' };
            let mut spans = vec![Span::raw(format!("{p}{q}"))];
            if let Some(s) = &app.search
                && !q.is_empty()
            {
                let c = s.cur.map_or(0, |c| c + 1);
                let tag = format!("  [{c}/{}]", s.matches.len());
                spans.push(Span::styled(tag, theme.dim()));
            }
            let col = text_width(&format!("{p}{}", &q[..app.cmdline.cursor()]));
            return (vec![Line::from(spans)], Some((0, col)));
        }
        _ => {}
    }
    if app.vim.quit_pending() && app.msg.is_none() {
        return (vec![Line::from(Span::raw(" q-"))], None);
    }
    if let Some(m) = &app.msg {
        let style = if m.error { theme.error() } else { Style::new() };
        let lines: Vec<Line<'static>> = wrap_plain(&items::scrub(&m.text), w.saturating_sub(1))
            .into_iter()
            .take(3)
            .map(|l| Line::from(Span::styled(format!(" {l}"), style)))
            .collect();
        return (lines, None);
    }
    (
        vec![Line::from(Span::styled(
            format!(" {}", hint_text(app)),
            theme.dim(),
        ))],
        None,
    )
}

// ---------------------------------------------------------------------------- input box

struct InputView {
    lines: Vec<Line<'static>>,
    cursor: (usize, usize),
}

fn input_view(app: &App, inner_w: usize, theme: &Theme) -> InputView {
    if let Some(crate::app::Confirm::Danger {
        system,
        typed,
        buffer,
    }) = &app.confirm
    {
        let needed = if *system { 2 } else { 1 };
        let what = if *system {
            "the whole system"
        } else {
            "this folder"
        };
        let prefix = format!(
            " dangerzone: the agent will own {what}, no sandbox, no questions. Type {} ({} of {needed}): ",
            crate::app::DANGER_WORD,
            typed.len() + 1
        );
        let col = text_width(&prefix) + text_width(buffer);
        return InputView {
            lines: vec![Line::from(vec![
                Span::styled(prefix, theme.error().patch(theme.bold())),
                Span::raw(items::scrub(buffer)),
            ])],
            cursor: (0, col),
        };
    }
    if let Some(crate::app::Confirm::Undo { text, .. }) = &app.confirm {
        return InputView {
            lines: vec![Line::from(Span::styled(
                format!(" {}", items::scrub(text)),
                theme.warn().patch(theme.bold()),
            ))],
            cursor: (0, 0),
        };
    }
    if let Some(entry) = &app.secret
        && entry.stage() == crate::tui::SecretStage::Description
    {
        let prefix = format!(" description for {} (optional): ", entry.provider());
        let col = text_width(&prefix) + text_width(entry.description());
        return InputView {
            lines: vec![Line::from(vec![
                Span::styled(prefix, theme.warn().patch(theme.bold())),
                Span::raw(items::scrub(entry.description())),
            ])],
            cursor: (0, col),
        };
    }
    if let Some(entry) = &app.secret {
        let prefix = match entry.purpose() {
            crate::tui::SecretPurpose::ProviderKey => {
                format!(" API key for {}: ", entry.provider())
            }
            crate::tui::SecretPurpose::Named => format!(" value of {}: ", entry.provider()),
        };
        let room = inner_w.saturating_sub(text_width(&prefix) + 1);
        let n = entry.len().min(room);
        let bullets = theme.glyphs.secret.repeat(n);
        let col = text_width(&prefix) + n;
        return InputView {
            lines: vec![Line::from(vec![
                Span::styled(prefix, theme.warn().patch(theme.bold())),
                Span::raw(bullets),
            ])],
            cursor: (0, col),
        };
    }
    let text_w = inner_w.saturating_sub(3).max(1);
    let rows = app.input.rows(text_w);
    let (crow, ccol) = app.input.cursor_cell(text_w);
    let start = if rows.len() > MAX_INPUT_ROWS {
        (crow + 1)
            .saturating_sub(MAX_INPUT_ROWS)
            .min(rows.len() - MAX_INPUT_ROWS)
    } else {
        0
    };
    let mut lines = Vec::new();
    let region = if app.focus == Focus::Prompt {
        app.vim.selection(&app.pwin, &app.input)
    } else {
        None
    };
    let text = app.input.text();
    for (i, (s, e)) in rows.iter().enumerate().skip(start).take(MAX_INPUT_ROWS) {
        let prefix = if i == 0 {
            Span::styled(" > ", theme.accent().patch(theme.bold()))
        } else {
            Span::raw("   ")
        };
        let body = items::scrub(&text[*s..*e]);
        let mut spans = vec![prefix];
        // A selection in VISUAL mode: reverse the selected characters of this row.
        let sel = region.as_ref().and_then(|r| {
            let logical = text[..*s].matches('\n').count();
            let line_start = text[..*s].rfind('\n').map_or(0, |i| i + 1);
            let col0 = text[line_start..*s].chars().count();
            let (f, t) = cols_on_row(&app.input, r, logical)?;
            let n = text[*s..*e].chars().count();
            let (f, t) = (f.max(col0), t.min(col0 + n));
            (f < t).then_some((f - col0, t - col0))
        });
        match sel {
            Some((f, t)) => {
                let chars: Vec<char> = body.chars().collect();
                let part =
                    |a: usize, b: usize| chars[a..b.min(chars.len())].iter().collect::<String>();
                spans.push(Span::raw(part(0, f)));
                spans.push(Span::styled(part(f, t), theme.highlight()));
                spans.push(Span::raw(part(t, chars.len())));
            }
            None => spans.push(Span::raw(body)),
        }
        lines.push(Line::from(spans));
    }
    if app.input.is_empty() {
        lines[0]
            .spans
            .push(Span::styled("type a message, / for commands", theme.dim()));
    }
    InputView {
        lines,
        cursor: (crow - start, ccol + 3),
    }
}

// ---------------------------------------------------------------------------- transcript

fn highlight_line(line: Line<'static>, query: &str, style: Style) -> Line<'static> {
    let q: Vec<char> = query.to_lowercase().chars().collect();
    if q.is_empty() {
        return line;
    }
    let mut cells: Vec<(char, Style)> = Vec::new();
    for s in &line.spans {
        for c in s.content.chars() {
            cells.push((c, s.style));
        }
    }
    let lower: Vec<char> = cells
        .iter()
        .map(|(c, _)| c.to_lowercase().next().unwrap_or(*c))
        .collect();
    let mut hit = false;
    let mut i = 0;
    while i + q.len() <= lower.len() {
        if lower[i..i + q.len()] == q[..] {
            for cell in &mut cells[i..i + q.len()] {
                cell.1 = cell.1.patch(style);
            }
            hit = true;
            i += q.len();
        } else {
            i += 1;
        }
    }
    if !hit {
        return line;
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (c, st) in cells {
        match spans.last_mut() {
            Some(last) if last.style == st => last.content.to_mut().push(c),
            _ => spans.push(Span::styled(c.to_string(), st)),
        }
    }
    Line::from(spans)
}

/// Lines below the transcript that belong to it but are not items yet: prompts sent from here
/// that the daemon has not echoed back.
pub(crate) fn pending_start_lines(
    app: &App,
    width: usize,
    theme: &Theme,
    gap: bool,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let mut has_prompt = app
        .transcript
        .entries
        .iter()
        .any(|e| matches!(e.item, Item::Daemon(TranscriptItem::User { .. })));
    for p in app.pending.iter().filter(|p| p.kind == PendingKind::Start) {
        if gap || !out.is_empty() {
            out.push(Line::default());
        }
        let mode = agd_proto::SubmitQueueMode::StartOrSteer;
        if app.mode.shows_transcript_details() {
            out.extend(user_lines(&p.text, "user", mode, width, theme));
        } else {
            let indent = if has_prompt {
                2.min(width.saturating_sub(14))
            } else {
                0
            };
            let label = if has_prompt { "Reply" } else { "Prompt" };
            let lines =
                items::labeled_user_lines(&p.text, "user", mode, width - indent, theme, label);
            out.extend(crate::transcript::indent_lines(lines, indent));
        }
        has_prompt = true;
    }
    out
}

/// Keep the ledger and active work below the tabs, outside the scrolling conversation.
fn draw_thread_status(f: &mut Frame, app: &App, area: Rect, theme: &Theme) -> Rect {
    if area.height < 2 { return area; }
    let width = area.width.saturating_sub(1);
    let mut lines = vec![usage_line(app, width as usize, theme)];
    if app.selected_run.is_none() {
        let processes = crate::activity::running_processes(app);
        let list_height = usize::from((area.height / 3).clamp(1, 3));
        if processes.is_empty() && app.running {
            let (activity, _) = crate::activity::current(app);
            lines.push(Line::styled(format!(" {} {activity}", spinner_frame(app, theme)), theme.running()));
        } else {
            for (i, label) in processes.iter().enumerate().take(list_height) {
                let suffix = if i + 1 == list_height && processes.len() > list_height {
                    format!(" (+{} more)", processes.len() - list_height)
                } else { String::new() };
                let room = usize::from(width).saturating_sub(text_width(&suffix) + 3);
                lines.push(Line::from(vec![
                    Span::styled(format!(" {} ", spinner_frame(app, theme)), theme.running()),
                    Span::styled(items::truncate(&items::scrub(label).replace('\n', " "), room, theme.glyphs.ellipsis), theme.running()),
                    Span::styled(suffix, theme.dim())
                ]));
            }
        }
    }
    let height = (lines.len() as u16).min(area.height.saturating_sub(1));
    f.render_widget(Paragraph::new(lines), Rect::new(area.x + 1, area.y, width, height));
    Rect::new(area.x, area.y + height, area.width, area.height - height)
}

/// Keep the current decision beside its pinned owner while the branch scrolls.
fn draw_pinned_question(
    f: &mut Frame,
    app: &App,
    slot: usize,
    child: Option<&crate::transcript::ChildNode>,
    header: Rect,
    area: Rect,
    theme: &Theme,
) -> Rect {
    if area.height < 2 {
        return area;
    }
    let questions: Vec<_> = app.transcript.questions_for_node(slot, child).collect();
    let selected = match &app.transcript.selected_child {
        Some(crate::transcript::ChildNode::Question(id))
            if app.transcript.selected == Some(slot) =>
        {
            questions.iter().position(|q| q.id == *id).unwrap_or(0)
        }
        _ => 0,
    };
    let Some(q) = questions.get(selected) else {
        return area;
    };
    let indent = 2.min(area.width.saturating_sub(12));
    let width = area.width - indent;
    let text = items::scrub(&q.question);
    let lines = wrap_plain(&text, usize::from(width.saturating_sub(2).max(1)));
    let height = (lines.len() as u16)
        .saturating_add(2)
        .min((area.height / 3).max(3))
        .min(area.height - 1);
    let rect = Rect::new(area.x + indent, area.y, width, height);
    if height >= 3 && width >= 12 {
        let title = if questions.len() > 1 {
            format!(" Question {}/{} ", selected + 1, questions.len())
        } else {
            " Pending question ".into()
        };
        let block = Block::bordered()
            .border_set(theme.glyphs.border)
            .border_style(theme.accent())
            .title(title)
            .title_bottom(" F2 answer ");
        f.render_widget(
            Paragraph::new(lines.into_iter().map(Line::from).collect::<Vec<_>>()).block(block),
            rect,
        );
    } else {
        let text = items::truncate(
            &text.replace('\n', " "),
            usize::from(width.saturating_sub(3)),
            theme.glyphs.ellipsis,
        );
        f.render_widget(
            Paragraph::new(Span::styled(format!("? {text}"), theme.accent())),
            rect,
        );
    }
    connections::pinned_question(f, header, rect, theme);
    Rect::new(area.x, area.y + height, area.width, area.height - height)
}

fn draw_transcript(f: &mut Frame, app: &mut App, area: Rect, theme: &Theme, reply_source: &mut Option<(u16, u16)>) -> Option<(u16, u16)> {
    let width = area.width as usize;
    let view_h = area.height as usize;
    if width == 0 || view_h == 0 {
        return None;
    }
    if app.node_focus.is_none() && app.transcript.is_empty() && app.pending.iter().all(|p| p.kind != PendingKind::Start) {
        let lines = welcome_lines(app, theme);
        app.geom.total = lines.len();
        app.geom.view_h = view_h;
        app.geom.floor = 0;
        let n = lines.len();
        let cursor = (app.focus == Focus::Transcript && app.mode.is_command_mode()).then(|| {
            // The cursor rests on the last line of the welcome block.
            let row = n.saturating_sub(1);
            (area.x, area.y + (row.min(view_h - 1)) as u16)
        });
        f.render_widget(Paragraph::new(lines), area);
        return cursor;
    }
    let mut layout = app.transcript.focused_layout(width, theme, app.mode.shows_transcript_details(), app.node_focus.as_ref().filter(|_| !app.focus_main_prompt));
    let extra = pending_start_lines(app, width, theme, layout.total > 0);
    let total = layout.total + extra.len();
    // The bottom view: the last screenful, or the clear point while less than a screenful
    // follows it (a cleared terminal fills from the top).
    let floor = if app.node_focus.is_none() { app.transcript.clear_pos(&layout, width).unwrap_or(0).min(total) } else { 0 };
    let max_top = total.saturating_sub(view_h).max(floor);

    // The cursor stays in view while the view is not following (a fold, a resize or output
    // above it may have moved it).
    layout.frame_rows.extend(extra.iter().enumerate().filter(|(_, l)| items::is_frame_cap(l)).map(|(i, _)| layout.total + i));
    let text_layout = layout.clone().into_text_layout();
    let cursor = app.cursor_row(&text_layout, layout.text_row(total));
    let crow = layout.screen_row(cursor);
    if !app.follow && app.focus == Focus::Transcript {
        let cur = app.top.min(max_top);
        if crow < cur || crow >= cur + view_h {
            app.top = (crow + 1).saturating_sub(view_h / 2).min(max_top);
        }
    }
    let top = if app.follow {
        max_top
    } else {
        app.top.min(max_top)
    };
    app.top = top;
    if app.follow {
        app.seen_bottom = total;
    } else {
        app.seen_bottom = app
            .seen_bottom
            .max(top + view_h)
            .min(total.max(top + view_h));
    }
    app.geom.total = total;
    app.geom.view_h = view_h;
    app.geom.floor = floor;

    let visible = app.transcript.visible(&layout, top, view_h, width, theme);
    let query = app
        .search
        .as_ref()
        .map(|s| s.query.clone())
        .filter(|q| !q.is_empty());
    let selected = if app.focus == Focus::Transcript {
        let slot = layout
            .anchor_of(
                crow,
                0,
                app.transcript.entries.len(),
                app.transcript.dropped,
            )
            .slot;
        Some(slot)
    } else {
        None
    };
    let target = app.reply_target.as_ref().and_then(|id| app.transcript.resolve_node_ref(id));
    let composing_reply = app.focus == Focus::Prompt && app.mode.is_typing() && !app.thread_overview();
    let reply_context = composing_reply.then(|| {
        target.clone().or_else(|| {
            let slot = layout.runs.last()?.slot;
            if slot == app.transcript.entries.len() {
                // A streaming response already has full contrast.
                return None;
            }
            layout.runs.iter().rev().find_map(|run| {
                let entry = app.transcript.entries.get(run.slot)?;
                matches!(entry.item, Item::Daemon(TranscriptItem::User { .. } | TranscriptItem::Assistant { .. }))
                    .then_some((run.slot, None))
            })
        })
    }).flatten();
    // Keep two preceding conversation cards readable. Operational rows and extra
    // lines inside a card do not count as separate conversation turns.
    let reading_row = if composing_reply || app.follow { layout.total } else { crow };
    let stale_before = (!app.thread_overview()).then(|| {
        layout.runs.iter().rev()
            .filter(|run| run.start <= reading_row)
            .filter(|run| app.transcript.entries.get(run.slot).is_some_and(|entry| matches!(
                entry.item, Item::Daemon(TranscriptItem::User { .. } | TranscriptItem::Assistant { .. })
            )))
            .nth(2)
            .map(|run| run.start)
    }).flatten();
    let selected_child = layout.child_at(crow);
    let active_prompt = (app.running && !app.thread_overview()).then(|| app.transcript.active_prompt()).flatten();
    let frame = spinner_frame(app, theme);
    let mut rows: Vec<Line<'static>> = Vec::with_capacity(view_h);
    let mut first_of: Option<usize> = None;
    for (mut line, entry) in visible {
        if let Some(i) = entry {
            let first = first_of != Some(i);
            first_of = Some(i);
            if first
                && let Item::Daemon(TranscriptItem::Tool {
                    status: ToolStatus::Running,
                    ..
                }) = &app.transcript.entries[i].item
                && line.spans.len() > 1
            {
                line.spans[1] = Span::styled(format!("{frame} "), theme.running());
            }
            let child = layout.child_at(top + rows.len());
            let focused = selected == Some(i) && child == selected_child;
            let active = child.map_or_else(|| app.transcript.entry_active(i, active_prompt), |node| app.transcript.child_active(i, node));
            if !layout.show_details && active && !matches!(child, Some(crate::transcript::ChildNode::Question(_))) {
                for span in &mut line.spans { span.style = span.style.patch(theme.running()); }
            } else if !layout.show_details && !active && !focused
                && stale_before.is_some_and(|cutoff| layout.starts[i] < cutoff)
                && !reply_context.as_ref().is_some_and(|(slot, target)| *slot == i && target.as_ref() == child)
            {
                let muted = if theme.color { Style::new().fg(ratatui::style::Color::DarkGray) } else { theme.dim() };
                for span in &mut line.spans { span.style = span.style.patch(muted); }
            }
            if let Some(q) = &query {
                line = highlight_line(line, q, theme.highlight());
            }
        } else {
            first_of = None;
            if !layout.show_details && app.running && layout.live_row(top + rows.len()) {
                for span in &mut line.spans { span.style = span.style.patch(theme.running()); }
            }
        }
        if selected.is_some()
            && ((entry == selected && layout.child_at(top + rows.len()) == selected_child)
                || (entry.is_none()
                    && selected == Some(app.transcript.entries.len())
                    && layout.live_row(top + rows.len())))
        {
            let selection = if theme.color {
                Style::new().bg(ratatui::style::Color::DarkGray)
            } else {
                theme.bold()
            };
            line = line.patch_style(selection);
        }
        rows.push(line);
    }
    let have = rows.len();
    let mut at = top + have;
    // Items past the layout's end: the pending prompts.
    if at >= layout.total {
        for l in extra
            .into_iter()
            .skip(at - layout.total)
            .take(view_h - have)
        {
            rows.push(l);
            at += 1;
        }
    }
    let _ = at;
    // VISUAL selection in the transcript: reverse the selected characters.
    if app.focus == Focus::Transcript && app.twin.win.in_visual() {
        let (grid, logical) = app.transcript_grid();
        if let Some(region) = app.twin_selection(&grid, &logical) {
            for (i, line) in rows.iter_mut().enumerate() {
                if !items::is_frame_cap(line)
                    && let Some((from, to)) = cols_on_row(&grid, &region, layout.text_row(top + i))
                {
                    *line = highlight_cols(std::mem::take(line), from, to, theme.highlight());
                }
            }
        }
    }
    // Borders and padding are painted after Vim selection so copies contain only content.
    for line in &mut rows {
        if line
            .spans
            .first()
            .is_some_and(|s| s.content.trim_start_matches(' ').starts_with(theme.glyphs.border.vertical_left))
            && line.width() < width
        {
            line.spans
                .push(Span::raw(" ".repeat(width - line.width() - 1)));
            line.spans.push(Span::styled(
                theme.glyphs.border.vertical_right,
                theme.dim(),
            ));
        }
    }
    // The cursor: a block on its character.
    let cursor = if app.focus == Focus::Transcript
        && app.mode.is_command_mode()
        && crow >= top
        && crow < top + view_h
        && let Some(line) = rows.get(crow - top)
    {
        let col = layout.screen_col(app.twin.cur, app.transcript.dropped);
        let before: String = items::plain_text(line).chars().take(col).collect();
        let x = text_width(&before).min(width.saturating_sub(1));
        Some((area.x + x as u16, area.y + (crow - top) as u16))
    } else {
        None
    };
    f.render_widget(Paragraph::new(rows), area);
    let inline_target = target.filter(|node| Some(node) != app.node_focus.as_ref()).or_else(|| {
        if app.thread_id.is_some() && app.node_focus.is_none() {
            let root = app.transcript.entries.iter().position(|e| matches!(e.item, Item::Daemon(TranscriptItem::User { .. })))?;
            Some((root, None))
        } else { None }
    });
    if (!layout.show_details || inline_target.is_some())
        && let Some(point) = connections::transcript(f, area, top, &layout, &app.transcript, inline_target, theme)
    {
        *reply_source = Some(point);
    }
    cursor
}

/// `line` with the characters `from..to` shown in `style`.
fn highlight_cols(line: Line<'static>, from: usize, to: usize, style: Style) -> Line<'static> {
    let mut cells: Vec<(char, Style)> = Vec::new();
    for s in &line.spans {
        for c in s.content.chars() {
            cells.push((c, s.style));
        }
    }
    for cell in cells.iter_mut().take(to).skip(from) {
        cell.1 = cell.1.patch(style);
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (c, st) in cells {
        match spans.last_mut() {
            Some(last) if last.style == st => last.content.to_mut().push(c),
            _ => spans.push(Span::styled(c.to_string(), st)),
        }
    }
    Line::from(spans)
}

// ---------------------------------------------------------------------------- overlays

fn overlay_content(
    app: &App,
    inner_w: usize,
    screen_w: usize,
    theme: &Theme,
) -> (String, Vec<Line<'static>>) {
    let dim = theme.dim();
    match app.overlay.clone() {
        Some(Overlay::Help) => {
            let mut lines: Vec<Line<'static>> = Vec::new();
            for l in keymap::help_text() {
                match l {
                    HelpLine::Heading(h) => lines.push(Line::from(Span::styled(h, theme.bold()))),
                    HelpLine::Blank => lines.push(Line::default()),
                    HelpLine::Row { keys, desc } => {
                        let key_w = 24usize.min(inner_w / 2);
                        let first = format!("  {keys:<key_w$} ");
                        let room = inner_w.saturating_sub(text_width(&first)).max(8);
                        for (i, d) in wrap_plain(&desc, room).into_iter().enumerate() {
                            let head = if i == 0 {
                                first.clone()
                            } else {
                                " ".repeat(text_width(&first))
                            };
                            lines.push(Line::from(vec![
                                Span::styled(head, theme.accent()),
                                Span::raw(d),
                            ]));
                        }
                    }
                }
            }
            lines.push(Line::from(Span::styled(
                "Slash commands (or :command)",
                theme.bold(),
            )));
            for l in
                crate::commands::help_lines(crate::commands::COMMANDS, app.capabilities.as_deref())
                    .into_iter()
                    .skip(1)
            {
                for w in wrap_plain(&l, inner_w.max(8)) {
                    lines.push(Line::from(Span::raw(w)));
                }
            }
            (" Help ".to_string(), lines)
        }
        Some(Overlay::Node(properties)) => {
            let live = app.transcript.selected_properties();
            let lines = live.as_ref().unwrap_or(&properties)
                .iter()
                .flat_map(|p| wrap_plain(&items::scrub(p), inner_w.max(1)))
                .map(Line::from)
                .collect();
            (" Node properties ".into(), lines)
        }
        Some(Overlay::Worker) => {
            let mut lines = Vec::new();
            if let Some((_, worker)) = app.selected_worker() {
                let mut field = |name: &str, value: &str| {
                    if !lines.is_empty() {
                        lines.push(Line::default());
                    }
                    lines.push(Line::from(Span::styled(name.to_string(), theme.bold())));
                    for l in items::scrub(value).lines() {
                        lines.extend(wrap_plain(l, inner_w.max(1)).into_iter().map(Line::from));
                    }
                };
                field("Worker", &format!(
                    "{} {} · step {} · {}",
                    worker.role, crate::activity::worker_name(worker), worker.step, crate::activity::worker_phase(worker)
                ));
                field("Task", &worker.task);
                field("Latest result", worker.latest_result.as_deref().unwrap_or("No result reported"));
                let tokens = worker.usage.map_or_else(|| "No usage reported".into(), |u| {
                    format!("{} input · {} output · {} cached input",
                        u.total_prompt_tokens(), u.output_tokens, u.cached_input_tokens)
                });
                field("Tokens", &tokens);
                field("Changed files", &if worker.changed_files.is_empty() {
                    "No file edits reported".into()
                } else {
                    worker.changed_files.join("\n")
                });
                if !worker.progress.is_empty() {
                    let steps = worker.progress.iter()
                        .map(|p| format!("Step {} · {}", p.step, p.detail))
                        .collect::<Vec<_>>().join("\n");
                    field("Recent steps", &steps);
                }
            }
            (" Worker details ".into(), lines)
        }
        Some(Overlay::Inspector(filter)) => {
            let mut lines = Vec::new();
            for l in app.inspector_lines(filter.as_deref()) {
                for w in wrap_plain(&items::scrub(&l), inner_w.max(8)) {
                    lines.push(Line::from(Span::raw(w)));
                }
            }
            let title = match &filter {
                Some(f) => format!(" Inspector ({f}) "),
                None => " Inspector ".to_string(),
            };
            (title, lines)
        }
        Some(Overlay::Approval(id)) => {
            let mut lines = Vec::new();
            if let Some(a) = app.approvals.iter().find(|a| a.id == id) {
                lines.push(Line::from(Span::styled(a.operation.clone(), theme.bold())));
                lines.push(Line::default());
                for l in a
                    .subject
                    .split('\n')
                    .flat_map(|p| hard_wrap(p, inner_w.max(8)))
                {
                    lines.push(Line::from(Span::styled(l, theme.accent())));
                }
                lines.push(Line::default());
                for l in wrap_plain(&format!("why: {}", a.why), inner_w.max(8)) {
                    lines.push(Line::from(Span::styled(l, dim)));
                }
                if a.subject.ends_with("...") && a.subject.chars().count() > 400 {
                    lines.push(Line::default());
                    lines.push(Line::from(Span::styled(
                        "(the text was longer than 400 characters; the rest is not shown)",
                        theme.warn(),
                    )));
                }
            }
            (" Approval: the full command ".to_string(), lines)
        }
        Some(Overlay::Registers) => {
            let mut lines: Vec<Line<'static>> = Vec::new();
            lines.push(Line::from(Span::styled(
                "Type  Name  Content",
                theme.bold(),
            )));
            let regs = app.vim.regs.list();
            if regs.is_empty() {
                lines.push(Line::from(Span::styled(
                    "(no register holds text yet)",
                    dim,
                )));
            }
            for (name, kind, text) in regs {
                let shown: String = items::scrub(&text.replace('\n', "^J"))
                    .chars()
                    .take(inner_w.saturating_sub(14).max(8))
                    .collect();
                lines.push(Line::from(vec![
                    Span::styled(format!("  {kind}   {name:<4}  "), theme.accent()),
                    Span::raw(shown),
                ]));
            }
            (" Registers ".to_string(), lines)
        }
        Some(Overlay::Permissions) => match &app.perm {
            Some(view) => {
                let (title, lines, _) = crate::permissions::overlay_lines(view, inner_w, theme);
                (title, lines)
            }
            None => (String::new(), Vec::new()),
        },
        Some(Overlay::Agatho) => match &app.agatho {
            Some(view) => crate::agatho::overlay_lines(view, inner_w, screen_w >= 100, theme),
            None => (String::new(), Vec::new()),
        },
        None => (String::new(), Vec::new()),
    }
}

fn draw_overlay(f: &mut Frame, app: &mut App, area: Rect, theme: &Theme) {
    if app.overlay.is_none() || area.width < 10 || area.height < 5 {
        return;
    }
    // The agatho report has two columns on a wide screen, so its panel is wider.
    let max_w = if app.overlay == Some(Overlay::Agatho) {
        132
    } else {
        100
    };
    let w = area.width.saturating_sub(4).min(max_w);
    let h = area.height.saturating_sub(1);
    let rect = Rect::new(area.x + (area.width - w) / 2, area.y + 1, w, h);
    let inner_w = (w as usize).saturating_sub(4);
    let (title, lines) = overlay_content(app, inner_w, area.width as usize, theme);
    let view_h = (h as usize).saturating_sub(3);
    let max_scroll = lines.len().saturating_sub(view_h);
    if app.overlay == Some(Overlay::Permissions)
        && let Some(view) = &app.perm
        && let (_, _, Some(sel)) = crate::permissions::overlay_lines(view, inner_w, theme)
    {
        // Keep the selected rule in view.
        if sel < app.overlay_scroll {
            app.overlay_scroll = sel;
        } else if view_h > 0 && sel >= app.overlay_scroll + view_h {
            app.overlay_scroll = sel + 1 - view_h;
        }
    }
    app.overlay_scroll = app.overlay_scroll.min(max_scroll);
    // Clear the whole band of rows, not only the panel: with narrow side margins the text
    // behind would otherwise show through as stray characters beside the border.
    f.render_widget(Clear, Rect::new(area.x, rect.y, area.width, rect.height));
    let block = Block::bordered()
        .border_set(theme.glyphs.border)
        .border_style(theme.dim())
        .title(Span::styled(title, theme.bold()))
        .title_bottom(Line::from(Span::styled(
            match (
                app.overlay.clone(),
                max_scroll > 0,
                app.perm.as_ref().is_some_and(|p| p.log.is_some()),
                app.perm.as_ref().is_some_and(|p| p.field.is_some()),
            ) {
                (Some(Overlay::Agatho), true, _, _) => {
                    " w window · r refresh · y copy json · j/k scroll · q close "
                }
                (Some(Overlay::Agatho), false, _, _) => {
                    " w window · r refresh · y copy json · q close "
                }
                (Some(Overlay::Permissions), _, true, _) => " j/k scroll · l or q back ",
                (Some(Overlay::Permissions), _, _, true) => " enter continue · esc cancel ",
                (Some(Overlay::Permissions), _, _, _) => {
                    " m mode · a add · e edit · dd delete · u undo · l log · j/k select · q close "
                }
                (_, true, _, _) => " q close · j/k scroll ",
                (_, false, _, _) => " q close ",
            },
            theme.dim(),
        )));
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    let shown: Vec<Line<'static>> = lines
        .into_iter()
        .skip(app.overlay_scroll)
        .take(view_h + 1)
        .map(|l| {
            let mut spans = vec![Span::raw(" ")];
            spans.extend(l.spans);
            Line::from(spans)
        })
        .collect();
    f.render_widget(Paragraph::new(shown), inner);
}

fn draw_menu(f: &mut Frame, app: &App, area_above: Rect, theme: &Theme) {
    let entries = app.menu_entries();
    if entries.is_empty() || area_above.height == 0 {
        return;
    }
    let slash = app.mode == Mode::Insert;
    let rows = entries.len().min(MENU_ROWS).min(area_above.height as usize);
    let sel = app.menu_selected.min(entries.len() - 1);
    let start = if sel >= rows { sel + 1 - rows } else { 0 };
    let name_w = entries
        .iter()
        .map(|e| text_width(&e.label) - usize::from(!slash && e.label.starts_with('/')))
        .max()
        .unwrap_or(0)
        + 2;
    let rect = Rect::new(
        area_above.x,
        area_above.y + area_above.height - rows as u16,
        area_above.width,
        rows as u16,
    );
    f.render_widget(Clear, rect);
    let mut lines = Vec::new();
    for (i, e) in entries.iter().enumerate().skip(start).take(rows) {
        let label = if slash {
            e.label.clone()
        } else {
            e.label.trim_start_matches('/').to_string()
        };
        let selected = i == sel;
        let name_style = if selected {
            theme.accent().patch(theme.bold())
        } else {
            Style::new()
        };
        let ascii = theme.glyphs.bar == "|";
        let marker = match (selected, ascii) {
            (true, false) => " ▸ ",
            (true, true) => " > ",
            (false, _) => "   ",
        };
        lines.push(Line::from(vec![
            Span::styled(marker, theme.accent()),
            Span::styled(format!("{label:<name_w$}"), name_style),
            Span::styled(e.summary.clone(), theme.dim()),
        ]));
    }
    f.render_widget(Paragraph::new(lines), rect);
}

/// The picker: the menu, taller (up to half the screen), with the command as its title, group
/// headers, a marker on the current value, unselectable rows dim with their reason, and the
/// filter on the bottom edge. Returns where the cursor goes (after the filter text).
fn draw_picker(f: &mut Frame, app: &App, area_above: Rect, theme: &Theme) -> Option<(u16, u16)> {
    let picker = app.picker.as_ref()?;
    // Borders take two rows; at least one row of content.
    let max_total = ((app.geom.height / 2).max(3)).min(area_above.height as usize);
    if max_total < 3 {
        return None;
    }
    let thread_picker = matches!(picker.choices,
        crate::commands::Choices::ThreadsWithQuestions | crate::commands::Choices::RunningThreads);
    let (lines, sel_line) = picker.layout();
    let items = picker.items.as_deref().unwrap_or(&[]);
    let content = lines.len().max(1).min(max_total - 2);
    let total_h = content + 2;
    let rect = Rect::new(
        area_above.x,
        area_above.y + area_above.height - total_h as u16,
        area_above.width,
        total_h as u16,
    );
    f.render_widget(Clear, rect);
    let width = rect.width as usize;
    let rule = theme.glyphs.rule;
    let ascii = theme.glyphs.bar == "|";
    let edge = |label: &str| {
        let used = text_width(label) + 3;
        Line::from(vec![
            Span::styled(format!(" {rule}{rule} "), theme.dim()),
            Span::styled(label.to_string(), theme.accent().patch(theme.bold())),
            Span::styled(
                format!(" {}", rule.repeat(width.saturating_sub(used + 1))),
                theme.dim(),
            ),
        ])
    };
    let top = edge(&picker.command);
    let (bottom_label, cursor_col) = if picker.filter.is_empty() {
        ("type to filter".to_string(), None)
    } else {
        let label = format!("filter: {}", picker.filter);
        let col = 4 + text_width(&label);
        (label, Some(col))
    };
    let bottom_style = if picker.filter.is_empty() {
        theme.dim()
    } else {
        Style::new()
    };
    let bottom = Line::from(vec![
        Span::styled(format!(" {rule}{rule} "), theme.dim()),
        Span::styled(bottom_label.clone(), bottom_style),
        Span::styled(
            format!(
                " {}",
                rule.repeat(width.saturating_sub(text_width(&bottom_label) + 5))
            ),
            theme.dim(),
        ),
    ]);

    let mut body: Vec<Line<'static>> = Vec::new();
    if picker.items.is_none() {
        body.push(Line::from(Span::styled(
            format!("   loading{}", theme.glyphs.ellipsis),
            theme.dim(),
        )));
    } else if lines.is_empty() {
        body.push(Line::from(Span::styled("   (no match)", theme.dim())));
    } else {
        let value_w = picker
            .visible()
            .iter()
            .map(|i| text_width(if thread_picker { &items[*i].description } else { &items[*i].value }))
            .max()
            .unwrap_or(0)
            .min(if thread_picker { width.saturating_sub(6) } else { width / 2 })
            + 2;
        // The right-hand column (price and context size) only where it fits next to the
        // longest value and description; otherwise it goes before any name is cut.
        let desc_w = picker
            .visible()
            .iter()
            .map(|i| text_width(&items[*i].description))
            .max()
            .unwrap_or(0);
        let right_w = picker
            .visible()
            .iter()
            .map(|i| text_width(&items[*i].right))
            .max()
            .unwrap_or(0);
        let show_right = right_w > 0 && 5 + value_w + desc_w + 2 + right_w + 1 <= width;
        let start = match sel_line {
            Some(sl) if sl >= content => sl + 1 - content,
            _ => 0,
        };
        for line in lines.iter().skip(start).take(content) {
            match line {
                PickerLine::Header(g) => body.push(Line::from(Span::styled(
                    format!("  {}", items::scrub(g)),
                    theme.dim().patch(theme.bold()),
                ))),
                PickerLine::Row(i) => {
                    let c = &items[*i];
                    let selected = picker.selected == Some(*i);
                    let marker = match (selected, ascii) {
                        (true, false) => " ▸ ",
                        (true, true) => " > ",
                        (false, _) => "   ",
                    };
                    let current = if c.current { theme.glyphs.bullet } else { " " };
                    let label = if thread_picker { &c.description } else { &c.value };
                    let value = items::scrub(label);
                    let value = if thread_picker {
                        items::truncate(&value, value_w, theme.glyphs.ellipsis)
                    } else {
                        format!("{value:<value_w$}")
                    };
                    let (value_style, text) = match &c.disabled {
                        Some(reason) => (theme.dim(), items::scrub(reason)),
                        None if thread_picker => (if selected { theme.accent().patch(theme.bold()) } else { Style::new() }, String::new()),
                        None if selected => (
                            theme.accent().patch(theme.bold()),
                            items::scrub(&c.description),
                        ),
                        None => (Style::new(), items::scrub(&c.description)),
                    };
                    let mut spans = vec![
                        Span::styled(marker, theme.accent()),
                        Span::styled(format!("{current} "), theme.accent()),
                        Span::styled(value, value_style),
                        Span::styled(text.clone(), theme.dim()),
                    ];
                    if show_right && !c.right.is_empty() {
                        let used = 5 + value_w + text_width(&text);
                        let right = items::scrub(&c.right);
                        let pad = width.saturating_sub(used + text_width(&right) + 1);
                        spans.push(Span::raw(" ".repeat(pad)));
                        spans.push(Span::styled(right, theme.dim()));
                    }
                    body.push(Line::from(spans));
                }
            }
        }
    }
    let mut all = vec![top];
    all.extend(body);
    while all.len() < total_h - 1 {
        all.push(Line::from(""));
    }
    all.push(bottom);
    f.render_widget(Paragraph::new(all), rect);
    let col = cursor_col.unwrap_or(4);
    Some((
        rect.x + (col as u16).min(rect.width.saturating_sub(1)),
        rect.y + rect.height - 1,
    ))
}

// ---------------------------------------------------------------------------- the frame

fn draw_tabs(f: &mut Frame, app: &App, area: Rect, theme: &Theme) {
    use crate::commands::Choices;
    let picker = app.picker.as_ref().map(|picker| picker.choices);
    let tab = if app.selected_run.is_some() || picker == Some(Choices::RunningThreads) {
        2
    } else if matches!(picker, Some(Choices::PendingQuestions | Choices::ThreadsWithQuestions))
        || (app.mode == Mode::Command && app.cmdline.text().starts_with("answer "))
    {
        1
    } else {
        0
    };
    let questions: usize = if app.thread_overview() {
        app.threads.iter().map(|thread| thread.pending_question_count).sum()
    } else {
        app.ambient.pending_questions.len()
    };
    let workers = app.ambient.worker_activity.len();
    let mut labels = ["Threads".to_owned(), "Questions".to_owned(), "Workers".to_owned()];
    if area.width >= 42 {
        if questions > 0 { labels[1].push_str(&format!(" {questions}")); }
        if workers > 0 { labels[2].push_str(&format!(" {workers}")); }
    } else if area.width < 37 {
        labels = ["Threads".into(), "Ask".into(), "Work".into()];
    }
    let spans = labels.into_iter().enumerate().map(|(i, label)| {
        let shortcut = if area.width >= 57 { format!("Alt+{}", i + 1) } else { (i + 1).to_string() };
        let style = if i == tab { theme.accent().patch(theme.bold()).patch(theme.highlight()) } else { theme.dim() };
        Span::styled(format!(" {shortcut} {label} "), style)
    }).collect::<Vec<_>>();
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// Draw the whole interface.
pub fn draw(f: &mut Frame, app: &mut App, theme: &Theme) {
    let area = f.area();
    app.theme = *theme;
    app.on_resize(area.width as usize, area.height as usize);
    if area.width == 0 || area.height == 0 {
        return;
    }
    let area = if app.has_capability(agd_proto::CAPABILITY_THREADS) && area.height >= 8 {
        draw_tabs(f, app, Rect::new(area.x, area.y, area.width, 1), theme);
        Rect::new(area.x, area.y + 1, area.width, area.height - 1)
    } else {
        area
    };
    let status_in_header = app.thread_id.is_some() && area.height >= 8;
    let area = if status_in_header { draw_thread_status(f, app, area, theme) } else { area };
    let w = area.width as usize;
    let secret = app.secret.is_some();

    // Bottom up: message line, status line, input box, queued lines, activity line, approval.
    let (msg_lines, msg_cursor) = message_lines(app, w, theme);
    let msg_h = (msg_lines.len() as u16)
        .min(area.height.saturating_sub(1))
        .max(1);
    let usage_h = u16::from(area.height >= 3 && !status_in_header);
    let gutter = app.reply_gutter();
    let inner_w = w.saturating_sub(2);
    let iv = input_view(app, inner_w, theme);
    let input_h = (iv.lines.len() as u16 + 2)
        .min(area.height.saturating_sub(msg_h + 1 + usage_h).max(1));

    let queued: Vec<Line<'static>> = app
        .pending
        .iter()
        .filter(|p| p.kind != PendingKind::Start)
        .flat_map(|p| {
            let (g, label) = match p.kind {
                PendingKind::Steer => (theme.glyphs.steer, "steer"),
                _ => (theme.glyphs.queued, "queued"),
            };
            let text = items::scrub(&p.text).replace('\n', " ");
            let line = format!(" {g} {label}: {text}");
            let line = if text_width(&line) > w {
                let mut s: String = line.chars().take(w.saturating_sub(1)).collect();
                s.push_str(theme.glyphs.ellipsis);
                s
            } else {
                line
            };
            [Line::from(Span::styled(line, theme.dim()))]
        })
        .collect();
    let fixed = msg_h + 1 + usage_h + input_h;
    let avail = area.height.saturating_sub(fixed);
    let activity_h = u16::from(app.running && avail >= 3 && !status_in_header);
    let queued_h = (queued.len() as u16)
        .min(avail.saturating_sub(activity_h + 2))
        .min(4);

    let approval = app.current_approval().cloned();
    let abox_lines = approval
        .as_ref()
        .map(|a| approval_box_lines(app, a, w.saturating_sub(4), theme));
    let abox_h = abox_lines.as_ref().map_or(0, |l| {
        (l.len() as u16 + 2).min(avail.saturating_sub(activity_h + queued_h + 2))
    });
    let abox_h = if abox_h < 4 { 0 } else { abox_h };

    let answering = (app.mode == Mode::Command).then(|| app.cmdline.text().strip_prefix("answer ")?.split_whitespace().next()).flatten();
    let panel_questions: Vec<_> = app.ambient.pending_questions.iter().filter(|q| {
        let attached = app.transcript.question_owner(&q.id).is_some();
        if let Some(id) = answering {
            q.id == id && (!attached || avail < 9
                || app.transcript.selected_child.as_ref() != Some(&crate::transcript::ChildNode::Question(q.id.clone())))
        } else {
            !attached
        }
    }).collect();
    let question_count = panel_questions.len();
    let question_lines: Vec<_> = panel_questions.into_iter()
        .flat_map(|q| wrap_plain(&items::scrub(&q.question), w.saturating_sub(4).max(1)))
        .take(if answering.is_some() { avail as usize } else { 4 }).collect();
    let composing_answer = answering.is_some();
    let question_h = if question_lines.is_empty() {
        0
    } else {
        (question_lines.len() as u16)
            .saturating_add(2)
            .min(avail.saturating_sub(activity_h + queued_h + abox_h))
    };
    let (activity, mut processes) = crate::activity::current(app);
    let worker_index = app.selected_worker().map(|(index, _)| index);
    if worker_index.is_some() {
        processes = app.workers().map(crate::activity::worker_row).collect();
    }
    if status_in_header && worker_index.is_none() { processes.clear(); }
    let processes_h = (processes.len().min(u16::MAX as usize) as u16)
        .min(avail.saturating_sub(activity_h + queued_h + abox_h + question_h + 2))
        .min((area.height / 3).max(1));
    let chunks = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(abox_h),
        Constraint::Length(activity_h),
        Constraint::Length(queued_h),
        Constraint::Length(question_h),
        Constraint::Length(input_h),
        Constraint::Length(processes_h),
        Constraint::Length(usage_h),
        Constraint::Length(1),
        Constraint::Length(msg_h),
    ])
    .split(area);
    let (t_area, a_area, act_area, q_area, questions_area, in_area, processes_area, usage_area, st_area, m_area) = (
        chunks[0], chunks[1], chunks[2], chunks[3], chunks[4], chunks[5], chunks[6], chunks[7], chunks[8], chunks[9],
    );
    let inset = |r: Rect| Rect::new(r.x + gutter, r.y, r.width.saturating_sub(gutter), r.height);
    let (t_area, a_area, act_area, q_area, questions_area) = (
        inset(t_area), inset(a_area), inset(act_area), inset(q_area), inset(questions_area)
    );
    let mut reply_source = None;
    let mut pinned_header = None;

    let body = if let Some((slot, child)) = &app.node_focus && t_area.height >= 2 {
        let (kind, title) = if app.focus_main_prompt {
            let title = app.threads.iter().find(|t| Some(&t.id) == app.thread_id.as_ref()).map(|t| t.title.clone());
            ("Thread", title)
        } else {
            (app.transcript.focus_kind(*slot, child.as_ref()), app.transcript.focus_title(*slot, child.as_ref()))
        };
        let height = if t_area.height >= 6 && w >= 14 { 3 } else { 1 };
        let rect = Rect::new(t_area.x, t_area.y, t_area.width, height);
        let text = items::truncate(&items::scrub(title.as_deref().unwrap_or(kind)), w.saturating_sub(2), theme.glyphs.ellipsis);
        let mut header = Paragraph::new(Span::styled(text, theme.bold()));
        if height == 3 {
            header = header.block(Block::bordered().border_set(theme.glyphs.border)
                .border_style(theme.accent()).title(format!(" {kind} ")));
        }
        f.render_widget(header, rect);
        pinned_header = Some(rect);
        reply_source = Some((rect.x, rect.y + u16::from(height == 3)));
        let rest = Rect::new(t_area.x, t_area.y + height, t_area.width, t_area.height - height);
        if !app.focus_main_prompt {
            draw_pinned_question(f, app, *slot, child.as_ref(), rect, rest, theme)
        } else { rest }
    } else {
        t_area
    };
    let transcript_cursor = draw_transcript(f, app, body, theme, &mut reply_source);
    if let Some(header) = pinned_header && !app.mode.shows_transcript_details() {
        connections::bridge_header(f, header, body, theme);
    }

    if let (Some(lines), true) = (abox_lines, abox_h > 0) {
        let block = Block::bordered()
            .border_set(theme.glyphs.border)
            .border_style(theme.warn())
            .title(Span::styled(
                " Approval needed ",
                theme.warn().patch(theme.bold()),
            ))
            .title_top(
                Line::from(Span::styled(
                    if app.approvals.len() > 1 {
                        format!(" {} of {} ", app.approval_cursor + 1, app.approvals.len())
                    } else {
                        String::new()
                    },
                    theme.dim(),
                ))
                .right_aligned(),
            );
        let inner = block.inner(a_area);
        f.render_widget(Clear, a_area);
        f.render_widget(block, a_area);
        let shown: Vec<Line<'static>> = lines
            .into_iter()
            .take(inner.height as usize)
            .map(|l| {
                let mut spans = vec![Span::raw(" ")];
                spans.extend(l.spans);
                Line::from(spans)
            })
            .collect();
        f.render_widget(Paragraph::new(shown), inner);
    }

    if activity_h > 0 {
        let secs = app
            .turn_started
            .map_or(0, |t| app.now.saturating_duration_since(t).as_secs());
        let g = &theme.glyphs;
        let mut metrics = vec![Span::styled(format!(" {secs}s"), theme.dim())];
        if app.turn_in + app.turn_out > 0 {
            metrics.push(Span::styled(
                format!(
                    " {} {} {} {} {}",
                    g.sep,
                    g.up,
                    compact_tokens(app.turn_in),
                    g.down,
                    compact_tokens(app.turn_out)
                ),
                theme.dim(),
            ));
        }
        if app
            .capabilities
            .as_ref()
            .is_some_and(|c| c.iter().any(|c| c == "interrupt"))
        {
            metrics.push(Span::styled(
                format!(" {} esc to interrupt", g.sep),
                theme.dim(),
            ));
        }
        let room = w.saturating_sub(3 + spans_width(&metrics)).max(w.saturating_sub(3).min(24));
        let mut spans = vec![
            Span::styled(format!(" {} ", spinner_frame(app, theme)), theme.running()),
            Span::styled(items::truncate(&activity, room, g.ellipsis), theme.bold().patch(theme.running())),
        ];
        spans.extend(metrics);
        f.render_widget(Paragraph::new(Line::from(spans)), act_area);
    }
    if queued_h > 0 {
        f.render_widget(
            Paragraph::new(
                queued
                    .into_iter()
                    .take(queued_h as usize)
                    .collect::<Vec<_>>(),
            ),
            q_area,
        );
    }

    if question_h > 0 {
        let title = if composing_answer {
            " Answering question ".into()
        } else if question_count == 1 {
            " Pending question ".to_string()
        } else {
            format!(" {question_count} pending questions ")
        };
        let block = Block::bordered()
            .border_set(theme.glyphs.border)
            .border_style(theme.accent())
            .title(title)
            .title_bottom(if composing_answer {
                " Enter send · Esc cancel "
            } else {
                " F2 answer "
            });
        f.render_widget(
            Paragraph::new(
                question_lines
                    .into_iter()
                    .map(Line::from)
                    .collect::<Vec<_>>(),
            )
            .block(block),
            questions_area,
        );
    }

    // Input box.
    let mode = app.current_mode();
    let border_style = match mode {
        Mode::Insert | Mode::Secret => Style::new(),
        _ => theme.dim(),
    };
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_set(theme.glyphs.border)
        .border_style(border_style);
    if app.has_capability(agd_proto::CAPABILITY_THREADS) && !secret && app.confirm.is_none() {
        let title = if app.composer_question().is_some() {
            Some(" Answer question ")
        } else if app.thread_overview() {
            Some(" New thread ")
        } else {
            None
        };
        if let Some(title) = title {
            block = block.title_top(Span::styled(title, theme.accent()));
        }
    }
    if app.composer_question().is_some() && !secret && app.confirm.is_none() {
        let hint = if in_area.width >= 42 { " Enter answer · Alt+Enter follow-up " } else { " Enter answer " };
        block = block.title_bottom(Span::styled(hint, theme.accent()));
    }
    if app.workers().next().is_some() && !secret && (app.composer_question().is_none() || in_area.width >= 52) {
        block = block.title_bottom(
            Line::from(Span::styled(" F3 workers ", theme.dim())).alignment(Alignment::Right),
        );
    }
    let unseen = if app.follow {
        0
    } else {
        app.geom.total.saturating_sub(app.seen_bottom)
    };
    if unseen > 0 {
        block = block.title_top(
            Line::from(Span::styled(
                format!(" {} new output ", theme.glyphs.down),
                theme.dim(),
            ))
            .alignment(Alignment::Right),
        );
    }
    let inner = block.inner(in_area);
    f.render_widget(block, in_area);
    let skip = iv.lines.len().saturating_sub(inner.height as usize);
    f.render_widget(
        Paragraph::new(iv.lines.into_iter().skip(skip).collect::<Vec<_>>()),
        inner,
    );

    if gutter > 0 && let Some(point) = reply_source {
        connections::reply(f, area.x, point, in_area, theme);
    }

    if processes_h > 0 {
        let mut lines = Vec::new();
        let height = processes_h as usize;
        let first = worker_index.unwrap_or(0).saturating_sub(height - 1);
        for (i, row) in processes.iter().enumerate().skip(first).take(height) {
            if worker_index.is_none() && i + 1 == height && processes.len() > height && height > 1 {
                lines.push(Line::from(format!(" +{} more processes", processes.len() - i)));
                break;
            }
            let finished = worker_index.is_some() && i >= app.ambient.worker_activity.len();
            let prefix = if finished { theme.glyphs.dot_off } else { spinner_frame(app, theme) };
            let style = if finished { theme.dim() } else { theme.running() };
            let mut line = Line::styled(format!(" {prefix} {}", items::scrub(row).replace('\n', " ")), style);
            if worker_index == Some(i) {
                line = line.style(theme.highlight());
            }
            lines.push(line);
        }
        f.render_widget(Paragraph::new(lines), processes_area);
    }

    f.render_widget(Paragraph::new(usage_line(app, w, theme)), usage_area);
    f.render_widget(Paragraph::new(status_line(app, w, theme)), st_area);
    f.render_widget(Paragraph::new(msg_lines), m_area);

    // The menu sits on top of the transcript, just above the input box.
    if app.menu_open() && !secret && worker_index.is_none() {
        let above = Rect::new(area.x, area.y, area.width, in_area.y.saturating_sub(area.y));
        draw_menu(f, app, above, theme);
    }
    // An overlay first, so a picker opened from it (`/permissions`) sits on top of it.
    let above_footer = Rect::new(area.x, area.y, area.width, usage_area.y.saturating_sub(area.y));
    draw_overlay(f, app, above_footer, theme);
    let mut picker_cursor = None;
    if app.picker.is_some() && !secret {
        let above = Rect::new(area.x, area.y, area.width, in_area.y.saturating_sub(area.y));
        picker_cursor = draw_picker(f, app, above, theme);
    }

    // The cursor: in the prompt, or on the `:` / `/` line, or on the picker's filter.
    if let Some(pos) = picker_cursor {
        f.set_cursor_position(pos);
    } else if app.overlay.is_none() && worker_index.is_none() {
        if msg_cursor.is_none()
            && let Some(pos) = transcript_cursor
        {
            f.set_cursor_position(pos);
            return;
        }
        if msg_cursor.is_none() && app.focus == Focus::Approval && app.mode.is_command_mode() {
            return;
        }
        match msg_cursor {
            Some((row, col)) => {
                f.set_cursor_position((
                    m_area.x + (col as u16).min(m_area.width.saturating_sub(1)),
                    m_area.y + row as u16,
                ));
            }
            None if inner.width > 0 && inner.height > 0 => {
                let row = iv
                    .cursor
                    .0
                    .saturating_sub(skip)
                    .min(inner.height as usize - 1);
                let col = iv.cursor.1.min(inner.width as usize - 1);
                f.set_cursor_position((inner.x + col as u16, inner.y + row as u16));
            }
            None => {}
        }
    }
}

/// The text of a buffer, one string per row, trailing spaces trimmed.
pub fn buffer_lines(buf: &Buffer) -> Vec<String> {
    let area = buf.area;
    (0..area.height)
        .map(|y| {
            let mut row = String::new();
            let mut skip = 0usize;
            for x in 0..area.width {
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                if let Some(cell) = buf.cell((area.x + x, area.y + y)) {
                    let sym = cell.symbol();
                    skip = UnicodeWidthStr::width(sym).saturating_sub(1);
                    row.push_str(sym);
                }
            }
            row.trim_end().to_string()
        })
        .collect()
}

/// Render `app` once on a test backend and return the screen as plain text (the `--once`
/// output and the reviewer snapshots).
pub fn render_plain(app: &mut App, width: u16, height: u16, theme: &Theme) -> String {
    let (w, h) = (width.max(1), height.max(1));
    let mut terminal = match Terminal::new(TestBackend::new(w, h)) {
        Ok(t) => t,
        Err(_) => return String::new(),
    };
    // Draw twice: the first pass learns the geometry that keys such as scrolling rely on.
    for _ in 0..2 {
        let _ = terminal.draw(|f| draw(f, app, theme));
    }
    let lines = buffer_lines(terminal.backend().buffer());
    let mut out = lines.join("\n");
    out.push('\n');
    out
}
