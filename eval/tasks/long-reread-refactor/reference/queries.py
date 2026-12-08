"""Read-only queries over lists of records."""


def sorted_default(rows):
    """Records in natural order."""
    return sorted(rows)


def distinct(rows):
    """Records without exact duplicates, in sorted order."""
    return sorted(set(rows))


def in_tools(rows):
    """Records whose category is 'tools'."""
    return [r for r in rows if r.category == "tools"]


def in_toys(rows):
    """Records whose category is 'toys'."""
    return [r for r in rows if r.category == "toys"]


def in_food(rows):
    """Records whose category is 'food'."""
    return [r for r in rows if r.category == "food"]


def in_books(rows):
    """Records whose category is 'books'."""
    return [r for r in rows if r.category == "books"]


def in_garden(rows):
    """Records whose category is 'garden'."""
    return [r for r in rows if r.category == "garden"]


def in_paint(rows):
    """Records whose category is 'paint'."""
    return [r for r in rows if r.category == "paint"]


def in_pets(rows):
    """Records whose category is 'pets'."""
    return [r for r in rows if r.category == "pets"]


def in_sport(rows):
    """Records whose category is 'sport'."""
    return [r for r in rows if r.category == "sport"]


def priced_0_100(rows):
    """Records priced from 0 up to (not including) 100 cents."""
    out = []
    for r in rows:
        if 0 <= r.unit_price < 100:
            out.append(r)
    return out


def priced_100_500(rows):
    """Records priced from 100 up to (not including) 500 cents."""
    out = []
    for r in rows:
        if 100 <= r.unit_price < 500:
            out.append(r)
    return out


def priced_500_1000(rows):
    """Records priced from 500 up to (not including) 1000 cents."""
    out = []
    for r in rows:
        if 500 <= r.unit_price < 1000:
            out.append(r)
    return out


def priced_1000_2000(rows):
    """Records priced from 1000 up to (not including) 2000 cents."""
    out = []
    for r in rows:
        if 1000 <= r.unit_price < 2000:
            out.append(r)
    return out


def priced_2000_4000(rows):
    """Records priced from 2000 up to (not including) 4000 cents."""
    out = []
    for r in rows:
        if 2000 <= r.unit_price < 4000:
            out.append(r)
    return out


def priced_4000_6000(rows):
    """Records priced from 4000 up to (not including) 6000 cents."""
    out = []
    for r in rows:
        if 4000 <= r.unit_price < 6000:
            out.append(r)
    return out


def priced_6000_8000(rows):
    """Records priced from 6000 up to (not including) 8000 cents."""
    out = []
    for r in rows:
        if 6000 <= r.unit_price < 8000:
            out.append(r)
    return out


def priced_8000_10000(rows):
    """Records priced from 8000 up to (not including) 10000 cents."""
    out = []
    for r in rows:
        if 8000 <= r.unit_price < 10000:
            out.append(r)
    return out


def below_1(rows):
    """Records with fewer than 1 units, scarcest first."""
    low = [r for r in rows if r.quantity < 1]
    return sorted(low, key=lambda r: (r.quantity, r.sku))


def below_5(rows):
    """Records with fewer than 5 units, scarcest first."""
    low = [r for r in rows if r.quantity < 5]
    return sorted(low, key=lambda r: (r.quantity, r.sku))


def below_10(rows):
    """Records with fewer than 10 units, scarcest first."""
    low = [r for r in rows if r.quantity < 10]
    return sorted(low, key=lambda r: (r.quantity, r.sku))


def below_20(rows):
    """Records with fewer than 20 units, scarcest first."""
    low = [r for r in rows if r.quantity < 20]
    return sorted(low, key=lambda r: (r.quantity, r.sku))


def below_40(rows):
    """Records with fewer than 40 units, scarcest first."""
    low = [r for r in rows if r.quantity < 40]
    return sorted(low, key=lambda r: (r.quantity, r.sku))


def below_80(rows):
    """Records with fewer than 80 units, scarcest first."""
    low = [r for r in rows if r.quantity < 80]
    return sorted(low, key=lambda r: (r.quantity, r.sku))


def sorted_by_title(rows, reverse=False):
    """Records ordered by title, ties by SKU."""
    return sorted(rows, key=lambda r: (r.title.lower(), r.sku), reverse=reverse)


