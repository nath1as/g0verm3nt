import legacy


def balance(cfg, entries):
    total = 0
    for kind, amount in entries:
        total += amount if kind == "credit" else -amount
    return legacy.fmt_money(cfg, total)


def last_entries(cfg, entries):
    shown = legacy.clip_list(cfg, list(reversed(entries)))
    return [f"{kind}:{amount}" for kind, amount in shown]


def credit_share(cfg, entries):
    credits = sum(a for k, a in entries if k == "credit")
    everything = sum(a for _k, a in entries)
    return legacy.ratio(cfg, everything, credits)
