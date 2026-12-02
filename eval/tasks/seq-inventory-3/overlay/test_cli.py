import io
import os
import tempfile
import unittest

from inventory import Inventory
from inventory_cli import main


class CliTests(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.path = os.path.join(self.dir.name, "inv.json")
        inv = Inventory()
        inv.add("b", 2)
        inv.add("a", 9)
        inv.add("c", 1)
        inv.remove("c", 1)
        inv.save(self.path)

    def tearDown(self):
        self.dir.cleanup()

    def run_cli(self, *argv):
        out = io.StringIO()
        code = main(list(argv), out)
        return code, out.getvalue()

    def test_report_lists_every_sku_sorted(self):
        self.assertEqual(self.run_cli("report", self.path), (0, "A\t9\nB\t2\nC\t0\n"))

    def test_report_low(self):
        self.assertEqual(self.run_cli("report", self.path, "--low", "3"), (0, "B\t2\nC\t0\n"))

    def test_errors_exit_2(self):
        code, text = self.run_cli("report", os.path.join(self.dir.name, "nope.json"))
        self.assertEqual(code, 2)
        self.assertTrue(text.startswith("error: "))
        code, text = self.run_cli("report", self.path, "--low", "many")
        self.assertEqual((code, text.startswith("error: ")), (2, True))
        self.assertEqual(self.run_cli()[0], 2)
