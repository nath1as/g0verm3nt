"""Human readable sizes."""

UNITS = ["B", "KB", "MB", "GB", "TB"]


def human_size(n):
    """Bytes as text. Below 1024: "<n> B". Otherwise one decimal in the largest unit whose
    value, rounded to one decimal, is below 1024 (so 1048575 is "1.0 MB", not "1024.0 KB")."""
    if n < 1024:
        return f"{n} B"
    v = float(n)
    idx = 0
    while round(v, 1) >= 1024 and idx < len(UNITS) - 1:
        v /= 1024
        idx += 1
    return f"{v:.1f} {UNITS[idx]}"
