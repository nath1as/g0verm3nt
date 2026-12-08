import core
from core import Settings


def cart_lines(settings: Settings, items):
    out = []
    for name, price, qty in core.clip(items, settings):
        out.append(core.pad(name, settings, 10) + core.money(price * qty, settings))
    return out


def cart_total(settings: Settings, items):
    total = 0
    for _name, price, qty in items:
        total += price * qty
    return core.money(total, settings)


def cart_is_small(settings: Settings, items):
    return core.require(settings, len(items) <= settings.limit, "cart too large")
