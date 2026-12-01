//! Text objects (`iw aw iW aW ip ap is as i" a" i' a' i` a` i( a( i[ a[ i{ a{ i< a<`), after
//! Vim's `current_word`, `current_par`, `current_quote` and `current_block`.

use super::grid::{GridExt, Pos, TextGrid, is_blank};
use super::motion::{Cur, find_matching};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Obj {
    Word { big: bool },
    Para,
    Sentence,
    Quote(char),
    Block { open: char, close: char },
}

/// What a text object selects: a character range (end exclusive) or whole lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sel {
    Chars(Pos, Pos),
    /// First and last row, both included.
    Lines(usize, usize),
}

/// The object named by the character after `i` or `a`.
pub fn obj_for(c: char) -> Option<Obj> {
    Some(match c {
        'w' => Obj::Word { big: false },
        'W' => Obj::Word { big: true },
        'p' => Obj::Para,
        's' => Obj::Sentence,
        '"' | '\'' | '`' => Obj::Quote(c),
        '(' | ')' | 'b' => Obj::Block {
            open: '(',
            close: ')',
        },
        '[' | ']' => Obj::Block {
            open: '[',
            close: ']',
        },
        '{' | '}' | 'B' => Obj::Block {
            open: '{',
            close: '}',
        },
        '<' | '>' => Obj::Block {
            open: '<',
            close: '>',
        },
        _ => return None,
    })
}

pub fn select<G: TextGrid + ?Sized>(
    g: &G,
    from: Pos,
    obj: Obj,
    inner: bool,
    count: usize,
) -> Option<Sel> {
    let count = count.max(1);
    match obj {
        Obj::Word { big } => word(g, from, big, !inner, count),
        Obj::Para => para(g, from.row, !inner, count),
        Obj::Sentence => sentence(g, from, !inner, count),
        Obj::Quote(q) => quote(g, from, q, !inner, count),
        Obj::Block { open, close } => block(g, from, open, close, !inner, count),
    }
}

fn after(p: Pos) -> Pos {
    Pos::new(p.row, p.col + 1)
}

fn word<G: TextGrid + ?Sized>(
    g: &G,
    from: Pos,
    big: bool,
    include: bool,
    mut count: usize,
) -> Option<Sel> {
    let mut cur = Cur::new(g, from, big);
    let mut inclusive = true;
    let mut include_white = false;
    cur.start_of_run();
    let mut start = cur.p;
    if (cur.cls() == 0) == include {
        if !cur.end_word(1, true, true) {
            return None;
        }
    } else {
        cur.fwd_word(1, true);
        if cur.p.col == 0 {
            cur.decl();
        } else {
            cur.oneleft();
        }
        if include {
            include_white = true;
        }
    }
    count -= 1;
    while count > 0 {
        inclusive = true;
        if cur.incl() == -1 {
            return None;
        }
        if include != (cur.cls() == 0) {
            if !cur.fwd_word(1, true) && count > 1 {
                return None;
            }
            if !cur.oneleft() {
                inclusive = false;
            }
        } else if !cur.end_word(1, true, true) {
            return None;
        }
        count -= 1;
    }
    if include_white && (cur.cls() != 0 || (cur.p.col == 0 && !inclusive)) {
        let mut c2 = Cur::new(g, start, big);
        if c2.oneleft() {
            c2.start_of_run();
            if c2.cls() == 0 && c2.p.col > 0 {
                start = c2.p;
            }
        }
    }
    let end = if inclusive { after(cur.p) } else { cur.p };
    Some(Sel::Chars(start, end))
}

fn para<G: TextGrid + ?Sized>(g: &G, row: usize, include: bool, count: usize) -> Option<Sel> {
    let last = g.last_row() as isize;
    let white = |r: isize| g.is_white_line(r as usize);
    let mut start = row as isize;
    let white_in_front = white(start);
    while start > 0 {
        if white_in_front {
            if !white(start - 1) {
                break;
            }
        } else if white(start - 1) {
            break;
        }
        start -= 1;
    }
    let mut end = start;
    while end <= last && white(end) {
        end += 1;
    }
    end -= 1;
    let mut i = count as isize;
    if !include && white_in_front {
        i -= 1;
    }
    let mut do_white = false;
    while i > 0 {
        i -= 1;
        if end == last {
            return None;
        }
        if !include {
            do_white = white(end + 1);
        }
        if include || !do_white {
            end += 1;
            while end < last && !white(end + 1) {
                end += 1;
            }
        }
        if i == 0 && white_in_front && include {
            break;
        }
        if include || do_white {
            while end < last && white(end + 1) {
                end += 1;
            }
        }
    }
    if end < start {
        return None;
    }
    if !white_in_front && !white(end) && include {
        while start > 0 && white(start - 1) {
            start -= 1;
        }
    }
    Some(Sel::Lines(start as usize, end as usize))
}

fn find_next_quote(chars: &[char], mut col: usize, q: char, escape: bool) -> Option<usize> {
    while col < chars.len() {
        let c = chars[col];
        if escape && c == '\\' {
            col += 2;
            continue;
        }
        if c == q {
            return Some(col);
        }
        col += 1;
    }
    None
}

