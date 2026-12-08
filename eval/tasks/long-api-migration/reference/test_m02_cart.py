import unittest
import m02_cart as m
from core import Settings

class Test_m02_cart(unittest.TestCase):
    def test_config_0(self):
        S = Settings(name='acme', currency='EUR', precision=2, separator=' ', limit=3, prefix='~', strict=False, tags=('a', 'b'))
        self.assertEqual(m.cart_lines(S, [('pen', 1.5, 4), ('book', 12.0, 1), ('lamp', 30.0, 2), ('cup', 3.0, 3)]), ['~pen      ~6.00 EUR', '~book     ~12.00 EUR', '~lamp     ~60.00 EUR'])
        self.assertEqual(m.cart_total(S, [('pen', 1.5, 4), ('book', 12.0, 1)]), '~18.00 EUR')
        self.assertEqual(m.cart_is_small(S, [1, 2, 3]), True)
        self.assertEqual(m.cart_is_small(S, list(range(200))), False)

    def test_config_1(self):
        S = Settings(name='globex', currency='USD', precision=0, separator=',', limit=100, prefix='', strict=True, tags=())
        self.assertEqual(m.cart_lines(S, [('pen', 1.5, 4), ('book', 12.0, 1), ('lamp', 30.0, 2), ('cup', 3.0, 3)]), ['pen       6 USD', 'book      12 USD', 'lamp      60 USD', 'cup       9 USD'])
        self.assertEqual(m.cart_total(S, [('pen', 1.5, 4), ('book', 12.0, 1)]), '18 USD')
        self.assertEqual(m.cart_is_small(S, [1, 2, 3]), True)
        with self.assertRaises(ValueError):
            m.cart_is_small(S, list(range(200)))

if __name__ == '__main__':
    unittest.main()
