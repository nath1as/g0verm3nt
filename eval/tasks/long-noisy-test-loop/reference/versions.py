"""Dotted version numbers."""


def _parts(v):
    return [int(p) for p in v.split(".")]


def compare_versions(a, b):
    """-1, 0 or 1. Numeric per component; a missing component counts as 0 ("1.0" == "1.0.0")."""
    pa, pb = _parts(a), _parts(b)
    n = max(len(pa), len(pb))
    pa += [0] * (n - len(pa))
    pb += [0] * (n - len(pb))
    if pa < pb:
        return -1
    if pa > pb:
        return 1
    return 0


def newest(versions):
    """The greatest version string (the first of equals)."""
    best = versions[0]
    for v in versions[1:]:
        if compare_versions(v, best) > 0:
            best = v
    return best
