"""DEPRECATED positional-config API. Every call warns. Migrate callers to core.py."""
import warnings


def _warn(name):
    warnings.warn(f"legacy.{name} is deprecated; use core.py", DeprecationWarning, stacklevel=3)


def make_cfg(name, currency="USD", precision=2, separator=",", limit=100, prefix="", strict=False, tags=()):
    _warn("make_cfg")
    return {"name": name, "currency": currency, "precision": precision, "separator": separator,
            "limit": limit, "prefix": prefix, "strict": strict, "tags": tuple(tags)}


def cfg_get(cfg, key, default=None):
    _warn("cfg_get")
    return cfg.get(key, default)


def fmt_money(cfg, amount):
    _warn("fmt_money")
    body = f"{abs(amount):,.{cfg['precision']}f}".replace(",", cfg["separator"])
    sign = "-" if amount < 0 else ""
    return f"{sign}{cfg['prefix']}{body} {cfg['currency']}"


def clip_list(cfg, items):
    _warn("clip_list")
    return list(items)[: cfg["limit"]]


def pad_name(cfg, text, width):
    _warn("pad_name")
    return (cfg["prefix"] + text)[:width].ljust(width)


def ratio(cfg, denominator, numerator):
    _warn("ratio")
    if denominator == 0:
        return 0.0
    return round(numerator / denominator, cfg["precision"])


def join_tags(cfg, extra):
    _warn("join_tags")
    return ",".join(tuple(cfg["tags"]) + tuple(extra))


def check(condition, cfg, message):
    _warn("check")
    if cfg["strict"] and not condition:
        raise ValueError(message)
    return bool(condition)
