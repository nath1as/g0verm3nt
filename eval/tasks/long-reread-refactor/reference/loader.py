"""Parsing and printing records in several line formats."""
from records import Record, with_quantity


def clamp_quantity(rows, lo, hi):
    """Quantities limited to lo..hi."""
    return [with_quantity(r, min(max(r.quantity, lo), hi)) for r in rows]


def drop_empty(rows):
    """Records with a title and at least one unit."""
    return [r for r in rows if r.title and r.quantity > 0]


def parse_pipe(text):
    """Parse one 'pipe' separated line: sku, title, quantity, price, cat."""
    sku, title, quantity, price, cat = text.strip().split("|")
    return Record(sku.strip(), title.strip(), int(quantity), int(price), cat.strip())


def parse_tab(text):
    """Parse one 'tab' separated line: sku, title, quantity, price, cat."""
    sku, title, quantity, price, cat = text.strip().split("\t")
    return Record(sku.strip(), title.strip(), int(quantity), int(price), cat.strip())


def parse_comma(text):
    """Parse one 'comma' separated line: sku, title, quantity, price, cat."""
    sku, title, quantity, price, cat = text.strip().split(",")
    return Record(sku.strip(), title.strip(), int(quantity), int(price), cat.strip())


def parse_colon(text):
    """Parse one 'colon' separated line: sku, title, quantity, price, cat."""
    sku, title, quantity, price, cat = text.strip().split(":")
    return Record(sku.strip(), title.strip(), int(quantity), int(price), cat.strip())


def parse_semi(text):
    """Parse one 'semi' separated line: cat, sku, title, quantity, price."""
    cat, sku, title, quantity, price = text.strip().split(";")
    return Record(sku.strip(), title.strip(), int(quantity), int(price), cat.strip())


def parse_dash(text):
    """Parse one 'dash' separated line: title, sku, cat, price, quantity."""
    title, sku, cat, price, quantity = text.strip().split("~")
    return Record(sku.strip(), title.strip(), int(quantity), int(price), cat.strip())


def parse_hash(text):
    """Parse one 'hash' separated line: sku, cat, title, quantity, price."""
    sku, cat, title, quantity, price = text.strip().split("#")
    return Record(sku.strip(), title.strip(), int(quantity), int(price), cat.strip())


def parse_amp(text):
    """Parse one 'amp' separated line: sku, title, price, quantity, cat."""
    sku, title, price, quantity, cat = text.strip().split("&")
    return Record(sku.strip(), title.strip(), int(quantity), int(price), cat.strip())


def to_line_pipe(r):
    """One 'pipe' separated line for a record."""
    fields = [r.sku, r.title, str(r.quantity), str(r.unit_price), r.category]
    return "|".join(fields)


def to_line_tab(r):
    """One 'tab' separated line for a record."""
    fields = [r.sku, r.title, str(r.quantity), str(r.unit_price), r.category]
    return "\t".join(fields)


def to_line_comma(r):
    """One 'comma' separated line for a record."""
    fields = [r.sku, r.title, str(r.quantity), str(r.unit_price), r.category]
    return ",".join(fields)


def to_line_colon(r):
    """One 'colon' separated line for a record."""
    fields = [r.sku, r.title, str(r.quantity), str(r.unit_price), r.category]
    return ":".join(fields)


def to_line_semi(r):
    """One 'semi' separated line for a record."""
    fields = [r.sku, r.title, str(r.quantity), str(r.unit_price), r.category]
    return ";".join(fields)


def to_line_dash(r):
    """One 'dash' separated line for a record."""
    fields = [r.sku, r.title, str(r.quantity), str(r.unit_price), r.category]
    return "~".join(fields)


def to_line_hash(r):
    """One 'hash' separated line for a record."""
    fields = [r.sku, r.title, str(r.quantity), str(r.unit_price), r.category]
    return "#".join(fields)


def to_line_amp(r):
    """One 'amp' separated line for a record."""
    fields = [r.sku, r.title, str(r.quantity), str(r.unit_price), r.category]
    return "&".join(fields)


def load_pipe(lines):
    """Parse every non-blank line with parse_pipe."""
    return [parse_pipe(ln) for ln in lines if ln.strip()]


def load_comma(lines):
    """Parse every non-blank line with parse_comma."""
    return [parse_comma(ln) for ln in lines if ln.strip()]


def load_colon(lines):
    """Parse every non-blank line with parse_colon."""
    return [parse_colon(ln) for ln in lines if ln.strip()]


def dump_pipe(rows):
    """Every record as one 'pipe' line, in input order."""
    return [to_line_pipe(r) for r in rows]


def dump_tab(rows):
    """Every record as one 'tab' line, in input order."""
    return [to_line_tab(r) for r in rows]


def dump_comma(rows):
    """Every record as one 'comma' line, in input order."""
    return [to_line_comma(r) for r in rows]


def dump_colon(rows):
    """Every record as one 'colon' line, in input order."""
    return [to_line_colon(r) for r in rows]


def dump_semi(rows):
    """Every record as one 'semi' line, in input order."""
    return [to_line_semi(r) for r in rows]


def dump_dash(rows):
    """Every record as one 'dash' line, in input order."""
    return [to_line_dash(r) for r in rows]


def dump_hash(rows):
    """Every record as one 'hash' line, in input order."""
    return [to_line_hash(r) for r in rows]


def dump_amp(rows):
    """Every record as one 'amp' line, in input order."""
    return [to_line_amp(r) for r in rows]


def roundtrip_pipe(rows):
    """Print and parse again: the result must equal the input."""
    return [parse_pipe(to_line_pipe(r)) for r in rows]


def roundtrip_tab(rows):
    """Print and parse again: the result must equal the input."""
    return [parse_tab(to_line_tab(r)) for r in rows]


def roundtrip_comma(rows):
    """Print and parse again: the result must equal the input."""
    return [parse_comma(to_line_comma(r)) for r in rows]


def roundtrip_colon(rows):
    """Print and parse again: the result must equal the input."""
    return [parse_colon(to_line_colon(r)) for r in rows]
