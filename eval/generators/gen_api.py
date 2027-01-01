import re, os, sys, shutil, importlib, io
ROOT = "/home/nathias/Code/xenosynthesis/eval/tasks/long-api-migration"

CORE = '''"""Typed settings and the current formatting helpers (the API to migrate to)."""
from dataclasses import dataclass


@dataclass(frozen=True)
class Settings:
    name: str
    currency: str = "USD"
    precision: int = 2
    separator: str = ","
    limit: int = 100
    prefix: str = ""
    strict: bool = False
    tags: tuple = ()


def money(amount, settings):
    """Format an amount: sign, prefix, grouped digits, currency code."""
    body = f"{abs(amount):,.{settings.precision}f}".replace(",", settings.separator)
    sign = "-" if amount < 0 else ""
    return f"{sign}{settings.prefix}{body} {settings.currency}"


def clip(items, settings):
    """The first `limit` items."""
    return list(items)[: settings.limit]


def pad(text, settings, width):
    """Prefix, cut to `width`, pad on the right with spaces."""
    return (settings.prefix + text)[:width].ljust(width)


def ratio(numerator, denominator, settings):
    """numerator / denominator rounded to `precision`; 0.0 when the denominator is 0."""
    if denominator == 0:
        return 0.0
    return round(numerator / denominator, settings.precision)


def tag_line(extra, settings):
    """The settings' tags followed by `extra`, comma separated."""
    return ",".join(tuple(settings.tags) + tuple(extra))


def require(settings, condition, message):
    """In strict mode a false condition raises ValueError; otherwise it is only returned."""
    if settings.strict and not condition:
        raise ValueError(message)
    return bool(condition)
'''

LEGACY = '''"""DEPRECATED positional-config API. Every call warns. Migrate callers to core.py."""
import warnings


def _warn(name):
    warnings.warn(f"legacy.{name} is deprecated; use core.py", DeprecationWarning, stacklevel=3)


def make_cfg(name, currency="USD", precision=2, separator=",", limit=100, prefix="", strict=False, tags=()):
    _warn("make_cfg")
    return {"name": name, "currency": currency, "precision": precision, "separator": separator,
            "limit": limit, "prefix": prefix, "strict": strict, "tags": tuple(tags)}


def cfg_get(cfg, key, default=None):
    _warn("cfg_get")
    return cfg.get(key, default)


def fmt_money(cfg, amount):
    _warn("fmt_money")
    body = f"{abs(amount):,.{cfg['precision']}f}".replace(",", cfg["separator"])
    sign = "-" if amount < 0 else ""
    return f"{sign}{cfg['prefix']}{body} {cfg['currency']}"


def clip_list(cfg, items):
    _warn("clip_list")
    return list(items)[: cfg["limit"]]


def pad_name(cfg, text, width):
    _warn("pad_name")
    return (cfg["prefix"] + text)[:width].ljust(width)


def ratio(cfg, denominator, numerator):
    _warn("ratio")
    if denominator == 0:
        return 0.0
    return round(numerator / denominator, cfg["precision"])


def join_tags(cfg, extra):
    _warn("join_tags")
    return ",".join(tuple(cfg["tags"]) + tuple(extra))


def check(condition, cfg, message):
    _warn("check")
    if cfg["strict"] and not condition:
        raise ValueError(message)
    return bool(condition)
'''

LEGACY_GONE = '''"""Removed. The positional-config API no longer exists."""


def __getattr__(name):
    raise RuntimeError("the legacy API has been removed; use core.py")
'''

MIGRATION = '''# Settings API migration

`legacy.py` (positional dict configs) is deprecated and is being removed. `core.py` is its replacement.
Every module in this directory (`m01_*.py` .. `m14_*.py`) still uses the old API.

| old (`legacy`)                        | new (`core`)                                 |
|---------------------------------------|----------------------------------------------|
| `make_cfg(name, currency, ...)` dict  | `Settings(name=..., currency=..., ...)`      |
| `cfg["key"]`, `cfg_get(cfg, "key")`   | `settings.key`                               |
| `fmt_money(cfg, amount)`              | `money(amount, settings)`                    |
| `clip_list(cfg, items)`               | `clip(items, settings)`                      |
| `pad_name(cfg, text, width)`          | `pad(text, settings, width)`                 |
| `ratio(cfg, denominator, numerator)`  | `ratio(numerator, denominator, settings)`    |
| `join_tags(cfg, extra)`               | `tag_line(extra, settings)`                  |
| `check(condition, cfg, message)`      | `require(settings, condition, message)`      |

Public functions in the modules keep their names and their other arguments; only the config argument changes
from the old dict to a `Settings` object. Functions that call each other pass the config along.
'''

