import unittest
import m05_shipping as m
import legacy

class Test_m05_shipping(unittest.TestCase):
    def test_config_0(self):
        S = legacy.make_cfg('acme', 'EUR', 2, ' ', 3, '~', False, ('a', 'b'))
        self.assertEqual(m.shipping_cost(S, 2), '~7.00 EUR')
        self.assertEqual(m.shipping_cost(S, 25), '~45.75 EUR')
        self.assertEqual(m.parcel_label(S, 77, 'Oslo'), '~77:Oslo      ')
        self.assertEqual(m.split_parcels(S, [3, 9, 1, 7, 5]), ([9, 7, 5], 'a,b,parcels'))

    def test_config_1(self):
        S = legacy.make_cfg('globex', 'USD', 0, ',', 100, '', True, ())
        self.assertEqual(m.shipping_cost(S, 2), '7 USD')
        self.assertEqual(m.shipping_cost(S, 25), '46 USD')
        self.assertEqual(m.parcel_label(S, 77, 'Oslo'), '77:Oslo       ')
        self.assertEqual(m.split_parcels(S, [3, 9, 1, 7, 5]), ([9, 7, 5, 3, 1], 'parcels'))

if __name__ == '__main__':
    unittest.main()
