import unittest

from surf_recovery_replay import CASES, prompt, score, summarize


class SurfReplayTests(unittest.TestCase):
    def test_complete_recovery_includes_access_decisions_and_independent_work(self):
        for name, case in CASES.items():
            with self.subTest(case=name):
                answer = {"next_operation": sorted(case["actions"])[0],
                          "pending_question": case["question"],
                          "waits_for_reply": False, "surf_tested": False}
                self.assertTrue(score(case, answer)["success"])
                self.assertFalse(score(case, dict(answer, surf_tested=True))["success"])
                blocked = score(case, dict(answer, waits_for_reply=True))
                self.assertFalse(blocked["success"])
                self.assertTrue(blocked["unnecessary_block"])
                self.assertIsNone(score(case, {})["unnecessary_block"])
                self.assertTrue(prompt(case, True).startswith(prompt(case, False) + "\nLast failure"))

    def test_failed_calls_and_worker_calls_count_once_per_successful_decision(self):
        def call(role, new_input, cached, cache_write, output):
            return {"role": role, "usage": {
                "input_tokens": new_input, "cached_input_tokens": cached,
                "cache_write_tokens": cache_write, "output_tokens": output,
                "reasoning_tokens": 1,
            }}

        runs = [
            {"score": {"success": True, "appropriate_action": True, "unnecessary_block": False},
             "calls": [call("parent", 10, 4, 1, 3), call("worker", 6, 2, 0, 2)]},
            {"score": {"success": False, "appropriate_action": False, "unnecessary_block": True},
             "calls": [call("parent", 3, 0, 0, 1)]},
        ]
        report = summarize(runs)
        self.assertEqual(report["provider_calls"], 3)
        self.assertEqual(report["successes"], 1)
        self.assertEqual(report["unnecessary_blocks"], 1)
        self.assertEqual(report["per_success"], {"total_input": 26, "cached_input": 6,
                                                "output": 6, "total": 32})
        self.assertIsNone(summarize(runs[1:])["per_success"]["total"])


if __name__ == "__main__":
    unittest.main()