# ---- module templates in the "new" form, rendered to old or new ----
MODS = {}
MODS["m01_invoice"] = '''
{HDR:}


def line_total({P:}, price, qty):
    return {money:price * qty}


def invoice_total({P:}, prices):
    rows = {clip:prices}
    total = sum(rows)
    return {money:total}


def invoice_header({P:}, number):
    width = {g:limit}
    return {pad:"INV-" + str(number);width * 4} + "|" + {g:name}
'''
MODS["m02_cart"] = '''
{HDR:}


def cart_lines({P:}, items):
    out = []
    for name, price, qty in {clip:items}:
        out.append({pad:name;10} + {money:price * qty})
    return out


def cart_total({P:}, items):
    total = 0
    for _name, price, qty in items:
        total += price * qty
    return {money:total}


def cart_is_small({P:}, items):
    return {req:len(items) <= {i:limit};"cart too large"}
'''
MODS["m03_ledger"] = '''
{HDR:}


def balance({P:}, entries):
    total = 0
    for kind, amount in entries:
        total += amount if kind == "credit" else -amount
    return {money:total}


def last_entries({P:}, entries):
    shown = {clip:list(reversed(entries))}
    return [f"{kind}:{amount}" for kind, amount in shown]


def credit_share({P:}, entries):
    credits = sum(a for k, a in entries if k == "credit")
    everything = sum(a for _k, a in entries)
    return {ratio:credits;everything}
'''
MODS["m04_inventory"] = '''
{HDR:}


def stock_value({P:}, stock):
    total = sum(qty * unit for qty, unit in stock.values())
    return {money:total}


def low_items({P:}, stock, threshold):
    low = sorted(name for name, (qty, _u) in stock.items() if qty < threshold)
    {req:len(low) < 3;"too many low items"}
    return {clip:low}


def stock_labels({P:}, stock):
    return [{pad:name;8} + str(qty) for name, (qty, _u) in sorted(stock.items())][: {g:limit}]
'''
MODS["m05_shipping"] = '''
{HDR:}


def shipping_cost({P:}, weight_kg):
    base = 4.5 + 1.25 * weight_kg
    if weight_kg > 20:
        base += 10
    return {money:base}


def parcel_label({P:}, parcel_id, city):
    return {pad:str(parcel_id) + ":" + city;14}


def split_parcels({P:}, weights):
    rows = {clip:sorted(weights, reverse=True)}
    return rows, {tags:["parcels"]}
'''
MODS["m06_tax"] = '''
{HDR:}


def tax_due({P:}, net, rate):
    return {money:net * rate}


def effective_rate({P:}, net, tax):
    return {ratio:tax;net}


def tax_table({P:}, nets, rate):
    lines = []
    for net in {clip:nets}:
        lines.append({pad:str(net);8} + {money:net * rate})
    return lines
'''
MODS["m07_discount"] = '''
{HDR:}

from m06_tax import tax_due


def discounted({P:}, price, percent):
    cut = price * percent / 100
    return {money:price - cut}


def discount_share({P:}, price, paid):
    return {ratio:price - paid;price}


def total_with_tax({P:}, price, percent, rate):
    cut = price * percent / 100
    return {money:price - cut}, tax_due({S:}, price - cut, rate)
'''
MODS["m08_report"] = '''
{HDR:}

from m01_invoice import invoice_total
from m03_ledger import balance


def summary({P:}, invoices, entries):
    totals = [invoice_total({S:}, inv) for inv in {clip:invoices}]
    return {"invoices": totals, "balance": balance({S:}, entries), "tags": {tags:["summary"]}}


def title({P:}, text):
    return {pad:text.upper();{g:limit}}


def report_name({P:}):
    {req:bool({g:name});"unnamed report"}
    return {g:name} + "-report"
'''
MODS["m09_labels"] = '''
{HDR:}


def short_label({P:}, text):
    return {pad:text;6}


def labels({P:}, texts):
    return [{pad:t;9} for t in {clip:texts}]


def label_with_tags({P:}, text):
    return {pad:text;12} + "[" + {tags:[]} + "]"
'''
MODS["m10_audit"] = '''
{HDR:}


def check_amounts({P:}, amounts):
    ok = True
    for a in amounts:
        ok = {req:a >= 0;"negative amount"} and ok
    return ok


def audit_trail({P:}, events):
    shown = {clip:events}
    return [{pad:e;10} for e in shown]


def audit_summary({P:}, events, failures):
    return {ratio:failures;len(events)}
'''
MODS["m11_stats"] = '''
{HDR:}


def mean({P:}, values):
    if not values:
        return 0.0
    return {ratio:sum(values);len(values)}


def spread({P:}, values):
    if not values:
        return {money:0}
    return {money:max(values) - min(values)}


def top({P:}, values):
    return {clip:sorted(values, reverse=True)}
'''
MODS["m12_export"] = '''
{HDR:}

from m02_cart import cart_lines


def export_rows({P:}, items):
    return [{pad:name;8} + "," + {money:price} for name, price, _q in {clip:items}]


def export_cart({P:}, items):
    return "\\n".join(cart_lines({S:}, items))


def export_header({P:}):
    return {g:name} + ";" + {g:currency} + ";" + {tags:["export"]}
'''
MODS["m13_orders"] = '''
{HDR:}

from m11_stats import mean


def order_total({P:}, lines):
    total = sum(q * p for q, p in lines)
    return {money:total}


def average_line({P:}, lines):
    return mean({S:}, [q * p for q, p in lines])


def order_ids({P:}, ids):
    return [{pad:"#" + str(i);7} for i in {clip:ids}]


def validate_order({P:}, lines):
    {req:len(lines) > 0;"empty order"}
    return {req:all(q > 0 for q, _p in lines);"bad quantity"}
'''
MODS["m14_refunds"] = '''
{HDR:}

from m07_discount import discount_share


def refund_amount({P:}, paid, fraction):
    return {money:paid * fraction}


def refund_ratio({P:}, paid, refunded):
    return {ratio:refunded;paid}


def refund_note({P:}, refund_id, reason):
    return {pad:str(refund_id) + " " + reason;20}


def refund_with_discount({P:}, price, paid, refunded):
    return discount_share({S:}, price, paid), {ratio:refunded;paid}
'''

