"""The inventory record.

A record is a plain tuple (sku, title, qty, price, cat): the SKU string, a title, units in stock,
price per unit in cents and a category. Use the index constants below instead of bare numbers.
"""

SKU, TITLE, QTY, PRICE, CAT = range(5)
FIELDS = ("sku", "title", "qty", "price", "cat")


def make_record(sku, title, qty, price, cat):
    return (sku, title, qty, price, cat)


def total(r):
    """Stock value of a record in cents."""
    return r[QTY] * r[PRICE]


def with_qty(r, qty):
    return r[:QTY] + (qty,) + r[QTY + 1:]


def with_price(r, price):
    return r[:PRICE] + (price,) + r[PRICE + 1:]


def with_cat(r, cat):
    return r[:CAT] + (cat,)
