"""A tiny terminal screen emulator for the pty drivers.

golem draws with a differential renderer, so the raw byte stream holds only the cells that
changed; a word can be split by cursor moves. The drivers feed the stream through this emulator
and assert on rows of the screen instead. It understands what ratatui/crossterm emit: cursor
positioning, erasing, SGR (ignored), private modes (ignored), OSC (ignored) and plain text.

`Screen.seen` accumulates every distinct non-empty row that was ever on screen, so a message
that was shown for a moment (and cleared by the next key) can still be asserted on.
"""

import re
import unicodedata

CSI = re.compile(rb"\x1b\[([0-9;?<>=]*)([ -/]*)([@-~])")
OSC = re.compile(rb"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)")


def width(ch):
    if unicodedata.combining(ch):
        return 0
    return 2 if unicodedata.east_asian_width(ch) in ("W", "F") else 1


class Screen:
    def __init__(self, cols=100, rows=30):
        self.cols, self.rows = cols, rows
        self.grid = [[" "] * cols for _ in range(rows)]
        self.x = self.y = 0
        self.pending = b""
        self.seen = {}

    def feed(self, data):
        data = self.pending + data
        self.pending = b""
        i = 0
        while i < len(data):
            b = data[i : i + 1]
            if b == b"\x1b":
                m = OSC.match(data, i)
                if m:
                    i = m.end()
                    continue
                m = CSI.match(data, i)
                if m:
                    self.csi(m.group(1).decode(), m.group(3).decode())
                    i = m.end()
                    continue
                if i + 1 >= len(data) or data[i + 1 : i + 2] in (b"[", b"]"):
                    self.pending = data[i:]  # an incomplete sequence: wait for more
                    break
                i += 2
                continue
            if b == b"\r":
                self.x = 0
            elif b == b"\n":
                self.y = min(self.y + 1, self.rows - 1)
            elif b in (b"\x07", b"\x08"):
                pass
            elif b < b"\x20":
                pass
            else:
                n = 1
                while n < 4 and (data[i] & 0xC0) == 0xC0 and i + n < len(data) and (data[i + n] & 0xC0) == 0x80:
                    n += 1
                lead = data[i]
                n = 1 if lead < 0x80 else 2 if lead < 0xE0 else 3 if lead < 0xF0 else 4
                if i + n > len(data):
                    self.pending = data[i:]
                    break
                self.put(data[i : i + n].decode("utf-8", "replace"))
                i += n
                continue
            i += 1
        self.remember()

    def put(self, ch):
        w = width(ch)
        if w == 0:
            return
        if self.x + w > self.cols:
            return
        self.grid[self.y][self.x] = ch
        for k in range(1, w):
            self.grid[self.y][self.x + k] = ""
        self.x += w

    def csi(self, params, final):
        nums = [int(p) if p.isdigit() else 0 for p in params.lstrip("?<>=").split(";")] if params else []
        n = lambda k, d=1: (nums[k] if len(nums) > k and nums[k] else d)
        if final in "Hf":
            self.y = min(n(0) - 1, self.rows - 1)
            self.x = min(n(1) - 1, self.cols - 1)
        elif final == "A":
            self.y = max(self.y - n(0), 0)
        elif final == "B":
            self.y = min(self.y + n(0), self.rows - 1)
        elif final == "C":
            self.x = min(self.x + n(0), self.cols - 1)
        elif final == "D":
            self.x = max(self.x - n(0), 0)
        elif final == "G":
            self.x = min(n(0) - 1, self.cols - 1)
        elif final == "d":
            self.y = min(n(0) - 1, self.rows - 1)
        elif final == "J":
            mode = nums[0] if nums else 0
            if mode in (2, 3):
                self.grid = [[" "] * self.cols for _ in range(self.rows)]
            elif mode == 0:
                for x in range(self.x, self.cols):
                    self.grid[self.y][x] = " "
                for y in range(self.y + 1, self.rows):
                    self.grid[y] = [" "] * self.cols
        elif final == "K":
            mode = nums[0] if nums else 0
            rng = range(self.x, self.cols) if mode == 0 else range(0, self.x + 1) if mode == 1 else range(self.cols)
            for x in rng:
                self.grid[self.y][x] = " "
        # SGR (m), modes (h/l), cursor style (q) and the rest do not change the text.

    def row_text(self, y):
        return "".join(self.grid[y]).rstrip()

    def lines(self):
        return [self.row_text(y) for y in range(self.rows)]

    def text(self):
        return "\n".join(self.lines())

    def remember(self):
        for line in self.lines():
            if line.strip():
                self.seen[line] = True

    def everything(self):
        """All rows ever shown, plus the current screen."""
        return "\n".join(list(self.seen) + self.lines())
