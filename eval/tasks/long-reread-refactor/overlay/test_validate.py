import unittest
import validate as m
from fixtures import DATA, DATA2, SELL_SKU, digest


class Test_validate(unittest.TestCase):
    def test_duplicate_skus(self):
        self.assertEqual(digest(m.duplicate_skus(DATA)), '89ab709a3071')

    def test_all_problems(self):
        self.assertEqual(digest(m.all_problems(DATA)), '17be5f2fc43a')

    def test_check_negative_stock(self):
        self.assertEqual(digest(m.check_negative_stock(DATA)), '1b5822bd99bd')

    def test_check_zero_price(self):
        self.assertEqual(digest(m.check_zero_price(DATA)), '6af15ae890b8')

    def test_check_empty_title(self):
        self.assertEqual(digest(m.check_empty_title(DATA)), '8a61824c2f28')

    def test_check_long_title(self):
        self.assertEqual(digest(m.check_long_title(DATA)), 'e3a1544d17c8')

    def test_check_short_sku(self):
        self.assertEqual(digest(m.check_short_sku(DATA)), 'd75171398898')

    def test_check_sku_case(self):
        self.assertEqual(digest(m.check_sku_case(DATA)), 'd75171398898')

    def test_check_unknown_category(self):
        self.assertEqual(digest(m.check_unknown_category(DATA)), 'd75171398898')

    def test_check_expensive(self):
        self.assertEqual(digest(m.check_expensive(DATA)), '4c8391a2242f')

    def test_check_overstock(self):
        self.assertEqual(digest(m.check_overstock(DATA)), '9ae3e192894d')

    def test_check_value_cap(self):
        self.assertEqual(digest(m.check_value_cap(DATA)), 'cb90e80fe969')

    def test_check_title_digits(self):
        self.assertEqual(digest(m.check_title_digits(DATA)), 'd75171398898')

    def test_check_sku_prefix(self):
        self.assertEqual(digest(m.check_sku_prefix(DATA)), 'd75171398898')

    def test_check_odd_price(self):
        self.assertEqual(digest(m.check_odd_price(DATA)), 'a3b59059e068')

    def test_check_thin_stock(self):
        self.assertEqual(digest(m.check_thin_stock(DATA)), '2edcbeca0fd6')

    def test_check_pair_share_title(self):
        self.assertEqual(digest(m.check_pair_share_title(DATA)), 'd75171398898')

    def test_check_pair_share_category(self):
        self.assertEqual(digest(m.check_pair_share_category(DATA)), 'da3932b8d31e')

    def test_check_pair_price_drops(self):
        self.assertEqual(digest(m.check_pair_price_drops(DATA)), '602cfa86d70f')

    def test_check_pair_sku_unordered(self):
        self.assertEqual(digest(m.check_pair_sku_unordered(DATA)), '0b38b664f1bf')

    def test_check_pair_same_value(self):
        self.assertEqual(digest(m.check_pair_same_value(DATA)), 'd75171398898')

    def test_check_low_stock_in_tools(self):
        self.assertEqual(digest(m.check_low_stock_in_tools(DATA)), 'fcef7c2d2b7f')

    def test_check_cheap_in_tools(self):
        self.assertEqual(digest(m.check_cheap_in_tools(DATA)), 'd75171398898')

    def test_check_low_stock_in_toys(self):
        self.assertEqual(digest(m.check_low_stock_in_toys(DATA)), '4e402145e5bf')

    def test_check_cheap_in_toys(self):
        self.assertEqual(digest(m.check_cheap_in_toys(DATA)), '46fe37ed01aa')

    def test_check_low_stock_in_food(self):
        self.assertEqual(digest(m.check_low_stock_in_food(DATA)), '2ff092ec55a8')

    def test_check_cheap_in_food(self):
        self.assertEqual(digest(m.check_cheap_in_food(DATA)), 'd75171398898')

    def test_check_low_stock_in_books(self):
        self.assertEqual(digest(m.check_low_stock_in_books(DATA)), '25ea72ebbc36')

    def test_check_cheap_in_books(self):
        self.assertEqual(digest(m.check_cheap_in_books(DATA)), 'd75171398898')

    def test_check_low_stock_in_garden(self):
        self.assertEqual(digest(m.check_low_stock_in_garden(DATA)), 'a7539144175d')

    def test_check_cheap_in_garden(self):
        self.assertEqual(digest(m.check_cheap_in_garden(DATA)), '0cbcd9006f53')

    def test_check_low_stock_in_paint(self):
        self.assertEqual(digest(m.check_low_stock_in_paint(DATA)), 'd75171398898')

    def test_check_cheap_in_paint(self):
        self.assertEqual(digest(m.check_cheap_in_paint(DATA)), 'ca88fa415022')


if __name__ == '__main__':
    unittest.main()
