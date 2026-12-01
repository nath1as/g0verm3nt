//! The text-grid abstraction every motion, text object and operator is written against.
//!
//! A grid is a list of lines of text. Positions are `(row, col)` with `col` counting
//! characters (not bytes, not display cells). A column equal to the line length is the "NUL"
//! position after the last character, which Vim's word motions visit.
//!
//! [`TextGrid`] is read-only; [`TextBuf`] adds editing. The prompt buffer implements both, and the
//! transcript's rendered rows implement [`TextBuf`] as a read-only buffer (`editable() == false`).

use std::borrow::Cow;

use unicode_width::UnicodeWidthChar;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Hash)]
pub struct Pos {
    pub row: usize,
    pub col: usize,
}

impl Pos {
    pub const fn new(row: usize, col: usize) -> Self {
        Self { row, col }
    }
}

/// How a row continues the row above it when it is only a soft wrap of one logical line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Join {
    /// Wrapped at a space: yanking puts one space back.
    Space,
    /// A word was broken (or code wrapped): yanking joins with nothing.
    Hard,
}

pub trait TextGrid {
    /// Number of lines, at least 1.
    fn line_count(&self) -> usize;
    /// The text of one line without its line break.
    fn line(&self, row: usize) -> Cow<'_, str>;
    /// Leading characters of a row that are decoration (gutter glyphs), left out of yanks.
    fn gutter(&self, _row: usize) -> usize {
        0
    }
    /// `Some` when the row only continues the logical line of the row above.
    fn join_prev(&self, _row: usize) -> Option<Join> {
        None
    }
    /// A row of pure decoration (a code block's language label): left out of yanks.
    fn skip_yank(&self, _row: usize) -> bool {
        false
    }
}

/// An editable (or deliberately read-only) grid.
pub trait TextBuf: TextGrid {
    fn editable(&self) -> bool;
    /// Replace the text from `start` up to (not including) `end` with `text`. A position at
    /// the line length stands for the line break; `end` may be `(line_count, 0)` for the very
    /// end. Never called when `editable()` is false.
    fn replace(&mut self, start: Pos, end: Pos, text: &str);
    /// Replace everything (undo and redo).
    fn set_text(&mut self, text: &str);
}

pub trait GridExt: TextGrid {
    fn len(&self, row: usize) -> usize {
        self.line(row).chars().count()
    }
    fn chars(&self, row: usize) -> Vec<char> {
        self.line(row).chars().collect()
    }
    fn last_row(&self) -> usize {
        self.line_count().saturating_sub(1)
    }
    fn char_at(&self, p: Pos) -> Option<char> {
        self.line(p.row).chars().nth(p.col)
    }
    fn first_nonblank(&self, row: usize) -> usize {
        let l = self.line(row);
        let n = l.chars().count();
        l.chars()
            .position(|c| !is_blank(c))
            .unwrap_or(n.saturating_sub(1).min(n))
    }
    /// Index of the last character, 0 for an empty line.
    fn last_col(&self, row: usize) -> usize {
        self.len(row).saturating_sub(1)
    }
    fn is_white_line(&self, row: usize) -> bool {
        self.line(row).chars().all(is_blank)
    }
    fn text(&self) -> String {
        (0..self.line_count())
            .map(|r| self.line(r).into_owned())
            .collect::<Vec<_>>()
            .join("\n")
    }
    /// Display cell where character `col` of `row` starts.
    fn vcol(&self, row: usize, col: usize) -> usize {
        self.line(row).chars().take(col).map(cell_width).sum()
    }
    /// The position just after `p`, crossing line breaks (`None` at the very end).
    fn end_of_buffer(&self) -> Pos {
        let r = self.last_row();
        Pos::new(r, self.len(r))
    }
}

impl<T: TextGrid + ?Sized> GridExt for T {}

pub fn is_blank(c: char) -> bool {
    c == ' ' || c == '\t' || c == '\u{3000}'
}

pub fn cell_width(c: char) -> usize {
    if c == '\t' { 1 } else { c.width().unwrap_or(0) }
}

/// A grid over plain lines (the unit tests and the read-only adapter's base).
#[derive(Debug, Clone, Default)]
pub struct Lines {
    pub lines: Vec<String>,
}

impl Lines {
    pub fn from_text(text: &str) -> Self {
        let mut s = Self {
            lines: text.split('\n').map(str::to_string).collect(),
        };
        if s.lines.is_empty() {
            s.lines.push(String::new());
        }
        s
    }
}

impl TextGrid for Lines {
    fn line_count(&self) -> usize {
        self.lines.len().max(1)
    }
    fn line(&self, row: usize) -> Cow<'_, str> {
        Cow::Borrowed(self.lines.get(row).map_or("", String::as_str))
    }
}

fn byte_of(line: &str, col: usize) -> usize {
    line.char_indices().nth(col).map_or(line.len(), |(i, _)| i)
}

impl TextBuf for Lines {
    fn editable(&self) -> bool {
        true
    }
    fn replace(&mut self, start: Pos, end: Pos, text: &str) {
        let joined = self.lines.join("\n");
        let off = |p: Pos| -> usize {
            let mut o = 0;
            for (i, l) in self.lines.iter().enumerate() {
                if i == p.row {
                    return o + byte_of(l, p.col);
                }
                o += l.len() + 1;
            }
            joined.len()
        };
        let (a, b) = (off(start), off(end).max(off(start)));
        let mut out = joined;
        out.replace_range(a..b.min(out.len()), text);
        self.set_text(&out);
    }
    fn set_text(&mut self, text: &str) {
        self.lines = text.split('\n').map(str::to_string).collect();
    }
}
