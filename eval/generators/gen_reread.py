import os, re, sys, shutil, importlib, random, hashlib, dataclasses
ROOT = "/home/nathias/Code/xenosynthesis/eval/tasks/long-reread-refactor"
FIELDS = ["sku", "title", "quantity", "unit_price", "category"]
OLDNAME = {"quantity": "QTY", "unit_price": "PRICE", "category": "CAT", "sku": "SKU", "title": "TITLE"}
CATS = ["tools", "toys", "food", "books", "garden", "paint", "pets", "sport"]

RECORDS_OLD = '''"""The inventory record.

A record is a plain tuple (sku, title, qty, price, cat): the SKU string, a title, units in stock,
price per unit in cents and a category. Use the index constants below instead of bare numbers.
"""

SKU, TITLE, QTY, PRICE, CAT = range(5)
FIELDS = ("sku", "title", "qty", "price", "cat")


def make_record(sku, title, qty, price, cat):
    return (sku, title, qty, price, cat)


def total(r):
    """Stock value of a record in cents."""
    return r[QTY] * r[PRICE]


def with_qty(r, qty):
    return r[:QTY] + (qty,) + r[QTY + 1:]


def with_price(r, price):
    return r[:PRICE] + (price,) + r[PRICE + 1:]


def with_cat(r, cat):
    return r[:CAT] + (cat,)
'''
RECORDS_NEW = '''"""The inventory record: a frozen dataclass, ordered by its fields in declaration order."""
from dataclasses import dataclass, replace


@dataclass(frozen=True, order=True)
class Record:
    sku: str
    title: str
    quantity: int
    unit_price: int
    category: str


def total(r):
    """Stock value of a record in cents."""
    return r.quantity * r.unit_price


def with_quantity(r, quantity):
    return replace(r, quantity=quantity)


def with_price(r, price):
    return replace(r, unit_price=price)


def with_category(r, category):
    return replace(r, category=category)
'''

# ---------------- families ----------------
def F(tmpl, params, args="DATA"):
    return ("fam", tmpl, params, args)

FILES = {}  # name -> dict(style, doc, extra, items)  items: ("raw", text) | ("fam", tmpl, params, args)

def raw(text, tests=()):
    return ("raw", text, list(tests))

FILES["queries"] = dict(style="lit", doc="Read-only queries over lists of records.", extra="", items=[
 raw('''def sorted_default(rows):
    """Records in natural order."""
    return sorted(rows)


def distinct(rows):
    """Records without exact duplicates, in sorted order."""
    return sorted(set(rows))
''', [("sorted_default", "DATA"), ("distinct", "DATA + DATA[:3]")]),
 F('''def in_@@cat@@(rows):
    """Records whose category is '@@cat@@'."""
    return [r for r in rows if r.category == "@@cat@@"]
''', [dict(cat=c) for c in CATS]),
 F('''def priced_@@lo@@_@@hi@@(rows):
    """Records priced from @@lo@@ up to (not including) @@hi@@ cents."""
    out = []
    for r in rows:
        if @@lo@@ <= r.unit_price < @@hi@@:
            out.append(r)
    return out
''', [dict(lo=lo, hi=hi) for lo, hi in [(0, 100), (100, 500), (500, 1000), (1000, 2000), (2000, 4000), (4000, 6000), (6000, 8000), (8000, 10000)]]),
 F('''def below_@@t@@(rows):
    """Records with fewer than @@t@@ units, scarcest first."""
    low = [r for r in rows if r.quantity < @@t@@]
    return sorted(low, key=lambda r: (r.quantity, r.sku))
''', [dict(t=t) for t in (1, 5, 10, 20, 40, 80)]),
 F('''def sorted_by_@@f@@(rows, reverse=False):
    """Records ordered by @@f@@, ties by SKU."""
    return sorted(rows, key=lambda r: (r.@@fe@@, r.sku), reverse=reverse)
''', [dict(f="title", fe="title.lower()"), dict(f="quantity", fe="quantity"), dict(f="price", fe="unit_price"), dict(f="category", fe="category"), dict(f="value", fe="quantity * r.unit_price")]),
 F('''def top_@@n@@_by_value(rows):
    """The @@n@@ records with the highest stock value."""
    ranked = sorted(rows, key=lambda r: (-(r.quantity * r.unit_price), r.sku))
    return ranked[:@@n@@]
''', [dict(n=n) for n in (1, 3, 5, 8)]),
 F('''def count_by_@@f@@(rows):
    """How many records per @@f@@."""
    counts = {}
    for r in rows:
        key = r.@@fe@@
        counts[key] = counts.get(key, 0) + 1
    return dict(sorted(counts.items()))
''', [dict(f="category", fe="category"), dict(f="sku_prefix", fe="sku[:2]"), dict(f="initial", fe="title[:1].upper()")]),
 F('''def titled_@@w@@(rows):
    """Records whose title mentions '@@w@@'."""
    return [r for r in rows if "@@w@@" in r.title.lower()]
''', [dict(w=w) for w in ("red", "big", "pro", "mini", "set", "kit")]),
 F('''def cheapest_@@cat@@(rows):
    """The cheapest record of category '@@cat@@', or None."""
    pool = [r for r in rows if r.category == "@@cat@@"]
    if not pool:
        return None
    return min(pool, key=lambda r: (r.unit_price, r.sku))
''', [dict(cat=c) for c in CATS]),
])

