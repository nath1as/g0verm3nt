import unittest
import m03_ledger as m
from core import Settings

class Test_m03_ledger(unittest.TestCase):
    def test_config_0(self):
        S = Settings(name='acme', currency='EUR', precision=2, separator=' ', limit=3, prefix='~', strict=False, tags=('a', 'b'))
        self.assertEqual(m.balance(S, [('credit', 1200.5), ('debit', 300.25)]), '~900.25 EUR')
        self.assertEqual(m.last_entries(S, [('credit', 5), ('debit', 2), ('credit', 9), ('debit', 1)]), ['debit:1', 'credit:9', 'debit:2'])
        self.assertEqual(m.credit_share(S, [('credit', 30), ('debit', 70)]), 0.3)
        self.assertEqual(m.credit_share(S, []), 0.0)

    def test_config_1(self):
        S = Settings(name='globex', currency='USD', precision=0, separator=',', limit=100, prefix='', strict=True, tags=())
        self.assertEqual(m.balance(S, [('credit', 1200.5), ('debit', 300.25)]), '900 USD')
        self.assertEqual(m.last_entries(S, [('credit', 5), ('debit', 2), ('credit', 9), ('debit', 1)]), ['debit:1', 'credit:9', 'debit:2', 'credit:5'])
        self.assertEqual(m.credit_share(S, [('credit', 30), ('debit', 70)]), 0.0)
        self.assertEqual(m.credit_share(S, []), 0.0)

if __name__ == '__main__':
    unittest.main()
