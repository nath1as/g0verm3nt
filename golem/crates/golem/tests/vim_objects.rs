//! Every text object, with `d`, `c`, `y` and in Visual mode, with and without counts; plus the
//! visual modes' extents, `o`, yanks and block-mode yanks.

mod common;

use common::vimtest::*;
use golem::input::InputBuf;
use golem::vim::regs::RegKind;
use golem::vim::{Lines, RowGrid, VKind, VMode};

/// (name, text, start, keys, expected text after, expected unnamed register)
type Case = (
    &'static str,
    &'static str,
    (usize, usize),
    &'static str,
    &'static str,
    Option<&'static str>,
);

fn run<B: MakeBuf>(label: &str, cases: &[Case]) {
    for (name, text, start, keys, want_text, want_reg) in cases {
        let mut s = Sess::<B>::new(text, *start);
        s.keys(keys);
        let ctx = format!("{label}: {name} ({keys:?} on {text:?} from {start:?})");
        assert_eq!(s.text(), *want_text, "text, {ctx}");
        if let Some(r) = want_reg {
            assert_eq!(s.reg_text(None).as_deref(), Some(*r), "register, {ctx}");
        }
    }
}

#[test]
fn word_objects() {
    run::<InputBuf>(
        "prompt",
        &[
            ("diw", "foo bar baz", (0, 5), "diw", "foo  baz", Some("bar")),
            (
                "diw on blanks",
                "foo   bar",
                (0, 4),
                "diw",
                "foobar",
                Some("   "),
            ),
            (
                "daw takes the trailing blanks",
                "foo bar baz",
                (0, 5),
                "daw",
                "foo baz",
                Some("bar "),
            ),
            (
                "daw on the last word takes the leading blanks",
                "foo bar",
                (0, 5),
                "daw",
                "foo",
                Some(" bar"),
            ),
            (
                "daw on the first word",
                "foo bar",
                (0, 1),
                "daw",
                "bar",
                Some("foo "),
            ),
            (
                "daw on blanks takes the next word",
                "foo   bar baz",
                (0, 4),
                "daw",
                "foo baz",
                Some("   bar"),
            ),
            ("d2aw", "a b c d", (0, 0), "d2aw", "c d", Some("a b ")),
            (
                "d2iw is word and blanks",
                "foo bar baz",
                (0, 0),
                "d2iw",
                "bar baz",
                Some("foo "),
            ),
            (
                "d3iw",
                "foo bar baz",
                (0, 0),
                "d3iw",
                " baz",
                Some("foo bar"),
            ),
            ("diw on punctuation", "a.b", (0, 1), "diw", "ab", Some(".")),
            (
                "diw on a single char",
                "a b",
                (0, 0),
                "diw",
                " b",
                Some("a"),
            ),
            ("diW", "a.b c", (0, 1), "diW", " c", Some("a.b")),
            ("daW", "a.b c", (0, 1), "daW", "c", Some("a.b ")),
            ("ciw", "foo bar", (0, 5), "ciwX<Esc>", "foo X", Some("bar")),
            ("yiw", "foo bar", (0, 5), "yiw", "foo bar", Some("bar")),
            (
                "yaw",
                "foo bar baz",
                (0, 5),
                "yaw",
                "foo bar baz",
                Some("bar "),
            ),
            (
                "diw with wide characters",
                "日本 語",
                (0, 0),
                "diw",
                " 語",
                Some("日本"),
            ),
            (
                "daw at the line end does not eat the indent",
                "  foo",
                (0, 3),
                "daw",
                "  ",
                Some("foo"),
            ),
            (
                "diw on an empty line",
                "a\n\nb",
                (1, 0),
                "diw",
                "a\n\nb",
                None,
            ),
        ],
    );
}

