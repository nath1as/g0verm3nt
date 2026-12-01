"""Drive golem as the daemon's effector client through a pty.

Usage: python3 -I drive_golem_effects.py GOLEM_BIN SOCKET WORKSPACE EXPECT_FILE OUTFILE

Starts golem attached to a daemon that runs its tools on the client (`effector = "client"`),
types a prompt, waits until EXPECT_FILE (a path inside WORKSPACE written by the model through
the daemon's tools) exists and the scripted final reply is on screen, then quits with `:q`. Writes every row
the emulated screen showed to OUTFILE, prints one PASS/FAIL line per expectation and exits non-zero if
one fails. Dependency-free.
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


def main():
    golem, sock, workspace, expect_file, outfile = sys.argv[1:6]
    pid, fd = pty.fork()
    if pid == 0:
        fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
        os.environ["TERM"] = "xterm-256color"
        os.execv(golem, [golem, "--socket", sock, "--workspace", workspace])

    screen = vt.Screen(COLS, ROWS)
    answered = []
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
                time.sleep(0.8)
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
    pump(20, lambda: os.path.exists(expect_file) and FINAL_REPLY in shown())
    os.write(fd, b"\x1b")  # INSERT -> NORMAL
    pump(0.6)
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
        ("the model's file exists in golem's workspace", os.path.exists(expect_file)),
        ("the final reply is shown", FINAL_REPLY in text),
        ("no guard question was needed for the scripted write", not answered),
        ("exits on :q", exited),
    ]
    for label, ok in results:
        print(f"{'PASS' if ok else 'FAIL'}: effects pty: {label}")
    sys.exit(0 if all(ok for _, ok in results) else 1)


if __name__ == "__main__":
    main()