FILES["pricing"] = dict(style="const", doc="Price changes and valuations.", extra="", items=[
 raw('''def price_stats(rows):
    """(lowest, highest, mean rounded down) of the unit prices; (0, 0, 0) for no rows."""
    if not rows:
        return (0, 0, 0)
    prices = [r.unit_price for r in rows]
    return (min(prices), max(prices), sum(prices) // len(prices))
''', [("price_stats", "DATA"), ("price_stats", "[]")]),
 F('''def discount_@@p@@(rows):
    """Every price reduced by @@p@@ percent, rounded down to whole cents."""
    return [with_price(r, r.unit_price * (100 - @@p@@) // 100) for r in rows]
''', [dict(p=p) for p in (5, 10, 15, 20, 25, 30, 40, 50)]),
 F('''def markup_@@cat@@(rows, pct=10):
    """Raise the price of category '@@cat@@' by pct percent."""
    out = []
    for r in rows:
        if r.category == "@@cat@@":
            r = with_price(r, r.unit_price + r.unit_price * pct // 100)
        out.append(r)
    return out
''', [dict(cat=c) for c in CATS], "DATA, 15"),
 F('''def round_to_@@step@@(rows):
    """Prices rounded to the nearest multiple of @@step@@ cents."""
    return [with_price(r, (r.unit_price + @@step@@ // 2) // @@step@@ * @@step@@) for r in rows]
''', [dict(step=s) for s in (5, 10, 25, 50, 100)]),
 F('''def value_of_@@cat@@(rows):
    """Total stock value of category '@@cat@@' in cents."""
    return sum(r.quantity * r.unit_price for r in rows if r.category == "@@cat@@")
''', [dict(cat=c) for c in CATS]),
 F('''def floor_@@f@@(rows):
    """No price below @@f@@ cents."""
    return [with_price(r, max(r.unit_price, @@f@@)) for r in rows]
''', [dict(f=f) for f in (50, 100, 250, 500, 1000, 2500)]),
 F('''def cap_@@c@@(rows):
    """No price above @@c@@ cents."""
    return [with_price(r, min(r.unit_price, @@c@@)) for r in rows]
''', [dict(c=c) for c in (500, 1000, 2000, 4000, 6000, 8000)]),
 F('''def bulk_@@n@@(rows):
    """Five percent off records with at least @@n@@ units in stock."""
    out = []
    for r in rows:
        if r.quantity >= @@n@@:
            out.append(with_price(r, r.unit_price * 95 // 100))
        else:
            out.append(r)
    return out
''', [dict(n=n) for n in (5, 10, 20, 30, 40, 50)]),
])

FILES["loader"] = dict(style="lit", doc="Parsing and printing records in several line formats.", extra="", items=[
 raw('''def clamp_quantity(rows, lo, hi):
    """Quantities limited to lo..hi."""
    return [with_quantity(r, min(max(r.quantity, lo), hi)) for r in rows]


def drop_empty(rows):
    """Records with a title and at least one unit."""
    return [r for r in rows if r.title and r.quantity > 0]
''', [("clamp_quantity", "DATA, 0, 30"), ("drop_empty", "DATA")]),
 F('''def parse_@@fmt@@(text):
    """Parse one '@@fmt@@' separated line: @@order@@."""
    @@order@@ = text.strip().split("@@d@@")
    return Record(sku.strip(), title.strip(), int(quantity), int(price), cat.strip())
''', [dict(fmt=f, d=d, order=o, args=repr(d.join({"sku": "AB1234", "title": "Red Hammer", "quantity": "12", "price": "1999", "cat": "tools"}[k] for k in o.split(", ")))) for f, d, o in [
   ("pipe", "|", "sku, title, quantity, price, cat"), ("tab", "\t", "sku, title, quantity, price, cat"), ("comma", ",", "sku, title, quantity, price, cat"),
   ("colon", ":", "sku, title, quantity, price, cat"), ("semi", ";", "cat, sku, title, quantity, price"), ("dash", "~", "title, sku, cat, price, quantity"),
   ("hash", "#", "sku, cat, title, quantity, price"), ("amp", "&", "sku, title, price, quantity, cat")]]),
 F('''def to_line_@@fmt@@(r):
    """One '@@fmt@@' separated line for a record."""
    fields = [r.sku, r.title, str(r.quantity), str(r.unit_price), r.category]
    return "@@d@@".join(fields)
''', [dict(fmt=f, d=d, args="DATA[1]") for f, d in [("pipe", "|"), ("tab", "\t"), ("comma", ","), ("colon", ":"), ("semi", ";"), ("dash", "~"), ("hash", "#"), ("amp", "&")]]),
 F('''def load_@@fmt@@(lines):
    """Parse every non-blank line with parse_@@fmt@@."""
    return [parse_@@fmt@@(ln) for ln in lines if ln.strip()]
''', [dict(fmt=f, args=repr(["", "AB1234" + d + "Red Hammer" + d + "3" + d + "100" + d + "tools"])) for f, d in [("pipe", "|"), ("comma", ","), ("colon", ":")]]),
])
# the parse templates above need distinct arg fix for non-default orders: computed in the dict via 'args'

