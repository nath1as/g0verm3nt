"""Text reports."""
from queries import sorted_by_title
from pricing import value_of_tools
from records import total, SKU, TITLE, QTY, PRICE, CAT


def grand_total(rows):
    return sum(r[QTY] * r[PRICE] for r in rows)


def report_title(rows):
    return f"{len(rows)} records, {sum(r[QTY] for r in rows)} units, value {grand_total(rows)}"


def line_short(r):
    """One report line, style 'short'."""
    return f"{r[SKU]} x{r[QTY]}"


def line_price(r):
    """One report line, style 'price'."""
    return f"{r[SKU]:<8}{r[PRICE]:>8}"


def line_full(r):
    """One report line, style 'full'."""
    return f"{r[SKU]:<8}{r[TITLE]:<24}{r[QTY]:>5}{r[PRICE]:>8}{r[CAT]:>8}"


def line_value(r):
    """One report line, style 'value'."""
    return f"{r[TITLE][:12]:<12} {r[QTY] * r[PRICE]:>10}"


def line_cat(r):
    """One report line, style 'cat'."""
    return f"[{r[CAT]}] {r[TITLE]}"


def line_csvish(r):
    """One report line, style 'csvish'."""
    return f"{r[SKU]},{r[QTY]},{r[PRICE]}"


def line_stock(r):
    """One report line, style 'stock'."""
    return f"{r[SKU]}: {'#' * min(r[QTY] // 5, 10)}"


def line_tag(r):
    """One report line, style 'tag'."""
    return f"{r[CAT].upper()}/{r[SKU]}"


def section_tools(rows):
    """A section for category 'tools': header, lines and a total."""
    mine = [r for r in rows if r[CAT] == "tools"]
    lines = ["== tools =="]
    for r in mine:
        lines.append(f"{r[SKU]} {r[TITLE]} {r[QTY]}")
    lines.append(f"total {sum(r[QTY] * r[PRICE] for r in mine)}")
    return lines


def section_toys(rows):
    """A section for category 'toys': header, lines and a total."""
    mine = [r for r in rows if r[CAT] == "toys"]
    lines = ["== toys =="]
    for r in mine:
        lines.append(f"{r[SKU]} {r[TITLE]} {r[QTY]}")
    lines.append(f"total {sum(r[QTY] * r[PRICE] for r in mine)}")
    return lines


def section_food(rows):
    """A section for category 'food': header, lines and a total."""
    mine = [r for r in rows if r[CAT] == "food"]
    lines = ["== food =="]
    for r in mine:
        lines.append(f"{r[SKU]} {r[TITLE]} {r[QTY]}")
    lines.append(f"total {sum(r[QTY] * r[PRICE] for r in mine)}")
    return lines


def section_books(rows):
    """A section for category 'books': header, lines and a total."""
    mine = [r for r in rows if r[CAT] == "books"]
    lines = ["== books =="]
    for r in mine:
        lines.append(f"{r[SKU]} {r[TITLE]} {r[QTY]}")
    lines.append(f"total {sum(r[QTY] * r[PRICE] for r in mine)}")
    return lines


def section_garden(rows):
    """A section for category 'garden': header, lines and a total."""
    mine = [r for r in rows if r[CAT] == "garden"]
    lines = ["== garden =="]
    for r in mine:
        lines.append(f"{r[SKU]} {r[TITLE]} {r[QTY]}")
    lines.append(f"total {sum(r[QTY] * r[PRICE] for r in mine)}")
    return lines


def section_paint(rows):
    """A section for category 'paint': header, lines and a total."""
    mine = [r for r in rows if r[CAT] == "paint"]
    lines = ["== paint =="]
    for r in mine:
        lines.append(f"{r[SKU]} {r[TITLE]} {r[QTY]}")
    lines.append(f"total {sum(r[QTY] * r[PRICE] for r in mine)}")
    return lines


