"""Stock movements."""
from records import with_qty


def total_units(rows):
    return sum(r[2] for r in rows)


def sell(rows, sku, n):
    """Remove n units of sku; raises ValueError when there are not enough."""
    out = []
    for r in rows:
        if r[0] == sku:
            if r[2] < n:
                raise ValueError(f"only {r[2]} of {sku}")
            r = with_qty(r, r[2] - n)
        out.append(r)
    return out


def restock_tools(rows, n=5):
    """Add n units to every record of category 'tools'."""
    return [with_qty(r, r[2] + n) if r[4] == "tools" else r for r in rows]


def restock_toys(rows, n=5):
    """Add n units to every record of category 'toys'."""
    return [with_qty(r, r[2] + n) if r[4] == "toys" else r for r in rows]


def restock_food(rows, n=5):
    """Add n units to every record of category 'food'."""
    return [with_qty(r, r[2] + n) if r[4] == "food" else r for r in rows]


def restock_books(rows, n=5):
    """Add n units to every record of category 'books'."""
    return [with_qty(r, r[2] + n) if r[4] == "books" else r for r in rows]


def restock_garden(rows, n=5):
    """Add n units to every record of category 'garden'."""
    return [with_qty(r, r[2] + n) if r[4] == "garden" else r for r in rows]


def restock_paint(rows, n=5):
    """Add n units to every record of category 'paint'."""
    return [with_qty(r, r[2] + n) if r[4] == "paint" else r for r in rows]


def restock_pets(rows, n=5):
    """Add n units to every record of category 'pets'."""
    return [with_qty(r, r[2] + n) if r[4] == "pets" else r for r in rows]


def restock_sport(rows, n=5):
    """Add n units to every record of category 'sport'."""
    return [with_qty(r, r[2] + n) if r[4] == "sport" else r for r in rows]


def drain_tools(rows):
    """Set the quantity of category 'tools' to zero."""
    out = []
    for r in rows:
        if r[4] == "tools":
            r = with_qty(r, 0)
        out.append(r)
    return out


def drain_toys(rows):
    """Set the quantity of category 'toys' to zero."""
    out = []
    for r in rows:
        if r[4] == "toys":
            r = with_qty(r, 0)
        out.append(r)
    return out


def drain_food(rows):
    """Set the quantity of category 'food' to zero."""
    out = []
    for r in rows:
        if r[4] == "food":
            r = with_qty(r, 0)
        out.append(r)
    return out


def drain_books(rows):
    """Set the quantity of category 'books' to zero."""
    out = []
    for r in rows:
        if r[4] == "books":
            r = with_qty(r, 0)
        out.append(r)
    return out


def drain_garden(rows):
    """Set the quantity of category 'garden' to zero."""
    out = []
    for r in rows:
        if r[4] == "garden":
            r = with_qty(r, 0)
        out.append(r)
    return out


def drain_paint(rows):
    """Set the quantity of category 'paint' to zero."""
    out = []
    for r in rows:
        if r[4] == "paint":
            r = with_qty(r, 0)
        out.append(r)
    return out


def drain_pets(rows):
    """Set the quantity of category 'pets' to zero."""
    out = []
    for r in rows:
        if r[4] == "pets":
            r = with_qty(r, 0)
        out.append(r)
    return out


def drain_sport(rows):
    """Set the quantity of category 'sport' to zero."""
    out = []
    for r in rows:
        if r[4] == "sport":
            r = with_qty(r, 0)
        out.append(r)
    return out


def shortfall_5(rows):
    """(sku, missing units) for every record below a target of 5 units."""
    return [(r[0], 5 - r[2]) for r in rows if r[2] < 5]


def shortfall_10(rows):
    """(sku, missing units) for every record below a target of 10 units."""
    return [(r[0], 10 - r[2]) for r in rows if r[2] < 10]


def shortfall_15(rows):
    """(sku, missing units) for every record below a target of 15 units."""
    return [(r[0], 15 - r[2]) for r in rows if r[2] < 15]


def shortfall_20(rows):
    """(sku, missing units) for every record below a target of 20 units."""
    return [(r[0], 20 - r[2]) for r in rows if r[2] < 20]


def shortfall_30(rows):
    """(sku, missing units) for every record below a target of 30 units."""
    return [(r[0], 30 - r[2]) for r in rows if r[2] < 30]


def shortfall_50(rows):
    """(sku, missing units) for every record below a target of 50 units."""
    return [(r[0], 50 - r[2]) for r in rows if r[2] < 50]


