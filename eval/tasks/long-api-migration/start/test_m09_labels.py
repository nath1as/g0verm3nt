import unittest
import m09_labels as m
import legacy

class Test_m09_labels(unittest.TestCase):
    def test_config_0(self):
        S = legacy.make_cfg('acme', 'EUR', 2, ' ', 3, '~', False, ('a', 'b'))
        self.assertEqual(m.short_label(S, 'abcdefghij'), '~abcde')
        self.assertEqual(m.labels(S, ['a', 'bb', 'ccc', 'dddd', 'eeeee']), ['~a       ', '~bb      ', '~ccc     '])
        self.assertEqual(m.label_with_tags(S, 'x'), '~x          [a,b]')

    def test_config_1(self):
        S = legacy.make_cfg('globex', 'USD', 0, ',', 100, '', True, ())
        self.assertEqual(m.short_label(S, 'abcdefghij'), 'abcdef')
        self.assertEqual(m.labels(S, ['a', 'bb', 'ccc', 'dddd', 'eeeee']), ['a        ', 'bb       ', 'ccc      ', 'dddd     ', 'eeeee    '])
        self.assertEqual(m.label_with_tags(S, 'x'), 'x           []')

if __name__ == '__main__':
    unittest.main()
