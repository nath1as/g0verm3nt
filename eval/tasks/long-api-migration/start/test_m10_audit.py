import unittest
import m10_audit as m
import legacy

class Test_m10_audit(unittest.TestCase):
    def test_config_0(self):
        S = legacy.make_cfg('acme', 'EUR', 2, ' ', 3, '~', False, ('a', 'b'))
        self.assertEqual(m.check_amounts(S, [1, 2, 3]), True)
        self.assertEqual(m.check_amounts(S, [1, -2, 3]), False)
        self.assertEqual(m.audit_trail(S, ['login', 'logout', 'purge', 'sync']), ['~login    ', '~logout   ', '~purge    '])
        self.assertEqual(m.audit_summary(S, ['a', 'b', 'c'], 1), 0.33)

    def test_config_1(self):
        S = legacy.make_cfg('globex', 'USD', 0, ',', 100, '', True, ())
        self.assertEqual(m.check_amounts(S, [1, 2, 3]), True)
        with self.assertRaises(ValueError):
            m.check_amounts(S, [1, -2, 3])
        self.assertEqual(m.audit_trail(S, ['login', 'logout', 'purge', 'sync']), ['login     ', 'logout    ', 'purge     ', 'sync      '])
        self.assertEqual(m.audit_summary(S, ['a', 'b', 'c'], 1), 0.0)

if __name__ == '__main__':
    unittest.main()
