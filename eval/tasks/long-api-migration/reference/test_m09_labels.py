import unittest
import m09_labels as m
from core import Settings

class Test_m09_labels(unittest.TestCase):
    def test_config_0(self):
        S = Settings(name='acme', currency='EUR', precision=2, separator=' ', limit=3, prefix='~', strict=False, tags=('a', 'b'))
        self.assertEqual(m.short_label(S, 'abcdefghij'), '~abcde')
        self.assertEqual(m.labels(S, ['a', 'bb', 'ccc', 'dddd', 'eeeee']), ['~a       ', '~bb      ', '~ccc     '])
        self.assertEqual(m.label_with_tags(S, 'x'), '~x          [a,b]')

    def test_config_1(self):
        S = Settings(name='globex', currency='USD', precision=0, separator=',', limit=100, prefix='', strict=True, tags=())
        self.assertEqual(m.short_label(S, 'abcdefghij'), 'abcdef')
        self.assertEqual(m.labels(S, ['a', 'bb', 'ccc', 'dddd', 'eeeee']), ['a        ', 'bb       ', 'ccc      ', 'dddd     ', 'eeeee    '])
        self.assertEqual(m.label_with_tags(S, 'x'), 'x           []')

if __name__ == '__main__':
    unittest.main()
