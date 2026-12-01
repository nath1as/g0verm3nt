//! Every motion, with and without counts, on multi-line fixtures (empty lines, punctuation,
//! wide characters, buffer ends), run against the editable prompt buffer and the read-only
//! transcript adapter alike.

mod common;

use common::vimtest::*;
use golem::input::InputBuf;
use golem::vim::{Lines, RowGrid};

/// (name, fixture text, start (row, col), keys, expected (row, col))
type Case = (
    &'static str,
    &'static str,
    (usize, usize),
    &'static str,
    (usize, usize),
);

const TEXT: &str = "foo bar.baz  qux\n\n  indented line\nlast";

fn check<B: MakeBuf>(label: &str, cases: &[Case]) {
    for (name, text, start, keys, want) in cases {
        let mut s = Sess::<B>::new(text, *start);
        s.keys(keys);
        assert_eq!(s.cur(), *want, "{label}: {name} ({keys:?} from {start:?})");
        assert_eq!(
            s.text(),
            *text,
            "{label}: {name}: motions never change the text"
        );
    }
}

fn all(cases: &[Case]) {
    check::<InputBuf>("prompt", cases);
    check::<Lines>("lines", cases);
    check::<RowGrid>("transcript", cases);
}

#[test]
fn characters_and_lines() {
    all(&[
        ("l", TEXT, (0, 0), "l", (0, 1)),
        ("3l", TEXT, (0, 0), "3l", (0, 3)),
        ("l clamps at the last char", TEXT, (0, 14), "9l", (0, 15)),
        ("l at the end stays", TEXT, (0, 15), "l", (0, 15)),
        ("h", TEXT, (0, 3), "h", (0, 2)),
        ("5h clamps", TEXT, (0, 3), "5h", (0, 0)),
        ("h at col 0 stays", TEXT, (0, 0), "h", (0, 0)),
        ("space is l", TEXT, (0, 0), " ", (0, 1)),
        ("backspace is h", TEXT, (0, 2), "<BS>", (0, 1)),
        ("j keeps the column", TEXT, (0, 4), "j", (1, 0)),
        ("j onto a longer line", TEXT, (1, 0), "j", (2, 0)),
        ("2j", TEXT, (0, 4), "2j", (2, 4)),
        (
            "j remembers the wanted column across an empty line",
            TEXT,
            (0, 10),
            "jj",
            (2, 10),
        ),
        ("9j clamps to the last line", TEXT, (0, 0), "9j", (3, 0)),
        ("j on the last line fails", TEXT, (3, 2), "j", (3, 2)),
        ("k", TEXT, (2, 4), "k", (1, 0)),
        ("k at the first line fails", TEXT, (0, 4), "k", (0, 4)),
        ("down arrow", TEXT, (0, 0), "<Down>", (1, 0)),
        ("right arrow", TEXT, (0, 0), "<Right>", (0, 1)),
        ("0", TEXT, (2, 8), "0", (2, 0)),
        ("^", TEXT, (2, 8), "^", (2, 2)),
        ("^ on an empty line", TEXT, (1, 0), "^", (1, 0)),
        ("$", TEXT, (0, 0), "$", (0, 15)),
        ("2$ goes to the next line's end", TEXT, (0, 0), "2$", (1, 0)),
        ("3$", TEXT, (0, 0), "3$", (2, 14)),
        ("$ too far fails", TEXT, (3, 0), "2$", (3, 0)),
        ("$ then j keeps the end", TEXT, (0, 0), "$jj", (2, 14)),
        ("g_", TEXT, (2, 0), "g_", (2, 14)),
        ("g_ on a short line", "ab  ", (0, 0), "g_", (0, 1)),
        ("gg", TEXT, (3, 2), "gg", (0, 0)),
        (
            "gg goes to the first non-blank",
            "  x\ny",
            (1, 0),
            "gg",
            (0, 2),
        ),
        ("G", TEXT, (0, 5), "G", (3, 0)),
        ("3G", TEXT, (0, 5), "3G", (2, 2)),
        ("3gg", TEXT, (3, 0), "3gg", (2, 2)),
        ("G with a big count clamps", TEXT, (0, 0), "99G", (3, 0)),
        ("+", TEXT, (0, 5), "+", (1, 0)),
        ("+ lands on the first non-blank", TEXT, (1, 0), "+", (2, 2)),
        ("<CR> is +", TEXT, (1, 0), "<CR>", (2, 2)),
        ("-", TEXT, (3, 3), "-", (2, 2)),
        ("2-", TEXT, (3, 3), "2-", (1, 0)),
        ("_", TEXT, (2, 9), "_", (2, 2)),
        ("2_", TEXT, (0, 9), "2_", (1, 0)),
        ("|", TEXT, (0, 9), "5|", (0, 4)),
        (
            "wide chars: l moves by character",
            "a日本b",
            (0, 0),
            "ll",
            (0, 2),
        ),
        (
            "wide chars: j keeps the display column",
            "ab日c\nxyz12",
            (0, 3),
            "j",
            (1, 3),
        ),
        (
            "wide chars: j lands inside a wide char",
            "x日y\nabcd",
            (1, 2),
            "k",
            (0, 1),
        ),
        (
            "50% is the middle line",
            "1\n2\n3\n4",
            (0, 0),
            "50%",
            (1, 0),
        ),
        (
            "100% is the last line",
            "1\n2\n3\n4",
            (0, 0),
            "100%",
            (3, 0),
        ),
    ]);
}

