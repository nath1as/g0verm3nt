"""The inventory record: a frozen dataclass, ordered by its fields in declaration order."""
from dataclasses import dataclass, replace


@dataclass(frozen=True, order=True)
class Record:
    sku: str
    title: str
    quantity: int
    unit_price: int
    category: str


def total(r):
    """Stock value of a record in cents."""
    return r.quantity * r.unit_price


def with_quantity(r, quantity):
    return replace(r, quantity=quantity)


def with_price(r, price):
    return replace(r, unit_price=price)


def with_category(r, category):
    return replace(r, category=category)
