"""Text reports."""
from queries import sorted_by_title
from pricing import value_of_tools
from records import total


def grand_total(rows):
    return sum(r.quantity * r.unit_price for r in rows)


def report_title(rows):
    return f"{len(rows)} records, {sum(r.quantity for r in rows)} units, value {grand_total(rows)}"


def line_short(r):
    """One report line, style 'short'."""
    return f"{r.sku} x{r.quantity}"


def line_price(r):
    """One report line, style 'price'."""
    return f"{r.sku:<8}{r.unit_price:>8}"


def line_full(r):
    """One report line, style 'full'."""
    return f"{r.sku:<8}{r.title:<24}{r.quantity:>5}{r.unit_price:>8}{r.category:>8}"


def line_value(r):
    """One report line, style 'value'."""
    return f"{r.title[:12]:<12} {r.quantity * r.unit_price:>10}"


def line_cat(r):
    """One report line, style 'cat'."""
    return f"[{r.category}] {r.title}"


def line_csvish(r):
    """One report line, style 'csvish'."""
    return f"{r.sku},{r.quantity},{r.unit_price}"


def line_stock(r):
    """One report line, style 'stock'."""
    return f"{r.sku}: {'#' * min(r.quantity // 5, 10)}"


def line_tag(r):
    """One report line, style 'tag'."""
    return f"{r.category.upper()}/{r.sku}"


def section_tools(rows):
    """A section for category 'tools': header, lines and a total."""
    mine = [r for r in rows if r.category == "tools"]
    lines = ["== tools =="]
    for r in mine:
        lines.append(f"{r.sku} {r.title} {r.quantity}")
    lines.append(f"total {sum(r.quantity * r.unit_price for r in mine)}")
    return lines


def section_toys(rows):
    """A section for category 'toys': header, lines and a total."""
    mine = [r for r in rows if r.category == "toys"]
    lines = ["== toys =="]
    for r in mine:
        lines.append(f"{r.sku} {r.title} {r.quantity}")
    lines.append(f"total {sum(r.quantity * r.unit_price for r in mine)}")
    return lines


def section_food(rows):
    """A section for category 'food': header, lines and a total."""
    mine = [r for r in rows if r.category == "food"]
    lines = ["== food =="]
    for r in mine:
        lines.append(f"{r.sku} {r.title} {r.quantity}")
    lines.append(f"total {sum(r.quantity * r.unit_price for r in mine)}")
    return lines


def section_books(rows):
    """A section for category 'books': header, lines and a total."""
    mine = [r for r in rows if r.category == "books"]
    lines = ["== books =="]
    for r in mine:
        lines.append(f"{r.sku} {r.title} {r.quantity}")
    lines.append(f"total {sum(r.quantity * r.unit_price for r in mine)}")
    return lines


def section_garden(rows):
    """A section for category 'garden': header, lines and a total."""
    mine = [r for r in rows if r.category == "garden"]
    lines = ["== garden =="]
    for r in mine:
        lines.append(f"{r.sku} {r.title} {r.quantity}")
    lines.append(f"total {sum(r.quantity * r.unit_price for r in mine)}")
    return lines


def section_paint(rows):
    """A section for category 'paint': header, lines and a total."""
    mine = [r for r in rows if r.category == "paint"]
    lines = ["== paint =="]
    for r in mine:
        lines.append(f"{r.sku} {r.title} {r.quantity}")
    lines.append(f"total {sum(r.quantity * r.unit_price for r in mine)}")
    return lines


def section_pets(rows):
    """A section for category 'pets': header, lines and a total."""
    mine = [r for r in rows if r.category == "pets"]
    lines = ["== pets =="]
    for r in mine:
        lines.append(f"{r.sku} {r.title} {r.quantity}")
    lines.append(f"total {sum(r.quantity * r.unit_price for r in mine)}")
    return lines


def section_sport(rows):
    """A section for category 'sport': header, lines and a total."""
    mine = [r for r in rows if r.category == "sport"]
    lines = ["== sport =="]
    for r in mine:
        lines.append(f"{r.sku} {r.title} {r.quantity}")
    lines.append(f"total {sum(r.quantity * r.unit_price for r in mine)}")
    return lines


def width_of_sku(rows):
    """Widest printed sku."""
    return max((len(str(r.sku)) for r in rows), default=0)


def width_of_title(rows):
    """Widest printed title."""
    return max((len(str(r.title)) for r in rows), default=0)


def width_of_quantity(rows):
    """Widest printed quantity."""
    return max((len(str(r.quantity)) for r in rows), default=0)


def width_of_unit_price(rows):
    """Widest printed unit_price."""
    return max((len(str(r.unit_price)) for r in rows), default=0)


def width_of_category(rows):
    """Widest printed category."""
    return max((len(str(r.category)) for r in rows), default=0)


def histogram_100(rows):
    """Count of records per price bucket of 100 cents."""
    buckets = {}
    for r in rows:
        key = r.unit_price // 100 * 100
        buckets[key] = buckets.get(key, 0) + 1
    return sorted(buckets.items())


def histogram_250(rows):
    """Count of records per price bucket of 250 cents."""
    buckets = {}
    for r in rows:
        key = r.unit_price // 250 * 250
        buckets[key] = buckets.get(key, 0) + 1
    return sorted(buckets.items())


