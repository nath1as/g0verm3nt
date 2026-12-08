import unittest
import export as m
from fixtures import DATA, DATA2, SELL_SKU, digest


class Test_export(unittest.TestCase):
    def test_csv_all(self):
        self.assertEqual(digest(m.csv_all(DATA)), 'c3c945a32fa2')

    def test_by_sku_dict(self):
        self.assertEqual(digest(m.by_sku_dict(DATA)), '72b90a94479d')

    def test_dicts_sku_qty(self):
        self.assertEqual(digest(m.dicts_sku_qty(DATA)), '53e5eebb0314')

    def test_dicts_sku_price(self):
        self.assertEqual(digest(m.dicts_sku_price(DATA)), '990cf3e0dde3')

    def test_dicts_title_cat(self):
        self.assertEqual(digest(m.dicts_title_cat(DATA)), 'd319edcefdfa')

    def test_dicts_all(self):
        self.assertEqual(digest(m.dicts_all(DATA)), 'bf2ce8f847af')

    def test_dicts_value(self):
        self.assertEqual(digest(m.dicts_value(DATA)), 'ae1c0bf2d19d')

    def test_dicts_stock(self):
        self.assertEqual(digest(m.dicts_stock(DATA)), '04bd06065604')

    def test_dicts_label(self):
        self.assertEqual(digest(m.dicts_label(DATA)), '58758ed47494')

    def test_dicts_money(self):
        self.assertEqual(digest(m.dicts_money(DATA)), 'cdaf3c503a5e')

    def test_text_plain(self):
        self.assertEqual(digest(m.text_plain(DATA)), '5acd69ed7360')

    def test_text_qty(self):
        self.assertEqual(digest(m.text_qty(DATA)), '19ca9045836a')

    def test_text_price(self):
        self.assertEqual(digest(m.text_price(DATA)), '7a68defeaedb')

    def test_text_cat(self):
        self.assertEqual(digest(m.text_cat(DATA)), '72b164213a79')

    def test_text_upper(self):
        self.assertEqual(digest(m.text_upper(DATA)), 'daeb620dacf6')

    def test_text_code(self):
        self.assertEqual(digest(m.text_code(DATA)), '744f481cfd53')

    def test_text_ratio(self):
        self.assertEqual(digest(m.text_ratio(DATA)), '336e905d651d')

    def test_column_sku(self):
        self.assertEqual(digest(m.column_sku(DATA)), '241f26f2af64')

    def test_column_title(self):
        self.assertEqual(digest(m.column_title(DATA)), 'ac4335998fd6')

    def test_column_quantity(self):
        self.assertEqual(digest(m.column_quantity(DATA)), 'a646bc31ba02')

    def test_column_unit_price(self):
        self.assertEqual(digest(m.column_unit_price(DATA)), '79e5662117b2')

    def test_column_category(self):
        self.assertEqual(digest(m.column_category(DATA)), 'b652db6cfabe')

    def test_markdown_2(self):
        self.assertEqual(digest(m.markdown_2(DATA)), 'd8bcd243c48b')

    def test_markdown_5(self):
        self.assertEqual(digest(m.markdown_5(DATA)), '095c09fca7bf')

    def test_markdown_8(self):
        self.assertEqual(digest(m.markdown_8(DATA)), '9378d9aa86df')

    def test_markdown_12(self):
        self.assertEqual(digest(m.markdown_12(DATA)), '6943f73370a6')

    def test_dicts_cat_tools(self):
        self.assertEqual(digest(m.dicts_cat_tools(DATA)), 'f671c0769a4a')

    def test_dicts_cat_toys(self):
        self.assertEqual(digest(m.dicts_cat_toys(DATA)), '48f25ef8c719')

    def test_dicts_cat_food(self):
        self.assertEqual(digest(m.dicts_cat_food(DATA)), '430a36b2990e')

    def test_dicts_cat_books(self):
        self.assertEqual(digest(m.dicts_cat_books(DATA)), '371a80b3992c')

    def test_dicts_cat_garden(self):
        self.assertEqual(digest(m.dicts_cat_garden(DATA)), 'a4c0039542b5')

    def test_dicts_cat_paint(self):
        self.assertEqual(digest(m.dicts_cat_paint(DATA)), '36b0c0226e80')

    def test_dicts_cat_pets(self):
        self.assertEqual(digest(m.dicts_cat_pets(DATA)), '5ce63eb3d276')

    def test_dicts_cat_sport(self):
        self.assertEqual(digest(m.dicts_cat_sport(DATA)), '230c55b652cf')

    def test_json_title(self):
        self.assertEqual(digest(m.json_title(DATA)), 'c6bde0393981')

    def test_json_quantity(self):
        self.assertEqual(digest(m.json_quantity(DATA)), '29d4ce171ea4')

    def test_json_unit_price(self):
        self.assertEqual(digest(m.json_unit_price(DATA)), '196fab11fb11')

    def test_json_category(self):
        self.assertEqual(digest(m.json_category(DATA)), '2c864a5c48dc')


if __name__ == '__main__':
    unittest.main()
