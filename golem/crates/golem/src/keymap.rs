//! The key tables. Every binding the update function honours is a row here, and the help
//! overlay is generated from the same rows, so the two cannot drift apart.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// A key as the tables see it: modifiers other than Ctrl/Alt/Shift are dropped, and Shift is
/// dropped for characters (the character itself already carries it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key {
    pub code: KeyCode,
    pub mods: KeyModifiers,
}

impl Key {
    pub const fn new(code: KeyCode) -> Key {
        Key {
            code,
            mods: KeyModifiers::NONE,
        }
    }

    pub fn norm(ev: KeyEvent) -> Key {
        let mut mods =
            ev.modifiers & (KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT);
        let mut code = ev.code;
        match code {
            KeyCode::Char(c) => {
                mods.remove(KeyModifiers::SHIFT);
                if mods.contains(KeyModifiers::CONTROL) {
                    code = KeyCode::Char(c.to_ascii_lowercase());
                }
            }
            KeyCode::BackTab => mods.remove(KeyModifiers::SHIFT),
            _ => {}
        }
        Key { code, mods }
    }
}

const NONE: KeyModifiers = KeyModifiers::NONE;

const fn k(c: char) -> Key {
    Key {
        code: KeyCode::Char(c),
        mods: NONE,
    }
}
const fn ctrl(c: char) -> Key {
    Key {
        code: KeyCode::Char(c),
        mods: KeyModifiers::CONTROL,
    }
}
const fn alt(c: char) -> Key {
    Key {
        code: KeyCode::Char(c),
        mods: KeyModifiers::ALT,
    }
}
const fn code(code: KeyCode) -> Key {
    Key { code, mods: NONE }
}
const fn alt_code(code: KeyCode) -> Key {
    Key {
        code,
        mods: KeyModifiers::ALT,
    }
}
const fn shift_code(code: KeyCode) -> Key {
    Key {
        code,
        mods: KeyModifiers::SHIFT,
    }
}
const fn ctrl_code(code: KeyCode) -> Key {
    Key {
        code,
        mods: KeyModifiers::CONTROL,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Insert,
    /// NORMAL mode: windows and the keys golem adds to Vim.
    Normal,
    /// Motions, in both windows.
    Motion,
    /// VISUAL mode, text objects, registers and yanking.
    Visual,
    /// Editing, in the prompt window.
    Edit,
    /// Leaving, and what is not offered.
    Leave,
    /// The `:` command line and the `/` search line.
    Line,
    /// The command menu above the input box.
    Menu,
    /// The picker: a command run without its argument lists the choices.
    Picker,
    /// The approval box (NORMAL mode only).
    Approval,
    Overlay,
    /// The `/permissions` overlay.
    Perms,
    Secret,
    /// The confirmation prompts (dangerzone, undo of a changed file).
    Confirm,
}

impl Scope {
    pub fn title(self) -> &'static str {
        match self {
            Scope::Insert => "INSERT (typing goes to the input box)",
            Scope::Normal => "NORMAL: windows (Esc from INSERT goes here)",
            Scope::Motion => "Motions (both windows; counts work as in Vim)",
            Scope::Visual => "VISUAL mode, text objects, registers, yanking (both windows)",
            Scope::Edit => "Editing (prompt window; E21 in the read-only transcript)",
            Scope::Leave => "Leaving, and what is not offered",
            Scope::Line => "COMMAND (:) and search (/) lines",
            Scope::Menu => "Command menu (opens on / at the start of the input)",
            Scope::Picker => "Picker (a command run without its argument; type to filter)",
            Scope::Approval => "Approvals (NORMAL mode only)",
            Scope::Overlay => "Overlays",
            Scope::Perms => "/permissions overlay",
            Scope::Secret => "Secret entry (SECRET)",
            Scope::Confirm => "Confirmation prompts (CONFIRM)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    /// Handled by the Vim engine (`crate::vim`); the table row documents it.
    Vim,
    /// `Ctrl-r {register}` in INSERT.
    InsertRegister,
    /// `Ctrl-o {command}` in INSERT.
    InsertOnce,
    /// `Ctrl-z`.
    Suspend,
    // text editing (INSERT, COMMAND, SEARCH)
    Left,
    Right,
    WordLeft,
    WordRight,
    LineHome,
    LineEnd,
    Backspace,
    DeleteForward,
    DeleteWordBack,
    DeleteToStart,
    DeleteToEnd,
    // INSERT
    Submit,
    Queue,
    Newline,
    Up,
    Down,
    ToNormal,
    CtrlC,
    CtrlD,
    SlashMenu,
    Paste,
    // NORMAL (the rest is `Vim`)
    ClearView,
    ToggleFold,
    ToggleBranch,
    Help,
    Escape,
    // command line
    CancelLine,
    // menu
    MenuNext,
    MenuPrev,
    MenuAccept,
    MenuClose,
    // picker
    PickerNext,
    PickerPrev,
    PickerPageDown,
    PickerPageUp,
    PickerAccept,
    PickerCancel,
    // approvals
    /// `y`: yes, this once.
    Yes,
    /// `n`: no.
    No,
    /// `a`: yes, and always here (a rule for this folder).
    AlwaysHere,
    /// `A`: yes, and always everywhere (a system rule).
    AlwaysEverywhere,
    /// `N`: no, and never (a deny rule).
    Never,
    OpenFull,
    NextApproval,
    PrevApproval,
    // overlay
    CloseOverlay,
    OverlayDown,
    OverlayUp,
    OverlayPageDown,
    OverlayPageUp,
    OverlayTop,
    OverlayBottom,
    OverlayHalfDown,
    OverlayHalfUp,
    /// `w` in the agatho overlay: the next window.
    AgathoWindow,
    /// `r` in the agatho overlay: ask again.
    AgathoRefresh,
    /// `y` in the agatho overlay: copy the report as JSON.
    AgathoCopy,
    // /permissions overlay
    PermMode,
    PermAdd,
    PermEdit,
    PermDelete,
    PermClose,
    PermUndo,
    PermLog,
    PermNext,
    PermPrev,
    PermTop,
    PermBottom,
    // secret
    CancelSecret,
}

pub struct Binding {
    pub scope: Scope,
    /// Alternative single keys, or (when `seq`) the steps of one key sequence like `gg`.
    pub keys: &'static [Key],
    pub seq: bool,
    /// How the keys are written in the help overlay.
    pub label: &'static str,
    pub desc: &'static str,
    pub act: Act,
}

const fn b(
    scope: Scope,
    keys: &'static [Key],
    label: &'static str,
    desc: &'static str,
    act: Act,
) -> Binding {
    Binding {
        scope,
        keys,
        seq: false,
        label,
        desc,
        act,
    }
}

const fn sq(
    scope: Scope,
    keys: &'static [Key],
    label: &'static str,
    desc: &'static str,
    act: Act,
) -> Binding {
    Binding {
        scope,
        keys,
        seq: true,
        label,
        desc,
        act,
    }
}

use Act::*;
use KeyCode as C;
use Scope::{
    Approval, Confirm, Edit, Insert, Leave, Line, Menu, Motion, Normal, Overlay, Perms, Picker,
    Secret, Visual,
};

pub static KEYMAP: &[Binding] = &[
    // ---- INSERT ----
    b(
        Insert,
        &[code(C::Enter)],
        "Enter",
        "send (steers a running turn, otherwise starts one)",
        Submit,
    ),
    b(
        Insert,
        &[alt_code(C::Enter)],
        "Alt-Enter",
        "queue as a follow-up",
        Queue,
    ),
    b(Insert, &[ctrl('j')], "Ctrl-J", "new line", Newline),
    b(
        Insert,
        &[shift_code(C::Enter)],
        "Shift-Enter",
        "new line (where the terminal reports it)",
        Newline,
    ),
    b(
        Insert,
        &[code(C::Up)],
        "Up",
        "previous prompt (one-line input), else move up",
        Up,
    ),
    b(
        Insert,
        &[code(C::Down)],
        "Down",
        "next prompt (one-line input), else move down",
        Down,
    ),
    b(Insert, &[code(C::Left)], "Left", "line editing", Left),
    b(Insert, &[code(C::Right)], "Right", "", Right),
    b(
        Insert,
        &[ctrl('a'), code(C::Home)],
        "Ctrl-A / Home",
        "start of line",
        LineHome,
    ),
    b(
        Insert,
        &[ctrl('e'), code(C::End)],
        "Ctrl-E / End",
        "end of line",
        LineEnd,
    ),
    b(
        Insert,
        &[alt('b'), ctrl_code(C::Left)],
        "Alt-B",
        "word left",
        WordLeft,
    ),
    b(
        Insert,
        &[alt('f'), ctrl_code(C::Right)],
        "Alt-F",
        "word right",
        WordRight,
    ),
    b(Insert, &[code(C::Backspace)], "Backspace", "", Backspace),
    b(Insert, &[code(C::Delete)], "Delete", "", DeleteForward),
    b(
        Insert,
        &[ctrl('w')],
        "Ctrl-W",
        "delete the word before the cursor",
        DeleteWordBack,
    ),
    b(
        Insert,
        &[ctrl('u')],
        "Ctrl-U",
        "delete to the start of the line",
        DeleteToStart,
    ),
    b(
        Insert,
        &[ctrl('k')],
        "Ctrl-K",
        "delete to the end of the line",
        DeleteToEnd,
    ),
    b(
        Insert,
        &[code(C::Esc)],
        "Esc",
        "close the menu, otherwise NORMAL: the prompt window if it has text, the transcript if empty, the approval box if one waits",
        ToNormal,
    ),
    b(
        Insert,
        &[ctrl('c')],
        "Ctrl-C",
        "clear the input; on an empty input press twice to quit",
        CtrlC,
    ),
    b(
        Insert,
        &[ctrl('d')],
        "Ctrl-D",
        "quit (on an empty input)",
        CtrlD,
    ),
    b(
        Insert,
        &[ctrl('l')],
        "Ctrl-L",
        "clear the view (history stays; scroll up to see it)",
        ClearView,
    ),
    b(
        Insert,
        &[ctrl('r')],
        "Ctrl-R {reg}",
        "paste a register (\"a, \"0, \"\" ...)",
        InsertRegister,
    ),
    b(
        Insert,
        &[ctrl('o')],
        "Ctrl-O {cmd}",
        "one NORMAL command, then INSERT again",
        InsertOnce,
    ),
    b(
        Insert,
        &[ctrl('z')],
        "Ctrl-Z",
        "suspend golem (fg brings it back)",
        Suspend,
    ),
    b(Insert, &[k('?')], "?", "help (on an empty input)", Help),
    b(
        Insert,
        &[k('/')],
        "/",
        "command menu (as the first character)",
        SlashMenu,
    ),
    b(
        Insert,
        &[],
        "Paste",
        "inserted as text, newlines included; never sent by the paste",
        Paste,
    ),
    // ---- NORMAL: windows ----
    sq(
        Normal,
        &[ctrl('w'), k('j')],
        "Ctrl-W j / k / w",
        "move to the window below / above / the next: transcript, approval box (when one waits), prompt",
        Vim,
    ),
    b(
        Normal,
        &[k('i'), k('a'), k('I'), k('A'), k('o'), k('O')],
        "i a I A o O",
        "INSERT mode in the prompt (from the transcript too)",
        Vim,
    ),
    sq(
        Normal,
        &[k('g'), k('a')],
        "ga",
        "go to the approval box (when one is pending)",
        Vim,
    ),
    sq(
        Normal,
        &[k('g'), k('?')],
        "g? / F1 / :help",
        "this help",
        Vim,
    ),
    b(Normal, &[code(C::F(1))], "F1", "", Help),
    sq(
        Normal,
        &[k('z'), k('a')],
        "za / Tab",
        "fold or unfold the item under the cursor (Tab goes forward in the jump list when it can)",
        Vim,
    ),
    b(Normal, &[code(C::Tab)], "Tab", "", ToggleFold),
    b(Normal, &[k(' ')], "Space", "expand or collapse the selected thread, response or task", ToggleBranch),
    sq(
        Normal,
        &[k('z'), k('o')],
        "zo / zc",
        "open / close the fold of the item",
        Vim,
    ),
    sq(Normal, &[k('z'), k('R')], "zR", "unfold all", Vim),
    sq(Normal, &[k('z'), k('M')], "zM", "fold all", Vim),
    b(
        Normal,
        &[ctrl('l')],
        "Ctrl-L",
        "clear the view (history stays; scroll up to see it)",
        ClearView,
    ),
    b(Normal, &[ctrl('c')], "Ctrl-C", "press twice to quit", CtrlC),
    b(
        Normal,
        &[ctrl('z')],
        "Ctrl-Z",
        "suspend golem (fg brings it back)",
        Suspend,
    ),
    b(
        Normal,
        &[k(':')],
        ":",
        "COMMAND mode (Vim's `:` and golem's commands)",
        Vim,
    ),
    b(
        Normal,
        &[code(C::Esc)],
        "Esc",
        "clear the search highlight, a pending key, or leave VISUAL mode",
        Escape,
    ),
    // ---- Motions ----
    b(
        Motion,
        &[
            k('h'),
            k('j'),
            k('k'),
            k('l'),
            code(C::Left),
            code(C::Down),
            code(C::Up),
            code(C::Right),
        ],
        "h j k l, arrows",
        "move the cursor. In the Normal transcript j/k select nodes (5j). Arrows and gj/gk move by row",
        Vim,
    ),
    b(
        Motion,
        &[k('0'), k('^'), k('$')],
        "0 ^ $",
        "start of line, first non-blank, end of line (2$: end of the next line)",
        Vim,
    ),
    sq(
        Motion,
        &[k('g'), k('_')],
        "g_",
        "last non-blank of the line",
        Vim,
    ),
    sq(
        Motion,
        &[k('g'), k('g')],
        "gg {n}gg",
        "first line, or line n",
        Vim,
    ),
    b(
        Motion,
        &[k('G')],
        "G {n}G",
        "last line, or line n (G resumes following new output)",
        Vim,
    ),
    b(
        Motion,
        &[k('%')],
        "% {n}%",
        "the matching ( [ { } ] ); with a count, that percent of the buffer",
        Vim,
    ),
    b(
        Motion,
        &[k('+'), k('-')],
        "+ -",
        "first non-blank of the next / previous line",
        Vim,
    ),
    b(
        Motion,
        &[k('w'), k('W'), k('b'), k('B'), k('e'), k('E')],
        "w W b B e E",
        "word motions (capitals: words split only at blanks)",
        Vim,
    ),
    sq(
        Motion,
        &[k('g'), k('e')],
        "ge gE",
        "back to the end of the previous word",
        Vim,
    ),
    b(
        Motion,
        &[],
        "f{c} t{c} F{c} T{c}",
        "find a character on the line (to / till)",
        Vim,
    ),
    b(
        Motion,
        &[k(';'), k(',')],
        "; ,",
        "repeat / reverse the last f t F T",
        Vim,
    ),
    b(
        Motion,
        &[k('/'), k('?')],
        "/ ?",
        "search forward / backward (literal, ignores case; Enter keeps, Esc cancels)",
        Vim,
    ),
    b(
        Motion,
        &[k('n'), k('N')],
        "n N",
        "next / previous match",
        Vim,
    ),
    b(
        Motion,
        &[k('*'), k('#')],
        "* #",
        "search for the word under the cursor, forward / backward",
        Vim,
    ),
    b(
        Motion,
        &[k('{'), k('}')],
        "{ }",
        "previous / next paragraph (in the transcript: a message)",
        Vim,
    ),
    b(
        Motion,
        &[k('H'), k('M'), k('L')],
        "H M L",
        "top, middle, bottom line of the view",
        Vim,
    ),
    b(
        Motion,
        &[ctrl('d'), ctrl('u')],
        "Ctrl-D Ctrl-U",
        "half a screen down / up",
        Vim,
    ),
    b(
        Motion,
        &[ctrl('f'), ctrl('b'), code(C::PageDown), code(C::PageUp)],
        "Ctrl-F Ctrl-B",
        "a screen down / up (PageDown, PageUp too)",
        Vim,
    ),
    b(
        Motion,
        &[ctrl('e'), ctrl('y')],
        "Ctrl-E Ctrl-Y",
        "scroll the view a line down / up",
        Vim,
    ),
    sq(
        Motion,
        &[k('z'), k('z')],
        "zz zt zb",
        "put the cursor line in the middle / at the top / at the bottom",
        Vim,
    ),
    b(
        Motion,
        &[],
        "m{a-z} `{a-z} '{a-z}",
        "set a mark, jump to it (exact / line); `` and '' jump back",
        Vim,
    ),
    b(
        Motion,
        &[ctrl('o')],
        "Ctrl-O",
        "older position in the jump list (Tab is Ctrl-I: newer)",
        Vim,
    ),
    b(
        Motion,
        &[ctrl('g')],
        "Ctrl-G",
        "show the position: line 120 of 480 (25%)",
        Vim,
    ),
    // ---- VISUAL, objects, registers, yanking ----
    b(
        Visual,
        &[k('v'), k('V'), ctrl('v')],
        "v V Ctrl-V",
        "VISUAL: characters, lines, block; motions and objects extend, Esc leaves",
        Vim,
    ),
    b(
        Visual,
        &[k('o')],
        "o (O in a block)",
        "swap the ends of the selection",
        Vim,
    ),
    sq(
        Visual,
        &[k('g'), k('v')],
        "gv",
        "select the previous selection again",
        Vim,
    ),
    sq(
        Visual,
        &[k('y'), k('y')],
        "y yy Y y{motion}",
        "yank the selection / line / motion; to the system clipboard unless a register is named",
        Vim,
    ),
    b(
        Visual,
        &[],
        "iw aw iW aW ip ap is as",
        "text objects: word, WORD, paragraph, sentence (after d c y or in VISUAL)",
        Vim,
    ),
    b(
        Visual,
        &[],
        "i\" a\" i' a' i` a`",
        "text objects: quoted text, without / with the quotes",
        Vim,
    ),
    b(
        Visual,
        &[],
        "i( a( ib ab i[ a[ i{ a{ iB aB i< a<",
        "text objects: bracketed blocks (a count goes outward)",
        Vim,
    ),
    b(
        Visual,
        &[],
        "\"{reg}",
        "registers: unnamed, \"0, \"a-\"z (capital appends), \"+ \"* (clipboard, write only), \"_",
        Vim,
    ),
    b(
        Visual,
        &[],
        ":registers",
        "list the registers in an overlay",
        Vim,
    ),
    b(
        Visual,
        &[k('p'), k('P')],
        "p P (transcript)",
        "in the transcript window: paste into the prompt at its cursor",
        Vim,
    ),
    // ---- Editing (prompt window) ----
    b(
        Edit,
        &[],
        "i I a A o O",
        "INSERT; a count repeats the text (20i-<Esc>)",
        Vim,
    ),
    b(
        Edit,
        &[k('s'), k('S'), k('C')],
        "s S C",
        "change a character / the line / to the end of line",
        Vim,
    ),
    b(
        Edit,
        &[],
        "c{motion} cc ciw ci\"",
        "change with a motion or object, then INSERT",
        Vim,
    ),
    b(
        Edit,
        &[k('x'), k('X'), k('D')],
        "x X D",
        "delete a character / before the cursor / to the end of line",
        Vim,
    ),
    b(
        Edit,
        &[],
        "d{motion} dd daw di(",
        "delete with a motion or object (2d3w: counts multiply)",
        Vim,
    ),
    b(
        Edit,
        &[k('p'), k('P')],
        "p P",
        "put the register after / before (counts; linewise or characterwise)",
        Vim,
    ),
    b(
        Edit,
        &[],
        "r{c} R ~ J gJ",
        "replace characters, REPLACE mode, toggle case, join lines",
        Vim,
    ),
    b(
        Edit,
        &[ctrl('a'), ctrl('x')],
        "Ctrl-A Ctrl-X",
        "add / subtract 1 (or the count) at the number at or after the cursor",
        Vim,
    ),
    b(
        Edit,
        &[k('u'), k('U'), ctrl('r'), k('.')],
        "u U Ctrl-R .",
        "undo, undo the line, redo, repeat the last change",
        Vim,
    ),
    b(
        Edit,
        &[],
        "VISUAL d c y x s ~ J",
        "operators on a selection (> and < are not offered)",
        Vim,
    ),
    b(
        Edit,
        &[],
        ":s/old/new/[g][i]",
        "substitute on the prompt (also :%s and :a,bs); literal text, no regular expressions",
        Vim,
    ),
    // ---- Leaving ----
    sq(
        Leave,
        &[k('q'), k('q')],
        "qq",
        "quit (a lone q waits one second, `q-`; it closes an overlay at once)",
        Vim,
    ),
    sq(Leave, &[k('Z'), k('Z')], "ZZ ZQ", "quit", Vim),
    b(Leave, &[], ":q :q! :wq :x", "quit", Vim),
    b(
        Leave,
        &[],
        "not offered",
        "macros (q{a-z}, @), :sp :vs :tabnew :e, :! :r!, :map, tags, zf, g+ g- :earlier :later, > <, surround: a message says so; other unknown commands: E492",
        Vim,
    ),
    // ---- COMMAND and search lines ----
    b(
        Line,
        &[code(C::Enter)],
        "Enter",
        "run the command / jump to the first match",
        Submit,
    ),
    b(
        Line,
        &[code(C::Esc), ctrl('c')],
        "Esc",
        "cancel",
        CancelLine,
    ),
    b(Line, &[code(C::Left)], "", "", Left),
    b(Line, &[code(C::Right)], "", "", Right),
    b(Line, &[ctrl('a'), code(C::Home)], "", "", LineHome),
    b(Line, &[ctrl('e'), code(C::End)], "", "", LineEnd),
    b(Line, &[alt('b'), ctrl_code(C::Left)], "", "", WordLeft),
    b(Line, &[alt('f'), ctrl_code(C::Right)], "", "", WordRight),
    b(
        Line,
        &[code(C::Backspace)],
        "Backspace",
        "delete; on an empty line, cancel",
        Backspace,
    ),
    b(Line, &[code(C::Delete)], "", "", DeleteForward),
    b(Line, &[ctrl('w')], "", "", DeleteWordBack),
    b(Line, &[ctrl('u')], "", "", DeleteToStart),
    b(Line, &[ctrl('k')], "", "", DeleteToEnd),
    // ---- command menu ----
    b(
        Menu,
        &[code(C::Tab), code(C::Down), ctrl('n')],
        "Tab / Down / Ctrl-N",
        "next entry",
        MenuNext,
    ),
    b(
        Menu,
        &[code(C::BackTab), code(C::Up), ctrl('p')],
        "Shift-Tab / Up / Ctrl-P",
        "previous entry",
        MenuPrev,
    ),
    b(
        Menu,
        &[code(C::Enter)],
        "Enter",
        "accept; runs the command if it takes no argument",
        MenuAccept,
    ),
    b(Menu, &[code(C::Esc)], "Esc", "close the menu", MenuClose),
    // ---- picker ----
    b(
        Picker,
        &[code(C::Tab), code(C::Down), ctrl('n')],
        "Tab / Down / Ctrl-N",
        "next choice",
        PickerNext,
    ),
    b(
        Picker,
        &[code(C::BackTab), code(C::Up), ctrl('p')],
        "Shift-Tab / Up / Ctrl-P",
        "previous choice",
        PickerPrev,
    ),
    b(
        Picker,
        &[code(C::PageDown)],
        "PageDown",
        "a page down",
        PickerPageDown,
    ),
    b(
        Picker,
        &[code(C::PageUp)],
        "PageUp",
        "a page up",
        PickerPageUp,
    ),
    b(
        Picker,
        &[code(C::Enter)],
        "Enter",
        "run the command with the selected value",
        PickerAccept,
    ),
    b(
        Picker,
        &[code(C::Esc), ctrl('c')],
        "Esc",
        "cancel",
        PickerCancel,
    ),
    b(
        Picker,
        &[code(C::Backspace)],
        "Backspace",
        "delete a filter character",
        Backspace,
    ),
    b(
        Picker,
        &[ctrl('u')],
        "Ctrl-U",
        "clear the filter",
        DeleteToStart,
    ),
    // ---- approvals ----
    b(Approval, &[k('y')], "y", "yes, this once", Yes),
    b(
        Approval,
        &[k('a')],
        "a",
        "yes, always here (shows the rule; press again to apply)",
        AlwaysHere,
    ),
    b(
        Approval,
        &[k('A')],
        "A",
        "yes, always everywhere (shows the rule; press again to apply)",
        AlwaysEverywhere,
    ),
    b(Approval, &[k('n')], "n", "no", No),
    b(
        Approval,
        &[k('N')],
        "N",
        "no, never (shows the rule; press again to apply)",
        Never,
    ),
    b(
        Approval,
        &[k('o')],
        "o",
        "open a truncated command in full",
        OpenFull,
    ),
    b(Approval, &[k(']')], "]", "next approval", NextApproval),
    b(Approval, &[k('[')], "[", "previous approval", PrevApproval),
    // ---- overlays ----
    b(
        Overlay,
        &[k('q'), code(C::Esc)],
        "q / Esc",
        "close",
        CloseOverlay,
    ),
    b(
        Overlay,
        &[k('j'), code(C::Down)],
        "j / Down",
        "scroll down",
        OverlayDown,
    ),
    b(
        Overlay,
        &[k('k'), code(C::Up)],
        "k / Up",
        "scroll up",
        OverlayUp,
    ),
    b(
        Overlay,
        &[ctrl('f'), code(C::PageDown), k(' ')],
        "PageDown",
        "",
        OverlayPageDown,
    ),
    b(
        Overlay,
        &[ctrl('b'), code(C::PageUp)],
        "PageUp",
        "",
        OverlayPageUp,
    ),
    b(
        Overlay,
        &[ctrl('d')],
        "Ctrl-D / Ctrl-U",
        "half a page down / up",
        OverlayHalfDown,
    ),
    b(Overlay, &[ctrl('u')], "Ctrl-U", "", OverlayHalfUp),
    sq(
        Overlay,
        &[k('g'), k('g')],
        "gg / G",
        "top / bottom",
        OverlayTop,
    ),
    b(Overlay, &[k('G')], "G", "", OverlayBottom),
    b(
        Overlay,
        &[k('w')],
        "w",
        "agatho: next window (turn, hour, day, week, all)",
        AgathoWindow,
    ),
    b(Overlay, &[k('r')], "r", "agatho: refresh", AgathoRefresh),
    b(
        Overlay,
        &[k('y')],
        "y",
        "agatho: copy the report as JSON",
        AgathoCopy,
    ),
    // ---- /permissions overlay ----
    b(
        Perms,
        &[k('m')],
        "m",
        "change the mode (on an opened folder: its mode; else mode, then folder or system)",
        PermMode,
    ),
    b(
        Perms,
        &[k('a')],
        "a",
        "add a rule (action, match, decision, scope)",
        PermAdd,
    ),
    b(Perms, &[k('e')], "e", "edit the selected rule", PermEdit),
    sq(
        Perms,
        &[k('d'), k('d')],
        "dd",
        "delete the selected rule",
        PermDelete,
    ),
    b(
        Perms,
        &[k('x')],
        "x",
        "close the selected opened folder",
        PermClose,
    ),
    b(Perms, &[k('u')], "u", "undo the last change here", PermUndo),
    b(Perms, &[k('l')], "l", "the audit log", PermLog),
    b(
        Perms,
        &[k('j'), code(C::Down)],
        "j / k",
        "select the next / previous row",
        PermNext,
    ),
    b(Perms, &[k('k'), code(C::Up)], "", "", PermPrev),
    sq(
        Perms,
        &[k('g'), k('g')],
        "gg / G",
        "first / last row",
        PermTop,
    ),
    b(Perms, &[k('G')], "", "", PermBottom),
    b(
        Perms,
        &[k('q'), code(C::Esc)],
        "q / Esc",
        "close",
        CloseOverlay,
    ),
    // ---- confirmation prompts ----
    b(
        Confirm,
        &[code(C::Enter)],
        "Enter",
        "confirm what is typed (dangerzone: the word, exactly)",
        Submit,
    ),
    b(
        Confirm,
        &[code(C::Esc), ctrl('c')],
        "Esc",
        "cancel (nothing changes)",
        CancelSecret,
    ),
    // ---- secret entry ----
    b(Secret, &[code(C::Enter)], "Enter", "store the key", Submit),
    b(
        Secret,
        &[code(C::Esc), ctrl('c')],
        "Esc",
        "cancel (nothing is kept)",
        CancelSecret,
    ),
    b(
        Secret,
        &[code(C::Backspace)],
        "Backspace",
        "remove a bullet",
        Backspace,
    ),
];

/// Result of looking a key sequence up in one scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookup {
    Act(Act),
    /// A longer binding starts with this sequence.
    Pending,
    None,
}

pub fn lookup(scope: Scope, seq: &[Key]) -> Lookup {
    let mut pending = false;
    for binding in KEYMAP.iter().filter(|b| b.scope == scope) {
        if binding.seq {
            if binding.keys == seq {
                return Lookup::Act(binding.act);
            }
            if seq.len() == 1 && binding.keys[0] == seq[0] {
                pending = true;
            }
        } else if seq.len() == 1 && binding.keys.contains(&seq[0]) {
            return Lookup::Act(binding.act);
        }
    }
    if pending {
        Lookup::Pending
    } else {
        Lookup::None
    }
}

/// The rows of a scope that carry help text, in table order.
pub fn help_rows(scope: Scope) -> impl Iterator<Item = &'static Binding> {
    KEYMAP
        .iter()
        .filter(move |b| b.scope == scope && !b.label.is_empty() && !b.desc.is_empty())
}

