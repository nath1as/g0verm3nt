//! Markdown to styled, width-wrapped terminal lines, and the word wrapper it uses.

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

use crate::rowmark::{self, Mark};
use crate::theme::Theme;

/// Display width of a string.
pub fn text_width(s: &str) -> usize {
    s.chars().map(|c| c.width().unwrap_or(0)).sum()
}

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|s| text_width(&s.content)).sum()
}

struct Word {
    parts: Vec<(String, Style)>,
    width: usize,
}

fn split_words(spans: &[Span<'static>]) -> Vec<Word> {
    let mut words = Vec::new();
    let mut cur = Word {
        parts: Vec::new(),
        width: 0,
    };
    for span in spans {
        let mut piece = String::new();
        for ch in span.content.chars() {
            if ch == ' ' || ch == '\t' {
                if !piece.is_empty() {
                    cur.parts.push((std::mem::take(&mut piece), span.style));
                }
                if !cur.parts.is_empty() {
                    words.push(std::mem::replace(
                        &mut cur,
                        Word {
                            parts: Vec::new(),
                            width: 0,
                        },
                    ));
                }
            } else {
                cur.width += ch.width().unwrap_or(0);
                piece.push(ch);
            }
        }
        if !piece.is_empty() {
            cur.parts.push((piece, span.style));
        }
    }
    if !cur.parts.is_empty() {
        words.push(cur);
    }
    words
}

/// Greedy word wrap of styled spans to `width` columns. A word longer than a line is broken
/// by characters. Always returns at least one (possibly empty) line.
pub fn wrap_spans(spans: &[Span<'static>], width: usize) -> Vec<Vec<Span<'static>>> {
    wrap_spans_marked(spans, width)
        .into_iter()
        .map(|(l, _)| l)
        .collect()
}

/// [`wrap_spans`] that also says, for every line after the first, whether it starts in the
/// middle of a word that had to be broken.
pub fn wrap_spans_marked(spans: &[Span<'static>], width: usize) -> Vec<(Vec<Span<'static>>, Mark)> {
    let width = width.max(1);
    let mut lines: Vec<Vec<Span<'static>>> = Vec::new();
    let mut marks: Vec<Mark> = vec![Mark::Plain];
    let mut line: Vec<Span<'static>> = Vec::new();
    let mut lw = 0usize;
    for word in split_words(spans) {
        if lw > 0 && lw + 1 + word.width <= width {
            line.push(Span::raw(" "));
            lw += 1;
        } else if lw > 0 {
            lines.push(std::mem::take(&mut line));
            marks.push(Mark::Space);
            lw = 0;
        }
        if word.width <= width {
            for (t, st) in word.parts {
                line.push(Span::styled(t, st));
            }
            lw += word.width;
        } else {
            for (t, st) in word.parts {
                let mut chunk = String::new();
                for ch in t.chars() {
                    let cw = ch.width().unwrap_or(0);
                    if lw + cw > width && lw > 0 {
                        if !chunk.is_empty() {
                            line.push(Span::styled(std::mem::take(&mut chunk), st));
                        }
                        lines.push(std::mem::take(&mut line));
                        marks.push(Mark::Hard);
                        lw = 0;
                    }
                    chunk.push(ch);
                    lw += cw;
                }
                if !chunk.is_empty() {
                    line.push(Span::styled(chunk, st));
                }
            }
        }
    }
    lines.push(line);
    lines.into_iter().zip(marks).collect()
}

/// Hard wrap (no word boundaries) used for code and preformatted text.
pub fn hard_wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cw = 0;
    for ch in text.chars() {
        let w = ch.width().unwrap_or(0);
        if cw + w > width && cw > 0 {
            out.push(std::mem::take(&mut cur));
            cw = 0;
        }
        cur.push(ch);
        cw += w;
    }
    out.push(cur);
    out
}

/// Plain text wrapped by words (no styling), for notices and summaries.
pub fn wrap_plain(text: &str, width: usize) -> Vec<String> {
    wrap_spans(&[Span::raw(text.to_string())], width)
        .into_iter()
        .map(|l| l.into_iter().map(|s| s.content.into_owned()).collect())
        .collect()
}

struct Logical {
    first: Vec<Span<'static>>,
    rest: Vec<Span<'static>>,
    body: Vec<Span<'static>>,
    code: bool,
    /// A row of decoration only (a code block's language label).
    skip: bool,
}

struct Renderer<'t> {
    theme: &'t Theme,
    lines: Vec<Logical>,
    cur: Vec<Span<'static>>,
    bold: u32,
    italic: u32,
    strike: u32,
    link: u32,
    heading: bool,
    quote: usize,
    /// Content indent of each enclosing list item.
    items: Vec<usize>,
    /// Counter of each enclosing list (`None` for bullets).
    lists: Vec<Option<u64>>,
    marker: Option<String>,
    first_in_item: bool,
    code: Option<(String, String)>,
    link_url: Vec<String>,
    table_row: Vec<Span<'static>>,
    in_table_head: bool,
    in_table: bool,
}

impl<'t> Renderer<'t> {
    fn new(theme: &'t Theme) -> Self {
        Self {
            theme,
            lines: Vec::new(),
            cur: Vec::new(),
            bold: 0,
            italic: 0,
            strike: 0,
            link: 0,
            heading: false,
            quote: 0,
            items: Vec::new(),
            lists: Vec::new(),
            marker: None,
            first_in_item: false,
            code: None,
            link_url: Vec::new(),
            table_row: Vec::new(),
            in_table_head: false,
            in_table: false,
        }
    }

    fn style(&self) -> Style {
        let mut s = Style::new();
        if self.bold > 0 || self.heading {
            s = s.add_modifier(Modifier::BOLD);
        }
        if self.italic > 0 {
            s = s.add_modifier(Modifier::ITALIC);
        }
        if self.strike > 0 {
            s = s.add_modifier(Modifier::CROSSED_OUT);
        }
        if self.link > 0 {
            s = s.patch(self.theme.underline());
        }
        s
    }

    fn quote_prefix(&self) -> Vec<Span<'static>> {
        (0..self.quote)
            .map(|_| {
                rowmark::gutter(Span::styled(
                    format!("{} ", self.theme.glyphs.quote),
                    self.theme.dim(),
                ))
            })
            .collect()
    }

    fn blank_before_block(&mut self) {
        let last_blank = self
            .lines
            .last()
            .is_none_or(|l| l.body.is_empty() && l.first.is_empty() && !l.code);
        if !self.lines.is_empty() && !last_blank && !(self.first_in_item && self.marker.is_some()) {
            let mut first = self.quote_prefix();
            first.truncate(self.quote);
            self.lines.push(Logical {
                first: first.clone(),
                rest: first,
                body: Vec::new(),
                code: false,
                skip: false,
            });
        }
    }

    fn push_text(&mut self, text: &str) {
        let style = self.style();
        self.cur.push(Span::styled(text.to_string(), style));
    }

    fn flush(&mut self) {
        if self.cur.is_empty() && self.marker.is_none() {
            return;
        }
        let body = std::mem::take(&mut self.cur);
        let mut first = self.quote_prefix();
        let mut rest = first.clone();
        let outer: usize = self.items.iter().rev().skip(1).sum();
        let indent: usize = self.items.iter().sum();
        let pad = |n: usize| Span::raw(" ".repeat(n));
        match self.marker.take() {
            Some(marker) => {
                first.push(pad(outer));
                first.push(Span::styled(marker, self.theme.dim()));
            }
            None => first.push(pad(indent)),
        }
        rest.push(pad(indent));
        self.lines.push(Logical {
            first,
            rest,
            body,
            code: false,
            skip: false,
        });
        self.first_in_item = false;
    }

    fn code_lines(&mut self) {
        let Some((lang, text)) = self.code.take() else {
            return;
        };
        let mut prefix = self.quote_prefix();
        prefix.push(rowmark::gutter(Span::raw(
            " ".repeat(self.items.iter().sum()),
        )));
        prefix.push(rowmark::gutter(Span::styled(
            format!("{} ", self.theme.glyphs.bar),
            self.theme.dim(),
        )));
        let mut push = |body: Vec<Span<'static>>, skip: bool| {
            self.lines.push(Logical {
                first: prefix.clone(),
                rest: prefix.clone(),
                body,
                code: true,
                skip,
            });
        };
        if !lang.is_empty() {
            push(
                vec![Span::styled(
                    lang,
                    self.theme.dim().add_modifier(Modifier::ITALIC),
                )],
                true,
            );
        }
        let text = text.strip_suffix('\n').unwrap_or(&text);
        for l in text.split('\n') {
            push(vec![Span::raw(l.replace('\t', "    "))], false);
        }
    }

    fn event(&mut self, ev: Event<'_>) {
        match ev {
            Event::Start(tag) => match tag {
                Tag::Paragraph => self.blank_before_block(),
                Tag::Heading { .. } => {
                    self.blank_before_block();
                    self.heading = true;
                }
                Tag::BlockQuote(_) => {
                    self.blank_before_block();
                    self.quote += 1;
                }
                Tag::CodeBlock(kind) => {
                    self.blank_before_block();
                    let lang = match kind {
                        CodeBlockKind::Fenced(l) => {
                            l.split_whitespace().next().unwrap_or("").to_string()
                        }
                        CodeBlockKind::Indented => String::new(),
                    };
                    self.code = Some((lang, String::new()));
                }
                Tag::List(start) => {
                    if self.items.is_empty() {
                        self.blank_before_block();
                    } else {
                        self.flush();
                    }
                    self.lists.push(start);
                }
                Tag::Item => {
                    self.flush();
                    let marker = match self.lists.last_mut() {
                        Some(Some(n)) => {
                            let m = format!("{n}. ");
                            *n += 1;
                            m
                        }
                        _ => format!("{} ", self.theme.glyphs.list),
                    };
                    self.items.push(text_width(&marker));
                    self.marker = Some(marker);
                    self.first_in_item = true;
                }
                Tag::Emphasis => self.italic += 1,
                Tag::Strong => self.bold += 1,
                Tag::Strikethrough => self.strike += 1,
                Tag::Link { dest_url, .. } => {
                    self.link += 1;
                    self.link_url.push(dest_url.to_string());
                }
                Tag::Image { .. } => self.push_text("[image: "),
                Tag::Table(_) => {
                    self.blank_before_block();
                    self.in_table = true;
                }
                Tag::TableHead => self.in_table_head = true,
                Tag::TableRow | Tag::TableCell => {}
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Paragraph | TagEnd::Heading(_) => {
                    self.flush();
                    self.heading = false;
                }
                TagEnd::BlockQuote(_) => {
                    self.flush();
                    self.quote = self.quote.saturating_sub(1);
                }
                TagEnd::CodeBlock => self.code_lines(),
                TagEnd::List(_) => {
                    self.flush();
                    self.lists.pop();
                }
                TagEnd::Item => {
                    self.flush();
                    self.items.pop();
                    self.first_in_item = false;
                }
                TagEnd::Emphasis => self.italic = self.italic.saturating_sub(1),
                TagEnd::Strong => self.bold = self.bold.saturating_sub(1),
                TagEnd::Strikethrough => self.strike = self.strike.saturating_sub(1),
                TagEnd::Link => {
                    self.link = self.link.saturating_sub(1);
                    if let Some(url) = self.link_url.pop() {
                        let shown: String = self.cur.iter().map(|s| s.content.as_ref()).collect();
                        if !url.is_empty() && !shown.ends_with(&url) && !shown.contains(&url) {
                            self.cur
                                .push(Span::styled(format!(" ({url})"), self.theme.dim()));
                        }
                    }
                }
                TagEnd::Image => self.push_text("]"),
                TagEnd::TableCell => {
                    let cell = std::mem::take(&mut self.cur);
                    if !self.table_row.is_empty() {
                        self.table_row.push(Span::styled(" │ ", self.theme.dim()));
                    }
                    for mut s in cell {
                        if self.in_table_head {
                            s.style = s.style.add_modifier(Modifier::BOLD);
                        }
                        self.table_row.push(s);
                    }
                }
                TagEnd::TableHead | TagEnd::TableRow => {
                    self.cur = std::mem::take(&mut self.table_row);
                    self.flush();
                    if matches!(tag, TagEnd::TableHead) {
                        self.in_table_head = false;
                    }
                }
                TagEnd::Table => self.in_table = false,
                _ => {}
            },
            Event::Text(t) => {
                if let Some((_, buf)) = self.code.as_mut() {
                    buf.push_str(&t);
                } else {
                    self.push_text(&t);
                }
            }
            Event::Code(t) => {
                let style = self.style().patch(self.theme.accent());
                self.cur.push(Span::styled(t.to_string(), style));
            }
            Event::InlineHtml(t) | Event::Html(t) => self.push_text(&t),
            Event::SoftBreak => self.push_text(" "),
            Event::HardBreak => self.flush(),
            Event::Rule => {
                self.blank_before_block();
                self.lines.push(Logical {
                    first: vec![Span::raw("")],
                    rest: vec![Span::raw("")],
                    body: vec![Span::styled(
                        self.theme.glyphs.rule.repeat(24),
                        self.theme.dim(),
                    )],
                    code: true,
                    skip: false,
                });
            }
            Event::TaskListMarker(done) => self.push_text(if done { "[x] " } else { "[ ] " }),
            _ => {}
        }
    }
}