def sorted_by_quantity(rows, reverse=False):
    """Records ordered by quantity, ties by SKU."""
    return sorted(rows, key=lambda r: (r.quantity, r.sku), reverse=reverse)


def sorted_by_price(rows, reverse=False):
    """Records ordered by price, ties by SKU."""
    return sorted(rows, key=lambda r: (r.unit_price, r.sku), reverse=reverse)


def sorted_by_category(rows, reverse=False):
    """Records ordered by category, ties by SKU."""
    return sorted(rows, key=lambda r: (r.category, r.sku), reverse=reverse)


def sorted_by_value(rows, reverse=False):
    """Records ordered by value, ties by SKU."""
    return sorted(rows, key=lambda r: (r.quantity * r.unit_price, r.sku), reverse=reverse)


def top_1_by_value(rows):
    """The 1 records with the highest stock value."""
    ranked = sorted(rows, key=lambda r: (-(r.quantity * r.unit_price), r.sku))
    return ranked[:1]


def top_3_by_value(rows):
    """The 3 records with the highest stock value."""
    ranked = sorted(rows, key=lambda r: (-(r.quantity * r.unit_price), r.sku))
    return ranked[:3]


def top_5_by_value(rows):
    """The 5 records with the highest stock value."""
    ranked = sorted(rows, key=lambda r: (-(r.quantity * r.unit_price), r.sku))
    return ranked[:5]


def top_8_by_value(rows):
    """The 8 records with the highest stock value."""
    ranked = sorted(rows, key=lambda r: (-(r.quantity * r.unit_price), r.sku))
    return ranked[:8]


def count_by_category(rows):
    """How many records per category."""
    counts = {}
    for r in rows:
        key = r.category
        counts[key] = counts.get(key, 0) + 1
    return dict(sorted(counts.items()))


def count_by_sku_prefix(rows):
    """How many records per sku_prefix."""
    counts = {}
    for r in rows:
        key = r.sku[:2]
        counts[key] = counts.get(key, 0) + 1
    return dict(sorted(counts.items()))


def count_by_initial(rows):
    """How many records per initial."""
    counts = {}
    for r in rows:
        key = r.title[:1].upper()
        counts[key] = counts.get(key, 0) + 1
    return dict(sorted(counts.items()))


def titled_red(rows):
    """Records whose title mentions 'red'."""
    return [r for r in rows if "red" in r.title.lower()]


def titled_big(rows):
    """Records whose title mentions 'big'."""
    return [r for r in rows if "big" in r.title.lower()]


def titled_pro(rows):
    """Records whose title mentions 'pro'."""
    return [r for r in rows if "pro" in r.title.lower()]


def titled_mini(rows):
    """Records whose title mentions 'mini'."""
    return [r for r in rows if "mini" in r.title.lower()]


def titled_set(rows):
    """Records whose title mentions 'set'."""
    return [r for r in rows if "set" in r.title.lower()]


def titled_kit(rows):
    """Records whose title mentions 'kit'."""
    return [r for r in rows if "kit" in r.title.lower()]


def cheapest_tools(rows):
    """The cheapest record of category 'tools', or None."""
    pool = [r for r in rows if r.category == "tools"]
    if not pool:
        return None
    return min(pool, key=lambda r: (r.unit_price, r.sku))


def cheapest_toys(rows):
    """The cheapest record of category 'toys', or None."""
    pool = [r for r in rows if r.category == "toys"]
    if not pool:
        return None
    return min(pool, key=lambda r: (r.unit_price, r.sku))


def cheapest_food(rows):
    """The cheapest record of category 'food', or None."""
    pool = [r for r in rows if r.category == "food"]
    if not pool:
        return None
    return min(pool, key=lambda r: (r.unit_price, r.sku))


def cheapest_books(rows):
    """The cheapest record of category 'books', or None."""
    pool = [r for r in rows if r.category == "books"]
    if not pool:
        return None
    return min(pool, key=lambda r: (r.unit_price, r.sku))


def cheapest_garden(rows):
    """The cheapest record of category 'garden', or None."""
    pool = [r for r in rows if r.category == "garden"]
    if not pool:
        return None
    return min(pool, key=lambda r: (r.unit_price, r.sku))


def cheapest_paint(rows):
    """The cheapest record of category 'paint', or None."""
    pool = [r for r in rows if r.category == "paint"]
    if not pool:
        return None
    return min(pool, key=lambda r: (r.unit_price, r.sku))


