import unittest
import stock as m
from fixtures import DATA, DATA2, SELL_SKU, digest


class Test_stock(unittest.TestCase):
    def test_total_units(self):
        self.assertEqual(digest(m.total_units(DATA)), '3dd48ab31d01')

    def test_sell(self):
        self.assertEqual(digest(m.sell(DATA, SELL_SKU, 1)), '6d82867942e3')

    def test_restock_tools(self):
        self.assertEqual(digest(m.restock_tools(DATA, 7)), 'c66db2760a36')

    def test_restock_toys(self):
        self.assertEqual(digest(m.restock_toys(DATA, 7)), '55c9104a575d')

    def test_restock_food(self):
        self.assertEqual(digest(m.restock_food(DATA, 7)), '9bc7a480a634')

    def test_restock_books(self):
        self.assertEqual(digest(m.restock_books(DATA, 7)), 'ca8111eed37c')

    def test_restock_garden(self):
        self.assertEqual(digest(m.restock_garden(DATA, 7)), '5053cf550b33')

    def test_restock_paint(self):
        self.assertEqual(digest(m.restock_paint(DATA, 7)), '043f6b55d959')

    def test_restock_pets(self):
        self.assertEqual(digest(m.restock_pets(DATA, 7)), 'ef6d6e3913e5')

    def test_restock_sport(self):
        self.assertEqual(digest(m.restock_sport(DATA, 7)), '4a13ede03f14')

    def test_drain_tools(self):
        self.assertEqual(digest(m.drain_tools(DATA)), '6e1497e15390')

    def test_drain_toys(self):
        self.assertEqual(digest(m.drain_toys(DATA)), 'cb54377f35fc')

    def test_drain_food(self):
        self.assertEqual(digest(m.drain_food(DATA)), '825c6a3fb61d')

    def test_drain_books(self):
        self.assertEqual(digest(m.drain_books(DATA)), '15817871b89d')

    def test_drain_garden(self):
        self.assertEqual(digest(m.drain_garden(DATA)), 'f2381a27b4ac')

    def test_drain_paint(self):
        self.assertEqual(digest(m.drain_paint(DATA)), 'e4644c443f39')

    def test_drain_pets(self):
        self.assertEqual(digest(m.drain_pets(DATA)), '114c6b269ebe')

    def test_drain_sport(self):
        self.assertEqual(digest(m.drain_sport(DATA)), '5c8a2480229a')

    def test_shortfall_5(self):
        self.assertEqual(digest(m.shortfall_5(DATA)), '001f6f753fcb')

    def test_shortfall_10(self):
        self.assertEqual(digest(m.shortfall_10(DATA)), 'a2c8110399df')

    def test_shortfall_15(self):
        self.assertEqual(digest(m.shortfall_15(DATA)), '2a0e17de79bf')

    def test_shortfall_20(self):
        self.assertEqual(digest(m.shortfall_20(DATA)), '6fd3ed3b8aab')

    def test_shortfall_30(self):
        self.assertEqual(digest(m.shortfall_30(DATA)), '1fb1a82201da')

    def test_shortfall_50(self):
        self.assertEqual(digest(m.shortfall_50(DATA)), 'b75769d98feb')

    def test_clamp_0_10(self):
        self.assertEqual(digest(m.clamp_0_10(DATA)), '3e5254a93287')

    def test_clamp_0_20(self):
        self.assertEqual(digest(m.clamp_0_20(DATA)), '4f5eb3e4315a')

    def test_clamp_5_25(self):
        self.assertEqual(digest(m.clamp_5_25(DATA)), 'a33db9ec8959')

    def test_clamp_10_30(self):
        self.assertEqual(digest(m.clamp_10_30(DATA)), '640da0c66b77')

    def test_clamp_0_50(self):
        self.assertEqual(digest(m.clamp_0_50(DATA)), '87ab1428ab36')

    def test_clamp_1_5(self):
        self.assertEqual(digest(m.clamp_1_5(DATA)), '8c3ca8e87181')

    def test_reserve_TO(self):
        self.assertEqual(digest(m.reserve_TO(DATA)), '86c7c21120e5')

    def test_reserve_TO(self):
        self.assertEqual(digest(m.reserve_TO(DATA)), '86c7c21120e5')

    def test_reserve_FO(self):
        self.assertEqual(digest(m.reserve_FO(DATA)), '825c6a3fb61d')

    def test_reserve_BO(self):
        self.assertEqual(digest(m.reserve_BO(DATA)), '349c494c7633')

    def test_reserve_GA(self):
        self.assertEqual(digest(m.reserve_GA(DATA)), 'f2367558d82b')

    def test_reserve_PA(self):
        self.assertEqual(digest(m.reserve_PA(DATA)), 'ce146a1491b5')

    def test_reserve_PE(self):
        self.assertEqual(digest(m.reserve_PE(DATA)), '114c6b269ebe')

    def test_reserve_SP(self):
        self.assertEqual(digest(m.reserve_SP(DATA)), '0000ca943dbc')

    def test_allocate_fullest_first(self):
        self.assertEqual(digest(m.allocate_fullest_first(DATA, 60)), '577a9afd83a4')

    def test_allocate_emptiest_first(self):
        self.assertEqual(digest(m.allocate_emptiest_first(DATA, 60)), '2a45a0aba7ca')

    def test_allocate_cheapest_first(self):
        self.assertEqual(digest(m.allocate_cheapest_first(DATA, 60)), 'a2c4e688b149')

    def test_allocate_by_sku(self):
        self.assertEqual(digest(m.allocate_by_sku(DATA, 60)), 'a4f7f98fdc83')


if __name__ == '__main__':
    unittest.main()