FILES["reports"] = dict(style="const", doc="Text reports.", extra="from queries import sorted_by_title\nfrom pricing import value_of_tools\n", items=[
 raw('''def grand_total(rows):
    return sum(r.quantity * r.unit_price for r in rows)


def report_title(rows):
    return f"{len(rows)} records, {sum(r.quantity for r in rows)} units, value {grand_total(rows)}"
''', [("grand_total", "DATA"), ("report_title", "DATA")]),
 F('''def line_@@s@@(r):
    """One report line, style '@@s@@'."""
    return @@fmt@@
''', [dict(s=s, fmt=f, args="DATA[2]") for s, f in [
   ("short", 'f"{r.sku} x{r.quantity}"'), ("price", 'f"{r.sku:<8}{r.unit_price:>8}"'), ("full", 'f"{r.sku:<8}{r.title:<24}{r.quantity:>5}{r.unit_price:>8}{r.category:>8}"'),
   ("value", 'f"{r.title[:12]:<12} {r.quantity * r.unit_price:>10}"'), ("cat", 'f"[{r.category}] {r.title}"'), ("csvish", 'f"{r.sku},{r.quantity},{r.unit_price}"'),
   ("stock", 'f"{r.sku}: {\'#\' * min(r.quantity // 5, 10)}"'), ("tag", 'f"{r.category.upper()}/{r.sku}"')]]),
 F('''def section_@@cat@@(rows):
    """A section for category '@@cat@@': header, lines and a total."""
    mine = [r for r in rows if r.category == "@@cat@@"]
    lines = ["== @@cat@@ =="]
    for r in mine:
        lines.append(f"{r.sku} {r.title} {r.quantity}")
    lines.append(f"total {sum(r.quantity * r.unit_price for r in mine)}")
    return lines
''', [dict(cat=c) for c in CATS]),
 F('''def width_of_@@f@@(rows):
    """Widest printed @@f@@."""
    return max((len(str(r.@@f@@)) for r in rows), default=0)
''', [dict(f=f) for f in FIELDS]),
 F('''def histogram_@@n@@(rows):
    """Count of records per price bucket of @@n@@ cents."""
    buckets = {}
    for r in rows:
        key = r.unit_price // @@n@@ * @@n@@
        buckets[key] = buckets.get(key, 0) + 1
    return sorted(buckets.items())
''', [dict(n=n) for n in (100, 250, 500, 1000, 2000)]),
 F('''def report_@@s@@(rows):
    """Sorted listing of the whole stock in style '@@s@@'."""
    return [line_@@s@@(r) for r in sorted_by_title(rows)]
''', [dict(s=s) for s in ("short", "price", "full", "value")]),
])

FILES["stock"] = dict(style="lit", doc="Stock movements.", extra="", items=[
 raw('''def total_units(rows):
    return sum(r.quantity for r in rows)


def sell(rows, sku, n):
    """Remove n units of sku; raises ValueError when there are not enough."""
    out = []
    for r in rows:
        if r.sku == sku:
            if r.quantity < n:
                raise ValueError(f"only {r.quantity} of {sku}")
            r = with_quantity(r, r.quantity - n)
        out.append(r)
    return out
''', [("total_units", "DATA"), ("sell", "DATA, SELL_SKU, 1")]),
 F('''def restock_@@cat@@(rows, n=5):
    """Add n units to every record of category '@@cat@@'."""
    return [with_quantity(r, r.quantity + n) if r.category == "@@cat@@" else r for r in rows]
''', [dict(cat=c) for c in CATS], "DATA, 7"),
 F('''def drain_@@cat@@(rows):
    """Set the quantity of category '@@cat@@' to zero."""
    out = []
    for r in rows:
        if r.category == "@@cat@@":
            r = with_quantity(r, 0)
        out.append(r)
    return out
''', [dict(cat=c) for c in CATS]),
 F('''def shortfall_@@t@@(rows):
    """(sku, missing units) for every record below a target of @@t@@ units."""
    return [(r.sku, @@t@@ - r.quantity) for r in rows if r.quantity < @@t@@]
''', [dict(t=t) for t in (5, 10, 15, 20, 30, 50)]),
 F('''def clamp_@@lo@@_@@hi@@(rows):
    """Quantities limited to @@lo@@..@@hi@@."""
    return [with_quantity(r, max(@@lo@@, min(@@hi@@, r.quantity))) for r in rows]
''', [dict(lo=lo, hi=hi) for lo, hi in [(0, 10), (0, 20), (5, 25), (10, 30), (0, 50), (1, 5)]]),
 F('''def reserve_@@p@@(rows):
    """One unit less (not below zero) for SKUs starting with '@@p@@'."""
    out = []
    for r in rows:
        if r.sku.startswith("@@p@@"):
            r = with_quantity(r, max(0, r.quantity - 1))
        out.append(r)
    return out
''', [dict(p=c[:2].upper()) for c in CATS]),
 F('''def allocate_@@mode@@(rows, wanted):
    """Split `wanted` units over the records @@mode@@; returns [(sku, units)]."""
    left = wanted
    plan = []
    for r in sorted(rows, key=lambda r: @@key@@):
        take = min(left, max(r.quantity, 0))
        if take:
            plan.append((r.sku, take))
            left -= take
    return plan
''', [dict(mode=m, key=k) for m, k in [("fullest_first", "(-r.quantity, r.sku)"), ("emptiest_first", "(r.quantity, r.sku)"), ("cheapest_first", "(r.unit_price, r.sku)"), ("by_sku", "r.sku")]], "DATA, 60"),
])

