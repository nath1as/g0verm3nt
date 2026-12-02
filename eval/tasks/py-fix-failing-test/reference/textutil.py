"""Small text helpers."""
import re


def slugify(text: str) -> str:
    """Lower-case `text`, replace each run of non-alphanumeric characters with one dash, trim dashes."""
    text = text.lower()
    text = re.sub(r"[^a-z0-9]+", "-", text)
    return text.strip("-")


def truncate(text: str, width: int, marker: str = "...") -> str:
    """Shorten `text` to at most `width` characters, ending with `marker` when it was cut."""
    if len(text) <= width:
        return text
    return text[: width - len(marker)] + marker
