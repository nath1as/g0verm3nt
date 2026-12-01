//! A read-only grid over the rendered rows of the transcript: one buffer line per displayed
//! row, with what a yank needs to know about each row (its gutter, whether it only continues
//! the row above).

use std::borrow::Cow;

use super::grid::{Join, Pos, TextBuf, TextGrid};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Row {
    pub text: String,
    /// Leading characters that are decoration, left out of yanks.
    pub gutter: usize,
    pub join: Option<Join>,
    pub skip: bool,
    /// The transcript item the row belongs to (`None` for gaps and the live tail).
    pub item: Option<usize>,
}

impl Row {
    pub fn plain(text: &str) -> Self {
        Self {
            text: text.to_string(),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct RowGrid {
    pub rows: Vec<Row>,
}

impl RowGrid {
    pub fn new(rows: Vec<Row>) -> Self {
        Self { rows }
    }

    /// Plain lines with no decoration (tests).
    pub fn from_text(text: &str) -> Self {
        Self::new(text.split('\n').map(Row::plain).collect())
    }
}

impl TextGrid for RowGrid {
    fn line_count(&self) -> usize {
        self.rows.len().max(1)
    }
    fn line(&self, row: usize) -> Cow<'_, str> {
        Cow::Borrowed(self.rows.get(row).map_or("", |r| r.text.as_str()))
    }
    fn gutter(&self, row: usize) -> usize {
        self.rows.get(row).map_or(0, |r| r.gutter)
    }
    fn join_prev(&self, row: usize) -> Option<Join> {
        self.rows.get(row).and_then(|r| r.join)
    }
    fn skip_yank(&self, row: usize) -> bool {
        self.rows.get(row).is_some_and(|r| r.skip)
    }
}

impl TextBuf for RowGrid {
    fn editable(&self) -> bool {
        false
    }
    fn replace(&mut self, _start: Pos, _end: Pos, _text: &str) {}
    fn set_text(&mut self, _text: &str) {}
}
