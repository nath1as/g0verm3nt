import legacy

from m11_stats import mean


def order_total(cfg, lines):
    total = sum(q * p for q, p in lines)
    return legacy.fmt_money(cfg, total)


def average_line(cfg, lines):
    return mean(cfg, [q * p for q, p in lines])


def order_ids(cfg, ids):
    return [legacy.pad_name(cfg, "#" + str(i), 7) for i in legacy.clip_list(cfg, ids)]


def validate_order(cfg, lines):
    legacy.check(len(lines) > 0, cfg, "empty order")
    return legacy.check(all(q > 0 for q, _p in lines), cfg, "bad quantity")
