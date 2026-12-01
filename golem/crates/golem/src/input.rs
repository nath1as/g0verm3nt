//! A small multi-line text buffer with a cursor, used for the prompt, the `:` command line and
//! the `/` search line.

use std::borrow::Cow;

use unicode_width::UnicodeWidthChar;

use crate::vim::{Pos, TextBuf, TextGrid};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InputBuf {
    text: String,
    /// Byte offset of the cursor, always on a character boundary.
    cursor: usize,
}

impl InputBuf {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn is_multiline(&self) -> bool {
        self.text.contains('\n')
    }

    /// Replace the content; the cursor goes to the end.
    pub fn set(&mut self, text: &str) {
        self.text.clear();
        self.text.push_str(text);
        self.cursor = self.text.len();
    }

    /// Empty the buffer, overwriting the old bytes first (a line may have held a key by mistake).
    pub fn clear(&mut self) {
        use zeroize::Zeroize as _;
        self.text.zeroize();
        self.cursor = 0;
    }

    /// Move the content out (leaving the buffer empty and zeroed).
    pub fn take(&mut self) -> String {
        let out = self.text.clone();
        self.clear();
        out
    }

    pub fn insert_char(&mut self, ch: char) {
        self.text.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
    }

    pub fn insert_str(&mut self, s: &str) {
        let s = s.replace("\r\n", "\n").replace('\r', "\n");
        let s: String = s
            .chars()
            .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
            .collect();
        self.text.insert_str(self.cursor, &s);
        self.cursor += s.len();
    }

    pub fn backspace(&mut self) -> bool {
        match self.text[..self.cursor].chars().next_back() {
            Some(c) => {
                self.cursor -= c.len_utf8();
                self.text.remove(self.cursor);
                true
            }
            None => false,
        }
    }

    pub fn delete_forward(&mut self) -> bool {
        if self.cursor < self.text.len() {
            self.text.remove(self.cursor);
            true
        } else {
            false
        }
    }

    pub fn left(&mut self) {
        if let Some(c) = self.text[..self.cursor].chars().next_back() {
            self.cursor -= c.len_utf8();
        }
    }

    pub fn right(&mut self) {
        if let Some(c) = self.text[self.cursor..].chars().next() {
            self.cursor += c.len_utf8();
        }
    }

    pub fn start(&mut self) {
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.cursor = self.text.len();
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |i| self.cursor + i)
    }

    pub fn line_home(&mut self) {
        self.cursor = self.line_start();
    }

    pub fn line_end_key(&mut self) {
        self.cursor = self.line_end();
    }

    pub fn word_left(&mut self) {
        let before = &self.text[..self.cursor];
        let trimmed = before.trim_end_matches(|c: char| !c.is_alphanumeric());
        let word_start = trimmed
            .trim_end_matches(|c: char| c.is_alphanumeric())
            .len();
        self.cursor = word_start;
    }

    pub fn word_right(&mut self) {
        let rest = &self.text[self.cursor..];
        let skipped = rest.len()
            - rest
                .trim_start_matches(|c: char| !c.is_alphanumeric())
                .len();
        let after = &rest[skipped..];
        let word = after.len()
            - after
                .trim_start_matches(|c: char| c.is_alphanumeric())
                .len();
        self.cursor += skipped + word;
    }

    /// Ctrl-W: delete the word before the cursor.
    pub fn delete_word_back(&mut self) {
        let end = self.cursor;
        self.word_left();
        self.text.replace_range(self.cursor..end, "");
    }

    /// Ctrl-U: delete from the start of the line to the cursor.
    pub fn delete_to_line_start(&mut self) {
        let start = self.line_start();
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    /// Ctrl-K: delete from the cursor to the end of the line.
    pub fn delete_to_line_end(&mut self) {
        let end = self.line_end();
        if end == self.cursor && end < self.text.len() {
            self.text.remove(end); // join with the next line
        } else {
            self.text.replace_range(self.cursor..end, "");
        }
    }

    /// Column (in characters) of the cursor within its line, and the line number.
    fn row_col(&self) -> (usize, usize) {
        let before = &self.text[..self.cursor];
        let row = before.matches('\n').count();
        let col = before.rsplit('\n').next().map_or(0, |l| l.chars().count());
        (row, col)
    }

    fn byte_at(&self, row: usize, col: usize) -> usize {
        let mut offset = 0;
        for (i, line) in self.text.split('\n').enumerate() {
            if i == row {
                let within: usize = line.chars().take(col).map(char::len_utf8).sum();
                return offset + within;
            }
            offset += line.len() + 1;
        }
        self.text.len()
    }

    /// Move the cursor one line up; `false` when it is already on the first line.
    pub fn up(&mut self) -> bool {
        let (row, col) = self.row_col();
        if row == 0 {
            return false;
        }
        self.cursor = self.byte_at(row - 1, col);
        true
    }

    /// Move the cursor one line down; `false` when it is already on the last line.
    pub fn down(&mut self) -> bool {
        let (row, col) = self.row_col();
        if row + 1 >= self.text.split('\n').count() {
            return false;
        }
        self.cursor = self.byte_at(row + 1, col);
        true
    }

    /// Hard-wrap into display rows of at most `width` columns, each as `(start, end)` byte
    /// ranges. An empty buffer has one empty row; a trailing newline adds an empty row.
    pub fn rows(&self, width: usize) -> Vec<(usize, usize)> {
        wrap_rows(&self.text, width)
    }

    /// Row and column (display cells) of the cursor among [`Self::rows`].
    pub fn cursor_cell(&self, width: usize) -> (usize, usize) {
        let rows = self.rows(width);
        let row = rows
            .iter()
            .rposition(|&(s, _)| s <= self.cursor)
            .unwrap_or(0);
        let (s, _) = rows[row];
        let col: usize = self.text[s..self.cursor]
            .chars()
            .map(|c| c.width().unwrap_or(0))
            .sum();
        (row, col)
    }
}