fn quote<G: TextGrid + ?Sized>(
    g: &G,
    from: Pos,
    q: char,
    include: bool,
    count: usize,
) -> Option<Sel> {
    let chars = g.chars(from.row);
    let col = from.col.min(chars.len().saturating_sub(1));
    let (start, end);
    if chars.get(col) == Some(&q) {
        // On a quote: pair them from the start of the line to learn which this one is.
        let mut s = 0usize;
        loop {
            let a = find_next_quote(&chars, s, q, false)?;
            if a > col {
                return None;
            }
            let b = find_next_quote(&chars, a + 1, q, true)?;
            if a <= col && col <= b {
                start = a;
                end = b;
                break;
            }
            s = b + 1;
        }
    } else {
        // Search back for a quote, else forward.
        let mut a = None;
        let mut i = col;
        while i > 0 {
            i -= 1;
            if chars[i] == q && (i == 0 || chars[i - 1] != '\\') {
                a = Some(i);
                break;
            }
        }
        let a = match a {
            Some(a) => a,
            None => find_next_quote(&chars, col, q, false)?,
        };
        let b = find_next_quote(&chars, a + 1, q, true)?;
        start = a;
        end = b;
    }
    let (mut s, mut e) = (start, end);
    if include {
        if chars.get(e + 1).is_some_and(|c| is_blank(*c)) {
            while chars.get(e + 1).is_some_and(|c| is_blank(*c)) {
                e += 1;
            }
        } else {
            while s > 0 && is_blank(chars[s - 1]) {
                s -= 1;
            }
        }
        return Some(Sel::Chars(Pos::new(from.row, s), Pos::new(from.row, e + 1)));
    }
    if count < 2 {
        Some(Sel::Chars(Pos::new(from.row, s + 1), Pos::new(from.row, e)))
    } else {
        Some(Sel::Chars(Pos::new(from.row, s), Pos::new(from.row, e + 1)))
    }
}

fn block<G: TextGrid + ?Sized>(
    g: &G,
    from: Pos,
    open: char,
    close: char,
    include: bool,
    count: usize,
) -> Option<Sel> {
    let here = g.char_at(from);
    let mut start = if here == Some(open) {
        from
    } else {
        find_matching(g, from, open, close, false, 1)?
    };
    for _ in 1..count {
        start = find_matching(g, start, open, close, false, 1)?;
    }
    let end = find_matching(g, start, open, close, true, 1)?;
    if include {
        return Some(Sel::Chars(start, after(end)));
    }
    let mut s = after(start);
    if s.col >= g.len(s.row) && s.row < g.last_row() {
        s = Pos::new(s.row + 1, 0);
    }
    let before_blank = g.chars(end.row).into_iter().take(end.col).all(is_blank);
    let e = if before_blank && end.row > start.row {
        Pos::new(end.row, 0)
    } else {
        end
    };
    if s >= e {
        return Some(Sel::Chars(s, s));
    }
    Some(Sel::Chars(s, e))
}

fn sentence<G: TextGrid + ?Sized>(g: &G, from: Pos, include: bool, count: usize) -> Option<Sel> {
    if g.len(from.row) == 0 {
        return None;
    }
    let last = g.last_row();
    let mut p0 = from.row;
    while p0 > 0 && g.len(p0 - 1) != 0 {
        p0 -= 1;
    }
    let mut p1 = from.row;
    while p1 < last && g.len(p1 + 1) != 0 {
        p1 += 1;
    }
    let mut cells: Vec<(Pos, char)> = Vec::new();
    for row in p0..=p1 {
        for (i, c) in g.chars(row).into_iter().enumerate() {
            cells.push((Pos::new(row, i), c));
        }
        if row < p1 {
            cells.push((Pos::new(row, g.len(row)), ' '));
        }
    }
    let n = cells.len();
    let white = |i: usize| is_blank(cells[i].1);
    let term = |c: char| matches!(c, '.' | '!' | '?');
    let closer = |c: char| matches!(c, ')' | ']' | '"' | '\'');
    let mut segs: Vec<(usize, usize, bool)> = Vec::new();
    let mut i = 0;
    while i < n {
        if white(i) {
            let mut j = i;
            while j < n && white(j) {
                j += 1;
            }
            segs.push((i, j, true));
            i = j;
        } else {
            let mut j = i;
            let end;
            loop {
                while j < n && !term(cells[j].1) {
                    j += 1;
                }
                if j >= n {
                    end = n;
                    break;
                }
                let mut k = j + 1;
                while k < n && closer(cells[k].1) {
                    k += 1;
                }
                if k >= n || white(k) {
                    end = k;
                    break;
                }
                j = k;
            }
            segs.push((i, end, false));
            i = end;
        }
    }
    let idx = cells.iter().position(|(p, _)| *p == from)?;
    let si = segs.iter().position(|(a, b, _)| *a <= idx && idx < *b)?;
    let nseg = segs.len();
    let (first, lastseg);
    if !include {
        first = si;
        lastseg = (si + count - 1).min(nseg - 1);
    } else if segs[si].2 {
        first = si;
        lastseg = (si + 2 * count - 1).min(nseg - 1);
    } else {
        let l = (si + 2 * count - 1).min(nseg - 1);
        let mut f = si;
        if !segs[l].2 && f > 0 && segs[f - 1].2 {
            f -= 1;
        }
        first = f;
        lastseg = l;
    }
    let s = cells[segs[first].0].0;
    let lc = cells[segs[lastseg].1 - 1].0;
    let e = if lc.col >= g.len(lc.row) {
        Pos::new(lc.row + 1, 0)
    } else {
        after(lc)
    };
    Some(Sel::Chars(s, e))
}
