import legacy

from m02_cart import cart_lines


def export_rows(cfg, items):
    return [legacy.pad_name(cfg, name, 8) + "," + legacy.fmt_money(cfg, price) for name, price, _q in legacy.clip_list(cfg, items)]


def export_cart(cfg, items):
    return "\n".join(cart_lines(cfg, items))


def export_header(cfg):
    return legacy.cfg_get(cfg, "name") + ";" + legacy.cfg_get(cfg, "currency") + ";" + legacy.join_tags(cfg, ["export"])