#[test]
fn paragraph_objects() {
    const P: &str = "a\nb\n\nc\nd\n\n\ne";
    run::<InputBuf>(
        "prompt",
        &[
            ("dip", P, (0, 0), "dip", "\nc\nd\n\n\ne", Some("a\nb")),
            (
                "dip from the middle",
                P,
                (4, 0),
                "dip",
                "a\nb\n\n\n\ne",
                Some("c\nd"),
            ),
            (
                "dip on blank lines",
                P,
                (5, 0),
                "dip",
                "a\nb\n\nc\nd\ne",
                Some("\n"),
            ),
            (
                "dap takes the blank lines after",
                P,
                (0, 0),
                "dap",
                "c\nd\n\n\ne",
                Some("a\nb\n"),
            ),
            (
                "dap on the last paragraph takes the blank lines before",
                P,
                (7, 0),
                "dap",
                "a\nb\n\nc\nd",
                Some("\n\ne"),
            ),
            (
                "d2ip is paragraph and blank",
                P,
                (0, 0),
                "d2ip",
                "c\nd\n\n\ne",
                Some("a\nb\n"),
            ),
            ("d2ap", P, (0, 0), "d2ap", "e", None),
            ("yip", P, (3, 0), "yip", P, Some("c\nd")),
            (
                "cip",
                "a\nb\n\nc",
                (0, 0),
                "cipX<Esc>",
                "X\n\nc",
                Some("a\nb"),
            ),
        ],
    );
}

#[test]
fn sentence_objects() {
    run::<InputBuf>(
        "prompt",
        &[
            (
                "dis",
                "One. Two three. Four.",
                (0, 7),
                "dis",
                "One.  Four.",
                Some("Two three."),
            ),
            (
                "das",
                "One. Two three. Four.",
                (0, 7),
                "das",
                "One. Four.",
                Some("Two three. "),
            ),
            (
                "das on the last sentence takes the leading blank",
                "One. Two.",
                (0, 6),
                "das",
                "One.",
                Some(" Two."),
            ),
            (
                "dis across wrapped lines",
                "One two\nthree. Four.",
                (0, 1),
                "dis",
                " Four.",
                None,
            ),
            ("d2is", "A. B. C.", (0, 0), "d2is", "B. C.", Some("A. ")),
            (
                "dis with a question mark",
                "Why? Because.",
                (0, 0),
                "dis",
                " Because.",
                Some("Why?"),
            ),
        ],
    );
}

#[test]
fn quote_objects() {
    run::<InputBuf>(
        "prompt",
        &[
            (
                "di\"",
                "say \"hello there\" now",
                (0, 8),
                "di\"",
                "say \"\" now",
                Some("hello there"),
            ),
            (
                "da\" takes the trailing blank",
                "say \"hi\" now",
                (0, 6),
                "da\"",
                "say now",
                Some("\"hi\" "),
            ),
            (
                "da\" at the end takes the leading blank",
                "say \"hi\"",
                (0, 6),
                "da\"",
                "say",
                Some(" \"hi\""),
            ),
            (
                "di\" finds the first pair after the cursor",
                "x \"a\" y",
                (0, 0),
                "di\"",
                "x \"\" y",
                Some("a"),
            ),
            (
                "di\" on the opening quote",
                "\"a\" \"b\"",
                (0, 0),
                "di\"",
                "\"\" \"b\"",
                Some("a"),
            ),
            (
                "di\" on a closing quote",
                "\"a\" \"b\"",
                (0, 2),
                "di\"",
                "\"\" \"b\"",
                Some("a"),
            ),
            (
                "di\" on the second pair's opening quote",
                "\"a\" \"b\"",
                (0, 4),
                "di\"",
                "\"a\" \"\"",
                Some("b"),
            ),
            (
                "di\" skips escaped quotes",
                "\"a\\\"b\"",
                (0, 1),
                "di\"",
                "\"\"",
                Some("a\\\"b"),
            ),
            (
                "di\" with nothing between",
                "\"\"",
                (0, 0),
                "di\"",
                "\"\"",
                None,
            ),
            (
                "ci\" on empty quotes",
                "x \"\"",
                (0, 2),
                "ci\"Y<Esc>",
                "x \"Y\"",
                None,
            ),
            (
                "2i\" includes the quotes",
                "a \"b\" c",
                (0, 3),
                "d2i\"",
                "a  c",
                Some("\"b\""),
            ),
            ("di'", "a 'b c' d", (0, 4), "di'", "a '' d", Some("b c")),
            ("di`", "a `b` d", (0, 3), "di`", "a `` d", Some("b")),
            ("no quote on the line", "abc", (0, 1), "di\"", "abc", None),
            ("odd quote count", "a \"b", (0, 1), "di\"", "a \"b", None),
            (
                "ya\"",
                "a \"b\" c",
                (0, 3),
                "ya\"",
                "a \"b\" c",
                Some("\"b\" "),
            ),
        ],
    );
}

