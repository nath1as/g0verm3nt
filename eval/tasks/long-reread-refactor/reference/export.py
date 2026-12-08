"""Turning records into rows and text."""


def csv_all(rows):
    lines = []
    for r in rows:
        sku, title, qty, price, cat = r.sku, r.title, r.quantity, r.unit_price, r.category
        lines.append(f"{sku},{title},{qty},{price},{cat}")
    return lines


def by_sku_dict(rows):
    return {r.sku: r for r in rows}


def dicts_sku_qty(rows):
    """Rows as dicts with the columns: sku_qty (the exported key names are the old short ones)."""
    return [{"sku": r.sku, "qty": r.quantity} for r in rows]


def dicts_sku_price(rows):
    """Rows as dicts with the columns: sku_price (the exported key names are the old short ones)."""
    return [{"sku": r.sku, "price": r.unit_price} for r in rows]


def dicts_title_cat(rows):
    """Rows as dicts with the columns: title_cat (the exported key names are the old short ones)."""
    return [{"title": r.title, "cat": r.category} for r in rows]


def dicts_all(rows):
    """Rows as dicts with the columns: all (the exported key names are the old short ones)."""
    return [{"sku": r.sku, "title": r.title, "qty": r.quantity, "price": r.unit_price, "cat": r.category} for r in rows]


def dicts_value(rows):
    """Rows as dicts with the columns: value (the exported key names are the old short ones)."""
    return [{"sku": r.sku, "value": r.quantity * r.unit_price} for r in rows]


def dicts_stock(rows):
    """Rows as dicts with the columns: stock (the exported key names are the old short ones)."""
    return [{"sku": r.sku, "qty": r.quantity, "cat": r.category} for r in rows]


def dicts_label(rows):
    """Rows as dicts with the columns: label (the exported key names are the old short ones)."""
    return [{"label": r.sku + "/" + r.title} for r in rows]


def dicts_money(rows):
    """Rows as dicts with the columns: money (the exported key names are the old short ones)."""
    return [{"sku": r.sku, "price": f"{r.unit_price // 100}.{r.unit_price % 100:02d}"} for r in rows]


def text_plain(rows):
    """One text line per record: plain."""
    return [f"{r.sku} {r.title}" for r in rows]


def text_qty(rows):
    """One text line per record: qty."""
    return [f"{r.title}: {r.quantity}" for r in rows]


def text_price(rows):
    """One text line per record: price."""
    return [f"{r.title} @ {r.unit_price}" for r in rows]


def text_cat(rows):
    """One text line per record: cat."""
    return [f"{r.category}/{r.sku}" for r in rows]


def text_upper(rows):
    """One text line per record: upper."""
    return [r.title.upper() for r in rows]


def text_code(rows):
    """One text line per record: code."""
    return [r.sku + r.category[:1] for r in rows]


def text_ratio(rows):
    """One text line per record: ratio."""
    return [f"{r.quantity}/{r.unit_price}" for r in rows]


def column_sku(rows):
    """Just the sku column, in input order."""
    return [r.sku for r in rows]


def column_title(rows):
    """Just the title column, in input order."""
    return [r.title for r in rows]


def column_quantity(rows):
    """Just the quantity column, in input order."""
    return [r.quantity for r in rows]


def column_unit_price(rows):
    """Just the unit_price column, in input order."""
    return [r.unit_price for r in rows]


def column_category(rows):
    """Just the category column, in input order."""
    return [r.category for r in rows]


def markdown_2(rows):
    """A markdown table of the first 2 records."""
    lines = ["| sku | title | qty |", "|---|---|---|"]
    for r in rows[:2]:
        lines.append(f"| {r.sku} | {r.title} | {r.quantity} |")
    return lines


def markdown_5(rows):
    """A markdown table of the first 5 records."""
    lines = ["| sku | title | qty |", "|---|---|---|"]
    for r in rows[:5]:
        lines.append(f"| {r.sku} | {r.title} | {r.quantity} |")
    return lines


def markdown_8(rows):
    """A markdown table of the first 8 records."""
    lines = ["| sku | title | qty |", "|---|---|---|"]
    for r in rows[:8]:
        lines.append(f"| {r.sku} | {r.title} | {r.quantity} |")
    return lines


def markdown_12(rows):
    """A markdown table of the first 12 records."""
    lines = ["| sku | title | qty |", "|---|---|---|"]
    for r in rows[:12]:
        lines.append(f"| {r.sku} | {r.title} | {r.quantity} |")
    return lines


def dicts_cat_tools(rows):
    """Dicts for category 'tools' only, with SKU, qty and price."""
    return [{"sku": r.sku, "qty": r.quantity, "price": r.unit_price} for r in rows if r.category == "tools"]


def dicts_cat_toys(rows):
    """Dicts for category 'toys' only, with SKU, qty and price."""
    return [{"sku": r.sku, "qty": r.quantity, "price": r.unit_price} for r in rows if r.category == "toys"]


def dicts_cat_food(rows):
    """Dicts for category 'food' only, with SKU, qty and price."""
    return [{"sku": r.sku, "qty": r.quantity, "price": r.unit_price} for r in rows if r.category == "food"]


def dicts_cat_books(rows):
    """Dicts for category 'books' only, with SKU, qty and price."""
    return [{"sku": r.sku, "qty": r.quantity, "price": r.unit_price} for r in rows if r.category == "books"]


def dicts_cat_garden(rows):
    """Dicts for category 'garden' only, with SKU, qty and price."""
    return [{"sku": r.sku, "qty": r.quantity, "price": r.unit_price} for r in rows if r.category == "garden"]


def dicts_cat_paint(rows):
    """Dicts for category 'paint' only, with SKU, qty and price."""
    return [{"sku": r.sku, "qty": r.quantity, "price": r.unit_price} for r in rows if r.category == "paint"]


def dicts_cat_pets(rows):
    """Dicts for category 'pets' only, with SKU, qty and price."""
    return [{"sku": r.sku, "qty": r.quantity, "price": r.unit_price} for r in rows if r.category == "pets"]


def dicts_cat_sport(rows):
    """Dicts for category 'sport' only, with SKU, qty and price."""
    return [{"sku": r.sku, "qty": r.quantity, "price": r.unit_price} for r in rows if r.category == "sport"]


def json_title(rows):
    """A JSON-like string of sku -> title."""
    parts = []
    for r in rows:
        parts.append(f'"{r.sku}": {r.title!r}')
    return "{" + ", ".join(parts) + "}"


def json_quantity(rows):
    """A JSON-like string of sku -> quantity."""
    parts = []
    for r in rows:
        parts.append(f'"{r.sku}": {r.quantity!r}')
    return "{" + ", ".join(parts) + "}"


def json_unit_price(rows):
    """A JSON-like string of sku -> unit_price."""
    parts = []
    for r in rows:
        parts.append(f'"{r.sku}": {r.unit_price!r}')
    return "{" + ", ".join(parts) + "}"


def json_category(rows):
    """A JSON-like string of sku -> category."""
    parts = []
    for r in rows:
        parts.append(f'"{r.sku}": {r.category!r}')
    return "{" + ", ".join(parts) + "}"