/// Render Markdown `text` into lines wrapped to `width` columns (no left margin).
pub fn render_markdown(text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let width = width.max(4);
    let opts = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    let mut r = Renderer::new(theme);
    for ev in Parser::new_ext(text, opts) {
        r.event(ev);
    }
    r.flush();
    r.code_lines();
    let mut out = Vec::new();
    for l in r.lines {
        let fw = spans_width(&l.first);
        let rw = spans_width(&l.rest);
        let avail = width.saturating_sub(fw.max(rw)).max(1);
        if l.code {
            let text: String = l.body.iter().map(|s| s.content.as_ref()).collect();
            let style = l.body.first().map(|s| s.style).unwrap_or_default();
            for (i, part) in hard_wrap(&text, avail).into_iter().enumerate() {
                let mut spans = if i == 0 {
                    l.first.clone()
                } else {
                    l.rest.clone()
                };
                spans.push(Span::styled(part, style));
                let mark = if l.skip {
                    Mark::Skip
                } else if i > 0 {
                    Mark::Hard
                } else {
                    Mark::Plain
                };
                out.push(rowmark::marked(Line::from(spans), mark));
            }
        } else if l.body.is_empty() {
            out.push(Line::from(l.first));
        } else {
            for (i, (wl, mark)) in wrap_spans_marked(&l.body, avail).into_iter().enumerate() {
                let mut spans = if i == 0 {
                    l.first.clone()
                } else {
                    l.rest.clone()
                };
                // Keep continuation lines aligned with the text after the marker.
                if i == 0 && fw < rw {
                    spans.push(Span::raw(" ".repeat(rw - fw)));
                }
                spans.extend(wl);
                out.push(rowmark::marked(Line::from(spans), mark));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    const FIXTURE: &str = "# Title\n\nSome *emphasis*, **strong** text and `code span` with a [link](https://example.com).\n\n- first item\n- second item that is long enough to need wrapping onto another line\n  - nested\n\n1. one\n2. two\n\n> quoted text\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n\nA final paragraph that is long enough to wrap across more than one line when the width is small.";

    #[test]
    fn fixture_renders_every_block_kind() {
        let theme = Theme::new(false, true);
        let lines = render_markdown(FIXTURE, 40, &theme);
        let text = plain(&lines);
        let all = text.join("\n");
        assert!(text[0] == "Title", "{text:?}");
        assert!(all.contains("• first item"), "{all}");
        assert!(all.contains("1. one") && all.contains("2. two"));
        assert!(all.contains("▎ quoted text"));
        assert!(all.contains("│ rust"), "language name: {all}");
        assert!(all.contains("│ fn main() {"));
        assert!(all.contains("│     println!(\"hi\");"));
        assert!(all.contains("https://example.com"));
        assert!(all.contains("code span"));
        for l in &text {
            assert!(text_width(l) <= 40, "line too wide: {l:?}");
        }
        // The long list item wraps with a hanging indent.
        let idx = text
            .iter()
            .position(|l| l.starts_with("• second item"))
            .unwrap();
        assert!(text[idx + 1].starts_with("  "), "{text:?}");
        // Bold, italic, inline code and the underlined link carry their styles.
        let flat: Vec<&Span> = lines.iter().flat_map(|l| l.spans.iter()).collect();
        let has = |t: &str, m: Modifier| {
            flat.iter()
                .any(|s| s.content.contains(t) && s.style.add_modifier.contains(m))
        };
        assert!(has("Title", Modifier::BOLD));
        assert!(has("strong", Modifier::BOLD));
        assert!(has("emphasis", Modifier::ITALIC));
        assert!(has("link", Modifier::UNDERLINED));
    }

    #[test]
    fn inline_code_uses_the_accent_colour() {
        let theme = Theme::new(true, true);
        let lines = render_markdown("use `cargo test` now", 40, &theme);
        for word in ["cargo", "test"] {
            let span = lines[0].spans.iter().find(|s| s.content == word).unwrap();
            assert_eq!(span.style.fg, theme.accent().fg, "{word}");
        }
        let plain = lines[0].spans.iter().find(|s| s.content == "use").unwrap();
        assert_eq!(plain.style.fg, None);
    }

    #[test]
    fn long_lines_wrap_at_the_width_and_long_words_break() {
        let theme = Theme::new(false, true);
        let text = "word ".repeat(30);
        for w in [10usize, 25, 60] {
            let lines = plain(&render_markdown(&text, w, &theme));
            assert!(lines.len() > 1);
            assert!(lines.iter().all(|l| text_width(l) <= w), "{lines:?}");
            assert_eq!(lines.join(" ").split_whitespace().count(), 30);
        }
        let long = "x".repeat(50);
        let lines = plain(&render_markdown(&long, 20, &theme));
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines.iter().all(|l| text_width(l) <= 20));
        // Wide characters are counted by display width.
        let wide = "漢字".repeat(10);
        assert!(
            plain(&render_markdown(&wide, 10, &theme))
                .iter()
                .all(|l| text_width(l) <= 10)
        );
    }

    #[test]
    fn code_block_lines_are_hard_wrapped_with_the_rule() {
        let theme = Theme::new(false, true);
        let lines = plain(&render_markdown(
            "```\nabcdefghijklmnopqrstuvwxyz\n```",
            12,
            &theme,
        ));
        assert!(lines.len() >= 3, "{lines:?}");
        assert!(lines.iter().all(|l| l.starts_with("│ ")));
    }

    #[test]
    fn unterminated_fence_and_empty_text_do_not_panic() {
        let theme = Theme::new(false, true);
        assert!(render_markdown("", 20, &theme).is_empty());
        assert!(!render_markdown("```rust\nfn x(", 20, &theme).is_empty());
        let _ = render_markdown("| a | b |\n|---|---|\n| 1 | 2 |", 20, &theme);
    }
}
