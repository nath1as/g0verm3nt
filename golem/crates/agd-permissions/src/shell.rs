//! A small shell-command analyser, honest about its limits.
//!
//! It lexes a command string (quotes, escapes, `$(...)` and backticks, heredocs, redirects),
//! splits it at `&&`, `||`, `;`, `|`, `&`, newlines and parentheses, strips wrappers (`sudo`,
//! `env`, `nice`, `timeout`, ...), recurses into `sh -c '...'`, `$(...)`, `xargs` and
//! `find -exec`, and reports:
//!
//! * `destructive`: reasons a command matches a destructive family (see `destructive.rs`);
//! * `unanalysable`: reasons the text cannot be understood (`eval`, a pipe into a shell, a
//!   command name or shell script built from an expansion, unterminated quotes, nesting too
//!   deep, an unquoted expansion where a flag could hide);
//! * `git_writable`: whether the command is made only of recognised git commands that need a
//!   writable `.git` (plus harmless companions such as `echo`).
//!
//! What it cannot see: aliases and shell functions, the contents of scripts and of `source`d
//! files, code run by `python -c` and friends, files named like flags, variables that expand to
//! flags when quoted (`rm "$A" dir`), and anything assembled at run time. The hard guarantee is
//! the sandbox and the journal; this analysis is best effort.

use std::path::Path;

use crate::paths::PathResolver;

const MAX_DEPTH: usize = 6;

/// The result of analysing one command string.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Analysis {
    pub destructive: Vec<String>,
    pub unanalysable: Vec<String>,
    /// Only recognised git commands that need a writable `.git` (at least one of them).
    pub git_writable: bool,
    /// A recognised git write that is *not* alone: it comes with other commands or redirects
    /// (`cargo test && git commit -m x`). Such a command is asked about.
    pub mixed_git_write: bool,
    /// Every simple command the analyser found (wrappers such as `sudo` and `env` removed,
    /// whitespace normalised, `sh -c` and `xargs` replaced by what they run), for rule matching.
    pub commands: Vec<String>,
}

/// What the analyser needs besides the text.
pub struct AnalyzeOptions<'a> {
    pub cwd: &'a Path,
    /// `(glob, reason)` over the normalised simple command, lower case.
    pub patterns: &'a [(String, String)],
    pub resolver: &'a dyn PathResolver,
}

