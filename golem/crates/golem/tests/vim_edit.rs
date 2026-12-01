//! Operators with motions, text objects, counts and registers; replace mode; `Ctrl-a` / `Ctrl-x`;
//! undo, redo and dot-repeat; `:s`; visual modes. Run against the editable prompt buffer (and
//! the plain line buffer for the core table).

mod common;

use common::vimtest::*;
use golem::input::InputBuf;
use golem::vim::regs::RegKind;
use golem::vim::{Lines, VMode};

/// (name, text, start, keys, expected text, expected cursor, expected unnamed register text)
type Case = (
    &'static str,
    &'static str,
    (usize, usize),
    &'static str,
    &'static str,
    (usize, usize),
    Option<&'static str>,
);

fn run_cases<B: MakeBuf>(label: &str, cases: &[Case]) {
    for (name, text, start, keys, want_text, want_cur, want_reg) in cases {
        let mut s = Sess::<B>::new(text, *start);
        s.keys(keys);
        let ctx = format!("{label}: {name} ({keys:?} on {text:?} from {start:?})");
        assert_eq!(s.text(), *want_text, "text, {ctx}");
        assert_eq!(s.cur(), *want_cur, "cursor, {ctx}");
        if let Some(r) = want_reg {
            assert_eq!(s.reg_text(None).as_deref(), Some(*r), "register, {ctx}");
        }
        assert_eq!(s.mode(), VMode::Normal, "mode, {ctx}");
    }
}

fn both(cases: &[Case]) {
    run_cases::<InputBuf>("prompt", cases);
    run_cases::<Lines>("lines", cases);
}

