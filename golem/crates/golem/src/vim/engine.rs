//! The key-sequence parser and the command executor: counts, registers, operators, motions,
//! text objects, visual modes, insert and replace sessions, undo, dot-repeat, marks and the
//! jump list. Pure: keys and a buffer in, [`Event`]s out.

use std::collections::HashMap;

use super::edit::{self, RKind, Region};
use super::ex;
use super::grid::{GridExt, Pos, TextBuf, TextGrid, cell_width, is_blank};
use super::motion::{self, Cur, Kind, MCtx, MRes, Motion, Want};
use super::object::{self, Obj, Sel};
use super::regs::{self, RegKind, Registers};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VKey {
    Char(char),
    Ctrl(char),
    Esc,
    Enter,
    Backspace,
    Tab,
    Delete,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VKind {
    Char,
    Line,
    Block,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VMode {
    Normal,
    Visual(VKind),
    Insert,
    Replace,
}

/// A search the host must carry out itself (the transcript searches whole items).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchReq {
    /// `n` (and `N` when `rev`).
    Next { rev: bool },
    /// `*` / `#`: search for this word.
    Word { query: String, fwd: bool },
}

/// What the host has to do after a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Message(String),
    Error(String),
    /// A change was asked of a read-only buffer.
    ReadOnly,
    /// Text for the system clipboard.
    Copy(String),
    Quit,
    /// Open the `:`, `/` or `?` line with this text already in it.
    CmdLine {
        prefix: char,
        text: String,
    },
    Help,
    GoApproval,
    /// `Ctrl-w` and one of `j`, `k`, `w`.
    Window(char),
    /// `za zo zc zR zM`.
    Fold(char),
    /// Scroll so that this row is the top of the view.
    SetTop(usize),
    /// `p` / `P` in a read-only buffer: the host puts the register into the prompt.
    Paste {
        reg: Option<char>,
        count: usize,
        before: bool,
    },
    Search(SearchReq),
    /// The last search pattern changed (highlight it).
    SearchSet {
        query: String,
        fwd: bool,
    },
}

/// View facts a command may need.
#[derive(Debug, Clone, Copy)]
pub struct Ctx {
    pub view_top: usize,
    pub view_height: usize,
    pub scrolloff: usize,
    /// `n N * #` are for the host to carry out.
    pub host_search: bool,
}

impl Default for Ctx {
    fn default() -> Self {
        Self {
            view_top: 0,
            view_height: 20,
            scrolloff: 3,
            host_search: false,
        }
    }
}