FILES["merge"] = dict(style="const", doc="Combining two record lists by SKU.", extra="", items=[
 raw('''def only_in_left(left, right):
    seen = {b.sku for b in right}
    return [a for a in left if a.sku not in seen]


def only_in_right(left, right):
    seen = {a.sku for a in left}
    return [b for b in right if b.sku not in seen]
''', [("only_in_left", "DATA, DATA2"), ("only_in_right", "DATA, DATA2")]),
 F('''def merge_@@rule@@(left, right):
    """Union by SKU; for SKUs on both sides: @@rule@@."""
    by_sku = {r.sku: r for r in left}
    for b in right:
        a = by_sku.get(b.sku)
        by_sku[b.sku] = b if a is None else (@@expr@@)
    return [by_sku[k] for k in sorted(by_sku)]
''', [dict(rule=r, expr=e, args="DATA, DATA2") for r, e in [
   ("higher_price", "a if a.unit_price >= b.unit_price else b"), ("lower_price", "a if a.unit_price <= b.unit_price else b"),
   ("higher_quantity", "a if a.quantity >= b.quantity else b"), ("lower_quantity", "a if a.quantity <= b.quantity else b"),
   ("longer_title", "a if len(a.title) >= len(b.title) else b"), ("left", "a"), ("right", "b"),
   ("sum_quantity", "Record(a.sku, a.title, a.quantity + b.quantity, a.unit_price, a.category)"),
   ("right_price", "with_price(a, b.unit_price)"), ("right_category", "with_category(a, b.category)")]]),
 F('''def changed_@@f@@(left, right):
    """SKUs on both sides whose @@f@@ differs."""
    by_sku = {a.sku: a for a in left}
    out = []
    for b in right:
        a = by_sku.get(b.sku)
        if a is not None and a.@@f@@ != b.@@f@@:
            out.append(b.sku)
    return sorted(out)
''', [dict(f=f, args="DATA, DATA2") for f in FIELDS[1:]]),
 F('''def pairs_by_@@f@@(left, right):
    """(left, right) record pairs that agree on @@f@@, left-major."""
    return [(a, b) for a in left for b in right if a.@@f@@ == b.@@f@@ and a.sku != b.sku]
''', [dict(f=f, args="DATA, DATA2") for f in ("category", "unit_price", "quantity")]),
])

FILES["export"] = dict(style="lit", doc="Turning records into rows and text.", extra="", items=[
 raw('''def csv_all(rows):
    lines = []
    for r in rows:
        <<<sku, title, qty, price, cat = r|||sku, title, qty, price, cat = r.sku, r.title, r.quantity, r.unit_price, r.category>>>
        lines.append(f"{sku},{title},{qty},{price},{cat}")
    return lines


def by_sku_dict(rows):
    return {r.sku: r for r in rows}
''', [("csv_all", "DATA"), ("by_sku_dict", "DATA")]),
 F('''def dicts_@@s@@(rows):
    """Rows as dicts with the columns: @@s@@ (the exported key names are the old short ones)."""
    return [{@@pairs@@} for r in rows]
''', [dict(s=s, pairs=p) for s, p in [
   ("sku_qty", '"sku": r.sku, "qty": r.quantity'), ("sku_price", '"sku": r.sku, "price": r.unit_price'), ("title_cat", '"title": r.title, "cat": r.category'),
   ("all", '"sku": r.sku, "title": r.title, "qty": r.quantity, "price": r.unit_price, "cat": r.category'),
   ("value", '"sku": r.sku, "value": r.quantity * r.unit_price'), ("stock", '"sku": r.sku, "qty": r.quantity, "cat": r.category'),
   ("label", '"label": r.sku + "/" + r.title'), ("money", '"sku": r.sku, "price": f"{r.unit_price // 100}.{r.unit_price % 100:02d}"')]]),
 F('''def text_@@s@@(rows):
    """One text line per record: @@s@@."""
    return [@@expr@@ for r in rows]
''', [dict(s=s, expr=e) for s, e in [
   ("plain", 'f"{r.sku} {r.title}"'), ("qty", 'f"{r.title}: {r.quantity}"'), ("price", 'f"{r.title} @ {r.unit_price}"'), ("cat", 'f"{r.category}/{r.sku}"'),
   ("upper", "r.title.upper()"), ("code", 'r.sku + r.category[:1]'), ("ratio", 'f"{r.quantity}/{r.unit_price}"')]]),
 F('''def column_@@f@@(rows):
    """Just the @@f@@ column, in input order."""
    return [r.@@f@@ for r in rows]
''', [dict(f=f) for f in FIELDS]),
 F('''def markdown_@@n@@(rows):
    """A markdown table of the first @@n@@ records."""
    lines = ["| sku | title | qty |", "|---|---|---|"]
    for r in rows[:@@n@@]:
        lines.append(f"| {r.sku} | {r.title} | {r.quantity} |")
    return lines
''', [dict(n=n) for n in (2, 5, 8, 12)]),
])

FILES["validate"] = dict(style="const", doc="Checks that return a list of problem strings.", extra="", items=[
 raw('''def duplicate_skus(rows):
    seen = set()
    problems = []
    for r in rows:
        if r.sku in seen:
            problems.append(f"{r.sku}: duplicate sku")
        seen.add(r.sku)
    return problems


def all_problems(rows):
    return duplicate_skus(rows) + check_negative_stock(rows) + check_zero_price(rows) + check_empty_title(rows)
''', [("duplicate_skus", "DATA"), ("all_problems", "DATA")]),
 F('''def check_@@name@@(rows):
    problems = []
    for r in rows:
        if @@cond@@:
            problems.append(f"{r.sku}: @@msg@@")
    return problems
''', [dict(name=n, cond=c, msg=m) for n, c, m in [
   ("negative_stock", "r.quantity < 0", "negative stock"), ("zero_price", "r.unit_price <= 0", "no price"), ("empty_title", "not r.title.strip()", "empty title"),
   ("long_title", "len(r.title) > 20", "title too long"), ("short_sku", "len(r.sku) != 6", "sku is not 6 characters"), ("sku_case", "r.sku != r.sku.upper()", "sku not upper case"),
   ("unknown_category", 'r.category not in ("tools", "toys", "food", "books", "garden", "paint", "pets", "sport")', "unknown category"),
   ("expensive", "r.unit_price > 9000", "price above 90.00"), ("overstock", "r.quantity > 55", "overstocked"), ("value_cap", "r.quantity * r.unit_price > 200000", "value above 2000.00"),
   ("title_digits", "any(ch.isdigit() for ch in r.title)", "digits in title"), ("sku_prefix", "not r.sku.startswith(r.category[:2].upper())", "sku prefix does not match category"),
   ("odd_price", "r.unit_price % 5 != 0", "price not a multiple of 5"), ("thin_stock", "0 < r.quantity < 3", "nearly out of stock")]]),
 F('''def check_pair_@@name@@(rows):
    """Neighbouring records (in the given order) that @@name@@."""
    problems = []
    for a, b in zip(rows, rows[1:]):
        if @@cond@@:
            problems.append(f"{a.sku}/{b.sku}")
    return problems
''', [dict(name=n, cond=c) for n, c in [("share_title", "a.title == b.title"), ("share_category", "a.category == b.category"), ("price_drops", "b.unit_price < a.unit_price"), ("sku_unordered", "b.sku < a.sku"), ("same_value", "a.quantity * a.unit_price == b.quantity * b.unit_price")]]),
])

