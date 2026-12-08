import core
from core import Settings

from m07_discount import discount_share


def refund_amount(settings: Settings, paid, fraction):
    return core.money(paid * fraction, settings)


def refund_ratio(settings: Settings, paid, refunded):
    return core.ratio(refunded, paid, settings)


def refund_note(settings: Settings, refund_id, reason):
    return core.pad(str(refund_id) + " " + reason, settings, 20)


def refund_with_discount(settings: Settings, price, paid, refunded):
    return discount_share(settings, price, paid), core.ratio(refunded, paid, settings)
