"""Drive golem as the daemon's effector client through a pty.

Usage: python3 -I drive_golem_effects.py GOLEM_BIN SOCKET WORKSPACE EXPECT_FILE OUTFILE

Starts golem attached to a daemon that runs its tools on the client (`effector = "client"`),
types a prompt, waits until EXPECT_FILE (a path inside WORKSPACE written by the model through
the daemon's tools) holds what the model wrote and the scripted final reply is on screen. The
model's run: a harmless command (golem runs it confined, in auto mode, without asking), a write
under .git (asked about: the driver answers the box with `y`) and the overwrite of EXPECT_FILE.
Then it opens `/permissions` (must say `auto`), runs `/undo` (EXPECT_FILE must be restored) and
quits with `:q`. Writes every row the emulated screen showed to OUTFILE, prints one PASS/FAIL line
per expectation and exits non-zero if one fails. Dependency-free.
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
FINAL_REPLY = "wrote it for you"
WRITTEN = "written on the client machine\n"
ORIGINAL = "original\n"


def read(path):
    try:
        with open(path) as f:
            return f.read()
    except OSError:
        return None


def main():
    golem, sock, workspace, expect_file, outfile = sys.argv[1:6]
    pid, fd = pty.fork()
    if pid == 0:
        fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
        os.environ["TERM"] = "xterm-256color"
        os.execv(golem, [golem, "--socket", sock, "--workspace", workspace])

    screen = vt.Screen(COLS, ROWS)
    answered = []
    offered = []
    last_answer = [0.0]

    def pump(seconds, until=None):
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
            # An approval box is answered from NORMAL mode only: Esc first, then wait out the
            # box's 400 ms guard window, then `y`.
            if "Approval needed" in screen.text() and time.time() - last_answer[0] > 3:
                last_answer[0] = time.time()
                answered.append(screen.text())
                os.write(fd, b"\x1b")
                # Wait out the guard window while reading what the box shows in NORMAL mode.
                until_t = time.time() + 0.8
                while time.time() < until_t:
                    r, _, _ = select.select([fd], [], [], 0.1)
                    if r:
                        screen.feed(os.read(fd, 65536))
                offered.append(screen.text())
                os.write(fd, b"y")
                time.sleep(0.3)
                os.write(fd, b"i")  # back to INSERT
            if until and until():
                return

    def shown():
        return screen.everything()

    pump(2.0, lambda: "tools run on this machine" in shown())
    os.write(fd, b"i")  # golem starts in NORMAL mode: `i` goes to the prompt
    pump(0.3)
    os.write(fd, b"please write the file\r")
    pump(20, lambda: read(expect_file) == WRITTEN and FINAL_REPLY in shown())
    written_seen = read(expect_file) == WRITTEN
    os.write(fd, b"\x1b")  # INSERT -> NORMAL
    pump(0.6)
    # `/permissions`: the mode in force, in words.
    os.write(fd, b":permissions\r")
    pump(5, lambda: "works within this folder" in screen.text())
    perms_screen = screen.text()
    os.write(fd, b"q")  # closes the overlay
    pump(0.5)
    # `/undo`: restores the file the model overwrote.
    os.write(fd, b":undo\r")
    pump(8, lambda: read(expect_file) == ORIGINAL)
    pump(0.5)
    restored = read(expect_file) == ORIGINAL
    os.write(fd, b":q\r")
    pump(1.5)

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

    text = shown()
    with open(outfile, "w") as f:
        f.write(text)
    results = [
        ("golem attached as the effector client", "tools run on this machine" in text),
        ("the model's file held what the model wrote before /undo", written_seen),
        ("the final reply is shown", FINAL_REPLY in text),
        (
            "exactly one guard question: the write under .git (the command and the file write needed none)",
            len(answered) == 1 and ".git/smoke_marker" in answered[0] and "write file" in answered[0],
        ),
        (
            "the box offered yes once, always here, always everywhere, no and never",
            bool(offered)
            and all(w in offered[0] for w in ("y yes once", "a always here", "A always everywhere", "n no", "N never")),
        ),
        (
            "/permissions says auto in the words of ownership, with no DANGERZONE block",
            "auto · works within this folder" in perms_screen and "DANGERZONE" not in text,
        ),
        ("/undo restored the file the model overwrote", restored),
        ("exits on :q", exited),
    ]
    for label, ok in results:
        print(f"{'PASS' if ok else 'FAIL'}: effects pty: {label}")
    sys.exit(0 if all(ok for _, ok in results) else 1)


if __name__ == "__main__":
    main()
