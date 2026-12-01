//! Registers: unnamed, `"0`, `"1`-`"9`, `"-`, `"a`-`"z` (capitals append), `"+` and `"*` (the
//! system clipboard, written through OSC 52; golem remembers what it sent so a paste can read it
//! back) and the black hole `"_`.

use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegKind {
    Char,
    Line,
    /// Block with its width in display cells.
    Block(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Register {
    /// Lines joined with `\n`, without a trailing newline (also for linewise text).
    pub text: String,
    pub kind: RegKind,
}

impl Register {
    pub fn new(text: impl Into<String>, kind: RegKind) -> Self {
        Self {
            text: text.into(),
            kind,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Registers {
    map: BTreeMap<char, Register>,
    /// The register the unnamed register currently stands for.
    unnamed: Option<char>,
}

/// Where a write or a read was directed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Default,
    Named(char),
}

pub fn valid_name(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '"' | '-' | '+' | '*' | '_')
}

fn is_clipboard(c: char) -> bool {
    c == '+' || c == '*'
}

impl Registers {
    pub fn new() -> Self {
        Self::default()
    }

    /// Contents of register `name` (`"` and `None` mean the unnamed register).
    pub fn get(&self, name: Option<char>) -> Option<&Register> {
        let name = match name {
            None | Some('"') => self.unnamed.unwrap_or('0'),
            Some(c) => c.to_ascii_lowercase(),
        };
        if name == '_' {
            return None;
        }
        self.map.get(&name)
    }

    fn set(&mut self, name: char, r: Register) {
        self.map.insert(name, r);
    }

    fn append(&mut self, name: char, r: Register) {
        match self.map.get_mut(&name) {
            Some(old) => {
                let line_involved = old.kind == RegKind::Line || r.kind == RegKind::Line;
                if line_involved {
                    old.text.push('\n');
                    old.kind = RegKind::Line;
                }
                old.text.push_str(&r.text);
            }
            None => {
                self.map.insert(name, r);
            }
        }
    }

    /// A yank. Returns the text that goes to the clipboard, when it does.
    pub fn yank(&mut self, name: Option<char>, r: Register) -> Option<String> {
        match name {
            Some('_') => None,
            None | Some('"') => {
                self.set('0', r.clone());
                self.unnamed = Some('0');
                Some(r.text)
            }
            Some(c) if is_clipboard(c) => {
                self.set(c, r.clone());
                self.unnamed = Some(c);
                Some(r.text)
            }
            Some(c) if c.is_ascii_uppercase() => {
                let l = c.to_ascii_lowercase();
                self.append(l, r);
                self.unnamed = Some(l);
                None
            }
            Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' => {
                self.set(c, r);
                self.unnamed = Some(c);
                None
            }
            Some(_) => None,
        }
    }

    /// A delete or change. `small`: within one line (goes to `"-`). `always_one`: a motion
    /// that Vim always puts in `"1` (`%`, searches, paragraphs).
    pub fn delete(
        &mut self,
        name: Option<char>,
        r: Register,
        small: bool,
        always_one: bool,
    ) -> Option<String> {
        match name {
            Some('_') => None,
            Some(c) if c != '"' => {
                let clip = if is_clipboard(c) {
                    Some(r.text.clone())
                } else {
                    None
                };
                if c.is_ascii_uppercase() {
                    let l = c.to_ascii_lowercase();
                    self.append(l, r);
                    self.unnamed = Some(l);
                } else {
                    self.set(c, r);
                    self.unnamed = Some(c);
                }
                clip
            }
            _ => {
                if !small || always_one {
                    for i in (1..9).rev() {
                        let from = char::from(b'0' + i);
                        let to = char::from(b'0' + i + 1);
                        if let Some(v) = self.map.get(&from).cloned() {
                            self.map.insert(to, v);
                        }
                    }
                    self.set('1', r);
                    self.unnamed = Some('1');
                } else {
                    self.set('-', r);
                    self.unnamed = Some('-');
                }
                None
            }
        }
    }

    /// `:registers`: (name, kind letter, text) in Vim's order.
    pub fn list(&self) -> Vec<(String, char, String)> {
        let mut out = Vec::new();
        if let Some(u) = self.unnamed
            && let Some(r) = self.map.get(&u)
        {
            out.push(("\"\"".to_string(), kind_letter(r.kind), r.text.clone()));
        }
        let order = ('0'..='9')
            .chain(std::iter::once('-'))
            .chain('a'..='z')
            .chain(['+', '*']);
        for c in order {
            if let Some(r) = self.map.get(&c) {
                out.push((format!("\"{c}"), kind_letter(r.kind), r.text.clone()));
            }
        }
        out
    }
}

fn kind_letter(k: RegKind) -> char {
    match k {
        RegKind::Char => 'c',
        RegKind::Line => 'l',
        RegKind::Block(_) => 'b',
    }
}
