"""Checks that return a list of problem strings."""


def duplicate_skus(rows):
    seen = set()
    problems = []
    for r in rows:
        if r.sku in seen:
            problems.append(f"{r.sku}: duplicate sku")
        seen.add(r.sku)
    return problems


def all_problems(rows):
    return duplicate_skus(rows) + check_negative_stock(rows) + check_zero_price(rows) + check_empty_title(rows)


def check_negative_stock(rows):
    problems = []
    for r in rows:
        if r.quantity < 0:
            problems.append(f"{r.sku}: negative stock")
    return problems


def check_zero_price(rows):
    problems = []
    for r in rows:
        if r.unit_price <= 0:
            problems.append(f"{r.sku}: no price")
    return problems


def check_empty_title(rows):
    problems = []
    for r in rows:
        if not r.title.strip():
            problems.append(f"{r.sku}: empty title")
    return problems


def check_long_title(rows):
    problems = []
    for r in rows:
        if len(r.title) > 20:
            problems.append(f"{r.sku}: title too long")
    return problems


def check_short_sku(rows):
    problems = []
    for r in rows:
        if len(r.sku) != 6:
            problems.append(f"{r.sku}: sku is not 6 characters")
    return problems


def check_sku_case(rows):
    problems = []
    for r in rows:
        if r.sku != r.sku.upper():
            problems.append(f"{r.sku}: sku not upper case")
    return problems


def check_unknown_category(rows):
    problems = []
    for r in rows:
        if r.category not in ("tools", "toys", "food", "books", "garden", "paint", "pets", "sport"):
            problems.append(f"{r.sku}: unknown category")
    return problems


def check_expensive(rows):
    problems = []
    for r in rows:
        if r.unit_price > 9000:
            problems.append(f"{r.sku}: price above 90.00")
    return problems


def check_overstock(rows):
    problems = []
    for r in rows:
        if r.quantity > 55:
            problems.append(f"{r.sku}: overstocked")
    return problems


def check_value_cap(rows):
    problems = []
    for r in rows:
        if r.quantity * r.unit_price > 200000:
            problems.append(f"{r.sku}: value above 2000.00")
    return problems


def check_title_digits(rows):
    problems = []
    for r in rows:
        if any(ch.isdigit() for ch in r.title):
            problems.append(f"{r.sku}: digits in title")
    return problems


def check_sku_prefix(rows):
    problems = []
    for r in rows:
        if not r.sku.startswith(r.category[:2].upper()):
            problems.append(f"{r.sku}: sku prefix does not match category")
    return problems


def check_odd_price(rows):
    problems = []
    for r in rows:
        if r.unit_price % 5 != 0:
            problems.append(f"{r.sku}: price not a multiple of 5")
    return problems


def check_thin_stock(rows):
    problems = []
    for r in rows:
        if 0 < r.quantity < 3:
            problems.append(f"{r.sku}: nearly out of stock")
    return problems


def check_pair_share_title(rows):
    """Neighbouring records (in the given order) that share_title."""
    problems = []
    for a, b in zip(rows, rows[1:]):
        if a.title == b.title:
            problems.append(f"{a.sku}/{b.sku}")
    return problems


def check_pair_share_category(rows):
    """Neighbouring records (in the given order) that share_category."""
    problems = []
    for a, b in zip(rows, rows[1:]):
        if a.category == b.category:
            problems.append(f"{a.sku}/{b.sku}")
    return problems


def check_pair_price_drops(rows):
    """Neighbouring records (in the given order) that price_drops."""
    problems = []
    for a, b in zip(rows, rows[1:]):
        if b.unit_price < a.unit_price:
            problems.append(f"{a.sku}/{b.sku}")
    return problems


def check_pair_sku_unordered(rows):
    """Neighbouring records (in the given order) that sku_unordered."""
    problems = []
    for a, b in zip(rows, rows[1:]):
        if b.sku < a.sku:
            problems.append(f"{a.sku}/{b.sku}")
    return problems


def check_pair_same_value(rows):
    """Neighbouring records (in the given order) that same_value."""
    problems = []
    for a, b in zip(rows, rows[1:]):
        if a.quantity * a.unit_price == b.quantity * b.unit_price:
            problems.append(f"{a.sku}/{b.sku}")
    return problems


def check_low_stock_in_tools(rows):
    problems = []
    for r in rows:
        if r.category == "tools" and r.quantity < 5:
            problems.append(f"{r.sku}: low_stock in tools")
    return problems


def check_cheap_in_tools(rows):
    problems = []
    for r in rows:
        if r.category == "tools" and r.unit_price < 200:
            problems.append(f"{r.sku}: cheap in tools")
    return problems


def check_low_stock_in_toys(rows):
    problems = []
    for r in rows:
        if r.category == "toys" and r.quantity < 5:
            problems.append(f"{r.sku}: low_stock in toys")
    return problems


def check_cheap_in_toys(rows):
    problems = []
    for r in rows:
        if r.category == "toys" and r.unit_price < 200:
            problems.append(f"{r.sku}: cheap in toys")
    return problems


def check_low_stock_in_food(rows):
    problems = []
    for r in rows:
        if r.category == "food" and r.quantity < 5:
            problems.append(f"{r.sku}: low_stock in food")
    return problems


def check_cheap_in_food(rows):
    problems = []
    for r in rows:
        if r.category == "food" and r.unit_price < 200:
            problems.append(f"{r.sku}: cheap in food")
    return problems


def check_low_stock_in_books(rows):
    problems = []
    for r in rows:
        if r.category == "books" and r.quantity < 5:
            problems.append(f"{r.sku}: low_stock in books")
    return problems


def check_cheap_in_books(rows):
    problems = []
    for r in rows:
        if r.category == "books" and r.unit_price < 200:
            problems.append(f"{r.sku}: cheap in books")
    return problems


def check_low_stock_in_garden(rows):
    problems = []
    for r in rows:
        if r.category == "garden" and r.quantity < 5:
            problems.append(f"{r.sku}: low_stock in garden")
    return problems


def check_cheap_in_garden(rows):
    problems = []
    for r in rows:
        if r.category == "garden" and r.unit_price < 200:
            problems.append(f"{r.sku}: cheap in garden")
    return problems


def check_low_stock_in_paint(rows):
    problems = []
    for r in rows:
        if r.category == "paint" and r.quantity < 5:
            problems.append(f"{r.sku}: low_stock in paint")
    return problems


def check_cheap_in_paint(rows):
    problems = []
    for r in rows:
        if r.category == "paint" and r.unit_price < 200:
            problems.append(f"{r.sku}: cheap in paint")
    return problems
