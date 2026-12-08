import legacy

from m01_invoice import invoice_total
from m03_ledger import balance


def summary(cfg, invoices, entries):
    totals = [invoice_total(cfg, inv) for inv in legacy.clip_list(cfg, invoices)]
    return {"invoices": totals, "balance": balance(cfg, entries), "tags": legacy.join_tags(cfg, ["summary"])}


def title(cfg, text):
    return legacy.pad_name(cfg, text.upper(), legacy.cfg_get(cfg, "limit"))


def report_name(cfg):
    legacy.check(bool(legacy.cfg_get(cfg, "name")), cfg, "unnamed report")
    return legacy.cfg_get(cfg, "name") + "-report"
