import unittest
import m08_report as m
from core import Settings

class Test_m08_report(unittest.TestCase):
    def test_config_0(self):
        S = Settings(name='acme', currency='EUR', precision=2, separator=' ', limit=3, prefix='~', strict=False, tags=('a', 'b'))
        self.assertEqual(m.summary(S, [[1, 2], [3.5], [10, 10, 10], [4]], [('credit', 10), ('debit', 4)]), {'invoices': ['~3.00 EUR', '~3.50 EUR', '~30.00 EUR'], 'balance': '~6.00 EUR', 'tags': 'a,b,summary'})
        self.assertEqual(m.title(S, 'quarterly'), '~QU')
        self.assertEqual(m.report_name(S), 'acme-report')

    def test_config_1(self):
        S = Settings(name='globex', currency='USD', precision=0, separator=',', limit=100, prefix='', strict=True, tags=())
        self.assertEqual(m.summary(S, [[1, 2], [3.5], [10, 10, 10], [4]], [('credit', 10), ('debit', 4)]), {'invoices': ['3 USD', '4 USD', '30 USD', '4 USD'], 'balance': '6 USD', 'tags': 'summary'})
        self.assertEqual(m.title(S, 'quarterly'), 'QUARTERLY                                                                                           ')
        self.assertEqual(m.report_name(S), 'globex-report')

if __name__ == '__main__':
    unittest.main()
