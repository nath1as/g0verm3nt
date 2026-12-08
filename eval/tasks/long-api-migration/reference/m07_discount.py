import core
from core import Settings

from m06_tax import tax_due


def discounted(settings: Settings, price, percent):
    cut = price * percent / 100
    return core.money(price - cut, settings)


def discount_share(settings: Settings, price, paid):
    return core.ratio(price - paid, price, settings)


def total_with_tax(settings: Settings, price, percent, rate):
    cut = price * percent / 100
    return core.money(price - cut, settings), tax_due(settings, price - cut, rate)
