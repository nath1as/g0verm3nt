import legacy


def cart_lines(cfg, items):
    out = []
    for name, price, qty in legacy.clip_list(cfg, items):
        out.append(legacy.pad_name(cfg, name, 10) + legacy.fmt_money(cfg, price * qty))
    return out


def cart_total(cfg, items):
    total = 0
    for _name, price, qty in items:
        total += price * qty
    return legacy.fmt_money(cfg, total)


def cart_is_small(cfg, items):
    return legacy.check(len(items) <= cfg["limit"], cfg, "cart too large")