def clamp_0_10(rows):
    """Quantities limited to 0..10."""
    return [with_qty(r, max(0, min(10, r[2]))) for r in rows]


def clamp_0_20(rows):
    """Quantities limited to 0..20."""
    return [with_qty(r, max(0, min(20, r[2]))) for r in rows]


def clamp_5_25(rows):
    """Quantities limited to 5..25."""
    return [with_qty(r, max(5, min(25, r[2]))) for r in rows]


def clamp_10_30(rows):
    """Quantities limited to 10..30."""
    return [with_qty(r, max(10, min(30, r[2]))) for r in rows]


def clamp_0_50(rows):
    """Quantities limited to 0..50."""
    return [with_qty(r, max(0, min(50, r[2]))) for r in rows]


def clamp_1_5(rows):
    """Quantities limited to 1..5."""
    return [with_qty(r, max(1, min(5, r[2]))) for r in rows]


def reserve_TO(rows):
    """One unit less (not below zero) for SKUs starting with 'TO'."""
    out = []
    for r in rows:
        if r[0].startswith("TO"):
            r = with_qty(r, max(0, r[2] - 1))
        out.append(r)
    return out


def reserve_TO(rows):
    """One unit less (not below zero) for SKUs starting with 'TO'."""
    out = []
    for r in rows:
        if r[0].startswith("TO"):
            r = with_qty(r, max(0, r[2] - 1))
        out.append(r)
    return out


def reserve_FO(rows):
    """One unit less (not below zero) for SKUs starting with 'FO'."""
    out = []
    for r in rows:
        if r[0].startswith("FO"):
            r = with_qty(r, max(0, r[2] - 1))
        out.append(r)
    return out


def reserve_BO(rows):
    """One unit less (not below zero) for SKUs starting with 'BO'."""
    out = []
    for r in rows:
        if r[0].startswith("BO"):
            r = with_qty(r, max(0, r[2] - 1))
        out.append(r)
    return out


def reserve_GA(rows):
    """One unit less (not below zero) for SKUs starting with 'GA'."""
    out = []
    for r in rows:
        if r[0].startswith("GA"):
            r = with_qty(r, max(0, r[2] - 1))
        out.append(r)
    return out


def reserve_PA(rows):
    """One unit less (not below zero) for SKUs starting with 'PA'."""
    out = []
    for r in rows:
        if r[0].startswith("PA"):
            r = with_qty(r, max(0, r[2] - 1))
        out.append(r)
    return out


def reserve_PE(rows):
    """One unit less (not below zero) for SKUs starting with 'PE'."""
    out = []
    for r in rows:
        if r[0].startswith("PE"):
            r = with_qty(r, max(0, r[2] - 1))
        out.append(r)
    return out


def reserve_SP(rows):
    """One unit less (not below zero) for SKUs starting with 'SP'."""
    out = []
    for r in rows:
        if r[0].startswith("SP"):
            r = with_qty(r, max(0, r[2] - 1))
        out.append(r)
    return out


def allocate_fullest_first(rows, wanted):
    """Split `wanted` units over the records fullest_first; returns [(sku, units)]."""
    left = wanted
    plan = []
    for r in sorted(rows, key=lambda r: (-r[2], r[0])):
        take = min(left, max(r[2], 0))
        if take:
            plan.append((r[0], take))
            left -= take
    return plan


def allocate_emptiest_first(rows, wanted):
    """Split `wanted` units over the records emptiest_first; returns [(sku, units)]."""
    left = wanted
    plan = []
    for r in sorted(rows, key=lambda r: (r[2], r[0])):
        take = min(left, max(r[2], 0))
        if take:
            plan.append((r[0], take))
            left -= take
    return plan


def allocate_cheapest_first(rows, wanted):
    """Split `wanted` units over the records cheapest_first; returns [(sku, units)]."""
    left = wanted
    plan = []
    for r in sorted(rows, key=lambda r: (r[3], r[0])):
        take = min(left, max(r[2], 0))
        if take:
            plan.append((r[0], take))
            left -= take
    return plan


def allocate_by_sku(rows, wanted):
    """Split `wanted` units over the records by_sku; returns [(sku, units)]."""
    left = wanted
    plan = []
    for r in sorted(rows, key=lambda r: r[0]):
        take = min(left, max(r[2], 0))
        if take:
            plan.append((r[0], take))
            left -= take
    return plan
