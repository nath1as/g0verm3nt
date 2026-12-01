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
    Normal,
    /// The `:` command line and the `/` search line.
    Line,
    /// The command menu above the input box.
    Menu,
    /// The picker: a command run without its argument lists the choices.
    Picker,
    /// The approval box (NORMAL mode only).
    Approval,
    Overlay,
    Secret,
}

impl Scope {
    pub fn title(self) -> &'static str {
        match self {
            Scope::Insert => "INSERT (typing goes to the input box)",
            Scope::Normal => "NORMAL (the keyboard drives the transcript)",
            Scope::Line => "COMMAND (:) and search (/) lines",
            Scope::Menu => "Command menu (opens on / at the start of the input)",
            Scope::Picker => "Picker (a command run without its argument; type to filter)",
            Scope::Approval => "Approvals (NORMAL mode only)",
            Scope::Overlay => "Overlays",
            Scope::Secret => "Secret entry (SECRET)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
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
    // NORMAL
    ScrollDown,
    ScrollUp,
    HalfDown,
    HalfUp,
    PageDown,
    PageUp,
    Top,
    Bottom,
    ClearView,
    PrevItem,
    NextItem,
    ToggleFold,
    UnfoldAll,
    FoldAll,
    Yank,
    SearchStart,
    SearchNext,
    SearchPrev,
    CommandStart,
    InsertHere,
    InsertAfter,
    InsertEnd,
    InsertStart,
    Help,
    QuitKeys,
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
    Yes,
    No,
    Always,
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
use Scope::{Approval, Insert, Line, Menu, Normal, Overlay, Picker, Secret};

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
        "close the menu, otherwise NORMAL mode",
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
    // ---- NORMAL ----
    b(
        Normal,
        &[k('j'), code(C::Down)],
        "j / Down",
        "scroll a line down",
        ScrollDown,
    ),
    b(
        Normal,
        &[k('k'), code(C::Up)],
        "k / Up",
        "scroll a line up",
        ScrollUp,
    ),
    b(Normal, &[ctrl('d')], "Ctrl-D", "half a page down", HalfDown),
    b(Normal, &[ctrl('u')], "Ctrl-U", "half a page up", HalfUp),
    b(
        Normal,
        &[ctrl('f'), code(C::PageDown)],
        "Ctrl-F / PageDown",
        "a page down",
        PageDown,
    ),
    b(
        Normal,
        &[ctrl('b'), code(C::PageUp)],
        "Ctrl-B / PageUp",
        "a page up",
        PageUp,
    ),
    sq(
        Normal,
        &[k('g'), k('g')],
        "gg",
        "top of the transcript",
        Top,
    ),
    b(
        Normal,
        &[k('G')],
        "G",
        "bottom (resumes following new output)",
        Bottom,
    ),
    b(
        Normal,
        &[ctrl('l')],
        "Ctrl-L",
        "clear the view (history stays; scroll up to see it)",
        ClearView,
    ),
    b(Normal, &[k('{')], "{", "select the previous item", PrevItem),
    b(Normal, &[k('}')], "}", "select the next item", NextItem),
    sq(
        Normal,
        &[k('z'), k('a')],
        "za / Tab",
        "fold or unfold the selected item",
        ToggleFold,
    ),
    b(Normal, &[code(C::Tab)], "Tab", "", ToggleFold),
    sq(Normal, &[k('z'), k('R')], "zR", "unfold all", UnfoldAll),
    sq(Normal, &[k('z'), k('M')], "zM", "fold all", FoldAll),
    sq(
        Normal,
        &[k('y'), k('y')],
        "yy",
        "copy the selected item (OSC 52)",
        Yank,
    ),
    b(Normal, &[k('/')], "/", "search the transcript", SearchStart),
    b(Normal, &[k('n')], "n", "next match", SearchNext),
    b(Normal, &[k('N')], "N", "previous match", SearchPrev),
    b(Normal, &[k(':')], ":", "COMMAND mode", CommandStart),
    b(Normal, &[k('i')], "i", "INSERT mode", InsertHere),
    b(Normal, &[k('a')], "a", "", InsertAfter),
    b(Normal, &[k('A')], "A", "", InsertEnd),
    b(
        Normal,
        &[k('I')],
        "I",
        "INSERT mode, cursor at the start",
        InsertStart,
    ),
    b(Normal, &[k('?')], "?", "this help", Help),
    sq(Normal, &[k('Z'), k('Z')], "ZZ", "quit", QuitKeys),
    b(
        Normal,
        &[code(C::Esc)],
        "Esc",
        "clear the search highlight and a pending key",
        Escape,
    ),
    b(Normal, &[ctrl('c')], "Ctrl-C", "press twice to quit", CtrlC),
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
    b(Approval, &[k('y')], "y", "yes", Yes),
    b(Approval, &[k('n')], "n", "no", No),
    b(
        Approval,
        &[k('A')],
        "A",
        "yes, always for this command (commands only)",
        Always,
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
    b(Overlay, &[k('g')], "g", "", OverlayTop),
    b(Overlay, &[k('G')], "G", "", OverlayBottom),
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
    Scope::Line,
    Scope::Menu,
    Scope::Picker,
    Scope::Approval,
    Scope::Overlay,
    Scope::Secret,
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
            lookup(Scope::Normal, &[k('g'), k('g')]),
            Lookup::Act(Act::Top)
        );
        assert_eq!(
            lookup(Scope::Normal, &[k('z'), k('a')]),
            Lookup::Act(Act::ToggleFold)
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
            lookup(Scope::Normal, &[k('Z'), k('Z')]),
            Lookup::Act(Act::QuitKeys)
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
