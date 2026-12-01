//! The `:` command line as Vim sees it: which words are editor commands (quit, help,
//! registers, `:s`), which are deliberately not offered, and the substitute command itself.

use super::grid::{GridExt, Pos, TextBuf};
use super::motion::find_in_line;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ex {
    Empty,
    Quit,
    Help,
    Registers,
    /// `:42`: go to a line.
    Goto(usize),
    Substitute(String),
    /// A command golem does not offer, with the message line text.
    NotOffered(&'static str),
    /// Anything else: tried against golem's own command table.
    Other(String),
}

fn range_prefix_len(line: &str) -> usize {
    let b: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            '0'..='9' | '.' | '$' | '%' | ',' | ';' | '+' | '-' | ' ' => i += 1,
            '\'' if i + 1 < b.len() => i += 2,
            _ => break,
        }
    }
    b[..i].iter().map(|c| c.len_utf8()).sum()
}

pub fn classify(line: &str) -> Ex {
    let line = line.trim();
    if line.is_empty() {
        return Ex::Empty;
    }
    if let Ok(n) = line.parse::<usize>() {
        return Ex::Goto(n.max(1));
    }
    let rl = range_prefix_len(line);
    let rest = &line[rl..];
    if let Some(after) = rest.strip_prefix('s')
        && after
            .chars()
            .next()
            .is_some_and(|c| !c.is_alphanumeric() && !c.is_whitespace())
    {
        return Ex::Substitute(line.to_string());
    }
    if rest.starts_with('!') || rest.starts_with("r!") || rest.starts_with("r !") {
        return Ex::NotOffered("shell commands are not offered");
    }
    let word: String = line
        .chars()
        .take_while(|c| c.is_alphabetic())
        .collect::<String>();
    let force = line[word.len()..].starts_with('!');
    let _ = force;
    match word.as_str() {
        "q" | "quit" | "wq" | "x" | "xit" | "exit" | "qa" | "qall" | "quita" | "quitall"
        | "wqa" | "wqall" | "xa" | "xall" | "cq" => Ex::Quit,
        "h" | "help" => Ex::Help,
        "reg" | "regs" | "registers" | "di" | "dis" | "display" => Ex::Registers,
        "sp" | "split" | "vs" | "vsp" | "vsplit" | "new" | "vnew" | "tabnew" | "tabe"
        | "tabedit" | "tabn" | "tabnext" | "tabp" | "tabprevious" | "tabc" | "tabclose" | "e"
        | "edit" | "b" | "buffer" | "bn" | "bnext" | "bp" | "bprevious" | "bd" | "bdelete"
        | "ls" | "buffers" | "files" | "badd" | "on" | "only" | "clo" | "close" => {
            Ex::NotOffered("windows, tabs and buffers are not offered")
        }
        "r" | "read" => Ex::NotOffered("shell commands are not offered"),
        "map" | "nmap" | "vmap" | "imap" | "noremap" | "nnoremap" | "vnoremap" | "inoremap"
        | "unmap" | "nunmap" | "mapclear" | "nm" | "nn" | "no" => {
            Ex::NotOffered("mappings are not offered")
        }
        "tag" | "ta" | "tags" | "tn" | "tnext" | "tp" | "tprevious" | "pop" | "po" => {
            Ex::NotOffered("tags are not offered")
        }
        "earlier" | "ea" | "later" | "lat" | "undol" | "undolist" | "undoj" | "undojoin" => {
            Ex::NotOffered("undo branches are not offered")
        }
        _ => Ex::Other(line.to_string()),
    }
}

/// A line number or mark reference in a range.
fn parse_address(
    s: &str,
    cur: usize,
    last: usize,
    marks: &dyn Fn(char) -> Option<usize>,
) -> Result<(Option<usize>, usize), String> {
    let b: Vec<char> = s.chars().collect();
    let mut i = 0;
    let mut base: Option<usize> = None;
    match b.first() {
        Some('.') => {
            base = Some(cur);
            i = 1;
        }
        Some('$') => {
            base = Some(last);
            i = 1;
        }
        Some('\'') if b.len() >= 2 => {
            base = Some(marks(b[1]).ok_or_else(|| "E20: mark not set".to_string())?);
            i = 2;
        }
        Some(c) if c.is_ascii_digit() => {
            let mut n = 0usize;
            while i < b.len() && b[i].is_ascii_digit() {
                n = n
                    .saturating_mul(10)
                    .saturating_add(b[i] as usize - '0' as usize);
                i += 1;
            }
            base = Some(n.saturating_sub(1));
        }
        _ => {}
    }
    let mut v = base;
    while i < b.len() && (b[i] == '+' || b[i] == '-') {
        let sign = b[i];
        i += 1;
        let mut n = 0usize;
        let mut any = false;
        while i < b.len() && b[i].is_ascii_digit() {
            n = n
                .saturating_mul(10)
                .saturating_add(b[i] as usize - '0' as usize);
            i += 1;
            any = true;
        }
        if !any {
            n = 1;
        }
        let cur_v = v.unwrap_or(cur);
        v = Some(if sign == '+' {
            cur_v.saturating_add(n)
        } else {
            cur_v.saturating_sub(n)
        });
    }
    Ok((v, b[..i].iter().map(|c| c.len_utf8()).sum()))
}