// ------------------------------------------------------------------------ commands

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Delete,
    Change,
    Yank,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Motion(Motion),
    Obj { inner: bool, obj: Obj },
    Lines,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scroll {
    LineDown,
    LineUp,
    HalfDown,
    HalfUp,
    PageDown,
    PageUp,
    Top,
    Mid,
    Bottom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ins {
    I,
    A,
    BigI,
    BigA,
    O,
    BigO,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Simple {
    Escape,
    X,
    BigX,
    BigD,
    BigC,
    S,
    SmallS,
    BigY,
    Paste {
        before: bool,
    },
    Join {
        spaces: bool,
    },
    Tilde,
    Replace(char),
    ReplaceMode,
    Insert(Ins),
    Undo,
    Redo,
    UndoLine,
    Dot,
    Visual(VKind),
    Reselect,
    Colon,
    SearchStart {
        fwd: bool,
    },
    Quit,
    Mark(char),
    JumpBack,
    JumpFwd,
    CtrlG,
    Scroll(Scroll),
    Fold(char),
    GoApproval,
    Help,
    Window(char),
    Add(i128),
    /// A command only meaningful in Visual mode.
    VisSwap {
        block_horiz: bool,
    },
    VisOp(char),
    VisObj {
        inner: bool,
        obj: Obj,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CmdKind {
    Motion(Motion),
    Op { op: Op, target: Target },
    OpSearch { op: Op, fwd: bool },
    Simple(Simple),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Cmd {
    reg: Option<char>,
    count: Option<usize>,
    kind: CmdKind,
}

enum Parse {
    Incomplete,
    Invalid(Option<&'static str>),
    Done(Cmd),
}

enum MP {
    Done(Motion),
    Inc,
    NotMotion,
}

const MAX_COUNT: usize = 99_999;

fn is_mark_char(c: char) -> bool {
    c.is_ascii_lowercase() || matches!(c, '\'' | '`' | '<' | '>' | '[' | ']')
}

fn parse_motion(keys: &[VKey]) -> MP {
    let Some(k) = keys.first() else {
        return MP::Inc;
    };
    let m = match *k {
        VKey::Char(c) => match c {
            'h' => Motion::Left,
            'l' | ' ' => Motion::Right,
            'j' => Motion::Down,
            'k' => Motion::Up,
            '0' => Motion::Col0,
            '^' => Motion::FirstNonBlank,
            '$' => Motion::LineEnd,
            '|' => Motion::ScreenCol,
            'G' => Motion::Bottom,
            '+' => Motion::NextLine,
            '-' => Motion::PrevLine,
            '_' => Motion::ThisLine,
            'w' => Motion::Word { big: false },
            'W' => Motion::Word { big: true },
            'b' => Motion::Back { big: false },
            'B' => Motion::Back { big: true },
            'e' => Motion::End { big: false },
            'E' => Motion::End { big: true },
            '{' => Motion::ParaBack,
            '}' => Motion::ParaFwd,
            '%' => Motion::Match,
            'H' => Motion::ScreenTop,
            'M' => Motion::ScreenMid,
            'L' => Motion::ScreenBot,
            ';' => Motion::RepeatFind { rev: false },
            ',' => Motion::RepeatFind { rev: true },
            'n' => Motion::SearchNext { rev: false },
            'N' => Motion::SearchNext { rev: true },
            '*' => Motion::SearchWord { fwd: true },
            '#' => Motion::SearchWord { fwd: false },
            'f' | 't' | 'F' | 'T' => {
                return match keys.get(1) {
                    None => MP::Inc,
                    Some(VKey::Char(ch)) => MP::Done(Motion::Find {
                        ch: *ch,
                        till: c == 't' || c == 'T',
                        fwd: c == 'f' || c == 't',
                    }),
                    Some(_) => MP::NotMotion,
                };
            }
            'g' => {
                return match keys.get(1) {
                    None => MP::Inc,
                    Some(VKey::Char('g')) => MP::Done(Motion::Top),
                    Some(VKey::Char('e')) => MP::Done(Motion::EndBack { big: false }),
                    Some(VKey::Char('E')) => MP::Done(Motion::EndBack { big: true }),
                    Some(VKey::Char('_')) => MP::Done(Motion::LastNonBlank),
                    Some(VKey::Char('j')) => MP::Done(Motion::Down),
                    Some(VKey::Char('k')) => MP::Done(Motion::Up),
                    Some(VKey::Char('0')) => MP::Done(Motion::Col0),
                    Some(VKey::Char('$')) => MP::Done(Motion::LineEnd),
                    Some(_) => MP::NotMotion,
                };
            }
            '\'' | '`' => {
                return match keys.get(1) {
                    None => MP::Inc,
                    Some(VKey::Char(m)) if is_mark_char(*m) => MP::Done(Motion::Mark {
                        ch: *m,
                        exact: c == '`',
                    }),
                    Some(_) => MP::NotMotion,
                };
            }
            _ => return MP::NotMotion,
        },
        VKey::Up => Motion::Up,
        VKey::Down => Motion::Down,
        VKey::Left | VKey::Backspace => Motion::Left,
        VKey::Right => Motion::Right,
        VKey::Home => Motion::Col0,
        VKey::End => Motion::LineEnd,
        VKey::Enter => Motion::NextLine,
        _ => return MP::NotMotion,
    };
    MP::Done(m)
}

fn op_of(c: char) -> Option<Op> {
    match c {
        'd' => Some(Op::Delete),
        'c' => Some(Op::Change),
        'y' => Some(Op::Yank),
        _ => None,
    }
}

fn digit(k: &VKey) -> Option<usize> {
    match k {
        VKey::Char(c) if c.is_ascii_digit() => Some(*c as usize - '0' as usize),
        _ => None,
    }
}

fn mul(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    match (a, b) {
        (None, None) => None,
        (a, b) => Some(
            (a.unwrap_or(1))
                .saturating_mul(b.unwrap_or(1))
                .min(MAX_COUNT),
        ),
    }
}

fn parse(keys: &[VKey], visual: bool) -> Parse {
    let mut i = 0;
    let mut reg = None;
    let mut c1: Option<usize> = None;
    loop {
        match keys.get(i) {
            None => return Parse::Incomplete,
            Some(VKey::Char('"')) => match keys.get(i + 1) {
                None => return Parse::Incomplete,
                Some(VKey::Char(c)) if regs::valid_name(*c) => {
                    reg = Some(*c);
                    i += 2;
                }
                Some(_) => return Parse::Invalid(None),
            },
            Some(k) if digit(k).is_some_and(|d| d != 0 || c1.is_some()) => {
                let d = digit(k).unwrap_or(0);
                c1 = Some(
                    c1.unwrap_or(0)
                        .saturating_mul(10)
                        .saturating_add(d)
                        .min(MAX_COUNT),
                );
                i += 1;
            }
            _ => break,
        }
    }
    let rest = &keys[i..];
    let k = rest[0];
    let cmd = |count: Option<usize>, kind: CmdKind| Parse::Done(Cmd { reg, count, kind });
    let simple = |s: Simple| cmd(c1, CmdKind::Simple(s));
    if matches!(k, VKey::Esc) {
        return if i == 0 {
            Parse::Done(Cmd {
                reg: None,
                count: None,
                kind: CmdKind::Simple(Simple::Escape),
            })
        } else {
            Parse::Invalid(None)
        };
    }
    // Operators (Normal mode).
    if !visual
        && let VKey::Char(c) = k
        && let Some(op) = op_of(c)
    {
        let mut j = 1;
        let mut c2: Option<usize> = None;
        loop {
            match rest.get(j) {
                None => return Parse::Incomplete,
                Some(d) if digit(d).is_some_and(|d| d != 0 || c2.is_some()) => {
                    c2 = Some(
                        c2.unwrap_or(0)
                            .saturating_mul(10)
                            .saturating_add(digit(d).unwrap_or(0))
                            .min(MAX_COUNT),
                    );
                    j += 1;
                }
                _ => break,
            }
        }
        let count = mul(c1, c2);
        let t = &rest[j..];
        return match t[0] {
            VKey::Char(x) if x == c => cmd(
                count,
                CmdKind::Op {
                    op,
                    target: Target::Lines,
                },
            ),
            VKey::Char(x @ ('i' | 'a')) => match t.get(1) {
                None => Parse::Incomplete,
                Some(VKey::Char(oc)) => match object::obj_for(*oc) {
                    Some(obj) => cmd(
                        count,
                        CmdKind::Op {
                            op,
                            target: Target::Obj {
                                inner: x == 'i',
                                obj,
                            },
                        },
                    ),
                    None => Parse::Invalid(None),
                },
                Some(_) => Parse::Invalid(None),
            },
            VKey::Char('/') => cmd(count, CmdKind::OpSearch { op, fwd: true }),
            VKey::Char('?') => cmd(count, CmdKind::OpSearch { op, fwd: false }),
            VKey::Char('s') if matches!(c, 'c' | 'd' | 'y') => {
                Parse::Invalid(Some("surround is not offered"))
            }
            VKey::Esc => Parse::Invalid(None),
            _ => match parse_motion(t) {
                MP::Inc => Parse::Incomplete,
                MP::NotMotion => Parse::Invalid(None),
                MP::Done(m) => cmd(
                    count,
                    CmdKind::Op {
                        op,
                        target: Target::Motion(m),
                    },
                ),
            },
        };
    }
    // Text objects extend a selection.
    if visual && let VKey::Char(x @ ('i' | 'a')) = k {
        return match rest.get(1) {
            None => Parse::Incomplete,
            Some(VKey::Char(oc)) => match object::obj_for(*oc) {
                Some(obj) => simple(Simple::VisObj {
                    inner: x == 'i',
                    obj,
                }),
                None => Parse::Invalid(None),
            },
            Some(_) => Parse::Invalid(None),
        };
    }
    match parse_motion(rest) {
        MP::Done(m) => return cmd(c1, CmdKind::Motion(m)),
        MP::Inc => return Parse::Incomplete,
        MP::NotMotion => {}
    }
    match k {
        VKey::Char(c) => match c {
            'x' if !visual => simple(Simple::X),
            'X' if !visual => simple(Simple::BigX),
            'D' if !visual => simple(Simple::BigD),
            'C' if !visual => simple(Simple::BigC),
            's' if !visual => simple(Simple::SmallS),
            'S' if !visual => simple(Simple::S),
            'Y' if !visual => simple(Simple::BigY),
            'p' if !visual => simple(Simple::Paste { before: false }),
            'P' if !visual => simple(Simple::Paste { before: true }),
            'J' if !visual => simple(Simple::Join { spaces: true }),
            '~' if !visual => simple(Simple::Tilde),
            'R' if !visual => simple(Simple::ReplaceMode),
            'i' if !visual => simple(Simple::Insert(Ins::I)),
            'a' if !visual => simple(Simple::Insert(Ins::A)),
            'I' if !visual => simple(Simple::Insert(Ins::BigI)),
            'A' if !visual => simple(Simple::Insert(Ins::BigA)),
            'o' if !visual => simple(Simple::Insert(Ins::O)),
            'O' if !visual => simple(Simple::Insert(Ins::BigO)),
            'u' if !visual => simple(Simple::Undo),
            'U' if !visual => simple(Simple::UndoLine),
            '.' if !visual => simple(Simple::Dot),
            'r' => match rest.get(1) {
                None => Parse::Incomplete,
                Some(VKey::Char(ch)) => simple(Simple::Replace(*ch)),
                Some(VKey::Enter) => simple(Simple::Replace('\n')),
                Some(_) => Parse::Invalid(None),
            },
            'v' => simple(Simple::Visual(VKind::Char)),
            'V' => simple(Simple::Visual(VKind::Line)),
            ':' => simple(Simple::Colon),
            '/' => simple(Simple::SearchStart { fwd: true }),
            '?' => simple(Simple::SearchStart { fwd: false }),
            'm' if !visual => match rest.get(1) {
                None => Parse::Incomplete,
                Some(VKey::Char(m)) if m.is_ascii_lowercase() => simple(Simple::Mark(*m)),
                Some(_) => Parse::Invalid(None),
            },
            'q' => match rest.get(1) {
                None => Parse::Incomplete,
                Some(VKey::Char('q')) => simple(Simple::Quit),
                Some(VKey::Char(m)) if m.is_ascii_alphanumeric() || *m == '"' => {
                    Parse::Invalid(Some("macros are not offered (q q quits)"))
                }
                Some(_) => Parse::Invalid(None),
            },
            '@' => Parse::Invalid(Some("macros are not offered (q q quits)")),
            'Z' => match rest.get(1) {
                None => Parse::Incomplete,
                Some(VKey::Char('Z' | 'Q')) => simple(Simple::Quit),
                Some(_) => Parse::Invalid(None),
            },
            '>' | '<' => Parse::Invalid(Some("shifting (> <) is not offered")),
            'z' => match rest.get(1) {
                None => Parse::Incomplete,
                Some(VKey::Char('a')) => simple(Simple::Fold('a')),
                Some(VKey::Char('o')) => simple(Simple::Fold('o')),
                Some(VKey::Char('c')) => simple(Simple::Fold('c')),
                Some(VKey::Char('R')) => simple(Simple::Fold('R')),
                Some(VKey::Char('M')) => simple(Simple::Fold('M')),
                Some(VKey::Char('t')) | Some(VKey::Enter) => simple(Simple::Scroll(Scroll::Top)),
                Some(VKey::Char('z')) | Some(VKey::Char('.')) => {
                    simple(Simple::Scroll(Scroll::Mid))
                }
                Some(VKey::Char('b')) | Some(VKey::Char('-')) => {
                    simple(Simple::Scroll(Scroll::Bottom))
                }
                Some(VKey::Char('f' | 'F' | 'd' | 'D' | 'E')) => Parse::Invalid(Some(
                    "creating folds (zf) is not offered; za zo zc zR zM work on items",
                )),
                Some(_) => Parse::Invalid(None),
            },
            'g' => match rest.get(1) {
                None => Parse::Incomplete,
                Some(VKey::Char('J')) => simple(Simple::Join { spaces: false }),
                Some(VKey::Char('v')) if !visual => simple(Simple::Reselect),
                Some(VKey::Char('a')) if !visual => simple(Simple::GoApproval),
                Some(VKey::Char('?')) => simple(Simple::Help),
                Some(VKey::Char('+' | '-')) => {
                    Parse::Invalid(Some("undo branches are not offered"))
                }
                Some(_) => Parse::Invalid(None),
            },
            'o' | 'O' if visual => simple(Simple::VisSwap {
                block_horiz: c == 'O',
            }),
            'd' | 'x' | 'X' | 'D' | 'c' | 's' | 'C' | 'S' | 'y' | 'Y' | '~' | 'J' | 'p' | 'P'
                if visual =>
            {
                simple(Simple::VisOp(c))
            }
            'J' => simple(Simple::VisOp('J')),
            _ => Parse::Invalid(None),
        },
        VKey::Ctrl(c) => match c {
            'r' if !visual => simple(Simple::Redo),
            'v' => simple(Simple::Visual(VKind::Block)),
            'o' if !visual => simple(Simple::JumpBack),
            'g' => simple(Simple::CtrlG),
            'e' => simple(Simple::Scroll(Scroll::LineDown)),
            'y' => simple(Simple::Scroll(Scroll::LineUp)),
            'd' => simple(Simple::Scroll(Scroll::HalfDown)),
            'u' => simple(Simple::Scroll(Scroll::HalfUp)),
            'f' => simple(Simple::Scroll(Scroll::PageDown)),
            'b' => simple(Simple::Scroll(Scroll::PageUp)),
            'a' if !visual => simple(Simple::Add(1)),
            'x' if !visual => simple(Simple::Add(-1)),
            ']' | 't' => Parse::Invalid(Some("tags are not offered")),
            'w' => match rest.get(1) {
                None => Parse::Incomplete,
                Some(VKey::Char(w @ ('j' | 'k' | 'w'))) => simple(Simple::Window(*w)),
                Some(VKey::Ctrl('w')) => simple(Simple::Window('w')),
                Some(VKey::Down) => simple(Simple::Window('j')),
                Some(VKey::Up) => simple(Simple::Window('k')),
                Some(VKey::Char('s' | 'v' | 'n' | 'c' | 'o' | 'q')) => {
                    Parse::Invalid(Some("windows, tabs and buffers are not offered"))
                }
                Some(_) => Parse::Invalid(None),
            },
            _ => Parse::Invalid(None),
        },
        VKey::Tab => simple(Simple::JumpFwd),
        VKey::PageDown => simple(Simple::Scroll(Scroll::PageDown)),
        VKey::PageUp => simple(Simple::Scroll(Scroll::PageUp)),
        VKey::Delete if !visual => simple(Simple::X),
        _ => Parse::Invalid(None),
    }
}

// ------------------------------------------------------------------------ window state

#[derive(Debug, Clone)]
struct Snap {
    text: String,
    cur: Pos,
}

#[derive(Debug, Clone, Default)]
struct Undo {
    stack: Vec<Snap>,
    redo: Vec<Snap>,
    open: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InsKind {
    Plain,
    Open,
    Replace,
}

#[derive(Debug, Clone)]
struct Insert {
    cmd: Cmd,
    typed: String,
    count: usize,
    kind: InsKind,
    replaced: Vec<Option<char>>,
}

/// One window's Vim state: cursor, mode, selection anchor, marks, jump list, undo.
#[derive(Debug, Clone)]
pub struct Window {
    pub cur: Pos,
    pub want: Want,
    pub mode: VMode,
    pub anchor: Pos,
    pub marks: HashMap<char, Pos>,
    pub jumps: Vec<Pos>,
    pub jump_idx: usize,
    pub last_visual: Option<(Pos, Pos, VKind)>,
    undo: Undo,
    line_undo: Option<(usize, String)>,
    insert: Option<Insert>,
    /// After one NORMAL command from `Ctrl-o`, return to INSERT.
    ctrl_o: Option<bool>,
}

impl Default for Window {
    fn default() -> Self {
        Self::new()
    }
}

impl Window {
    pub fn new() -> Self {
        Self {
            cur: Pos::default(),
            want: Want::Cell(0),
            mode: VMode::Normal,
            anchor: Pos::default(),
            marks: HashMap::new(),
            jumps: Vec::new(),
            jump_idx: 0,
            last_visual: None,
            undo: Undo::default(),
            line_undo: None,
            insert: None,
            ctrl_o: None,
        }
    }

    /// Forget undo history, marks and jumps (the prompt was sent).
    pub fn reset_text_state(&mut self) {
        self.undo = Undo::default();
        self.line_undo = None;
        self.marks.clear();
        self.jumps.clear();
        self.jump_idx = 0;
        self.last_visual = None;
        if let Some(i) = self.insert.as_mut() {
            i.typed.clear();
            i.replaced.clear();
            i.count = 1;
        }
        self.ctrl_o = None;
        self.cur = Pos::default();
        self.want = Want::Cell(0);
    }

    pub fn in_visual(&self) -> bool {
        matches!(self.mode, VMode::Visual(_))
    }

    pub fn typed_in_insert(&self) -> Option<&str> {
        self.insert.as_ref().map(|i| i.typed.as_str())
    }

    fn adjust(&mut self, log: &[(Pos, Pos, usize)]) {
        for (start, end, added) in log {
            let removed = end.row.saturating_sub(start.row) as isize;
            let delta = *added as isize - removed;
            let fix = |p: &mut Pos| -> bool {
                if p.row > end.row {
                    p.row = (p.row as isize + delta).max(0) as usize;
                    true
                } else {
                    p.row <= start.row
                }
            };
            self.marks.retain(|_, p| fix(p));
            self.jumps.retain_mut(fix);
            if self.jump_idx > self.jumps.len() {
                self.jump_idx = self.jumps.len();
            }
        }
    }
}

struct Tracked<'a, B: TextBuf + ?Sized> {
    inner: &'a mut B,
    log: Vec<(Pos, Pos, usize)>,
}

impl<B: TextBuf + ?Sized> TextGrid for Tracked<'_, B> {
    fn line_count(&self) -> usize {
        self.inner.line_count()
    }
    fn line(&self, row: usize) -> std::borrow::Cow<'_, str> {
        self.inner.line(row)
    }
    fn gutter(&self, row: usize) -> usize {
        self.inner.gutter(row)
    }
    fn join_prev(&self, row: usize) -> Option<super::grid::Join> {
        self.inner.join_prev(row)
    }
    fn skip_yank(&self, row: usize) -> bool {
        self.inner.skip_yank(row)
    }
}

impl<B: TextBuf + ?Sized> TextBuf for Tracked<'_, B> {
    fn editable(&self) -> bool {
        self.inner.editable()
    }
    fn replace(&mut self, start: Pos, end: Pos, text: &str) {
        self.log.push((start, end, text.matches('\n').count()));
        self.inner.replace(start, end, text);
    }
    fn set_text(&mut self, text: &str) {
        self.inner.set_text(text);
    }
}

#[derive(Debug, Clone)]
struct VisualRep {
    kind: VKind,
    rows: usize,
    /// Characters on a one-row selection, the last row's characters otherwise (a block: its
    /// width in cells).
    cols: usize,
}

#[derive(Debug, Clone)]
struct Dot {
    cmd: Cmd,
    insert: Option<String>,
    visual: Option<VisualRep>,
}

/// The state shared by both windows.
#[derive(Debug, Clone, Default)]
pub struct Vim {
    pub regs: Registers,
    last_find: Option<(char, bool, bool)>,
    pub search: Option<(String, bool)>,
    dot: Option<Dot>,
    pending_dot: Option<Dot>,
    replay_insert: Option<String>,
    replaying: bool,
    pending: Vec<VKey>,
    await_search: Option<Cmd>,
}

fn clamp_cursor<G: TextGrid + ?Sized>(g: &G, p: &mut Pos, allow_nul: bool) {
    p.row = p.row.min(g.last_row());
    let len = g.len(p.row);
    p.col = p.col.min(if allow_nul {
        len
    } else {
        len.saturating_sub(1)
    });
}

fn after(g: &impl TextGrid, b: Pos) -> Pos {
    Pos::new(b.row, (b.col + 1).min(g.len(b.row)))
}

fn exclusive_region<G: TextGrid + ?Sized>(g: &G, a: Pos, b: Pos) -> Region {
    if b.col == 0 && b.row > a.row {
        let end = Pos::new(b.row - 1, g.len(b.row - 1));
        let in_indent = g.chars(a.row).iter().take(a.col).all(|c| is_blank(*c));
        if in_indent {
            return Region::lines(a.row, b.row - 1);
        }
        return Region::chars(a, end);
    }
    Region::chars(a, b)
}

impl Vim {
    pub fn new() -> Self {
        Self::default()
    }

    /// The keys of a command still being typed, as Vim's `showcmd` shows them.
    pub fn pending_text(&self) -> String {
        if self.pending == [VKey::Char('q')] {
            return "q-".into();
        }
        self.pending
            .iter()
            .map(|k| match k {
                VKey::Char(c) => c.to_string(),
                VKey::Ctrl(c) => format!("^{}", c.to_ascii_uppercase()),
                VKey::Esc => "^[".into(),
                VKey::Enter => "^M".into(),
                VKey::Tab => "^I".into(),
                _ => String::new(),
            })
            .collect()
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty() || self.await_search.is_some()
    }

    /// Consume a bare count for a host navigation key. Operators and key prefixes stay pending.
    pub(crate) fn take_navigation_count(&mut self) -> Option<usize> {
        if self.await_search.is_some() {
            return None;
        }
        let count = self.pending.iter().try_fold(0, |n: usize, k| {
            digit(k).map(|d| (n * 10 + d).min(MAX_COUNT))
        })?;
        self.pending.clear();
        Some(count.max(1))
    }

    pub fn cancel_pending(&mut self) {
        self.pending.clear();
        self.await_search = None;
    }

    /// Whether the only pending key is the first `q` of `qq`.
    pub fn quit_pending(&self) -> bool {
        self.pending == [VKey::Char('q')]
    }

    pub fn awaiting_search(&self) -> bool {
        self.await_search.is_some()
    }

    // -------------------------------------------------------------------- entry points

    /// One key in NORMAL or VISUAL mode (INSERT and REPLACE keys go through the `type_*`
    /// functions, but Esc may come here too).
    pub fn key<B: TextBuf>(
        &mut self,
        win: &mut Window,
        buf: &mut B,
        key: VKey,
        ctx: &Ctx,
    ) -> Vec<Event> {
        let mut ev = Vec::new();
        if matches!(win.mode, VMode::Insert | VMode::Replace) {
            if key == VKey::Esc {
                self.finish_insert(win, buf, &mut ev);
            }
            return ev;
        }
        self.pending.push(key);
        match parse(&self.pending, win.in_visual()) {
            Parse::Incomplete => {}
            Parse::Invalid(msg) => {
                self.pending.clear();
                if let Some(m) = msg {
                    ev.push(Event::Error(m.to_string()));
                }
                self.resume_after_ctrl_o(win, buf, true);
            }
            Parse::Done(cmd) => {
                self.pending.clear();
                self.exec(win, buf, cmd, ctx, &mut ev);
                self.resume_after_ctrl_o(win, buf, false);
            }
        }
        if !matches!(win.mode, VMode::Insert | VMode::Replace) {
            let nul = win.in_visual() || win.ctrl_o.is_some();
            clamp_cursor(buf, &mut win.cur, nul);
            if win.in_visual() {
                clamp_cursor(buf, &mut win.anchor, true);
            }
        }
        ev
    }

    /// Run a motion as if its keys were typed (the host resolved a search itself).
    pub fn run_motion<B: TextBuf>(
        &mut self,
        win: &mut Window,
        buf: &mut B,
        m: Motion,
        count: Option<usize>,
        ctx: &Ctx,
    ) -> Vec<Event> {
        let mut ev = Vec::new();
        self.exec(
            win,
            buf,
            Cmd {
                reg: None,
                count,
                kind: CmdKind::Motion(m),
            },
            ctx,
            &mut ev,
        );
        let nul = win.in_visual();
        clamp_cursor(buf, &mut win.cur, nul);
        ev
    }

    /// The `/` or `?` line was submitted (prompt window).
    pub fn search_submit<B: TextBuf>(
        &mut self,
        win: &mut Window,
        buf: &mut B,
        query: &str,
        fwd: bool,
        ctx: &Ctx,
    ) -> Vec<Event> {
        let mut ev = Vec::new();
        if query.is_empty() && self.search.is_none() {
            self.await_search = None;
            return ev;
        }
        if !query.is_empty() {
            self.search = Some((query.to_string(), fwd));
        } else if let Some((q, _)) = self.search.take() {
            self.search = Some((q, fwd));
        }
        if let Some((q, _)) = self.search.clone() {
            ev.push(Event::SearchSet { query: q, fwd });
        }
        if let Some(cmd) = self.await_search.take() {
            if let CmdKind::OpSearch { op, .. } = cmd.kind {
                let q = self
                    .search
                    .as_ref()
                    .map(|s| s.0.clone())
                    .unwrap_or_default();
                match motion::search(buf, win.cur, &q, fwd, cmd.count.unwrap_or(1)) {
                    Some(p) => {
                        let res = MRes {
                            pos: p,
                            kind: Kind::Exclusive,
                            want: Want::Cell(0),
                            jump: true,
                        };
                        self.apply_motion_op(win, buf, op, cmd.reg, res, true, &cmd, &mut ev);
                    }
                    None => ev.push(Event::Error(format!("E486: pattern not found: {q}"))),
                }
            }
            return ev;
        }
        ev.extend(self.run_motion(win, buf, Motion::SearchNext { rev: false }, None, ctx));
        ev
    }

    pub fn search_cancel(&mut self) {
        self.await_search = None;
    }

    // -------------------------------------------------------------------- selection

    /// The selected text of Visual mode as a region (end exclusive).
    pub fn selection<G: TextGrid + ?Sized>(&self, win: &Window, g: &G) -> Option<Region> {
        let VMode::Visual(kind) = win.mode else {
            return None;
        };
        Some(self.visual_region(win, g, kind))
    }

    fn visual_region<G: TextGrid + ?Sized>(&self, win: &Window, g: &G, kind: VKind) -> Region {
        let (a, b) = if win.anchor <= win.cur {
            (win.anchor, win.cur)
        } else {
            (win.cur, win.anchor)
        };
        match kind {
            VKind::Line => Region::lines(a.row, b.row),
            VKind::Char => {
                let len = g.len(b.row);
                let end = if b.col >= len {
                    if b.row < g.last_row() {
                        Pos::new(b.row + 1, 0)
                    } else {
                        Pos::new(b.row, len)
                    }
                } else {
                    Pos::new(b.row, b.col + 1)
                };
                Region::chars(a, end)
            }
            VKind::Block => {
                let cell_of = |p: Pos| -> (usize, usize) {
                    let v = g.vcol(p.row, p.col);
                    let w = g
                        .chars(p.row)
                        .get(p.col)
                        .map_or(1, |c| cell_width(*c).max(1));
                    (v, v + w - 1)
                };
                let (a1, a2) = cell_of(win.anchor);
                let (c1, c2) = cell_of(win.cur);
                Region {
                    start: Pos::new(a.row, 0),
                    end: Pos::new(b.row, 0),
                    kind: RKind::Block {
                        left: a1.min(c1),
                        right: a2.max(c2),
                        eol: win.want == Want::End,
                    },
                }
            }
        }
    }

    // -------------------------------------------------------------------- undo

    fn begin_change<B: TextBuf>(&mut self, win: &mut Window, buf: &B) {
        if !buf.editable() || win.undo.open {
            return;
        }
        win.undo.open = true;
        win.undo.redo.clear();
        win.undo.stack.push(Snap {
            text: buf.text(),
            cur: win.cur,
        });
        let row = win.cur.row;
        if win.line_undo.as_ref().is_none_or(|(r, _)| *r != row) {
            win.line_undo = Some((row, buf.line(row).into_owned()));
        }
    }

    fn end_change<B: TextBuf>(&mut self, win: &mut Window, buf: &B) {
        if !win.undo.open {
            return;
        }
        win.undo.open = false;
        let text = buf.text();
        if win.undo.stack.last().is_some_and(|s| s.text == text) {
            win.undo.stack.pop();
        } else if let Some((row, _)) = win.line_undo.as_ref()
            && let Some(top) = win.undo.stack.last()
            && top.text.matches('\n').count() != text.matches('\n').count()
        {
            let _ = row;
            win.line_undo = None;
        }
    }

    fn undo<B: TextBuf>(&mut self, win: &mut Window, buf: &mut B, n: usize, ev: &mut Vec<Event>) {
        for _ in 0..n {
            let Some(s) = win.undo.stack.pop() else {
                ev.push(Event::Message("already at oldest change".into()));
                break;
            };
            win.undo.redo.push(Snap {
                text: buf.text(),
                cur: win.cur,
            });
            buf.set_text(&s.text);
            win.cur = s.cur;
        }
        win.line_undo = None;
    }

    fn redo<B: TextBuf>(&mut self, win: &mut Window, buf: &mut B, n: usize, ev: &mut Vec<Event>) {
        for _ in 0..n {
            let Some(s) = win.undo.redo.pop() else {
                ev.push(Event::Message("already at newest change".into()));
                break;
            };
            win.undo.stack.push(Snap {
                text: buf.text(),
                cur: win.cur,
            });
            buf.set_text(&s.text);
            win.cur = s.cur;
        }
        win.line_undo = None;
    }

    // -------------------------------------------------------------------- jumps and marks

    fn push_jump(&mut self, win: &mut Window) {
        let here = win.cur;
        win.jumps.retain(|p| p.row != here.row);
        win.jumps.push(here);
        if win.jumps.len() > 100 {
            win.jumps.remove(0);
        }
        win.jump_idx = win.jumps.len();
        win.marks.insert('\'', here);
        win.marks.insert('`', here);
    }

    fn jump_to<B: TextBuf>(&mut self, win: &mut Window, buf: &B, idx: usize, ev: &mut Vec<Event>) {
        let Some(p) = win.jumps.get(idx).copied() else {
            return;
        };
        if p.row >= buf.line_count() {
            ev.push(Event::Error("E20: mark not set".into()));
            return;
        }
        win.jump_idx = idx;
        win.cur = p;
        win.want = motion::want_of(buf, p);
    }

    fn resolve_mark<G: TextGrid + ?Sized>(
        &self,
        win: &Window,
        g: &G,
        ch: char,
        exact: bool,
    ) -> Result<MRes, String> {
        let p = match ch {
            '<' | '>' => win.last_visual.map(|(a, b, _)| {
                let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                if ch == '<' { lo } else { hi }
            }),
            c => win.marks.get(&c).copied(),
        }
        .ok_or_else(|| "E20: mark not set".to_string())?;
        if p.row >= g.line_count() {
            return Err("E20: mark not set".into());
        }
        let col = p.col.min(g.len(p.row).saturating_sub(1));
        let (pos, kind) = if exact {
            (Pos::new(p.row, col), Kind::Exclusive)
        } else {
            (Pos::new(p.row, g.first_nonblank(p.row)), Kind::Linewise)
        };
        Ok(MRes {
            pos,
            kind,
            want: Want::Cell(g.vcol(pos.row, pos.col)),
            jump: true,
        })
    }

    // -------------------------------------------------------------------- execution

    fn mctx<G: TextGrid + ?Sized>(
        &self,
        win: &Window,
        count: Option<usize>,
        ctx: &Ctx,
        op: bool,
    ) -> MCtx {
        let _ = std::marker::PhantomData::<G>;
        MCtx {
            count,
            want: win.want,
            op,
            visual: win.in_visual(),
            view_top: ctx.view_top,
            view_height: ctx.view_height,
            scrolloff: ctx.scrolloff,
            last_find: self.last_find,
        }
    }

    /// Run a motion, resolving marks and searches that need engine state.
    fn motion_result<B: TextBuf>(
        &mut self,
        win: &Window,
        buf: &B,
        m: Motion,
        count: Option<usize>,
        ctx: &Ctx,
        op: bool,
        ev: &mut Vec<Event>,
    ) -> Option<MRes> {
        match m {
            Motion::Mark { ch, exact } => match self.resolve_mark(win, buf, ch, exact) {
                Ok(r) => Some(r),
                Err(e) => {
                    ev.push(Event::Error(e));
                    None
                }
            },
            Motion::SearchNext { rev } => {
                let Some((q, fwd)) = self.search.clone() else {
                    ev.push(Event::Error("E35: no previous search pattern".into()));
                    return None;
                };
                if ctx.host_search {
                    ev.push(Event::Search(SearchReq::Next { rev }));
                    return None;
                }
                self.grid_search(win, buf, &q, fwd != rev, count, ev)
            }
            Motion::SearchWord { fwd } => {
                let Some(w) = motion::word_under_cursor(buf, win.cur) else {
                    ev.push(Event::Error("E348: no string under cursor".into()));
                    return None;
                };
                self.search = Some((w.clone(), fwd));
                ev.push(Event::SearchSet {
                    query: w.clone(),
                    fwd,
                });
                if ctx.host_search {
                    ev.push(Event::Search(SearchReq::Word { query: w, fwd }));
                    return None;
                }
                self.grid_search(win, buf, &w, fwd, count, ev)
            }
            _ => {
                let mc = self.mctx::<B>(win, count, ctx, op);
                motion::run(buf, m, win.cur, &mc)
            }
        }
    }

    fn grid_search<B: TextBuf>(
        &self,
        win: &Window,
        buf: &B,
        q: &str,
        fwd: bool,
        count: Option<usize>,
        ev: &mut Vec<Event>,
    ) -> Option<MRes> {
        match motion::search(buf, win.cur, q, fwd, count.unwrap_or(1)) {
            Some(p) => Some(MRes {
                pos: p,
                kind: Kind::Exclusive,
                want: Want::Cell(buf.vcol(p.row, p.col)),
                jump: true,
            }),
            None => {
                ev.push(Event::Error(format!("E486: pattern not found: {q}")));
                None
            }
        }
    }

    fn exec<B: TextBuf>(
        &mut self,
        win: &mut Window,
        buf: &mut B,
        cmd: Cmd,
        ctx: &Ctx,
        ev: &mut Vec<Event>,
    ) {
        let visual = win.in_visual();
        match cmd.kind.clone() {
            CmdKind::Motion(m) => {
                if let Motion::Find { ch, till, fwd } = m {
                    self.last_find = Some((ch, till, fwd));
                }
                let r = self.motion_result(win, buf, m, cmd.count, ctx, false, ev);
                if let Some(r) = r {
                    if r.jump {
                        self.push_jump(win);
                    }
                    win.cur = r.pos;
                    win.want = r.want;
                }
            }
            CmdKind::Op { op, target } => self.do_op(win, buf, op, target, &cmd, ctx, ev),
            CmdKind::OpSearch { op, fwd } => {
                if op != Op::Yank && !buf.editable() {
                    ev.push(Event::ReadOnly);
                    return;
                }
                self.await_search = Some(cmd);
                ev.push(Event::CmdLine {
                    prefix: if fwd { '/' } else { '?' },
                    text: String::new(),
                });
            }
            CmdKind::Simple(s) => {
                let _ = visual;
                self.do_simple(win, buf, s, &cmd, ctx, ev)
            }
        }
    }

    fn read_only_guard<B: TextBuf>(&self, buf: &B, ev: &mut Vec<Event>) -> bool {
        if buf.editable() {
            return false;
        }
        ev.push(Event::ReadOnly);
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn do_op<B: TextBuf>(
        &mut self,
        win: &mut Window,
        buf: &mut B,
        op: Op,
        target: Target,
        cmd: &Cmd,
        ctx: &Ctx,
        ev: &mut Vec<Event>,
    ) {
        if op != Op::Yank && self.read_only_guard(buf, ev) {
            return;
        }
        let count = cmd.count;
        match target {
            Target::Lines => {
                let n = count.unwrap_or(1);
                let row = win.cur.row;
                if n > 1 && row >= buf.last_row() {
                    return;
                }
                let region = Region::lines(row, (row + n - 1).min(buf.last_row()));
                self.apply_region_op(win, buf, op, cmd.reg, region, false, cmd, ev);
            }
            Target::Obj { inner, obj } => {
                let Some(sel) = object::select(buf, win.cur, obj, inner, count.unwrap_or(1)) else {
                    return;
                };
                let region = match sel {
                    Sel::Chars(a, b) => exclusive_region(buf, a, b),
                    Sel::Lines(a, b) => Region::lines(a, b),
                };
                self.apply_region_op(win, buf, op, cmd.reg, region, false, cmd, ev);
            }
            Target::Motion(m) => {
                if let Motion::Find { ch, till, fwd } = m {
                    self.last_find = Some((ch, till, fwd));
                }
                let mut res = None;
                if op == Op::Change
                    && let Motion::Word { big } = m
                    && buf.char_at(win.cur).is_some_and(|c| !is_blank(c))
                {
                    // `cw` on a word changes to its end, like `ce` (but stays on a one-letter
                    // remainder).
                    let mut cur = Cur::new(buf, win.cur, big);
                    cur.end_word(count.unwrap_or(1), true, false);
                    res = Some(MRes {
                        pos: cur.p,
                        kind: Kind::Inclusive,
                        want: Want::Cell(0),
                        jump: false,
                    });
                }
                let res = match res {
                    Some(r) => Some(r),
                    None => self.motion_result(win, buf, m, count, ctx, true, ev),
                };
                let Some(res) = res else {
                    return;
                };
                let always_one = matches!(
                    m,
                    Motion::Match
                        | Motion::ParaFwd
                        | Motion::ParaBack
                        | Motion::SearchNext { .. }
                        | Motion::SearchWord { .. }
                        | Motion::Mark { exact: true, .. }
                );
                self.apply_motion_op(win, buf, op, cmd.reg, res, always_one, cmd, ev);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_motion_op<B: TextBuf>(
        &mut self,
        win: &mut Window,
        buf: &mut B,
        op: Op,
        reg: Option<char>,
        res: MRes,
        always_one: bool,
        cmd: &Cmd,
        ev: &mut Vec<Event>,
    ) {
        let (a, b) = if win.cur <= res.pos {
            (win.cur, res.pos)
        } else {
            (res.pos, win.cur)
        };
        let region = match res.kind {
            Kind::Linewise => Region::lines(a.row, b.row),
            Kind::Inclusive => Region::chars(a, after(buf, b)),
            Kind::Exclusive => exclusive_region(buf, a, b),
        };
        self.apply_region_op(win, buf, op, reg, region, always_one, cmd, ev);
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_region_op<B: TextBuf>(
        &mut self,
        win: &mut Window,
        buf: &mut B,
        op: Op,
        reg: Option<char>,
        region: Region,
        always_one: bool,
        cmd: &Cmd,
        ev: &mut Vec<Event>,
    ) {
        match op {
            Op::Yank => {
                let r = edit::extract(buf, &region);
                if let Some(clip) = self.regs.yank(reg, r) {
                    ev.push(Event::Copy(clip));
                }
                win.cur = match region.kind {
                    RKind::Char => region.start,
                    RKind::Line => Pos::new(region.start.row.min(win.cur.row), win.cur.col),
                    RKind::Block { .. } => Pos::new(region.start.row, win.cur.col),
                };
                if region.kind == RKind::Char || region.start.row < win.cur.row {
                    win.want = motion::want_of(buf, win.cur);
                }
            }
            Op::Delete | Op::Change => {
                if !buf.editable() {
                    ev.push(Event::ReadOnly);
                    return;
                }
                self.begin_change(win, buf);
                let r = edit::extract(buf, &region);
                let small = region.kind == RKind::Char && !r.text.contains('\n');
                let mut clip = None;
                if !region.is_empty() || region.kind != RKind::Char {
                    clip = self.regs.delete(reg, r, small, always_one);
                }
                if let Some(c) = clip {
                    ev.push(Event::Copy(c));
                }
                let mut t = Tracked {
                    inner: &mut *buf,
                    log: Vec::new(),
                };
                if op == Op::Change && region.kind == RKind::Line {
                    let last = region.end.row;
                    let len = t.len(last);
                    t.replace(Pos::new(region.start.row, 0), Pos::new(last, len), "");
                    win.cur = Pos::new(region.start.row, 0);
                } else {
                    edit::delete_region(&mut t, &region);
                    win.cur = match region.kind {
                        RKind::Line => {
                            let row = region.start.row.min(t.last_row());
                            Pos::new(row, t.first_nonblank(row))
                        }
                        RKind::Block { .. } => Pos::new(region.start.row, {
                            // the block's left edge
                            let (f, _) = (0usize, 0usize);
                            f
                        }),
                        RKind::Char => region.start,
                    };
                    if let RKind::Block { left, .. } = region.kind {
                        let row = region.start.row;
                        win.cur =
                            Pos::new(row, motion::col_for_want(&t, row, Want::Cell(left), true));
                    }
                }
                let log = std::mem::take(&mut t.log);
                win.adjust(&log);
                win.want = motion::want_of(buf, win.cur);
                if op == Op::Change {
                    self.start_insert(win, buf, cmd.clone(), 1, InsKind::Plain, ev);
                } else {
                    self.finish_change(win, buf, cmd);
                }
            }
        }
        if op == Op::Yank {
            // A yank is not a change: nothing to record.
        }
    }

    fn finish_change<B: TextBuf>(&mut self, win: &mut Window, buf: &mut B, cmd: &Cmd) {
        self.end_change(win, buf);
        if !self.replaying {
            self.dot = Some(Dot {
                cmd: cmd.clone(),
                insert: None,
                visual: None,
            });
        }
    }

    // ---- insert sessions

    fn start_insert<B: TextBuf>(
        &mut self,
        win: &mut Window,
        buf: &mut B,
        cmd: Cmd,
        count: usize,
        kind: InsKind,
        ev: &mut Vec<Event>,
    ) {
        win.mode = if kind == InsKind::Replace {
            VMode::Replace
        } else {
            VMode::Insert
        };
        win.insert = Some(Insert {
            cmd,
            typed: String::new(),
            count: count.max(1),
            kind,
            replaced: Vec::new(),
        });
        win.ctrl_o = None;
        if let Some(text) = self.replay_insert.take() {
            for c in text.chars() {
                self.type_char(win, buf, c);
            }
            self.finish_insert(win, buf, ev);
        }
    }

    /// A character typed in INSERT or REPLACE mode.
    pub fn type_char<B: TextBuf>(&mut self, win: &mut Window, buf: &mut B, c: char) {
        if !buf.editable() {
            return;
        }
        let replace = win.mode == VMode::Replace;
        let mut t = Tracked {
            inner: &mut *buf,
            log: Vec::new(),
        };
        let cur = win.cur;
        let len = t.len(cur.row);
        let mut orig = None;
        if replace && cur.col < len && c != '\n' {
            orig = t.char_at(cur);
            t.replace(cur, Pos::new(cur.row, cur.col + 1), &c.to_string());
        } else {
            t.replace(cur, cur, &c.to_string());
        }
        let log = std::mem::take(&mut t.log);
        win.adjust(&log);
        win.cur = if c == '\n' {
            Pos::new(cur.row + 1, 0)
        } else {
            Pos::new(cur.row, cur.col + 1)
        };
        if let Some(i) = win.insert.as_mut() {
            i.typed.push(c);
            if replace {
                i.replaced.push(orig);
            }
        }
    }

    pub fn type_str<B: TextBuf>(&mut self, win: &mut Window, buf: &mut B, s: &str) {
        for c in s.chars() {
            self.type_char(win, buf, c);
        }
    }

    pub fn type_backspace<B: TextBuf>(&mut self, win: &mut Window, buf: &mut B) {
        if !buf.editable() {
            return;
        }
        let replace = win.mode == VMode::Replace;
        let cur = win.cur;
        if replace {
            let popped = win.insert.as_mut().and_then(|i| {
                i.typed.pop();
                i.replaced.pop()
            });
            match popped {
                Some(Some(orig)) if cur.col > 0 => {
                    buf.replace(Pos::new(cur.row, cur.col - 1), cur, &orig.to_string());
                    win.cur.col -= 1;
                }
                Some(None) if cur.col > 0 => {
                    buf.replace(Pos::new(cur.row, cur.col - 1), cur, "");
                    win.cur.col -= 1;
                }
                Some(None) if cur.row > 0 => {
                    let p = Pos::new(cur.row - 1, buf.len(cur.row - 1));
                    buf.replace(p, Pos::new(cur.row, 0), "");
                    win.cur = p;
                }
                _ => {
                    if cur.col > 0 {
                        win.cur.col -= 1;
                    }
                }
            }
            return;
        }
        if cur.col > 0 {
            buf.replace(Pos::new(cur.row, cur.col - 1), cur, "");
            win.cur.col -= 1;
        } else if cur.row > 0 {
            let p = Pos::new(cur.row - 1, buf.len(cur.row - 1));
            buf.replace(p, Pos::new(cur.row, 0), "");
            win.cur = p;
        } else {
            return;
        }
        if let Some(i) = win.insert.as_mut() {
            i.typed.pop();
        }
    }

    /// The cursor or the text was changed by something other than typed characters: what has
    /// been typed so far can no longer be replayed by `.` and counts.
    pub fn break_insert(&mut self, win: &mut Window) {
        if let Some(i) = win.insert.as_mut() {
            i.typed.clear();
            i.count = 1;
            i.replaced.clear();
        }
    }

    /// Leave INSERT / REPLACE (Esc).
    pub fn finish_insert<B: TextBuf>(
        &mut self,
        win: &mut Window,
        buf: &mut B,
        _ev: &mut Vec<Event>,
    ) {
        let Some(ins) = win.insert.take() else {
            win.mode = VMode::Normal;
            return;
        };
        if buf.editable() && ins.count > 1 && !ins.typed.is_empty() {
            let extra = ins.count - 1;
            let last_len = |t: &str| t.rsplit('\n').next().unwrap_or("").chars().count();
            match ins.kind {
                InsKind::Open => {
                    let row = win.cur.row;
                    let len = buf.len(row);
                    let text = format!("\n{}", ins.typed).repeat(extra);
                    buf.replace(Pos::new(row, len), Pos::new(row, len), &text);
                    let rows = text.matches('\n').count();
                    win.cur = Pos::new(row + rows, last_len(&ins.typed));
                }
                InsKind::Plain => {
                    let cur = win.cur;
                    let text = ins.typed.repeat(extra);
                    buf.replace(cur, cur, &text);
                    let rows = text.matches('\n').count();
                    win.cur = if rows > 0 {
                        Pos::new(cur.row + rows, last_len(&text))
                    } else {
                        Pos::new(cur.row, cur.col + text.chars().count())
                    };
                }
                InsKind::Replace => {
                    let cur = win.cur;
                    let len = buf.len(cur.row);
                    let text = ins.typed.repeat(extra);
                    let n = text.chars().count();
                    let end = Pos::new(cur.row, (cur.col + n).min(len));
                    buf.replace(cur, end, &text);
                    win.cur = Pos::new(cur.row, cur.col + n);
                }
            }
        }
        win.mode = VMode::Normal;
        if win.cur.col > 0 {
            win.cur.col -= 1;
        }
        clamp_cursor(buf, &mut win.cur, false);
        win.want = motion::want_of(buf, win.cur);
        self.end_change(win, buf);
        if !self.replaying && buf.editable() {
            self.dot = Some(Dot {
                cmd: ins.cmd,
                insert: Some(ins.typed),
                visual: None,
            });
        }
        self.resume_after_ctrl_o(win, buf, false);
    }

    /// `Ctrl-o` in INSERT: one NORMAL command, then back.
    pub fn ctrl_o<B: TextBuf>(&mut self, win: &mut Window, buf: &mut B) {
        let at_end = win.cur.col >= buf.len(win.cur.row);
        let cur = win.cur;
        if let Some(i) = win.insert.take() {
            win.mode = VMode::Normal;
            self.end_change(win, buf);
            let _ = i;
        }
        win.mode = VMode::Normal;
        win.cur = cur;
        win.ctrl_o = Some(at_end);
    }

    fn resume_after_ctrl_o<B: TextBuf>(&mut self, win: &mut Window, buf: &mut B, _cancelled: bool) {
        let Some(at_end) = win.ctrl_o else {
            return;
        };
        if win.mode != VMode::Normal || !self.pending.is_empty() {
            if matches!(win.mode, VMode::Insert | VMode::Replace) {
                win.ctrl_o = None;
            }
            return;
        }
        win.ctrl_o = None;
        win.mode = VMode::Insert;
        if at_end && win.cur.col + 1 >= buf.len(win.cur.row) {
            win.cur.col = buf.len(win.cur.row);
        }
        self.begin_change(win, buf);
        win.insert = Some(Insert {
            cmd: Cmd {
                reg: None,
                count: None,
                kind: CmdKind::Simple(Simple::Insert(Ins::I)),
            },
            typed: String::new(),
            count: 1,
            kind: InsKind::Plain,
            replaced: Vec::new(),
        });
    }

    /// Put a register (`p` / `P`), also for the host pasting into the prompt.
    pub fn paste<B: TextBuf>(
        &mut self,
        win: &mut Window,
        buf: &mut B,
        reg: Option<char>,
        count: usize,
        before: bool,
        ev: &mut Vec<Event>,
    ) -> bool {
        if self.read_only_guard(buf, ev) {
            return false;
        }
        let Some(r) = self.regs.get(reg).cloned() else {
            ev.push(Event::Error(format!(
                "E353: nothing in register {}",
                reg.unwrap_or('"')
            )));
            return false;
        };
        self.begin_change(win, buf);
        let mut t = Tracked {
            inner: &mut *buf,
            log: Vec::new(),
        };
        win.cur = edit::put(&mut t, win.cur, &r, count, before);
        let log = std::mem::take(&mut t.log);
        win.adjust(&log);
        win.want = motion::want_of(buf, win.cur);
        true
    }

    /// `p` / `P` for the host: put a register into this (editable) buffer as one undoable change.
    pub fn host_paste<B: TextBuf>(
        &mut self,
        win: &mut Window,
        buf: &mut B,
        reg: Option<char>,
        count: usize,
        before: bool,
    ) -> Vec<Event> {
        let mut ev = Vec::new();
        if self.paste(win, buf, reg, count, before, &mut ev) {
            self.end_change(win, buf);
        }
        let nul = false;
        clamp_cursor(buf, &mut win.cur, nul);
        ev
    }

    /// `:s/old/new/[g][i]` with an optional range.
    pub fn ex_substitute<B: TextBuf>(
        &mut self,
        win: &mut Window,
        buf: &mut B,
        line: &str,
    ) -> Vec<Event> {
        let mut ev = Vec::new();
        if self.read_only_guard(buf, &mut ev) {
            return ev;
        }
        let marks = |c: char| -> Option<usize> {
            match c {
                '<' | '>' => win.last_visual.map(|(a, b, _)| {
                    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                    if c == '<' { lo.row } else { hi.row }
                }),
                c => win.marks.get(&c).map(|p| p.row),
            }
        };
        let sub = match ex::parse_substitute(line, win.cur.row, buf.last_row(), &marks) {
            Ok(s) => s,
            Err(e) => {
                ev.push(Event::Error(e));
                return ev;
            }
        };
        self.begin_change(win, buf);
        let mut t = Tracked {
            inner: &mut *buf,
            log: Vec::new(),
        };
        let (n, lines, cursor) = ex::substitute(&mut t, &sub);
        let log = std::mem::take(&mut t.log);
        win.adjust(&log);
        self.end_change(win, buf);
        if n == 0 {
            let q = sub.old.trim_start_matches('\0').to_string();
            ev.push(Event::Error(format!("E486: pattern not found: {q}")));
        } else {
            if let Some(c) = cursor {
                win.cur = c;
                clamp_cursor(buf, &mut win.cur, false);
            }
            if n > 2 {
                ev.push(Event::Message(format!(
                    "{n} substitutions on {lines} line{}",
                    if lines == 1 { "" } else { "s" }
                )));
            }
        }
        ev
    }

    // ---- simple commands

    #[allow(clippy::too_many_arguments)]
    fn do_simple<B: TextBuf>(
        &mut self,
        win: &mut Window,
        buf: &mut B,
        s: Simple,
        cmd: &Cmd,
        ctx: &Ctx,
        ev: &mut Vec<Event>,
    ) {
        let n = cmd.count.unwrap_or(1).max(1);
        let rep = |op: Op, m: Motion| Cmd {
            reg: cmd.reg,
            count: cmd.count,
            kind: CmdKind::Op {
                op,
                target: Target::Motion(m),
            },
        };
        match s {
            Simple::Escape => {
                if win.in_visual() {
                    self.leave_visual(win);
                }
            }
            Simple::X => self.do_op(
                win,
                buf,
                Op::Delete,
                Target::Motion(Motion::Right),
                &rep(Op::Delete, Motion::Right),
                ctx,
                ev,
            ),
            Simple::BigX => self.do_op(
                win,
                buf,
                Op::Delete,
                Target::Motion(Motion::Left),
                &rep(Op::Delete, Motion::Left),
                ctx,
                ev,
            ),
            Simple::BigD => {
                let c = Cmd {
                    count: cmd.count,
                    ..rep(Op::Delete, Motion::LineEnd)
                };
                self.do_op(
                    win,
                    buf,
                    Op::Delete,
                    Target::Motion(Motion::LineEnd),
                    &c,
                    ctx,
                    ev,
                )
            }
            Simple::BigC => {
                let c = rep(Op::Change, Motion::LineEnd);
                self.do_op(
                    win,
                    buf,
                    Op::Change,
                    Target::Motion(Motion::LineEnd),
                    &c,
                    ctx,
                    ev,
                )
            }
            Simple::SmallS => {
                let c = rep(Op::Change, Motion::Right);
                self.do_op(
                    win,
                    buf,
                    Op::Change,
                    Target::Motion(Motion::Right),
                    &c,
                    ctx,
                    ev,
                )
            }
            Simple::S => {
                let c = Cmd {
                    reg: cmd.reg,
                    count: cmd.count,
                    kind: CmdKind::Op {
                        op: Op::Change,
                        target: Target::Lines,
                    },
                };
                self.do_op(win, buf, Op::Change, Target::Lines, &c, ctx, ev)
            }
            Simple::BigY => {
                let c = Cmd {
                    reg: cmd.reg,
                    count: cmd.count,
                    kind: CmdKind::Op {
                        op: Op::Yank,
                        target: Target::Lines,
                    },
                };
                self.do_op(win, buf, Op::Yank, Target::Lines, &c, ctx, ev)
            }
            Simple::Paste { before } => {
                if !buf.editable() {
                    ev.push(Event::Paste {
                        reg: cmd.reg,
                        count: n,
                        before,
                    });
                    return;
                }
                if self.paste(win, buf, cmd.reg, n, before, ev) {
                    self.finish_change(win, buf, cmd);
                }
            }
            Simple::Join { spaces } => {
                if self.read_only_guard(buf, ev) {
                    return;
                }
                if win.in_visual() {
                    return;
                }
                self.begin_change(win, buf);
                let mut t = Tracked {
                    inner: &mut *buf,
                    log: Vec::new(),
                };
                if let Some(p) = edit::join_lines(&mut t, win.cur.row, n, spaces) {
                    win.cur = p;
                }
                let log = std::mem::take(&mut t.log);
                win.adjust(&log);
                self.finish_change(win, buf, cmd);
            }
            Simple::Tilde => {
                if self.read_only_guard(buf, ev) {
                    return;
                }
                let len = buf.len(win.cur.row);
                if len == 0 {
                    return;
                }
                self.begin_change(win, buf);
                let from = win.cur.col;
                let to = (from + n).min(len);
                let chars = buf.chars(win.cur.row);
                let text: String = chars[from..to]
                    .iter()
                    .map(|c| edit::toggle_case(*c))
                    .collect();
                buf.replace(
                    Pos::new(win.cur.row, from),
                    Pos::new(win.cur.row, to),
                    &text,
                );
                win.cur.col =
                    to.min(len.saturating_sub(1))
                        .max(if to >= len { len - 1 } else { to });
                self.finish_change(win, buf, cmd);
            }
            Simple::Replace(c) => {
                if self.read_only_guard(buf, ev) {
                    return;
                }
                if let VMode::Visual(kind) = win.mode {
                    let region = self.visual_region(win, buf, kind);
                    let start = if win.anchor <= win.cur {
                        win.anchor
                    } else {
                        win.cur
                    };
                    self.leave_visual(win);
                    self.begin_change(win, buf);
                    for row in region.start.row..=region.end.row {
                        if let Some((f, t)) = edit::cols_on_row(buf, &region, row) {
                            let rep: String = if c == '\n' {
                                "\n".into()
                            } else {
                                c.to_string().repeat(t - f)
                            };
                            buf.replace(Pos::new(row, f), Pos::new(row, t), &rep);
                        }
                    }
                    win.cur = start;
                    self.end_change(win, buf);
                    return;
                }
                let row = win.cur.row;
                let len = buf.len(row);
                if win.cur.col + n > len {
                    return;
                }
                self.begin_change(win, buf);
                let from = win.cur.col;
                let to = from + n;
                if c == '\n' {
                    buf.replace(Pos::new(row, from), Pos::new(row, to), "\n");
                    win.cur = Pos::new(row + 1, 0);
                } else {
                    buf.replace(
                        Pos::new(row, from),
                        Pos::new(row, to),
                        &c.to_string().repeat(n),
                    );
                    win.cur.col = to - 1;
                }
                self.finish_change(win, buf, cmd);
            }
            Simple::ReplaceMode => {
                if self.read_only_guard(buf, ev) {
                    return;
                }
                self.begin_change(win, buf);
                self.start_insert(win, buf, cmd.clone(), n, InsKind::Replace, ev);
            }
            Simple::Insert(kind) => {
                if self.read_only_guard(buf, ev) {
                    return;
                }
                self.begin_change(win, buf);
                let row = win.cur.row;
                let len = buf.len(row);
                let mut ik = InsKind::Plain;
                match kind {
                    Ins::I => {}
                    Ins::A => win.cur.col = (win.cur.col + 1).min(len),
                    Ins::BigI => win.cur.col = buf.first_nonblank(row).min(len),
                    Ins::BigA => win.cur.col = len,
                    Ins::O => {
                        buf.replace(Pos::new(row, len), Pos::new(row, len), "\n");
                        win.cur = Pos::new(row + 1, 0);
                        ik = InsKind::Open;
                    }
                    Ins::BigO => {
                        buf.replace(Pos::new(row, 0), Pos::new(row, 0), "\n");
                        win.cur = Pos::new(row, 0);
                        ik = InsKind::Open;
                    }
                }
                self.start_insert(win, buf, cmd.clone(), n, ik, ev);
            }
            Simple::Undo => {
                if self.read_only_guard(buf, ev) {
                    return;
                }
                self.undo(win, buf, n, ev);
            }
            Simple::Redo => {
                if self.read_only_guard(buf, ev) {
                    return;
                }
                self.redo(win, buf, n, ev);
            }
            Simple::UndoLine => {
                if self.read_only_guard(buf, ev) {
                    return;
                }
                let Some((row, text)) = win.line_undo.clone() else {
                    return;
                };
                if row >= buf.line_count() {
                    return;
                }
                self.begin_change(win, buf);
                let cur_text = buf.line(row).into_owned();
                let len = buf.len(row);
                buf.replace(Pos::new(row, 0), Pos::new(row, len), &text);
                win.cur = Pos::new(row, 0);
                self.end_change(win, buf);
                win.line_undo = Some((row, cur_text));
            }
            Simple::Dot => self.dot_repeat(win, buf, cmd.count, ctx, ev),
            Simple::Visual(k) => match win.mode {
                VMode::Visual(cur) if cur == k => self.leave_visual(win),
                VMode::Visual(_) => win.mode = VMode::Visual(k),
                _ => {
                    win.mode = VMode::Visual(k);
                    win.anchor = win.cur;
                }
            },
            Simple::Reselect => {
                if let Some((a, b, k)) = win.last_visual {
                    win.anchor = a;
                    win.cur = b;
                    win.mode = VMode::Visual(k);
                }
            }
            Simple::Colon => {
                let mut text = String::new();
                if win.in_visual() {
                    self.leave_visual(win);
                    text = "'<,'>".to_string();
                }
                ev.push(Event::CmdLine { prefix: ':', text });
            }
            Simple::SearchStart { fwd } => {
                if win.in_visual() && !buf.editable() {
                    // Selection stays; the host extends it to the match.
                }
                ev.push(Event::CmdLine {
                    prefix: if fwd { '/' } else { '?' },
                    text: String::new(),
                });
            }
            Simple::Quit => ev.push(Event::Quit),
            Simple::Mark(c) => {
                win.marks.insert(c, win.cur);
            }
            Simple::JumpBack => {
                if win.jump_idx == 0 || win.jumps.is_empty() {
                    return;
                }
                if win.jump_idx >= win.jumps.len() {
                    let here = win.cur;
                    win.jumps.retain(|p| p.row != here.row);
                    win.jumps.push(here);
                    win.jump_idx = win.jumps.len() - 1;
                }
                let Some(target) = win.jump_idx.checked_sub(n) else {
                    return;
                };
                self.jump_to(win, buf, target, ev);
            }
            Simple::JumpFwd => {
                let target = win.jump_idx + n;
                if target < win.jumps.len() {
                    self.jump_to(win, buf, target, ev);
                }
            }
            Simple::CtrlG => {
                let rows = buf.line_count();
                let pct = (win.cur.row + 1) * 100 / rows.max(1);
                ev.push(Event::Message(format!(
                    "line {} of {} ({}%)",
                    win.cur.row + 1,
                    rows,
                    pct
                )));
            }
            Simple::Scroll(k) => self.scroll(win, buf, k, cmd.count, ctx, ev),
            Simple::Fold(c) => ev.push(Event::Fold(c)),
            Simple::GoApproval => ev.push(Event::GoApproval),
            Simple::Help => ev.push(Event::Help),
            Simple::Window(c) => ev.push(Event::Window(c)),
            Simple::Add(sign) => {
                if self.read_only_guard(buf, ev) {
                    return;
                }
                let line = buf.line(win.cur.row).into_owned();
                match edit::increment(&line, win.cur.col, sign * n as i128) {
                    Some((new, col)) => {
                        self.begin_change(win, buf);
                        buf.replace(
                            Pos::new(win.cur.row, 0),
                            Pos::new(win.cur.row, line.chars().count()),
                            &new,
                        );
                        win.cur.col = col;
                        self.finish_change(win, buf, cmd);
                    }
                    None => {}
                }
            }
            Simple::VisSwap { block_horiz } => {
                if block_horiz && win.mode == VMode::Visual(VKind::Block) {
                    std::mem::swap(&mut win.anchor.col, &mut win.cur.col);
                } else {
                    std::mem::swap(&mut win.anchor, &mut win.cur);
                }
                win.want = motion::want_of(buf, win.cur);
            }
            Simple::VisOp(c) => self.visual_op(win, buf, c, cmd, ev),
            Simple::VisObj { inner, obj } => self.visual_obj(win, buf, inner, obj, cmd, ev),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn scroll<B: TextBuf>(
        &mut self,
        win: &mut Window,
        buf: &B,
        k: Scroll,
        count: Option<usize>,
        ctx: &Ctx,
        ev: &mut Vec<Event>,
    ) {
        let h = ctx.view_height.max(1);
        let top = ctx.view_top;
        let last = buf.last_row();
        let so = ctx.scrolloff.min(h.saturating_sub(1) / 2);
        let n = count.unwrap_or(1).max(1);
        let row = win.cur.row;
        let lo = |t: usize| t + if t > 0 { so } else { 0 };
        let hi = |t: usize| {
            (t + h - 1)
                .min(last)
                .saturating_sub(if t + h - 1 < last { so } else { 0 })
        };
        let (new_top, new_row) = match k {
            Scroll::LineDown => {
                let t = (top + n).min(last);
                (t, row.max(lo(t)).min(last))
            }
            Scroll::LineUp => {
                let t = top.saturating_sub(n);
                (t, row.min(hi(t)))
            }
            Scroll::HalfDown => {
                let half = (h / 2).max(1);
                let t = (top + half).min(last.saturating_sub(h - 1).max(top));
                (t, (row + half).min(last))
            }
            Scroll::HalfUp => {
                let half = (h / 2).max(1);
                (top.saturating_sub(half), row.saturating_sub(half))
            }
            Scroll::PageDown => {
                let t = (top + h.saturating_sub(2).max(1) * n).min(last);
                (t, row.max(lo(t)).min(last))
            }
            Scroll::PageUp => {
                let t = top.saturating_sub(h.saturating_sub(2).max(1) * n);
                (t, row.min(hi(t)))
            }
            Scroll::Top => (row.saturating_sub(so), row),
            Scroll::Mid => (row.saturating_sub(h / 2), row),
            Scroll::Bottom => {
                let bottom = (row + so).min(last);
                ((bottom + 1).saturating_sub(h), row)
            }
        };
        // The cursor gives way to the scrolloff instead of dragging the view on.
        let new_row = if matches!(k, Scroll::Top | Scroll::Mid | Scroll::Bottom) {
            new_row
        } else {
            new_row.max(lo(new_top)).min(hi(new_top))
        };
        ev.push(Event::SetTop(new_top));
        let col = motion::col_for_want(buf, new_row, win.want, win.in_visual());
        win.cur = Pos::new(new_row, col);
    }

    fn leave_visual(&mut self, win: &mut Window) {
        if let VMode::Visual(k) = win.mode {
            win.last_visual = Some((win.anchor, win.cur, k));
        }
        win.mode = VMode::Normal;
    }

    fn dot_repeat<B: TextBuf>(
        &mut self,
        win: &mut Window,
        buf: &mut B,
        count: Option<usize>,
        ctx: &Ctx,
        ev: &mut Vec<Event>,
    ) {
        if self.read_only_guard(buf, ev) {
            return;
        }
        let Some(mut d) = self.dot.clone() else {
            return;
        };
        if count.is_some() {
            d.cmd.count = count;
        }
        if let Some(r) = d.cmd.reg
            && ('1'..='8').contains(&r)
        {
            d.cmd.reg = Some(char::from(r as u8 + 1));
        }
        self.dot = Some(d.clone());
        self.replaying = true;
        self.replay_insert = d.insert.clone();
        if let Some(v) = &d.visual {
            // Reselect a region of the same shape from the cursor.
            let rows = v.rows.max(1);
            win.anchor = win.cur;
            let last = buf.last_row();
            let end_row = (win.cur.row + rows - 1).min(last);
            let col = match v.kind {
                VKind::Line => win.cur.col,
                VKind::Char if rows == 1 => {
                    (win.cur.col + v.cols.saturating_sub(1)).min(buf.len(end_row).saturating_sub(1))
                }
                _ => v
                    .cols
                    .saturating_sub(1)
                    .min(buf.len(end_row).saturating_sub(1)),
            };
            win.cur = Pos::new(end_row, col);
            win.mode = VMode::Visual(v.kind);
        }
        self.exec(win, buf, d.cmd.clone(), ctx, ev);
        self.replay_insert = None;
        self.replaying = false;
        if matches!(win.mode, VMode::Insert | VMode::Replace) {
            // The replay left an insert open (nothing was typed): close it.
            self.finish_insert(win, buf, ev);
        }
    }

    // ---- visual

    fn visual_obj<B: TextBuf>(
        &mut self,
        win: &mut Window,
        buf: &mut B,
        inner: bool,
        obj: Obj,
        cmd: &Cmd,
        _ev: &mut Vec<Event>,
    ) {
        let count = cmd.count.unwrap_or(1);
        let from = if win.anchor == win.cur {
            win.cur
        } else if win.cur > win.anchor {
            // Extend forward past the selection.
            let mut c = Cur::new(buf, win.cur, false);
            c.incl();
            c.p
        } else {
            win.cur
        };
        let Some(sel) = object::select(buf, from, obj, inner, count) else {
            return;
        };
        let (s, e) = match sel {
            Sel::Chars(a, b) => {
                if a >= b {
                    return;
                }
                let last = if b.col == 0 && b.row > a.row {
                    Pos::new(b.row - 1, buf.len(b.row - 1))
                } else {
                    Pos::new(b.row, b.col.saturating_sub(1))
                };
                (a, last)
            }
            Sel::Lines(a, b) => {
                win.mode = VMode::Visual(VKind::Line);
                (Pos::new(a, 0), Pos::new(b, 0))
            }
        };
        if win.anchor == win.cur || win.cur < win.anchor {
            win.anchor = s;
        }
        win.cur = e;
        win.want = motion::want_of(buf, e);
    }

    fn visual_op<B: TextBuf>(
        &mut self,
        win: &mut Window,
        buf: &mut B,
        c: char,
        cmd: &Cmd,
        ev: &mut Vec<Event>,
    ) {
        let VMode::Visual(kind) = win.mode else {
            return;
        };
        let editing = !matches!(c, 'y' | 'Y');
        if editing && self.read_only_guard(buf, ev) {
            self.leave_visual(win);
            return;
        }
        let mut region = self.visual_region(win, buf, kind);
        let rep = VisualRep {
            kind,
            rows: region.end.row - region.start.row + 1,
            cols: match kind {
                VKind::Block => match region.kind {
                    RKind::Block { left, right, .. } => right - left + 1,
                    _ => 1,
                },
                _ => {
                    if region.end.row == region.start.row {
                        region.end.col.saturating_sub(region.start.col)
                    } else {
                        region.end.col
                    }
                }
            },
        };
        let linewise_ops = matches!(c, 'X' | 'D' | 'Y' | 'C' | 'S');
        if linewise_ops && kind != VKind::Block {
            region = Region::lines(
                region.start.row.min(region.end.row),
                region.end.row.max(region.start.row),
            );
        } else if linewise_ops {
            region = Region::lines(region.start.row, region.end.row);
        }
        let start = if win.anchor <= win.cur {
            win.anchor
        } else {
            win.cur
        };
        self.leave_visual(win);
        win.cur = start;
        let mk = |op: Op| Cmd {
            reg: cmd.reg,
            count: None,
            kind: CmdKind::Op {
                op,
                target: Target::Lines,
            },
        };
        let record = |me: &mut Self, rep: VisualRep, cmd: Cmd| {
            if !me.replaying {
                me.dot = Some(Dot {
                    cmd,
                    insert: None,
                    visual: Some(rep),
                });
            }
        };
        match c {
            'y' | 'Y' => {
                self.apply_region_op(
                    win,
                    buf,
                    Op::Yank,
                    cmd.reg,
                    region,
                    false,
                    &mk(Op::Yank),
                    ev,
                );
                win.cur = if region.kind == RKind::Line {
                    Pos::new(
                        region.start.row,
                        start.col.min(buf.len(region.start.row).saturating_sub(1)),
                    )
                } else {
                    region.start
                };
            }
            'd' | 'x' | 'X' | 'D' => {
                self.apply_region_op(
                    win,
                    buf,
                    Op::Delete,
                    cmd.reg,
                    region,
                    false,
                    &mk(Op::Delete),
                    ev,
                );
                let c2 = Cmd {
                    reg: cmd.reg,
                    count: None,
                    kind: CmdKind::Simple(Simple::VisOp(c)),
                };
                record(self, rep, c2);
            }
            'c' | 's' | 'C' | 'S' | 'R' => {
                let c2 = Cmd {
                    reg: cmd.reg,
                    count: None,
                    kind: CmdKind::Simple(Simple::VisOp(c)),
                };
                if !self.replaying {
                    self.pending_dot = Some(Dot {
                        cmd: c2.clone(),
                        insert: None,
                        visual: Some(rep),
                    });
                }
                self.apply_region_op(win, buf, Op::Change, cmd.reg, region, false, &c2, ev);
                if let Some(i) = win.insert.as_mut() {
                    i.cmd = c2;
                }
            }
            '~' => {
                self.begin_change(win, buf);
                let r = edit::extract(buf, &region);
                let mut rows: Vec<String> = Vec::new();
                for l in r.text.split('\n') {
                    rows.push(l.chars().map(|c| edit::toggle_case(c)).collect());
                }
                // Apply row by row over the covered columns.
                for row in region.start.row..=region.end.row {
                    if let Some((f, t)) = edit::cols_on_row(buf, &region, row) {
                        let chars = buf.chars(row);
                        let text: String =
                            chars[f..t].iter().map(|c| edit::toggle_case(*c)).collect();
                        buf.replace(Pos::new(row, f), Pos::new(row, t), &text);
                    }
                }
                let _ = rows;
                win.cur = Pos::new(region.start.row, region.start.col.min(start.col.max(0)));
                if region.kind == RKind::Line {
                    win.cur.col = 0;
                }
                let c2 = Cmd {
                    reg: None,
                    count: None,
                    kind: CmdKind::Simple(Simple::VisOp('~')),
                };
                self.end_change(win, buf);
                record(self, rep, c2);
            }
            'J' => {
                self.begin_change(win, buf);
                let n = region.end.row - region.start.row + 1;
                let mut t = Tracked {
                    inner: &mut *buf,
                    log: Vec::new(),
                };
                if let Some(p) = edit::join_lines(&mut t, region.start.row, n.max(2), true) {
                    win.cur = p;
                }
                let log = std::mem::take(&mut t.log);
                win.adjust(&log);
                let c2 = Cmd {
                    reg: None,
                    count: None,
                    kind: CmdKind::Simple(Simple::VisOp('J')),
                };
                self.end_change(win, buf);
                record(self, rep, c2);
            }
            'p' | 'P' => {
                let Some(r) = self.regs.get(cmd.reg).cloned() else {
                    ev.push(Event::Error("E353: nothing in register".into()));
                    return;
                };
                self.begin_change(win, buf);
                let removed = edit::extract(buf, &region);
                let at_end = region.kind == RKind::Line && region.end.row >= buf.last_row();
                let line_replace = region.kind == RKind::Line;
                let mut t = Tracked {
                    inner: &mut *buf,
                    log: Vec::new(),
                };
                edit::delete_region(&mut t, &region);
                let log = std::mem::take(&mut t.log);
                win.adjust(&log);
                let mut at = region.start;
                let mut before = true;
                if line_replace {
                    if at_end && region.start.row > 0 {
                        at = Pos::new(region.start.row - 1, 0);
                        before = false;
                    } else {
                        at.row = region.start.row.min(buf.last_row());
                    }
                } else {
                    let len = buf.len(at.row);
                    if at.col >= len && len > 0 {
                        at.col = len - 1;
                        before = false;
                    }
                }
                let reg_for_put = if line_replace && r.kind != RegKind::Line {
                    // Characters replacing lines go on a line of their own.
                    regs::Register::new(r.text.clone(), RegKind::Line)
                } else {
                    r
                };
                let mut t = Tracked {
                    inner: &mut *buf,
                    log: Vec::new(),
                };
                win.cur = edit::put(&mut t, at, &reg_for_put, 1, before);
                let log = std::mem::take(&mut t.log);
                win.adjust(&log);
                if c == 'p' {
                    self.regs.yank(Some('"'), removed);
                    // The replaced text becomes the unnamed register (Vim's behaviour).
                }
                self.end_change(win, buf);
            }
            'r' => {}
            _ => {}
        }
        let _ = rep;
    }
}
