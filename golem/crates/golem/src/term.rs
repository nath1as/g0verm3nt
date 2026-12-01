//! Terminal setup and restore. Restoring is idempotent and runs on normal exit, on an error
//! (through [`TerminalGuard`]'s `Drop`) and on a panic (through the hook installed by
//! [`install_panic_hook`]).

use std::io::{self, Write};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::cursor::{SetCursorStyle, Show};
use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};

use crate::app::Mode;

/// Whether this process has put the terminal into the interface's state.
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Put the terminal into the interface's state: raw input, alternate screen, bracketed paste.
/// Mouse capture stays off so the terminal's own text selection keeps working.
pub fn enter() -> io::Result<()> {
    enable_raw_mode()?;
    ACTIVE.store(true, Ordering::SeqCst);
    let mut out = io::stdout();
    if let Err(e) = execute!(out, EnterAlternateScreen, EnableBracketedPaste) {
        let _ = restore();
        return Err(e);
    }
    Ok(())
}

/// Undo [`enter`]. Safe to call any number of times, from any thread.
pub fn restore() -> io::Result<()> {
    restore_to(&mut io::stdout(), &ACTIVE)
}

/// [`restore`] against any writer and flag (the seam its test uses). Does nothing when the flag
/// is already clear.
pub fn restore_to<W: Write>(out: &mut W, active: &AtomicBool) -> io::Result<()> {
    if !active.swap(false, Ordering::SeqCst) {
        return Ok(());
    }
    let written = execute!(
        out,
        DisableBracketedPaste,
        SetCursorStyle::DefaultUserShape,
        Show,
        LeaveAlternateScreen
    );
    let raw = disable_raw_mode();
    written.and(raw)
}

/// Restores the terminal when dropped.
pub struct TerminalGuard(());

impl TerminalGuard {
    pub fn enter() -> io::Result<Self> {
        enter()?;
        Ok(Self(()))
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = restore();
    }
}

/// Restore the terminal before the default panic message is printed (once per process).
pub fn install_panic_hook() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = restore();
            previous(info);
        }));
    });
}

/// The cursor shape that goes with a mode: a bar while typing, a block otherwise.
pub fn cursor_style(mode: Mode) -> SetCursorStyle {
    match mode {
        Mode::Insert | Mode::Command | Mode::Search | Mode::Secret => SetCursorStyle::SteadyBar,
        Mode::Normal => SetCursorStyle::SteadyBlock,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_is_idempotent_and_silent_when_nothing_is_active() {
        let flag = AtomicBool::new(true);
        let mut out = Vec::new();
        restore_to(&mut out, &flag).unwrap();
        let first = String::from_utf8_lossy(&out).to_string();
        assert!(
            first.contains("\x1b[?1049l"),
            "leaves the alternate screen: {first:?}"
        );
        assert!(first.contains("\x1b[?25h"), "shows the cursor");
        assert!(first.contains("\x1b[?2004l"), "ends bracketed paste");
        assert!(!flag.load(Ordering::SeqCst));
        out.clear();
        restore_to(&mut out, &flag).unwrap();
        restore_to(&mut out, &flag).unwrap();
        assert!(out.is_empty(), "a second restore must write nothing");
        // The process-wide entry point is safe to call when the terminal was never taken.
        restore().unwrap();
        restore().unwrap();
    }

    #[test]
    fn panic_hook_restores_the_terminal() {
        install_panic_hook();
        install_panic_hook();
        ACTIVE.store(true, Ordering::SeqCst);
        let _ = std::panic::catch_unwind(|| panic!("boom"));
        assert!(
            !ACTIVE.load(Ordering::SeqCst),
            "the hook must have restored the terminal"
        );
    }

    #[test]
    fn cursor_follows_the_mode() {
        assert_eq!(cursor_style(Mode::Insert), SetCursorStyle::SteadyBar);
        assert_eq!(cursor_style(Mode::Normal), SetCursorStyle::SteadyBlock);
    }
}
