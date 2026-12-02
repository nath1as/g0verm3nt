"""Shipping cost of an order."""
from decimal import Decimal


def shipping_cost(order: dict) -> Decimal:
    """Cost to ship `order`, following docs/shipping-rules.md.

    `order` looks like {"country": "DE", "subtotal": "59.90",
    "items": [{"weight_kg": "0.4", "qty": 3}]}; amounts are strings. Return a Decimal with two decimals.
    """
    raise NotImplementedError
