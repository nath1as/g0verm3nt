"""Drive golem's masked provider-key entry through a pty (docs/specs/PROVIDERS.md section 4).

Usage: python3 -I drive_golem_provider.py GOLEM_BIN SOCKET OUTFILE

The keys come from the environment (never argv): SMOKE_KEY is the right one, SMOKE_WRONG_KEY
one the mock refuses. Steps: a key given as an argument is refused without being echoed; a
wrong key is typed at the masked prompt and rejected; the right key is accepted and a turn then
succeeds; `/provider` lists the vault source; finally `golem provider set` is run on a terminal
and must refuse. Writes the ANSI-stripped output to OUTFILE (which run.sh greps for the keys),
prints one PASS/FAIL line per expectation and exits non-zero if any fails. Dependency-free.
"""

import fcntl
import importlib.util
import os
import pty
import re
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
ARG_TOKEN = "argform-token-0123456789"


def strip(raw):
    return re.sub(rb"\x1b\[[0-9;?]*[A-Za-z]", b" ", raw).decode("utf-8", "replace")


class Session:
    def __init__(self, argv):
        pid, fd = pty.fork()
        if pid == 0:
            fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
            os.environ["TERM"] = "xterm-256color"
            for name in ("SMOKE_KEY", "SMOKE_WRONG_KEY"):
                os.environ.pop(name, None)
            os.execv(argv[0], argv)
        self.pid, self.fd, self.chunks = pid, fd, []
        self.screen = vt.Screen(COLS, ROWS)

    def pump(self, seconds):
        end = time.time() + seconds
        while time.time() < end:
            ready, _, _ = select.select([self.fd], [], [], 0.1)
            if ready:
                try:
                    data = os.read(self.fd, 65536)
                except OSError:
                    return
                if not data:
                    return
                self.chunks.append(data)
                self.screen.feed(data)

    def send(self, text, wait):
        os.write(self.fd, text.encode())
        self.pump(wait)

    def raw(self):
        return b"".join(self.chunks)

    def finish(self):
        for _ in range(30):
            done, status = os.waitpid(self.pid, os.WNOHANG)
            if done:
                return os.waitstatus_to_exitcode(status)
            time.sleep(0.1)
        os.kill(self.pid, 9)
        os.waitpid(self.pid, 0)
        return None


def main():
    golem, sock, outfile = sys.argv[1:4]
    key, wrong = os.environ["SMOKE_KEY"], os.environ["SMOKE_WRONG_KEY"]
    results = []

    def check(label, ok):
        results.append((label, bool(ok)))

    s = Session([golem, "--socket", sock])
    s.pump(1.5)

    scr = s.screen

    # golem starts in NORMAL mode: `i` goes to the prompt.
    s.send("i", 0.3)

    # 1. A key as a command argument is refused and not echoed back.
    s.send(f"/provider add synthetic {ARG_TOKEN}", 0.5)
    mark = len(s.raw())
    s.send("\r", 1.0)
    check("argument form is refused with an explanation", "cannot be given as a command argument" in scr.everything())
    check("the refused argument is not on the screen after Enter", ARG_TOKEN not in scr.text())
    check("the refused argument is not echoed in the output after Enter", ARG_TOKEN not in strip(s.raw()[mark:]))

    # 2. Masked entry of a wrong key: bullets, never the text, then the daemon's refusal.
    s.send("/provider add synthetic\r", 0.7)
    check("prompt names the provider", "API key for synthetic:" in scr.text())
    check("the mode block reads SECRET", "SECRET" in scr.text())
    mark = len(s.raw())
    s.send(wrong, 0.7)
    typed = strip(s.raw()[mark:])
    check("typed characters are shown as bullets", "•" in scr.text() and scr.text().count("•") == len(wrong))
    check("the wrong key is not on screen while typed", wrong not in typed and wrong not in scr.everything())
    s.send("\r", 4.0)
    check("the daemon rejects the wrong key", "synthetic rejected the key (HTTP 401)" in scr.everything())

    # 3. The right key, pasted in one write.
    s.send("/login synthetic\r", 0.7)
    mark = len(s.raw())
    s.send(key, 0.7)
    check("the key is not on screen while pasted", key not in strip(s.raw()[mark:]) and key not in scr.everything())
    s.send("\r", 5.0)
    check(
        "key accepted, the configured default model is in use",
        "synthetic: key accepted, using synthetic:test-model" in scr.everything(),
    )

    # 4. A turn succeeds with no restart; /provider shows where the key comes from.
    s.send("hello after the key\r", 4.0)
    check("a turn succeeds", "Hello from mock synthetic." in scr.everything())
    s.send("/provider\r", 1.5)
    check("/provider lists the vault source", "synthetic: key from vault" in scr.everything())
    s.send("\x1b", 0.6)
    s.send(":q\r", 1.5)
    exited = s.finish() is not None
    check("exits on :q", exited)

    # 5. `golem provider set` on a terminal refuses.
    cli = Session([golem, "provider", "set", "synthetic", "--socket", sock])
    cli.pump(1.5)
    code = cli.finish()
    out = strip(cli.raw())
    check("`golem provider set` refuses a terminal on stdin", code not in (0, None) and "refusing to read a key from a terminal" in out)

    text = s.screen.everything() + "\n" + out
    with open(outfile, "w") as f:
        f.write(text)
    raw_all = s.raw() + cli.raw()
    check("neither key appears anywhere in the captured output", key.encode() not in raw_all and wrong.encode() not in raw_all)

    for label, ok in results:
        print(f"{'PASS' if ok else 'FAIL'}: pty: {label}")
    sys.exit(0 if all(ok for _, ok in results) else 1)


if __name__ == "__main__":
    main()