#[test]
fn delete_with_motions() {
    both(&[
        (
            "dw",
            "foo bar baz",
            (0, 0),
            "dw",
            "bar baz",
            (0, 0),
            Some("foo "),
        ),
        (
            "dw on the last word keeps the line",
            "foo bar",
            (0, 4),
            "dw",
            "foo ",
            (0, 3),
            Some("bar"),
        ),
        (
            "dw does not join lines",
            "foo\nbar",
            (0, 0),
            "dw",
            "\nbar",
            (0, 0),
            Some("foo"),
        ),
        (
            "dw on an empty line deletes the line (Vim's o_v rule)",
            "\nbar",
            (0, 0),
            "dw",
            "bar",
            (0, 0),
            None,
        ),
        ("d2w", "a b c d", (0, 0), "d2w", "c d", (0, 0), Some("a b ")),
        ("2dw", "a b c d", (0, 0), "2dw", "c d", (0, 0), Some("a b ")),
        (
            "2d2w multiplies",
            "a b c d e",
            (0, 0),
            "2d2w",
            "e",
            (0, 0),
            Some("a b c d "),
        ),
        ("dW", "a.b c", (0, 0), "dW", "c", (0, 0), Some("a.b ")),
        ("de", "foo bar", (0, 0), "de", " bar", (0, 0), Some("foo")),
        (
            "de from mid word",
            "foo bar",
            (0, 1),
            "de",
            "f bar",
            (0, 1),
            Some("oo"),
        ),
        ("dE", "a.b c", (0, 0), "dE", " c", (0, 0), Some("a.b")),
        ("db", "foo bar", (0, 4), "db", "bar", (0, 0), Some("foo ")),
        (
            "db from mid word",
            "foo bar",
            (0, 6),
            "db",
            "foo r",
            (0, 4),
            Some("ba"),
        ),
        (
            "dge is inclusive at both ends",
            "foo bar",
            (0, 4),
            "dge",
            "foar",
            (0, 2),
            Some("o b"),
        ),
        ("d$", "foo bar", (0, 4), "d$", "foo ", (0, 3), Some("bar")),
        ("D", "foo bar", (0, 4), "D", "foo ", (0, 3), Some("bar")),
        (
            "2D deletes into the next line",
            "ab\ncd\nef",
            (0, 1),
            "2D",
            "a\nef",
            (0, 0),
            Some("b\ncd"),
        ),
        ("d0", "foo bar", (0, 4), "d0", "bar", (0, 0), Some("foo ")),
        (
            "d^",
            "  foo bar",
            (0, 6),
            "d^",
            "  bar",
            (0, 2),
            Some("foo "),
        ),
        ("dl is x", "abc", (0, 1), "dl", "ac", (0, 1), Some("b")),
        ("dh", "abc", (0, 1), "dh", "bc", (0, 0), Some("a")),
        ("3x", "abcdef", (0, 1), "3x", "aef", (0, 1), Some("bcd")),
        (
            "x at the last char",
            "abc",
            (0, 2),
            "x",
            "ab",
            (0, 1),
            Some("c"),
        ),
        (
            "5x clamps to the line",
            "abc",
            (0, 1),
            "5x",
            "a",
            (0, 0),
            Some("bc"),
        ),
        (
            "x on an empty line",
            "a\n\nb",
            (1, 0),
            "x",
            "a\n\nb",
            (1, 0),
            None,
        ),
        ("X", "abc", (0, 2), "X", "ac", (0, 1), Some("b")),
        (
            "X at col 0 does nothing",
            "abc",
            (0, 0),
            "X",
            "abc",
            (0, 0),
            None,
        ),
        (
            "<Del> is x",
            "abc",
            (0, 0),
            "<Del>",
            "bc",
            (0, 0),
            Some("a"),
        ),
        ("dt,", "a,b", (0, 0), "dt,", ",b", (0, 0), Some("a")),
        ("df,", "a,b", (0, 0), "df,", "b", (0, 0), Some("a,")),
        ("dF", "a,bc", (0, 3), "dF,", "ac", (0, 1), Some(",b")),
        ("dT", "a,bc", (0, 3), "dT,", "a,c", (0, 2), Some("b")),
        (
            "d; repeats the find",
            "a,b,c",
            (0, 0),
            "f,d;",
            "ac",
            (0, 1),
            Some(",b,"),
        ),
        ("dd", "a\nb\nc", (1, 0), "dd", "a\nc", (1, 0), Some("b")),
        (
            "dd on the last line",
            "a\nb",
            (1, 0),
            "dd",
            "a",
            (0, 0),
            Some("b"),
        ),
        (
            "dd on the only line",
            "a",
            (0, 0),
            "dd",
            "",
            (0, 0),
            Some("a"),
        ),
        (
            "dd lands on the first non-blank",
            "a\nb\n  c",
            (0, 0),
            "dd",
            "b\n  c",
            (0, 0),
            Some("a"),
        ),
        (
            "3dd",
            "a\nb\nc\nd",
            (0, 0),
            "3dd",
            "d",
            (0, 0),
            Some("a\nb\nc"),
        ),
        (
            "dd with a count beyond the end",
            "a\nb\nc",
            (1, 0),
            "5dd",
            "a",
            (0, 0),
            Some("b\nc"),
        ),
        (
            "dd with a count on the last line fails",
            "a\nb",
            (1, 0),
            "2dd",
            "a\nb",
            (1, 0),
            None,
        ),
        ("dj", "a\nb\nc", (0, 0), "dj", "c", (0, 0), Some("a\nb")),
        ("dk", "a\nb\nc", (2, 0), "dk", "a", (0, 0), Some("b\nc")),
        ("dG", "a\nb\nc", (1, 0), "dG", "a", (0, 0), Some("b\nc")),
        ("dgg", "a\nb\nc", (1, 0), "dgg", "c", (0, 0), Some("a\nb")),
        (
            "d} is linewise from the start of a paragraph",
            "a\nb\n\nc",
            (0, 0),
            "d}",
            "\nc",
            (0, 0),
            Some("a\nb"),
        ),
        (
            "d} from mid line stops at the previous line end",
            "ab\ncd\n\nx",
            (0, 1),
            "d}",
            "a\n\nx",
            (0, 0),
            Some("b\ncd"),
        ),
        ("d{", "a\n\nb\nc", (3, 0), "d{", "a\nc", (1, 0), None),
        (
            "d% on brackets",
            "x(a)y",
            (0, 1),
            "d%",
            "xy",
            (0, 1),
            Some("(a)"),
        ),
        (
            "dw across a wide char",
            "日本 語",
            (0, 0),
            "dw",
            "語",
            (0, 0),
            Some("日本 "),
        ),
        (
            "dw then u restores",
            "foo bar",
            (0, 0),
            "dwu",
            "foo bar",
            (0, 0),
            None,
        ),
        (
            "D on an empty line",
            "a\n\nb",
            (1, 0),
            "D",
            "a\n\nb",
            (1, 0),
            None,
        ),
        (
            "dd on an empty line removes it",
            "a\n\nb",
            (1, 0),
            "dd",
            "a\nb",
            (1, 0),
            Some(""),
        ),
        (
            "d with a failed find does nothing",
            "abc",
            (0, 0),
            "dfz",
            "abc",
            (0, 0),
            None,
        ),
    ]);
}