def section_pets(rows):
    """A section for category 'pets': header, lines and a total."""
    mine = [r for r in rows if r[CAT] == "pets"]
    lines = ["== pets =="]
    for r in mine:
        lines.append(f"{r[SKU]} {r[TITLE]} {r[QTY]}")
    lines.append(f"total {sum(r[QTY] * r[PRICE] for r in mine)}")
    return lines


def section_sport(rows):
    """A section for category 'sport': header, lines and a total."""
    mine = [r for r in rows if r[CAT] == "sport"]
    lines = ["== sport =="]
    for r in mine:
        lines.append(f"{r[SKU]} {r[TITLE]} {r[QTY]}")
    lines.append(f"total {sum(r[QTY] * r[PRICE] for r in mine)}")
    return lines


def width_of_sku(rows):
    """Widest printed sku."""
    return max((len(str(r[SKU])) for r in rows), default=0)


def width_of_title(rows):
    """Widest printed title."""
    return max((len(str(r[TITLE])) for r in rows), default=0)


def width_of_quantity(rows):
    """Widest printed quantity."""
    return max((len(str(r[QTY])) for r in rows), default=0)


def width_of_unit_price(rows):
    """Widest printed unit_price."""
    return max((len(str(r[PRICE])) for r in rows), default=0)


def width_of_category(rows):
    """Widest printed category."""
    return max((len(str(r[CAT])) for r in rows), default=0)


def histogram_100(rows):
    """Count of records per price bucket of 100 cents."""
    buckets = {}
    for r in rows:
        key = r[PRICE] // 100 * 100
        buckets[key] = buckets.get(key, 0) + 1
    return sorted(buckets.items())


def histogram_250(rows):
    """Count of records per price bucket of 250 cents."""
    buckets = {}
    for r in rows:
        key = r[PRICE] // 250 * 250
        buckets[key] = buckets.get(key, 0) + 1
    return sorted(buckets.items())


def histogram_500(rows):
    """Count of records per price bucket of 500 cents."""
    buckets = {}
    for r in rows:
        key = r[PRICE] // 500 * 500
        buckets[key] = buckets.get(key, 0) + 1
    return sorted(buckets.items())


def histogram_1000(rows):
    """Count of records per price bucket of 1000 cents."""
    buckets = {}
    for r in rows:
        key = r[PRICE] // 1000 * 1000
        buckets[key] = buckets.get(key, 0) + 1
    return sorted(buckets.items())


def histogram_2000(rows):
    """Count of records per price bucket of 2000 cents."""
    buckets = {}
    for r in rows:
        key = r[PRICE] // 2000 * 2000
        buckets[key] = buckets.get(key, 0) + 1
    return sorted(buckets.items())


def report_short(rows):
    """Sorted listing of the whole stock in style 'short'."""
    return [line_short(r) for r in sorted_by_title(rows)]


def report_price(rows):
    """Sorted listing of the whole stock in style 'price'."""
    return [line_price(r) for r in sorted_by_title(rows)]


def report_full(rows):
    """Sorted listing of the whole stock in style 'full'."""
    return [line_full(r) for r in sorted_by_title(rows)]


def report_value(rows):
    """Sorted listing of the whole stock in style 'value'."""
    return [line_value(r) for r in sorted_by_title(rows)]


def ranking_quantity(rows):
    """SKUs ranked by quantity, highest first."""
    ranked = sorted(rows, key=lambda r: (-r[QTY], r[SKU]))
    return [f"{i}. {r[SKU]} ({r[QTY]})" for i, r in enumerate(ranked, 1)]


def ranking_unit_price(rows):
    """SKUs ranked by unit_price, highest first."""
    ranked = sorted(rows, key=lambda r: (-r[PRICE], r[SKU]))
    return [f"{i}. {r[SKU]} ({r[PRICE]})" for i, r in enumerate(ranked, 1)]


def share_of_tools(rows):
    """Percentage (one decimal) of the total stock value held by 'tools'."""
    everything = sum(r[QTY] * r[PRICE] for r in rows)
    mine = sum(r[QTY] * r[PRICE] for r in rows if r[CAT] == "tools")
    if everything == 0:
        return 0.0
    return round(100.0 * mine / everything, 1)