#[test]
fn words_forward_and_back() {
    all(&[
        ("w", TEXT, (0, 0), "w", (0, 4)),
        ("w onto punctuation", TEXT, (0, 4), "w", (0, 7)),
        ("w over punctuation then word", TEXT, (0, 7), "w", (0, 8)),
        ("3w", TEXT, (0, 0), "3w", (0, 8)),
        ("w skips spaces", TEXT, (0, 11), "w", (0, 13)),
        ("w stops on an empty line", TEXT, (0, 13), "w", (1, 0)),
        ("w from an empty line", TEXT, (1, 0), "w", (2, 2)),
        ("w crosses lines", TEXT, (2, 2), "2w", (3, 0)),
        (
            "w at the last word moves to the end",
            TEXT,
            (3, 0),
            "w",
            (3, 3),
        ),
        ("w at the very end fails", TEXT, (3, 3), "w", (3, 3)),
        ("W", TEXT, (0, 4), "W", (0, 13)),
        ("2W", TEXT, (0, 0), "2W", (0, 13)),
        ("b", TEXT, (0, 8), "b", (0, 7)),
        ("b over punctuation", TEXT, (0, 7), "b", (0, 4)),
        ("2b", TEXT, (0, 8), "2b", (0, 4)),
        (
            "b to the previous line stops on an empty line",
            TEXT,
            (2, 2),
            "b",
            (1, 0),
        ),
        ("b from an empty line", TEXT, (1, 0), "b", (0, 13)),
        ("b at the start fails", TEXT, (0, 0), "b", (0, 0)),
        ("B", TEXT, (0, 13), "B", (0, 4)),
        ("B back to line start", TEXT, (0, 5), "B", (0, 4)),
        ("e", TEXT, (0, 0), "e", (0, 2)),
        (
            "e at the end of a word goes to the next",
            TEXT,
            (0, 2),
            "e",
            (0, 6),
        ),
        ("e onto punctuation", TEXT, (0, 6), "e", (0, 7)),
        ("3e", TEXT, (0, 0), "3e", (0, 7)),
        ("e skips an empty line", TEXT, (0, 15), "e", (2, 9)),
        ("E", TEXT, (0, 0), "E", (0, 2)),
        ("E over punctuation", TEXT, (0, 3), "E", (0, 10)),
        ("ge", TEXT, (0, 4), "ge", (0, 2)),
        ("ge from inside a word", TEXT, (0, 5), "ge", (0, 2)),
        ("2ge", TEXT, (0, 8), "2ge", (0, 6)),
        ("ge stops on an empty line", TEXT, (2, 2), "ge", (1, 0)),
        ("gE", TEXT, (0, 13), "gE", (0, 10)),
        ("w with wide chars", "日本 語b", (0, 0), "w", (0, 3)),
        ("w between scripts", "日本ab", (0, 0), "w", (0, 2)),
        ("w underscore is a word char", "a_b c", (0, 0), "w", (0, 4)),
        ("w on punctuation runs", "a-->b", (0, 0), "w", (0, 1)),
        ("w tab is blank", "a\tb", (0, 0), "w", (0, 2)),
    ]);
}

#[test]
fn find_on_the_line() {
    all(&[
        ("fa", TEXT, (0, 0), "fa", (0, 5)),
        ("2fa", TEXT, (0, 0), "2fa", (0, 9)),
        ("fZ fails", TEXT, (0, 0), "fZ", (0, 0)),
        ("3fa too few", TEXT, (0, 0), "3fa", (0, 0)),
        ("ta", TEXT, (0, 0), "ta", (0, 4)),
        ("Fo", TEXT, (0, 8), "Fo", (0, 2)),
        ("To", TEXT, (0, 8), "To", (0, 3)),
        ("; repeats f", TEXT, (0, 0), "fa;", (0, 9)),
        (", reverses f", TEXT, (0, 0), "fa;,", (0, 5)),
        ("; after t is not stuck", TEXT, (0, 0), "ta;", (0, 8)),
        ("; after T is not stuck", TEXT, (0, 12), "Ta;", (0, 6)),
        (
            "2; with too few matches fails",
            TEXT,
            (0, 0),
            "fa2;",
            (0, 5),
        ),
        (", after t", TEXT, (0, 0), "ta;,", (0, 6)),
        ("f does not cross lines", TEXT, (0, 0), "fi", (0, 0)),
        ("f on a wide char", "a日b日c", (0, 0), "2f日", (0, 3)),
    ]);
}