FILES["cli"] = dict(style="const", doc="Command functions that combine the other modules.", extra="import export\nimport queries\nimport reports\nimport stock\nimport validate\nfrom loader import load_pipe\n", items=[
 raw('''def main(argv, lines):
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
''', [("main", '["top"], ["AB1234|Red Hammer|3|1000|tools", "CD5678|Big Saw|9|250|tools"]'), ("main", '["units"], ["AB1234|Red Hammer|3|1000|tools", "CD5678|Big Saw|9|250|tools"]'),
      ("main", '["csv"], ["AB1234|Red Hammer|3|1000|tools"]')]),
 F('''def cmd_@@name@@(rows):
    """@@doc@@"""
    @@body@@
''', [dict(name=n, doc=d, body=b) for n, d, b in [
   ("skus", "All SKUs.", "return [r.sku for r in rows]"),
   ("units", "SKU to quantity.", "return {r.sku: r.quantity for r in rows}"),
   ("prices", "SKU to price in cents.", "return {r.sku: r.unit_price for r in rows}"),
   ("worth", "SKU to stock value.", "return {r.sku: r.quantity * r.unit_price for r in rows}"),
   ("cheap", "Titles of records under 10.00.", "return [r.title for r in rows if r.unit_price < 1000]"),
   ("empty", "SKUs that are out of stock.", "return [r.sku for r in rows if r.quantity <= 0]"),
   ("cats", "Sorted distinct categories.", "return sorted({r.category for r in rows})"),
   ("titles", "Titles, shortest first.", "return [r.title for r in sorted(rows, key=lambda r: (len(r.title), r.sku))]"),
   ("best", "SKU of the highest stock value.", "if not rows:\n        return None\n    best = max(rows, key=lambda r: (r.quantity * r.unit_price, r.sku))\n    return best.sku"),
   ("labels", "Report lines in title order.", "return [reports.line_short(r) for r in queries.sorted_by_title(rows)]"),
   ("lowest", "Records below 5 units, via queries.", "return [r.sku for r in queries.below_5(rows)]"),
   ("problems", "Validation problems.", "return validate.all_problems(rows)"),
   ("restocked", "Quantities after restocking tools.", "return [r.quantity for r in stock.restock_tools(rows)]"),
   ("export", "Dicts of SKU and quantity.", "return export.dicts_sku_qty(rows)")]]),
])


