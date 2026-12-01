//! Regions of text and the edits made on them: extracting for a register, deleting, putting,
//! joining, toggling case and adding to a number.

use super::grid::{GridExt, Join, Pos, TextBuf, TextGrid, cell_width, is_blank};
use super::regs::{RegKind, Register};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RKind {
    Char,
    Line,
    /// Display columns `left..=right`; `eol` extends every row to its end (`$`).
    Block {
        left: usize,
        right: usize,
        eol: bool,
    },
}

/// A piece of text. For `Char` the start is included and the end is not (a column equal to the
/// line length stops before the line break; `(row + 1, 0)` takes the line break along). For
/// `Line` and `Block` the rows `start.row..=end.row` are covered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub start: Pos,
    pub end: Pos,
    pub kind: RKind,
}

impl Region {
    pub fn chars(start: Pos, end: Pos) -> Self {
        Self {
            start,
            end,
            kind: RKind::Char,
        }
    }
    pub fn lines(first: usize, last: usize) -> Self {
        Self {
            start: Pos::new(first, 0),
            end: Pos::new(last, 0),
            kind: RKind::Line,
        }
    }
    pub fn is_empty(&self) -> bool {
        self.kind == RKind::Char && self.start >= self.end
    }
    pub fn row_count(&self) -> usize {
        match self.kind {
            RKind::Char if self.end.col == 0 && self.end.row > self.start.row => {
                self.end.row - self.start.row
            }
            _ => self.end.row - self.start.row + 1,
        }
    }
}

/// The characters of `row` the region covers, as `[from, to)`; `None` when none.
pub fn cols_on_row<G: TextGrid + ?Sized>(g: &G, r: &Region, row: usize) -> Option<(usize, usize)> {
    if row < r.start.row || row > r.end.row {
        return None;
    }
    let len = g.len(row);
    match r.kind {
        RKind::Line => Some((0, len)),
        RKind::Char => {
            let from = if row == r.start.row {
                r.start.col.min(len)
            } else {
                0
            };
            let to = if row == r.end.row {
                r.end.col.min(len)
            } else {
                len
            };
            (from < to).then_some((from, to))
        }
        RKind::Block { left, right, eol } => {
            let mut cell = 0;
            let mut from = None;
            let mut to = len;
            for (i, c) in g.chars(row).into_iter().enumerate() {
                let w = cell_width(c).max(1);
                let (a, b) = (cell, cell + w - 1);
                if from.is_none() && b >= left && a <= right {
                    from = Some(i);
                }
                if !eol && a > right {
                    to = i;
                    break;
                }
                cell += w;
            }
            from.filter(|f| *f < to).map(|f| (f, to))
        }
    }
}

/// Rows of a linewise region widened to whole logical lines (soft-wrapped transcript rows).
fn logical_rows<G: TextGrid + ?Sized>(g: &G, first: usize, last: usize) -> (usize, usize) {
    let (mut a, mut b) = (first, last);
    while a > 0 && g.join_prev(a).is_some() {
        a -= 1;
    }
    while b < g.last_row() && g.join_prev(b + 1).is_some() {
        b += 1;
    }
    (a, b)
}

/// The text of a region for a register: soft-wrapped rows joined, gutter glyphs left out.
pub fn extract<G: TextGrid + ?Sized>(g: &G, r: &Region) -> Register {
    let (first, last) = match r.kind {
        RKind::Line => logical_rows(g, r.start.row, r.end.row),
        RKind::Char if r.end.col == 0 && r.end.row > r.start.row => (r.start.row, r.end.row),
        _ => (r.start.row, r.end.row),
    };
    let rr = Region {
        start: Pos::new(first, r.start.col),
        end: if r.kind == RKind::Line {
            Pos::new(last, 0)
        } else {
            r.end
        },
        kind: r.kind,
    };
    let mut out: Vec<String> = Vec::new();
    let mut block_w = 0;
    for row in first..=last {
        if g.skip_yank(row) {
            continue;
        }
        let chars = g.chars(row);
        let (from, to) = match rr.kind {
            RKind::Char => {
                let len = chars.len();
                let f = if row == rr.start.row {
                    rr.start.col.min(len)
                } else {
                    0
                };
                let t = if row == rr.end.row {
                    rr.end.col.min(len)
                } else {
                    len
                };
                (f, t.max(f))
            }
            _ => cols_on_row(g, &rr, row).unwrap_or((0, 0)),
        };
        let gut = g.gutter(row).min(chars.len());
        let from = from.max(gut).min(chars.len());
        let to = to.max(from).min(chars.len());
        let text: String = chars[from..to].iter().collect();
        if let RKind::Block { left, right, eol } = rr.kind {
            block_w = if eol {
                block_w.max(text.chars().map(cell_width).sum())
            } else {
                right - left + 1
            };
        }
        match g.join_prev(row) {
            Some(j) if !out.is_empty() && row > first => {
                let last_line = out.last_mut().expect("non-empty");
                match j {
                    Join::Space => {
                        last_line.push(' ');
                        last_line.push_str(text.trim_start());
                    }
                    Join::Hard => last_line.push_str(&text),
                }
            }
            _ => out.push(text),
        }
    }
    let kind = match rr.kind {
        RKind::Char => RegKind::Char,
        RKind::Line => RegKind::Line,
        RKind::Block { .. } => RegKind::Block(block_w),
    };
    Register::new(out.join("\n"), kind)
}

