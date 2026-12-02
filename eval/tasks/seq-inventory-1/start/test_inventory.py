import unittest

from inventory import Inventory, InventoryError


class InventoryTests(unittest.TestCase):
    def test_add_and_stock(self):
        inv = Inventory()
        inv.add("ab-1", 3)
        inv.add(" AB-1 ", 2)
        self.assertEqual(inv.stock("AB-1"), 5)

    def test_remove(self):
        inv = Inventory()
        inv.add("x", 4)
        inv.remove("x", 1)
        self.assertEqual(inv.stock("x"), 3)


if __name__ == "__main__":
    unittest.main()
