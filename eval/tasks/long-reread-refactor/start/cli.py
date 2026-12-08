"""Command functions that combine the other modules."""
import export
import queries
import reports
import stock
import validate
from loader import load_pipe
from records import total, SKU, TITLE, QTY, PRICE, CAT


def main(argv, lines):
    """Run `argv[0]` over the records parsed from pipe-separated `lines`."""
    rows = load_pipe(lines)
    name = argv[0]
    if name == "valid":
        return validate.all_problems(rows)
    if name == "top":
        return [r[SKU] for r in queries.top_3_by_value(rows)]
    if name == "csv":
        return export.csv_all(rows)
    if name == "units":
        return [stock.total_units(rows)]
    raise SystemExit(f"unknown command {name}")


def cmd_skus(rows):
    """All SKUs."""
    return [r[SKU] for r in rows]


def cmd_units(rows):
    """SKU to quantity."""
    return {r[SKU]: r[QTY] for r in rows}


def cmd_prices(rows):
    """SKU to price in cents."""
    return {r[SKU]: r[PRICE] for r in rows}


def cmd_worth(rows):
    """SKU to stock value."""
    return {r[SKU]: r[QTY] * r[PRICE] for r in rows}


def cmd_cheap(rows):
    """Titles of records under 10.00."""
    return [r[TITLE] for r in rows if r[PRICE] < 1000]


def cmd_empty(rows):
    """SKUs that are out of stock."""
    return [r[SKU] for r in rows if r[QTY] <= 0]


def cmd_cats(rows):
    """Sorted distinct categories."""
    return sorted({r[CAT] for r in rows})


def cmd_titles(rows):
    """Titles, shortest first."""
    return [r[TITLE] for r in sorted(rows, key=lambda r: (len(r[TITLE]), r[SKU]))]


def cmd_best(rows):
    """SKU of the highest stock value."""
    if not rows:
        return None
    best = max(rows, key=lambda r: (r[QTY] * r[PRICE], r[SKU]))
    return best[SKU]


def cmd_labels(rows):
    """Report lines in title order."""
    return [reports.line_short(r) for r in queries.sorted_by_title(rows)]


def cmd_lowest(rows):
    """Records below 5 units, via queries."""
    return [r[SKU] for r in queries.below_5(rows)]


def cmd_problems(rows):
    """Validation problems."""
    return validate.all_problems(rows)


def cmd_restocked(rows):
    """Quantities after restocking tools."""
    return [r[QTY] for r in stock.restock_tools(rows)]


def cmd_export(rows):
    """Dicts of SKU and quantity."""
    return export.dicts_sku_qty(rows)


def cmd_quantities_by_cat(rows):
    """Total units per category."""
    totals = {}
    for r in rows:
        totals[r[CAT]] = totals.get(r[CAT], 0) + r[QTY]
    return dict(sorted(totals.items()))


def cmd_value_by_cat(rows):
    """Total stock value per category."""
    totals = {}
    for r in rows:
        totals[r[CAT]] = totals.get(r[CAT], 0) + r[QTY] * r[PRICE]
    return dict(sorted(totals.items()))


def cmd_longest_title(rows):
    """The longest title."""
    return max((r[TITLE] for r in rows), key=lambda t: (len(t), t), default='')


def cmd_price_list(rows):
    """(sku, price) sorted by price then SKU."""
    return sorted((r[SKU], r[PRICE]) for r in rows)


def cmd_restock_plan(rows):
    """SKUs below 10 units with how many are missing."""
    return [(r[SKU], 10 - r[QTY]) for r in rows if r[QTY] < 10]


def cmd_duplicates(rows):
    """SKUs that appear more than once."""
    seen = set()
    dup = set()
    for r in rows:
        if r[SKU] in seen:
            dup.add(r[SKU])
        seen.add(r[SKU])
    return sorted(dup)


def cmd_summary(rows):
    """Number of records and total units."""
    return (len(rows), sum(r[QTY] for r in rows))
