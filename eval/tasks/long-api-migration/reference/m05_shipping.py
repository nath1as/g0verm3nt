import core
from core import Settings


def shipping_cost(settings: Settings, weight_kg):
    base = 4.5 + 1.25 * weight_kg
    if weight_kg > 20:
        base += 10
    return core.money(base, settings)


def parcel_label(settings: Settings, parcel_id, city):
    return core.pad(str(parcel_id) + ":" + city, settings, 14)


def split_parcels(settings: Settings, weights):
    rows = core.clip(sorted(weights, reverse=True), settings)
    return rows, core.tag_line(["parcels"], settings)