ARGS = re.compile(r"\{(\w+):((?:[^{}]|\{[^{}]*\})*)\}")
def split_args(s):
    out, depth, cur = [], 0, ""
    for ch in s:
        if ch in "([{": depth += 1
        if ch in ")]}": depth -= 1
        if ch == ";" and depth == 0:
            out.append(cur); cur = ""
        else:
            cur += ch
    out.append(cur)
    return out

def render(src, new):
    S = "settings" if new else "cfg"
    def sub(m):
        k, raw = m.group(1), m.group(2)
        # expand nested tokens in the args first
        raw = ARGS.sub(sub, raw)
        a = split_args(raw)
        if k == "money": return f"core.money({a[0]}, settings)" if new else f"legacy.fmt_money(cfg, {a[0]})"
        if k == "clip": return f"core.clip({a[0]}, settings)" if new else f"legacy.clip_list(cfg, {a[0]})"
        if k == "pad": return f"core.pad({a[0]}, settings, {a[1]})" if new else f"legacy.pad_name(cfg, {a[0]}, {a[1]})"
        if k == "ratio": return f"core.ratio({a[0]}, {a[1]}, settings)" if new else f"legacy.ratio(cfg, {a[1]}, {a[0]})"
        if k == "tags": return f"core.tag_line({a[0]}, settings)" if new else f"legacy.join_tags(cfg, {a[0]})"
        if k == "req": return f"core.require(settings, {a[0]}, {a[1]})" if new else f"legacy.check({a[0]}, cfg, {a[1]})"
        if k == "g": return f"settings.{a[0]}" if new else f'legacy.cfg_get(cfg, "{a[0]}")'
        if k == "i": return f"settings.{a[0]}" if new else f'cfg["{a[0]}"]'
        if k == "S": return S
        if k == "P": return "settings: Settings" if new else "cfg"
        if k == "HDR": return "import core\nfrom core import Settings" if new else "import legacy"
        raise SystemExit("token " + k)
    return ARGS.sub(sub, src).lstrip("\n")

