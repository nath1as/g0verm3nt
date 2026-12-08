"""Checks that return a list of problem strings."""
from records import SKU, TITLE, QTY, PRICE, CAT


def duplicate_skus(rows):
    seen = set()
    problems = []
    for r in rows:
        if r[SKU] in seen:
            problems.append(f"{r[SKU]}: duplicate sku")
        seen.add(r[SKU])
    return problems


def all_problems(rows):
    return duplicate_skus(rows) + check_negative_stock(rows) + check_zero_price(rows) + check_empty_title(rows)


def check_negative_stock(rows):
    problems = []
    for r in rows:
        if r[QTY] < 0:
            problems.append(f"{r[SKU]}: negative stock")
    return problems


def check_zero_price(rows):
    problems = []
    for r in rows:
        if r[PRICE] <= 0:
            problems.append(f"{r[SKU]}: no price")
    return problems


def check_empty_title(rows):
    problems = []
    for r in rows:
        if not r[TITLE].strip():
            problems.append(f"{r[SKU]}: empty title")
    return problems


def check_long_title(rows):
    problems = []
    for r in rows:
        if len(r[TITLE]) > 20:
            problems.append(f"{r[SKU]}: title too long")
    return problems


def check_short_sku(rows):
    problems = []
    for r in rows:
        if len(r[SKU]) != 6:
            problems.append(f"{r[SKU]}: sku is not 6 characters")
    return problems


def check_sku_case(rows):
    problems = []
    for r in rows:
        if r[SKU] != r[SKU].upper():
            problems.append(f"{r[SKU]}: sku not upper case")
    return problems


def check_unknown_category(rows):
    problems = []
    for r in rows:
        if r[CAT] not in ("tools", "toys", "food", "books", "garden", "paint", "pets", "sport"):
            problems.append(f"{r[SKU]}: unknown category")
    return problems


def check_expensive(rows):
    problems = []
    for r in rows:
        if r[PRICE] > 9000:
            problems.append(f"{r[SKU]}: price above 90.00")
    return problems


def check_overstock(rows):
    problems = []
    for r in rows:
        if r[QTY] > 55:
            problems.append(f"{r[SKU]}: overstocked")
    return problems


def check_value_cap(rows):
    problems = []
    for r in rows:
        if r[QTY] * r[PRICE] > 200000:
            problems.append(f"{r[SKU]}: value above 2000.00")
    return problems


def check_title_digits(rows):
    problems = []
    for r in rows:
        if any(ch.isdigit() for ch in r[TITLE]):
            problems.append(f"{r[SKU]}: digits in title")
    return problems


def check_sku_prefix(rows):
    problems = []
    for r in rows:
        if not r[SKU].startswith(r[CAT][:2].upper()):
            problems.append(f"{r[SKU]}: sku prefix does not match category")
    return problems


def check_odd_price(rows):
    problems = []
    for r in rows:
        if r[PRICE] % 5 != 0:
            problems.append(f"{r[SKU]}: price not a multiple of 5")
    return problems


def check_thin_stock(rows):
    problems = []
    for r in rows:
        if 0 < r[QTY] < 3:
            problems.append(f"{r[SKU]}: nearly out of stock")
    return problems


def check_pair_share_title(rows):
    """Neighbouring records (in the given order) that share_title."""
    problems = []
    for a, b in zip(rows, rows[1:]):
        if a[TITLE] == b[TITLE]:
            problems.append(f"{a[SKU]}/{b[SKU]}")
    return problems


def check_pair_share_category(rows):
    """Neighbouring records (in the given order) that share_category."""
    problems = []
    for a, b in zip(rows, rows[1:]):
        if a[CAT] == b[CAT]:
            problems.append(f"{a[SKU]}/{b[SKU]}")
    return problems


def check_pair_price_drops(rows):
    """Neighbouring records (in the given order) that price_drops."""
    problems = []
    for a, b in zip(rows, rows[1:]):
        if b[PRICE] < a[PRICE]:
            problems.append(f"{a[SKU]}/{b[SKU]}")
    return problems


def check_pair_sku_unordered(rows):
    """Neighbouring records (in the given order) that sku_unordered."""
    problems = []
    for a, b in zip(rows, rows[1:]):
        if b[SKU] < a[SKU]:
            problems.append(f"{a[SKU]}/{b[SKU]}")
    return problems


def check_pair_same_value(rows):
    """Neighbouring records (in the given order) that same_value."""
    problems = []
    for a, b in zip(rows, rows[1:]):
        if a[QTY] * a[PRICE] == b[QTY] * b[PRICE]:
            problems.append(f"{a[SKU]}/{b[SKU]}")
    return problems


def check_low_stock_in_tools(rows):
    problems = []
    for r in rows:
        if r[CAT] == "tools" and r[QTY] < 5:
            problems.append(f"{r[SKU]}: low_stock in tools")
    return problems


def check_cheap_in_tools(rows):
    problems = []
    for r in rows:
        if r[CAT] == "tools" and r[PRICE] < 200:
            problems.append(f"{r[SKU]}: cheap in tools")
    return problems


def check_low_stock_in_toys(rows):
    problems = []
    for r in rows:
        if r[CAT] == "toys" and r[QTY] < 5:
            problems.append(f"{r[SKU]}: low_stock in toys")
    return problems


def check_cheap_in_toys(rows):
    problems = []
    for r in rows:
        if r[CAT] == "toys" and r[PRICE] < 200:
            problems.append(f"{r[SKU]}: cheap in toys")
    return problems


def check_low_stock_in_food(rows):
    problems = []
    for r in rows:
        if r[CAT] == "food" and r[QTY] < 5:
            problems.append(f"{r[SKU]}: low_stock in food")
    return problems


def check_cheap_in_food(rows):
    problems = []
    for r in rows:
        if r[CAT] == "food" and r[PRICE] < 200:
            problems.append(f"{r[SKU]}: cheap in food")
    return problems


def check_low_stock_in_books(rows):
    problems = []
    for r in rows:
        if r[CAT] == "books" and r[QTY] < 5:
            problems.append(f"{r[SKU]}: low_stock in books")
    return problems


def check_cheap_in_books(rows):
    problems = []
    for r in rows:
        if r[CAT] == "books" and r[PRICE] < 200:
            problems.append(f"{r[SKU]}: cheap in books")
    return problems


def check_low_stock_in_garden(rows):
    problems = []
    for r in rows:
        if r[CAT] == "garden" and r[QTY] < 5:
            problems.append(f"{r[SKU]}: low_stock in garden")
    return problems


def check_cheap_in_garden(rows):
    problems = []
    for r in rows:
        if r[CAT] == "garden" and r[PRICE] < 200:
            problems.append(f"{r[SKU]}: cheap in garden")
    return problems


def check_low_stock_in_paint(rows):
    problems = []
    for r in rows:
        if r[CAT] == "paint" and r[QTY] < 5:
            problems.append(f"{r[SKU]}: low_stock in paint")
    return problems


def check_cheap_in_paint(rows):
    problems = []
    for r in rows:
        if r[CAT] == "paint" and r[PRICE] < 200:
            problems.append(f"{r[SKU]}: cheap in paint")
    return problems
