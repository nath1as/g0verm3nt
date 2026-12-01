"""Drive golem against a LOCAL-mode daemon through a pty: plain commands run without a question.

Usage: python3 -I drive_golem_local.py GOLEM_BIN SOCKET WORKSPACE OUTFILE SIBLING

The daemon runs its tools itself (`effector = "local"`, the default) and decides through the same
permission engine and files as golem. The scripted model (see mock_anthropic.py, marker
`SMOKE-TOOLS`) runs, in order: a plain command (`grep -c hello ...`: no question), `rm -rf build`
(destructive: the approval box is answered `y`), a command that uses the secret
SMOKE_TOKEN (asked about: answered `y`), then lists the parent folder (told the sandbox hides it)
and, with `ls -la` and needs=unconfined but no folder_open call, lists the sibling project the prompt names (no box: it runs confined and the folder is opened for the user's named path), reads and writes there,
then replies. The driver types the prompt, answers every
approval box it sees in the same way as drive_golem_effects.py (Esc, wait out the box's guard
window, `y`) and records what each box showed. Prints one PASS/FAIL line per expectation.
Dependency-free.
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
FINAL_REPLY = "local scenario done"


def main():
    golem, sock, workspace, outfile, sibling = sys.argv[1:6]
    pid, fd = pty.fork()
    if pid == 0:
        fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
        os.environ["TERM"] = "xterm-256color"
        os.execv(golem, [golem, "--socket", sock, "--workspace", workspace])

    screen = vt.Screen(COLS, ROWS)
    boxes = []  # the approval box as shown in NORMAL mode (all answers listed), box text only
    last_answer = [0.0]

    def feed_for(seconds):
        end = time.time() + seconds
        while time.time() < end:
            r, _, _ = select.select([fd], [], [], 0.1)
            if r:
                try:
                    data = os.read(fd, 65536)
                except OSError:
                    return
                if data:
                    screen.feed(data)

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
            if "Approval needed" in screen.text() and time.time() - last_answer[0] > 3:
                last_answer[0] = time.time()
                os.write(fd, b"\x1b")
                feed_for(0.8)  # the box's guard window
                shown = screen.text()
                start = shown.find("Approval needed")
                stop = shown.find("╰", start)
                boxes.append(shown[start:stop] if start >= 0 and stop > start else shown)
                os.write(fd, b"y")
                time.sleep(0.3)
                os.write(fd, b"i")
            if until and until():
                return

    pump(2.0)
    os.write(fd, b"i")  # golem starts in NORMAL mode: `i` goes to the prompt
    pump(0.3)
    # The user names the sibling project in the prompt: the model may then open it unasked.
    os.write(fd, f"SMOKE-TOOLS please run the checks and look at {sibling}\r".encode())
    pump(40, lambda: FINAL_REPLY in screen.everything() and len(boxes) >= 2)
    pump(1.0)
    os.write(fd, b"\x1b")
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

    text = screen.everything()
    with open(outfile, "w") as f:
        f.write(text)
    five = ("y yes once", "a always here", "A always everywhere", "n no", "N never")
    results = [
        ("the scripted turn finished (final reply shown)", FINAL_REPLY in text),
        (
            "exactly two approval boxes: the destructive command and the secret (the plain command asked nothing)",
            len(boxes) == 2,
        ),
        ("no box was about the plain command", all("grep -c hello" not in b for b in boxes)),
        ("the first box is the destructive command", bool(boxes) and "rm -rf build" in boxes[0]),
        ("the destructive box says why", bool(boxes) and "destructive" in boxes[0]),
        ("the second box is the secret, by name", len(boxes) > 1 and "SMOKE_TOKEN" in boxes[1]),
        (
            "each box offered the five answers, as golem's own guard questions do",
            len(boxes) == 2 and all(all(w in b for w in five) for b in boxes),
        ),
        (
            "the transcript told the user the sibling was opened (you named it)",
            "for this work" in text and "you named it" in text,
        ),
        ("exits on :q", exited),
    ]
    for label, ok in results:
        print(f"{'PASS' if ok else 'FAIL'}: local pty: {label}")
        if not ok and boxes:
            print("---- what the approval boxes showed:")
            for b in boxes:
                print(b)
            print("----")
            print("---- the last screen:")
            print(screen.text())
            print("----")
    sys.exit(0 if all(ok for _, ok in results) else 1)


if __name__ == "__main__":
    main()