/// Parse `[range]s/old/new/[flags]` into (first row, last row, old, new, global, ignorecase).
pub struct Subst {
    pub first: usize,
    pub last: usize,
    pub old: String,
    pub new: String,
    pub global: bool,
}

pub fn parse_substitute(
    line: &str,
    cur: usize,
    last_row: usize,
    marks: &dyn Fn(char) -> Option<usize>,
) -> Result<Subst, String> {
    let line = line.trim();
    let (mut first, mut last) = (cur, cur);
    let mut rest;
    if let Some(r) = line.strip_prefix('%') {
        first = 0;
        last = last_row;
        rest = r;
    } else {
        let (a, used) = parse_address(line, cur, last_row, marks)?;
        rest = &line[used..];
        if let Some(r) = rest.strip_prefix(',').or_else(|| rest.strip_prefix(';')) {
            let (b, used2) = parse_address(r, cur, last_row, marks)?;
            first = a.unwrap_or(cur);
            last = b.unwrap_or(cur);
            rest = &r[used2..];
        } else if let Some(a) = a {
            first = a;
            last = a;
        }
    }
    let rest = rest.trim_start();
    let rest = rest
        .strip_prefix('s')
        .ok_or("E492: not an editor command")?;
    let mut chars = rest.chars();
    let delim = chars.next().ok_or("E35: no previous regular expression")?;
    let body: Vec<char> = chars.collect();
    let mut parts: Vec<String> = vec![String::new()];
    let mut i = 0;
    while i < body.len() {
        let c = body[i];
        if c == '\\' && i + 1 < body.len() {
            let n = body[i + 1];
            if n == delim {
                parts.last_mut().expect("one").push(n);
            } else {
                parts.last_mut().expect("one").push('\\');
                parts.last_mut().expect("one").push(n);
            }
            i += 2;
            continue;
        }
        if c == delim && parts.len() < 3 {
            parts.push(String::new());
        } else {
            parts.last_mut().expect("one").push(c);
        }
        i += 1;
    }
    let unescape = |s: &str| s.replace("\\\\", "\\");
    let old = unescape(&parts[0]);
    let new = unescape(parts.get(1).map_or("", String::as_str));
    let flags = parts.get(2).map_or("", String::as_str);
    if old.is_empty() {
        return Err("E35: no previous regular expression".into());
    }
    let (first, last) = if first <= last {
        (first, last)
    } else {
        (last, first)
    };
    if first > last_row {
        return Err("E16: invalid range".into());
    }
    let mut old = old;
    if flags.contains('i') {
        // Marked by a leading NUL: case-insensitive.
        old.insert(0, '\0');
    }
    Ok(Subst {
        first,
        last: last.min(last_row),
        old,
        new,
        global: flags.contains('g'),
    })
}

/// Apply a substitution. Returns (substitutions, lines changed, cursor).
pub fn substitute<B: TextBuf + ?Sized>(b: &mut B, s: &Subst) -> (usize, usize, Option<Pos>) {
    let (ci, old) = match s.old.strip_prefix('\0') {
        Some(o) => (true, o.to_string()),
        None => (false, s.old.clone()),
    };
    let olen = old.chars().count();
    let mut total = 0;
    let mut lines = 0;
    let mut cursor = None;
    for row in s.first..=s.last.min(b.last_row()) {
        let line = b.line(row).into_owned();
        let chars: Vec<char> = line.chars().collect();
        let cols: Vec<usize> = if ci {
            find_in_line(&line, &old)
        } else {
            let o: Vec<char> = old.chars().collect();
            let mut v = Vec::new();
            let mut i = 0;
            while i + o.len() <= chars.len() {
                if chars[i..i + o.len()] == o[..] {
                    v.push(i);
                    i += o.len();
                } else {
                    i += 1;
                }
            }
            v
        };
        let mut picked: Vec<usize> = Vec::new();
        let mut next_free = 0;
        for c in cols {
            if c >= next_free {
                picked.push(c);
                next_free = c + olen;
                if !s.global {
                    break;
                }
            }
        }
        if picked.is_empty() {
            continue;
        }
        let mut out = String::new();
        let mut at = 0;
        for c in &picked {
            out.extend(chars[at..*c].iter());
            out.push_str(&s.new);
            at = c + olen;
        }
        out.extend(chars[at..].iter());
        b.replace(Pos::new(row, 0), Pos::new(row, chars.len()), &out);
        total += picked.len();
        lines += 1;
        cursor = Some(Pos::new(row + out.matches('\n').count(), 0));
    }
    (total, lines, cursor)
}

pub fn first_nonblank_pos<G: GridExt + ?Sized>(g: &G, row: usize) -> Pos {
    Pos::new(row, g.first_nonblank(row))
}
