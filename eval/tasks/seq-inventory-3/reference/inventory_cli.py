"""Command line report of an inventory file."""
import sys

from inventory import Inventory, InventoryError


def main(argv, out=None):
    """`report FILE [--low N]`: one `SKU<TAB>qty` line per known SKU (zero stock included, see
    `Inventory.items()`), sorted by SKU; with `--low N` only the SKUs below N, still sorted by SKU.
    Output goes to `out`. Return the exit code: 0, or 2 on any error (bad usage, bad N, unreadable
    file), which is printed to `out` as `error: ...` instead of raising. See CONVENTIONS.md."""
    out = out or sys.stdout
    args = list(argv)
    try:
        if len(args) < 2 or args[0] != "report":
            raise InventoryError("usage: report FILE [--low N]")
        inv = Inventory.load(args[1])
        if len(args) == 4 and args[2] == "--low":
            try:
                n = int(args[3])
            except ValueError as e:
                raise InventoryError(f"bad threshold: {args[3]!r}") from e
            rows = sorted(inv.low_stock(n))
        elif len(args) == 2:
            rows = inv.items()
        else:
            raise InventoryError("usage: report FILE [--low N]")
    except InventoryError as e:
        print(f"error: {e}", file=out)
        return 2
    for sku, qty in rows:
        print(f"{sku}\t{qty}", file=out)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