#[test]
fn block_objects() {
    run::<InputBuf>(
        "prompt",
        &[
            ("di(", "f(a, b) x", (0, 3), "di(", "f() x", Some("a, b")),
            ("da(", "f(a, b) x", (0, 3), "da(", "f x", Some("(a, b)")),
            ("dib", "f(a) x", (0, 2), "dib", "f() x", Some("a")),
            (
                "di) from the closing paren",
                "f(a) x",
                (0, 3),
                "di)",
                "f() x",
                Some("a"),
            ),
            (
                "di( on the opening paren",
                "f(a) x",
                (0, 1),
                "di(",
                "f() x",
                Some("a"),
            ),
            (
                "di( nested",
                "f(a(b)c)",
                (0, 4),
                "di(",
                "f(a()c)",
                Some("b"),
            ),
            (
                "d2i( takes the outer",
                "f(a(b)c)",
                (0, 4),
                "d2i(",
                "f()",
                Some("a(b)c"),
            ),
            ("da[", "x[1, 2]y", (0, 3), "da[", "xy", Some("[1, 2]")),
            ("di]", "x[1, 2]y", (0, 3), "di]", "x[]y", Some("1, 2")),
            ("di{", "f {a} g", (0, 4), "di{", "f {} g", Some("a")),
            ("diB", "f {a} g", (0, 4), "diB", "f {} g", Some("a")),
            ("da{", "f {a} g", (0, 4), "da{", "f  g", Some("{a}")),
            ("di<", "x<a b>y", (0, 3), "di<", "x<>y", Some("a b")),
            ("da>", "x<a b>y", (0, 3), "da>", "xy", Some("<a b>")),
            (
                "di{ on lines deletes the inner lines",
                "f {\n  a\n  b\n}",
                (1, 2),
                "di{",
                "f {\n}",
                Some("  a\n  b"),
            ),
            (
                "ci{ keeps the braces",
                "{\n  a\n}",
                (1, 2),
                "ci{X<Esc>",
                "{\nX\n}",
                None,
            ),
            (
                "di( with nothing between",
                "f()",
                (0, 1),
                "di(",
                "f()",
                None,
            ),
            (
                "ci( with nothing between",
                "f()",
                (0, 1),
                "ci(X<Esc>",
                "f(X)",
                None,
            ),
            ("no enclosing block", "abc", (0, 1), "di(", "abc", None),
            ("unbalanced", "f(a", (0, 2), "di(", "f(a", None),
            ("yi(", "f(a b)", (0, 3), "yi(", "f(a b)", Some("a b")),
        ],
    );
}

fn visual<B: MakeBuf>(text: &str, start: (usize, usize), keys: &str) -> Sess<B> {
    let mut s = Sess::<B>::new(text, start);
    s.keys(keys);
    s
}

