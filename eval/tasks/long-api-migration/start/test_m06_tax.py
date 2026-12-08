import unittest
import m06_tax as m
import legacy

class Test_m06_tax(unittest.TestCase):
    def test_config_0(self):
        S = legacy.make_cfg('acme', 'EUR', 2, ' ', 3, '~', False, ('a', 'b'))
        self.assertEqual(m.tax_due(S, 1234.5, 0.2), '~246.90 EUR')
        self.assertEqual(m.effective_rate(S, 200, 37), 0.18)
        self.assertEqual(m.effective_rate(S, 0, 5), 0.0)
        self.assertEqual(m.tax_table(S, [100, 2500, 99999, 7], 0.07), ['~100    ~7.00 EUR', '~2500   ~175.00 EUR', '~99999  ~6 999.93 EUR'])

    def test_config_1(self):
        S = legacy.make_cfg('globex', 'USD', 0, ',', 100, '', True, ())
        self.assertEqual(m.tax_due(S, 1234.5, 0.2), '247 USD')
        self.assertEqual(m.effective_rate(S, 200, 37), 0.0)
        self.assertEqual(m.effective_rate(S, 0, 5), 0.0)
        self.assertEqual(m.tax_table(S, [100, 2500, 99999, 7], 0.07), ['100     7 USD', '2500    175 USD', '99999   7,000 USD', '7       0 USD'])

if __name__ == '__main__':
    unittest.main()
