import unittest
import merge as m
from fixtures import DATA, DATA2, SELL_SKU, digest


class Test_merge(unittest.TestCase):
    def test_only_in_left(self):
        self.assertEqual(digest(m.only_in_left(DATA, DATA2)), '7156e6d8e76b')

    def test_only_in_right(self):
        self.assertEqual(digest(m.only_in_right(DATA, DATA2)), '866796aba5b6')

    def test_merge_higher_price(self):
        self.assertEqual(digest(m.merge_higher_price(DATA, DATA2)), '7e3b7db6309b')

    def test_merge_lower_price(self):
        self.assertEqual(digest(m.merge_lower_price(DATA, DATA2)), '10724ea76803')

    def test_merge_higher_quantity(self):
        self.assertEqual(digest(m.merge_higher_quantity(DATA, DATA2)), '75cdedd03ce7')

    def test_merge_lower_quantity(self):
        self.assertEqual(digest(m.merge_lower_quantity(DATA, DATA2)), '341456b66ab9')

    def test_merge_longer_title(self):
        self.assertEqual(digest(m.merge_longer_title(DATA, DATA2)), '2089781db298')

    def test_merge_left(self):
        self.assertEqual(digest(m.merge_left(DATA, DATA2)), 'f306914931c6')

    def test_merge_right(self):
        self.assertEqual(digest(m.merge_right(DATA, DATA2)), '0ff2073a825c')

    def test_merge_sum_quantity(self):
        self.assertEqual(digest(m.merge_sum_quantity(DATA, DATA2)), 'ba649cd73206')

    def test_merge_right_price(self):
        self.assertEqual(digest(m.merge_right_price(DATA, DATA2)), '6e943844948a')

    def test_merge_right_category(self):
        self.assertEqual(digest(m.merge_right_category(DATA, DATA2)), 'f306914931c6')

    def test_changed_title(self):
        self.assertEqual(digest(m.changed_title(DATA, DATA2)), '58b2617c3517')

    def test_changed_quantity(self):
        self.assertEqual(digest(m.changed_quantity(DATA, DATA2)), '8fcdae8f5bdd')

    def test_changed_unit_price(self):
        self.assertEqual(digest(m.changed_unit_price(DATA, DATA2)), 'ed474fa8e8fd')

    def test_changed_category(self):
        self.assertEqual(digest(m.changed_category(DATA, DATA2)), 'd75171398898')

    def test_pairs_by_category(self):
        self.assertEqual(digest(m.pairs_by_category(DATA, DATA2)), 'c87282fd0097')

    def test_pairs_by_unit_price(self):
        self.assertEqual(digest(m.pairs_by_unit_price(DATA, DATA2)), 'ec4eaf54bee2')

    def test_pairs_by_quantity(self):
        self.assertEqual(digest(m.pairs_by_quantity(DATA, DATA2)), 'f9f30d228c72')

    def test_keep_tools_from_right(self):
        self.assertEqual(digest(m.keep_tools_from_right(DATA, DATA2)), '3faec9c20aba')

    def test_keep_toys_from_right(self):
        self.assertEqual(digest(m.keep_toys_from_right(DATA, DATA2)), '825c6a3fb61d')

    def test_keep_food_from_right(self):
        self.assertEqual(digest(m.keep_food_from_right(DATA, DATA2)), 'af20124ce873')

    def test_keep_books_from_right(self):
        self.assertEqual(digest(m.keep_books_from_right(DATA, DATA2)), 'a613653e1a6f')

    def test_keep_garden_from_right(self):
        self.assertEqual(digest(m.keep_garden_from_right(DATA, DATA2)), 'b2c84e115e7d')

    def test_keep_paint_from_right(self):
        self.assertEqual(digest(m.keep_paint_from_right(DATA, DATA2)), '825c6a3fb61d')

    def test_keep_pets_from_right(self):
        self.assertEqual(digest(m.keep_pets_from_right(DATA, DATA2)), 'ade594f5ed58')

    def test_keep_sport_from_right(self):
        self.assertEqual(digest(m.keep_sport_from_right(DATA, DATA2)), '825c6a3fb61d')

    def test_update_title(self):
        self.assertEqual(digest(m.update_title(DATA, DATA2)), 'ffa9a8317f81')

    def test_update_quantity(self):
        self.assertEqual(digest(m.update_quantity(DATA, DATA2)), 'ef24adc936f4')

    def test_update_price(self):
        self.assertEqual(digest(m.update_price(DATA, DATA2)), '00c0a927af38')

    def test_update_category(self):
        self.assertEqual(digest(m.update_category(DATA, DATA2)), '825c6a3fb61d')


if __name__ == '__main__':
    unittest.main()
