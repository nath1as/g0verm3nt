import unittest
import m05_shipping as m
from core import Settings

class Test_m05_shipping(unittest.TestCase):
    def test_config_0(self):
        S = Settings(name='acme', currency='EUR', precision=2, separator=' ', limit=3, prefix='~', strict=False, tags=('a', 'b'))
        self.assertEqual(m.shipping_cost(S, 2), '~7.00 EUR')
        self.assertEqual(m.shipping_cost(S, 25), '~45.75 EUR')
        self.assertEqual(m.parcel_label(S, 77, 'Oslo'), '~77:Oslo      ')
        self.assertEqual(m.split_parcels(S, [3, 9, 1, 7, 5]), ([9, 7, 5], 'a,b,parcels'))

    def test_config_1(self):
        S = Settings(name='globex', currency='USD', precision=0, separator=',', limit=100, prefix='', strict=True, tags=())
        self.assertEqual(m.shipping_cost(S, 2), '7 USD')
        self.assertEqual(m.shipping_cost(S, 25), '46 USD')
        self.assertEqual(m.parcel_label(S, 77, 'Oslo'), '77:Oslo       ')
        self.assertEqual(m.split_parcels(S, [3, 9, 1, 7, 5]), ([9, 7, 5, 3, 1], 'parcels'))

if __name__ == '__main__':
    unittest.main()