def share_of_toys(rows):
    """Percentage (one decimal) of the total stock value held by 'toys'."""
    everything = sum(r[QTY] * r[PRICE] for r in rows)
    mine = sum(r[QTY] * r[PRICE] for r in rows if r[CAT] == "toys")
    if everything == 0:
        return 0.0
    return round(100.0 * mine / everything, 1)


def share_of_food(rows):
    """Percentage (one decimal) of the total stock value held by 'food'."""
    everything = sum(r[QTY] * r[PRICE] for r in rows)
    mine = sum(r[QTY] * r[PRICE] for r in rows if r[CAT] == "food")
    if everything == 0:
        return 0.0
    return round(100.0 * mine / everything, 1)


def share_of_books(rows):
    """Percentage (one decimal) of the total stock value held by 'books'."""
    everything = sum(r[QTY] * r[PRICE] for r in rows)
    mine = sum(r[QTY] * r[PRICE] for r in rows if r[CAT] == "books")
    if everything == 0:
        return 0.0
    return round(100.0 * mine / everything, 1)


def share_of_garden(rows):
    """Percentage (one decimal) of the total stock value held by 'garden'."""
    everything = sum(r[QTY] * r[PRICE] for r in rows)
    mine = sum(r[QTY] * r[PRICE] for r in rows if r[CAT] == "garden")
    if everything == 0:
        return 0.0
    return round(100.0 * mine / everything, 1)


def share_of_paint(rows):
    """Percentage (one decimal) of the total stock value held by 'paint'."""
    everything = sum(r[QTY] * r[PRICE] for r in rows)
    mine = sum(r[QTY] * r[PRICE] for r in rows if r[CAT] == "paint")
    if everything == 0:
        return 0.0
    return round(100.0 * mine / everything, 1)


def share_of_pets(rows):
    """Percentage (one decimal) of the total stock value held by 'pets'."""
    everything = sum(r[QTY] * r[PRICE] for r in rows)
    mine = sum(r[QTY] * r[PRICE] for r in rows if r[CAT] == "pets")
    if everything == 0:
        return 0.0
    return round(100.0 * mine / everything, 1)


def share_of_sport(rows):
    """Percentage (one decimal) of the total stock value held by 'sport'."""
    everything = sum(r[QTY] * r[PRICE] for r in rows)
    mine = sum(r[QTY] * r[PRICE] for r in rows if r[CAT] == "sport")
    if everything == 0:
        return 0.0
    return round(100.0 * mine / everything, 1)


def table_sku_title(rows):
    """A fixed-width table with the columns sku_title."""
    lines = []
    for r in rows:
        lines.append(" | ".join(str(v) for v in (r[SKU], r[TITLE])))
    return lines


def table_sku_qty_price(rows):
    """A fixed-width table with the columns sku_qty_price."""
    lines = []
    for r in rows:
        lines.append(" | ".join(str(v) for v in (r[SKU], r[QTY], r[PRICE])))
    return lines


def table_cat_sku(rows):
    """A fixed-width table with the columns cat_sku."""
    lines = []
    for r in rows:
        lines.append(" | ".join(str(v) for v in (r[CAT], r[SKU])))
    return lines


def table_title_value(rows):
    """A fixed-width table with the columns title_value."""
    lines = []
    for r in rows:
        lines.append(" | ".join(str(v) for v in (r[TITLE], r[QTY] * r[PRICE])))
    return lines


def table_everything(rows):
    """A fixed-width table with the columns everything."""
    lines = []
    for r in rows:
        lines.append(" | ".join(str(v) for v in (r[SKU], r[TITLE], r[QTY], r[PRICE], r[CAT])))
    return lines


def table_qty_cat(rows):
    """A fixed-width table with the columns qty_cat."""
    lines = []
    for r in rows:
        lines.append(" | ".join(str(v) for v in (r[QTY], r[CAT])))
    return lines