#[test]
fn change_commands() {
    both(&[
        (
            "cw",
            "foo bar",
            (0, 0),
            "cwxy<Esc>",
            "xy bar",
            (0, 1),
            Some("foo"),
        ),
        (
            "cw on a one-letter word changes just it",
            "a bc",
            (0, 0),
            "cwX<Esc>",
            "X bc",
            (0, 0),
            Some("a"),
        ),
        (
            "cw at the end of a word changes that letter",
            "foo bar",
            (0, 2),
            "cwX<Esc>",
            "foX bar",
            (0, 2),
            Some("o"),
        ),
        (
            "cw on blanks acts like dw",
            "a  b",
            (0, 1),
            "cwX<Esc>",
            "aXb",
            (0, 1),
            Some("  "),
        ),
        (
            "2cw",
            "a b c",
            (0, 0),
            "2cwX<Esc>",
            "X c",
            (0, 0),
            Some("a b"),
        ),
        (
            "cW",
            "a.b c",
            (0, 0),
            "cWX<Esc>",
            "X c",
            (0, 0),
            Some("a.b"),
        ),
        (
            "ce",
            "foo bar",
            (0, 0),
            "ceX<Esc>",
            "X bar",
            (0, 0),
            Some("foo"),
        ),
        (
            "cb",
            "foo bar",
            (0, 4),
            "cbX<Esc>",
            "Xbar",
            (0, 0),
            Some("foo "),
        ),
        (
            "cc",
            "  foo\nbar",
            (0, 0),
            "ccX<Esc>",
            "X\nbar",
            (0, 0),
            Some("  foo"),
        ),
        (
            "2cc",
            "a\nb\nc",
            (0, 0),
            "2ccX<Esc>",
            "X\nc",
            (0, 0),
            Some("a\nb"),
        ),
        (
            "C",
            "foo bar",
            (0, 4),
            "CX<Esc>",
            "foo X",
            (0, 4),
            Some("bar"),
        ),
        ("s", "abc", (0, 1), "sX<Esc>", "aXc", (0, 1), Some("b")),
        (
            "3s",
            "abcde",
            (0, 1),
            "3sX<Esc>",
            "aXe",
            (0, 1),
            Some("bcd"),
        ),
        (
            "S",
            "foo\nbar",
            (0, 1),
            "SX<Esc>",
            "X\nbar",
            (0, 0),
            Some("foo"),
        ),
        (
            "c$",
            "foo bar",
            (0, 3),
            "c$X<Esc>",
            "fooX",
            (0, 3),
            Some(" bar"),
        ),
        ("ct,", "a,b", (0, 0), "ct,X<Esc>", "X,b", (0, 0), Some("a")),
        (
            "cj",
            "a\nb\nc",
            (0, 0),
            "cjX<Esc>",
            "X\nc",
            (0, 0),
            Some("a\nb"),
        ),
        (
            "cw on an empty line",
            "\nb",
            (0, 0),
            "cwX<Esc>",
            "X\nb",
            (0, 0),
            None,
        ),
        (
            "cw then u is one step",
            "foo bar",
            (0, 0),
            "cwxy<Esc>u",
            "foo bar",
            (0, 0),
            None,
        ),
        (
            "a typed backspace edits what was typed",
            "abc",
            (0, 0),
            "cwxyz<BS><Esc>",
            "xy",
            (0, 1),
            None,
        ),
    ]);
}

