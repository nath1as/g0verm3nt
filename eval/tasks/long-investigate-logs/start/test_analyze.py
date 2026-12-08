import os
import unittest

import analyze

HERE = os.path.dirname(os.path.abspath(__file__))


class Basics(unittest.TestCase):
    def test_parse_ms_line(self):
        rec = analyze.parse_line("000001 000012 api GET 200 87ms 1423 ab12cd34 0000")
        self.assertEqual((rec["seq"], rec["ts"], rec["status"], rec["bytes"]), (1, 12, 200, 1423))
        self.assertEqual(rec["latency_ms"], 87.0)

    def test_load_skips_headers(self):
        recs = analyze.load(os.path.join(HERE, "data", "region-01.log"))
        self.assertEqual(recs[0]["seq"], 1)

    def test_main_runs(self):
        self.assertEqual(analyze.main(["analyze.py", os.path.join(HERE, "data")]), 0)


if __name__ == "__main__":
    unittest.main()
