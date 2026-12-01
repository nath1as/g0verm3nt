"""Drive golem as the daemon's effector client through a pty.

Usage: python3 -I drive_golem_effects.py GOLEM_BIN SOCKET WORKSPACE EXPECT_FILE OUTFILE

Starts golem attached to a daemon that runs its tools on the client (`effector = "client"`),
types a prompt, waits until EXPECT_FILE (a path inside WORKSPACE written by the model through
the daemon's tools) exists and the scripted final reply is on screen, then quits. Writes the
ANSI-stripped screen to OUTFILE, prints one PASS/FAIL line per expectation and exits non-zero if
one fails. Dependency-free.
"""

import os
import pty
import re
import select
import sys
import time

FINAL_REPLY = "wrote it for you"


def main():
    golem, sock, workspace, expect_file, outfile = sys.argv[1:6]
    pid, fd = pty.fork()
    if pid == 0:
        os.environ["TERM"] = "xterm-256color"
        os.execv(golem, [golem, "--socket", sock, "--workspace", workspace])

    chunks = []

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
                chunks.append(data)
            if until and until():
                return

    def screen():
        raw = b"".join(chunks)
        return re.sub(rb"\x1b\[[0-9;?]*[A-Za-z]", b" ", raw).decode("utf-8", "replace")

    pump(2.0, lambda: "tools run on this machine" in screen())
    os.write(fd, b"please write the file\r")
    pump(20, lambda: os.path.exists(expect_file) and FINAL_REPLY in screen())
    os.write(fd, b"/quit\r")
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

    text = screen()
    with open(outfile, "w") as f:
        f.write(text)
    results = [
        ("golem attached as the effector client", "tools run on this machine" in text),
        ("the model's file exists in golem's workspace", os.path.exists(expect_file)),
        ("the final reply is shown", FINAL_REPLY in text),
        ("no guard question was needed for the scripted write", "ASK " not in text),
        ("exits on /quit", exited),
    ]
    for label, ok in results:
        print(f"{'PASS' if ok else 'FAIL'}: effects pty: {label}")
    sys.exit(0 if all(ok for _, ok in results) else 1)


if __name__ == "__main__":
    main()
