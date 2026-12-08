"""Combining two record lists by SKU."""
from records import Record, with_quantity, with_price, with_category


def only_in_left(left, right):
    seen = {b.sku for b in right}
    return [a for a in left if a.sku not in seen]


def only_in_right(left, right):
    seen = {a.sku for a in left}
    return [b for b in right if b.sku not in seen]


def merge_higher_price(left, right):
    """Union by SKU; for SKUs on both sides: higher_price."""
    by_sku = {r.sku: r for r in left}
    for b in right:
        a = by_sku.get(b.sku)
        by_sku[b.sku] = b if a is None else (a if a.unit_price >= b.unit_price else b)
    return [by_sku[k] for k in sorted(by_sku)]


def merge_lower_price(left, right):
    """Union by SKU; for SKUs on both sides: lower_price."""
    by_sku = {r.sku: r for r in left}
    for b in right:
        a = by_sku.get(b.sku)
        by_sku[b.sku] = b if a is None else (a if a.unit_price <= b.unit_price else b)
    return [by_sku[k] for k in sorted(by_sku)]


def merge_higher_quantity(left, right):
    """Union by SKU; for SKUs on both sides: higher_quantity."""
    by_sku = {r.sku: r for r in left}
    for b in right:
        a = by_sku.get(b.sku)
        by_sku[b.sku] = b if a is None else (a if a.quantity >= b.quantity else b)
    return [by_sku[k] for k in sorted(by_sku)]


def merge_lower_quantity(left, right):
    """Union by SKU; for SKUs on both sides: lower_quantity."""
    by_sku = {r.sku: r for r in left}
    for b in right:
        a = by_sku.get(b.sku)
        by_sku[b.sku] = b if a is None else (a if a.quantity <= b.quantity else b)
    return [by_sku[k] for k in sorted(by_sku)]


def merge_longer_title(left, right):
    """Union by SKU; for SKUs on both sides: longer_title."""
    by_sku = {r.sku: r for r in left}
    for b in right:
        a = by_sku.get(b.sku)
        by_sku[b.sku] = b if a is None else (a if len(a.title) >= len(b.title) else b)
    return [by_sku[k] for k in sorted(by_sku)]


def merge_left(left, right):
    """Union by SKU; for SKUs on both sides: left."""
    by_sku = {r.sku: r for r in left}
    for b in right:
        a = by_sku.get(b.sku)
        by_sku[b.sku] = b if a is None else (a)
    return [by_sku[k] for k in sorted(by_sku)]


def merge_right(left, right):
    """Union by SKU; for SKUs on both sides: right."""
    by_sku = {r.sku: r for r in left}
    for b in right:
        a = by_sku.get(b.sku)
        by_sku[b.sku] = b if a is None else (b)
    return [by_sku[k] for k in sorted(by_sku)]


def merge_sum_quantity(left, right):
    """Union by SKU; for SKUs on both sides: sum_quantity."""
    by_sku = {r.sku: r for r in left}
    for b in right:
        a = by_sku.get(b.sku)
        by_sku[b.sku] = b if a is None else (Record(a.sku, a.title, a.quantity + b.quantity, a.unit_price, a.category))
    return [by_sku[k] for k in sorted(by_sku)]


def merge_right_price(left, right):
    """Union by SKU; for SKUs on both sides: right_price."""
    by_sku = {r.sku: r for r in left}
    for b in right:
        a = by_sku.get(b.sku)
        by_sku[b.sku] = b if a is None else (with_price(a, b.unit_price))
    return [by_sku[k] for k in sorted(by_sku)]


def merge_right_category(left, right):
    """Union by SKU; for SKUs on both sides: right_category."""
    by_sku = {r.sku: r for r in left}
    for b in right:
        a = by_sku.get(b.sku)
        by_sku[b.sku] = b if a is None else (with_category(a, b.category))
    return [by_sku[k] for k in sorted(by_sku)]


def changed_title(left, right):
    """SKUs on both sides whose title differs."""
    by_sku = {a.sku: a for a in left}
    out = []
    for b in right:
        a = by_sku.get(b.sku)
        if a is not None and a.title != b.title:
            out.append(b.sku)
    return sorted(out)


