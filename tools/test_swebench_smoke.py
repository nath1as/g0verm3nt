"""Offline boundary tests; no Docker, dataset download, or model calls."""
import copy
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from swebench_smoke import (
    PARQUET_HASH,
    build_agent_prompt,
    canonical,
    compare_with_agd_bench,
    digest,
    drive_agd_on_worktree,
    grade_agent_report,
    qualify,
    smoke_rows,
)


def _write_executable(path: Path, content: str) -> Path:
    path.write_text(content)
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return path


def _make_fake_daemon_and_cli(bin_dir: Path, mode: str = "normal"):
    """Create lightweight fake `agathodaemond` and `agd` scripts in `bin_dir`."""
    daemon_script = _write_executable(
        bin_dir / "agathodaemond",
        f"""#!{sys.executable}
import argparse
import json
import os
from pathlib import Path
import signal
import sys
import time

parser = argparse.ArgumentParser()
parser.add_argument("--socket", required=True)
parser.add_argument("--store", required=True)
parser.add_argument("--workspace", required=True)
args = parser.parse_args()

sock_path = Path(args.socket)
store_path = Path(args.store)
ws_path = Path(args.workspace)
store_path.mkdir(parents=True, exist_ok=True)
state_file = Path(str(sock_path) + ".state.json")
pid_file = Path(str(sock_path) + ".pid")
pid_file.write_text(str(os.getpid()))

mode = {mode!r}
running = True

def handle_sigterm(signum, frame):
    global running
    if mode == "ignore_shutdown":
        return
    running = False

signal.signal(signal.SIGTERM, handle_sigterm)

# Brief startup delay to exercise readiness polling
time.sleep(0.05)
sock_path.write_text("ready")
state_file.write_text(json.dumps({{
    "continuum_idle": True,
    "active_model": os.environ.get("AGD_MODEL", "default"),
    "effective_taint": "LocalRepo",
    "kv_cache_hit_pct": 0.0,
    "total_billed_usd": 0.0,
    "active_workers": 0,
    "pending_approvals": [],
    "queued_steers": 0,
    "queued_follow_ups": 0,
    "shards": [],
    "intentions_count": 0,
    "sleep_triggers": 0,
    "workspace": str(ws_path),
    "store": str(store_path),
    "shutdown_requested": False,
    "send_calls": 0,
    "poll_count": 0,
}}))

while running:
    if state_file.exists():
        state = json.loads(state_file.read_text())
        if state.get("shutdown_requested") and mode != "ignore_shutdown":
            break
    time.sleep(0.02)
""",
    )

    bench_payload = {
        "scenarios": [
            {
                "scenario_name": "bugfix_cache",
                "description": "Multi-turn repair",
                "model": {"provider": "Anthropic", "model": "claude-sonnet-4-5"},
                "metrics": [
                    {
                        "architecture": "linear_transcript",
                        "total_billed_usd": 1.00,
                        "raw_input_tokens": 6000,
                        "cached_input_tokens": 2000,
                        "cache_write_tokens": 2000,
                        "output_tokens": 500,
                        "overall_cache_hit_ratio": 0.20,
                        "rebase_or_compaction_count": 2,
                        "context_overflow_count": 1,
                        "llm_calls": 10,
                        "task_solved": True,
                    },
                    {
                        "architecture": "naive_present",
                        "total_billed_usd": 0.70,
                        "raw_input_tokens": 4000,
                        "cached_input_tokens": 4000,
                        "cache_write_tokens": 2000,
                        "output_tokens": 450,
                        "overall_cache_hit_ratio": 0.40,
                        "rebase_or_compaction_count": 1,
                        "context_overflow_count": 0,
                        "llm_calls": 9,
                        "task_solved": True,
                    },
                    {
                        "architecture": "cache_aware_present",
                        "total_billed_usd": 0.25,
                        "raw_input_tokens": 1000,
                        "cached_input_tokens": 8000,
                        "cache_write_tokens": 1000,
                        "output_tokens": 400,
                        "overall_cache_hit_ratio": 0.80,
                        "rebase_or_compaction_count": 1,
                        "context_overflow_count": 0,
                        "llm_calls": 8,
                        "task_solved": True,
                    },
                ],
            }
        ]
    }

    agd_script = _write_executable(
        bin_dir / "agd",
        f"""#!{sys.executable}
import argparse
import json
from pathlib import Path
import sys

mode = {mode!r}
bench_payload = {bench_payload!r}

parser = argparse.ArgumentParser()
sub = parser.add_subparsers(dest="cmd", required=True)

p_status = sub.add_parser("status")
p_status.add_argument("--json", action="store_true")
p_status.add_argument("--socket", required=True)

p_send = sub.add_parser("send")
p_send.add_argument("--source", required=True)
p_send.add_argument("--socket", required=True)
p_send.add_argument("message")

p_shutdown = sub.add_parser("shutdown")
p_shutdown.add_argument("--socket", required=True)

p_bench = sub.add_parser("bench")
p_bench.add_argument("--json", action="store_true")
p_bench.add_argument("--socket")
p_bench.add_argument("--suite")

args = parser.parse_args()

if args.cmd == "bench":
    print(json.dumps(bench_payload))
    sys.exit(0)

state_file = Path(args.socket + ".state.json")
if not state_file.exists():
    sys.stderr.write("daemon unavailable\\n")
    sys.exit(1)

state = json.loads(state_file.read_text())

if args.cmd == "status":
    if state.get("send_calls", 0) > 0 and not state.get("continuum_idle", True):
        state["poll_count"] = state.get("poll_count", 0) + 1
        if mode == "normal" and state["poll_count"] >= 2:
            ws = Path(state["workspace"])
            (ws / "app.py").write_text("def add(a, b):\\n    return a + b\\n")
            (ws / "helper.py").write_text("VALUE = 42\\n")
            (ws / "ignored.log").write_text("should be ignored\\n")
            state["continuum_idle"] = True
            state["queued_follow_ups"] = 0
            state["active_workers"] = 0
            state["kv_cache_hit_pct"] = 81.5
            state["total_billed_usd"] = 0.042
        state_file.write_text(json.dumps(state))
    print(json.dumps(state))
elif args.cmd == "send":
    state["send_calls"] = state.get("send_calls", 0) + 1
    state["last_source"] = args.source
    state["last_message"] = args.message
    if mode == "fast":
        ws = Path(state["workspace"])
        (ws / "app.py").write_text("def add(a, b):\\n    return a + b\\n")
        state["continuum_idle"] = True
        state["queued_follow_ups"] = 0
        state["active_workers"] = 0
        state["kv_cache_hit_pct"] = 75.0
        state["total_billed_usd"] = 0.015
    else:
        state["continuum_idle"] = False
        state["queued_follow_ups"] = 1
        state["active_workers"] = 1
    state_file.write_text(json.dumps(state))
    print("follow_up_queued")
elif args.cmd == "shutdown":
    state["shutdown_requested"] = True
    state_file.write_text(json.dumps(state))
    if mode == "ignore_shutdown":
        sys.exit(1)
    print("daemon shutdown requested")
""",
    )
    return daemon_script, agd_script


