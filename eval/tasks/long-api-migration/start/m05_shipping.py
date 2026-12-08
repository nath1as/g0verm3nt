import legacy


def shipping_cost(cfg, weight_kg):
    base = 4.5 + 1.25 * weight_kg
    if weight_kg > 20:
        base += 10
    return legacy.fmt_money(cfg, base)


def parcel_label(cfg, parcel_id, city):
    return legacy.pad_name(cfg, str(parcel_id) + ":" + city, 14)


def split_parcels(cfg, weights):
    rows = legacy.clip_list(cfg, sorted(weights, reverse=True))
    return rows, legacy.join_tags(cfg, ["parcels"])