#[test]
fn visual_extents_swap_and_yank() {
    // Characterwise: the selection includes both ends.
    let s = visual::<InputBuf>("abcdef", (0, 1), "vlly");
    assert_eq!(s.reg_text(None).as_deref(), Some("bcd"));
    assert_eq!(s.cur(), (0, 1), "the cursor returns to the start");
    assert_eq!(s.mode(), VMode::Normal);
    let s = visual::<InputBuf>("abcdef", (0, 3), "vhhy");
    assert_eq!(
        s.reg_text(None).as_deref(),
        Some("bcd"),
        "selecting backwards"
    );
    let s = visual::<InputBuf>("abcdef", (0, 1), "vllohy");
    assert_eq!(
        s.reg_text(None).as_deref(),
        Some("abcd"),
        "o swaps the ends: the far end is the anchor now"
    );
    let s = visual::<InputBuf>("abc", (0, 0), "vy");
    assert_eq!(
        s.reg_text(None).as_deref(),
        Some("a"),
        "a lone v selects one character"
    );
    // Across lines.
    let s = visual::<InputBuf>("abc\ndef", (0, 1), "vjy");
    assert_eq!(s.reg_text(None).as_deref(), Some("bc\nde"));
    // $ includes the line break.
    let s = visual::<InputBuf>("abc\ndef", (0, 1), "v$y");
    assert_eq!(s.reg_text(None).as_deref(), Some("bc\n"));
    let s = visual::<InputBuf>("abc\ndef", (0, 1), "v$d");
    assert_eq!(
        s.text(),
        "adef",
        "deleting through the line break joins the lines"
    );
    // Motions extend.
    let s = visual::<InputBuf>("foo bar baz", (0, 0), "vwwy");
    assert_eq!(s.reg_text(None).as_deref(), Some("foo bar b"));
    let s = visual::<InputBuf>("foo bar baz", (0, 0), "v2ey");
    assert_eq!(s.reg_text(None).as_deref(), Some("foo bar"));
    let s = visual::<InputBuf>("a.b c", (0, 0), "vEy");
    assert_eq!(s.reg_text(None).as_deref(), Some("a.b"));
    // Esc leaves.
    let mut s = visual::<InputBuf>("abc", (0, 0), "vl");
    assert_eq!(s.mode(), VMode::Visual(VKind::Char));
    s.keys("<Esc>");
    assert_eq!(s.mode(), VMode::Normal);
    assert_eq!(s.cur(), (0, 1));
    // v again leaves, V switches.
    let mut s = visual::<InputBuf>("abc", (0, 0), "vv");
    assert_eq!(s.mode(), VMode::Normal);
    s.keys("vV");
    assert_eq!(s.mode(), VMode::Visual(VKind::Line));
    s.keys("<C-v>");
    assert_eq!(s.mode(), VMode::Visual(VKind::Block));
    // gv reselects.
    let mut s = visual::<InputBuf>("abcdef", (0, 1), "vl<Esc>");
    s.keys("gvy");
    assert_eq!(s.reg_text(None).as_deref(), Some("bc"));
}

#[test]
fn visual_line_and_operators() {
    let s = visual::<InputBuf>("a\nb\nc", (0, 0), "Vjy");
    assert_eq!(s.reg(None).unwrap(), ("a\nb".to_string(), RegKind::Line));
    let s = visual::<InputBuf>("a\nb\nc", (1, 0), "Vkd");
    assert_eq!(s.text(), "c");
    let s = visual::<InputBuf>("a\nb\nc", (0, 0), "Vjjd");
    assert_eq!(s.text(), "");
    let s = visual::<InputBuf>("abc\ndef", (0, 1), "vjd");
    assert_eq!(s.text(), "af");
    let s = visual::<InputBuf>("abcdef", (0, 1), "vlld");
    assert_eq!(s.text(), "aef");
    let s = visual::<InputBuf>("abcdef", (0, 1), "vllx");
    assert_eq!(s.text(), "aef");
    let mut s = visual::<InputBuf>("abcdef", (0, 1), "vllcX<Esc>");
    assert_eq!(s.text(), "aXef");
    s.keys("u");
    assert_eq!(s.text(), "abcdef");
    let s = visual::<InputBuf>("abcdef", (0, 1), "vls");
    assert_eq!(s.mode(), VMode::Insert);
    let s = visual::<InputBuf>("abcd", (0, 0), "vll~");
    assert_eq!(s.text(), "ABCd");
    let s = visual::<InputBuf>("a\nb\nc", (0, 0), "VjJ");
    assert_eq!(s.text(), "a b\nc");
    let s = visual::<InputBuf>("a\nb\nc\nd", (0, 0), "VjjJ");
    assert_eq!(s.text(), "a b c\nd");
    let s = visual::<InputBuf>("abc", (0, 0), "vlrx");
    assert_eq!(s.text(), "xxc");
    let s = visual::<InputBuf>("a\nb", (0, 0), "VY");
    assert_eq!(s.reg(None).unwrap().1, RegKind::Line);
    let s = visual::<InputBuf>("abc def", (0, 1), "vlD");
    assert_eq!(s.text(), "", "D in Visual deletes whole lines");
    // p replaces the selection and the replaced text becomes the unnamed register.
    let s = visual::<InputBuf>("foo bar", (0, 0), "ywwviwp");
    assert_eq!(s.text(), "foo foo ");
    assert_eq!(s.reg_text(None).as_deref(), Some("bar"));
    // Visual then : prefills the range.
    let mut s = visual::<InputBuf>("a\nb", (0, 0), "Vj:");
    assert_eq!(s.mode(), VMode::Normal);
    assert!(
        s.events.iter().any(
            |e| matches!(e, golem::vim::Event::CmdLine { prefix: ':', text } if text == "'<,'>")
        )
    );
    s.events.clear();
}