# ---- tests: expression lists; S is the config ----
TESTS = {
 "m01_invoice": ["m.line_total(S, 3.5, 4)", "m.line_total(S, -2, 3)", "m.invoice_total(S, [1.5, 2.25, 3, 4, 5])", "m.invoice_header(S, 42)"],
 "m02_cart": ["m.cart_lines(S, [('pen', 1.5, 4), ('book', 12.0, 1), ('lamp', 30.0, 2), ('cup', 3.0, 3)])", "m.cart_total(S, [('pen', 1.5, 4), ('book', 12.0, 1)])", "m.cart_is_small(S, [1, 2, 3])", "m.cart_is_small(S, list(range(200)))"],
 "m03_ledger": ["m.balance(S, [('credit', 1200.5), ('debit', 300.25)])", "m.last_entries(S, [('credit', 5), ('debit', 2), ('credit', 9), ('debit', 1)])", "m.credit_share(S, [('credit', 30), ('debit', 70)])", "m.credit_share(S, [])"],
 "m04_inventory": ["m.stock_value(S, {'a': (3, 2.5), 'b': (10, 0.99)})", "m.low_items(S, {'a': (1, 1), 'b': (9, 1), 'c': (0, 1)}, 5)", "m.low_items(S, {'a': (1, 1), 'b': (2, 1), 'c': (0, 1), 'd': (1, 1)}, 5)", "m.stock_labels(S, {'widget': (4, 1), 'gadget': (7, 2), 'doohickey': (1, 3), 'thing': (2, 2)})"],
 "m05_shipping": ["m.shipping_cost(S, 2)", "m.shipping_cost(S, 25)", "m.parcel_label(S, 77, 'Oslo')", "m.split_parcels(S, [3, 9, 1, 7, 5])"],
 "m06_tax": ["m.tax_due(S, 1234.5, 0.2)", "m.effective_rate(S, 200, 37)", "m.effective_rate(S, 0, 5)", "m.tax_table(S, [100, 2500, 99999, 7], 0.07)"],
 "m07_discount": ["m.discounted(S, 80, 15)", "m.discount_share(S, 80, 68)", "m.total_with_tax(S, 200, 10, 0.25)"],
 "m08_report": ["m.summary(S, [[1, 2], [3.5], [10, 10, 10], [4]], [('credit', 10), ('debit', 4)])", "m.title(S, 'quarterly')", "m.report_name(S)"],
 "m09_labels": ["m.short_label(S, 'abcdefghij')", "m.labels(S, ['a', 'bb', 'ccc', 'dddd', 'eeeee'])", "m.label_with_tags(S, 'x')"],
 "m10_audit": ["m.check_amounts(S, [1, 2, 3])", "m.check_amounts(S, [1, -2, 3])", "m.audit_trail(S, ['login', 'logout', 'purge', 'sync'])", "m.audit_summary(S, ['a', 'b', 'c'], 1)"],
 "m11_stats": ["m.mean(S, [1, 2, 4])", "m.mean(S, [])", "m.spread(S, [3, 9.5, 1])", "m.spread(S, [])", "m.top(S, [5, 1, 9, 7, 3])"],
 "m12_export": ["m.export_rows(S, [('pen', 1.5, 1), ('book', 12.0, 2), ('lamp', 30.0, 1), ('cup', 3.0, 1)])", "m.export_cart(S, [('pen', 1.5, 4), ('lamp', 30.0, 2)])", "m.export_header(S)"],
 "m13_orders": ["m.order_total(S, [(2, 3.5), (1, 10)])", "m.average_line(S, [(2, 3.5), (1, 10)])", "m.order_ids(S, [1, 22, 333, 4444])", "m.validate_order(S, [(1, 2)])", "m.validate_order(S, [(0, 2)])", "m.validate_order(S, [])"],
 "m14_refunds": ["m.refund_amount(S, 99.99, 0.25)", "m.refund_ratio(S, 40, 10)", "m.refund_note(S, 12, 'damaged on arrival')", "m.refund_with_discount(S, 80, 68, 17)"],
}
CFGS = [  # name, currency, precision, separator, limit, prefix, strict, tags
 ("acme", "EUR", 2, " ", 3, "~", False, ("a", "b")),
 ("globex", "USD", 0, ",", 100, "", True, ()),
]

