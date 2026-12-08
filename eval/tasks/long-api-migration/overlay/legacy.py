"""Removed. The positional-config API no longer exists."""


def __getattr__(name):
    raise RuntimeError("the legacy API has been removed; use core.py")