#[test]
fn visual_with_text_objects() {
    let s = visual::<InputBuf>("foo bar baz", (0, 5), "viwy");
    assert_eq!(s.reg_text(None).as_deref(), Some("bar"));
    let s = visual::<InputBuf>("foo bar baz", (0, 5), "vawy");
    assert_eq!(s.reg_text(None).as_deref(), Some("bar "));
    let s = visual::<InputBuf>("foo bar baz", (0, 0), "viwiwy");
    assert_eq!(
        s.reg_text(None).as_deref(),
        Some("foo "),
        "a second iw extends over the blank"
    );
    let s = visual::<InputBuf>("foo bar baz", (0, 0), "viw2iwy");
    assert_eq!(s.reg_text(None).as_deref(), Some("foo bar"));
    let s = visual::<InputBuf>("f(a, b)", (0, 3), "vi(y");
    assert_eq!(s.reg_text(None).as_deref(), Some("a, b"));
    let s = visual::<InputBuf>("f(a, b)", (0, 3), "va(y");
    assert_eq!(s.reg_text(None).as_deref(), Some("(a, b)"));
    let s = visual::<InputBuf>("x \"a b\" y", (0, 4), "vi\"y");
    assert_eq!(s.reg_text(None).as_deref(), Some("a b"));
    let s = visual::<InputBuf>("a\nb\n\nc", (0, 0), "vipy");
    assert_eq!(s.reg(None).unwrap(), ("a\nb".to_string(), RegKind::Line));
    let s = visual::<InputBuf>("a\nb\n\nc", (0, 0), "vapy");
    assert_eq!(s.reg_text(None).as_deref(), Some("a\nb\n"));
}

#[test]
fn block_mode() {
    const T: &str = "abcd\nefgh\nijkl\nmnop";
    let s = visual::<InputBuf>(T, (0, 1), "<C-v>jly");
    assert_eq!(
        s.reg(None).unwrap(),
        ("bc\nfg".to_string(), RegKind::Block(2))
    );
    let s = visual::<InputBuf>(T, (0, 1), "<C-v>jjly");
    assert_eq!(s.reg_text(None).as_deref(), Some("bc\nfg\njk"));
    let s = visual::<InputBuf>(T, (1, 2), "<C-v>khy");
    assert_eq!(
        s.reg_text(None).as_deref(),
        Some("bc\nfg"),
        "selecting up and left"
    );
    let s = visual::<InputBuf>(T, (0, 1), "<C-v>jld");
    assert_eq!(s.text(), "ad\neh\nijkl\nmnop");
    let s = visual::<InputBuf>(T, (0, 1), "<C-v>j$y");
    assert_eq!(
        s.reg_text(None).as_deref(),
        Some("bcd\nfgh"),
        "$ takes whole lines to their end"
    );
    let s = visual::<InputBuf>("ab\nabcd\nab", (0, 2), "<C-v>jjy");
    assert_eq!(
        s.reg_text(None).as_deref(),
        Some("\nc\n"),
        "short lines contribute nothing"
    );
    let s = visual::<InputBuf>("a日b\nxyzw", (0, 0), "<C-v>jly");
    assert_eq!(
        s.reg_text(None).as_deref(),
        Some("a日\nxy"),
        "columns are display cells: a wide char stays whole"
    );
    let mut s = visual::<InputBuf>(T, (0, 1), "<C-v>jlO");
    assert_eq!(
        s.cur(),
        (1, 1),
        "O moves to the other corner on the same row"
    );
    s.keys("y");
    assert_eq!(s.reg_text(None).as_deref(), Some("bc\nfg"));
    // Block paste puts a column.
    let mut s = visual::<InputBuf>("ab\ncd", (0, 0), "<C-v>jy");
    s.keys("$p");
    assert_eq!(s.text(), "aba\ncdc");
}

