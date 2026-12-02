import unittest

from inventory import Inventory, InventoryError


class InventoryTests(unittest.TestCase):
    def test_add_and_stock(self):
        inv = Inventory()
        inv.add("ab-1", 3)
        inv.add(" AB-1 ", 2)
        self.assertEqual(inv.stock("AB-1"), 5)
        self.assertEqual(inv.stock("nope"), 0)

    def test_remove(self):
        inv = Inventory()
        inv.add("x", 4)
        inv.remove("x", 1)
        self.assertEqual(inv.stock("x"), 3)

    def test_remove_too_much(self):
        inv = Inventory()
        inv.add("x", 1)
        with self.assertRaises(InventoryError) as cm:
            inv.remove("x", 2)
        self.assertIn("X", str(cm.exception))

    def test_bad_quantities_and_skus(self):
        inv = Inventory()
        for bad in (0, -3, 1.5, True, "2"):
            with self.assertRaises(InventoryError):
                inv.add("x", bad)
        with self.assertRaises(InventoryError):
            inv.add("   ", 1)

    def test_skus_lists_only_positive_stock_sorted(self):
        inv = Inventory()
        inv.add("b", 1)
        inv.add("a", 2)
        inv.add("c", 1)
        inv.remove("c", 1)
        self.assertEqual(inv.skus(), ["A", "B"])


if __name__ == "__main__":
    unittest.main()
