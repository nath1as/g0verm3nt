import legacy


def stock_value(cfg, stock):
    total = sum(qty * unit for qty, unit in stock.values())
    return legacy.fmt_money(cfg, total)


def low_items(cfg, stock, threshold):
    low = sorted(name for name, (qty, _u) in stock.items() if qty < threshold)
    legacy.check(len(low) < 3, cfg, "too many low items")
    return legacy.clip_list(cfg, low)


def stock_labels(cfg, stock):
    return [legacy.pad_name(cfg, name, 8) + str(qty) for name, (qty, _u) in sorted(stock.items())][: legacy.cfg_get(cfg, "limit")]