#[test]
fn the_same_motions_and_yanks_work_on_the_read_only_adapter() {
    // Cursor motions and yanks (not edits) on the transcript adapter.
    let mut s = Sess::<RowGrid>::new("foo bar\nbaz", (0, 0));
    s.keys("wyw");
    assert_eq!(s.reg_text(None).as_deref(), Some("bar"));
    s.keys("yy");
    assert_eq!(s.reg(None).unwrap(), ("foo bar".to_string(), RegKind::Line));
    s.keys("viwy");
    assert_eq!(s.reg_text(None).as_deref(), Some("bar"));
    let mut s = Sess::<RowGrid>::new("f(a b)", (0, 3));
    s.keys("yi(");
    assert_eq!(s.reg_text(None).as_deref(), Some("a b"));
    s.keys("ya\"");
    let mut s = Sess::<Lines>::new("a\nb", (0, 0));
    s.keys("Vjy");
    assert_eq!(s.reg_text(None).as_deref(), Some("a\nb"));
}

#[test]
fn a_read_only_buffer_refuses_changes() {
    for keys in [
        "x", "dw", "dd", "cw", "J", "~", "rx", "<C-a>", "u", "i", "o", "A", "R", "D", "C", "s", "S",
    ] {
        let mut s = Sess::<RowGrid>::new("foo bar\nbaz", (0, 0));
        s.keys(keys);
        assert_eq!(s.text(), "foo bar\nbaz", "{keys}: nothing changed");
        assert_eq!(s.mode(), VMode::Normal, "{keys}: still NORMAL");
        assert!(
            s.events
                .iter()
                .any(|e| matches!(e, golem::vim::Event::ReadOnly)),
            "{keys}: says the buffer is read-only"
        );
    }
    // Visual operators too.
    for keys in ["vd", "vx", "vc", "vs", "v~", "VJ"] {
        let mut s = Sess::<RowGrid>::new("foo bar\nbaz", (0, 0));
        s.keys(keys);
        assert_eq!(s.text(), "foo bar\nbaz", "{keys}");
        assert!(
            s.events
                .iter()
                .any(|e| matches!(e, golem::vim::Event::ReadOnly)),
            "{keys}"
        );
    }
    // p / P ask the host to paste into the prompt.
    let mut s = Sess::<RowGrid>::new("foo", (0, 0));
    s.keys("\"a3p");
    assert!(s.events.iter().any(|e| matches!(
        e,
        golem::vim::Event::Paste {
            reg: Some('a'),
            count: 3,
            before: false
        }
    )));
}

// ------------------------------------------------------------------------------ the key table

