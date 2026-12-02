import unittest

from app import worker


class WorkerTests(unittest.TestCase):
    def test_retry_limit(self):
        self.assertEqual(worker.retry_limit(), 5)

    def test_backoff(self):
        self.assertEqual(worker.backoff_seconds(2), 60)

    def test_run_job_gives_up_after_the_limit(self):
        calls = []

        def boom():
            calls.append(1)
            raise RuntimeError("no")

        self.assertEqual(worker.run_job("x", boom), "failed")
        self.assertEqual(len(calls), 6)

    def test_run_job_succeeds(self):
        self.assertEqual(worker.run_job("x", lambda: None), "ok")


if __name__ == "__main__":
    unittest.main()
