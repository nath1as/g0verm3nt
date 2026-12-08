"""Greedy word wrapping."""


def wrap_text(text, width):
    """Split `text` into lines of at most `width` characters, breaking at spaces.
    A single word longer than `width` gets a line of its own."""
    lines = []
    cur = ""
    for word in text.split():
        if not cur:
            cur = word
        elif len(cur) + 1 + len(word) <= width:
            cur += " " + word
        else:
            lines.append(cur)
            cur = word
    if cur:
        lines.append(cur)
    return lines


def indent_block(lines, prefix):
    """Prefix every non-empty line."""
    return [prefix + ln if ln else ln for ln in lines]
