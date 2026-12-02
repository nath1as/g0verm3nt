"""A tiny stock keeper."""
import json


class InventoryError(Exception):
    """Every error of this module."""


def _norm(sku):
    sku = str(sku).strip().upper()
    if not sku:
        raise InventoryError("empty SKU")
    return sku


def _check_qty(qty):
    if isinstance(qty, bool) or not isinstance(qty, int) or qty < 1:
        raise InventoryError(f"bad quantity: {qty!r}")


class Inventory:
    def __init__(self):
        self._items = {}

    def add(self, sku, qty):
        """Add `qty` of `sku` to the stock."""
        sku = _norm(sku)
        _check_qty(qty)
        self._items[sku] = self._items.get(sku, 0) + qty

    def remove(self, sku, qty):
        """Take `qty` of `sku` out of the stock."""
        sku = _norm(sku)
        _check_qty(qty)
        have = self._items.get(sku, 0)
        if qty > have:
            raise InventoryError(f"not enough {sku}: in stock {have}, asked {qty}")
        self._items[sku] = have - qty

    def stock(self, sku):
        """Quantity in stock (0 for an unknown SKU)."""
        return self._items.get(_norm(sku), 0)

    def skus(self):
        """Sorted SKUs with stock above zero."""
        return sorted(s for s, q in self._items.items() if q > 0)
