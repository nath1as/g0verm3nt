import unittest
import cli as m
from fixtures import DATA, DATA2, SELL_SKU, digest


class Test_cli(unittest.TestCase):
    def test_main(self):
        self.assertEqual(digest(m.main(["top"], ["AB1234|Red Hammer|3|1000|tools", "CD5678|Big Saw|9|250|tools"])), '054770ffd130')

    def test_main(self):
        self.assertEqual(digest(m.main(["units"], ["AB1234|Red Hammer|3|1000|tools", "CD5678|Big Saw|9|250|tools"])), 'd0d0c96e4d7b')

    def test_main(self):
        self.assertEqual(digest(m.main(["csv"], ["AB1234|Red Hammer|3|1000|tools"])), '051a89f5daca')

    def test_cmd_skus(self):
        self.assertEqual(digest(m.cmd_skus(DATA)), '241f26f2af64')

    def test_cmd_units(self):
        self.assertEqual(digest(m.cmd_units(DATA)), '89cc7357bf95')

    def test_cmd_prices(self):
        self.assertEqual(digest(m.cmd_prices(DATA)), 'a2c04a070f3a')

    def test_cmd_worth(self):
        self.assertEqual(digest(m.cmd_worth(DATA)), 'e46e76b13784')

    def test_cmd_cheap(self):
        self.assertEqual(digest(m.cmd_cheap(DATA)), 'b0b66a896d0e')

    def test_cmd_empty(self):
        self.assertEqual(digest(m.cmd_empty(DATA)), '8a0ba6a59f85')

    def test_cmd_cats(self):
        self.assertEqual(digest(m.cmd_cats(DATA)), 'fa401b9e6660')

    def test_cmd_titles(self):
        self.assertEqual(digest(m.cmd_titles(DATA)), 'b7c2a9f6c798')

    def test_cmd_best(self):
        self.assertEqual(digest(m.cmd_best(DATA)), 'fb988034634f')

    def test_cmd_labels(self):
        self.assertEqual(digest(m.cmd_labels(DATA)), '56daad7be9cb')

    def test_cmd_lowest(self):
        self.assertEqual(digest(m.cmd_lowest(DATA)), '0d0f9e3bc1c1')

    def test_cmd_problems(self):
        self.assertEqual(digest(m.cmd_problems(DATA)), '17be5f2fc43a')

    def test_cmd_restocked(self):
        self.assertEqual(digest(m.cmd_restocked(DATA)), '81dd6e64bfc0')

    def test_cmd_export(self):
        self.assertEqual(digest(m.cmd_export(DATA)), '53e5eebb0314')

    def test_cmd_quantities_by_cat(self):
        self.assertEqual(digest(m.cmd_quantities_by_cat(DATA)), '2e8ce8c29a02')

    def test_cmd_value_by_cat(self):
        self.assertEqual(digest(m.cmd_value_by_cat(DATA)), 'b29e156616c6')

    def test_cmd_longest_title(self):
        self.assertEqual(digest(m.cmd_longest_title(DATA)), 'e0f6c0fffc99')

    def test_cmd_price_list(self):
        self.assertEqual(digest(m.cmd_price_list(DATA)), 'bbcba667dfe2')

    def test_cmd_restock_plan(self):
        self.assertEqual(digest(m.cmd_restock_plan(DATA)), 'a2c8110399df')

    def test_cmd_duplicates(self):
        self.assertEqual(digest(m.cmd_duplicates(DATA)), '875a84297cc7')

    def test_cmd_summary(self):
        self.assertEqual(digest(m.cmd_summary(DATA)), 'bece94233f87')


if __name__ == '__main__':
    unittest.main()
