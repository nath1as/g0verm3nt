import core
from core import Settings


def line_total(settings: Settings, price, qty):
    return core.money(price * qty, settings)


def invoice_total(settings: Settings, prices):
    rows = core.clip(prices, settings)
    total = sum(rows)
    return core.money(total, settings)


def invoice_header(settings: Settings, number):
    width = settings.limit
    return core.pad("INV-" + str(number), settings, width * 4) + "|" + settings.name
