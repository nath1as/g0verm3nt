//! A driver for the `vim` module: a fixture text, a start position and a key string go in; the
//! cursor, text, registers and mode come out. Keys are plain characters or `<Esc>`, `<CR>`,
//! `<BS>`, `<Tab>`, `<Del>`, `<Up>` `<Down>` `<Left>` `<Right>` `<Home>` `<End>`, `<C-x>`,
//! and `<lt>` for `<`.
#![allow(dead_code)]

use golem::input::InputBuf;
use golem::vim::regs::RegKind;
use golem::vim::{Ctx, Event, GridExt, Lines, Pos, RowGrid, TextBuf, VKey, VMode, Vim, Window};

pub fn parse_keys(s: &str) -> Vec<VKey> {
    let mut out = Vec::new();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '<'
            && let Some(close) = chars[i..].iter().position(|c| *c == '>')
        {
            let name: String = chars[i + 1..i + close].iter().collect();
            let key = match name.as_str() {
                "Esc" => Some(VKey::Esc),
                "CR" => Some(VKey::Enter),
                "BS" => Some(VKey::Backspace),
                "Tab" => Some(VKey::Tab),
                "Del" => Some(VKey::Delete),
                "Up" => Some(VKey::Up),
                "Down" => Some(VKey::Down),
                "Left" => Some(VKey::Left),
                "Right" => Some(VKey::Right),
                "Home" => Some(VKey::Home),
                "End" => Some(VKey::End),
                "lt" => Some(VKey::Char('<')),
                n if n.starts_with("C-") && n.chars().count() == 3 => {
                    Some(VKey::Ctrl(n.chars().nth(2).unwrap()))
                }
                _ => None,
            };
            if let Some(k) = key {
                out.push(k);
                i += close + 1;
                continue;
            }
        }
        out.push(VKey::Char(chars[i]));
        i += 1;
    }
    out
}

pub trait MakeBuf: TextBuf + Sized {
    fn make(text: &str) -> Self;
}

impl MakeBuf for InputBuf {
    fn make(text: &str) -> Self {
        let mut b = InputBuf::new();
        b.set(text);
        b
    }
}
impl MakeBuf for Lines {
    fn make(text: &str) -> Self {
        Lines::from_text(text)
    }
}
impl MakeBuf for RowGrid {
    fn make(text: &str) -> Self {
        RowGrid::from_text(text)
    }
}

pub struct Sess<B: MakeBuf> {
    pub vim: Vim,
    pub win: Window,
    pub buf: B,
    pub events: Vec<Event>,
    pub ctx: Ctx,
}

impl<B: MakeBuf> Sess<B> {
    pub fn new(text: &str, cur: (usize, usize)) -> Self {
        let mut win = Window::new();
        win.cur = Pos::new(cur.0, cur.1);
        win.want = golem::vim::Want::Cell(cur.1);
        Self {
            vim: Vim::new(),
            win,
            buf: B::make(text),
            events: Vec::new(),
            ctx: Ctx {
                view_top: 0,
                view_height: 10,
                scrolloff: 3,
                host_search: false,
            },
        }
    }

    pub fn keys(&mut self, s: &str) -> &mut Self {
        for k in parse_keys(s) {
            self.press(k);
        }
        self
    }

    pub fn press(&mut self, k: VKey) {
        match (self.win.mode, k) {
            (VMode::Insert | VMode::Replace, VKey::Esc) => {
                let ev = self.vim.key(&mut self.win, &mut self.buf, k, &self.ctx);
                self.events.extend(ev);
            }
            (VMode::Insert | VMode::Replace, VKey::Backspace) => {
                self.vim.type_backspace(&mut self.win, &mut self.buf)
            }
            (VMode::Insert | VMode::Replace, VKey::Enter) => {
                self.vim.type_char(&mut self.win, &mut self.buf, '\n')
            }
            (VMode::Insert | VMode::Replace, VKey::Char(c)) => {
                self.vim.type_char(&mut self.win, &mut self.buf, c)
            }
            (VMode::Insert | VMode::Replace, VKey::Ctrl('o')) => {
                self.vim.ctrl_o(&mut self.win, &mut self.buf)
            }
            (VMode::Insert | VMode::Replace, _) => {}
            _ => {
                let ev = self.vim.key(&mut self.win, &mut self.buf, k, &self.ctx);
                self.events.extend(ev);
            }
        }
    }

    pub fn cur(&self) -> (usize, usize) {
        (self.win.cur.row, self.win.cur.col)
    }

    pub fn text(&self) -> String {
        GridExt::text(&self.buf)
    }

    pub fn reg(&self, name: Option<char>) -> Option<(String, RegKind)> {
        self.vim.regs.get(name).map(|r| (r.text.clone(), r.kind))
    }

    pub fn reg_text(&self, name: Option<char>) -> Option<String> {
        self.reg(name).map(|r| r.0)
    }

    pub fn mode(&self) -> VMode {
        self.win.mode
    }

    pub fn errors(&self) -> Vec<String> {
        self.events
            .iter()
            .filter_map(|e| match e {
                Event::Error(m) => Some(m.clone()),
                _ => None,
            })
            .collect()
    }
}
