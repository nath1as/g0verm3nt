"""Offline unit tests for live_ab_eval; no live model or network calls."""

import csv
import json
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest

from live_ab_eval import (
    MODEL_PRICING_PER_MTOK,
    calibrate_agy_wrapper,
    call_agy_streaming,
    compute_equivalent_costs,
    compute_net_payload_tokens,
    create_ab_workspaces,
    extract_agd_usage_totals,
    format_markdown_report,
    main,
    parse_agy_tool_calls,
    run_agd_arm,
    run_linear_arm,
)


def _write_executable(path: Path, content: str) -> Path:
    path.write_text(content, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return path


def _make_fake_agy(bin_dir: Path, log_path: Path) -> Path:
    """Create a deterministic fake `agy` CLI speaking stream-json NDJSON."""
    script = f"""#!{sys.executable}
import json
from pathlib import Path
import sys

log_path = Path({str(log_path)!r})
args = sys.argv[1:]

if args[:3] == ["conversations", "clean", "--yes"]:
    cid = args[3] if len(args) > 3 else ""
    with log_path.open("a", encoding="utf-8") as fh:
        fh.write(json.dumps({{"action": "clean", "conversation_id": cid}}) + "\\n")
    raise SystemExit(0)

raw_in = sys.stdin.read().strip()
req = json.loads(raw_in)
content = req["message"]["content"]

with log_path.open("a", encoding="utf-8") as fh:
    fh.write(json.dumps({{"action": "call", "prompt_len": len(content), "args": args}}) + "\\n")

# Determine deterministic response based on prompt stage and tool results already present.
if content.strip() == "Reply OK":
    cid = "conv_cal_001"
    response_text = "OK"
    usage = {{"input_tokens": 12000, "cache_read_tokens": 3000, "output_tokens": 5, "thinking_tokens": 0}}
elif "Audit Subagent:" in content:
    cid = "conv_audit_001"
    response_text = "PASS: strictly half-open window (now - window, now] verified."
    usage = {{"input_tokens": 16000, "cache_read_tokens": 12000, "output_tokens": 40, "thinking_tokens": 10}}
elif "Stage 3 Synthesis" in content:
    cid = "conv_synth_001"
    response_text = "- alpha: quote-aware CSV parsing\\n- beta: half-open window expiration"
    usage = {{"input_tokens": 16500, "cache_read_tokens": 13000, "output_tokens": 45, "thinking_tokens": 10}}
elif "Stage 2 (repo_beta)" in content:
    s2_tail = content.split("Stage 2 (repo_beta)")[-1]
    if "to repo_beta/limiter.py" in s2_tail and "exit_code: 0" in s2_tail:
        cid = "conv_s2_done"
        response_text = "Stage 2 fixed and all 450 beta checks pass."
        usage = {{"input_tokens": 16000, "cache_read_tokens": 10000, "output_tokens": 35, "thinking_tokens": 5}}
    elif "to repo_beta/limiter.py" in s2_tail:
        cid = "conv_s2_retest"
        response_text = '<agd_tool_call>{{"id":"c_s2_3","name":"run_cmd","arguments":{{"command":"python3 run_tests.py","cwd":"repo_beta"}}}}</agd_tool_call>'
        usage = {{"input_tokens": 15800, "cache_read_tokens": 9000, "output_tokens": 30, "thinking_tokens": 5}}
    else:
        cid = "conv_s2_fix"
        fixed_limiter = (
            "def allow_request(timestamps: list[float], now: float, window: float, limit: int) -> bool:\\n"
            "    recent = [t for t in timestamps if now - t < window]\\n"
            "    timestamps[:] = recent\\n"
            "    if len(recent) >= limit:\\n"
            "        return False\\n"
            "    timestamps.append(now)\\n"
            "    return True\\n"
        )
        response_text = (
            '<agd_tool_call>'
            + json.dumps({{"id": "c_s2_2", "name": "write_file", "arguments": {{"path": "repo_beta/limiter.py", "content": fixed_limiter}}}})
            + '</agd_tool_call>'
        )
        usage = {{"input_tokens": 15500, "cache_read_tokens": 8000, "output_tokens": 60, "thinking_tokens": 5}}
elif "wrote " in content and "repo_alpha/parser.py" in content and "exit_code: 0" in content:
    cid = "conv_s1_done"
    response_text = "Stage 1 fixed and all 450 alpha checks pass."
    usage = {{"input_tokens": 15200, "cache_read_tokens": 7000, "output_tokens": 30, "thinking_tokens": 5}}
elif "wrote " in content and "repo_alpha/parser.py" in content:
    cid = "conv_s1_retest"
    response_text = '<agd_tool_call>{{"id":"c_s1_3","name":"run_cmd","arguments":{{"command":"python3 run_tests.py","cwd":"repo_alpha"}}}}</agd_tool_call>'
    usage = {{"input_tokens": 15100, "cache_read_tokens": 6000, "output_tokens": 30, "thinking_tokens": 5}}
elif "exit_code: 1" in content:
    cid = "conv_s1_fix"
    fixed_parser = (
        "import csv\\n\\n"
        "def parse_csv_row(line: str) -> list[str]:\\n"
        "    return [cell.strip() for cell in next(csv.reader([line]))]\\n"
    )
    response_text = (
        '<agd_tool_call>'
        + json.dumps({{"id": "c_s1_2", "name": "write_file", "arguments": {{"path": "repo_alpha/parser.py", "content": fixed_parser}}}})
        + '</agd_tool_call>'
    )
    usage = {{"input_tokens": 15000, "cache_read_tokens": 5000, "output_tokens": 55, "thinking_tokens": 5}}
else:
    cid = "conv_s1_run"
    response_text = '<agd_tool_call>{{"id":"c_s1_1","name":"run_cmd","arguments":{{"command":"python3 run_tests.py","cwd":"repo_alpha"}}}}</agd_tool_call>'
    usage = {{"input_tokens": 14000, "cache_read_tokens": 2000, "output_tokens": 25, "thinking_tokens": 0}}

print(json.dumps({{"event": "init", "conversation_id": cid}}))
print(json.dumps({{"event": "step_update", "step_update": {{"step_type": "agent_response", "text_delta": response_text}}}}))
print(json.dumps({{"event": "result", "result": {{"conversation_id": cid, "status": "SUCCESS", "response": response_text, "usage": usage}}}}))
"""
    return _write_executable(bin_dir / "agy", script)


def _make_fake_daemon_and_agd(bin_dir: Path, include_total_usage: bool = True) -> tuple[Path, Path]:
    daemon_script = _write_executable(
        bin_dir / "agathodaemond",
        f"""#!{sys.executable}
import argparse
import json
from pathlib import Path
import signal
import time

parser = argparse.ArgumentParser()
parser.add_argument("--socket", required=True)
parser.add_argument("--store", required=True)
parser.add_argument("--workspace", required=True)
parser.add_argument("--config", required=False)
parser.add_argument("--policy", required=False)
parser.add_argument("--hooks", required=False)
args = parser.parse_args()

sock_path = Path(args.socket)
store_path = Path(args.store)
ws_path = Path(args.workspace)
store_path.mkdir(parents=True, exist_ok=True)
state_file = Path(str(sock_path) + ".state.json")

running = True

def handle_sigterm(signum, frame):
    global running
    running = False

signal.signal(signal.SIGTERM, handle_sigterm)

state = {{
    "continuum_idle": True,
    "active_model": "agy:gemini-3.8-flash-low",
    "effective_taint": "LocalRepo",
    "kv_cache_hit_pct": 75.0,
    "total_billed_usd": 0.0,
    "active_workers": 0,
    "pending_approvals": [],
    "queued_steers": 0,
    "queued_follow_ups": 0,
    "shards": [],
    "intentions_count": 0,
    "sleep_triggers": 0,
    "workspace": str(ws_path),
    "config": args.config,
    "shutdown_requested": False,
    "llm_calls": 0,
}}
if {include_total_usage!r}:
    state["total_usage"] = {{
        "input_tokens": 0,
        "cached_input_tokens": 0,
        "cache_write_tokens": 0,
        "output_tokens": 0,
        "reasoning_tokens": 0,
        "latency_ms": 0,
    }}

sock_path.write_text("ready", encoding="utf-8")
state_file.write_text(json.dumps(state), encoding="utf-8")

while running:
    if state_file.exists():
        cur = json.loads(state_file.read_text(encoding="utf-8"))
        if cur.get("shutdown_requested"):
            break
    time.sleep(0.02)
""",
    )

    agd_script = _write_executable(
        bin_dir / "agd",
        f"""#!{sys.executable}
import argparse
import json
from pathlib import Path

parser = argparse.ArgumentParser()
sub = parser.add_subparsers(dest="cmd", required=True)

p_status = sub.add_parser("status")
p_status.add_argument("--json", action="store_true")
p_status.add_argument("--socket", required=True)

p_send = sub.add_parser("send")
p_send.add_argument("--source", required=True)
p_send.add_argument("--socket", required=True)
p_send.add_argument("message")

p_shut = sub.add_parser("shutdown")
p_shut.add_argument("--socket", required=True)

args = parser.parse_args()
state_file = Path(str(args.socket) + ".state.json")
state = json.loads(state_file.read_text(encoding="utf-8"))

if args.cmd == "status":
    print(json.dumps(state))
elif args.cmd == "send":
    ws = Path(state["workspace"])
    msg = args.message
    if "Stage 1:" in msg:
        (ws / "repo_alpha" / "parser.py").write_text(
            "import csv\\n\\ndef parse_csv_row(line: str) -> list[str]:\\n"
            "    return [cell.strip() for cell in next(csv.reader([line]))]\\n",
            encoding="utf-8",
        )
    elif "Stage 2:" in msg:
        (ws / "repo_beta" / "limiter.py").write_text(
            "def allow_request(timestamps: list[float], now: float, window: float, limit: int) -> bool:\\n"
            "    recent = [t for t in timestamps if now - t < window]\\n"
            "    timestamps[:] = recent\\n"
            "    if len(recent) >= limit:\\n"
            "        return False\\n"
            "    timestamps.append(now)\\n"
            "    return True\\n",
            encoding="utf-8",
        )
    state["llm_calls"] = state.get("llm_calls", 0) + 2
    if "total_usage" in state:
        state["total_usage"]["input_tokens"] += 4000
        state["total_usage"]["cached_input_tokens"] += 28000
        state["total_usage"]["output_tokens"] += 60
        state["total_usage"]["reasoning_tokens"] += 10
    state_file.write_text(json.dumps(state), encoding="utf-8")
elif args.cmd == "shutdown":
    state["shutdown_requested"] = True
    state_file.write_text(json.dumps(state), encoding="utf-8")
""",
    )
    return daemon_script, agd_script


class LiveAbEvalTests(unittest.TestCase):
    def test_create_ab_workspaces_clean_git_and_450_line_tests(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            alpha, beta = create_ab_workspaces(Path(tmp))

            # Clean HEAD & git worktree support in both repos
            for repo in (alpha, beta):
                status = subprocess.check_output(
                    ["git", "-C", str(repo), "status", "--porcelain"], text=True
                ).strip()
                self.assertEqual(status, "")
                head = subprocess.check_output(
                    ["git", "-C", str(repo), "rev-parse", "HEAD"], text=True
                ).strip()
                self.assertEqual(len(head), 40)

            wt_dir = Path(tmp) / "alpha_wt"
            subprocess.run(
                ["git", "-C", str(alpha), "worktree", "add", str(wt_dir)],
                check=True,
                capture_output=True,
                text=True,
            )
            self.assertTrue((wt_dir / "parser.py").is_file())

            # Initially failing with >= 400 log lines (~36 KB)
            proc_alpha = subprocess.run(
                [sys.executable, str(alpha / "run_tests.py")],
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc_alpha.returncode, 1)
            alpha_lines = proc_alpha.stdout.splitlines()
            self.assertGreaterEqual(len(alpha_lines), 450)
            self.assertGreater(len(proc_alpha.stdout), 25_000)
            self.assertIn("[FAIL 225/450]", proc_alpha.stdout)

            proc_beta = subprocess.run(
                [sys.executable, str(beta / "run_tests.py")],
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc_beta.returncode, 1)
            beta_lines = proc_beta.stdout.splitlines()
            self.assertGreaterEqual(len(beta_lines), 450)
            self.assertGreater(len(proc_beta.stdout), 25_000)
            self.assertIn("[FAIL 240/450]", proc_beta.stdout)

            # Fix both and verify exit 0
            (alpha / "parser.py").write_text(
                "import csv\n\ndef parse_csv_row(line: str) -> list[str]:\n"
                "    return [cell.strip() for cell in next(csv.reader([line]))]\n",
                encoding="utf-8",
            )
            (beta / "limiter.py").write_text(
                "def allow_request(timestamps: list[float], now: float, window: float, limit: int) -> bool:\n"
                "    recent = [t for t in timestamps if now - t < window]\n"
                "    timestamps[:] = recent\n"
                "    if len(recent) >= limit:\n"
                "        return False\n"
                "    timestamps.append(now)\n"
                "    return True\n",
                encoding="utf-8",
            )
            self.assertEqual(
                subprocess.run([sys.executable, str(alpha / "run_tests.py")], capture_output=True).returncode,
                0,
            )
            self.assertEqual(
                subprocess.run([sys.executable, str(beta / "run_tests.py")], capture_output=True).returncode,
                0,
            )

    def test_parse_agy_tool_calls(self) -> None:
        raw = (
            "Checking parser now.\n"
            '<agd_tool_call>{"id":"call_a","name":"read_file","arguments":{"path":"repo_alpha/parser.py"}}</agd_tool_call>\n'
            '<agd_tool_call>```json\n{"name":"run_cmd","arguments":"{\\"command\\":\\"python3 run_tests.py\\"}"}\n```</agd_tool_call>'
        )
        text, calls = parse_agy_tool_calls(raw)
        self.assertEqual(text, "Checking parser now.")
        self.assertEqual(len(calls), 2)
        self.assertEqual(calls[0], {"id": "call_a", "name": "read_file", "arguments": {"path": "repo_alpha/parser.py"}})
        self.assertEqual(calls[1]["id"], "agy_call_2")
        self.assertEqual(calls[1]["name"], "run_cmd")
        self.assertEqual(calls[1]["arguments"], {"command": "python3 run_tests.py"})

        plain, empty_calls = parse_agy_tool_calls("All checks pass.")
        self.assertEqual(plain, "All checks pass.")
        self.assertEqual(empty_calls, [])

    def test_net_payload_and_equivalent_costs(self) -> None:
        self.assertEqual(compute_net_payload_tokens(12000, 3000, 15000, num_calls=1), 0)
        self.assertEqual(compute_net_payload_tokens(20000, 40000, 15000, num_calls=3), 15000)
        self.assertEqual(compute_net_payload_tokens(1000, 1000, 5000, num_calls=2), 0)

        # Uncached calculation (cache_read_tokens=0)
        costs_uncached = compute_equivalent_costs(
            net_payload_tokens=1_000_000,
            output_tokens=500_000,
        )
        self.assertAlmostEqual(costs_uncached["gemini-2.5-flash-lite"]["cost_usd"], 0.10 + 0.20)
        self.assertAlmostEqual(costs_uncached["gemini-2.5-flash"]["cost_usd"], 0.30 + 1.25)
        self.assertAlmostEqual(costs_uncached["claude-sonnet-4-6"]["cost_usd"], 3.00 + 7.50)

        # Blended calculation with 50% observed cache read ratio
        costs_cached = compute_equivalent_costs(
            net_payload_tokens=1_000_000,
            output_tokens=1_000_000,
            cache_read_tokens=500_000,
            gross_prompt_tokens=1_000_000,
        )
        self.assertEqual(set(costs_cached.keys()), set(MODEL_PRICING_PER_MTOK.keys()))
        # 500k uncached * $3.00/M + 500k cached * $0.30/M + 1M output * $15.00/M = 1.50 + 0.15 + 15.00 = 16.65
        self.assertAlmostEqual(costs_cached["claude-sonnet-4-6"]["cost_usd"], 16.65)
        self.assertAlmostEqual(costs_cached["claude-sonnet-4-6"]["uncached_cost_usd"], 18.00)

    def test_extract_agd_usage_totals_fallback_when_missing(self) -> None:
        totals_missing = extract_agd_usage_totals({"continuum_idle": True}, wrapper_baseline_tokens=15000)
        self.assertEqual(totals_missing.llm_calls, 0)
        self.assertEqual(totals_missing.net_payload_tokens, 0)

        totals_present = extract_agd_usage_totals(
            {
                "continuum_idle": True,
                "llm_calls": 4,
                "total_usage": {
                    "input_tokens": 10000,
                    "cached_input_tokens": 60000,
                    "output_tokens": 200,
                    "reasoning_tokens": 50,
                },
            },
            wrapper_baseline_tokens=15000,
        )
        self.assertEqual(totals_present.llm_calls, 4)
        self.assertEqual(totals_present.gross_prompt_tokens, 70000)
        self.assertEqual(totals_present.net_payload_tokens, 10000)
        self.assertEqual(totals_present.output_tokens, 200)
        self.assertEqual(totals_present.thinking_tokens, 50)

    def test_mocked_end_to_end_arms_and_cli(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            bin_dir = tmp_path / "bin"
            bin_dir.mkdir()
            agy_log = tmp_path / "agy_calls.jsonl"
            fake_agy = _make_fake_agy(bin_dir, agy_log)
            fake_daemon, fake_agd = _make_fake_daemon_and_agd(bin_dir, include_total_usage=True)

            cal = calibrate_agy_wrapper(str(fake_agy), "gemini-3.8-flash-low")
            self.assertEqual(cal["wrapper_baseline_tokens"], 15000)

            ws_a = tmp_path / "ws_a"
            create_ab_workspaces(ws_a)
            arm_a = run_linear_arm(
                agy_bin=str(fake_agy),
                model="gemini-3.8-flash-low",
                workspace_root=ws_a,
                wrapper_baseline_tokens=cal["wrapper_baseline_tokens"],
            )
            self.assertTrue(arm_a["verification"]["both_passed"])
            self.assertGreater(arm_a["usage"]["llm_calls"], 0)
            self.assertGreater(arm_a["usage"]["net_payload_tokens"], 0)

            # Verify every agy call cleaned its conversation_id
            events = [json.loads(line) for line in agy_log.read_text(encoding="utf-8").splitlines()]
            calls = [e for e in events if e["action"] == "call"]
            cleans = [e for e in events if e["action"] == "clean"]
            self.assertEqual(len(calls), len(cleans))

            ws_b = tmp_path / "ws_b"
            create_ab_workspaces(ws_b)
            arm_b = run_agd_arm(
                agd_bin=fake_agd,
                daemon_bin=fake_daemon,
                agy_bin=str(fake_agy),
                model="gemini-3.8-flash-low",
                workspace_root=ws_b,
                wrapper_baseline_tokens=cal["wrapper_baseline_tokens"],
            )
            self.assertTrue(arm_b["verification"]["both_passed"])
            self.assertEqual(arm_b["usage"]["llm_calls"], 6)
            self.assertEqual(arm_b["usage"]["net_payload_tokens"], 6000)

            # Also test Arm B with mock missing `total_usage`
            bin_dir_fallback = tmp_path / "bin_fallback"
            bin_dir_fallback.mkdir()
            fb_daemon, fb_agd = _make_fake_daemon_and_agd(bin_dir_fallback, include_total_usage=False)
            ws_b2 = tmp_path / "ws_b2"
            create_ab_workspaces(ws_b2)
            arm_b_fb = run_agd_arm(
                agd_bin=fb_agd,
                daemon_bin=fb_daemon,
                agy_bin=str(fake_agy),
                model="gemini-3.8-flash-low",
                workspace_root=ws_b2,
                wrapper_baseline_tokens=cal["wrapper_baseline_tokens"],
            )
            self.assertTrue(arm_b_fb["verification"]["both_passed"])
            self.assertEqual(arm_b_fb["usage"]["net_payload_tokens"], 0)

            # Test CLI + output-json + markdown report
            out_json = tmp_path / "out" / "ab_report.json"
            rc = main(
                [
                    "--agd-bin",
                    str(fake_agd),
                    "--daemon-bin",
                    str(fake_daemon),
                    "--agy-bin",
                    str(fake_agy),
                    "--model",
                    "gemini-3.8-flash-low",
                    "--output-json",
                    str(out_json),
                ]
            )
            self.assertEqual(rc, 0)
            self.assertTrue(out_json.is_file())
            loaded = json.loads(out_json.read_text(encoding="utf-8"))
            md = format_markdown_report(loaded)
            self.assertIn("Arm A (LinearTranscript)", md)
            self.assertIn("Arm B (CacheAwarePresent)", md)
            self.assertIn("claude-sonnet-4-6", md)


if __name__ == "__main__":
    unittest.main()
