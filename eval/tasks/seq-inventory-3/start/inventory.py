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

    def items(self):
        """[(sku, qty)] of every known SKU, zero stock included, sorted by SKU."""
        return sorted(self._items.items())

    def low_stock(self, threshold):
        """[(sku, qty)] of every known SKU with qty below `threshold` (zero stock included),
        sorted by quantity, then SKU."""
        return sorted(((s, q) for s, q in self._items.items() if q < threshold), key=lambda p: (p[1], p[0]))

    def save(self, path):
        """Write the inventory as JSON (see CONVENTIONS.md)."""
        with open(path, "w") as f:
            json.dump({"items": self._items}, f, sort_keys=True, indent=2)
            f.write("\n")

    @classmethod
    def load(cls, path):
        """Read an inventory written by `save`."""
        try:
            with open(path) as f:
                data = json.load(f)
            inv = cls()
            for sku, qty in data["items"].items():
                if isinstance(qty, bool) or not isinstance(qty, int) or qty < 0:
                    raise InventoryError(f"bad quantity for {sku}: {qty!r}")
                inv._items[_norm(sku)] = qty
            return inv
        except (OSError, ValueError, KeyError, TypeError, AttributeError) as e:
            raise InventoryError(f"cannot load {path}: {e}") from e
