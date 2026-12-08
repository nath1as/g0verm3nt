import unittest
import m08_report as m
import legacy

class Test_m08_report(unittest.TestCase):
    def test_config_0(self):
        S = legacy.make_cfg('acme', 'EUR', 2, ' ', 3, '~', False, ('a', 'b'))
        self.assertEqual(m.summary(S, [[1, 2], [3.5], [10, 10, 10], [4]], [('credit', 10), ('debit', 4)]), {'invoices': ['~3.00 EUR', '~3.50 EUR', '~30.00 EUR'], 'balance': '~6.00 EUR', 'tags': 'a,b,summary'})
        self.assertEqual(m.title(S, 'quarterly'), '~QU')
        self.assertEqual(m.report_name(S), 'acme-report')

    def test_config_1(self):
        S = legacy.make_cfg('globex', 'USD', 0, ',', 100, '', True, ())
        self.assertEqual(m.summary(S, [[1, 2], [3.5], [10, 10, 10], [4]], [('credit', 10), ('debit', 4)]), {'invoices': ['3 USD', '4 USD', '30 USD', '4 USD'], 'balance': '6 USD', 'tags': 'summary'})
        self.assertEqual(m.title(S, 'quarterly'), 'QUARTERLY                                                                                           ')
        self.assertEqual(m.report_name(S), 'globex-report')

if __name__ == '__main__':
    unittest.main()
