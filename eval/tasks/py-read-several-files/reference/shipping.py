"""Shipping cost of an order."""
import json
import math
from decimal import ROUND_HALF_UP, Decimal
from pathlib import Path

from regions import zone_for

_BANDS = json.loads((Path(__file__).parent / "data" / "rates.json").read_text())["bands"]


def _cents(x: Decimal) -> Decimal:
    return x.quantize(Decimal("0.01"), rounding=ROUND_HALF_UP)


def shipping_cost(order: dict) -> Decimal:
    """Cost to ship `order`, following docs/shipping-rules.md.

    `order` looks like {"country": "DE", "subtotal": "59.90",
    "items": [{"weight_kg": "0.4", "qty": 3}]}; amounts are strings. Return a Decimal with two decimals.
    """
    zone = zone_for(order["country"])
    weight = sum(Decimal(i["weight_kg"]) * i["qty"] for i in order["items"])
    if zone != "remote" and Decimal(order["subtotal"]) >= Decimal("100.00"):
        return Decimal("0.00")
    cost = None
    for band in _BANDS:
        if weight <= Decimal(str(band["up_to_kg"])):
            cost = Decimal(str(band["zones"][zone]))
            break
    if cost is None:
        last = _BANDS[-1]
        extra = math.ceil(weight - Decimal(str(last["up_to_kg"])))
        cost = Decimal(str(last["zones"][zone])) + Decimal("0.50") * extra
    if zone == "remote":
        cost += Decimal("4.00")
    return _cents(cost)
