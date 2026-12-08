"""Combining two record lists by SKU."""
from records import with_qty, with_price, with_cat, SKU, TITLE, QTY, PRICE, CAT


def only_in_left(left, right):
    seen = {b[SKU] for b in right}
    return [a for a in left if a[SKU] not in seen]


def only_in_right(left, right):
    seen = {a[SKU] for a in left}
    return [b for b in right if b[SKU] not in seen]


def merge_higher_price(left, right):
    """Union by SKU; for SKUs on both sides: higher_price."""
    by_sku = {r[SKU]: r for r in left}
    for b in right:
        a = by_sku.get(b[SKU])
        by_sku[b[SKU]] = b if a is None else (a if a[PRICE] >= b[PRICE] else b)
    return [by_sku[k] for k in sorted(by_sku)]


def merge_lower_price(left, right):
    """Union by SKU; for SKUs on both sides: lower_price."""
    by_sku = {r[SKU]: r for r in left}
    for b in right:
        a = by_sku.get(b[SKU])
        by_sku[b[SKU]] = b if a is None else (a if a[PRICE] <= b[PRICE] else b)
    return [by_sku[k] for k in sorted(by_sku)]


def merge_higher_quantity(left, right):
    """Union by SKU; for SKUs on both sides: higher_quantity."""
    by_sku = {r[SKU]: r for r in left}
    for b in right:
        a = by_sku.get(b[SKU])
        by_sku[b[SKU]] = b if a is None else (a if a[QTY] >= b[QTY] else b)
    return [by_sku[k] for k in sorted(by_sku)]


def merge_lower_quantity(left, right):
    """Union by SKU; for SKUs on both sides: lower_quantity."""
    by_sku = {r[SKU]: r for r in left}
    for b in right:
        a = by_sku.get(b[SKU])
        by_sku[b[SKU]] = b if a is None else (a if a[QTY] <= b[QTY] else b)
    return [by_sku[k] for k in sorted(by_sku)]


def merge_longer_title(left, right):
    """Union by SKU; for SKUs on both sides: longer_title."""
    by_sku = {r[SKU]: r for r in left}
    for b in right:
        a = by_sku.get(b[SKU])
        by_sku[b[SKU]] = b if a is None else (a if len(a[TITLE]) >= len(b[TITLE]) else b)
    return [by_sku[k] for k in sorted(by_sku)]


def merge_left(left, right):
    """Union by SKU; for SKUs on both sides: left."""
    by_sku = {r[SKU]: r for r in left}
    for b in right:
        a = by_sku.get(b[SKU])
        by_sku[b[SKU]] = b if a is None else (a)
    return [by_sku[k] for k in sorted(by_sku)]


def merge_right(left, right):
    """Union by SKU; for SKUs on both sides: right."""
    by_sku = {r[SKU]: r for r in left}
    for b in right:
        a = by_sku.get(b[SKU])
        by_sku[b[SKU]] = b if a is None else (b)
    return [by_sku[k] for k in sorted(by_sku)]


def merge_sum_quantity(left, right):
    """Union by SKU; for SKUs on both sides: sum_quantity."""
    by_sku = {r[SKU]: r for r in left}
    for b in right:
        a = by_sku.get(b[SKU])
        by_sku[b[SKU]] = b if a is None else ((a[SKU], a[TITLE], a[QTY] + b[QTY], a[PRICE], a[CAT]))
    return [by_sku[k] for k in sorted(by_sku)]


def merge_right_price(left, right):
    """Union by SKU; for SKUs on both sides: right_price."""
    by_sku = {r[SKU]: r for r in left}
    for b in right:
        a = by_sku.get(b[SKU])
        by_sku[b[SKU]] = b if a is None else (with_price(a, b[PRICE]))
    return [by_sku[k] for k in sorted(by_sku)]


def merge_right_category(left, right):
    """Union by SKU; for SKUs on both sides: right_category."""
    by_sku = {r[SKU]: r for r in left}
    for b in right:
        a = by_sku.get(b[SKU])
        by_sku[b[SKU]] = b if a is None else (with_cat(a, b[CAT]))
    return [by_sku[k] for k in sorted(by_sku)]


def changed_title(left, right):
    """SKUs on both sides whose title differs."""
    by_sku = {a[SKU]: a for a in left}
    out = []
    for b in right:
        a = by_sku.get(b[SKU])
        if a is not None and a[TITLE] != b[TITLE]:
            out.append(b[SKU])
    return sorted(out)


