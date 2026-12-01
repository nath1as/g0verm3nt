"""Drive the interactive golem TUI through a pty and check what it shows.

Usage: python3 -I drive_golem.py GOLEM_BIN SOCKET OUTFILE

Types a prompt, /status, an unknown command and a menu-completed /help, picks a model from the
`/model` picker (the daemon fetched its list from the mock's models endpoint), sends a second
prompt, opens `/agatho` and `/context`, then leaves INSERT mode (Esc) and quits with `:q`. The terminal output goes through a small screen emulator (vt.py): golem
redraws only the cells that changed, so assertions are on rows of the emulated screen. Writes
every row that was ever shown (plus the final screen) to OUTFILE, prints one PASS/FAIL line per
expectation and exits non-zero if any fails. Dependency-free.
"""

import fcntl
import importlib.util
import os
import pty
import select
import struct
import sys
import termios
import time


def load_vt():
    path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "vt.py")
    spec = importlib.util.spec_from_file_location("vt", path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


vt = load_vt()
COLS, ROWS = 100, 30

MUST_CONTAIN = [
    ("typed prompt is shown", "> ping from pty"),
    ("pushed model reply is shown", "Hello from mock synthetic."),
    ("unknown command is rejected locally", "unknown command: /nope"),
    ("generated help lists commands", "/intentions"),
    ("the status line shows the mode", "INSERT"),
]
MUST_NOT_CONTAIN = [("no reconnect banner", "reconnecting")]

PICKED = "synthetic:mock-live-beta"


def main():
    golem, sock, outfile = sys.argv[1:4]
    pid, fd = pty.fork()
    if pid == 0:
        fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
        os.environ["TERM"] = "xterm-256color"
        os.execv(golem, [golem, "--socket", sock])

    screen = vt.Screen(COLS, ROWS)

    def pump(seconds):
        end = time.time() + seconds
        while time.time() < end:
            ready, _, _ = select.select([fd], [], [], 0.1)
            if ready:
                try:
                    data = os.read(fd, 65536)
                except OSError:
                    return
                if not data:
                    return
                screen.feed(data)

    def send(text, wait):
        os.write(fd, text.encode())
        pump(wait)

    checks = []
    pump(1.5)
    send("i", 0.3)  # golem starts in NORMAL mode: `i` goes to the prompt
    send("ping from pty\r", 4)
    send("/status\r", 1.5)
    send("/nope\r", 1.0)
    send("/he", 0.5)
    send("\t", 0.3)  # the menu: Tab moves within it, it must not break anything
    send("\r", 1.0)

    # The model picker: `/model` + Enter lists the daemon's models, live ones included.
    send("/model\r", 3.0)
    picker_screen = screen.text()
    checks.append(("/model opens a picker titled with the command", "── /model" in picker_screen))
    checks.append(("the picker lists built-in models", "synthetic:syn:small:text" in picker_screen))
    checks.append(("the picker has its filter edge", "type to filter" in picker_screen))
    # The live ids sit after the built-in ones (below the fold of a half-screen picker).
    send("mock-live", 0.6)
    filtered = screen.text()
    checks.append(("the picker lists models from the mock's live catalogue", "mock-live-alpha" in filtered and "mock-live-beta" in filtered))
    send("-beta", 0.6)
    checks.append(("typing filters the picker", "filter: mock-live-beta" in screen.text() and "mock-live-alpha" not in screen.text()))
    send("\r", 1.5)
    after = screen.text()
    status_rows = [l for l in after.splitlines() if l.startswith(" INSERT")]
    checks.append(("the picker closed", "── /model" not in after))
    checks.append(("the status line shows the chosen model", any(PICKED in l for l in status_rows)))
    send("ping after model\r", 4)

    # /agatho opens the measurement overlay; q closes it. /context prints its block.
    send("/agatho\r", 2.0)
    agatho_screen = screen.text()
    checks.append(("/agatho opens an overlay with a COST heading", "COST" in agatho_screen))
    send("q", 0.6)
    checks.append(("q closes the agatho overlay", "COST" not in screen.text()))
    send("/context\r", 2.0)
    checks.append(("/context shows its block with an instructions row", "instructions" in screen.text()))

    send("\x1b", 0.6)  # INSERT -> NORMAL (a pause, so it is not read as Alt-<next key>)
    status_rows = [l for l in screen.text().splitlines() if l.startswith(" NORMAL")]
    checks.append(("normal mode is entered with esc", bool(status_rows)))
    send(":q\r", 1.5)

    exited = False
    for _ in range(30):
        done, _ = os.waitpid(pid, os.WNOHANG)
        if done:
            exited = True
            break
        time.sleep(0.1)
    if not exited:
        os.kill(pid, 9)
        os.waitpid(pid, 0)

    text = screen.everything()
    with open(outfile, "w") as f:
        f.write(text)

    results = [(label, needle in text) for label, needle in MUST_CONTAIN]
    results += [(label, needle not in text) for label, needle in MUST_NOT_CONTAIN]
    results += checks
    results.append(("exits on :q", exited))
    for label, ok in results:
        print(f"{'PASS' if ok else 'FAIL'}: pty: {label}")
    sys.exit(0 if all(ok for _, ok in results) else 1)


if __name__ == "__main__":
    main()