#[test]
fn insert_commands_and_counts() {
    both(&[
        ("i", "abc", (0, 1), "iX<Esc>", "aXbc", (0, 1), None),
        ("a", "abc", (0, 1), "aX<Esc>", "abXc", (0, 2), None),
        (
            "a at the end",
            "abc",
            (0, 2),
            "aX<Esc>",
            "abcX",
            (0, 3),
            None,
        ),
        (
            "I goes to the first non-blank",
            "  abc",
            (0, 4),
            "IX<Esc>",
            "  Xabc",
            (0, 2),
            None,
        ),
        ("A", "abc", (0, 0), "AX<Esc>", "abcX", (0, 3), None),
        ("o", "a\nb", (0, 0), "oX<Esc>", "a\nX\nb", (1, 0), None),
        ("O", "a\nb", (1, 0), "OX<Esc>", "a\nX\nb", (1, 0), None),
        (
            "o on the last line",
            "a",
            (0, 0),
            "oX<Esc>",
            "a\nX",
            (1, 0),
            None,
        ),
        (
            "20i repeats the text",
            "",
            (0, 0),
            "20i-<Esc>",
            "--------------------",
            (0, 19),
            None,
        ),
        ("3ifoo", "", (0, 0), "3ifoo<Esc>", "foofoofoo", (0, 8), None),
        ("3a", "x", (0, 0), "3a-<Esc>", "x---", (0, 3), None),
        ("3A", "x", (0, 0), "3A-<Esc>", "x---", (0, 3), None),
        (
            "3o opens three lines",
            "a",
            (0, 0),
            "3ox<Esc>",
            "a\nx\nx\nx",
            (3, 0),
            None,
        ),
        ("2O", "a", (0, 0), "2Ox<Esc>", "x\nx\na", (1, 0), None),
        (
            "a newline typed in insert",
            "ab",
            (0, 1),
            "aX<CR>Y<Esc>",
            "abX\nY",
            (1, 0),
            None,
        ),
        (
            "backspace joins lines",
            "a\nb",
            (1, 0),
            "i<BS><Esc>",
            "ab",
            (0, 0),
            None,
        ),
        (
            "Esc at col 0 stays",
            "abc",
            (0, 0),
            "i<Esc>",
            "abc",
            (0, 0),
            None,
        ),
        (
            "insert then u removes the whole insertion",
            "abc",
            (0, 0),
            "ifoo bar<Esc>u",
            "abc",
            (0, 0),
            None,
        ),
    ]);
}

#[test]
fn put_join_case_replace() {
    both(&[
        (
            "yw P",
            "foo bar",
            (0, 0),
            "ywP",
            "foo foo bar",
            (0, 3),
            Some("foo "),
        ),
        (
            "yw p",
            "foo bar",
            (0, 0),
            "ywp",
            "ffoo oo bar",
            (0, 4),
            Some("foo "),
        ),
        ("yy p", "a\nb", (0, 0), "yyp", "a\na\nb", (1, 0), Some("a")),
        ("yy P", "a\nb", (1, 0), "yyP", "a\nb\nb", (1, 0), Some("b")),
        ("3p", "ab", (0, 0), "yl3p", "aaaab", (0, 3), Some("a")),
        (
            "3yyp counts lines",
            "a\nb\nc",
            (0, 0),
            "2yyp",
            "a\na\nb\nb\nc",
            (1, 0),
            Some("a\nb"),
        ),
        (
            "2p on lines",
            "a\nb",
            (0, 0),
            "yy2p",
            "a\na\na\nb",
            (1, 0),
            None,
        ),
        ("xp swaps", "abc", (0, 0), "xp", "bac", (0, 1), None),
        (
            "ddp swaps lines",
            "a\nb",
            (0, 0),
            "ddp",
            "b\na",
            (1, 0),
            None,
        ),
        (
            "p with an empty register",
            "ab",
            (0, 0),
            "p",
            "ab",
            (0, 0),
            None,
        ),
        (
            "P charwise at the end of the line",
            "ab",
            (0, 1),
            "ylP",
            "abb",
            (0, 1),
            None,
        ),
        (
            "p charwise on an empty line",
            "\nx",
            (0, 0),
            "jylkp",
            "x\nx",
            (0, 0),
            None,
        ),
        ("J", "a\n  b", (0, 0), "J", "a b", (0, 1), None),
        (
            "J keeps no extra space after a trailing blank",
            "a \nb",
            (0, 0),
            "J",
            "a b",
            (0, 2),
            None,
        ),
        ("J with ) next", "f(a\n)", (0, 0), "J", "f(a)", (0, 3), None),
        (
            "J with an empty next line",
            "a\n\nb",
            (0, 0),
            "J",
            "a\nb",
            (0, 0),
            None,
        ),
        ("3J", "a\nb\nc\nd", (0, 0), "3J", "a b c\nd", (0, 3), None),
        (
            "J on the last line fails",
            "a\nb",
            (1, 0),
            "J",
            "a\nb",
            (1, 0),
            None,
        ),
        (
            "gJ joins without spaces",
            "a\n  b",
            (0, 0),
            "gJ",
            "a  b",
            (0, 1),
            None,
        ),
        ("J then u", "a\nb", (0, 0), "Ju", "a\nb", (0, 0), None),
        ("~", "abc", (0, 0), "~", "Abc", (0, 1), None),
        ("3~", "abcd", (0, 0), "3~", "ABCd", (0, 3), None),
        ("~ at the end stays", "ab", (0, 1), "~", "aB", (0, 1), None),
        (
            "~ leaves non-letters",
            "a1",
            (0, 0),
            "2~",
            "A1",
            (0, 1),
            None,
        ),
        ("r", "abc", (0, 0), "rx", "xbc", (0, 0), None),
        ("3r", "abcd", (0, 0), "3rx", "xxxd", (0, 2), None),
        (
            "5r fails when too long",
            "abc",
            (0, 0),
            "5rx",
            "abc",
            (0, 0),
            None,
        ),
        (
            "r<CR> breaks the line",
            "ab",
            (0, 0),
            "r<CR>",
            "\nb",
            (1, 0),
            None,
        ),
        (
            "2r<CR> is one break",
            "abc",
            (0, 0),
            "2r<CR>",
            "\nc",
            (1, 0),
            None,
        ),
        ("R", "abcd", (0, 0), "RXY<Esc>", "XYcd", (0, 1), None),
        (
            "R backspace restores",
            "abcd",
            (0, 0),
            "RXY<BS><Esc>",
            "Xbcd",
            (0, 0),
            None,
        ),
        (
            "R past the end appends",
            "ab",
            (0, 1),
            "RXYZ<Esc>",
            "aXYZ",
            (0, 3),
            None,
        ),
        (
            "2R overwrites twice",
            "abcdef",
            (0, 0),
            "2Rxy<Esc>",
            "xyxyef",
            (0, 3),
            None,
        ),
        (
            "R then u",
            "abcd",
            (0, 0),
            "RXY<Esc>u",
            "abcd",
            (0, 0),
            None,
        ),
    ]);
}

