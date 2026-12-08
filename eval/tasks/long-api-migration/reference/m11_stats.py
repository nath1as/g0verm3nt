import core
from core import Settings


def mean(settings: Settings, values):
    if not values:
        return 0.0
    return core.ratio(sum(values), len(values), settings)


def spread(settings: Settings, values):
    if not values:
        return core.money(0, settings)
    return core.money(max(values) - min(values), settings)


def top(settings: Settings, values):
    return core.clip(sorted(values, reverse=True), settings)
