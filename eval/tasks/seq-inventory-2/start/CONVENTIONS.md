# Conventions of this project

- A SKU is an upper-case string without surrounding spaces. `" ab-1 "` and `"AB-1"` are the same SKU. An empty SKU is an `InventoryError`.
- A quantity is an `int` of at least 1. Anything else (zero, negative, float, bool) is an `InventoryError`.
- Removing more than is in stock is an `InventoryError`; the message names the SKU, what is in stock and what was asked.
- A SKU that was added and later removed down to zero stays known with quantity 0.
- `skus()` lists the SKUs with stock above zero, sorted.
- All errors are `inventory.InventoryError`; the code never raises bare `ValueError`.

## Persistence (added in step 2)

- Files are JSON of the form `{"items": {"SKU": quantity, ...}}`, written with `sort_keys=True`, `indent=2` and a trailing newline.
- `Inventory.load(path)` returns a new inventory. A missing file, bad JSON or a bad quantity is an `InventoryError`.
- Every known SKU is saved, including those with quantity 0, and `load` restores them (a loaded quantity may be 0). A negative or non-`int` quantity in a file is a bad quantity; a malformed structure is an `InventoryError` too.
- `low_stock(threshold)` lists every known SKU below `threshold`, zero stock included, sorted by quantity and then SKU.
