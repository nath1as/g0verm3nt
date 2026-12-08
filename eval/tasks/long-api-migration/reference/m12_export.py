import core
from core import Settings

from m02_cart import cart_lines


def export_rows(settings: Settings, items):
    return [core.pad(name, settings, 8) + "," + core.money(price, settings) for name, price, _q in core.clip(items, settings)]


def export_cart(settings: Settings, items):
    return "\n".join(cart_lines(settings, items))


def export_header(settings: Settings):
    return settings.name + ";" + settings.currency + ";" + core.tag_line(["export"], settings)