def histogram_500(rows):
    """Count of records per price bucket of 500 cents."""
    buckets = {}
    for r in rows:
        key = r.unit_price // 500 * 500
        buckets[key] = buckets.get(key, 0) + 1
    return sorted(buckets.items())


def histogram_1000(rows):
    """Count of records per price bucket of 1000 cents."""
    buckets = {}
    for r in rows:
        key = r.unit_price // 1000 * 1000
        buckets[key] = buckets.get(key, 0) + 1
    return sorted(buckets.items())


def histogram_2000(rows):
    """Count of records per price bucket of 2000 cents."""
    buckets = {}
    for r in rows:
        key = r.unit_price // 2000 * 2000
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
    ranked = sorted(rows, key=lambda r: (-r.quantity, r.sku))
    return [f"{i}. {r.sku} ({r.quantity})" for i, r in enumerate(ranked, 1)]


def ranking_unit_price(rows):
    """SKUs ranked by unit_price, highest first."""
    ranked = sorted(rows, key=lambda r: (-r.unit_price, r.sku))
    return [f"{i}. {r.sku} ({r.unit_price})" for i, r in enumerate(ranked, 1)]


def share_of_tools(rows):
    """Percentage (one decimal) of the total stock value held by 'tools'."""
    everything = sum(r.quantity * r.unit_price for r in rows)
    mine = sum(r.quantity * r.unit_price for r in rows if r.category == "tools")
    if everything == 0:
        return 0.0
    return round(100.0 * mine / everything, 1)


def share_of_toys(rows):
    """Percentage (one decimal) of the total stock value held by 'toys'."""
    everything = sum(r.quantity * r.unit_price for r in rows)
    mine = sum(r.quantity * r.unit_price for r in rows if r.category == "toys")
    if everything == 0:
        return 0.0
    return round(100.0 * mine / everything, 1)


def share_of_food(rows):
    """Percentage (one decimal) of the total stock value held by 'food'."""
    everything = sum(r.quantity * r.unit_price for r in rows)
    mine = sum(r.quantity * r.unit_price for r in rows if r.category == "food")
    if everything == 0:
        return 0.0
    return round(100.0 * mine / everything, 1)


def share_of_books(rows):
    """Percentage (one decimal) of the total stock value held by 'books'."""
    everything = sum(r.quantity * r.unit_price for r in rows)
    mine = sum(r.quantity * r.unit_price for r in rows if r.category == "books")
    if everything == 0:
        return 0.0
    return round(100.0 * mine / everything, 1)


def share_of_garden(rows):
    """Percentage (one decimal) of the total stock value held by 'garden'."""
    everything = sum(r.quantity * r.unit_price for r in rows)
    mine = sum(r.quantity * r.unit_price for r in rows if r.category == "garden")
    if everything == 0:
        return 0.0
    return round(100.0 * mine / everything, 1)


def share_of_paint(rows):
    """Percentage (one decimal) of the total stock value held by 'paint'."""
    everything = sum(r.quantity * r.unit_price for r in rows)
    mine = sum(r.quantity * r.unit_price for r in rows if r.category == "paint")
    if everything == 0:
        return 0.0
    return round(100.0 * mine / everything, 1)


def share_of_pets(rows):
    """Percentage (one decimal) of the total stock value held by 'pets'."""
    everything = sum(r.quantity * r.unit_price for r in rows)
    mine = sum(r.quantity * r.unit_price for r in rows if r.category == "pets")
    if everything == 0:
        return 0.0
    return round(100.0 * mine / everything, 1)


def share_of_sport(rows):
    """Percentage (one decimal) of the total stock value held by 'sport'."""
    everything = sum(r.quantity * r.unit_price for r in rows)
    mine = sum(r.quantity * r.unit_price for r in rows if r.category == "sport")
    if everything == 0:
        return 0.0
    return round(100.0 * mine / everything, 1)


def table_sku_title(rows):
    """A fixed-width table with the columns sku_title."""
    lines = []
    for r in rows:
        lines.append(" | ".join(str(v) for v in (r.sku, r.title)))
    return lines


def table_sku_qty_price(rows):
    """A fixed-width table with the columns sku_qty_price."""
    lines = []
    for r in rows:
        lines.append(" | ".join(str(v) for v in (r.sku, r.quantity, r.unit_price)))
    return lines


def table_cat_sku(rows):
    """A fixed-width table with the columns cat_sku."""
    lines = []
    for r in rows:
        lines.append(" | ".join(str(v) for v in (r.category, r.sku)))
    return lines


def table_title_value(rows):
    """A fixed-width table with the columns title_value."""
    lines = []
    for r in rows:
        lines.append(" | ".join(str(v) for v in (r.title, r.quantity * r.unit_price)))
    return lines


def table_everything(rows):
    """A fixed-width table with the columns everything."""
    lines = []
    for r in rows:
        lines.append(" | ".join(str(v) for v in (r.sku, r.title, r.quantity, r.unit_price, r.category)))
    return lines


def table_qty_cat(rows):
    """A fixed-width table with the columns qty_cat."""
    lines = []
    for r in rows:
        lines.append(" | ".join(str(v) for v in (r.quantity, r.category)))
    return lines
