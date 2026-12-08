import unittest
import m07_discount as m
from core import Settings

class Test_m07_discount(unittest.TestCase):
    def test_config_0(self):
        S = Settings(name='acme', currency='EUR', precision=2, separator=' ', limit=3, prefix='~', strict=False, tags=('a', 'b'))
        self.assertEqual(m.discounted(S, 80, 15), '~68.00 EUR')
        self.assertEqual(m.discount_share(S, 80, 68), 0.15)
        self.assertEqual(m.total_with_tax(S, 200, 10, 0.25), ('~180.00 EUR', '~45.00 EUR'))

    def test_config_1(self):
        S = Settings(name='globex', currency='USD', precision=0, separator=',', limit=100, prefix='', strict=True, tags=())
        self.assertEqual(m.discounted(S, 80, 15), '68 USD')
        self.assertEqual(m.discount_share(S, 80, 68), 0.0)
        self.assertEqual(m.total_with_tax(S, 200, 10, 0.25), ('180 USD', '45 USD'))

if __name__ == '__main__':
    unittest.main()
