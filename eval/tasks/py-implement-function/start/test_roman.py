import unittest

from roman import from_roman, to_roman


class RomanTests(unittest.TestCase):
    def test_small(self):
        self.assertEqual(to_roman(4), "IV")
        self.assertEqual(to_roman(14), "XIV")
        self.assertEqual(from_roman("IX"), 9)

    def test_year(self):
        self.assertEqual(to_roman(1994), "MCMXCIV")
        self.assertEqual(from_roman("MCMXCIV"), 1994)


if __name__ == "__main__":
    unittest.main()