# ---- more bulk ----
FILES["queries"]["items"] += [
 F('''def not_in_@@cat@@(rows):
    """Records outside category '@@cat@@', cheapest first."""
    out = []
    for r in rows:
        if r.category != "@@cat@@":
            out.append(r)
    out.sort(key=lambda r: (r.unit_price, r.sku))
    return out
''', [dict(cat=c) for c in CATS]),
 F('''def stocked_@@lo@@_@@hi@@(rows):
    """Records holding @@lo@@ to @@hi@@ units (both included), most units first."""
    found = [r for r in rows if @@lo@@ <= r.quantity <= @@hi@@]
    found.sort(key=lambda r: (-r.quantity, r.sku))
    return found
''', [dict(lo=lo, hi=hi) for lo, hi in [(0, 0), (1, 5), (6, 10), (11, 20), (21, 30), (31, 45), (46, 60), (0, 60)]]),
 F('''def first_@@n@@_of_each_category(rows):
    """Up to @@n@@ records per category in SKU order, categories alphabetical."""
    seen = {}
    for r in sorted(rows, key=lambda r: r.sku):
        seen.setdefault(r.category, [])
        if len(seen[r.category]) < @@n@@:
            seen[r.category].append(r)
    out = []
    for cat in sorted(seen):
        out.extend(seen[cat])
    return out
''', [dict(n=n) for n in (1, 2, 3)]),
 F('''def sku_starting_@@p@@(rows):
    """Records whose SKU starts with '@@p@@'."""
    return [r for r in rows if r.sku.startswith("@@p@@")]
''', [dict(p=c[:2].upper()) for c in CATS]),
 F('''def most_valuable_in_@@cat@@(rows):
    """Highest stock value inside category '@@cat@@', or None."""
    best = None
    for r in rows:
        if r.category != "@@cat@@":
            continue
        if best is None or r.quantity * r.unit_price > best.quantity * best.unit_price:
            best = r
    return best
''', [dict(cat=c) for c in CATS]),
]
FILES["reports"]["items"] += [
 F('''def ranking_@@f@@(rows):
    """SKUs ranked by @@f@@, highest first."""
    ranked = sorted(rows, key=lambda r: (-r.@@f@@, r.sku))
    return [f"{i}. {r.sku} ({r.@@f@@})" for i, r in enumerate(ranked, 1)]
''', [dict(f=f) for f in ("quantity", "unit_price")]),
 F('''def share_of_@@cat@@(rows):
    """Percentage (one decimal) of the total stock value held by '@@cat@@'."""
    everything = sum(r.quantity * r.unit_price for r in rows)
    mine = sum(r.quantity * r.unit_price for r in rows if r.category == "@@cat@@")
    if everything == 0:
        return 0.0
    return round(100.0 * mine / everything, 1)
''', [dict(cat=c) for c in CATS]),
 F('''def table_@@s@@(rows):
    """A fixed-width table with the columns @@s@@."""
    lines = []
    for r in rows:
        lines.append(" | ".join(str(v) for v in (@@cols@@)))
    return lines
''', [dict(s=s, cols=c) for s, c in [("sku_title", "r.sku, r.title"), ("sku_qty_price", "r.sku, r.quantity, r.unit_price"), ("cat_sku", "r.category, r.sku"),
   ("title_value", "r.title, r.quantity * r.unit_price"), ("everything", "r.sku, r.title, r.quantity, r.unit_price, r.category"), ("qty_cat", "r.quantity, r.category")]]),
]
FILES["validate"]["items"] += [
 F('''def check_@@name@@_in_@@cat@@(rows):
    problems = []
    for r in rows:
        if r.category == "@@cat@@" and @@cond@@:
            problems.append(f"{r.sku}: @@name@@ in @@cat@@")
    return problems
''', [dict(name=n, cond=c, cat=cat) for cat in CATS[:6] for n, c in [("low_stock", "r.quantity < 5"), ("cheap", "r.unit_price < 200")]]),
]
FILES["export"]["items"] += [
 F('''def dicts_cat_@@cat@@(rows):
    """Dicts for category '@@cat@@' only, with SKU, qty and price."""
    return [{"sku": r.sku, "qty": r.quantity, "price": r.unit_price} for r in rows if r.category == "@@cat@@"]
''', [dict(cat=c) for c in CATS]),
 F('''def json_@@f@@(rows):
    """A JSON-like string of sku -> @@f@@."""
    parts = []
    for r in rows:
        parts.append(f'"{r.sku}": {r.@@f@@!r}')
    return "{" + ", ".join(parts) + "}"
''', [dict(f=f) for f in ("title", "quantity", "unit_price", "category")]),
]
FILES["merge"]["items"] += [
 F('''def keep_@@cat@@_from_right(left, right):
    """Left records, with the category '@@cat@@' replaced by the right side's version."""
    newer = {b.sku: b for b in right if b.category == "@@cat@@"}
    return [newer.get(a.sku, a) for a in left]
''', [dict(cat=c, args="DATA, DATA2") for c in CATS]),
 F('''def update_@@f@@(left, right):
    """Left records with @@f@@ taken from the right record of the same SKU."""
    by_sku = {b.sku: b for b in right}
    out = []
    for a in left:
        b = by_sku.get(a.sku)
        out.append(a if b is None else @@expr@@)
    return out
''', [dict(f=f, expr=e, args="DATA, DATA2") for f, e in [("title", "Record(a.sku, b.title, a.quantity, a.unit_price, a.category)"), ("quantity", "with_quantity(a, b.quantity)"), ("price", "with_price(a, b.unit_price)"), ("category", "with_category(a, b.category)")]]),
]
FILES["loader"]["items"] += [
 F('''def dump_@@fmt@@(rows):
    """Every record as one '@@fmt@@' line, in input order."""
    return [to_line_@@fmt@@(r) for r in rows]
''', [dict(fmt=f) for f in ("pipe", "tab", "comma", "colon", "semi", "dash", "hash", "amp")]),
 F('''def roundtrip_@@fmt@@(rows):
    """Print and parse again: the result must equal the input."""
    return [parse_@@fmt@@(to_line_@@fmt@@(r)) for r in rows]
''', [dict(fmt=f) for f in ("pipe", "tab", "comma", "colon")]),
]
FILES["cli"]["items"] += [
 F('''def cmd_@@name@@(rows):
    """@@doc@@"""
    @@body@@
''', [dict(name=n, doc=d, body=b) for n, d, b in [
   ("quantities_by_cat", "Total units per category.", "totals = {}\n    for r in rows:\n        totals[r.category] = totals.get(r.category, 0) + r.quantity\n    return dict(sorted(totals.items()))"),
   ("value_by_cat", "Total stock value per category.", "totals = {}\n    for r in rows:\n        totals[r.category] = totals.get(r.category, 0) + r.quantity * r.unit_price\n    return dict(sorted(totals.items()))"),
   ("longest_title", "The longest title.", "return max((r.title for r in rows), key=lambda t: (len(t), t), default='')"),
   ("price_list", "(sku, price) sorted by price then SKU.", "return sorted((r.sku, r.unit_price) for r in rows)"),
   ("restock_plan", "SKUs below 10 units with how many are missing.", "return [(r.sku, 10 - r.quantity) for r in rows if r.quantity < 10]"),
   ("duplicates", "SKUs that appear more than once.", "seen = set()\n    dup = set()\n    for r in rows:\n        if r.sku in seen:\n            dup.add(r.sku)\n        seen.add(r.sku)\n    return sorted(dup)"),
   ("summary", "Number of records and total units.", "return (len(rows), sum(r.quantity for r in rows))")]]),
]

# ---------------- rendering ----------------
VARS = r"(?:r|a|b|rec|row|best)"
def render(src, new, style):
    def blocks(m):
        return m.group(2 if new else 1)
    src = re.sub(r"<<<(.*?)\|\|\|(.*?)>>>", blocks, src, flags=re.S)
    if new:
        return src
    idx = {f: i for i, f in enumerate(FIELDS)}
    def attr(m):
        f = m.group(2)
        return f"{m.group(1)}[{OLDNAME[f] if style == 'const' else idx[f]}]"
    src = re.sub(rf"\b({VARS})\.({'|'.join(FIELDS)})\b", attr, src)
    src = src.replace("Record(", "(")
    src = src.replace("with_quantity", "with_qty").replace("with_category", "with_cat")
    return src