impl InputBuf {
    /// The cursor as a line and a character column.
    pub fn pos(&self) -> Pos {
        let (row, col) = self.row_col();
        Pos::new(row, col)
    }

    /// Put the cursor at a line and character column (clamped to the text).
    pub fn set_pos(&mut self, p: Pos) {
        let rows = self.text.split('\n').count();
        let row = p.row.min(rows.saturating_sub(1));
        let line_len = self
            .text
            .split('\n')
            .nth(row)
            .map_or(0, |l| l.chars().count());
        self.cursor = self.byte_at(row, p.col.min(line_len));
    }

    fn byte_of(&self, p: Pos) -> usize {
        let mut offset = 0;
        for (i, line) in self.text.split('\n').enumerate() {
            if i == p.row {
                let within: usize = line.chars().take(p.col).map(char::len_utf8).sum();
                return offset + within;
            }
            offset += line.len() + 1;
        }
        self.text.len()
    }
}

impl TextGrid for InputBuf {
    fn line_count(&self) -> usize {
        self.text.split('\n').count().max(1)
    }
    fn line(&self, row: usize) -> Cow<'_, str> {
        Cow::Borrowed(self.text.split('\n').nth(row).unwrap_or(""))
    }
}

impl TextBuf for InputBuf {
    fn editable(&self) -> bool {
        true
    }
    fn replace(&mut self, start: Pos, end: Pos, text: &str) {
        let a = self.byte_of(start);
        let b = self.byte_of(end).max(a);
        self.text.replace_range(a..b, text);
        let mut c = self.cursor.min(self.text.len());
        while !self.text.is_char_boundary(c) {
            c -= 1;
        }
        self.cursor = c;
    }
    fn set_text(&mut self, text: &str) {
        let c = self.cursor;
        self.text.clear();
        self.text.push_str(text);
        let mut c = c.min(self.text.len());
        while !self.text.is_char_boundary(c) {
            c -= 1;
        }
        self.cursor = c;
    }
}

pub fn wrap_rows(text: &str, width: usize) -> Vec<(usize, usize)> {
    let width = width.max(1);
    let mut rows = Vec::new();
    let mut offset = 0;
    for line in text.split('\n') {
        let mut start = offset;
        let mut cw = 0;
        for (i, ch) in line.char_indices() {
            let w = ch.width().unwrap_or(0);
            if cw + w > width && cw > 0 {
                rows.push((start, offset + i));
                start = offset + i;
                cw = 0;
            }
            cw += w;
        }
        rows.push((start, offset + line.len()));
        offset += line.len() + 1;
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_keys() {
        let mut b = InputBuf::new();
        b.insert_str("hello big world");
        b.word_left();
        assert_eq!(b.cursor(), 10);
        b.word_left();
        assert_eq!(b.cursor(), 6);
        b.delete_word_back();
        assert_eq!(b.text(), "big world");
        b.end();
        b.delete_to_line_start();
        assert_eq!(b.text(), "");
        b.insert_str("ab\ncd");
        assert!(b.up());
        assert_eq!(b.cursor(), 2);
        assert!(!b.up());
        b.start();
        b.delete_to_line_end();
        assert_eq!(b.text(), "\ncd");
        b.insert_str("é");
        b.left();
        b.right();
        assert!(b.backspace());
        assert_eq!(b.text(), "\ncd");
    }

    #[test]
    fn wrapping_and_cursor_cell() {
        let mut b = InputBuf::new();
        b.insert_str("abcdefghij\nxy");
        assert_eq!(b.rows(4).len(), 4);
        assert_eq!(b.cursor_cell(4), (3, 2));
        b.set("");
        assert_eq!(b.rows(4), vec![(0, 0)]);
    }
}