def cheapest_pets(rows):
    """The cheapest record of category 'pets', or None."""
    pool = [r for r in rows if r.category == "pets"]
    if not pool:
        return None
    return min(pool, key=lambda r: (r.unit_price, r.sku))


def cheapest_sport(rows):
    """The cheapest record of category 'sport', or None."""
    pool = [r for r in rows if r.category == "sport"]
    if not pool:
        return None
    return min(pool, key=lambda r: (r.unit_price, r.sku))


def not_in_tools(rows):
    """Records outside category 'tools', cheapest first."""
    out = []
    for r in rows:
        if r.category != "tools":
            out.append(r)
    out.sort(key=lambda r: (r.unit_price, r.sku))
    return out


def not_in_toys(rows):
    """Records outside category 'toys', cheapest first."""
    out = []
    for r in rows:
        if r.category != "toys":
            out.append(r)
    out.sort(key=lambda r: (r.unit_price, r.sku))
    return out


def not_in_food(rows):
    """Records outside category 'food', cheapest first."""
    out = []
    for r in rows:
        if r.category != "food":
            out.append(r)
    out.sort(key=lambda r: (r.unit_price, r.sku))
    return out


def not_in_books(rows):
    """Records outside category 'books', cheapest first."""
    out = []
    for r in rows:
        if r.category != "books":
            out.append(r)
    out.sort(key=lambda r: (r.unit_price, r.sku))
    return out


def not_in_garden(rows):
    """Records outside category 'garden', cheapest first."""
    out = []
    for r in rows:
        if r.category != "garden":
            out.append(r)
    out.sort(key=lambda r: (r.unit_price, r.sku))
    return out


def not_in_paint(rows):
    """Records outside category 'paint', cheapest first."""
    out = []
    for r in rows:
        if r.category != "paint":
            out.append(r)
    out.sort(key=lambda r: (r.unit_price, r.sku))
    return out


def not_in_pets(rows):
    """Records outside category 'pets', cheapest first."""
    out = []
    for r in rows:
        if r.category != "pets":
            out.append(r)
    out.sort(key=lambda r: (r.unit_price, r.sku))
    return out


def not_in_sport(rows):
    """Records outside category 'sport', cheapest first."""
    out = []
    for r in rows:
        if r.category != "sport":
            out.append(r)
    out.sort(key=lambda r: (r.unit_price, r.sku))
    return out


def stocked_0_0(rows):
    """Records holding 0 to 0 units (both included), most units first."""
    found = [r for r in rows if 0 <= r.quantity <= 0]
    found.sort(key=lambda r: (-r.quantity, r.sku))
    return found


def stocked_1_5(rows):
    """Records holding 1 to 5 units (both included), most units first."""
    found = [r for r in rows if 1 <= r.quantity <= 5]
    found.sort(key=lambda r: (-r.quantity, r.sku))
    return found


def stocked_6_10(rows):
    """Records holding 6 to 10 units (both included), most units first."""
    found = [r for r in rows if 6 <= r.quantity <= 10]
    found.sort(key=lambda r: (-r.quantity, r.sku))
    return found


def stocked_11_20(rows):
    """Records holding 11 to 20 units (both included), most units first."""
    found = [r for r in rows if 11 <= r.quantity <= 20]
    found.sort(key=lambda r: (-r.quantity, r.sku))
    return found


def stocked_21_30(rows):
    """Records holding 21 to 30 units (both included), most units first."""
    found = [r for r in rows if 21 <= r.quantity <= 30]
    found.sort(key=lambda r: (-r.quantity, r.sku))
    return found


def stocked_31_45(rows):
    """Records holding 31 to 45 units (both included), most units first."""
    found = [r for r in rows if 31 <= r.quantity <= 45]
    found.sort(key=lambda r: (-r.quantity, r.sku))
    return found


def stocked_46_60(rows):
    """Records holding 46 to 60 units (both included), most units first."""
    found = [r for r in rows if 46 <= r.quantity <= 60]
    found.sort(key=lambda r: (-r.quantity, r.sku))
    return found


def stocked_0_60(rows):
    """Records holding 0 to 60 units (both included), most units first."""
    found = [r for r in rows if 0 <= r.quantity <= 60]
    found.sort(key=lambda r: (-r.quantity, r.sku))
    return found


