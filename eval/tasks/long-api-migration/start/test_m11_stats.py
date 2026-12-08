import unittest
import m11_stats as m
import legacy

class Test_m11_stats(unittest.TestCase):
    def test_config_0(self):
        S = legacy.make_cfg('acme', 'EUR', 2, ' ', 3, '~', False, ('a', 'b'))
        self.assertEqual(m.mean(S, [1, 2, 4]), 2.33)
        self.assertEqual(m.mean(S, []), 0.0)
        self.assertEqual(m.spread(S, [3, 9.5, 1]), '~8.50 EUR')
        self.assertEqual(m.spread(S, []), '~0.00 EUR')
        self.assertEqual(m.top(S, [5, 1, 9, 7, 3]), [9, 7, 5])

    def test_config_1(self):
        S = legacy.make_cfg('globex', 'USD', 0, ',', 100, '', True, ())
        self.assertEqual(m.mean(S, [1, 2, 4]), 2.0)
        self.assertEqual(m.mean(S, []), 0.0)
        self.assertEqual(m.spread(S, [3, 9.5, 1]), '8 USD')
        self.assertEqual(m.spread(S, []), '0 USD')
        self.assertEqual(m.top(S, [5, 1, 9, 7, 3]), [9, 7, 5, 3, 1])

if __name__ == '__main__':
    unittest.main()
