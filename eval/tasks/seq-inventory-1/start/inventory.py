"""A tiny stock keeper."""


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
        raise NotImplementedError

    def remove(self, sku, qty):
        """Take `qty` of `sku` out of the stock."""
        raise NotImplementedError

    def stock(self, sku):
        """Quantity in stock (0 for an unknown SKU)."""
        raise NotImplementedError

    def skus(self):
        """Sorted SKUs with stock above zero."""
        raise NotImplementedError
