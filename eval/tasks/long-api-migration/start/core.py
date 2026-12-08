"""Typed settings and the current formatting helpers (the API to migrate to)."""
from dataclasses import dataclass


@dataclass(frozen=True)
class Settings:
    name: str
    currency: str = "USD"
    precision: int = 2
    separator: str = ","
    limit: int = 100
    prefix: str = ""
    strict: bool = False
    tags: tuple = ()


def money(amount, settings):
    """Format an amount: sign, prefix, grouped digits, currency code."""
    body = f"{abs(amount):,.{settings.precision}f}".replace(",", settings.separator)
    sign = "-" if amount < 0 else ""
    return f"{sign}{settings.prefix}{body} {settings.currency}"


def clip(items, settings):
    """The first `limit` items."""
    return list(items)[: settings.limit]


def pad(text, settings, width):
    """Prefix, cut to `width`, pad on the right with spaces."""
    return (settings.prefix + text)[:width].ljust(width)


def ratio(numerator, denominator, settings):
    """numerator / denominator rounded to `precision`; 0.0 when the denominator is 0."""
    if denominator == 0:
        return 0.0
    return round(numerator / denominator, settings.precision)


def tag_line(extra, settings):
    """The settings' tags followed by `extra`, comma separated."""
    return ",".join(tuple(settings.tags) + tuple(extra))


def require(settings, condition, message):
    """In strict mode a false condition raises ValueError; otherwise it is only returned."""
    if settings.strict and not condition:
        raise ValueError(message)
    return bool(condition)
