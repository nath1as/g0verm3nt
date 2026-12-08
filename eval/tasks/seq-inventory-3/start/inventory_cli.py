"""Command line report of an inventory file."""
import sys

from inventory import Inventory, InventoryError


def main(argv, out=None):
    """`report FILE [--low N]`: one `SKU<TAB>qty` line per known SKU (zero stock included, see
    `Inventory.items()`), sorted by SKU; with `--low N` only the SKUs below N, still sorted by SKU.
    Output goes to `out`. Return the exit code: 0, or 2 on any error (bad usage, bad N, unreadable
    file), which is printed to `out` as `error: ...` instead of raising. See CONVENTIONS.md."""
    raise NotImplementedError


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