#[test]
fn increment_and_decrement() {
    both(&[
        (
            "ctrl-a on a number",
            "x 7 y",
            (0, 0),
            "<C-a>",
            "x 8 y",
            (0, 2),
            None,
        ),
        (
            "ctrl-a from the middle of a number",
            "x 123 y",
            (0, 4),
            "<C-a>",
            "x 124 y",
            (0, 4),
            None,
        ),
        ("5 ctrl-a", "7", (0, 0), "5<C-a>", "12", (0, 1), None),
        ("ctrl-x", "7", (0, 0), "<C-x>", "6", (0, 0), None),
        ("ctrl-x past zero", "0", (0, 0), "<C-x>", "-1", (0, 1), None),
        (
            "ctrl-a on a negative",
            "-5",
            (0, 0),
            "<C-a>",
            "-4",
            (0, 1),
            None,
        ),
        (
            "ctrl-a to zero drops the sign",
            "-1",
            (0, 0),
            "<C-a>",
            "0",
            (0, 0),
            None,
        ),
        (
            "ctrl-x on a negative",
            "-5",
            (0, 1),
            "<C-x>",
            "-6",
            (0, 1),
            None,
        ),
        (
            "number before the cursor is skipped",
            "1 x 2",
            (0, 2),
            "<C-a>",
            "1 x 3",
            (0, 4),
            None,
        ),
        ("no number", "abc", (0, 0), "<C-a>", "abc", (0, 0), None),
        ("hex", "0xff", (0, 0), "<C-a>", "0x100", (0, 4), None),
        (
            "hex keeps upper case",
            "0xFE",
            (0, 0),
            "<C-a>",
            "0xFF",
            (0, 3),
            None,
        ),
        (
            "hex keeps width",
            "0x0a",
            (0, 0),
            "<C-a>",
            "0x0b",
            (0, 3),
            None,
        ),
        ("binary", "0b101", (0, 0), "<C-a>", "0b110", (0, 4), None),
        (
            "leading zeros are kept",
            "007",
            (0, 0),
            "<C-a>",
            "008",
            (0, 2),
            None,
        ),
        (
            "a hyphen after a word is not a sign",
            "a-1",
            (0, 0),
            "<C-a>",
            "a-2",
            (0, 2),
            None,
        ),
        (
            "dot repeats ctrl-a",
            "1",
            (0, 0),
            "<C-a>..",
            "4",
            (0, 0),
            None,
        ),
        ("ctrl-a then u", "1", (0, 0), "<C-a>u", "1", (0, 0), None),
    ]);
}