def header(fname, spec, body_new, body_old):
    new_names = [n for n in ("Record", "total", "with_quantity", "with_price", "with_category") if re.search(rf"\b{n}\b", body_new)]
    old_names = [n for n in ("total", "with_qty", "with_price", "with_cat") if re.search(rf"\b{n}\b", body_old)]
    if spec["style"] == "const":
        old_names += [c for c in ("SKU", "TITLE", "QTY", "PRICE", "CAT") if re.search(rf"\b{c}\b", body_old)]
    def imp(names): return f"from records import {', '.join(names)}\n" if names else ""
    mk = lambda names: f'"""{spec["doc"]}"""\n' + spec["extra"] + imp(names) + "\n\n"
    return mk(new_names), mk(old_names)

def expand(spec):
    """-> list of (new_text, tests[(name,args)])"""
    parts = []
    for it in spec["items"]:
        if it[0] == "raw":
            parts.append((it[1], it[2]))
        else:
            _, tmpl, params, args = it
            for p in params:
                t = tmpl
                for k, v in p.items():
                    if k != "args": t = t.replace(f"@@{k}@@", str(v).replace("\t", "\\t"))
                name = re.search(r"def (\w+)\(", t).group(1)
                a = p.get("args", args)
                parts.append((t, [(name, a)]))
    return parts

def data():
    rng = random.Random(7)
    words = ["Hammer", "Saw", "Robot", "Puzzle", "Bread", "Novel", "Spade", "Brush", "Leash", "Racket", "Drill", "Kite", "Jam", "Atlas", "Pot", "Ball"]
    adj = ["Red", "Big", "Pro", "Mini", "Set", "Kit", "Old", "New"]
    rows = []
    for i in range(16):
        c = CATS[i % 8] if i < 8 else rng.choice(CATS)
        sku = f"{c[:2].upper()}{1000 + i * 37}"
        title = f"{rng.choice(adj)} {words[i]}" + (" Deluxe Edition Plus" if i == 5 else "")
        rows.append((sku, title, rng.choice([0, 1, 2, 3, 8, 12, 25, 40, 57]), rng.choice([0 if i == 9 else 50, 120, 495, 999, 1999, 2500, 5000, 9500]), c))
    rows[3] = (rows[3][0], rows[3][1], -2, rows[3][3], rows[3][4])
    rows[9] = (rows[9][0], "", rows[9][2], 0, rows[9][4])
    rows[12] = (rows[0][0],) + rows[12][1:]
    d2 = []
    for i in range(5):
        s = rows[i * 2]
        d2.append((s[0], s[1] + (" v2" if i % 2 else ""), s[2] + i * 3, s[3] + (i - 2) * 100 if s[3] > 300 else s[3], CATS[(i + 3) % 8] if i == 3 else s[4]))
    for i in range(5):
        c = CATS[(i * 3) % 8]
        d2.append((f"{c[:2].upper()}9{i}00", f"Extra {words[i + 4]}", rng.choice([4, 9, 14]), rng.choice([300, 750, 1500]), c))
    return rows, d2

def W(path, text):
    p = os.path.join(ROOT, path); os.makedirs(os.path.dirname(p), exist_ok=True); open(p, "w").write(text)

def norm(x):
    if dataclasses.is_dataclass(x) and not isinstance(x, type): return dataclasses.astuple(x)
    if isinstance(x, (list, tuple)): return type(x)(norm(i) for i in x)
    if isinstance(x, dict): return {norm(k): norm(v) for k, v in x.items()}
    return x

def digest(x): return hashlib.md5(repr(norm(x)).encode()).hexdigest()[:12]

FIXTURE_TAIL = '''import dataclasses
import hashlib


def norm(x):
    """Records as plain tuples, recursively, so results can be compared by value."""
    if dataclasses.is_dataclass(x) and not isinstance(x, type):
        return dataclasses.astuple(x)
    if isinstance(x, (list, tuple)):
        return type(x)(norm(i) for i in x)
    if isinstance(x, dict):
        return {norm(k): norm(v) for k, v in x.items()}
    return x


def digest(x):
    return hashlib.md5(repr(norm(x)).encode()).hexdigest()[:12]
'''