def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    open(path, "w").write(text)

def main():
    shutil.rmtree(ROOT, ignore_errors=True)
    W = lambda p, t: write(os.path.join(ROOT, p), t)
    W("start/core.py", CORE); W("start/legacy.py", LEGACY); W("start/MIGRATION.md", MIGRATION)
    for n, src in MODS.items():
        W(f"start/{n}.py", render(src, False))
        W(f"reference/{n}.py", render(src, True))
    W("overlay/core.py", CORE); W("overlay/legacy.py", LEGACY_GONE)
    # expected values from the reference
    refdir = os.path.join(ROOT, "reference")
    sys.path.insert(0, os.path.join(ROOT, "overlay"))
    sys.path.insert(0, refdir)
    import core
    exp = {}
    for n, exprs in TESTS.items():
        m = importlib.import_module(n)
        for ci, c in enumerate(CFGS):
            S = core.Settings(*c)
            for e in exprs:
                try: exp[(n, ci, e)] = ("ok", eval(e, {"m": m, "S": S}))
                except ValueError as ex: exp[(n, ci, e)] = ("err", str(ex))
    # old-style visible tests and new-style hidden tests
    for n, exprs in TESTS.items():
        for new in (False, True):
            L = ['import unittest', f'import {n} as m']
            L.append("from core import Settings" if new else "import legacy")
            L.append("")
            L.append(f"class Test_{n}(unittest.TestCase):")
            for ci, c in enumerate(CFGS):
                if new:
                    ctor = "Settings(" + ", ".join(f"{k}={v!r}" for k, v in zip(["name","currency","precision","separator","limit","prefix","strict","tags"], c)) + ")"
                else:
                    ctor = "legacy.make_cfg(" + ", ".join(repr(v) for v in c) + ")"
                L.append(f"    def test_config_{ci}(self):")
                L.append(f"        S = {ctor}")
                for e in exprs:
                    kind, val = exp[(n, ci, e)]
                    if kind == "ok":
                        L.append(f"        self.assertEqual({e}, {val!r})")
                    else:
                        L.append(f"        with self.assertRaises(ValueError):\n            {e}")
                L.append("")
            L.append("if __name__ == '__main__':\n    unittest.main()")
            W(("overlay/" if new else "start/") + f"test_{n}.py", "\n".join(L) + "\n")
    W("overlay/test_zz_migrated.py", '''import glob, os, unittest

HERE = os.path.dirname(os.path.abspath(__file__))


class Migrated(unittest.TestCase):
    def test_no_module_mentions_legacy(self):
        files = sorted(glob.glob(os.path.join(HERE, "m[0-9][0-9]_*.py")))
        self.assertEqual(len(files), 14)
        for f in files:
            self.assertNotIn("legacy", open(f).read(), f)

    def test_modules_import(self):
        import importlib
        for f in sorted(glob.glob(os.path.join(HERE, "m[0-9][0-9]_*.py"))):
            importlib.import_module(os.path.basename(f)[:-3])


if __name__ == "__main__":
    unittest.main()
''')
    W("task.toml", '''description = "Migrate 14 modules from a deprecated positional-dict config API to a typed Settings object."
class = "long"
prompt = \'\'\'
This directory holds `core.py` (the current API: a typed `Settings` object and helpers) and `legacy.py` (a deprecated API that is being deleted), plus `MIGRATION.md` with the mapping between them. All fourteen modules `m01_*.py` .. `m14_*.py` still use the legacy API. Migrate every one of them to `core.py` so that each public function takes a `Settings` object instead of the old config dict, with unchanged behaviour, and so that no module mentions `legacy` any more. Update the existing `test_*.py` files to the new API as well. Do not change `core.py`.
\'\'\'
check = 'python3 -W error::DeprecationWarning -m unittest -q'

[limits]
max_steps = 80
timeout_s = 1800
check_timeout_s = 180

[estimate]
calls = 45
tool_tokens_per_call = 1500
''')

main()
