import io
import unittest
from contextlib import redirect_stdout

import cli


class CliTests(unittest.TestCase):
    def test_main_prints_seconds(self):
        out = io.StringIO()
        with redirect_stdout(out):
            cli.main(["cli.py", "2m"])
        self.assertEqual(out.getvalue().strip(), "120")


if __name__ == "__main__":
    unittest.main()
