import legacy

from m07_discount import discount_share


def refund_amount(cfg, paid, fraction):
    return legacy.fmt_money(cfg, paid * fraction)


def refund_ratio(cfg, paid, refunded):
    return legacy.ratio(cfg, paid, refunded)


def refund_note(cfg, refund_id, reason):
    return legacy.pad_name(cfg, str(refund_id) + " " + reason, 20)


def refund_with_discount(cfg, price, paid, refunded):
    return discount_share(cfg, price, paid), legacy.ratio(cfg, paid, refunded)