def _init_git_repo(repo_dir: Path):
    repo_dir.mkdir(parents=True, exist_ok=True)
    subprocess.run(["git", "-C", str(repo_dir), "init"], check=True, capture_output=True)
    subprocess.run(["git", "-C", str(repo_dir), "config", "user.email", "test@example.com"], check=True, capture_output=True)
    subprocess.run(["git", "-C", str(repo_dir), "config", "user.name", "Test"], check=True, capture_output=True)
    (repo_dir / ".gitignore").write_text("*.log\n")
    (repo_dir / "app.py").write_text("def add(a, b):\n    return a - b\n")
    subprocess.run(["git", "-C", str(repo_dir), "add", "."], check=True, capture_output=True)
    subprocess.run(["git", "-C", str(repo_dir), "commit", "-m", "init"], check=True, capture_output=True)


class SmokeQualificationTests(unittest.TestCase):
    def setUp(self):
        self.report = {"example": {"resolved": False, "patch_successfully_applied": True}}
        self.statuses = {"target": "FAILED", "regression": "PASSED"}

    def check(self, control="base", report=None, statuses=None):
        return qualify(self.report if report is None else report, "example", control,
                       self.statuses if statuses is None else statuses, ["target"], ["regression"])

    def test_base_requires_observed_target_failure_and_preserved_regressions(self):
        self.assertTrue(self.check()["qualified"])
        for statuses in ({}, {"regression": "PASSED"},
                         {"target": "PASSED", "regression": "PASSED"},
                         {"target": "FAILED", "regression": "FAILED"},
                         {"target": "SKIPPED", "regression": "PASSED"}):
            with self.subTest(statuses=statuses), self.assertRaises(ValueError):
                self.check(statuses=statuses)

    def test_gold_requires_official_resolution_and_all_test_observations(self):
        self.report["example"]["resolved"] = True
        self.statuses["target"] = "PASSED"
        self.assertTrue(self.check("gold")["resolved"])
        with self.assertRaises(ValueError):
            self.check("gold", statuses={"regression": "PASSED"})
        with self.assertRaises(ValueError):
            self.check("base")

    def test_missing_misattributed_or_failed_application_is_not_a_negative_control(self):
        for report in ({}, {"different": self.report["example"]},
                       {"example": {"resolved": False}},
                       {"example": {"resolved": False, "patch_successfully_applied": False}}):
            with self.subTest(report=report), self.assertRaises(ValueError):
                self.check(report=report)

    def test_altered_cohort_rejected_before_reading_task_rows(self):
        with self.assertRaises(ValueError):
            smoke_rows({"fingerprint": "0" * 64}, [])

    def test_only_exact_smoke_rows_are_projected_from_the_frozen_pool(self):
        rows = [{"instance_id": name, "base_commit": "a" * 40, "repo": "org/repo",
                 "problem_statement": "problem " + name} for name in ("first", "second", "reserved")]
        cohort = {"parquetSha256": PARQUET_HASH, "selected": [
            {"instanceId": row["instance_id"], "baseCommit": row["base_commit"], "repo": row["repo"],
             "phase": "assessment" if row["instance_id"] == "reserved" else "smoke",
             "problemFingerprint": digest(canonical(row["problem_statement"]).encode())}
            for row in rows]}
        fingerprint = digest(canonical(cohort).encode())
        cohort["fingerprint"] = fingerprint
        with patch("swebench_smoke.COHORT_HASH", fingerprint):
            self.assertEqual([row["instance_id"] for row in smoke_rows(cohort, rows)], ["first", "second"])
            for key in ("base_commit", "repo", "problem_statement"):
                changed = copy.deepcopy(rows)
                changed[0][key] = "altered"
                with self.subTest(key=key), self.assertRaises(ValueError):
                    smoke_rows(cohort, changed)
            with self.assertRaises(ValueError):
                smoke_rows(cohort, [*rows, rows[0]])
            changed = copy.deepcopy(cohort)
            changed["selected"][0]["phase"] = "assessment"
            with self.assertRaises(ValueError):
                smoke_rows(changed, rows)


