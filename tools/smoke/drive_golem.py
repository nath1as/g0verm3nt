"""Drive the interactive golem TUI through a pty and check what it shows.

Usage: python3 -I drive_golem.py GOLEM_BIN SOCKET OUTFILE

Types a prompt, /status, an unknown command, a tab-completed /help and /quit, writes the
ANSI-stripped screen text to OUTFILE, prints one PASS/FAIL line per expectation and exits
non-zero if any fails. Dependency-free.
"""

import os
import pty
import re
import select
import sys
import time

MUST_CONTAIN = [
    ("typed prompt is shown", "ping from pty"),
    ("pushed model reply is shown", "Hello from mock synthetic."),
    ("unknown command is rejected locally", "unknown command: /nope"),
    ("generated help lists commands", "/intentions"),
]
MUST_NOT_CONTAIN = [("no reconnect banner", "RECONNECTING")]


def main():
    golem, sock, outfile = sys.argv[1:4]
    pid, fd = pty.fork()
    if pid == 0:
        os.environ["TERM"] = "xterm-256color"
        os.execv(golem, [golem, "--socket", sock])

    chunks = []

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
                chunks.append(data)

    def send(text, wait):
        os.write(fd, text.encode())
        pump(wait)

    pump(1.5)
    send("ping from pty\r", 4)
    send("/status\r", 1.5)
    send("/nope\r", 1.0)
    send("/he\t", 0.5)
    send("\r", 1.0)
    send("/quit\r", 1.5)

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

    text = re.sub(rb"\x1b\[[0-9;?]*[A-Za-z]", b" ", b"".join(chunks)).decode("utf-8", "replace")
    with open(outfile, "w") as f:
        f.write(text)

    results = [(label, needle in text) for label, needle in MUST_CONTAIN]
    results += [(label, needle not in text) for label, needle in MUST_NOT_CONTAIN]
    results.append(("exits on /quit", exited))
    for label, ok in results:
        print(f"{'PASS' if ok else 'FAIL'}: pty: {label}")
    sys.exit(0 if all(ok for _, ok in results) else 1)


if __name__ == "__main__":
    main()
