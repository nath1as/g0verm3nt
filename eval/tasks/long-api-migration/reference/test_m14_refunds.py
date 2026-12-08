import unittest
import m14_refunds as m
from core import Settings

class Test_m14_refunds(unittest.TestCase):
    def test_config_0(self):
        S = Settings(name='acme', currency='EUR', precision=2, separator=' ', limit=3, prefix='~', strict=False, tags=('a', 'b'))
        self.assertEqual(m.refund_amount(S, 99.99, 0.25), '~25.00 EUR')
        self.assertEqual(m.refund_ratio(S, 40, 10), 0.25)
        self.assertEqual(m.refund_note(S, 12, 'damaged on arrival'), '~12 damaged on arriv')
        self.assertEqual(m.refund_with_discount(S, 80, 68, 17), (0.15, 0.25))

    def test_config_1(self):
        S = Settings(name='globex', currency='USD', precision=0, separator=',', limit=100, prefix='', strict=True, tags=())
        self.assertEqual(m.refund_amount(S, 99.99, 0.25), '25 USD')
        self.assertEqual(m.refund_ratio(S, 40, 10), 0.0)
        self.assertEqual(m.refund_note(S, 12, 'damaged on arrival'), '12 damaged on arriva')
        self.assertEqual(m.refund_with_discount(S, 80, 68, 17), (0.0, 0.0))

if __name__ == '__main__':
    unittest.main()
