"""Command functions that combine the other modules."""
import export
import queries
import reports
import stock
import validate
from loader import load_pipe
from records import total


def main(argv, lines):
    """Run `argv[0]` over the records parsed from pipe-separated `lines`."""
    rows = load_pipe(lines)
    name = argv[0]
    if name == "valid":
        return validate.all_problems(rows)
    if name == "top":
        return [r.sku for r in queries.top_3_by_value(rows)]
    if name == "csv":
        return export.csv_all(rows)
    if name == "units":
        return [stock.total_units(rows)]
    raise SystemExit(f"unknown command {name}")


def cmd_skus(rows):
    """All SKUs."""
    return [r.sku for r in rows]


def cmd_units(rows):
    """SKU to quantity."""
    return {r.sku: r.quantity for r in rows}


def cmd_prices(rows):
    """SKU to price in cents."""
    return {r.sku: r.unit_price for r in rows}


def cmd_worth(rows):
    """SKU to stock value."""
    return {r.sku: r.quantity * r.unit_price for r in rows}


def cmd_cheap(rows):
    """Titles of records under 10.00."""
    return [r.title for r in rows if r.unit_price < 1000]


def cmd_empty(rows):
    """SKUs that are out of stock."""
    return [r.sku for r in rows if r.quantity <= 0]


def cmd_cats(rows):
    """Sorted distinct categories."""
    return sorted({r.category for r in rows})


def cmd_titles(rows):
    """Titles, shortest first."""
    return [r.title for r in sorted(rows, key=lambda r: (len(r.title), r.sku))]


def cmd_best(rows):
    """SKU of the highest stock value."""
    if not rows:
        return None
    best = max(rows, key=lambda r: (r.quantity * r.unit_price, r.sku))
    return best.sku


def cmd_labels(rows):
    """Report lines in title order."""
    return [reports.line_short(r) for r in queries.sorted_by_title(rows)]


def cmd_lowest(rows):
    """Records below 5 units, via queries."""
    return [r.sku for r in queries.below_5(rows)]


def cmd_problems(rows):
    """Validation problems."""
    return validate.all_problems(rows)


def cmd_restocked(rows):
    """Quantities after restocking tools."""
    return [r.quantity for r in stock.restock_tools(rows)]


def cmd_export(rows):
    """Dicts of SKU and quantity."""
    return export.dicts_sku_qty(rows)


def cmd_quantities_by_cat(rows):
    """Total units per category."""
    totals = {}
    for r in rows:
        totals[r.category] = totals.get(r.category, 0) + r.quantity
    return dict(sorted(totals.items()))


def cmd_value_by_cat(rows):
    """Total stock value per category."""
    totals = {}
    for r in rows:
        totals[r.category] = totals.get(r.category, 0) + r.quantity * r.unit_price
    return dict(sorted(totals.items()))


def cmd_longest_title(rows):
    """The longest title."""
    return max((r.title for r in rows), key=lambda t: (len(t), t), default='')


def cmd_price_list(rows):
    """(sku, price) sorted by price then SKU."""
    return sorted((r.sku, r.unit_price) for r in rows)


def cmd_restock_plan(rows):
    """SKUs below 10 units with how many are missing."""
    return [(r.sku, 10 - r.quantity) for r in rows if r.quantity < 10]


def cmd_duplicates(rows):
    """SKUs that appear more than once."""
    seen = set()
    dup = set()
    for r in rows:
        if r.sku in seen:
            dup.add(r.sku)
        seen.add(r.sku)
    return sorted(dup)


def cmd_summary(rows):
    """Number of records and total units."""
    return (len(rows), sum(r.quantity for r in rows))
