//! A small glob matcher for rules.
//!
//! Path mode: `*` and `?` stop at `/`, `**` crosses it, `**/` matches zero or more directories.
//! Command mode: `*` and `?` match anything (commands contain spaces and slashes).
//! `\x` matches the literal `x`; there are no character classes (`[` is literal).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobMode {
    Path,
    Command,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tok {
    Lit(u8),
    One,
    Star,
    DStar,
    DSlash,
}

fn tokens(pattern: &str, mode: GlobMode) -> Vec<Tok> {
    let p = pattern.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < p.len() {
        match p[i] {
            b'\\' if i + 1 < p.len() => {
                out.push(Tok::Lit(p[i + 1]));
                i += 2;
            }
            b'?' => {
                out.push(Tok::One);
                i += 1;
            }
            b'*' => {
                let mut n = 0;
                while i + n < p.len() && p[i + n] == b'*' {
                    n += 1;
                }
                i += n;
                if n >= 2 && mode == GlobMode::Path {
                    if p.get(i) == Some(&b'/') {
                        i += 1;
                        out.push(Tok::DSlash);
                    } else {
                        out.push(Tok::DStar);
                    }
                } else if mode == GlobMode::Command {
                    out.push(Tok::DStar);
                } else {
                    out.push(Tok::Star);
                }
            }
            c => {
                out.push(Tok::Lit(c));
                i += 1;
            }
        }
    }
    out
}

/// Whether `text` matches `pattern` entirely.
pub fn matches(pattern: &str, text: &str, mode: GlobMode) -> bool {
    let toks = tokens(pattern, mode);
    let t = text.as_bytes();
    let n = t.len();
    let slash_stops = mode == GlobMode::Path;
    // next[j]: toks[i+1..] matches t[j..]
    let mut next = vec![false; n + 1];
    next[n] = true;
    for tok in toks.iter().rev() {
        let mut cur = vec![false; n + 1];
        let mut acc = false;
        for j in (0..=n).rev() {
            cur[j] = match tok {
                Tok::Lit(c) => j < n && t[j] == *c && next[j + 1],
                Tok::One => j < n && !(slash_stops && t[j] == b'/') && next[j + 1],
                Tok::Star => next[j] || (j < n && t[j] != b'/' && cur[j + 1]),
                Tok::DStar => next[j] || (j < n && cur[j + 1]),
                Tok::DSlash => next[j] || acc,
            };
            if *tok == Tok::DSlash && j >= 1 && t[j - 1] == b'/' && next[j] {
                acc = true;
            }
        }
        next = cur;
    }
    next[0]
}

/// How specific a pattern is: its literal bytes, doubled, plus one when it has no wildcard.
pub fn specificity(pattern: &str, mode: GlobMode) -> usize {
    let toks = tokens(pattern, mode);
    let lits = toks.iter().filter(|t| matches!(t, Tok::Lit(_))).count();
    lits * 2 + usize::from(lits == toks.len())
}

/// Escapes glob metacharacters so `text` matches only itself.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '*' | '?' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use GlobMode::{Command, Path};

    #[test]
    fn path_globs() {
        assert!(matches("**/*.lock", "a/b/Cargo.lock", Path));
        assert!(matches("**/*.lock", "Cargo.lock", Path));
        assert!(matches("**/*.lock", "/home/x/Cargo.lock", Path));
        assert!(!matches("*.lock", "a/Cargo.lock", Path));
        assert!(matches("src/**", "src/a/b.rs", Path));
        assert!(matches("src/*", "src/a.rs", Path));
        assert!(!matches("src/*", "src/a/b.rs", Path));
        assert!(matches("a?c", "abc", Path));
        assert!(!matches("a?c", "a/c", Path));
        assert!(matches("/x/**/y", "/x/y", Path));
        assert!(matches("/x/**/y", "/x/a/b/y", Path));
        assert!(!matches("/x/**/y", "/x/ay", Path));
        assert!(!matches("a", "ab", Path));
        assert!(matches("", "", Path));
    }

    #[test]
    fn command_globs() {
        assert!(matches(
            "cargo publish*",
            "cargo publish --dry-run",
            Command
        ));
        assert!(matches("git push *", "git push origin main", Command));
        assert!(!matches("git push *", "git pull origin", Command));
        assert!(matches("*", "anything at all / here", Command));
        assert!(matches("a*b*c", "a--b--c", Command));
        assert!(!matches("cargo test", "cargo test --release", Command));
    }

    #[test]
    fn escaping_makes_text_literal() {
        let cmd = "echo *.txt ? \\n";
        assert!(matches(&escape(cmd), cmd, Command));
        assert!(!matches(&escape(cmd), "echo a.txt ? \\n", Command));
    }

    #[test]
    fn specificity_orders_literals() {
        assert!(specificity("cargo publish*", Command) > specificity("cargo*", Command));
        assert!(specificity("cargo test", Command) > specificity("cargo test*", Command));
        assert!(specificity("*", Command) == 0);
    }
}
