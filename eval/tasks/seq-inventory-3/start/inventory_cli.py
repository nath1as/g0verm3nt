"""Command line report of an inventory file."""
import sys

from inventory import Inventory, InventoryError


def main(argv, out=None):
    """`report FILE [--low N]`: one `SKU<TAB>qty` line per SKU, sorted by SKU; with `--low N` only
    the SKUs below N (zero stock included). Return the exit code (2 on an error, which is printed
    as `error: ...`)."""
    raise NotImplementedError


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
