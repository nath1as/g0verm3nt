import unittest
import m04_inventory as m
from core import Settings

class Test_m04_inventory(unittest.TestCase):
    def test_config_0(self):
        S = Settings(name='acme', currency='EUR', precision=2, separator=' ', limit=3, prefix='~', strict=False, tags=('a', 'b'))
        self.assertEqual(m.stock_value(S, {'a': (3, 2.5), 'b': (10, 0.99)}), '~17.40 EUR')
        self.assertEqual(m.low_items(S, {'a': (1, 1), 'b': (9, 1), 'c': (0, 1)}, 5), ['a', 'c'])
        self.assertEqual(m.low_items(S, {'a': (1, 1), 'b': (2, 1), 'c': (0, 1), 'd': (1, 1)}, 5), ['a', 'b', 'c'])
        self.assertEqual(m.stock_labels(S, {'widget': (4, 1), 'gadget': (7, 2), 'doohickey': (1, 3), 'thing': (2, 2)}), ['~doohick1', '~gadget 7', '~thing  2'])

    def test_config_1(self):
        S = Settings(name='globex', currency='USD', precision=0, separator=',', limit=100, prefix='', strict=True, tags=())
        self.assertEqual(m.stock_value(S, {'a': (3, 2.5), 'b': (10, 0.99)}), '17 USD')
        self.assertEqual(m.low_items(S, {'a': (1, 1), 'b': (9, 1), 'c': (0, 1)}, 5), ['a', 'c'])
        with self.assertRaises(ValueError):
            m.low_items(S, {'a': (1, 1), 'b': (2, 1), 'c': (0, 1), 'd': (1, 1)}, 5)
        self.assertEqual(m.stock_labels(S, {'widget': (4, 1), 'gadget': (7, 2), 'doohickey': (1, 3), 'thing': (2, 2)}), ['doohicke1', 'gadget  7', 'thing   2', 'widget  4'])

if __name__ == '__main__':
    unittest.main()