def changed_quantity(left, right):
    """SKUs on both sides whose quantity differs."""
    by_sku = {a.sku: a for a in left}
    out = []
    for b in right:
        a = by_sku.get(b.sku)
        if a is not None and a.quantity != b.quantity:
            out.append(b.sku)
    return sorted(out)


def changed_unit_price(left, right):
    """SKUs on both sides whose unit_price differs."""
    by_sku = {a.sku: a for a in left}
    out = []
    for b in right:
        a = by_sku.get(b.sku)
        if a is not None and a.unit_price != b.unit_price:
            out.append(b.sku)
    return sorted(out)


def changed_category(left, right):
    """SKUs on both sides whose category differs."""
    by_sku = {a.sku: a for a in left}
    out = []
    for b in right:
        a = by_sku.get(b.sku)
        if a is not None and a.category != b.category:
            out.append(b.sku)
    return sorted(out)


def pairs_by_category(left, right):
    """(left, right) record pairs that agree on category, left-major."""
    return [(a, b) for a in left for b in right if a.category == b.category and a.sku != b.sku]


def pairs_by_unit_price(left, right):
    """(left, right) record pairs that agree on unit_price, left-major."""
    return [(a, b) for a in left for b in right if a.unit_price == b.unit_price and a.sku != b.sku]


def pairs_by_quantity(left, right):
    """(left, right) record pairs that agree on quantity, left-major."""
    return [(a, b) for a in left for b in right if a.quantity == b.quantity and a.sku != b.sku]


def keep_tools_from_right(left, right):
    """Left records, with the category 'tools' replaced by the right side's version."""
    newer = {b.sku: b for b in right if b.category == "tools"}
    return [newer.get(a.sku, a) for a in left]


def keep_toys_from_right(left, right):
    """Left records, with the category 'toys' replaced by the right side's version."""
    newer = {b.sku: b for b in right if b.category == "toys"}
    return [newer.get(a.sku, a) for a in left]


def keep_food_from_right(left, right):
    """Left records, with the category 'food' replaced by the right side's version."""
    newer = {b.sku: b for b in right if b.category == "food"}
    return [newer.get(a.sku, a) for a in left]


def keep_books_from_right(left, right):
    """Left records, with the category 'books' replaced by the right side's version."""
    newer = {b.sku: b for b in right if b.category == "books"}
    return [newer.get(a.sku, a) for a in left]


def keep_garden_from_right(left, right):
    """Left records, with the category 'garden' replaced by the right side's version."""
    newer = {b.sku: b for b in right if b.category == "garden"}
    return [newer.get(a.sku, a) for a in left]


def keep_paint_from_right(left, right):
    """Left records, with the category 'paint' replaced by the right side's version."""
    newer = {b.sku: b for b in right if b.category == "paint"}
    return [newer.get(a.sku, a) for a in left]


def keep_pets_from_right(left, right):
    """Left records, with the category 'pets' replaced by the right side's version."""
    newer = {b.sku: b for b in right if b.category == "pets"}
    return [newer.get(a.sku, a) for a in left]


def keep_sport_from_right(left, right):
    """Left records, with the category 'sport' replaced by the right side's version."""
    newer = {b.sku: b for b in right if b.category == "sport"}
    return [newer.get(a.sku, a) for a in left]


def update_title(left, right):
    """Left records with title taken from the right record of the same SKU."""
    by_sku = {b.sku: b for b in right}
    out = []
    for a in left:
        b = by_sku.get(a.sku)
        out.append(a if b is None else Record(a.sku, b.title, a.quantity, a.unit_price, a.category))
    return out


def update_quantity(left, right):
    """Left records with quantity taken from the right record of the same SKU."""
    by_sku = {b.sku: b for b in right}
    out = []
    for a in left:
        b = by_sku.get(a.sku)
        out.append(a if b is None else with_quantity(a, b.quantity))
    return out


def update_price(left, right):
    """Left records with price taken from the right record of the same SKU."""
    by_sku = {b.sku: b for b in right}
    out = []
    for a in left:
        b = by_sku.get(a.sku)
        out.append(a if b is None else with_price(a, b.unit_price))
    return out


def update_category(left, right):
    """Left records with category taken from the right record of the same SKU."""
    by_sku = {b.sku: b for b in right}
    out = []
    for a in left:
        b = by_sku.get(a.sku)
        out.append(a if b is None else with_category(a, b.category))
    return out
