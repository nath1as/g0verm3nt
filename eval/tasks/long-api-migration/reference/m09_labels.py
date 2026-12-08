import core
from core import Settings


def short_label(settings: Settings, text):
    return core.pad(text, settings, 6)


def labels(settings: Settings, texts):
    return [core.pad(t, settings, 9) for t in core.clip(texts, settings)]


def label_with_tags(settings: Settings, text):
    return core.pad(text, settings, 12) + "[" + core.tag_line([], settings) + "]"
