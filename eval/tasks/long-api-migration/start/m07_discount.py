import legacy

from m06_tax import tax_due


def discounted(cfg, price, percent):
    cut = price * percent / 100
    return legacy.fmt_money(cfg, price - cut)


def discount_share(cfg, price, paid):
    return legacy.ratio(cfg, price, price - paid)


def total_with_tax(cfg, price, percent, rate):
    cut = price * percent / 100
    return legacy.fmt_money(cfg, price - cut), tax_due(cfg, price - cut, rate)
