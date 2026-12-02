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


class LowStockAndPersistenceTests(unittest.TestCase):
    def test_low_stock(self):
        inv = Inventory()
        inv.add("a", 5)
        inv.add("b", 2)
        inv.add("c", 1)
        inv.remove("c", 1)
        self.assertEqual(inv.low_stock(3), [("C", 0), ("B", 2)])
        self.assertEqual(inv.low_stock(1), [("C", 0)])
        self.assertEqual(inv.low_stock(0), [])

    def test_save_and_load_round_trip(self):
        import os
        import tempfile

        inv = Inventory()
        inv.add("b", 2)
        inv.add("a", 7)
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "inv.json")
            inv.save(path)
            text = open(path).read()
            self.assertEqual(text, '{\n  "items": {\n    "A": 7,\n    "B": 2\n  }\n}\n')
            back = Inventory.load(path)
            self.assertEqual(back.stock("A"), 7)
            self.assertEqual(back.skus(), ["A", "B"])

    def test_load_errors_are_inventory_errors(self):
        import os
        import tempfile

        with tempfile.TemporaryDirectory() as d:
            with self.assertRaises(InventoryError):
                Inventory.load(os.path.join(d, "missing.json"))
            bad = os.path.join(d, "bad.json")
            open(bad, "w").write("{not json")
            with self.assertRaises(InventoryError):
                Inventory.load(bad)
            neg = os.path.join(d, "neg.json")
            open(neg, "w").write('{"items": {"A": -1}}')
            with self.assertRaises(InventoryError):
                Inventory.load(neg)


if __name__ == "__main__":
    unittest.main()
