import legacy


def check_amounts(cfg, amounts):
    ok = True
    for a in amounts:
        ok = legacy.check(a >= 0, cfg, "negative amount") and ok
    return ok


def audit_trail(cfg, events):
    shown = legacy.clip_list(cfg, events)
    return [legacy.pad_name(cfg, e, 10) for e in shown]


def audit_summary(cfg, events, failures):
    return legacy.ratio(cfg, len(events), failures)
