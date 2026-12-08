import core
from core import Settings


def balance(settings: Settings, entries):
    total = 0
    for kind, amount in entries:
        total += amount if kind == "credit" else -amount
    return core.money(total, settings)


def last_entries(settings: Settings, entries):
    shown = core.clip(list(reversed(entries)), settings)
    return [f"{kind}:{amount}" for kind, amount in shown]


def credit_share(settings: Settings, entries):
    credits = sum(a for k, a in entries if k == "credit")
    everything = sum(a for _k, a in entries)
    return core.ratio(credits, everything, settings)