pub fn delete_region<B: TextBuf + ?Sized>(b: &mut B, r: &Region) {
    match r.kind {
        RKind::Char => b.replace(r.start, r.end, ""),
        RKind::Line => {
            let last = b.last_row();
            if r.end.row >= last {
                let end = Pos::new(last, b.len(last));
                if r.start.row == 0 {
                    b.replace(Pos::new(0, 0), end, "");
                } else {
                    let p = Pos::new(r.start.row - 1, b.len(r.start.row - 1));
                    b.replace(p, end, "");
                }
            } else {
                b.replace(Pos::new(r.start.row, 0), Pos::new(r.end.row + 1, 0), "");
            }
        }
        RKind::Block { .. } => {
            for row in (r.start.row..=r.end.row).rev() {
                if let Some((f, t)) = cols_on_row(b, r, row) {
                    b.replace(Pos::new(row, f), Pos::new(row, t), "");
                }
            }
        }
    }
}

fn byte_len(s: &str) -> usize {
    s.chars().count()
}

/// Put `reg` `count` times before or after `cur`. Returns the cursor Vim leaves.
pub fn put<B: TextBuf + ?Sized>(
    b: &mut B,
    cur: Pos,
    reg: &Register,
    count: usize,
    before: bool,
) -> Pos {
    let count = count.max(1);
    match reg.kind {
        RegKind::Char => {
            let len = b.len(cur.row);
            let col = if before || len == 0 {
                cur.col.min(len)
            } else {
                (cur.col + 1).min(len)
            };
            let text = reg.text.repeat(count);
            b.replace(Pos::new(cur.row, col), Pos::new(cur.row, col), &text);
            if reg.text.contains('\n') {
                Pos::new(cur.row, col)
            } else {
                Pos::new(cur.row, col + byte_len(&text).saturating_sub(1))
            }
        }
        RegKind::Line => {
            let text = vec![reg.text.as_str(); count].join("\n");
            let row = if before {
                b.replace(
                    Pos::new(cur.row, 0),
                    Pos::new(cur.row, 0),
                    &format!("{text}\n"),
                );
                cur.row
            } else {
                let len = b.len(cur.row);
                b.replace(
                    Pos::new(cur.row, len),
                    Pos::new(cur.row, len),
                    &format!("\n{text}"),
                );
                cur.row + 1
            };
            Pos::new(row, b.first_nonblank(row))
        }
        RegKind::Block(width) => {
            let vcol = {
                let v = b.vcol(cur.row, cur.col);
                if before || b.len(cur.row) == 0 {
                    v
                } else {
                    v + b
                        .chars(cur.row)
                        .get(cur.col)
                        .map_or(1, |c| cell_width(*c).max(1))
                }
            };
            let lines: Vec<&str> = reg.text.split('\n').collect();
            for (i, l) in lines.iter().enumerate() {
                let row = cur.row + i;
                if row >= b.line_count() {
                    let end = b.end_of_buffer();
                    b.replace(end, end, "\n");
                }
                let chars = b.chars(row);
                let mut cell = 0;
                let mut col = chars.len();
                for (ci, c) in chars.iter().enumerate() {
                    if cell >= vcol {
                        col = ci;
                        break;
                    }
                    cell += cell_width(*c).max(1);
                }
                let mut ins = String::new();
                if cell < vcol && col == chars.len() {
                    ins.push_str(&" ".repeat(vcol - cell));
                }
                let piece = l.repeat(1);
                let pad = width.saturating_sub(piece.chars().map(cell_width).sum());
                for k in 0..count {
                    ins.push_str(&piece);
                    if col < chars.len() || k + 1 < count {
                        ins.push_str(&" ".repeat(pad));
                    }
                }
                b.replace(Pos::new(row, col), Pos::new(row, col), &ins);
            }
            Pos::new(cur.row, b.chars(cur.row).len().min(vcol))
        }
    }
}

