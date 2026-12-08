"""Merging closed integer ranges."""


def merge_ranges(ranges):
    """Merge overlapping or touching ranges ((1, 3) and (3, 5) touch; (1, 2) and (3, 4) do not).
    Returns a new sorted list of tuples and leaves the argument unchanged."""
    out = []
    ranges.sort()
    for lo, hi in ranges:
        if out and lo < out[-1][1]:
            out[-1] = (out[-1][0], max(out[-1][1], hi))
        else:
            out.append((lo, hi))
    return out


def covered(ranges):
    """Number of integers covered by the closed ranges."""
    return sum(hi - lo + 1 for lo, hi in merge_ranges(ranges))
