//! Cursor motions over a [`TextGrid`], ported from Vim's definitions (`fwd_word`, `end_word`,
//! `bck_word`, `bckend_word`, `searchc`, `findpar`, `findmatch`) so the edge cases agree.

use super::grid::{GridExt, Pos, TextGrid, cell_width, is_blank};

/// Character class for word motions: 0 blank, 1 punctuation, 2 word, higher for scripts that
/// Vim keeps apart (CJK and friends) and emoji.
pub fn class(c: char, big: bool) -> u32 {
    if is_blank(c) {
        return 0;
    }
    if big {
        return 1;
    }
    if c == '_' || c.is_ascii_alphanumeric() {
        return 2;
    }
    let u = c as u32;
    if u < 0x80 {
        return 1;
    }
    match u {
        0x1f000..=0x1faff | 0x2600..=0x27bf if !c.is_alphanumeric() => 3,
        0x3040..=0x309f => 0x3040,
        0x30a0..=0x30ff => 0x30a0,
        0x4e00..=0x9fff | 0x3400..=0x4dbf => 0x4e00,
        0xac00..=0xd7a3 => 0xac00,
        _ if c.is_alphanumeric() => 2,
        _ => 1,
    }
}

/// How a motion treats the character at its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Exclusive,
    Inclusive,
    Linewise,
}

/// The column a vertical motion tries to keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Want {
    /// A display column.
    Cell(usize),
    /// The end of the line (`$`).
    End,
}

/// A cursor that walks a grid the way Vim's `inc_cursor` / `dec_cursor` do: it visits the
/// position after the last character of every line.
pub struct Cur<'a, G: TextGrid + ?Sized> {
    g: &'a G,
    pub p: Pos,
    big: bool,
    cache_row: usize,
    cache: Vec<char>,
}

impl<'a, G: TextGrid + ?Sized> Cur<'a, G> {
    pub fn new(g: &'a G, p: Pos, big: bool) -> Self {
        let cache = g.chars(p.row);
        Self {
            g,
            p,
            big,
            cache_row: p.row,
            cache,
        }
    }

    fn load(&mut self) {
        if self.cache_row != self.p.row {
            self.cache = self.g.chars(self.p.row);
            self.cache_row = self.p.row;
        }
    }

    pub fn len(&mut self) -> usize {
        self.load();
        self.cache.len()
    }

    pub fn gchar(&mut self) -> Option<char> {
        self.load();
        self.cache.get(self.p.col).copied()
    }

    pub fn cls(&mut self) -> u32 {
        match self.gchar() {
            None => 0,
            Some(c) => class(c, self.big),
        }
    }

    fn line_empty(&mut self) -> bool {
        self.len() == 0
    }

    /// 0 moved within the line, 2 moved onto the end of the line, 1 moved to the next line,
    /// -1 at the end of the buffer.
    pub fn inc(&mut self) -> i32 {
        let len = self.len();
        if self.p.col < len {
            self.p.col += 1;
            return if self.p.col < len { 0 } else { 2 };
        }
        if self.p.row + 1 < self.g.line_count() {
            self.p.row += 1;
            self.p.col = 0;
            return 1;
        }
        -1
    }

    /// 0 within the line, 1 moved to the end of the previous line, -1 at the start.
    pub fn dec(&mut self) -> i32 {
        if self.p.col > 0 {
            self.p.col -= 1;
            return 0;
        }
        if self.p.row > 0 {
            self.p.row -= 1;
            self.p.col = self.len();
            return 1;
        }
        -1
    }

    /// `inc` that skips the position after the last character.
    pub fn incl(&mut self) -> i32 {
        let r = self.inc();
        if r >= 1 && self.p.col > 0 {
            return self.inc();
        }
        r
    }

    pub fn decl(&mut self) -> i32 {
        let r = self.dec();
        if r == 1 && self.p.col > 0 {
            return self.dec();
        }
        r
    }

    fn skip_chars(&mut self, cclass: u32, forward: bool) -> bool {
        while self.cls() == cclass {
            let r = if forward { self.inc() } else { self.dec() };
            if r == -1 {
                return true;
            }
        }
        false
    }

    fn back_in_line(&mut self) {
        let sclass = self.cls();
        loop {
            if self.p.col == 0 {
                break;
            }
            self.dec();
            if self.cls() != sclass {
                self.inc();
                break;
            }
        }
    }

