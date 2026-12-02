# Shipping rules

1. The zone of an order is `zone_for(country)` from `regions.py`.
2. The base cost comes from `data/rates.json`: take the first band whose `up_to_kg` is at least the total weight of the order (weight of an item times its quantity, summed) and read the price for the order's zone. An order heavier than the last band pays the last band's price plus 0.50 for every started kilogram above the last band's limit.
3. An order whose `subtotal` is 100.00 or more ships free, unless its zone is `remote`: free shipping never applies to the remote zone.
4. The remote zone adds a flat surcharge of 4.00 on top of the base cost, always.
5. Money is `decimal.Decimal`, rounded to cents half up.
