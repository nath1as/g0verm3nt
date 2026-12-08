import unittest
import m12_export as m
from core import Settings

class Test_m12_export(unittest.TestCase):
    def test_config_0(self):
        S = Settings(name='acme', currency='EUR', precision=2, separator=' ', limit=3, prefix='~', strict=False, tags=('a', 'b'))
        self.assertEqual(m.export_rows(S, [('pen', 1.5, 1), ('book', 12.0, 2), ('lamp', 30.0, 1), ('cup', 3.0, 1)]), ['~pen    ,~1.50 EUR', '~book   ,~12.00 EUR', '~lamp   ,~30.00 EUR'])
        self.assertEqual(m.export_cart(S, [('pen', 1.5, 4), ('lamp', 30.0, 2)]), '~pen      ~6.00 EUR\n~lamp     ~60.00 EUR')
        self.assertEqual(m.export_header(S), 'acme;EUR;a,b,export')

    def test_config_1(self):
        S = Settings(name='globex', currency='USD', precision=0, separator=',', limit=100, prefix='', strict=True, tags=())
        self.assertEqual(m.export_rows(S, [('pen', 1.5, 1), ('book', 12.0, 2), ('lamp', 30.0, 1), ('cup', 3.0, 1)]), ['pen     ,2 USD', 'book    ,12 USD', 'lamp    ,30 USD', 'cup     ,3 USD'])
        self.assertEqual(m.export_cart(S, [('pen', 1.5, 4), ('lamp', 30.0, 2)]), 'pen       6 USD\nlamp      60 USD')
        self.assertEqual(m.export_header(S), 'globex;USD;export')

if __name__ == '__main__':
    unittest.main()
