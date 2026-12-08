import core
from core import Settings


def stock_value(settings: Settings, stock):
    total = sum(qty * unit for qty, unit in stock.values())
    return core.money(total, settings)


def low_items(settings: Settings, stock, threshold):
    low = sorted(name for name, (qty, _u) in stock.items() if qty < threshold)
    core.require(settings, len(low) < 3, "too many low items")
    return core.clip(low, settings)


def stock_labels(settings: Settings, stock):
    return [core.pad(name, settings, 8) + str(qty) for name, (qty, _u) in sorted(stock.items())][: settings.limit]
