import unittest
import reports as m
from fixtures import DATA, DATA2, SELL_SKU, digest


class Test_reports(unittest.TestCase):
    def test_grand_total(self):
        self.assertEqual(digest(m.grand_total(DATA)), '0b2fa4a4ec73')

    def test_report_title(self):
        self.assertEqual(digest(m.report_title(DATA)), 'ee159a7665fd')

    def test_line_short(self):
        self.assertEqual(digest(m.line_short(DATA[2])), '8e411cd1cd20')

    def test_line_price(self):
        self.assertEqual(digest(m.line_price(DATA[2])), '0540c4ebb3f1')

    def test_line_full(self):
        self.assertEqual(digest(m.line_full(DATA[2])), '4e0840887643')

    def test_line_value(self):
        self.assertEqual(digest(m.line_value(DATA[2])), '8d2d4ef35914')

    def test_line_cat(self):
        self.assertEqual(digest(m.line_cat(DATA[2])), 'deff9a1e115f')

    def test_line_csvish(self):
        self.assertEqual(digest(m.line_csvish(DATA[2])), '1914e6669170')

    def test_line_stock(self):
        self.assertEqual(digest(m.line_stock(DATA[2])), '950a01151dfe')

    def test_line_tag(self):
        self.assertEqual(digest(m.line_tag(DATA[2])), '9812aae4c8b6')

    def test_section_tools(self):
        self.assertEqual(digest(m.section_tools(DATA)), 'c8e1d02b00db')

    def test_section_toys(self):
        self.assertEqual(digest(m.section_toys(DATA)), '16c3259db40a')

    def test_section_food(self):
        self.assertEqual(digest(m.section_food(DATA)), '9d63ce16ab97')

    def test_section_books(self):
        self.assertEqual(digest(m.section_books(DATA)), '737eac1b06b8')

    def test_section_garden(self):
        self.assertEqual(digest(m.section_garden(DATA)), 'a0fc62a76617')

    def test_section_paint(self):
        self.assertEqual(digest(m.section_paint(DATA)), 'c4636b1ee1ed')

    def test_section_pets(self):
        self.assertEqual(digest(m.section_pets(DATA)), 'ce109cb18ed5')

    def test_section_sport(self):
        self.assertEqual(digest(m.section_sport(DATA)), 'e8b3ce53b662')

    def test_width_of_sku(self):
        self.assertEqual(digest(m.width_of_sku(DATA)), '1679091c5a88')

    def test_width_of_title(self):
        self.assertEqual(digest(m.width_of_title(DATA)), '6ea9ab1baa0e')

    def test_width_of_quantity(self):
        self.assertEqual(digest(m.width_of_quantity(DATA)), 'c81e728d9d4c')

    def test_width_of_unit_price(self):
        self.assertEqual(digest(m.width_of_unit_price(DATA)), 'a87ff679a2f3')

    def test_width_of_category(self):
        self.assertEqual(digest(m.width_of_category(DATA)), '1679091c5a88')

    def test_histogram_100(self):
        self.assertEqual(digest(m.histogram_100(DATA)), '0ebb767e29f8')

    def test_histogram_250(self):
        self.assertEqual(digest(m.histogram_250(DATA)), '7580467b5544')

    def test_histogram_500(self):
        self.assertEqual(digest(m.histogram_500(DATA)), 'b000cc87afdf')

    def test_histogram_1000(self):
        self.assertEqual(digest(m.histogram_1000(DATA)), '5b22b92c38ab')

    def test_histogram_2000(self):
        self.assertEqual(digest(m.histogram_2000(DATA)), 'a808fcf97348')

    def test_report_short(self):
        self.assertEqual(digest(m.report_short(DATA)), '56daad7be9cb')

    def test_report_price(self):
        self.assertEqual(digest(m.report_price(DATA)), 'fa5570e4c9f8')

    def test_report_full(self):
        self.assertEqual(digest(m.report_full(DATA)), '9bd1d04d58d7')

    def test_report_value(self):
        self.assertEqual(digest(m.report_value(DATA)), '9a7493a4fa9b')

    def test_ranking_quantity(self):
        self.assertEqual(digest(m.ranking_quantity(DATA)), '956ee0df86dc')

    def test_ranking_unit_price(self):
        self.assertEqual(digest(m.ranking_unit_price(DATA)), 'c187814d2472')

    def test_share_of_tools(self):
        self.assertEqual(digest(m.share_of_tools(DATA)), '125dcaf4533b')

    def test_share_of_toys(self):
        self.assertEqual(digest(m.share_of_toys(DATA)), '36801ad46a25')

    def test_share_of_food(self):
        self.assertEqual(digest(m.share_of_food(DATA)), '30565a8911a6')

    def test_share_of_books(self):
        self.assertEqual(digest(m.share_of_books(DATA)), '4341447b6ad7')

    def test_share_of_garden(self):
        self.assertEqual(digest(m.share_of_garden(DATA)), 'e85b79abfd76')

    def test_share_of_paint(self):
        self.assertEqual(digest(m.share_of_paint(DATA)), 'dc937fcef05a')

    def test_share_of_pets(self):
        self.assertEqual(digest(m.share_of_pets(DATA)), 'cb5ae17636e9')

    def test_share_of_sport(self):
        self.assertEqual(digest(m.share_of_sport(DATA)), 'cb5ae17636e9')

    def test_table_sku_title(self):
        self.assertEqual(digest(m.table_sku_title(DATA)), '3c7173112c4e')

    def test_table_sku_qty_price(self):
        self.assertEqual(digest(m.table_sku_qty_price(DATA)), 'be16e89b79c2')

    def test_table_cat_sku(self):
        self.assertEqual(digest(m.table_cat_sku(DATA)), 'f8dd77e0aedb')

    def test_table_title_value(self):
        self.assertEqual(digest(m.table_title_value(DATA)), 'c1dd33a70277')

    def test_table_everything(self):
        self.assertEqual(digest(m.table_everything(DATA)), '475832c5d2fe')

    def test_table_qty_cat(self):
        self.assertEqual(digest(m.table_qty_cat(DATA)), '38ed9b8a6877')


if __name__ == '__main__':
    unittest.main()
