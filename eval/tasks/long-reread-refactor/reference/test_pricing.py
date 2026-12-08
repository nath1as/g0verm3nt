import unittest
import pricing as m
from fixtures import DATA, DATA2, SELL_SKU, digest


class Test_pricing(unittest.TestCase):
    def test_price_stats(self):
        self.assertEqual(digest(m.price_stats(DATA)), 'a0970dc54a8c')

    def test_price_stats(self):
        self.assertEqual(digest(m.price_stats([])), 'a95cb108583d')

    def test_discount_5(self):
        self.assertEqual(digest(m.discount_5(DATA)), '074f6122e3cc')

    def test_discount_10(self):
        self.assertEqual(digest(m.discount_10(DATA)), 'f30a576a6a2a')

    def test_discount_15(self):
        self.assertEqual(digest(m.discount_15(DATA)), '6a49eb28b74e')

    def test_discount_20(self):
        self.assertEqual(digest(m.discount_20(DATA)), 'e351c8aff83e')

    def test_discount_25(self):
        self.assertEqual(digest(m.discount_25(DATA)), '2eccc228f1e2')

    def test_discount_30(self):
        self.assertEqual(digest(m.discount_30(DATA)), '7fb3cdf0dee4')

    def test_discount_40(self):
        self.assertEqual(digest(m.discount_40(DATA)), '2ec195c19765')

    def test_discount_50(self):
        self.assertEqual(digest(m.discount_50(DATA)), '384aa05e9246')

    def test_markup_tools(self):
        self.assertEqual(digest(m.markup_tools(DATA, 15)), 'd40f7a7efceb')

    def test_markup_toys(self):
        self.assertEqual(digest(m.markup_toys(DATA, 15)), '1d56c7ae52cb')

    def test_markup_food(self):
        self.assertEqual(digest(m.markup_food(DATA, 15)), '11191d395ee8')

    def test_markup_books(self):
        self.assertEqual(digest(m.markup_books(DATA, 15)), '7fcd39a9aa10')

    def test_markup_garden(self):
        self.assertEqual(digest(m.markup_garden(DATA, 15)), '018e73b32cdc')

    def test_markup_paint(self):
        self.assertEqual(digest(m.markup_paint(DATA, 15)), '76b309101161')

    def test_markup_pets(self):
        self.assertEqual(digest(m.markup_pets(DATA, 15)), '73df962ca214')

    def test_markup_sport(self):
        self.assertEqual(digest(m.markup_sport(DATA, 15)), '2666b0336d7b')

    def test_round_to_5(self):
        self.assertEqual(digest(m.round_to_5(DATA)), 'ddf829ba8e9f')

    def test_round_to_10(self):
        self.assertEqual(digest(m.round_to_10(DATA)), '6f33c396ad62')

    def test_round_to_25(self):
        self.assertEqual(digest(m.round_to_25(DATA)), 'b84a8ec27019')

    def test_round_to_50(self):
        self.assertEqual(digest(m.round_to_50(DATA)), '96deb21a9fb3')

    def test_round_to_100(self):
        self.assertEqual(digest(m.round_to_100(DATA)), 'e6c003ac546e')

    def test_value_of_tools(self):
        self.assertEqual(digest(m.value_of_tools(DATA)), '1f9eb4fe9e20')

    def test_value_of_toys(self):
        self.assertEqual(digest(m.value_of_toys(DATA)), '2c6117717dd3')

    def test_value_of_food(self):
        self.assertEqual(digest(m.value_of_food(DATA)), 'cfcd208495d5')

    def test_value_of_books(self):
        self.assertEqual(digest(m.value_of_books(DATA)), '295029833128')

    def test_value_of_garden(self):
        self.assertEqual(digest(m.value_of_garden(DATA)), '43e04dd08bb1')

    def test_value_of_paint(self):
        self.assertEqual(digest(m.value_of_paint(DATA)), '6d74dee6d0b6')

    def test_value_of_pets(self):
        self.assertEqual(digest(m.value_of_pets(DATA)), 'b706835de79a')

    def test_value_of_sport(self):
        self.assertEqual(digest(m.value_of_sport(DATA)), '81e5f81db77c')

    def test_floor_50(self):
        self.assertEqual(digest(m.floor_50(DATA)), 'd8f99cb1f0ae')

    def test_floor_100(self):
        self.assertEqual(digest(m.floor_100(DATA)), 'a2f247311e78')

    def test_floor_250(self):
        self.assertEqual(digest(m.floor_250(DATA)), '84d214e4da93')

    def test_floor_500(self):
        self.assertEqual(digest(m.floor_500(DATA)), '591418896038')

    def test_floor_1000(self):
        self.assertEqual(digest(m.floor_1000(DATA)), 'f2fdfb7a9820')

    def test_floor_2500(self):
        self.assertEqual(digest(m.floor_2500(DATA)), '336f7f02d23c')

    def test_cap_500(self):
        self.assertEqual(digest(m.cap_500(DATA)), '476d24cf3645')

    def test_cap_1000(self):
        self.assertEqual(digest(m.cap_1000(DATA)), '5f6fe370000f')

    def test_cap_2000(self):
        self.assertEqual(digest(m.cap_2000(DATA)), '18dcbb820997')

    def test_cap_4000(self):
        self.assertEqual(digest(m.cap_4000(DATA)), '3e58bda26a3b')

    def test_cap_6000(self):
        self.assertEqual(digest(m.cap_6000(DATA)), 'c31dddc00fa2')

    def test_cap_8000(self):
        self.assertEqual(digest(m.cap_8000(DATA)), 'acba59e2adfc')

    def test_bulk_5(self):
        self.assertEqual(digest(m.bulk_5(DATA)), 'a189674e04cf')

    def test_bulk_10(self):
        self.assertEqual(digest(m.bulk_10(DATA)), 'a189674e04cf')

    def test_bulk_20(self):
        self.assertEqual(digest(m.bulk_20(DATA)), 'a189674e04cf')

    def test_bulk_30(self):
        self.assertEqual(digest(m.bulk_30(DATA)), '589cbe292e19')

    def test_bulk_40(self):
        self.assertEqual(digest(m.bulk_40(DATA)), '589cbe292e19')

    def test_bulk_50(self):
        self.assertEqual(digest(m.bulk_50(DATA)), 'be28d86f8f3f')


if __name__ == '__main__':
    unittest.main()