    /// `w` / `W`. `eol`: with an operator, stop at the end of the line.
    pub fn fwd_word(&mut self, mut count: usize, eol: bool) -> bool {
        while count > 0 {
            count -= 1;
            let sclass = self.cls();
            let last_line = self.p.row + 1 == self.g.line_count();
            let i = self.inc();
            if i == -1 || (i >= 1 && last_line) {
                return false;
            }
            if i >= 1 && eol && count == 0 {
                return true;
            }
            if sclass != 0 {
                while self.cls() == sclass {
                    let i = self.inc();
                    if i == -1 || (i >= 1 && eol && count == 0) {
                        return true;
                    }
                }
            }
            while self.cls() == 0 {
                if self.p.col == 0 && self.line_empty() {
                    break;
                }
                let i = self.inc();
                if i == -1 || (i >= 1 && eol && count == 0) {
                    return true;
                }
            }
        }
        true
    }

    /// `e` / `E`.
    pub fn end_word(&mut self, mut count: usize, mut stop: bool, empty: bool) -> bool {
        while count > 0 {
            count -= 1;
            let sclass = self.cls();
            if self.inc() == -1 {
                return false;
            }
            let mut finished = false;
            if self.cls() == sclass && sclass != 0 {
                if self.skip_chars(sclass, true) {
                    return false;
                }
            } else if !stop || sclass == 0 {
                while self.cls() == 0 {
                    if empty && self.p.col == 0 && self.line_empty() {
                        finished = true;
                        break;
                    }
                    if self.inc() == -1 {
                        return false;
                    }
                }
                if !finished {
                    let c = self.cls();
                    if self.skip_chars(c, true) {
                        return false;
                    }
                }
            }
            if !finished {
                self.dec();
            }
            stop = false;
        }
        true
    }

    /// `b` / `B`.
    pub fn bck_word(&mut self, mut count: usize, mut stop: bool) -> bool {
        while count > 0 {
            count -= 1;
            let sclass = self.cls();
            if self.dec() == -1 {
                return false;
            }
            let mut finished = false;
            if !stop || sclass == self.cls() || sclass == 0 {
                while self.cls() == 0 {
                    if self.p.col == 0 && self.line_empty() {
                        finished = true;
                        break;
                    }
                    if self.dec() == -1 {
                        return true;
                    }
                }
                if !finished {
                    let c = self.cls();
                    if self.skip_chars(c, false) {
                        return true;
                    }
                }
            }
            if !finished {
                self.inc();
            }
            stop = false;
        }
        true
    }

    /// `ge` / `gE`.
    pub fn bckend_word(&mut self, mut count: usize, eol: bool) -> bool {
        while count > 0 {
            count -= 1;
            let sclass = self.cls();
            let i = self.dec();
            if i == -1 {
                return false;
            }
            if eol && i == 1 {
                return true;
            }
            if sclass != 0 {
                while self.cls() == sclass {
                    let i = self.dec();
                    if i == -1 || (eol && i == 1) {
                        return true;
                    }
                }
            }
            while self.cls() == 0 {
                if self.p.col == 0 && self.line_empty() {
                    break;
                }
                let i = self.dec();
                if i == -1 || (i >= 1 && eol) {
                    return true;
                }
            }
        }
        true
    }

    /// Back to the start of the run of one class on this line (text objects).
    pub fn start_of_run(&mut self) {
        self.back_in_line();
    }

    pub fn oneleft(&mut self) -> bool {
        if self.p.col == 0 {
            return false;
        }
        self.p.col -= 1;
        true
    }
}

/// A completed motion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MRes {
    pub pos: Pos,
    pub kind: Kind,
    pub want: Want,
    /// Sets the previous-context mark and the jump list.
    pub jump: bool,
}

