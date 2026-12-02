import unittest

import scheduler


class SchedulerTests(unittest.TestCase):
    def test_next_run(self):
        self.assertEqual(scheduler.next_run(1000, "15m"), 1000 + 900)

    def test_uses_the_shared_parser(self):
        import durations
        self.assertIs(scheduler.parse_duration, durations.parse_duration)


if __name__ == "__main__":
    unittest.main()
