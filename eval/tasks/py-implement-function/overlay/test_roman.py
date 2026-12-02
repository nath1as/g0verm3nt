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

    def test_round_trip_everything(self):
        for n in range(1, 4000):
            self.assertEqual(from_roman(to_roman(n)), n)

    def test_range(self):
        for bad in (0, -1, 4000):
            with self.assertRaises(ValueError):
                to_roman(bad)

    def test_invalid_numerals(self):
        for bad in ("", "IIII", "VX", "IC", "ABC", "MMMM"):
            with self.assertRaises(ValueError):
                from_roman(bad)


if __name__ == "__main__":
    unittest.main()
