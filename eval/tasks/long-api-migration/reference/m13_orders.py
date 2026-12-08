import core
from core import Settings

from m11_stats import mean


def order_total(settings: Settings, lines):
    total = sum(q * p for q, p in lines)
    return core.money(total, settings)


def average_line(settings: Settings, lines):
    return mean(settings, [q * p for q, p in lines])


def order_ids(settings: Settings, ids):
    return [core.pad("#" + str(i), settings, 7) for i in core.clip(ids, settings)]


def validate_order(settings: Settings, lines):
    core.require(settings, len(lines) > 0, "empty order")
    return core.require(settings, all(q > 0 for q, _p in lines), "bad quantity")
