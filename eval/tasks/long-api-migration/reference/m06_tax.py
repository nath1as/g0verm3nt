import core
from core import Settings


def tax_due(settings: Settings, net, rate):
    return core.money(net * rate, settings)


def effective_rate(settings: Settings, net, tax):
    return core.ratio(tax, net, settings)


def tax_table(settings: Settings, nets, rate):
    lines = []
    for net in core.clip(nets, settings):
        lines.append(core.pad(str(net), settings, 8) + core.money(net * rate, settings))
    return lines
