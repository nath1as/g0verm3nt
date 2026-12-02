import unittest

from durations import parse_duration


class DurationTests(unittest.TestCase):
    def test_units(self):
        self.assertEqual(parse_duration("1h30m"), 5400)
        self.assertEqual(parse_duration("45s"), 45)

    def test_bad(self):
        for bad in ("", "5", "h", "1x", "1h 3m"):
            if bad == "":
                self.assertEqual(parse_duration(bad), 0)
                continue
            with self.assertRaises(ValueError):
                parse_duration(bad)


if __name__ == "__main__":
    unittest.main()
