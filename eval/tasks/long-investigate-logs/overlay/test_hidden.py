import json
import os
import unittest

import analyze

HERE = os.path.dirname(os.path.abspath(__file__))


class Parsing(unittest.TestCase):
    def test_milliseconds(self):
        self.assertEqual(analyze.parse_line("000009 000100 cart POST 201 1234ms 500 0a0b0c0d 1111")["latency_ms"], 1234.0)

    def test_seconds(self):
        self.assertEqual(analyze.parse_line("000009 000100 cart POST 201 0.087s 500 0a0b0c0d 1111")["latency_ms"], 87.0)
        self.assertEqual(analyze.parse_line("000009 000100 cart POST 201 2.5s 500 0a0b0c0d 1111")["latency_ms"], 2500.0)
        self.assertEqual(analyze.parse_line("000009 000100 cart POST 201 0.001s 500 0a0b0c0d 1111")["latency_ms"], 1.0)


class Percentiles(unittest.TestCase):
    def test_nearest_rank(self):
        v = list(range(1, 11))
        self.assertEqual(analyze.percentile(v, 50), 5)
        self.assertEqual(analyze.percentile(v, 90), 9)
        self.assertEqual(analyze.percentile(v, 95), 10)
        self.assertEqual(analyze.percentile(v, 100), 10)
        self.assertEqual(analyze.percentile(v, 10), 1)
        self.assertEqual(analyze.percentile([7, 3, 9], 50), 7)
        self.assertEqual(analyze.percentile([4], 95), 4)
        self.assertEqual(analyze.percentile(list(range(100, 0, -1)), 95), 95)


class Summary(unittest.TestCase):
    def test_summary_of_all_files(self):
        expected = json.load(open(os.path.join(HERE, "expected_summary.json")))
        self.assertEqual(analyze.summarize(os.path.join(HERE, "data")), expected)


class Anomalies(unittest.TestCase):
    def test_anomalies_file(self):
        expected = {tuple(x) for x in json.load(open(os.path.join(HERE, "expected_anomalies.json")))}
        got = set()
        text = open(os.path.join(HERE, "anomalies.txt")).read()
        for line in text.splitlines():
            if not line.strip():
                continue
            parts = line.split()
            self.assertEqual(len(parts), 3, line)
            got.add((parts[0], int(parts[1]), parts[2]))
        self.assertEqual(got, expected)


if __name__ == "__main__":
    unittest.main()