def changed_quantity(left, right):
    """SKUs on both sides whose quantity differs."""
    by_sku = {a[SKU]: a for a in left}
    out = []
    for b in right:
        a = by_sku.get(b[SKU])
        if a is not None and a[QTY] != b[QTY]:
            out.append(b[SKU])
    return sorted(out)


def changed_unit_price(left, right):
    """SKUs on both sides whose unit_price differs."""
    by_sku = {a[SKU]: a for a in left}
    out = []
    for b in right:
        a = by_sku.get(b[SKU])
        if a is not None and a[PRICE] != b[PRICE]:
            out.append(b[SKU])
    return sorted(out)


def changed_category(left, right):
    """SKUs on both sides whose category differs."""
    by_sku = {a[SKU]: a for a in left}
    out = []
    for b in right:
        a = by_sku.get(b[SKU])
        if a is not None and a[CAT] != b[CAT]:
            out.append(b[SKU])
    return sorted(out)


def pairs_by_category(left, right):
    """(left, right) record pairs that agree on category, left-major."""
    return [(a, b) for a in left for b in right if a[CAT] == b[CAT] and a[SKU] != b[SKU]]


def pairs_by_unit_price(left, right):
    """(left, right) record pairs that agree on unit_price, left-major."""
    return [(a, b) for a in left for b in right if a[PRICE] == b[PRICE] and a[SKU] != b[SKU]]


def pairs_by_quantity(left, right):
    """(left, right) record pairs that agree on quantity, left-major."""
    return [(a, b) for a in left for b in right if a[QTY] == b[QTY] and a[SKU] != b[SKU]]


def keep_tools_from_right(left, right):
    """Left records, with the category 'tools' replaced by the right side's version."""
    newer = {b[SKU]: b for b in right if b[CAT] == "tools"}
    return [newer.get(a[SKU], a) for a in left]


def keep_toys_from_right(left, right):
    """Left records, with the category 'toys' replaced by the right side's version."""
    newer = {b[SKU]: b for b in right if b[CAT] == "toys"}
    return [newer.get(a[SKU], a) for a in left]


def keep_food_from_right(left, right):
    """Left records, with the category 'food' replaced by the right side's version."""
    newer = {b[SKU]: b for b in right if b[CAT] == "food"}
    return [newer.get(a[SKU], a) for a in left]


def keep_books_from_right(left, right):
    """Left records, with the category 'books' replaced by the right side's version."""
    newer = {b[SKU]: b for b in right if b[CAT] == "books"}
    return [newer.get(a[SKU], a) for a in left]


def keep_garden_from_right(left, right):
    """Left records, with the category 'garden' replaced by the right side's version."""
    newer = {b[SKU]: b for b in right if b[CAT] == "garden"}
    return [newer.get(a[SKU], a) for a in left]


def keep_paint_from_right(left, right):
    """Left records, with the category 'paint' replaced by the right side's version."""
    newer = {b[SKU]: b for b in right if b[CAT] == "paint"}
    return [newer.get(a[SKU], a) for a in left]


def keep_pets_from_right(left, right):
    """Left records, with the category 'pets' replaced by the right side's version."""
    newer = {b[SKU]: b for b in right if b[CAT] == "pets"}
    return [newer.get(a[SKU], a) for a in left]


def keep_sport_from_right(left, right):
    """Left records, with the category 'sport' replaced by the right side's version."""
    newer = {b[SKU]: b for b in right if b[CAT] == "sport"}
    return [newer.get(a[SKU], a) for a in left]


def update_title(left, right):
    """Left records with title taken from the right record of the same SKU."""
    by_sku = {b[SKU]: b for b in right}
    out = []
    for a in left:
        b = by_sku.get(a[SKU])
        out.append(a if b is None else (a[SKU], b[TITLE], a[QTY], a[PRICE], a[CAT]))
    return out


def update_quantity(left, right):
    """Left records with quantity taken from the right record of the same SKU."""
    by_sku = {b[SKU]: b for b in right}
    out = []
    for a in left:
        b = by_sku.get(a[SKU])
        out.append(a if b is None else with_qty(a, b[QTY]))
    return out


def update_price(left, right):
    """Left records with price taken from the right record of the same SKU."""
    by_sku = {b[SKU]: b for b in right}
    out = []
    for a in left:
        b = by_sku.get(a[SKU])
        out.append(a if b is None else with_price(a, b[PRICE]))
    return out


def update_category(left, right):
    """Left records with category taken from the right record of the same SKU."""
    by_sku = {b[SKU]: b for b in right}
    out = []
    for a in left:
        b = by_sku.get(a[SKU])
        out.append(a if b is None else with_cat(a, b[CAT]))
    return out