impl MRes {
    fn new(pos: Pos, kind: Kind) -> Self {
        Self {
            pos,
            kind,
            want: Want::Cell(0),
            jump: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Motion {
    Left,
    Right,
    Up,
    Down,
    Col0,
    FirstNonBlank,
    LineEnd,
    LastNonBlank,
    /// `|`
    ScreenCol,
    /// `gg`
    Top,
    /// `G`
    Bottom,
    /// `+`, Enter
    NextLine,
    /// `-`
    PrevLine,
    /// `_`
    ThisLine,
    Word {
        big: bool,
    },
    Back {
        big: bool,
    },
    End {
        big: bool,
    },
    EndBack {
        big: bool,
    },
    Find {
        ch: char,
        till: bool,
        fwd: bool,
    },
    RepeatFind {
        rev: bool,
    },
    ParaFwd,
    ParaBack,
    Match,
    ScreenTop,
    ScreenMid,
    ScreenBot,
    Mark {
        ch: char,
        exact: bool,
    },
    SearchNext {
        rev: bool,
    },
    SearchWord {
        fwd: bool,
    },
}

impl Motion {
    pub fn is_jump(self) -> bool {
        matches!(
            self,
            Motion::Top
                | Motion::Bottom
                | Motion::ParaFwd
                | Motion::ParaBack
                | Motion::Match
                | Motion::ScreenTop
                | Motion::ScreenMid
                | Motion::ScreenBot
                | Motion::Mark { .. }
                | Motion::SearchNext { .. }
                | Motion::SearchWord { .. }
        )
    }
    pub fn is_search(self) -> bool {
        matches!(self, Motion::SearchNext { .. } | Motion::SearchWord { .. })
    }
}

/// Everything a motion may need besides the grid and the cursor.
#[derive(Debug, Clone, Copy)]
pub struct MCtx {
    pub count: Option<usize>,
    pub want: Want,
    /// An operator is pending (or a selection is being extended): `l` may step onto the end
    /// of the line, `w` stops at the end of the line, a failed `h` or `l` is an error.
    pub op: bool,
    pub visual: bool,
    pub view_top: usize,
    pub view_height: usize,
    pub scrolloff: usize,
    /// The last `f`/`t` search: (char, till, forward).
    pub last_find: Option<(char, bool, bool)>,
}

impl MCtx {
    pub fn count1(&self) -> usize {
        self.count.unwrap_or(1).max(1)
    }
}

/// The cursor column to land on after a vertical move that wants `want`.
pub fn col_for_want<G: TextGrid + ?Sized>(
    g: &G,
    row: usize,
    want: Want,
    max_on_nul: bool,
) -> usize {
    let chars = g.chars(row);
    let len = chars.len();
    let maxc = if max_on_nul {
        len
    } else {
        len.saturating_sub(1)
    };
    match want {
        Want::End => maxc,
        Want::Cell(w) => {
            let mut cell = 0;
            for (i, c) in chars.iter().enumerate() {
                let cw = cell_width(*c).max(1);
                if w < cell + cw {
                    return i.min(maxc);
                }
                cell += cw;
            }
            maxc
        }
    }
}

pub fn want_of<G: TextGrid + ?Sized>(g: &G, p: Pos) -> Want {
    Want::Cell(g.vcol(p.row, p.col))
}

fn clamp_col<G: TextGrid + ?Sized>(g: &G, row: usize, col: usize, allow_nul: bool) -> usize {
    let len = g.len(row);
    col.min(if allow_nul {
        len
    } else {
        len.saturating_sub(1)
    })
}

/// Execute a motion from `from`. `None` is a failed motion (Vim beeps; an operator is
/// cancelled).
pub fn run<G: TextGrid + ?Sized>(g: &G, m: Motion, from: Pos, c: &MCtx) -> Option<MRes> {
    let n = c.count1();
    let last = g.last_row();
    let line_start = |row: usize, startofline: bool| -> usize {
        if startofline {
            g.first_nonblank(row)
        } else {
            0
        }
    };
    let mut res = match m {
        Motion::Left => {
            if from.col == 0 {
                return None;
            }
            MRes::new(
                Pos::new(from.row, from.col.saturating_sub(n)),
                Kind::Exclusive,
            )
        }
        Motion::Right => {
            let len = g.len(from.row);
            let max = if c.op { len } else { len.saturating_sub(1) };
            if from.col >= max {
                return None;
            }
            MRes::new(Pos::new(from.row, (from.col + n).min(max)), Kind::Exclusive)
        }
        Motion::Up => {
            if from.row == 0 {
                return None;
            }
            let row = from.row.saturating_sub(n);
            let col = col_for_want(g, row, c.want, c.visual);
            let mut r = MRes::new(Pos::new(row, col), Kind::Linewise);
            r.want = c.want;
            return Some(r);
        }
        Motion::Down => {
            if from.row >= last {
                return None;
            }
            let row = (from.row + n).min(last);
            let col = col_for_want(g, row, c.want, c.visual);
            let mut r = MRes::new(Pos::new(row, col), Kind::Linewise);
            r.want = c.want;
            return Some(r);
        }
        Motion::Col0 => MRes::new(Pos::new(from.row, 0), Kind::Exclusive),
        Motion::FirstNonBlank => MRes::new(
            Pos::new(from.row, g.first_nonblank(from.row)),
            Kind::Exclusive,
        ),
        Motion::LineEnd => {
            let row = from.row + n - 1;
            if row > last {
                return None;
            }
            let len = g.len(row);
            let col = if c.visual { len } else { len.saturating_sub(1) };
            let mut r = MRes::new(Pos::new(row, col), Kind::Inclusive);
            r.want = Want::End;
            return Some(r);
        }
        Motion::LastNonBlank => {
            let row = from.row + n - 1;
            if row > last {
                return None;
            }
            let chars = g.chars(row);
            let col = chars.iter().rposition(|c| !is_blank(*c)).unwrap_or(0);
            MRes::new(Pos::new(row, col), Kind::Inclusive)
        }
        Motion::ScreenCol => {
            let col = col_for_want(g, from.row, Want::Cell(n - 1), c.op || c.visual);
            MRes::new(Pos::new(from.row, col), Kind::Exclusive)
        }
        Motion::Top => {
            let row = c.count.map_or(0, |k| k.saturating_sub(1)).min(last);
            MRes::new(Pos::new(row, g.first_nonblank(row)), Kind::Linewise)
        }
        Motion::Bottom => {
            let row = c.count.map_or(last, |k| k.saturating_sub(1)).min(last);
            MRes::new(Pos::new(row, g.first_nonblank(row)), Kind::Linewise)
        }
        Motion::NextLine => {
            if from.row >= last {
                return None;
            }
            let row = (from.row + n).min(last);
            MRes::new(Pos::new(row, g.first_nonblank(row)), Kind::Linewise)
        }
        Motion::PrevLine => {
            if from.row == 0 {
                return None;
            }
            let row = from.row.saturating_sub(n);
            MRes::new(Pos::new(row, g.first_nonblank(row)), Kind::Linewise)
        }
        Motion::ThisLine => {
            let row = from.row + n - 1;
            if row > last {
                return None;
            }
            MRes::new(Pos::new(row, g.first_nonblank(row)), Kind::Linewise)
        }
        Motion::Word { big } => {
            let mut cur = Cur::new(g, from, big);
            let ok = cur.fwd_word(n, c.op);
            let mut kind = Kind::Exclusive;
            let mut p = cur.p;
            if !ok && !c.op {
                return None;
            }
            if from < p {
                let len = g.len(p.row);
                if !c.visual && p.col >= len && p.col > 0 {
                    p.col = len - 1;
                    if c.op {
                        kind = Kind::Inclusive;
                    }
                }
            }
            MRes::new(p, kind)
        }
        Motion::Back { big } => {
            let mut cur = Cur::new(g, from, big);
            let ok = cur.bck_word(n, false);
            if !ok && cur.p == from {
                return None;
            }
            MRes::new(cur.p, Kind::Exclusive)
        }
        Motion::End { big } => {
            let mut cur = Cur::new(g, from, big);
            let ok = cur.end_word(n, false, false);
            let mut p = cur.p;
            if !ok && !c.op {
                return None;
            }
            if from < p {
                let len = g.len(p.row);
                if !c.visual && p.col >= len && p.col > 0 {
                    p.col = len - 1;
                }
            }
            MRes::new(p, Kind::Inclusive)
        }
        Motion::EndBack { big } => {
            let mut cur = Cur::new(g, from, big);
            let ok = cur.bckend_word(n, false);
            if !ok && cur.p == from {
                return None;
            }
            let mut p = cur.p;
            let len = g.len(p.row);
            if p.col >= len && p.col > 0 && !c.visual {
                p.col = len - 1;
            }
            MRes::new(p, Kind::Inclusive)
        }
        Motion::Find { ch, till, fwd } => find_char(g, from, ch, till, fwd, n, false)?,
        Motion::RepeatFind { rev } => {
            let (ch, till, fwd) = c.last_find?;
            let fwd = if rev { !fwd } else { fwd };
            find_char(g, from, ch, till, fwd, n, true)?
        }
        Motion::ParaFwd | Motion::ParaBack => paragraph(g, from, m == Motion::ParaFwd, n)?,
        Motion::Match => {
            if let Some(k) = c.count {
                if k > 100 {
                    return None;
                }
                let row = ((k * g.line_count()).div_ceil(100))
                    .saturating_sub(1)
                    .min(last);
                let mut r = MRes::new(Pos::new(row, g.first_nonblank(row)), Kind::Linewise);
                r.jump = true;
                return Some(r);
            }
            MRes::new(match_pair(g, from)?, Kind::Inclusive)
        }
        Motion::ScreenTop => {
            let top = c.view_top.min(last);
            let so = if top == 0 { 0 } else { c.scrolloff };
            let bottom = (top + c.view_height.max(1) - 1).min(last);
            let row = (top + (n - 1).max(so)).min(bottom);
            MRes::new(Pos::new(row, g.first_nonblank(row)), Kind::Linewise)
        }
        Motion::ScreenMid => {
            let top = c.view_top.min(last);
            let bottom = (top + c.view_height.max(1) - 1).min(last);
            let row = top + (bottom - top) / 2;
            MRes::new(Pos::new(row, g.first_nonblank(row)), Kind::Linewise)
        }
        Motion::ScreenBot => {
            let top = c.view_top.min(last);
            let bottom = (top + c.view_height.max(1) - 1).min(last);
            let so = if bottom == last { 0 } else { c.scrolloff };
            let row = bottom.saturating_sub((n - 1).max(so)).max(top);
            MRes::new(Pos::new(row, g.first_nonblank(row)), Kind::Linewise)
        }
        // Marks and searches are resolved by the engine, which owns that state.
        Motion::Mark { .. } | Motion::SearchNext { .. } | Motion::SearchWord { .. } => return None,
    };
    res.jump = m.is_jump();
    let _ = line_start;
    if !matches!(m, Motion::LineEnd) {
        res.want = Want::Cell(g.vcol(res.pos.row, res.pos.col));
        if matches!(m, Motion::Right | Motion::Left) {
            res.pos.col = clamp_col(g, res.pos.row, res.pos.col, c.op || c.visual);
        }
    }
    Some(res)
}

/// `f` `t` `F` `T` and their repeats (`searchc`), with Vim's rule that a repeated `t` does not
/// stay stuck before the character it already stands in front of.
fn find_char<G: TextGrid + ?Sized>(
    g: &G,
    from: Pos,
    ch: char,
    till: bool,
    fwd: bool,
    count: usize,
    repeat: bool,
) -> Option<MRes> {
    let chars = g.chars(from.row);
    let len = chars.len();
    let mut col = from.col;
    let mut stop = !(repeat && count == 1 && till);
    let mut left = count;
    while left > 0 {
        left -= 1;
        loop {
            if fwd {
                col += 1;
                if col >= len {
                    return None;
                }
            } else {
                if col == 0 {
                    return None;
                }
                col -= 1;
            }
            if chars[col] == ch && stop {
                break;
            }
            stop = true;
        }
    }
    if till {
        if fwd {
            col -= 1;
        } else {
            col += 1;
        }
    }
    let kind = if fwd {
        Kind::Inclusive
    } else {
        Kind::Exclusive
    };
    Some(MRes::new(Pos::new(from.row, col), kind))
}

/// `}` and `{` (`findpar`): a paragraph boundary is an empty line.
fn paragraph<G: TextGrid + ?Sized>(g: &G, from: Pos, fwd: bool, count: usize) -> Option<MRes> {
    let last = g.last_row() as isize;
    let dir: isize = if fwd { 1 } else { -1 };
    let mut curr = from.row as isize;
    let mut left = count;
    while left > 0 {
        left -= 1;
        let mut did_skip = false;
        let mut first = true;
        loop {
            if g.len(curr as usize) != 0 {
                did_skip = true;
            }
            if !first && did_skip && g.len(curr as usize) == 0 {
                break;
            }
            curr += dir;
            if curr < 0 || curr > last {
                if left > 0 {
                    return None;
                }
                curr -= dir;
                break;
            }
            first = false;
        }
    }
    let row = curr as usize;
    let mut kind = Kind::Exclusive;
    let mut col = 0;
    if fwd && row == g.last_row() {
        let len = g.len(row);
        if len != 0 {
            col = len - 1;
            kind = Kind::Inclusive;
        }
    }
    let mut r = MRes::new(Pos::new(row, col), kind);
    r.jump = true;
    Some(r)
}

const PAIRS: [(char, char); 3] = [('(', ')'), ('[', ']'), ('{', '}')];

/// `%`: the match of the first bracket at or after the cursor on its line.
fn match_pair<G: TextGrid + ?Sized>(g: &G, from: Pos) -> Option<Pos> {
    let chars = g.chars(from.row);
    let (col, ch) = chars
        .iter()
        .enumerate()
        .skip(from.col)
        .find(|(_, c)| PAIRS.iter().any(|(o, cl)| o == *c || cl == *c))
        .map(|(i, c)| (i, *c))?;
    let (open, close, fwd) = PAIRS.iter().find_map(|(o, cl)| {
        if *o == ch {
            Some((*o, *cl, true))
        } else if *cl == ch {
            Some((*o, *cl, false))
        } else {
            None
        }
    })?;
    find_matching(g, Pos::new(from.row, col), open, close, fwd, 1)
}

/// Walk from `from` (exclusive) to the bracket that balances it. `depth` is how many
/// unmatched brackets of the walked-over kind are already open.
pub fn find_matching<G: TextGrid + ?Sized>(
    g: &G,
    from: Pos,
    open: char,
    close: char,
    fwd: bool,
    depth: usize,
) -> Option<Pos> {
    let mut depth = depth;
    let mut cur = Cur::new(g, from, false);
    loop {
        let r = if fwd { cur.inc() } else { cur.dec() };
        if r == -1 {
            return None;
        }
        match cur.gchar() {
            Some(c) if fwd && c == open => depth += 1,
            Some(c) if !fwd && c == close => depth += 1,
            Some(c) if (fwd && c == close) || (!fwd && c == open) => {
                depth -= 1;
                if depth == 0 {
                    return Some(cur.p);
                }
            }
            _ => {}
        }
    }
}

/// The first position of the word under (or after) the cursor, and the word itself, for `*`
/// and `#`.
pub fn word_under_cursor<G: TextGrid + ?Sized>(g: &G, from: Pos) -> Option<String> {
    let chars = g.chars(from.row);
    let is_w = |c: char| class(c, false) == 2;
    let start = (from.col..chars.len()).find(|&i| is_w(chars[i]))?;
    let mut s = start;
    if from.col <= start && chars.get(from.col).is_some_and(|c| is_w(*c)) {
        while s > 0 && is_w(chars[s - 1]) {
            s -= 1;
        }
    }
    let mut e = start;
    while e < chars.len() && is_w(chars[e]) {
        e += 1;
    }
    Some(chars[s.min(start)..e].iter().collect())
}

/// Case-insensitive literal occurrences of `query` on one line, as character columns.
pub fn find_in_line(line: &str, query: &str) -> Vec<usize> {
    let q: Vec<char> = query.to_lowercase().chars().collect();
    if q.is_empty() {
        return Vec::new();
    }
    let l: Vec<char> = line
        .chars()
        .map(|c| c.to_lowercase().next().unwrap_or(c))
        .collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i + q.len() <= l.len() {
        if l[i..i + q.len()] == q[..] {
            out.push(i);
            i += 1;
        } else {
            i += 1;
        }
    }
    out
}

/// The next (or previous) occurrence of `query` strictly after (before) `from`, wrapping
/// around the buffer. `count` occurrences are skipped.
pub fn search<G: TextGrid + ?Sized>(
    g: &G,
    from: Pos,
    query: &str,
    fwd: bool,
    count: usize,
) -> Option<Pos> {
    let mut all: Vec<Pos> = Vec::new();
    for row in 0..g.line_count() {
        for col in find_in_line(&g.line(row), query) {
            all.push(Pos::new(row, col));
        }
    }
    if all.is_empty() {
        return None;
    }
    let n = all.len();
    let start = if fwd {
        all.iter().position(|p| *p > from).unwrap_or(0)
    } else {
        all.iter().rposition(|p| *p < from).unwrap_or(n - 1)
    };
    let step = count.saturating_sub(1) % n;
    let idx = if fwd {
        (start + step) % n
    } else {
        (start + n - step) % n
    };
    Some(all[idx])
}
