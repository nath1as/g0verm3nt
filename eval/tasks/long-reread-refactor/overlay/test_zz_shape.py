import dataclasses
import glob
import os
import re
import unittest

import records

HERE = os.path.dirname(os.path.abspath(__file__))


class Shape(unittest.TestCase):
    def test_record_is_a_frozen_ordered_dataclass(self):
        R = records.Record
        self.assertTrue(dataclasses.is_dataclass(R))
        self.assertEqual([f.name for f in dataclasses.fields(R)], ["sku", "title", "quantity", "unit_price", "category"])
        r = R("A", "t", 1, 2, "c")
        with self.assertRaises(dataclasses.FrozenInstanceError):
            r.quantity = 5
        self.assertEqual(hash(r), hash(R("A", "t", 1, 2, "c")))
        self.assertLess(R("A", "t", 1, 2, "c"), R("B", "a", 0, 0, "a"))
        self.assertLess(R("A", "a", 1, 2, "c"), R("A", "b", 0, 0, "a"))

    def test_helpers(self):
        r = records.Record("A", "t", 3, 10, "c")
        self.assertEqual(records.total(r), 30)
        self.assertEqual(records.with_quantity(r, 9), records.Record("A", "t", 9, 10, "c"))
        self.assertEqual(records.with_price(r, 1), records.Record("A", "t", 3, 1, "c"))
        self.assertEqual(records.with_category(r, "z"), records.Record("A", "t", 3, 10, "z"))
        for gone in ("make_record", "with_qty", "with_cat", "SKU", "TITLE", "QTY", "PRICE", "CAT", "FIELDS"):
            self.assertFalse(hasattr(records, gone), gone)

    def test_no_index_access_left(self):
        pat = re.compile(r"\b(r|a|b|rec|row)\[(\d|SKU|TITLE|QTY|PRICE|CAT)\]|\[(SKU|TITLE|QTY|PRICE|CAT)\]|\bmake_record\b|\bwith_(qty|cat)\b")
        for f in sorted(glob.glob(os.path.join(HERE, "*.py"))):
            if os.path.basename(f).startswith("test_") or os.path.basename(f) == "fixtures.py":
                continue
            text = open(f).read()
            self.assertIsNone(pat.search(text), f)


if __name__ == "__main__":
    unittest.main()
