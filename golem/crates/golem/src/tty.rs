//! POSIX raw terminal (`termios`) RAII guard, TTY detection, and window size queries.

use std::fmt;
use std::io::{self, Write};
use std::mem::MaybeUninit;

/// ANSI escape sequence switching to the terminal alternate screen buffer.
pub const ENTER_ALT_SCREEN: &str = "\x1b[?1049h";
/// ANSI escape sequence returning from the alternate screen buffer.
pub const LEAVE_ALT_SCREEN: &str = "\x1b[?1049l";
/// ANSI escape sequence hiding the terminal cursor.
pub const HIDE_CURSOR: &str = "\x1b[?25l";
/// ANSI escape sequence restoring terminal cursor visibility.
pub const SHOW_CURSOR: &str = "\x1b[?25h";

/// Terminal dimensions in character columns and rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalSize {
    pub cols: u16,
    pub rows: u16,
}

#[allow(unsafe_code)]
fn is_fd_tty(fd: libc::c_int) -> bool {
    // SAFETY: `libc::isatty` takes a plain file descriptor integer and does not
    // dereference any pointers or mutate process state.
    unsafe { libc::isatty(fd) == 1 }
}

/// Returns `true` when standard input is connected to an interactive TTY.
pub fn is_stdin_tty() -> bool {
    is_fd_tty(libc::STDIN_FILENO)
}

/// Returns `true` when standard output is connected to an interactive TTY.
pub fn is_stdout_tty() -> bool {
    is_fd_tty(libc::STDOUT_FILENO)
}

#[allow(unsafe_code)]
fn query_fd_size(fd: libc::c_int) -> Option<TerminalSize> {
    let mut ws = MaybeUninit::<libc::winsize>::uninit();
    // SAFETY: `ws` points to valid aligned storage for `libc::winsize`, and we only
    // read it after `ioctl(..., TIOCGWINSZ, ...)` succeeds by returning `0`.
    let ws = unsafe {
        if libc::ioctl(fd, libc::TIOCGWINSZ, ws.as_mut_ptr()) != 0 {
            return None;
        }
        ws.assume_init()
    };

    if ws.ws_col > 0 && ws.ws_row > 0 {
        Some(TerminalSize {
            cols: ws.ws_col,
            rows: ws.ws_row,
        })
    } else {
        None
    }
}

/// Queries the active terminal size via `TIOCGWINSZ` on stdout, falling back to stdin.
pub fn terminal_size() -> Option<TerminalSize> {
    query_fd_size(libc::STDOUT_FILENO).or_else(|| query_fd_size(libc::STDIN_FILENO))
}

#[allow(unsafe_code)]
fn get_termios(fd: libc::c_int) -> io::Result<libc::termios> {
    let mut termios = MaybeUninit::<libc::termios>::uninit();
    // SAFETY: `termios` points to valid aligned storage for `libc::termios`, which
    // `tcgetattr` initializes before returning `0`.
    let rc = unsafe { libc::tcgetattr(fd, termios.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `tcgetattr` returned `0`, guaranteeing `termios` is initialized.
    Ok(unsafe { termios.assume_init() })
}

#[allow(unsafe_code)]
fn set_termios(fd: libc::c_int, termios: &libc::termios) -> io::Result<()> {
    // SAFETY: `termios` is an initialized `libc::termios` reference passed to `tcsetattr`.
    let rc = unsafe { libc::tcsetattr(fd, libc::TCSANOW, termios) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// RAII guard placing `STDIN_FILENO` into raw input mode and restoring the saved
/// `termios` unconditionally on drop.
pub struct RawTtyGuard {
    fd: libc::c_int,
    original: libc::termios,
    alt_screen_active: bool,
}

impl fmt::Debug for RawTtyGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RawTtyGuard")
            .field("fd", &self.fd)
            .field("alt_screen_active", &self.alt_screen_active)
            .finish_non_exhaustive()
    }
}

impl RawTtyGuard {
    /// Saves the current `STDIN_FILENO` `termios` and enables raw input mode
    /// (`!(ICANON | ECHO | IEXTEN | ICRNL | IXON)`, `VMIN = 1`, `VTIME = 0`, preserving `OPOST`).
    pub fn acquire_stdin() -> io::Result<Self> {
        let fd = libc::STDIN_FILENO;
        let original = get_termios(fd)?;
        let mut raw = original;

        raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::IEXTEN);
        raw.c_iflag &= !(libc::ICRNL | libc::IXON);
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;

        set_termios(fd, &raw)?;
        Ok(Self {
            fd,
            original,
            alt_screen_active: false,
        })
    }

    /// Switches stdout to the alternate screen and hides the cursor; automatically
    /// reversed when this guard is dropped.
    pub fn enter_alt_screen(&mut self) -> io::Result<()> {
        if self.alt_screen_active {
            return Ok(());
        }
        let mut stdout = io::stdout().lock();
        stdout.write_all(ENTER_ALT_SCREEN.as_bytes())?;
        stdout.write_all(HIDE_CURSOR.as_bytes())?;
        stdout.flush()?;
        self.alt_screen_active = true;
        Ok(())
    }

    /// Explicitly leaves the alternate screen and restores the cursor if active.
    pub fn leave_alt_screen(&mut self) -> io::Result<()> {
        if !self.alt_screen_active {
            return Ok(());
        }
        self.alt_screen_active = false;
        let mut stdout = io::stdout().lock();
        stdout.write_all(SHOW_CURSOR.as_bytes())?;
        stdout.write_all(LEAVE_ALT_SCREEN.as_bytes())?;
        stdout.flush()
    }
}

impl Drop for RawTtyGuard {
    fn drop(&mut self) {
        if self.alt_screen_active {
            let mut stdout = io::stdout().lock();
            let _ = stdout.write_all(SHOW_CURSOR.as_bytes());
            let _ = stdout.write_all(LEAVE_ALT_SCREEN.as_bytes());
            let _ = stdout.flush();
            self.alt_screen_active = false;
        }
        let _ = set_termios(self.fd, &self.original);
    }
}

/// RAII guard turning terminal echo off on stdin (line mode stays on), restoring it on drop.
/// Used to read a key without showing it (`golem provider set --prompt`).
pub struct NoEchoGuard {
    fd: libc::c_int,
    original: libc::termios,
}

impl fmt::Debug for NoEchoGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NoEchoGuard")
            .field("fd", &self.fd)
            .finish_non_exhaustive()
    }
}

impl NoEchoGuard {
    pub fn acquire_stdin() -> io::Result<Self> {
        let fd = libc::STDIN_FILENO;
        let original = get_termios(fd)?;
        let mut quiet = original;
        // Keep ECHONL off too: the newline of the Enter key must not be shown either.
        quiet.c_lflag &= !(libc::ECHO | libc::ECHONL);
        set_termios(fd, &quiet)?;
        Ok(Self { fd, original })
    }
}

impl Drop for NoEchoGuard {
    fn drop(&mut self) {
        let _ = set_termios(self.fd, &self.original);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tty_probes_do_not_panic_in_headless_env() {
        let _ = is_stdin_tty();
        let _ = is_stdout_tty();
        if let Some(size) = terminal_size() {
            assert!(size.cols > 0);
            assert!(size.rows > 0);
        }
    }

    #[test]
    fn acquire_stdin_handles_non_tty_cleanly() {
        if !is_stdin_tty() {
            let err = RawTtyGuard::acquire_stdin().unwrap_err();
            assert!(err.raw_os_error().is_some());
        }
    }
}
