import unittest
import m06_tax as m
from core import Settings

class Test_m06_tax(unittest.TestCase):
    def test_config_0(self):
        S = Settings(name='acme', currency='EUR', precision=2, separator=' ', limit=3, prefix='~', strict=False, tags=('a', 'b'))
        self.assertEqual(m.tax_due(S, 1234.5, 0.2), '~246.90 EUR')
        self.assertEqual(m.effective_rate(S, 200, 37), 0.18)
        self.assertEqual(m.effective_rate(S, 0, 5), 0.0)
        self.assertEqual(m.tax_table(S, [100, 2500, 99999, 7], 0.07), ['~100    ~7.00 EUR', '~2500   ~175.00 EUR', '~99999  ~6 999.93 EUR'])

    def test_config_1(self):
        S = Settings(name='globex', currency='USD', precision=0, separator=',', limit=100, prefix='', strict=True, tags=())
        self.assertEqual(m.tax_due(S, 1234.5, 0.2), '247 USD')
        self.assertEqual(m.effective_rate(S, 200, 37), 0.0)
        self.assertEqual(m.effective_rate(S, 0, 5), 0.0)
        self.assertEqual(m.tax_table(S, [100, 2500, 99999, 7], 0.07), ['100     7 USD', '2500    175 USD', '99999   7,000 USD', '7       0 USD'])

if __name__ == '__main__':
    unittest.main()
