import unittest
import queries as m
from fixtures import DATA, DATA2, SELL_SKU, digest


class Test_queries(unittest.TestCase):
    def test_sorted_default(self):
        self.assertEqual(digest(m.sorted_default(DATA)), '66e2a5bacfd6')

    def test_distinct(self):
        self.assertEqual(digest(m.distinct(DATA + DATA[:3])), '66e2a5bacfd6')

    def test_in_tools(self):
        self.assertEqual(digest(m.in_tools(DATA)), 'fca1e9b4a1e2')

    def test_in_toys(self):
        self.assertEqual(digest(m.in_toys(DATA)), '9074c84ebc6c')

    def test_in_food(self):
        self.assertEqual(digest(m.in_food(DATA)), '41f790e49a94')

    def test_in_books(self):
        self.assertEqual(digest(m.in_books(DATA)), '0fed3f41a4b4')

    def test_in_garden(self):
        self.assertEqual(digest(m.in_garden(DATA)), '9f167b31bd8a')

    def test_in_paint(self):
        self.assertEqual(digest(m.in_paint(DATA)), '067ed7c395dc')

    def test_in_pets(self):
        self.assertEqual(digest(m.in_pets(DATA)), '6740533e70d9')

    def test_in_sport(self):
        self.assertEqual(digest(m.in_sport(DATA)), 'e8caaf6752a0')

    def test_priced_0_100(self):
        self.assertEqual(digest(m.priced_0_100(DATA)), '48d8e69faed7')

    def test_priced_100_500(self):
        self.assertEqual(digest(m.priced_100_500(DATA)), 'ec02c253c5a6')

    def test_priced_500_1000(self):
        self.assertEqual(digest(m.priced_500_1000(DATA)), 'edac3219795a')

    def test_priced_1000_2000(self):
        self.assertEqual(digest(m.priced_1000_2000(DATA)), 'd75171398898')

    def test_priced_2000_4000(self):
        self.assertEqual(digest(m.priced_2000_4000(DATA)), '8b5b6b4ff0be')

    def test_priced_4000_6000(self):
        self.assertEqual(digest(m.priced_4000_6000(DATA)), '546cbf7f3747')

    def test_priced_6000_8000(self):
        self.assertEqual(digest(m.priced_6000_8000(DATA)), 'd75171398898')

    def test_priced_8000_10000(self):
        self.assertEqual(digest(m.priced_8000_10000(DATA)), 'b86af3e0b924')

    def test_below_1(self):
        self.assertEqual(digest(m.below_1(DATA)), 'efc62bcddcac')

    def test_below_5(self):
        self.assertEqual(digest(m.below_5(DATA)), 'df94a59d0c0a')

    def test_below_10(self):
        self.assertEqual(digest(m.below_10(DATA)), 'df94a59d0c0a')

    def test_below_20(self):
        self.assertEqual(digest(m.below_20(DATA)), 'df94a59d0c0a')

    def test_below_40(self):
        self.assertEqual(digest(m.below_40(DATA)), '667df33f7279')

    def test_below_80(self):
        self.assertEqual(digest(m.below_80(DATA)), 'f9622b9db2c9')

    def test_sorted_by_title(self):
        self.assertEqual(digest(m.sorted_by_title(DATA)), '27f0a8d7558b')

    def test_sorted_by_quantity(self):
        self.assertEqual(digest(m.sorted_by_quantity(DATA)), 'f9622b9db2c9')

    def test_sorted_by_price(self):
        self.assertEqual(digest(m.sorted_by_price(DATA)), '93e80212c0bc')

    def test_sorted_by_category(self):
        self.assertEqual(digest(m.sorted_by_category(DATA)), '66e2a5bacfd6')

    def test_sorted_by_value(self):
        self.assertEqual(digest(m.sorted_by_value(DATA)), '557695594ef9')

    def test_top_1_by_value(self):
        self.assertEqual(digest(m.top_1_by_value(DATA)), 'b86af3e0b924')

    def test_top_3_by_value(self):
        self.assertEqual(digest(m.top_3_by_value(DATA)), '11ee23e7c406')

    def test_top_5_by_value(self):
        self.assertEqual(digest(m.top_5_by_value(DATA)), 'c63eae389217')

    def test_top_8_by_value(self):
        self.assertEqual(digest(m.top_8_by_value(DATA)), '7f6fb92d3391')

    def test_count_by_category(self):
        self.assertEqual(digest(m.count_by_category(DATA)), '5362776e605d')

    def test_count_by_sku_prefix(self):
        self.assertEqual(digest(m.count_by_sku_prefix(DATA)), 'd745bd33b630')

    def test_count_by_initial(self):
        self.assertEqual(digest(m.count_by_initial(DATA)), '69836179efbd')

    def test_titled_red(self):
        self.assertEqual(digest(m.titled_red(DATA)), '523410a020f7')

    def test_titled_big(self):
        self.assertEqual(digest(m.titled_big(DATA)), '84d357451bff')

    def test_titled_pro(self):
        self.assertEqual(digest(m.titled_pro(DATA)), '00f0f90b9029')

    def test_titled_mini(self):
        self.assertEqual(digest(m.titled_mini(DATA)), '424336b762fb')

    def test_titled_set(self):
        self.assertEqual(digest(m.titled_set(DATA)), 'b86af3e0b924')

    def test_titled_kit(self):
        self.assertEqual(digest(m.titled_kit(DATA)), '3398dcf52883')

    def test_cheapest_tools(self):
        self.assertEqual(digest(m.cheapest_tools(DATA)), 'ac6892042faf')

    def test_cheapest_toys(self):
        self.assertEqual(digest(m.cheapest_toys(DATA)), 'fc32032effef')

    def test_cheapest_food(self):
        self.assertEqual(digest(m.cheapest_food(DATA)), '8249d81fb12b')

    def test_cheapest_books(self):
        self.assertEqual(digest(m.cheapest_books(DATA)), 'f70ff7dd8af0')

    def test_cheapest_garden(self):
        self.assertEqual(digest(m.cheapest_garden(DATA)), 'e40d0a8a1af0')

    def test_cheapest_paint(self):
        self.assertEqual(digest(m.cheapest_paint(DATA)), '073ece6676a4')

    def test_cheapest_pets(self):
        self.assertEqual(digest(m.cheapest_pets(DATA)), '296c10557b30')

    def test_cheapest_sport(self):
        self.assertEqual(digest(m.cheapest_sport(DATA)), 'a0f3ed0320fb')

    def test_not_in_tools(self):
        self.assertEqual(digest(m.not_in_tools(DATA)), '0c47687ef843')

    def test_not_in_toys(self):
        self.assertEqual(digest(m.not_in_toys(DATA)), '99019a9500b9')

    def test_not_in_food(self):
        self.assertEqual(digest(m.not_in_food(DATA)), '845097900afd')

    def test_not_in_books(self):
        self.assertEqual(digest(m.not_in_books(DATA)), 'e55d6eda9395')

    def test_not_in_garden(self):
        self.assertEqual(digest(m.not_in_garden(DATA)), '64b92eefcdcc')

    def test_not_in_paint(self):
        self.assertEqual(digest(m.not_in_paint(DATA)), '73c0ec4a9985')

    def test_not_in_pets(self):
        self.assertEqual(digest(m.not_in_pets(DATA)), '36363fd8bb40')

    def test_not_in_sport(self):
        self.assertEqual(digest(m.not_in_sport(DATA)), 'da5b51737495')

    def test_stocked_0_0(self):
        self.assertEqual(digest(m.stocked_0_0(DATA)), '41f790e49a94')

    def test_stocked_1_5(self):
        self.assertEqual(digest(m.stocked_1_5(DATA)), '73a99a9a38d5')

    def test_stocked_6_10(self):
        self.assertEqual(digest(m.stocked_6_10(DATA)), 'd75171398898')

    def test_stocked_11_20(self):
        self.assertEqual(digest(m.stocked_11_20(DATA)), 'd75171398898')

    def test_stocked_21_30(self):
        self.assertEqual(digest(m.stocked_21_30(DATA)), 'e8caaf6752a0')

    def test_stocked_31_45(self):
        self.assertEqual(digest(m.stocked_31_45(DATA)), 'f0b9a7cbf405')

    def test_stocked_46_60(self):
        self.assertEqual(digest(m.stocked_46_60(DATA)), 'f587c2ac73a6')

    def test_stocked_0_60(self):
        self.assertEqual(digest(m.stocked_0_60(DATA)), 'd0318ca4e6e5')

    def test_first_1_of_each_category(self):
        self.assertEqual(digest(m.first_1_of_each_category(DATA)), '9f8c985a0870')

    def test_first_2_of_each_category(self):
        self.assertEqual(digest(m.first_2_of_each_category(DATA)), '924910a0b4e2')

    def test_first_3_of_each_category(self):
        self.assertEqual(digest(m.first_3_of_each_category(DATA)), '5d8436412804')

    def test_sku_starting_TO(self):
        self.assertEqual(digest(m.sku_starting_TO(DATA)), 'bf58ba74688b')

    def test_sku_starting_TO(self):
        self.assertEqual(digest(m.sku_starting_TO(DATA)), 'bf58ba74688b')

    def test_sku_starting_FO(self):
        self.assertEqual(digest(m.sku_starting_FO(DATA)), '41f790e49a94')

    def test_sku_starting_BO(self):
        self.assertEqual(digest(m.sku_starting_BO(DATA)), '0fed3f41a4b4')

    def test_sku_starting_GA(self):
        self.assertEqual(digest(m.sku_starting_GA(DATA)), '9f167b31bd8a')

    def test_sku_starting_PA(self):
        self.assertEqual(digest(m.sku_starting_PA(DATA)), '067ed7c395dc')

    def test_sku_starting_PE(self):
        self.assertEqual(digest(m.sku_starting_PE(DATA)), '6740533e70d9')

    def test_sku_starting_SP(self):
        self.assertEqual(digest(m.sku_starting_SP(DATA)), 'e8caaf6752a0')

    def test_most_valuable_in_tools(self):
        self.assertEqual(digest(m.most_valuable_in_tools(DATA)), '635672e6340f')

    def test_most_valuable_in_toys(self):
        self.assertEqual(digest(m.most_valuable_in_toys(DATA)), '55666608e0a1')

    def test_most_valuable_in_food(self):
        self.assertEqual(digest(m.most_valuable_in_food(DATA)), '8249d81fb12b')

    def test_most_valuable_in_books(self):
        self.assertEqual(digest(m.most_valuable_in_books(DATA)), 'f70ff7dd8af0')

    def test_most_valuable_in_garden(self):
        self.assertEqual(digest(m.most_valuable_in_garden(DATA)), 'e8728d5cc209')

    def test_most_valuable_in_paint(self):
        self.assertEqual(digest(m.most_valuable_in_paint(DATA)), 'a246940da50e')

    def test_most_valuable_in_pets(self):
        self.assertEqual(digest(m.most_valuable_in_pets(DATA)), '296c10557b30')

    def test_most_valuable_in_sport(self):
        self.assertEqual(digest(m.most_valuable_in_sport(DATA)), 'a0f3ed0320fb')


if __name__ == '__main__':
    unittest.main()
