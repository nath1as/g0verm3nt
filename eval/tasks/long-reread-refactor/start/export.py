"""Turning records into rows and text."""


def csv_all(rows):
    lines = []
    for r in rows:
        sku, title, qty, price, cat = r
        lines.append(f"{sku},{title},{qty},{price},{cat}")
    return lines


def by_sku_dict(rows):
    return {r[0]: r for r in rows}


def dicts_sku_qty(rows):
    """Rows as dicts with the columns: sku_qty (the exported key names are the old short ones)."""
    return [{"sku": r[0], "qty": r[2]} for r in rows]


def dicts_sku_price(rows):
    """Rows as dicts with the columns: sku_price (the exported key names are the old short ones)."""
    return [{"sku": r[0], "price": r[3]} for r in rows]


def dicts_title_cat(rows):
    """Rows as dicts with the columns: title_cat (the exported key names are the old short ones)."""
    return [{"title": r[1], "cat": r[4]} for r in rows]


def dicts_all(rows):
    """Rows as dicts with the columns: all (the exported key names are the old short ones)."""
    return [{"sku": r[0], "title": r[1], "qty": r[2], "price": r[3], "cat": r[4]} for r in rows]


def dicts_value(rows):
    """Rows as dicts with the columns: value (the exported key names are the old short ones)."""
    return [{"sku": r[0], "value": r[2] * r[3]} for r in rows]


def dicts_stock(rows):
    """Rows as dicts with the columns: stock (the exported key names are the old short ones)."""
    return [{"sku": r[0], "qty": r[2], "cat": r[4]} for r in rows]


def dicts_label(rows):
    """Rows as dicts with the columns: label (the exported key names are the old short ones)."""
    return [{"label": r[0] + "/" + r[1]} for r in rows]


def dicts_money(rows):
    """Rows as dicts with the columns: money (the exported key names are the old short ones)."""
    return [{"sku": r[0], "price": f"{r[3] // 100}.{r[3] % 100:02d}"} for r in rows]


def text_plain(rows):
    """One text line per record: plain."""
    return [f"{r[0]} {r[1]}" for r in rows]


def text_qty(rows):
    """One text line per record: qty."""
    return [f"{r[1]}: {r[2]}" for r in rows]


def text_price(rows):
    """One text line per record: price."""
    return [f"{r[1]} @ {r[3]}" for r in rows]


def text_cat(rows):
    """One text line per record: cat."""
    return [f"{r[4]}/{r[0]}" for r in rows]


def text_upper(rows):
    """One text line per record: upper."""
    return [r[1].upper() for r in rows]


def text_code(rows):
    """One text line per record: code."""
    return [r[0] + r[4][:1] for r in rows]


def text_ratio(rows):
    """One text line per record: ratio."""
    return [f"{r[2]}/{r[3]}" for r in rows]


def column_sku(rows):
    """Just the sku column, in input order."""
    return [r[0] for r in rows]


def column_title(rows):
    """Just the title column, in input order."""
    return [r[1] for r in rows]


def column_quantity(rows):
    """Just the quantity column, in input order."""
    return [r[2] for r in rows]


def column_unit_price(rows):
    """Just the unit_price column, in input order."""
    return [r[3] for r in rows]


def column_category(rows):
    """Just the category column, in input order."""
    return [r[4] for r in rows]


def markdown_2(rows):
    """A markdown table of the first 2 records."""
    lines = ["| sku | title | qty |", "|---|---|---|"]
    for r in rows[:2]:
        lines.append(f"| {r[0]} | {r[1]} | {r[2]} |")
    return lines


def markdown_5(rows):
    """A markdown table of the first 5 records."""
    lines = ["| sku | title | qty |", "|---|---|---|"]
    for r in rows[:5]:
        lines.append(f"| {r[0]} | {r[1]} | {r[2]} |")
    return lines


def markdown_8(rows):
    """A markdown table of the first 8 records."""
    lines = ["| sku | title | qty |", "|---|---|---|"]
    for r in rows[:8]:
        lines.append(f"| {r[0]} | {r[1]} | {r[2]} |")
    return lines


def markdown_12(rows):
    """A markdown table of the first 12 records."""
    lines = ["| sku | title | qty |", "|---|---|---|"]
    for r in rows[:12]:
        lines.append(f"| {r[0]} | {r[1]} | {r[2]} |")
    return lines


def dicts_cat_tools(rows):
    """Dicts for category 'tools' only, with SKU, qty and price."""
    return [{"sku": r[0], "qty": r[2], "price": r[3]} for r in rows if r[4] == "tools"]


def dicts_cat_toys(rows):
    """Dicts for category 'toys' only, with SKU, qty and price."""
    return [{"sku": r[0], "qty": r[2], "price": r[3]} for r in rows if r[4] == "toys"]


def dicts_cat_food(rows):
    """Dicts for category 'food' only, with SKU, qty and price."""
    return [{"sku": r[0], "qty": r[2], "price": r[3]} for r in rows if r[4] == "food"]


def dicts_cat_books(rows):
    """Dicts for category 'books' only, with SKU, qty and price."""
    return [{"sku": r[0], "qty": r[2], "price": r[3]} for r in rows if r[4] == "books"]


def dicts_cat_garden(rows):
    """Dicts for category 'garden' only, with SKU, qty and price."""
    return [{"sku": r[0], "qty": r[2], "price": r[3]} for r in rows if r[4] == "garden"]


def dicts_cat_paint(rows):
    """Dicts for category 'paint' only, with SKU, qty and price."""
    return [{"sku": r[0], "qty": r[2], "price": r[3]} for r in rows if r[4] == "paint"]


def dicts_cat_pets(rows):
    """Dicts for category 'pets' only, with SKU, qty and price."""
    return [{"sku": r[0], "qty": r[2], "price": r[3]} for r in rows if r[4] == "pets"]


def dicts_cat_sport(rows):
    """Dicts for category 'sport' only, with SKU, qty and price."""
    return [{"sku": r[0], "qty": r[2], "price": r[3]} for r in rows if r[4] == "sport"]


def json_title(rows):
    """A JSON-like string of sku -> title."""
    parts = []
    for r in rows:
        parts.append(f'"{r[0]}": {r[1]!r}')
    return "{" + ", ".join(parts) + "}"


def json_quantity(rows):
    """A JSON-like string of sku -> quantity."""
    parts = []
    for r in rows:
        parts.append(f'"{r[0]}": {r[2]!r}')
    return "{" + ", ".join(parts) + "}"


def json_unit_price(rows):
    """A JSON-like string of sku -> unit_price."""
    parts = []
    for r in rows:
        parts.append(f'"{r[0]}": {r[3]!r}')
    return "{" + ", ".join(parts) + "}"


def json_category(rows):
    """A JSON-like string of sku -> category."""
    parts = []
    for r in rows:
        parts.append(f'"{r[0]}": {r[4]!r}')
    return "{" + ", ".join(parts) + "}"
