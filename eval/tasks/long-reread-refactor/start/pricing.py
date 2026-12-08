"""Price changes and valuations."""
from records import with_price, QTY, PRICE, CAT


def price_stats(rows):
    """(lowest, highest, mean rounded down) of the unit prices; (0, 0, 0) for no rows."""
    if not rows:
        return (0, 0, 0)
    prices = [r[PRICE] for r in rows]
    return (min(prices), max(prices), sum(prices) // len(prices))


def discount_5(rows):
    """Every price reduced by 5 percent, rounded down to whole cents."""
    return [with_price(r, r[PRICE] * (100 - 5) // 100) for r in rows]


def discount_10(rows):
    """Every price reduced by 10 percent, rounded down to whole cents."""
    return [with_price(r, r[PRICE] * (100 - 10) // 100) for r in rows]


def discount_15(rows):
    """Every price reduced by 15 percent, rounded down to whole cents."""
    return [with_price(r, r[PRICE] * (100 - 15) // 100) for r in rows]


def discount_20(rows):
    """Every price reduced by 20 percent, rounded down to whole cents."""
    return [with_price(r, r[PRICE] * (100 - 20) // 100) for r in rows]


def discount_25(rows):
    """Every price reduced by 25 percent, rounded down to whole cents."""
    return [with_price(r, r[PRICE] * (100 - 25) // 100) for r in rows]


def discount_30(rows):
    """Every price reduced by 30 percent, rounded down to whole cents."""
    return [with_price(r, r[PRICE] * (100 - 30) // 100) for r in rows]


def discount_40(rows):
    """Every price reduced by 40 percent, rounded down to whole cents."""
    return [with_price(r, r[PRICE] * (100 - 40) // 100) for r in rows]


def discount_50(rows):
    """Every price reduced by 50 percent, rounded down to whole cents."""
    return [with_price(r, r[PRICE] * (100 - 50) // 100) for r in rows]


def markup_tools(rows, pct=10):
    """Raise the price of category 'tools' by pct percent."""
    out = []
    for r in rows:
        if r[CAT] == "tools":
            r = with_price(r, r[PRICE] + r[PRICE] * pct // 100)
        out.append(r)
    return out


def markup_toys(rows, pct=10):
    """Raise the price of category 'toys' by pct percent."""
    out = []
    for r in rows:
        if r[CAT] == "toys":
            r = with_price(r, r[PRICE] + r[PRICE] * pct // 100)
        out.append(r)
    return out


def markup_food(rows, pct=10):
    """Raise the price of category 'food' by pct percent."""
    out = []
    for r in rows:
        if r[CAT] == "food":
            r = with_price(r, r[PRICE] + r[PRICE] * pct // 100)
        out.append(r)
    return out


def markup_books(rows, pct=10):
    """Raise the price of category 'books' by pct percent."""
    out = []
    for r in rows:
        if r[CAT] == "books":
            r = with_price(r, r[PRICE] + r[PRICE] * pct // 100)
        out.append(r)
    return out


def markup_garden(rows, pct=10):
    """Raise the price of category 'garden' by pct percent."""
    out = []
    for r in rows:
        if r[CAT] == "garden":
            r = with_price(r, r[PRICE] + r[PRICE] * pct // 100)
        out.append(r)
    return out


def markup_paint(rows, pct=10):
    """Raise the price of category 'paint' by pct percent."""
    out = []
    for r in rows:
        if r[CAT] == "paint":
            r = with_price(r, r[PRICE] + r[PRICE] * pct // 100)
        out.append(r)
    return out


def markup_pets(rows, pct=10):
    """Raise the price of category 'pets' by pct percent."""
    out = []
    for r in rows:
        if r[CAT] == "pets":
            r = with_price(r, r[PRICE] + r[PRICE] * pct // 100)
        out.append(r)
    return out


def markup_sport(rows, pct=10):
    """Raise the price of category 'sport' by pct percent."""
    out = []
    for r in rows:
        if r[CAT] == "sport":
            r = with_price(r, r[PRICE] + r[PRICE] * pct // 100)
        out.append(r)
    return out


def round_to_5(rows):
    """Prices rounded to the nearest multiple of 5 cents."""
    return [with_price(r, (r[PRICE] + 5 // 2) // 5 * 5) for r in rows]


def round_to_10(rows):
    """Prices rounded to the nearest multiple of 10 cents."""
    return [with_price(r, (r[PRICE] + 10 // 2) // 10 * 10) for r in rows]


def round_to_25(rows):
    """Prices rounded to the nearest multiple of 25 cents."""
    return [with_price(r, (r[PRICE] + 25 // 2) // 25 * 25) for r in rows]


def round_to_50(rows):
    """Prices rounded to the nearest multiple of 50 cents."""
    return [with_price(r, (r[PRICE] + 50 // 2) // 50 * 50) for r in rows]


def round_to_100(rows):
    """Prices rounded to the nearest multiple of 100 cents."""
    return [with_price(r, (r[PRICE] + 100 // 2) // 100 * 100) for r in rows]


def value_of_tools(rows):
    """Total stock value of category 'tools' in cents."""
    return sum(r[QTY] * r[PRICE] for r in rows if r[CAT] == "tools")


def value_of_toys(rows):
    """Total stock value of category 'toys' in cents."""
    return sum(r[QTY] * r[PRICE] for r in rows if r[CAT] == "toys")


def value_of_food(rows):
    """Total stock value of category 'food' in cents."""
    return sum(r[QTY] * r[PRICE] for r in rows if r[CAT] == "food")


def value_of_books(rows):
    """Total stock value of category 'books' in cents."""
    return sum(r[QTY] * r[PRICE] for r in rows if r[CAT] == "books")


def value_of_garden(rows):
    """Total stock value of category 'garden' in cents."""
    return sum(r[QTY] * r[PRICE] for r in rows if r[CAT] == "garden")


def value_of_paint(rows):
    """Total stock value of category 'paint' in cents."""
    return sum(r[QTY] * r[PRICE] for r in rows if r[CAT] == "paint")


def value_of_pets(rows):
    """Total stock value of category 'pets' in cents."""
    return sum(r[QTY] * r[PRICE] for r in rows if r[CAT] == "pets")


def value_of_sport(rows):
    """Total stock value of category 'sport' in cents."""
    return sum(r[QTY] * r[PRICE] for r in rows if r[CAT] == "sport")


def floor_50(rows):
    """No price below 50 cents."""
    return [with_price(r, max(r[PRICE], 50)) for r in rows]


def floor_100(rows):
    """No price below 100 cents."""
    return [with_price(r, max(r[PRICE], 100)) for r in rows]


def floor_250(rows):
    """No price below 250 cents."""
    return [with_price(r, max(r[PRICE], 250)) for r in rows]


def floor_500(rows):
    """No price below 500 cents."""
    return [with_price(r, max(r[PRICE], 500)) for r in rows]


def floor_1000(rows):
    """No price below 1000 cents."""
    return [with_price(r, max(r[PRICE], 1000)) for r in rows]


def floor_2500(rows):
    """No price below 2500 cents."""
    return [with_price(r, max(r[PRICE], 2500)) for r in rows]


def cap_500(rows):
    """No price above 500 cents."""
    return [with_price(r, min(r[PRICE], 500)) for r in rows]


def cap_1000(rows):
    """No price above 1000 cents."""
    return [with_price(r, min(r[PRICE], 1000)) for r in rows]


def cap_2000(rows):
    """No price above 2000 cents."""
    return [with_price(r, min(r[PRICE], 2000)) for r in rows]


def cap_4000(rows):
    """No price above 4000 cents."""
    return [with_price(r, min(r[PRICE], 4000)) for r in rows]


def cap_6000(rows):
    """No price above 6000 cents."""
    return [with_price(r, min(r[PRICE], 6000)) for r in rows]


def cap_8000(rows):
    """No price above 8000 cents."""
    return [with_price(r, min(r[PRICE], 8000)) for r in rows]


def bulk_5(rows):
    """Five percent off records with at least 5 units in stock."""
    out = []
    for r in rows:
        if r[QTY] >= 5:
            out.append(with_price(r, r[PRICE] * 95 // 100))
        else:
            out.append(r)
    return out


def bulk_10(rows):
    """Five percent off records with at least 10 units in stock."""
    out = []
    for r in rows:
        if r[QTY] >= 10:
            out.append(with_price(r, r[PRICE] * 95 // 100))
        else:
            out.append(r)
    return out


def bulk_20(rows):
    """Five percent off records with at least 20 units in stock."""
    out = []
    for r in rows:
        if r[QTY] >= 20:
            out.append(with_price(r, r[PRICE] * 95 // 100))
        else:
            out.append(r)
    return out


def bulk_30(rows):
    """Five percent off records with at least 30 units in stock."""
    out = []
    for r in rows:
        if r[QTY] >= 30:
            out.append(with_price(r, r[PRICE] * 95 // 100))
        else:
            out.append(r)
    return out


def bulk_40(rows):
    """Five percent off records with at least 40 units in stock."""
    out = []
    for r in rows:
        if r[QTY] >= 40:
            out.append(with_price(r, r[PRICE] * 95 // 100))
        else:
            out.append(r)
    return out


def bulk_50(rows):
    """Five percent off records with at least 50 units in stock."""
    out = []
    for r in rows:
        if r[QTY] >= 50:
            out.append(with_price(r, r[PRICE] * 95 // 100))
        else:
            out.append(r)
    return out
