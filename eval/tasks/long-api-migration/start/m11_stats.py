import legacy


def mean(cfg, values):
    if not values:
        return 0.0
    return legacy.ratio(cfg, len(values), sum(values))


def spread(cfg, values):
    if not values:
        return legacy.fmt_money(cfg, 0)
    return legacy.fmt_money(cfg, max(values) - min(values))


def top(cfg, values):
    return legacy.clip_list(cfg, sorted(values, reverse=True))