#[test]
fn paragraphs_and_brackets() {
    const P: &str = "a\nb\n\nc\n\n\nd";
    all(&[
        ("} goes to the next empty line", P, (0, 0), "}", (2, 0)),
        ("2}", P, (0, 0), "2}", (4, 0)),
        (
            "} from an empty line skips the blanks",
            P,
            (4, 0),
            "}",
            (6, 0),
        ),
        ("} at the end goes to the last char", P, (6, 0), "}", (6, 0)),
        (
            "} to the last line lands on its last char",
            "a\n\nbcd",
            (0, 0),
            "2}",
            (2, 2),
        ),
        ("{", P, (3, 0), "{", (2, 0)),
        ("{ from inside the first paragraph", P, (1, 0), "{", (0, 0)),
        ("2{", P, (6, 0), "2{", (2, 0)),
        ("% on (", "x(a[b]c)y", (0, 1), "%", (0, 7)),
        ("% on )", "x(a[b]c)y", (0, 7), "%", (0, 1)),
        (
            "% finds the first bracket after the cursor",
            "x(a)y",
            (0, 0),
            "%",
            (0, 3),
        ),
        ("% on [", "x(a[b]c)y", (0, 3), "%", (0, 5)),
        ("% across lines", "{\n  a\n}", (0, 0), "%", (2, 0)),
        ("% back across lines", "{\n  a\n}", (2, 0), "%", (0, 0)),
        ("% nests", "((a)(b))", (0, 0), "%", (0, 7)),
        ("% without a bracket stays", "abc", (0, 0), "%", (0, 0)),
        ("% unbalanced stays", "(a", (0, 0), "%", (0, 0)),
        ("% on {}", "a{b}", (0, 1), "%", (0, 3)),
    ]);
}

#[test]
fn marks_and_jumps() {
    all(&[
        (
            "`a returns to the exact spot",
            TEXT,
            (0, 5),
            "majj`a",
            (0, 5),
        ),
        (
            "'a returns to the first non-blank",
            TEXT,
            (2, 8),
            "mak'a",
            (2, 2),
        ),
        ("`` jumps back", TEXT, (0, 5), "Ggg``", (3, 0)),
        ("'' jumps back to the line", TEXT, (2, 8), "ggG''", (0, 0)),
        ("ctrl-o after G", TEXT, (1, 0), "G<C-o>", (1, 0)),
        ("ctrl-o twice", TEXT, (0, 3), "G3G<C-o><C-o>", (0, 3)),
        (
            "tab (ctrl-i) goes forward again",
            TEXT,
            (0, 3),
            "GG<C-o><Tab>",
            (3, 0),
        ),
        ("an unset mark does nothing", TEXT, (0, 3), "`z", (0, 3)),
    ]);
}

#[test]
fn screen_motions_use_the_view() {
    let text: String = (0..40)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    for label in ["prompt", "transcript"] {
        let run = |keys: &str, top: usize, start: usize| -> (usize, usize) {
            macro_rules! go {
                ($t:ty) => {{
                    let mut s = Sess::<$t>::new(&text, (start, 0));
                    s.ctx.view_top = top;
                    s.ctx.view_height = 10;
                    s.keys(keys);
                    s.cur()
                }};
            }
            if label == "prompt" {
                go!(InputBuf)
            } else {
                go!(RowGrid)
            }
        };
        assert_eq!(run("H", 10, 15), (13, 0), "{label}: H keeps the scrolloff");
        assert_eq!(run("H", 0, 5), (0, 0), "{label}: H at the buffer top");
        assert_eq!(run("3H", 10, 15), (13, 0), "{label}: 3H");
        assert_eq!(run("5H", 10, 15), (14, 0), "{label}: 5H");
        assert_eq!(run("M", 10, 12), (14, 0), "{label}: M");
        assert_eq!(run("L", 10, 12), (16, 0), "{label}: L keeps the scrolloff");
        assert_eq!(run("L", 30, 31), (39, 0), "{label}: L at the buffer end");
        assert_eq!(
            run("2L", 10, 12),
            (16, 0),
            "{label}: 2L within the scrolloff"
        );
    }
}
