//! Marks that rendering leaves on rows so the transcript's Vim window can tell decoration from
//! text. They live in style fields that no drawing code reads: a span whose style *removes*
//! `HIDDEN` is gutter (a glyph, a rule, an indent), a line whose style removes `SLOW_BLINK`
//! continues the row above at a space, `RAPID_BLINK` at a broken word, and `HIDDEN` on the line
//! means a row of pure decoration. Removing a modifier a cell never has changes nothing on
//! screen.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::vim::Join;

/// What a rendered row is to a yank.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mark {
    #[default]
    Plain,
    /// A soft wrap at a space of the row above.
    Space,
    /// A soft wrap inside a word, or of code, of the row above.
    Hard,
    /// Decoration only (a code block's language label).
    Skip,
}

const GUTTER: Modifier = Modifier::HIDDEN;
const SPACE: Modifier = Modifier::SLOW_BLINK;
const HARD: Modifier = Modifier::RAPID_BLINK;
const SKIP: Modifier = Modifier::HIDDEN;

/// Mark a span as gutter.
pub fn gutter(span: Span<'static>) -> Span<'static> {
    span.patch_style(Style::new().remove_modifier(GUTTER))
}

pub fn is_gutter(span: &Span<'_>) -> bool {
    span.style.sub_modifier.contains(GUTTER)
}

pub fn marked(mut line: Line<'static>, mark: Mark) -> Line<'static> {
    let m = match mark {
        Mark::Plain => return line,
        Mark::Space => SPACE,
        Mark::Hard => HARD,
        Mark::Skip => SKIP,
    };
    line.style = line.style.remove_modifier(m);
    line
}

pub fn mark_of(line: &Line<'_>) -> Mark {
    let sub = line.style.sub_modifier;
    if sub.contains(SKIP) {
        Mark::Skip
    } else if sub.contains(HARD) {
        Mark::Hard
    } else if sub.contains(SPACE) {
        Mark::Space
    } else {
        Mark::Plain
    }
}

pub fn join_of(line: &Line<'_>) -> Option<Join> {
    match mark_of(line) {
        Mark::Space => Some(Join::Space),
        Mark::Hard => Some(Join::Hard),
        _ => None,
    }
}

/// Characters in the run of gutter spans at the start of the row.
pub fn gutter_width(line: &Line<'_>) -> usize {
    line.spans
        .iter()
        .take_while(|s| is_gutter(s))
        .map(|s| s.content.chars().count())
        .sum()
}
