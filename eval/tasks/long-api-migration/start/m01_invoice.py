import legacy


def line_total(cfg, price, qty):
    return legacy.fmt_money(cfg, price * qty)


def invoice_total(cfg, prices):
    rows = legacy.clip_list(cfg, prices)
    total = sum(rows)
    return legacy.fmt_money(cfg, total)


def invoice_header(cfg, number):
    width = legacy.cfg_get(cfg, "limit")
    return legacy.pad_name(cfg, "INV-" + str(number), width * 4) + "|" + legacy.cfg_get(cfg, "name")