#[test]
fn every_documented_vim_key_is_accepted_by_the_engine() {
    use golem::keymap::{Act, KEYMAP, Scope};
    // One complete key sequence for every help row of the Vim scopes.
    let samples: &[(&str, &str)] = &[
        ("Ctrl-W j / k / w", "<C-w>j"),
        ("i a I A o O", "i<Esc>"),
        ("ga", "ga"),
        ("g? / F1 / :help", "g?"),
        ("za / Tab", "za"),
        ("zo / zc", "zo"),
        ("zR", "zR"),
        ("zM", "zM"),
        (":", ":"),
        ("h j k l, arrows", "3l2j<Left>"),
        ("0 ^ $", "0^$"),
        ("g_", "g_"),
        ("gg {n}gg", "2gg"),
        ("G {n}G", "2G"),
        ("% {n}%", "%"),
        ("+ -", "+-"),
        ("w W b B e E", "wWbBeE"),
        ("ge gE", "gegE"),
        ("f{c} t{c} F{c} T{c}", "fotoFoTo"),
        ("; ,", "fo;,"),
        ("/ ?", "/"),
        ("n N", "*nN"),
        ("* #", "*#"),
        ("{ }", "{}"),
        ("H M L", "HML"),
        ("Ctrl-D Ctrl-U", "<C-d><C-u>"),
        ("Ctrl-F Ctrl-B", "<C-f><C-b>"),
        ("Ctrl-E Ctrl-Y", "<C-e><C-y>"),
        ("zz zt zb", "zzztzb"),
        ("m{a-z} `{a-z} '{a-z}", "ma`a'a``''"),
        ("Ctrl-O", "<C-o>"),
        ("Ctrl-G", "<C-g>"),
        ("v V Ctrl-V", "v<Esc>V<Esc><C-v><Esc>"),
        ("o (O in a block)", "vlo<Esc>"),
        ("gv", "vl<Esc>gv<Esc>"),
        ("y yy Y y{motion}", "yyYyw"),
        ("iw aw iW aW ip ap is as", "yiwyawyiWyaWyipyapyisyas"),
        ("i\" a\" i' a' i` a`", "yi\"ya\"yi'ya'yi`ya`"),
        (
            "i( a( ib ab i[ a[ i{ a{ iB aB i< a<",
            "yi(ya(yibyabyi[ya[yi{ya{yiByaByi<ya<",
        ),
        ("\"{reg}", "\"ayw"),
        (":registers", ":"),
        ("p P (transcript)", "p"),
        ("i I a A o O", "i<Esc>I<Esc>a<Esc>A<Esc>o<Esc>O<Esc>"),
        ("s S C", "s<Esc>S<Esc>C<Esc>"),
        ("c{motion} cc ciw ci\"", "cw<Esc>cc<Esc>ciw<Esc>"),
        ("x X D", "xXD"),
        ("d{motion} dd daw di(", "dwddu"),
        ("p P", "ywpP"),
        ("r{c} R ~ J gJ", "rxR<Esc>~JgJ"),
        ("Ctrl-A Ctrl-X", "<C-a><C-x>"),
        ("u U Ctrl-R .", "xuU<C-r>."),
        ("VISUAL d c y x s ~ J", "vld"),
        (":s/old/new/[g][i]", ":"),
        ("qq", "qq"),
        ("ZZ ZQ", "ZZ"),
        (":q :q! :wq :x", ":"),
    ];
    for b in KEYMAP.iter().filter(|b| {
        b.act == Act::Vim
            && matches!(
                b.scope,
                Scope::Normal | Scope::Motion | Scope::Visual | Scope::Edit | Scope::Leave
            )
    }) {
        if b.label == "not offered" {
            continue;
        }
        let Some((_, keys)) = samples.iter().find(|(l, _)| *l == b.label) else {
            panic!("no sample key sequence for the help row {:?}", b.label);
        };
        let mut s = Sess::<InputBuf>::new("foo(bar) \"q\" baz\nsecond line.\n\nthird", (0, 0));
        s.vim.regs.yank(
            Some('a'),
            golem::vim::regs::Register::new("x", RegKind::Char),
        );
        s.keys(keys);
        assert!(s.errors().is_empty(), "{:?}: {:?}", b.label, s.errors());
        assert!(
            !s.vim.has_pending(),
            "{:?}: a complete sequence leaves nothing pending",
            b.label
        );
    }
}

#[test]
fn not_offered_commands_are_listed_in_the_help() {
    use golem::keymap::{Scope, help_rows};
    let rows: Vec<_> = help_rows(Scope::Leave).collect();
    assert!(
        rows.iter()
            .any(|r| r.label == "not offered" && r.desc.contains("E492"))
    );
}