pub const HELP_SCOPES: &[Scope] = &[
    Scope::Insert,
    Scope::Normal,
    Scope::Motion,
    Scope::Visual,
    Scope::Edit,
    Scope::Leave,
    Scope::Line,
    Scope::Menu,
    Scope::Picker,
    Scope::Approval,
    Scope::Overlay,
    Scope::Perms,
    Scope::Secret,
    Scope::Confirm,
];

/// One line of the generated help text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelpLine {
    Heading(String),
    Row { keys: String, desc: String },
    Blank,
}

/// The key help, generated from [`KEYMAP`] (the commands are appended by the caller).
pub fn help_text() -> Vec<HelpLine> {
    let mut out = Vec::new();
    for scope in HELP_SCOPES {
        out.push(HelpLine::Heading(scope.title().to_string()));
        for row in help_rows(*scope) {
            out.push(HelpLine::Row {
                keys: row.label.to_string(),
                desc: row.desc.to_string(),
            });
        }
        out.push(HelpLine::Blank);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequences_and_alternatives_resolve() {
        assert_eq!(lookup(Scope::Normal, &[k('g')]), Lookup::Pending);
        assert_eq!(
            lookup(Scope::Motion, &[k('g'), k('g')]),
            Lookup::Act(Act::Vim)
        );
        assert_eq!(
            lookup(Scope::Normal, &[k('z'), k('a')]),
            Lookup::Act(Act::Vim)
        );
        assert_eq!(
            lookup(Scope::Normal, &[code(KeyCode::Tab)]),
            Lookup::Act(Act::ToggleFold)
        );
        assert_eq!(lookup(Scope::Normal, &[k('g'), k('x')]), Lookup::None);
        assert_eq!(
            lookup(Scope::Insert, &[code(KeyCode::Home)]),
            Lookup::Act(Act::LineHome)
        );
        assert_eq!(
            lookup(Scope::Insert, &[ctrl('a')]),
            Lookup::Act(Act::LineHome)
        );
        assert_eq!(
            lookup(Scope::Leave, &[k('Z'), k('Z')]),
            Lookup::Act(Act::Vim)
        );
    }

    #[test]
    fn shift_is_dropped_for_characters_only() {
        let ev = KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT);
        assert_eq!(Key::norm(ev), k('A'));
        let ev = KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT);
        assert_eq!(Key::norm(ev), shift_code(KeyCode::Enter));
    }
}
