import unittest
import m01_invoice as m
from core import Settings

class Test_m01_invoice(unittest.TestCase):
    def test_config_0(self):
        S = Settings(name='acme', currency='EUR', precision=2, separator=' ', limit=3, prefix='~', strict=False, tags=('a', 'b'))
        self.assertEqual(m.line_total(S, 3.5, 4), '~14.00 EUR')
        self.assertEqual(m.line_total(S, -2, 3), '-~6.00 EUR')
        self.assertEqual(m.invoice_total(S, [1.5, 2.25, 3, 4, 5]), '~6.75 EUR')
        self.assertEqual(m.invoice_header(S, 42), '~INV-42     |acme')

    def test_config_1(self):
        S = Settings(name='globex', currency='USD', precision=0, separator=',', limit=100, prefix='', strict=True, tags=())
        self.assertEqual(m.line_total(S, 3.5, 4), '14 USD')
        self.assertEqual(m.line_total(S, -2, 3), '-6 USD')
        self.assertEqual(m.invoice_total(S, [1.5, 2.25, 3, 4, 5]), '16 USD')
        self.assertEqual(m.invoice_header(S, 42), 'INV-42                                                                                                                                                                                                                                                                                                                                                                                                          |globex')

if __name__ == '__main__':
    unittest.main()
