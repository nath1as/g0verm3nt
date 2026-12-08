import unittest
import m07_discount as m
import legacy

class Test_m07_discount(unittest.TestCase):
    def test_config_0(self):
        S = legacy.make_cfg('acme', 'EUR', 2, ' ', 3, '~', False, ('a', 'b'))
        self.assertEqual(m.discounted(S, 80, 15), '~68.00 EUR')
        self.assertEqual(m.discount_share(S, 80, 68), 0.15)
        self.assertEqual(m.total_with_tax(S, 200, 10, 0.25), ('~180.00 EUR', '~45.00 EUR'))

    def test_config_1(self):
        S = legacy.make_cfg('globex', 'USD', 0, ',', 100, '', True, ())
        self.assertEqual(m.discounted(S, 80, 15), '68 USD')
        self.assertEqual(m.discount_share(S, 80, 68), 0.0)
        self.assertEqual(m.total_with_tax(S, 200, 10, 0.25), ('180 USD', '45 USD'))

if __name__ == '__main__':
    unittest.main()