#[derive(Debug, Clone, Default)]
struct Word {
    text: String,
    quoted: bool,
    /// An unquoted `$`, backtick or process substitution is part of the word.
    expands: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    And,
    Or,
    Semi,
    Pipe,
    PipeAmp,
    Amp,
    Newline,
    LParen,
    RParen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Redir {
    Truncate,
    Append,
    Input,
    Dup,
    HereString,
}

#[derive(Debug, Clone)]
enum Tok {
    Word(Word),
    Op(Op),
    Redir(Redir),
    Heredoc(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    GitWrite,
    GitRead,
    Companion,
    Other,
}

struct Lexed {
    toks: Vec<Tok>,
    subs: Vec<String>,
}

/// Index just after the `)` matching the `(` at `ch[open]`, honouring nesting and quotes.
fn matching_paren(ch: &[char], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = open;
    while i < ch.len() {
        match ch[i] {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            '\\' => i += 1,
            '\'' => {
                i += 1;
                while i < ch.len() && ch[i] != '\'' {
                    i += 1;
                }
            }
            '"' => {
                i += 1;
                while i < ch.len() && ch[i] != '"' {
                    if ch[i] == '\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn lex(src: &str) -> Result<Lexed, String> {
    let ch: Vec<char> = src.chars().collect();
    let n = ch.len();
    let mut toks = Vec::new();
    let mut subs = Vec::new();
    let mut pending: Vec<(String, bool)> = Vec::new();
    let mut cur: Option<Word> = None;
    let mut i = 0;

    macro_rules! flush {
        () => {
            if let Some(w) = cur.take() {
                toks.push(Tok::Word(w));
            }
        };
    }
    macro_rules! word {
        () => {
            cur.get_or_insert_with(Word::default)
        };
    }

    while i < n {
        let c = ch[i];
        match c {
            ' ' | '\t' | '\r' => {
                flush!();
                i += 1;
            }
            '\n' => {
                flush!();
                i += 1;
                for (delim, strip) in pending.drain(..) {
                    let mut body = String::new();
                    while i < n {
                        let end = ch[i..].iter().position(|&x| x == '\n').map_or(n, |p| i + p);
                        let line: String = ch[i..end].iter().collect();
                        i = (end + 1).min(n);
                        let cmp = if strip {
                            line.trim_start_matches('\t')
                        } else {
                            &line
                        };
                        if cmp == delim {
                            break;
                        }
                        body.push_str(&line);
                        body.push('\n');
                    }
                    toks.push(Tok::Heredoc(body));
                }
                toks.push(Tok::Op(Op::Newline));
            }
            '\\' => match ch.get(i + 1) {
                Some('\n') => i += 2,
                Some(&next) => {
                    let w = word!();
                    w.text.push(next);
                    w.quoted = true;
                    i += 2;
                }
                None => i += 1,
            },
            '#' if cur.is_none() => {
                while i < n && ch[i] != '\n' {
                    i += 1;
                }
            }
            '\'' => {
                let Some(len) = ch[i + 1..].iter().position(|&x| x == '\'') else {
                    return Err("unterminated single quote".into());
                };
                let w = word!();
                w.quoted = true;
                w.text.extend(&ch[i + 1..i + 1 + len]);
                i += len + 2;
            }
            '"' => {
                let w = word!();
                w.quoted = true;
                i += 1;
                loop {
                    let Some(&d) = ch.get(i) else {
                        return Err("unterminated double quote".into());
                    };
                    match d {
                        '"' => {
                            i += 1;
                            break;
                        }
                        '\\' => match ch.get(i + 1) {
                            Some(&e) if matches!(e, '"' | '\\' | '$' | '`') => {
                                w.text.push(e);
                                i += 2;
                            }
                            Some('\n') => i += 2,
                            _ => {
                                w.text.push('\\');
                                i += 1;
                            }
                        },
                        '$' if ch.get(i + 1) == Some(&'(') && ch.get(i + 2) != Some(&'(') => {
                            let end = matching_paren(&ch, i + 1)
                                .ok_or("unterminated command substitution")?;
                            subs.push(ch[i + 2..end - 1].iter().collect());
                            w.text.extend(&ch[i..end]);
                            i = end;
                        }
                        '`' => {
                            let len = ch[i + 1..]
                                .iter()
                                .position(|&x| x == '`')
                                .ok_or("unterminated backtick")?;
                            subs.push(ch[i + 1..i + 1 + len].iter().collect());
                            w.text.extend(&ch[i..i + len + 2]);
                            i += len + 2;
                        }
                        other => {
                            w.text.push(other);
                            i += 1;
                        }
                    }
                }
            }
            '$' => match ch.get(i + 1) {
                Some('(') if ch.get(i + 2) == Some(&'(') => {
                    // Arithmetic expansion: no command inside.
                    let end = matching_paren(&ch, i + 1).ok_or("unterminated arithmetic")?;
                    let w = word!();
                    w.expands = true;
                    w.text.extend(&ch[i..end]);
                    i = end;
                }
                Some('(') => {
                    let end =
                        matching_paren(&ch, i + 1).ok_or("unterminated command substitution")?;
                    subs.push(ch[i + 2..end - 1].iter().collect());
                    let w = word!();
                    w.expands = true;
                    w.text.extend(&ch[i..end]);
                    i = end;
                }
                Some('{') => {
                    let len = ch[i..]
                        .iter()
                        .position(|&x| x == '}')
                        .ok_or("unterminated ${")?;
                    let w = word!();
                    w.expands = true;
                    w.text.extend(&ch[i..i + len + 1]);
                    i += len + 1;
                }
                Some('\'') => i += 1, // $'..': the quote branch takes over
                _ => {
                    let w = word!();
                    w.expands = true;
                    w.text.push('$');
                    i += 1;
                    match ch.get(i) {
                        Some(&c) if c.is_alphabetic() || c == '_' => {
                            while i < n && (ch[i].is_alphanumeric() || ch[i] == '_') {
                                w.text.push(ch[i]);
                                i += 1;
                            }
                        }
                        Some(&c)
                            if c.is_ascii_digit()
                                || matches!(c, '?' | '!' | '@' | '*' | '#' | '$' | '-') =>
                        {
                            w.text.push(c);
                            i += 1;
                        }
                        _ => {}
                    }
                }
            },
            '`' => {
                let len = ch[i + 1..]
                    .iter()
                    .position(|&x| x == '`')
                    .ok_or("unterminated backtick")?;
                subs.push(ch[i + 1..i + 1 + len].iter().collect());
                let w = word!();
                w.expands = true;
                w.text.extend(&ch[i..i + len + 2]);
                i += len + 2;
            }
            '<' | '>' if ch.get(i + 1) == Some(&'(') => {
                let end = matching_paren(&ch, i + 1).ok_or("unterminated process substitution")?;
                subs.push(ch[i + 2..end - 1].iter().collect());
                let w = word!();
                w.expands = true;
                w.text.extend(&ch[i..end]);
                i = end;
            }
            '<' | '>' | '&' if c != '&' || ch.get(i + 1) == Some(&'>') => {
                // A bare number just before the operator is a file descriptor.
                if cur.as_ref().is_some_and(|w| {
                    !w.quoted && !w.text.is_empty() && w.text.bytes().all(|b| b.is_ascii_digit())
                }) {
                    cur = None;
                } else {
                    flush!();
                }
                let rest: String = ch[i..(i + 4).min(n)].iter().collect();
                let (redir, len) = if rest.starts_with("&>>") {
                    (Redir::Append, 3)
                } else if rest.starts_with("&>") {
                    (Redir::Truncate, 2)
                } else if rest.starts_with(">>") {
                    (Redir::Append, 2)
                } else if rest.starts_with(">|") {
                    (Redir::Truncate, 2)
                } else if rest.starts_with(">&") {
                    let after = ch[i + 2..].iter().find(|x| !x.is_whitespace());
                    if after.is_some_and(|x| x.is_ascii_digit() || *x == '-') {
                        (Redir::Dup, 2)
                    } else {
                        (Redir::Truncate, 2)
                    }
                } else if rest.starts_with("<<<") {
                    (Redir::HereString, 3)
                } else if rest.starts_with("<<") {
                    // Heredoc: the delimiter word follows.
                    let mut j = i + 2;
                    let strip = ch.get(j) == Some(&'-');
                    if strip {
                        j += 1;
                    }
                    while j < n && matches!(ch[j], ' ' | '\t') {
                        j += 1;
                    }
                    let mut delim = String::new();
                    while j < n
                        && !ch[j].is_whitespace()
                        && !matches!(ch[j], ';' | '&' | '|' | '<' | '>' | '(' | ')')
                    {
                        if !matches!(ch[j], '\'' | '"' | '\\') {
                            delim.push(ch[j]);
                        }
                        j += 1;
                    }
                    pending.push((delim, strip));
                    i = j;
                    continue;
                } else if rest.starts_with("<&") {
                    (Redir::Dup, 2)
                } else if rest.starts_with("<>") || rest.starts_with('<') {
                    (Redir::Input, if rest.starts_with("<>") { 2 } else { 1 })
                } else {
                    (Redir::Truncate, 1)
                };
                toks.push(Tok::Redir(redir));
                i += len;
            }
            '&' => {
                flush!();
                if ch.get(i + 1) == Some(&'&') {
                    toks.push(Tok::Op(Op::And));
                    i += 2;
                } else {
                    toks.push(Tok::Op(Op::Amp));
                    i += 1;
                }
            }
            '|' => {
                flush!();
                match ch.get(i + 1) {
                    Some('|') => {
                        toks.push(Tok::Op(Op::Or));
                        i += 2;
                    }
                    Some('&') => {
                        toks.push(Tok::Op(Op::PipeAmp));
                        i += 2;
                    }
                    _ => {
                        toks.push(Tok::Op(Op::Pipe));
                        i += 1;
                    }
                }
            }
            ';' => {
                flush!();
                toks.push(Tok::Op(Op::Semi));
                i += if matches!(ch.get(i + 1), Some(';' | '&')) {
                    2
                } else {
                    1
                };
            }
            '(' => {
                flush!();
                toks.push(Tok::Op(Op::LParen));
                i += 1;
            }
            ')' => {
                flush!();
                toks.push(Tok::Op(Op::RParen));
                i += 1;
            }
            other => {
                word!().text.push(other);
                i += 1;
            }
        }
    }
    flush!();
    Ok(Lexed { toks, subs })
}

const RESERVED: &[&str] = &[
    "if", "then", "else", "elif", "fi", "while", "until", "do", "done", "!", "{", "}", "coproc",
];
const SHELLS: &[&str] = &[
    "sh", "bash", "zsh", "dash", "ksh", "ash", "fish", "csh", "tcsh", "mksh",
];
/// Utilities that only print; allowed next to git commands that need a writable `.git`.
const COMPANIONS: &[&str] = &[
    "echo", "printf", "cat", "date", "pwd", "basename", "dirname", "whoami", "hostname", "uname",
    "id", "wc", "head", "tail", "sort", "uniq", "tr", "cut", "true", "false", ":", "test", "[",
];
const GIT_WRITE: &[&str] = &[
    "add",
    "rm",
    "mv",
    "commit",
    "checkout",
    "switch",
    "restore",
    "reset",
    "merge",
    "rebase",
    "cherry-pick",
    "revert",
    "stash",
    "tag",
    "branch",
    "fetch",
    "pull",
    "push",
    "am",
    "clean",
];
const GIT_READ: &[&str] = &[
    "status",
    "log",
    "diff",
    "show",
    "rev-parse",
    "ls-files",
    "ls-tree",
    "blame",
    "grep",
    "describe",
    "shortlog",
    "cat-file",
    "rev-list",
    "version",
];

fn is_assignment(w: &Word) -> bool {
    let Some(eq) = w.text.find('=') else {
        return false;
    };
    let name = &w.text[..eq];
    !w.quoted
        && !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn basename(text: &str) -> &str {
    text.rsplit('/').next().unwrap_or(text)
}

enum Wrapped {
    Rest(Vec<Word>, bool),
    Opaque(&'static str),
    Lookup,
}

/// Strips a wrapper command; `None` when `name` is not a wrapper.
fn unwrap(name: &str, args: &[Word]) -> Option<Wrapped> {
    // Skips flags; `with_arg` lists the flags that take a separate value.
    let skip_flags = |with_arg: &[&str]| -> usize {
        let mut i = 0;
        while let Some(a) = args.get(i) {
            if a.text == "--" {
                return i + 1;
            }
            if !a.text.starts_with('-') || a.text == "-" || a.quoted && !a.text.starts_with('-') {
                break;
            }
            i += 1;
            if with_arg.contains(&a.text.as_str()) {
                i += 1;
            }
        }
        i.min(args.len())
    };
    Some(match name {
        "sudo" | "doas" | "pkexec" => {
            if args
                .iter()
                .take_while(|a| a.text.starts_with('-'))
                .any(|a| {
                    matches!(
                        a.text.as_str(),
                        "-s" | "-i" | "-e" | "--shell" | "--login" | "--edit"
                    )
                })
            {
                return Some(Wrapped::Opaque("sudo starts a shell"));
            }
            let skip = skip_flags(&[
                "-u",
                "-g",
                "-h",
                "-p",
                "-C",
                "-D",
                "-R",
                "-T",
                "-U",
                "-r",
                "-t",
                "--user",
                "--group",
                "--host",
                "--prompt",
                "--chdir",
                "--role",
                "--type",
                "--other-user",
                "--chroot",
                "--close-from",
            ]);
            Wrapped::Rest(args[skip..].to_vec(), false)
        }
        "env" => {
            let mut i = 0;
            while let Some(a) = args.get(i) {
                match a.text.as_str() {
                    "-S" | "--split-string" => {
                        return Some(Wrapped::Opaque("env -S splits a string at run time"));
                    }
                    "-u" | "-C" | "--unset" | "--chdir" => i += 2,
                    "--" => {
                        i += 1;
                        break;
                    }
                    t if t.starts_with('-') && t.len() > 1 => i += 1,
                    _ if is_assignment(a) => i += 1,
                    _ => break,
                }
            }
            Wrapped::Rest(args[i.min(args.len())..].to_vec(), true)
        }
        "nice" => {
            let skip = skip_flags(&["-n", "--adjustment"]);
            Wrapped::Rest(args[skip..].to_vec(), false)
        }
        "ionice" => {
            let skip = skip_flags(&["-c", "-n", "-p", "-P", "-u", "--class", "--classdata"]);
            Wrapped::Rest(args[skip..].to_vec(), false)
        }
        "nohup" | "setsid" | "unbuffer" | "exec" | "builtin" | "busybox" | "chronic" => {
            let skip = skip_flags(&["-a"]);
            Wrapped::Rest(args[skip..].to_vec(), false)
        }
        "stdbuf" => {
            let skip = skip_flags(&["-i", "-o", "-e"]);
            Wrapped::Rest(args[skip..].to_vec(), false)
        }
        "time" => {
            let skip = skip_flags(&["-f", "-o", "--format", "--output"]);
            Wrapped::Rest(args[skip..].to_vec(), false)
        }
        "timeout" => {
            let skip = skip_flags(&["-s", "-k", "--signal", "--kill-after"]);
            // the duration
            Wrapped::Rest(args.get(skip + 1..).unwrap_or_default().to_vec(), false)
        }
        "flock" => {
            let skip = skip_flags(&["-w", "-E", "--timeout", "--conflict-exit-code"]);
            Wrapped::Rest(args.get(skip + 1..).unwrap_or_default().to_vec(), false)
        }
        "command" => {
            if args
                .iter()
                .take_while(|a| a.text.starts_with('-'))
                .any(|a| a.text.contains('v') || a.text.contains('V'))
            {
                return Some(Wrapped::Lookup);
            }
            let skip = skip_flags(&[]);
            Wrapped::Rest(args[skip..].to_vec(), false)
        }
        _ => return None,
    })
}

struct Analyzer<'a, 'o> {
    opts: &'o AnalyzeOptions<'a>,
    destructive: Vec<String>,
    unanalysable: Vec<String>,
    kinds: Vec<Kind>,
    file_redirects: bool,
    commands: Vec<String>,
}

impl Analyzer<'_, '_> {
    fn destroy(&mut self, reason: impl Into<String>) {
        let reason = reason.into();
        if !self.destructive.contains(&reason) {
            self.destructive.push(reason);
        }
    }

    fn opaque(&mut self, reason: impl Into<String>) {
        let reason = reason.into();
        if !self.unanalysable.contains(&reason) {
            self.unanalysable.push(reason);
        }
    }

    fn script(&mut self, src: &str, depth: usize, in_sub: bool) {
        if depth > MAX_DEPTH {
            self.opaque("commands are nested too deeply to analyse");
            return;
        }
        let lexed = match lex(src) {
            Ok(l) => l,
            Err(e) => {
                self.opaque(format!("cannot parse the command: {e}"));
                return;
            }
        };
        for sub in &lexed.subs {
            self.script(sub, depth + 1, true);
        }
        let mut words: Vec<Word> = Vec::new();
        let mut redirs: Vec<(Redir, Word)> = Vec::new();
        let mut heredocs: Vec<String> = Vec::new();
        let mut pending: Option<Redir> = None;
        let mut pos = 0usize;
        macro_rules! flush {
            () => {{
                let nonempty = !words.is_empty() || !redirs.is_empty();
                self.command(
                    std::mem::take(&mut words),
                    std::mem::take(&mut redirs),
                    std::mem::take(&mut heredocs),
                    pos,
                    depth,
                    in_sub,
                );
                nonempty
            }};
        }
        for tok in lexed.toks {
            match tok {
                Tok::Word(w) => match pending.take() {
                    Some(Redir::HereString) => heredocs.push(w.text),
                    Some(r) => redirs.push((r, w)),
                    None => words.push(w),
                },
                Tok::Redir(r) => pending = Some(r),
                Tok::Heredoc(body) => heredocs.push(body),
                Tok::Op(op) => {
                    let nonempty = flush!();
                    pending = None;
                    match op {
                        Op::Pipe | Op::PipeAmp => pos += 1,
                        Op::LParen | Op::RParen => {}
                        Op::Newline if !nonempty => {}
                        _ => pos = 0,
                    }
                }
            }
        }
        flush!();
    }

    fn command(
        &mut self,
        words: Vec<Word>,
        redirs: Vec<(Redir, Word)>,
        heredocs: Vec<String>,
        pos: usize,
        depth: usize,
        in_sub: bool,
    ) {
        for (kind, target) in &redirs {
            match kind {
                Redir::Truncate | Redir::Append => {
                    self.file_redirects = true;
                    if *kind == Redir::Truncate {
                        self.truncating(target);
                    }
                }
                _ => {}
            }
        }
        if !words.is_empty() {
            self.simple(words, pos, &heredocs, depth, in_sub);
        }
    }

    fn truncating(&mut self, target: &Word) {
        if target.expands {
            self.opaque("a redirect target is built from an expansion");
            return;
        }
        if target.text.starts_with("/dev/") {
            return;
        }
        let path = self.opts.cwd.join(&target.text);
        if self.opts.resolver.is_file(&path) {
            self.destroy(format!(
                "truncating redirect to the existing file {}",
                target.text
            ));
        }
    }

    fn simple(
        &mut self,
        words: Vec<Word>,
        pos: usize,
        heredocs: &[String],
        depth: usize,
        in_sub: bool,
    ) {
        if depth > MAX_DEPTH {
            self.opaque("commands are nested too deeply to analyse");
            return;
        }
        let mut words = words;
        let mut env_prefix = false;
        let (name, args) = loop {
            while words
                .first()
                .is_some_and(|w| !w.quoted && RESERVED.contains(&w.text.as_str()))
            {
                words.remove(0);
            }
            while words.first().is_some_and(is_assignment) {
                env_prefix = true;
                words.remove(0);
            }
            let Some(prog) = words.first() else {
                return;
            };
            if prog.expands || prog.text.contains(['$', '`']) {
                self.opaque("the command name is built from an expansion");
                self.kinds.push(Kind::Other);
                return;
            }
            let name = basename(&prog.text).to_string();
            match unwrap(&name, &words[1..]) {
                Some(Wrapped::Rest(rest, env)) => {
                    env_prefix |= env;
                    words = rest;
                }
                Some(Wrapped::Opaque(reason)) => {
                    self.opaque(reason);
                    self.kinds.push(Kind::Other);
                    return;
                }
                Some(Wrapped::Lookup) => return,
                None => break (name, words[1..].to_vec()),
            }
        };
        let texts: Vec<&str> = args.iter().map(|a| a.text.as_str()).collect();
        let mut kind = if COMPANIONS.contains(&name.as_str()) {
            Kind::Companion
        } else {
            Kind::Other
        };
        let mut normalised = format!("{name} {}", texts.join(" "));
        let mut recursed = false;

        match name.as_str() {
            n if SHELLS.contains(&n) => recursed = self.shell(&args, pos, heredocs, depth),
            "eval" => self.opaque("eval runs text that is built at run time"),
            "xargs" => recursed = self.xargs(&args, depth),
            "find" => self.find(&args, depth),
            "rm" => {
                self.unquoted_expansions("rm", &args);
                if flags(
                    &args,
                    &['r', 'R', 'f'],
                    &["recursive", "force", "no-preserve-root"],
                ) {
                    self.destroy("recursive or forced removal (rm -r, rm -f)");
                }
            }
            "chmod" | "chown" | "chgrp" => {
                self.unquoted_expansions(&name, &args);
                if flags(&args, &['R'], &["recursive"]) {
                    self.destroy(format!("recursive {name} (-R)"));
                }
            }
            "tee" => {
                if !flags(&args, &['a'], &["append"]) {
                    for a in args.iter().filter(|a| !a.text.starts_with('-')) {
                        if !a.expands && self.opts.resolver.is_file(&self.opts.cwd.join(&a.text)) {
                            self.destroy(format!("tee truncates the existing file {}", a.text));
                        }
                    }
                }
                self.file_redirects = true;
            }
            "git" => {
                let g = self.git(&args, env_prefix);
                kind = g.0;
                normalised = g.1;
            }
            _ => {}
        }
        let _ = in_sub;
        if !recursed {
            let shown = normalised.trim_end().to_string();
            if !self.commands.contains(&shown) {
                self.commands.push(shown);
            }
        }
        let lowered = normalised.trim_end().to_lowercase();
        for (pattern, reason) in self.opts.patterns {
            if crate::glob::matches(
                &pattern.to_lowercase(),
                &lowered,
                crate::glob::GlobMode::Command,
            ) {
                let r = reason.clone();
                self.destroy(r);
            }
        }
        if env_prefix && kind != Kind::Other {
            kind = Kind::Other;
        }
        self.kinds.push(kind);
    }

    /// An unquoted expansion among the arguments of a sensitive program could hide a flag.
    fn unquoted_expansions(&mut self, program: &str, args: &[Word]) {
        if args.iter().any(|a| a.expands) {
            self.opaque(format!(
                "an argument of {program} is an unquoted expansion that could hide a flag"
            ));
        }
    }

    fn shell(&mut self, args: &[Word], pos: usize, heredocs: &[String], depth: usize) -> bool {
        let mut i = 0;
        let mut command_flag = false;
        let mut stdin_flag = false;
        while let Some(a) = args.get(i) {
            let t = a.text.as_str();
            if t == "--" {
                i += 1;
                break;
            }
            if !(t.starts_with('-') || t.starts_with('+')) || t.len() < 2 {
                break;
            }
            i += 1;
            if matches!(t, "-o" | "+o" | "-O" | "+O") {
                i += 1;
            } else if t.starts_with('-') && !t.starts_with("--") {
                command_flag |= t.contains('c');
                stdin_flag |= t.contains('s');
            }
        }
        let rest = args.get(i..).unwrap_or_default();
        if command_flag {
            match rest.first() {
                None => self.opaque("a shell is run with -c and no script"),
                Some(s) if s.expands => {
                    self.opaque("the script text of a shell -c is built from an expansion");
                }
                Some(s) => {
                    let text = s.text.clone();
                    self.script(&text, depth + 1, false);
                    return true;
                }
            }
            return false;
        }
        if rest.is_empty() || stdin_flag {
            if !heredocs.is_empty() {
                for body in heredocs {
                    self.script(body, depth + 1, false);
                }
                return true;
            } else if pos > 0 {
                self.opaque("the command pipes into a shell: the script is not visible");
            }
        }
        false
    }

    fn xargs(&mut self, args: &[Word], depth: usize) -> bool {
        let mut i = 0;
        while let Some(a) = args.get(i) {
            let t = a.text.as_str();
            if t == "--" {
                i += 1;
                break;
            }
            if !t.starts_with('-') || t.len() < 2 {
                break;
            }
            i += 1;
            let takes_value = matches!(t, "-I" | "-n" | "-P" | "-L" | "-d" | "-E" | "-s" | "-a")
                || matches!(
                    t,
                    "--max-args"
                        | "--max-procs"
                        | "--max-lines"
                        | "--delimiter"
                        | "--arg-file"
                        | "--eof"
                        | "--max-chars"
                );
            if takes_value {
                i += 1;
            }
        }
        let rest = args.get(i..).unwrap_or_default().to_vec();
        if !rest.is_empty() {
            self.simple(rest, 0, &[], depth + 1, true);
            return true;
        }
        false
    }

    fn find(&mut self, args: &[Word], depth: usize) {
        let mut i = 0;
        while i < args.len() {
            match args[i].text.as_str() {
                "-delete" => self.destroy("find -delete"),
                "-exec" | "-execdir" | "-ok" | "-okdir" => {
                    let start = i + 1;
                    let end = args[start..]
                        .iter()
                        .position(|a| a.text == ";" || a.text == "+")
                        .map(|p| start + p);
                    match end {
                        Some(end) => {
                            let inner = args[start..end].to_vec();
                            if !inner.is_empty() {
                                self.simple(inner, 0, &[], depth + 1, true);
                            }
                            i = end;
                        }
                        None => {
                            self.opaque("find -exec without a terminator");
                            return;
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }

    /// Returns the kind of this git command and its normalised text (global options removed).
    fn git(&mut self, args: &[Word], env_prefix: bool) -> (Kind, String) {
        let mut i = 0;
        let mut overrides = env_prefix;
        while let Some(a) = args.get(i) {
            let t = a.text.as_str();
            if !t.starts_with('-') {
                break;
            }
            i += 1;
            match t {
                "-C" | "--git-dir" | "--work-tree" | "--namespace" | "--super-prefix" => i += 1,
                "-c" | "--exec-path" => {
                    overrides = true;
                    if t == "-c" {
                        i += 1;
                    }
                }
                _ if t.starts_with("--exec-path") || t.starts_with("--config-env") => {
                    overrides = true
                }
                _ => {}
            }
        }
        let Some(sub) = args.get(i) else {
            return (Kind::Other, "git".into());
        };
        if sub.expands {
            self.opaque("the git subcommand is built from an expansion");
            return (Kind::Other, "git".into());
        }
        let sub_name = sub.text.as_str();
        let sub_args = &args[i + 1..];
        let texts: Vec<&str> = sub_args.iter().map(|a| a.text.as_str()).collect();
        let has = |f: &str| texts.contains(&f);
        let short = |c: char| {
            texts
                .iter()
                .take_while(|t| **t != "--")
                .any(|t| t.starts_with('-') && !t.starts_with("--") && t.contains(c))
        };
        if matches!(
            sub_name,
            "reset" | "clean" | "checkout" | "restore" | "push" | "branch" | "stash"
        ) {
            self.unquoted_expansions(&format!("git {sub_name}"), sub_args);
        }
        match sub_name {
            "reset" if has("--hard") => self.destroy("git reset --hard discards work"),
            "clean" if !(has("-n") || has("--dry-run")) => {
                self.destroy("git clean deletes untracked files")
            }
            "checkout" if has("--") || has("-f") || has("--force") || has(".") => {
                self.destroy("git checkout -- <paths> discards changes");
            }
            "restore" if !has("--staged") && !short('S') || has("--worktree") || short('W') => {
                self.destroy("git restore discards changes");
            }
            "push"
                if has("--force")
                    || has("-f")
                    || short('f') && !texts.iter().any(|t| t.starts_with("--"))
                    || texts.iter().any(|t| {
                        t.starts_with("--force-with-lease")
                            || t.starts_with("--force-if-includes")
                            || t.starts_with('+')
                            || *t == "--delete"
                            || *t == "--mirror"
                            || *t == "--prune"
                    })
                    || short('d') =>
            {
                self.destroy("git push rewrites or deletes remote history");
            }
            "branch" if short('D') || (has("--delete") && (has("--force") || short('f'))) => {
                self.destroy("git branch -D deletes a branch");
            }
            "stash" if matches!(texts.first(), Some(&"drop" | &"clear")) => {
                self.destroy("git stash drop/clear discards stashed work");
            }
            "filter-branch" => self.destroy("git filter-branch rewrites history"),
            "reflog" if matches!(texts.first(), Some(&"expire" | &"delete")) => {
                self.destroy("git reflog expire/delete discards recovery points");
            }
            _ => {}
        }
        let kind = if overrides {
            Kind::Other
        } else if GIT_WRITE.contains(&sub_name) {
            Kind::GitWrite
        } else if GIT_READ.contains(&sub_name) {
            Kind::GitRead
        } else {
            Kind::Other
        };
        (kind, format!("git {sub_name} {}", texts.join(" ")))
    }
}

/// Whether any flag cluster (`-rf`, `-R`) contains one of `shorts`, or any `--long` flag is in
/// `longs`. Stops at `--`.
fn flags(args: &[Word], shorts: &[char], longs: &[&str]) -> bool {
    for a in args {
        let t = a.text.as_str();
        if t == "--" {
            break;
        }
        if let Some(long) = t.strip_prefix("--") {
            if longs.contains(&long.split('=').next().unwrap_or(long)) {
                return true;
            }
        } else if let Some(cluster) = t.strip_prefix('-')
            && !cluster.is_empty()
            && cluster.chars().any(|c| shorts.contains(&c))
        {
            return true;
        }
    }
    false
}

/// Analyses `command` (the text of a shell command line).
pub fn analyze(command: &str, opts: &AnalyzeOptions<'_>) -> Analysis {
    let mut a = Analyzer {
        opts,
        destructive: Vec::new(),
        unanalysable: Vec::new(),
        kinds: Vec::new(),
        file_redirects: false,
        commands: Vec::new(),
    };
    a.script(command, 0, false);
    let writers = a.kinds.iter().filter(|k| **k == Kind::GitWrite).count();
    let only_git = a
        .kinds
        .iter()
        .all(|k| matches!(k, Kind::GitWrite | Kind::GitRead | Kind::Companion));
    let git_writable = writers > 0 && only_git && !a.file_redirects && a.unanalysable.is_empty();
    Analysis {
        git_writable,
        mixed_git_write: writers > 0 && !git_writable,
        commands: a.commands,
        destructive: a.destructive,
        unanalysable: a.unanalysable,
    }
}

/// The words of a command line that may name a place, for deciding which folders a tool call
/// refers to (see [`path_words`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PathWords {
    /// Every literal word (quotes and escapes resolved; command substitutions, `sh -c` scripts
    /// and redirect targets included; words that contain an unquoted expansion left out), with
    /// the value of `--flag=VALUE` and `NAME=VALUE` taken out as a word of its own. Whether a
    /// word is a path is for the caller to judge.
    pub words: Vec<String>,
    /// The target of a `cd <target>` that is the first command of the line (followed by `&&`,
    /// `;` or a newline, or ending the line).
    pub leading_cd: Option<String>,
    /// The line cannot be read with confidence (it does not lex, or is nested too deeply).
    pub opaque: bool,
}

/// Lexes `command` with the analyser's own lexer and returns the words that may name a place.
pub fn path_words(command: &str) -> PathWords {
    let mut out = PathWords::default();
    collect_words(command, 0, true, &mut out);
    out
}

fn collect_words(src: &str, depth: usize, top: bool, out: &mut PathWords) {
    if depth > MAX_DEPTH {
        out.opaque = true;
        return;
    }
    let lexed = match lex(src) {
        Ok(l) => l,
        Err(_) => {
            out.opaque = true;
            return;
        }
    };
    for sub in &lexed.subs {
        collect_words(sub, depth + 1, false, out);
    }
    if top {
        let mut it = lexed.toks.iter();
        if let (Some(Tok::Word(a)), Some(Tok::Word(b))) = (it.next(), it.next())
            && a.text == "cd"
            && !a.expands
            && !b.expands
            && matches!(
                it.next(),
                None | Some(Tok::Op(Op::And | Op::Semi | Op::Newline))
            )
        {
            out.leading_cd = Some(b.text.clone());
        }
    }
    let mut prev_dash_c = false;
    for tok in &lexed.toks {
        let Tok::Word(w) = tok else {
            prev_dash_c = false;
            continue;
        };
        if prev_dash_c {
            collect_words(&w.text, depth + 1, false, out);
        }
        prev_dash_c = matches!(w.text.as_str(), "-c" | "-lc" | "-ic" | "-ec");
        if w.expands || w.text.is_empty() {
            continue;
        }
        out.words.push(w.text.clone());
        if let Some((name, value)) = w.text.split_once('=')
            && !value.is_empty()
            && (name.starts_with('-') || is_assignment(w))
        {
            out.words.push(value.to_string());
        }
    }
}
