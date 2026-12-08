import unittest
import m13_orders as m
from core import Settings

class Test_m13_orders(unittest.TestCase):
    def test_config_0(self):
        S = Settings(name='acme', currency='EUR', precision=2, separator=' ', limit=3, prefix='~', strict=False, tags=('a', 'b'))
        self.assertEqual(m.order_total(S, [(2, 3.5), (1, 10)]), '~17.00 EUR')
        self.assertEqual(m.average_line(S, [(2, 3.5), (1, 10)]), 8.5)
        self.assertEqual(m.order_ids(S, [1, 22, 333, 4444]), ['~#1    ', '~#22   ', '~#333  '])
        self.assertEqual(m.validate_order(S, [(1, 2)]), True)
        self.assertEqual(m.validate_order(S, [(0, 2)]), False)
        self.assertEqual(m.validate_order(S, []), True)

    def test_config_1(self):
        S = Settings(name='globex', currency='USD', precision=0, separator=',', limit=100, prefix='', strict=True, tags=())
        self.assertEqual(m.order_total(S, [(2, 3.5), (1, 10)]), '17 USD')
        self.assertEqual(m.average_line(S, [(2, 3.5), (1, 10)]), 8.0)
        self.assertEqual(m.order_ids(S, [1, 22, 333, 4444]), ['#1     ', '#22    ', '#333   ', '#4444  '])
        self.assertEqual(m.validate_order(S, [(1, 2)]), True)
        with self.assertRaises(ValueError):
            m.validate_order(S, [(0, 2)])
        with self.assertRaises(ValueError):
            m.validate_order(S, [])

if __name__ == '__main__':
    unittest.main()