/// `J` / `gJ`: join `count` lines starting at `row`. Returns the cursor, or `None` when
/// there is nothing to join.
pub fn join_lines<B: TextBuf + ?Sized>(
    b: &mut B,
    row: usize,
    count: usize,
    spaces: bool,
) -> Option<Pos> {
    let last = b.last_row();
    let mut n = count.max(2);
    if row + n - 1 > last {
        if count <= 2 || row >= last {
            return None;
        }
        n = last - row + 1;
    }
    let mut text = b.line(row).into_owned();
    let mut cursor_col = 0;
    for i in 1..n {
        let next = b.line(row + i).into_owned();
        cursor_col = byte_len(&text);
        if spaces {
            let trimmed = next.trim_start_matches(is_blank);
            let ends_blank = text.chars().last();
            let add_space = !text.is_empty()
                && !trimmed.is_empty()
                && !trimmed.starts_with(')')
                && ends_blank != Some('\t');
            if add_space && ends_blank != Some(' ') {
                text.push(' ');
            }
            text.push_str(trimmed);
        } else {
            text.push_str(&next);
        }
    }
    let end = Pos::new(row + n - 1, b.len(row + n - 1));
    b.replace(Pos::new(row, 0), end, &text);
    Some(Pos::new(
        row,
        cursor_col.min(byte_len(&text).saturating_sub(1)),
    ))
}

pub fn toggle_case(c: char) -> String {
    if c.is_lowercase() {
        c.to_uppercase().collect()
    } else if c.is_uppercase() {
        c.to_lowercase().collect()
    } else {
        c.to_string()
    }
}

/// Add `delta` to the number at or after `col` (decimal, `0x` hex or `0b` binary). Returns the
/// new line and the cursor column (on the last digit).
pub fn increment(line: &str, col: usize, delta: i128) -> Option<(String, usize)> {
    let ch: Vec<char> = line.chars().collect();
    let n = ch.len();
    let is_hex = |c: char| c.is_ascii_hexdigit();
    // Candidate numbers as (start, end exclusive, radix).
    let mut i = 0;
    let mut found: Option<(usize, usize, u32)> = None;
    while i < n {
        if ch[i] == '0' && i + 2 < n + 0 && matches!(ch[i + 1], 'x' | 'X') && is_hex(ch[i + 2]) {
            let mut j = i + 2;
            while j < n && is_hex(ch[j]) {
                j += 1;
            }
            if j > col {
                found = Some((i, j, 16));
                break;
            }
            i = j;
        } else if ch[i] == '0'
            && i + 2 < n + 0
            && matches!(ch[i + 1], 'b' | 'B')
            && matches!(ch[i + 2], '0' | '1')
        {
            let mut j = i + 2;
            while j < n && matches!(ch[j], '0' | '1') {
                j += 1;
            }
            if j > col {
                found = Some((i, j, 2));
                break;
            }
            i = j;
        } else if ch[i].is_ascii_digit() {
            let mut j = i;
            while j < n && ch[j].is_ascii_digit() {
                j += 1;
            }
            if j > col {
                found = Some((i, j, 10));
                break;
            }
            i = j;
        } else {
            i += 1;
        }
    }
    let (s, e, radix) = found?;
    let digits: String = ch[s..e].iter().collect();
    let (replacement, start) = match radix {
        10 => {
            let neg = s > 0
                && ch[s - 1] == '-'
                && (s < 2 || !(ch[s - 2].is_alphanumeric() || ch[s - 2] == '_'));
            let v: i128 = digits.parse().ok()?;
            let v = if neg { -v } else { v };
            let nv = v.checked_add(delta)?;
            let mut body = nv.unsigned_abs().to_string();
            if digits.len() > 1 && digits.starts_with('0') {
                while body.len() < digits.len() {
                    body.insert(0, '0');
                }
            }
            let out = if nv < 0 { format!("-{body}") } else { body };
            (out, if neg { s - 1 } else { s })
        }
        16 => {
            let body = &digits[2..];
            let v = i128::from_str_radix(body, 16).ok()?;
            let nv = v.checked_add(delta)?.max(0);
            let upper = body
                .chars()
                .rev()
                .find(|c| c.is_ascii_alphabetic())
                .is_some_and(|c| c.is_ascii_uppercase());
            let mut hex = if upper {
                format!("{nv:X}")
            } else {
                format!("{nv:x}")
            };
            while hex.len() < body.len() {
                hex.insert(0, '0');
            }
            (format!("{}{hex}", &digits[..2]), s)
        }
        _ => {
            let body = &digits[2..];
            let v = i128::from_str_radix(body, 2).ok()?;
            let nv = v.checked_add(delta)?.max(0);
            let mut bin = format!("{nv:b}");
            while bin.len() < body.len() {
                bin.insert(0, '0');
            }
            (format!("{}{bin}", &digits[..2]), s)
        }
    };
    let mut out: String = ch[..start].iter().collect();
    out.push_str(&replacement);
    let cursor = byte_len(&out) - 1;
    out.extend(ch[e..].iter());
    Some((out, cursor))
}