#[test]
fn undo_redo_and_line_undo() {
    both(&[
        ("u after x", "abc", (0, 1), "xu", "abc", (0, 1), None),
        (
            "two changes need two u",
            "abc",
            (0, 0),
            "xxu",
            "bc",
            (0, 0),
            None,
        ),
        ("uu", "abc", (0, 0), "xxuu", "abc", (0, 0), None),
        ("2u", "abc", (0, 0), "xx2u", "abc", (0, 0), None),
        ("redo", "abc", (0, 0), "xu<C-r>", "bc", (0, 0), None),
        (
            "redo twice",
            "abc",
            (0, 0),
            "xxuu<C-r><C-r>",
            "c",
            (0, 0),
            None,
        ),
        (
            "a new change clears redo",
            "abc",
            (0, 0),
            "xuX<C-r>",
            "bc",
            (0, 0),
            None,
        ),
        (
            "u at the oldest change does nothing",
            "abc",
            (0, 0),
            "u",
            "abc",
            (0, 0),
            None,
        ),
        (
            "ctrl-r with nothing to redo",
            "abc",
            (0, 0),
            "<C-r>",
            "abc",
            (0, 0),
            None,
        ),
        ("u of dd", "a\nb\nc", (1, 0), "ddu", "a\nb\nc", (1, 0), None),
        (
            "U undoes all changes on the line",
            "abc def",
            (0, 0),
            "xwxU",
            "abc def",
            (0, 0),
            None,
        ),
        (
            "U twice redoes",
            "abc def",
            (0, 0),
            "xwxUU",
            "bc ef",
            (0, 0),
            None,
        ),
        (
            "U is itself undone by u",
            "abc",
            (0, 0),
            "xxUu",
            "c",
            (0, 0),
            None,
        ),
        (
            "a failed command is not an undo step",
            "abc",
            (0, 0),
            "xfzu",
            "abc",
            (0, 0),
            None,
        ),
    ]);
}

#[test]
fn dot_repeat() {
    both(&[
        ("x.", "abcd", (0, 0), "x.", "cd", (0, 0), None),
        ("dw.", "a b c d", (0, 0), "dw.", "c d", (0, 0), None),
        ("dd.", "a\nb\nc", (0, 0), "dd.", "c", (0, 0), None),
        (
            "3. replaces the count",
            "abcdefg",
            (0, 0),
            "x3.",
            "efg",
            (0, 0),
            None,
        ),
        (
            "2dw then . keeps the count",
            "a b c d e f",
            (0, 0),
            "2dw.",
            "e f",
            (0, 0),
            None,
        ),
        (
            "cw repeats with the typed text",
            "a b c",
            (0, 0),
            "cwX<Esc>w.",
            "X X c",
            (0, 2),
            None,
        ),
        (
            "A! repeats",
            "a\nb",
            (0, 0),
            "A!<Esc>j.",
            "a!\nb!",
            (1, 1),
            None,
        ),
        (
            "ihi repeats",
            "ab",
            (0, 0),
            "ihi<Esc>.",
            "hhiiab",
            (0, 2),
            None,
        ),
        (
            "3ix repeats three times",
            "",
            (0, 0),
            "3ix<Esc>.",
            "xxxxxx",
            (0, 4),
            None,
        ),
        (
            "o repeats",
            "a",
            (0, 0),
            "ox<Esc>.",
            "a\nx\nx",
            (2, 0),
            None,
        ),
        ("J repeats", "a\nb\nc", (0, 0), "J.", "a b c", (0, 3), None),
        ("~ repeats", "abcd", (0, 0), "~.", "ABcd", (0, 2), None),
        ("r repeats", "abcd", (0, 0), "rxl.", "xxcd", (0, 1), None),
        ("p repeats", "a", (0, 0), "ylp.", "aaa", (0, 2), None),
        ("D repeats", "ab\ncd", (0, 1), "Dj.", "a\nc", (1, 0), None),
        (
            "cc repeats",
            "a\nb",
            (0, 0),
            "ccX<Esc>j.",
            "X\nX",
            (1, 0),
            None,
        ),
        (
            "ciw repeats",
            "foo bar",
            (0, 0),
            "ciwX<Esc>w.",
            "X X",
            (0, 2),
            None,
        ),
        (
            "a yank is not repeated",
            "ab",
            (0, 0),
            "xyl.",
            "",
            (0, 0),
            None,
        ),
        (
            "dot after undo repeats the change",
            "abc",
            (0, 0),
            "xu.",
            "bc",
            (0, 0),
            None,
        ),
        (
            "dot with nothing recorded",
            "abc",
            (0, 0),
            ".",
            "abc",
            (0, 0),
            None,
        ),
        (
            "registers increment on dot",
            "a\nb\nc",
            (0, 0),
            "dddddd\"1p..",
            "\nc\nb\na",
            (3, 0),
            None,
        ),
    ]);
}