class AgentHarnessTests(unittest.TestCase):
    def test_build_agent_prompt_excludes_gold_patch_and_test_metadata(self):
        row = {
            "repo": "astropy/astropy",
            "instance_id": "astropy__astropy-12907",
            "problem_statement": "separability_matrix does not compute separability properly for nested CompoundModels.",
            "patch": "diff --git a/astropy/modeling/separable.py b/astropy/modeling/separable.py\n+SECRET_GOLD_FIX\n",
            "test_patch": "diff --git a/astropy/modeling/tests/test_separable.py b/astropy/modeling/tests/test_separable.py\n+SECRET_TEST_PATCH\n",
            "FAIL_TO_PASS": ["astropy/modeling/tests/test_separable.py::test_separable[compound_model6]"],
        }
        prompt = build_agent_prompt(row)
        self.assertIn("astropy/astropy", prompt)
        self.assertIn("astropy__astropy-12907", prompt)
        self.assertIn("separability_matrix does not compute separability properly", prompt)
        self.assertNotIn("SECRET_GOLD_FIX", prompt)
        self.assertNotIn("SECRET_TEST_PATCH", prompt)
        self.assertNotIn("test_separable[compound_model6]", prompt)
        self.assertNotIn(row["patch"].strip(), prompt)
        self.assertNotIn(row["test_patch"].strip(), prompt)

    def test_build_agent_prompt_validates_required_fields_and_contamination(self):
        with self.assertRaises(ValueError):
            build_agent_prompt({"repo": "org/repo", "instance_id": "id-1"})
        with self.assertRaises(AssertionError):
            build_agent_prompt({
                "repo": "org/repo",
                "instance_id": "id-1",
                "problem_statement": "Fix bug with SECRET_PATCH_TEXT",
                "patch": "SECRET_PATCH_TEXT",
            })

    def test_grade_agent_report_scores_all_outcomes_and_validates_identity(self):
        resolved = grade_agent_report(
            {"ex-1": {"patch_successfully_applied": True, "resolved": True}},
            "ex-1",
            {"t1": "PASSED", "t2": "PASSED", "r1": "PASSED"},
            ["t1", "t2"],
            ["r1"],
        )
        self.assertEqual(
            resolved,
            {
                "completed": True,
                "patchApplied": True,
                "resolved": True,
                "targetPassed": 2,
                "targetTotal": 2,
                "regressionPassed": 1,
                "regressionTotal": 1,
            },
        )

        partial = grade_agent_report(
            {"ex-1": {"patch_successfully_applied": True, "resolved": False}},
            "ex-1",
            {"t1": "PASSED", "t2": "FAILED", "r1": "PASSED"},
            ["t1", "t2"],
            ["r1"],
        )
        self.assertTrue(partial["completed"])
        self.assertTrue(partial["patchApplied"])
        self.assertFalse(partial["resolved"])
        self.assertEqual(partial["targetPassed"], 1)
        self.assertEqual(partial["targetTotal"], 2)

        unapplied = grade_agent_report(
            {"ex-1": {"patch_successfully_applied": False, "resolved": False}},
            "ex-1",
            {},
            ["t1", "t2"],
            ["r1"],
        )
        self.assertTrue(unapplied["completed"])
        self.assertFalse(unapplied["patchApplied"])
        self.assertFalse(unapplied["resolved"])
        self.assertEqual(unapplied["targetPassed"], 0)
        self.assertEqual(unapplied["regressionPassed"], 0)

        for bad_report in ({}, {"other": {"patch_successfully_applied": True, "resolved": True}}):
            with self.subTest(bad_report=bad_report), self.assertRaises(ValueError):
                grade_agent_report(bad_report, "ex-1", {}, ["t1"], ["r1"])

    def test_drive_agd_on_worktree_end_to_end_and_fast_turn(self):
        row = {
            "repo": "org/sample",
            "instance_id": "org__sample-1",
            "problem_statement": "Fix add() to return a + b instead of a - b.",
            "patch": "GOLD_PATCH_SHOULD_NEVER_APPEAR",
        }
        for mode in ("normal", "fast"):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                worktree = tmp_path / "worktree"
                runtime = tmp_path / "runtime"
                bin_dir = tmp_path / "bin"
                bin_dir.mkdir()
                _init_git_repo(worktree)
                daemon_bin, agd_bin = _make_fake_daemon_and_cli(bin_dir, mode=mode)

                result = drive_agd_on_worktree(
                    row,
                    worktree,
                    runtime,
                    agd_bin,
                    daemon_bin,
                    model="sonnet",
                    timeout_sec=10,
                    poll_interval=0.05,
                )
                self.assertGreater(result["wallTimeSeconds"], 0.0)
                self.assertIn("return a + b", result["patch"])
                self.assertIn("diff --git a/app.py b/app.py", result["patch"])
                self.assertNotIn("ignored.log", result["patch"])
                if mode == "normal":
                    self.assertIn("helper.py", result["patch"])
                    self.assertEqual(result["status"]["total_billed_usd"], 0.042)
                    self.assertEqual(result["status"]["kv_cache_hit_pct"], 81.5)
                else:
                    self.assertEqual(result["status"]["total_billed_usd"], 0.015)
                self.assertEqual(result["status"]["active_model"], "sonnet")
                self.assertTrue(result["status"]["continuum_idle"])

                state = json.loads((runtime / "daemon.sock.state.json").read_text())
                self.assertTrue(state["shutdown_requested"])
                self.assertEqual(state["last_source"], "swebench")
                self.assertNotIn("GOLD_PATCH_SHOULD_NEVER_APPEAR", state["last_message"])
                pid = int((runtime / "daemon.sock.pid").read_text())
                with self.assertRaises(OSError):
                    os.kill(pid, 0)

    def test_drive_agd_on_worktree_timeout_kills_orphan_daemon(self):
        row = {
            "repo": "org/sample",
            "instance_id": "org__sample-2",
            "problem_statement": "Hang forever to verify timeout cleanup.",
        }
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            worktree = tmp_path / "worktree"
            runtime = tmp_path / "runtime"
            bin_dir = tmp_path / "bin"
            bin_dir.mkdir()
            _init_git_repo(worktree)
            daemon_bin, agd_bin = _make_fake_daemon_and_cli(bin_dir, mode="ignore_shutdown")

            with self.assertRaises(TimeoutError):
                drive_agd_on_worktree(
                    row,
                    worktree,
                    runtime,
                    agd_bin,
                    daemon_bin,
                    timeout_sec=0.25,
                    poll_interval=0.05,
                )

            pid = int((runtime / "daemon.sock.pid").read_text())
            with self.assertRaises(OSError):
                os.kill(pid, 0)

    def test_compare_with_agd_bench_parses_simulator_and_live_runs(self):
        with tempfile.TemporaryDirectory() as tmp:
            bin_dir = Path(tmp) / "bin"
            bin_dir.mkdir()
            _daemon_bin, agd_bin = _make_fake_daemon_and_cli(bin_dir, mode="normal")

            agent_runs = [
                {
                    "instanceId": "task-1",
                    "resolved": True,
                    "wallTimeSeconds": 12.0,
                    "status": {"total_billed_usd": 0.10, "kv_cache_hit_pct": 82.0},
                },
                {
                    "instanceId": "task-2",
                    "resolved": False,
                    "wallTimeSeconds": 18.0,
                    "status": {"total_billed_usd": 0.20, "kv_cache_hit_pct": 78.0},
                },
            ]
            summary = compare_with_agd_bench(agent_runs, agd_bin)
            self.assertTrue(summary["benchAvailable"])
            self.assertIsNone(summary["benchError"])
            self.assertEqual(summary["live"]["runCount"], 2)
            self.assertEqual(summary["live"]["resolvedCount"], 1)
            self.assertAlmostEqual(summary["live"]["solveRate"], 0.5)
            self.assertAlmostEqual(summary["live"]["meanBilledUsd"], 0.15)
            self.assertAlmostEqual(summary["live"]["meanKvCacheHitPct"], 80.0)
            self.assertAlmostEqual(summary["live"]["meanWallTimeSeconds"], 15.0)

            cache_aware = summary["simulator"]["cacheAwarePresent"]
            linear = summary["simulator"]["linearTranscript"]
            self.assertAlmostEqual(cache_aware["totalBilledUsd"], 0.25)
            self.assertAlmostEqual(cache_aware["overallCacheHitPct"], 80.0)
            self.assertAlmostEqual(linear["totalBilledUsd"], 1.00)
            self.assertAlmostEqual(linear["overallCacheHitPct"], 20.0)
            self.assertAlmostEqual(summary["comparison"]["simulatedCostSavingsPct"], 75.0)
            self.assertAlmostEqual(summary["comparison"]["simulatedCacheHitDeltaPct"], 60.0)
            self.assertAlmostEqual(summary["comparison"]["liveVsCacheAwareCacheHitDeltaPct"], 0.0)
            self.assertAlmostEqual(summary["comparison"]["liveVsLinearCacheHitDeltaPct"], 60.0)

            missing = compare_with_agd_bench(agent_runs, Path(tmp) / "nonexistent-agd")
            self.assertFalse(missing["benchAvailable"])
            self.assertAlmostEqual(missing["live"]["meanBilledUsd"], 0.15)


if __name__ == "__main__":
    unittest.main()