def main():
    shutil.rmtree(ROOT, ignore_errors=True)
    rows, d2 = data()
    names_ok = {}
    allparts = {}
    for fname, spec in FILES.items():
        parts = expand(spec)
        allparts[fname] = parts
        body_new = "".join(render(t, True, spec["style"]) + "\n\n" for t, _ in parts).rstrip() + "\n"
        body_old = "".join(render(t, False, spec["style"]) + "\n\n" for t, _ in parts).rstrip() + "\n"
        hn, ho = header(fname, spec, body_new, body_old)
        W(f"reference/{fname}.py", hn + body_new)
        W(f"start/{fname}.py", ho + body_old)
    W("reference/records.py", RECORDS_NEW); W("start/records.py", RECORDS_OLD)
    fx_new = "from records import Record as R\n" + FIXTURE_TAIL + f"\n\nDATA = [R(*t) for t in {rows!r}]\nDATA2 = [R(*t) for t in {d2!r}]\nSELL_SKU = {max(rows, key=lambda t: t[2])[0]!r}\n"
    fx_old = "from records import make_record as R\n" + FIXTURE_TAIL + f"\n\nDATA = [R(*t) for t in {rows!r}]\nDATA2 = [R(*t) for t in {d2!r}]\nSELL_SKU = {max(rows, key=lambda t: t[2])[0]!r}\n"
    W("start/fixtures.py", fx_old); W("overlay/fixtures.py", fx_new); W("reference/fixtures.py", fx_new)
    # expected digests: from reference (Records) and from start (tuples); they must agree
    def load(root):
        for m in list(sys.modules):
            if m in FILES or m in ("records", "fixtures"): del sys.modules[m]
        sys.path.insert(0, root)
        mods = {m: importlib.import_module(m) for m in list(FILES) + ["fixtures"]}
        sys.path.remove(root)
        return mods
    ref = load(os.path.join(ROOT, "reference")); ref_fx = ref["fixtures"]
    old = load(os.path.join(ROOT, "start")); old_fx = old["fixtures"]
    total_funcs = 0
    for fname, parts in allparts.items():
        lines = ["import unittest", f"import {fname} as m", "from fixtures import DATA, DATA2, SELL_SKU, digest", "", "", f"class Test_{fname}(unittest.TestCase):"]
        for _t, tests in parts:
            for fn, args in tests:
                he = digest(eval(f"m.{fn}({args})", {"m": ref[fname], "DATA": ref_fx.DATA, "DATA2": ref_fx.DATA2, "SELL_SKU": ref_fx.SELL_SKU}))
                ho = digest(eval(f"m.{fn}({args})", {"m": old[fname], "DATA": old_fx.DATA, "DATA2": old_fx.DATA2, "SELL_SKU": old_fx.SELL_SKU}))
                assert he == ho, (fname, fn, args)
                lines += [f"    def test_{fn}(self):", f"        self.assertEqual(digest(m.{fn}({args})), {he!r})", ""]
                total_funcs += 1
        lines += ["", "if __name__ == '__main__':", "    unittest.main()"]
        t = "\n".join(lines) + "\n"
        W(f"overlay/test_{fname}.py", t); W(f"start/test_{fname}.py", t)
        W(f"reference/test_{fname}.py", t)
    W("overlay/test_zz_shape.py", '''import dataclasses
import glob
import os
import re
import unittest

import records

HERE = os.path.dirname(os.path.abspath(__file__))


class Shape(unittest.TestCase):
    def test_record_is_a_frozen_ordered_dataclass(self):
        R = records.Record
        self.assertTrue(dataclasses.is_dataclass(R))
        self.assertEqual([f.name for f in dataclasses.fields(R)], ["sku", "title", "quantity", "unit_price", "category"])
        r = R("A", "t", 1, 2, "c")
        with self.assertRaises(dataclasses.FrozenInstanceError):
            r.quantity = 5
        self.assertEqual(hash(r), hash(R("A", "t", 1, 2, "c")))
        self.assertLess(R("A", "t", 1, 2, "c"), R("B", "a", 0, 0, "a"))
        self.assertLess(R("A", "a", 1, 2, "c"), R("A", "b", 0, 0, "a"))

    def test_helpers(self):
        r = records.Record("A", "t", 3, 10, "c")
        self.assertEqual(records.total(r), 30)
        self.assertEqual(records.with_quantity(r, 9), records.Record("A", "t", 9, 10, "c"))
        self.assertEqual(records.with_price(r, 1), records.Record("A", "t", 3, 1, "c"))
        self.assertEqual(records.with_category(r, "z"), records.Record("A", "t", 3, 10, "z"))
        for gone in ("make_record", "with_qty", "with_cat", "SKU", "TITLE", "QTY", "PRICE", "CAT", "FIELDS"):
            self.assertFalse(hasattr(records, gone), gone)

    def test_no_index_access_left(self):
        pat = re.compile(r"\\b(r|a|b|rec|row)\\[(\\d|SKU|TITLE|QTY|PRICE|CAT)\\]|\\[(SKU|TITLE|QTY|PRICE|CAT)\\]|\\bmake_record\\b|\\bwith_(qty|cat)\\b")
        for f in sorted(glob.glob(os.path.join(HERE, "*.py"))):
            if os.path.basename(f).startswith("test_") or os.path.basename(f) == "fixtures.py":
                continue
            text = open(f).read()
            self.assertIsNone(pat.search(text), f)


if __name__ == "__main__":
    unittest.main()
''')
    W("task.toml", f'''description = "Change the core record from a tuple to a dataclass across 10 files, several of them 300-500 lines."
class = "long"
prompt = \'\'\'
Inventory records are plain tuples `(sku, title, qty, price, cat)` indexed with the constants in `records.py` (or, in some places, with bare numbers). Change the representation to a frozen dataclass in `records.py`:

    @dataclass(frozen=True, order=True)
    class Record: sku: str; title: str; quantity: int; unit_price: int; category: str

with the fields in that order (so equality, hashing and sorting work as they did for the tuples). Rename the helpers `with_qty` to `with_quantity` and `with_cat` to `with_category` (`with_price` and `total` keep their names), and remove `make_record`, `FIELDS` and the index constants. Then migrate every module (`loader`, `queries`, `pricing`, `reports`, `stock`, `merge`, `export`, `validate`, `cli`) so that records are constructed and read as `Record` objects, with unchanged behaviour: function names, other arguments and the formats of returned dicts and text stay the same. `fixtures.py` builds the test data with `make_record`; update it too. The existing `test_*.py` files compare results by value, so they must keep passing after the change. Do not edit the test files.
\'\'\'
check = 'python3 -m unittest -q'

[limits]
max_steps = 80
timeout_s = 1800
check_timeout_s = 180

[estimate]
calls = 45
tool_tokens_per_call = 3500
''')
    print("functions", total_funcs)

main()
