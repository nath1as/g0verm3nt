import legacy


def tax_due(cfg, net, rate):
    return legacy.fmt_money(cfg, net * rate)


def effective_rate(cfg, net, tax):
    return legacy.ratio(cfg, net, tax)


def tax_table(cfg, nets, rate):
    lines = []
    for net in legacy.clip_list(cfg, nets):
        lines.append(legacy.pad_name(cfg, str(net), 8) + legacy.fmt_money(cfg, net * rate))
    return lines