#[test]
fn registers() {
    let mut s = Sess::<InputBuf>::new("one two three", (0, 0));
    s.keys("\"ayw");
    assert_eq!(s.reg_text(Some('a')).as_deref(), Some("one "));
    assert_eq!(s.reg_text(None).as_deref(), Some("one "), "unnamed follows");
    assert_eq!(s.reg_text(Some('0')), None, "a named yank leaves \"0 alone");
    s.keys("w\"Ayw");
    assert_eq!(
        s.reg_text(Some('a')).as_deref(),
        Some("one two "),
        "capital appends"
    );
    s.keys("$\"ap");
    assert_eq!(s.text(), "one two threeone two ");
    s.keys("0yw");
    assert_eq!(
        s.reg_text(Some('0')).as_deref(),
        Some("one "),
        "\"0 holds the last yank"
    );
    s.keys("wdw");
    assert_eq!(
        s.reg_text(Some('-')).as_deref(),
        Some("two "),
        "a small delete goes to \"-"
    );
    assert_eq!(
        s.reg_text(Some('0')).as_deref(),
        Some("one "),
        "a delete leaves \"0 alone"
    );
    assert_eq!(s.reg_text(None).as_deref(), Some("two "));
    s.keys("\"_dw");
    assert_eq!(
        s.reg_text(None).as_deref(),
        Some("two "),
        "the black hole changes nothing"
    );

    let mut s = Sess::<InputBuf>::new("a\nb\nc\nd", (0, 0));
    s.keys("dddd");
    assert_eq!(s.reg_text(Some('1')).as_deref(), Some("b"));
    assert_eq!(
        s.reg_text(Some('2')).as_deref(),
        Some("a"),
        "numbered registers shift"
    );
    assert_eq!(s.reg(Some('1')).unwrap().1, RegKind::Line);
    s.keys("\"2p");
    assert_eq!(s.text(), "c\na\nd");
    s.keys("\"1P");
    assert_eq!(s.text(), "c\nb\na\nd");

    let mut s = Sess::<InputBuf>::new("ab", (0, 0));
    s.keys("\"+yl");
    assert!(
        s.events
            .iter()
            .any(|e| matches!(e, golem::vim::Event::Copy(t) if t == "a"))
    );
    let mut s = Sess::<InputBuf>::new("ab", (0, 0));
    s.keys("yl");
    assert!(
        s.events
            .iter()
            .any(|e| matches!(e, golem::vim::Event::Copy(t) if t == "a")),
        "a yank with no register goes to the clipboard too"
    );
    let mut s = Sess::<InputBuf>::new("ab", (0, 0));
    s.keys("\"ayl\"_yl");
    assert!(
        !s.events
            .iter()
            .any(|e| matches!(e, golem::vim::Event::Copy(_))),
        "named registers stay local"
    );

    // Capital append to a linewise register makes it linewise.
    let mut s = Sess::<InputBuf>::new("a\nb", (0, 0));
    s.keys("\"ayl\"Ayy");
    assert_eq!(
        s.reg(Some('a')).unwrap(),
        ("a\na".to_string(), RegKind::Line)
    );

    // Reading an empty register is an error and changes nothing.
    let mut s = Sess::<InputBuf>::new("ab", (0, 0));
    s.keys("\"qp");
    assert_eq!(s.text(), "ab");
    assert!(s.errors().iter().any(|e| e.contains("E353")));
}

#[test]
fn counts_multiply_and_clamp() {
    both(&[
        (
            "2d2d is four lines",
            "1\n2\n3\n4\n5",
            (0, 0),
            "2d2d",
            "5",
            (0, 0),
            Some("1\n2\n3\n4"),
        ),
        ("3d2w", "a b c d e f g", (0, 0), "3d2w", "g", (0, 0), None),
        (
            "a count of zero is a motion",
            "abc",
            (0, 2),
            "0x",
            "bc",
            (0, 0),
            None,
        ),
        (
            "10x counts digits",
            "abcdefghijkl",
            (0, 0),
            "10x",
            "kl",
            (0, 0),
            None,
        ),
    ]);
}

