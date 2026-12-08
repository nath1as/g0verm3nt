import unittest
import m12_export as m
import legacy

class Test_m12_export(unittest.TestCase):
    def test_config_0(self):
        S = legacy.make_cfg('acme', 'EUR', 2, ' ', 3, '~', False, ('a', 'b'))
        self.assertEqual(m.export_rows(S, [('pen', 1.5, 1), ('book', 12.0, 2), ('lamp', 30.0, 1), ('cup', 3.0, 1)]), ['~pen    ,~1.50 EUR', '~book   ,~12.00 EUR', '~lamp   ,~30.00 EUR'])
        self.assertEqual(m.export_cart(S, [('pen', 1.5, 4), ('lamp', 30.0, 2)]), '~pen      ~6.00 EUR\n~lamp     ~60.00 EUR')
        self.assertEqual(m.export_header(S), 'acme;EUR;a,b,export')

    def test_config_1(self):
        S = legacy.make_cfg('globex', 'USD', 0, ',', 100, '', True, ())
        self.assertEqual(m.export_rows(S, [('pen', 1.5, 1), ('book', 12.0, 2), ('lamp', 30.0, 1), ('cup', 3.0, 1)]), ['pen     ,2 USD', 'book    ,12 USD', 'lamp    ,30 USD', 'cup     ,3 USD'])
        self.assertEqual(m.export_cart(S, [('pen', 1.5, 4), ('lamp', 30.0, 2)]), 'pen       6 USD\nlamp      60 USD')
        self.assertEqual(m.export_header(S), 'globex;USD;export')

if __name__ == '__main__':
    unittest.main()
