import core
from core import Settings


def check_amounts(settings: Settings, amounts):
    ok = True
    for a in amounts:
        ok = core.require(settings, a >= 0, "negative amount") and ok
    return ok


def audit_trail(settings: Settings, events):
    shown = core.clip(events, settings)
    return [core.pad(e, settings, 10) for e in shown]


def audit_summary(settings: Settings, events, failures):
    return core.ratio(failures, len(events), settings)