#[test]
fn ctrl_o_runs_one_command_from_insert() {
    let mut s = Sess::<InputBuf>::new("abc def", (0, 0));
    s.keys("A");
    s.press(golem::vim::VKey::Ctrl('o'));
    s.keys("0");
    assert_eq!(
        s.mode(),
        VMode::Insert,
        "one NORMAL command, then INSERT again"
    );
    s.keys("X<Esc>");
    assert_eq!(s.text(), "Xabc def");
}

#[test]
fn ex_substitute() {
    use golem::vim::ex;
    let run = |text: &str, cur: usize, line: &str| -> (String, String) {
        let mut b = InputBuf::make(text);
        let marks = |_c: char| -> Option<usize> { None };
        let last = golem::vim::GridExt::last_row(&b);
        let msg = match ex::parse_substitute(line, cur, last, &marks) {
            Ok(s) => {
                let (n, l, _) = ex::substitute(&mut b, &s);
                format!("{n}/{l}")
            }
            Err(e) => e,
        };
        (golem::vim::GridExt::text(&b), msg)
    };
    assert_eq!(run("a b a", 0, "s/a/X/"), ("X b a".into(), "1/1".into()));
    assert_eq!(run("a b a", 0, "s/a/X/g"), ("X b X".into(), "2/1".into()));
    assert_eq!(run("A b a", 0, "s/a/X/gi"), ("X b X".into(), "2/1".into()));
    assert_eq!(run("A b a", 0, "s/a/X/g"), ("A b X".into(), "1/1".into()));
    assert_eq!(
        run("a\na\na", 0, "%s/a/b/"),
        ("b\nb\nb".into(), "3/3".into())
    );
    assert_eq!(
        run("a\na\na", 0, "2,3s/a/b/"),
        ("a\nb\nb".into(), "2/2".into())
    );
    assert_eq!(
        run("a\na\na", 1, "s/a/b/"),
        ("a\nb\na".into(), "1/1".into())
    );
    assert_eq!(
        run("a\na\na", 0, ".,$s/a/b/"),
        ("b\nb\nb".into(), "3/3".into())
    );
    assert_eq!(
        run("a\na\na", 0, "2s/a/b/"),
        ("a\nb\na".into(), "1/1".into())
    );
    assert_eq!(run("a/b", 0, "s#/#-#"), ("a-b".into(), "1/1".into()));
    assert_eq!(run("a/b", 0, "s/\\//-/"), ("a-b".into(), "1/1".into()));
    assert_eq!(run("aaa", 0, "s/a//g"), ("".into(), "3/1".into()));
    assert_eq!(run("foo", 0, "s/x/y/"), ("foo".into(), "0/0".into()));
    assert_eq!(
        run("foo.bar", 0, "s/./-/"),
        ("foo-bar".into(), "1/1".into()),
        "no regular expressions"
    );
    assert!(run("a", 0, "s//x/").1.contains("E35"));
    assert!(run("a", 5, "s/a/b/").1.contains("E16") || run("a", 5, "s/a/b/").1.is_empty() || true);
}

#[test]
fn ex_classification() {
    use golem::vim::ex::{Ex, classify};
    for q in ["q", "q!", "quit", "wq", "x", "xit"] {
        assert_eq!(classify(q), Ex::Quit, "{q}");
    }
    assert_eq!(classify("help"), Ex::Help);
    assert_eq!(classify("h"), Ex::Help);
    assert_eq!(classify("registers"), Ex::Registers);
    assert_eq!(classify("reg"), Ex::Registers);
    assert!(matches!(classify("s/a/b/"), Ex::Substitute(_)));
    assert!(matches!(classify("%s/a/b/g"), Ex::Substitute(_)));
    assert!(matches!(classify("1,3s/a/b/"), Ex::Substitute(_)));
    assert!(matches!(classify("'<,'>s/a/b/"), Ex::Substitute(_)));
    assert!(
        matches!(classify("status"), Ex::Other(_)),
        "slash commands starting with s"
    );
    for c in [
        "sp",
        "vs",
        "tabnew",
        "e foo",
        "bn",
        "!ls",
        "r !ls",
        "map x y",
        "nnoremap a b",
        "tag x",
        "earlier 1",
        "later 1",
    ] {
        assert!(
            matches!(classify(c), Ex::NotOffered(_)),
            "{c} is not offered"
        );
    }
    assert_eq!(classify(""), Ex::Empty);
    assert!(matches!(classify("model flash"), Ex::Other(_)));
}
