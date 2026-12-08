import core
from core import Settings

from m01_invoice import invoice_total
from m03_ledger import balance


def summary(settings: Settings, invoices, entries):
    totals = [invoice_total(settings, inv) for inv in core.clip(invoices, settings)]
    return {"invoices": totals, "balance": balance(settings, entries), "tags": core.tag_line(["summary"], settings)}


def title(settings: Settings, text):
    return core.pad(text.upper(), settings, settings.limit)


def report_name(settings: Settings):
    core.require(settings, bool(settings.name), "unnamed report")
    return settings.name + "-report"