def first_1_of_each_category(rows):
    """Up to 1 records per category in SKU order, categories alphabetical."""
    seen = {}
    for r in sorted(rows, key=lambda r: r.sku):
        seen.setdefault(r.category, [])
        if len(seen[r.category]) < 1:
            seen[r.category].append(r)
    out = []
    for cat in sorted(seen):
        out.extend(seen[cat])
    return out


def first_2_of_each_category(rows):
    """Up to 2 records per category in SKU order, categories alphabetical."""
    seen = {}
    for r in sorted(rows, key=lambda r: r.sku):
        seen.setdefault(r.category, [])
        if len(seen[r.category]) < 2:
            seen[r.category].append(r)
    out = []
    for cat in sorted(seen):
        out.extend(seen[cat])
    return out


def first_3_of_each_category(rows):
    """Up to 3 records per category in SKU order, categories alphabetical."""
    seen = {}
    for r in sorted(rows, key=lambda r: r.sku):
        seen.setdefault(r.category, [])
        if len(seen[r.category]) < 3:
            seen[r.category].append(r)
    out = []
    for cat in sorted(seen):
        out.extend(seen[cat])
    return out


def sku_starting_TO(rows):
    """Records whose SKU starts with 'TO'."""
    return [r for r in rows if r.sku.startswith("TO")]


def sku_starting_TO(rows):
    """Records whose SKU starts with 'TO'."""
    return [r for r in rows if r.sku.startswith("TO")]


def sku_starting_FO(rows):
    """Records whose SKU starts with 'FO'."""
    return [r for r in rows if r.sku.startswith("FO")]


def sku_starting_BO(rows):
    """Records whose SKU starts with 'BO'."""
    return [r for r in rows if r.sku.startswith("BO")]


def sku_starting_GA(rows):
    """Records whose SKU starts with 'GA'."""
    return [r for r in rows if r.sku.startswith("GA")]


def sku_starting_PA(rows):
    """Records whose SKU starts with 'PA'."""
    return [r for r in rows if r.sku.startswith("PA")]


def sku_starting_PE(rows):
    """Records whose SKU starts with 'PE'."""
    return [r for r in rows if r.sku.startswith("PE")]


def sku_starting_SP(rows):
    """Records whose SKU starts with 'SP'."""
    return [r for r in rows if r.sku.startswith("SP")]


def most_valuable_in_tools(rows):
    """Highest stock value inside category 'tools', or None."""
    best = None
    for r in rows:
        if r.category != "tools":
            continue
        if best is None or r.quantity * r.unit_price > best.quantity * best.unit_price:
            best = r
    return best


def most_valuable_in_toys(rows):
    """Highest stock value inside category 'toys', or None."""
    best = None
    for r in rows:
        if r.category != "toys":
            continue
        if best is None or r.quantity * r.unit_price > best.quantity * best.unit_price:
            best = r
    return best


def most_valuable_in_food(rows):
    """Highest stock value inside category 'food', or None."""
    best = None
    for r in rows:
        if r.category != "food":
            continue
        if best is None or r.quantity * r.unit_price > best.quantity * best.unit_price:
            best = r
    return best


def most_valuable_in_books(rows):
    """Highest stock value inside category 'books', or None."""
    best = None
    for r in rows:
        if r.category != "books":
            continue
        if best is None or r.quantity * r.unit_price > best.quantity * best.unit_price:
            best = r
    return best


def most_valuable_in_garden(rows):
    """Highest stock value inside category 'garden', or None."""
    best = None
    for r in rows:
        if r.category != "garden":
            continue
        if best is None or r.quantity * r.unit_price > best.quantity * best.unit_price:
            best = r
    return best


def most_valuable_in_paint(rows):
    """Highest stock value inside category 'paint', or None."""
    best = None
    for r in rows:
        if r.category != "paint":
            continue
        if best is None or r.quantity * r.unit_price > best.quantity * best.unit_price:
            best = r
    return best


def most_valuable_in_pets(rows):
    """Highest stock value inside category 'pets', or None."""
    best = None
    for r in rows:
        if r.category != "pets":
            continue
        if best is None or r.quantity * r.unit_price > best.quantity * best.unit_price:
            best = r
    return best


def most_valuable_in_sport(rows):
    """Highest stock value inside category 'sport', or None."""
    best = None
    for r in rows:
        if r.category != "sport":
            continue
        if best is None or r.quantity * r.unit_price > best.quantity * best.unit_price:
            best = r
    return best
