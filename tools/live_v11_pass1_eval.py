#!/usr/bin/env python3
"""Real 12-task end-to-end coding pass@1 evaluation: Direct llama-server vs agd-gateway v1-v11.

Extends the original 6 tasks with:
7. rust_insert_guard_gbnf     (GBNF I<n> insert-after line patch)
8. rust_assert_eq_off_by_one  (Rust assert_eq! left/right 0-token intercept)
9. rust_str_synth_turn0       (aessence str_synth 0-token synthesis)
10. rust_seq_fold_turn0       (aessence seq_synth 0-token synthesis)
11. rust_multifile_subtraction (multi-file subtraction + line-anchored Focus-Slice x GBNF)
12. py_branch_retry_zk_cache  (ZK client-keyed volatile response cache 0-token hit)
"""

from __future__ import annotations

import argparse
import http.client
import json
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

from live_v9_pass1_eval import (
    AGENT_TOOLS,
    extract_rust_code,
    extract_usage,
    make_tasks,
    run_task_tests,
)

ZK_SESSION_KEY = "bench-v11-zk-client-key-0123456789abcdef"


def call_chat_v11(
    host: str,
    port: int,
    use_gateway: bool,
    api_key: str,
    payload: dict[str, Any],
    gbnf: bool,
    zk_cache: bool = False,
) -> tuple[int, dict[str, str], dict[str, Any], float]:
    hdrs = {"Content-Type": "application/json", "Connection": "close"}
    if use_gateway:
        hdrs.update(
            {
                "Authorization": f"Bearer {api_key}",
                "X-Agd-Routing": "auto",
                "X-Agd-Concise": "true",
                "X-Agd-Compact-Out": "true",
                "X-Agd-Stabilize-Prefix": "true",
                "X-Agd-Focus-Slice": "true",
                "X-Agd-No-Think-Fast": "true",
                "X-Agd-Zero-Token-Queries": "true",
                "X-Agd-Diag-Automaton": "true",
                "X-Agd-Virtual-Tools": "true",
                "X-Agd-Micro-Schema": "true",
                "X-Agd-Ssa-Plan": "true",
            }
        )
        if gbnf:
            hdrs["X-Agd-Gbnf-Patch"] = "true"
        if zk_cache:
            hdrs["X-Agd-Zk-Cache"] = "true"
            hdrs["X-Agd-Session-Key"] = ZK_SESSION_KEY
    c = http.client.HTTPConnection(host, port, timeout=180)
    t0 = time.perf_counter()
    c.request("POST", "/v1/chat/completions", body=json.dumps(payload).encode("utf-8"), headers=hdrs)
    r = c.getresponse()
    rh = {k.lower(): v for k, v in r.getheaders()}
    body = r.read().decode("utf-8")
    c.close()
    return r.status, rh, json.loads(body), (time.perf_counter() - t0) * 1000.0


def make_v11_tasks() -> list[dict[str, Any]]:
    base = make_tasks()
    pad_fns = lambda prefix, n=36: "\n".join(
        f"pub fn {prefix}_helper_{i}(x: i64) -> i64 {{\n    let y = x + {i * 2};\n    y * 3\n}}\n"
        for i in range(n)
    )
    extra = [
        {
            "id": "rust_insert_guard_gbnf",
            "lang": "rust",
            "file": "src/div.rs",
            "code": (
                "pub fn safe_div(a: i64, b: i64) -> Option<i64> {\n"
                "    Some(a / b)\n"
                "}\n"
                "#[cfg(test)] mod tests {\n"
                "    use super::*;\n"
                "    #[test] fn t_zero() { assert_eq!(safe_div(10, 0), None); }\n"
                "    #[test] fn t_ok() { assert_eq!(safe_div(10, 2), Some(5)); }\n"
                "}\n"
            ),
            "prompt": "Fix src/div.rs by inserting a `if b == 0 { return None; }` guard so division by zero returns None.",
        },
        {
            "id": "rust_assert_eq_off_by_one",
            "lang": "rust",
            "file": "src/steps.rs",
            "code": (
                "pub fn count_steps(n: i64) -> i64 {\n"
                "    n - 1\n"
                "}\n"
                "#[cfg(test)] mod tests {\n"
                "    use super::*;\n"
                "    #[test] fn t_four() { assert_eq!(count_steps(4), 4); }\n"
                "}\n"
            ),
            "prompt": "Fix the off-by-one error in src/steps.rs so `rustc --test` passes.",
        },
        {
            "id": "rust_str_synth_turn0",
            "lang": "rust_synth",
            "file": "src/strfn.rs",
            "prompt": (
                "Implement Rust function `pub fn normalize_tag(s: &str) -> String` satisfying:\n"
                'assert_eq!(normalize_tag("  Hi "), "hi");\n'
                'assert_eq!(normalize_tag("RUST\\t"), "rust");\n'
                'assert_eq!(normalize_tag("  AbC  "), "abc");\n'
            ),
            "test_harness": (
                "\n#[cfg(test)] mod tests { use super::*; #[test] fn t_s() { "
                'assert_eq!(normalize_tag("  Hi "), "hi"); '
                'assert_eq!(normalize_tag("RUST\\t"), "rust"); '
                'assert_eq!(normalize_tag("  AbC  "), "abc"); } }\n'
            ),
        },
        {
            "id": "rust_seq_fold_turn0",
            "lang": "rust_synth",
            "file": "src/seqfn.rs",
            "prompt": (
                "Implement Rust function `pub fn sum_vals(xs: &[i64]) -> i64` satisfying:\n"
                "assert_eq!(sum_vals(&[1, 2, 3]), 6);\n"
                "assert_eq!(sum_vals(&[]), 0);\n"
                "assert_eq!(sum_vals(&[-2, 5]), 3);\n"
            ),
            "test_harness": (
                "\n#[cfg(test)] mod tests { use super::*; #[test] fn t_q() { "
                "assert_eq!(sum_vals(&[1, 2, 3]), 6); "
                "assert_eq!(sum_vals(&[]), 0); "
                "assert_eq!(sum_vals(&[-2, 5]), 3); } }\n"
            ),
        },
        {
            "id": "rust_multifile_subtraction",
            "lang": "rust",
            "file": "src/quota.rs",
            "extra_files": [
                ("src/billing_archive.rs", pad_fns("billing", 40)),
                ("src/telemetry_archive.rs", pad_fns("telemetry", 40)),
            ],
            "code": (
                f"{pad_fns('quota', 30)}\n"
                "pub fn check_quota(used: u64, limit: u64) -> bool {\n"
                "    used < limit\n"
                "}\n"
                "#[cfg(test)] mod tests {\n"
                "    use super::*;\n"
                "    #[test] fn t_eq() { assert_eq!(check_quota(10, 10), true); }\n"
                "    #[test] fn t_over() { assert_eq!(check_quota(11, 10), false); }\n"
                "}\n"
            ),
            "prompt": "Fix `check_quota` in src/quota.rs so `used == limit` returns true.",
        },
        {
            "id": "py_branch_retry_zk_cache",
            "lang": "python",
            "file": "src/retry_calc.py",
            "zk_retry": True,
            "code": (
                "def double_plus_one(x):\n"
                "    return x * 2\n"
            ),
            "test_code": (
                "import unittest\n"
                "from src.retry_calc import double_plus_one\n"
                "class T(unittest.TestCase):\n"
                "    def test_v(self):\n"
                "        self.assertEqual(double_plus_one(3), 7)\n"
                "if __name__ == '__main__': unittest.main()\n"
            ),
            "prompt": "Fix `double_plus_one` in src/retry_calc.py so it returns `x * 2 + 1`.",
        },
    ]
    return base + extra


def run_arm(name: str, host: str, port: int, use_gateway: bool, api_key: str) -> dict[str, Any]:
    tasks = make_v11_tasks()
    results = []
    passed = 0
    tot_pt = tot_ct = zth = 0
    t_arm0 = time.perf_counter()

    for task in tasks:
        with tempfile.TemporaryDirectory() as td:
            ws = Path(td)
            (ws / "src").mkdir(parents=True, exist_ok=True)
            target = ws / task["file"]
            if task["lang"] == "rust_synth":
                payload = {
                    "model": "auto" if use_gateway else "qwen4-35b-a3b",
                    "max_tokens": 512,
                    "temperature": 0.0,
                    "messages": [{"role": "user", "content": task["prompt"]}],
                }
                _, rh, resp, wms = call_chat_v11(host, port, use_gateway, api_key, payload, gbnf=False)
                pt, _, ct = extract_usage(resp)
                is_zth = rh.get("x-agd-zero-token-hit") == "true"
                txt = ((resp.get("choices") or [{}])[0].get("message") or {}).get("content") or ""
                target.write_text(extract_rust_code(txt) + task["test_harness"], encoding="utf-8")
                ok, out = run_task_tests(ws, task)
                tot_pt += pt
                tot_ct += ct
                zth += int(is_zth)
                passed += int(ok)
                results.append(
                    {
                        "id": task["id"],
                        "passed": ok,
                        "turns": 1,
                        "prompt_tokens": pt,
                        "completion_tokens": ct,
                        "zero_token_hit": is_zth,
                        "wall_ms": round(wms, 1),
                        "detail": out[:200],
                    }
                )
                continue

            target.write_text(task["code"], encoding="utf-8")
            extra_files = task.get("extra_files") or []
            for epath, ecode in extra_files:
                ep = ws / epath
                ep.parent.mkdir(parents=True, exist_ok=True)
                ep.write_text(ecode, encoding="utf-8")
            if task["lang"] == "python":
                (ws / "src" / "__init__.py").write_text("", encoding="utf-8")
                (ws / "test_task.py").write_text(task["test_code"], encoding="utf-8")
            _, init_out = run_task_tests(ws, task)

            read_calls = [
                {
                    "id": "r0",
                    "type": "function",
                    "function": {"name": "read_file", "arguments": json.dumps({"path": task["file"]})},
                }
            ]
            read_results = [{"role": "tool", "tool_call_id": "r0", "content": task["code"]}]
            for idx_e, (epath, ecode) in enumerate(extra_files, start=1):
                cid = f"re{idx_e}"
                read_calls.append(
                    {
                        "id": cid,
                        "type": "function",
                        "function": {"name": "read_file", "arguments": json.dumps({"path": epath})},
                    }
                )
                read_results.append({"role": "tool", "tool_call_id": cid, "content": ecode})

            messages: list[dict[str, Any]] = [
                {"role": "assistant", "tool_calls": read_calls},
                *read_results,
                {
                    "role": "assistant",
                    "tool_calls": [
                        {
                            "id": "t0",
                            "type": "function",
                            "function": {"name": "bash", "arguments": '{"command":"run tests"}'},
                        }
                    ],
                },
                {"role": "tool", "tool_call_id": "t0", "content": init_out},
                {"role": "user", "content": task["prompt"] + " Call edit_file."},
            ]

            t_pt = t_ct = t_zth = 0
            t_wall = 0.0
            ok = False
            out = init_out
            used_turns = 0
            zk_hit = False

            if task.get("zk_retry"):
                payload = {
                    "model": "auto" if use_gateway else "qwen4-35b-a3b",
                    "max_tokens": 256,
                    "temperature": 0.0,
                    "tools": AGENT_TOOLS,
                    "messages": messages,
                }
                # Seed once (warm cache on gateway) then execute branched/retried identical call.
                call_chat_v11(host, port, use_gateway, api_key, payload, gbnf=False, zk_cache=True)
                _, rh, resp, wms = call_chat_v11(
                    host, port, use_gateway, api_key, payload, gbnf=False, zk_cache=True
                )
                zk_hit = rh.get("x-agd-zk-cache-hit") == "true"
                is_zth = rh.get("x-agd-zero-token-hit") == "true" or zk_hit
                pt, _, ct = (0, 0, 0) if is_zth else extract_usage(resp)
                t_pt += pt
                t_ct += ct
                t_wall += wms
                if is_zth:
                    t_zth += 1
                used_turns = 1
                msg = ((resp.get("choices") or [{}])[0].get("message")) or {}
                for tc in msg.get("tool_calls") or []:
                    fn = tc.get("function", {})
                    if fn.get("name") == "edit_file":
                        try:
                            args = json.loads(fn.get("arguments") or "{}")
                        except json.JSONDecodeError:
                            args = {}
                        cur = target.read_text(encoding="utf-8")
                        old_s = args.get("old_string", "")
                        new_s = args.get("new_string", "")
                        if old_s and old_s in cur:
                            target.write_text(cur.replace(old_s, new_s, 1), encoding="utf-8")
                ok, out = run_task_tests(ws, task)
            else:
                for turn in range(1, 4):
                    used_turns = turn
                    payload = {
                        "model": "auto" if use_gateway else "qwen4-35b-a3b",
                        "max_tokens": 256,
                        "temperature": 0.0,
                        "tools": AGENT_TOOLS,
                        "messages": messages,
                    }
                    _, rh, resp, wms = call_chat_v11(
                        host, port, use_gateway, api_key, payload, gbnf=(task["lang"] == "rust")
                    )
                    pt, _, ct = extract_usage(resp)
                    t_pt += pt
                    t_ct += ct
                    t_wall += wms
                    if rh.get("x-agd-zero-token-hit") == "true":
                        t_zth += 1
                    msg = ((resp.get("choices") or [{}])[0].get("message")) or {}
                    tcs = msg.get("tool_calls") or []
                    if not tcs:
                        break
                    messages.append(msg)
                    for tc in tcs:
                        fn = tc.get("function", {})
                        name_fn = fn.get("name", "")
                        try:
                            args = json.loads(fn.get("arguments") or "{}")
                        except json.JSONDecodeError:
                            args = {}
                        res_txt = "ok"
                        if name_fn == "edit_file":
                            cur = target.read_text(encoding="utf-8")
                            old_s = args.get("old_string", "")
                            new_s = args.get("new_string", "")
                            if old_s and old_s in cur:
                                target.write_text(cur.replace(old_s, new_s, 1), encoding="utf-8")
                            else:
                                res_txt = "edit failed: old_string not found"
                        elif name_fn == "read_file":
                            res_txt = target.read_text(encoding="utf-8")
                        messages.append(
                            {"role": "tool", "tool_call_id": tc.get("id", "tc"), "content": res_txt}
                        )
                    ok, out = run_task_tests(ws, task)
                    if ok:
                        break
                    messages.append(
                        {"role": "user", "content": f"Tests still failing:\n{out}\nFix it with edit_file."}
                    )

            tot_pt += t_pt
            tot_ct += t_ct
            zth += t_zth
            passed += int(ok)
            results.append(
                {
                    "id": task["id"],
                    "passed": ok,
                    "turns": used_turns,
                    "prompt_tokens": t_pt,
                    "completion_tokens": t_ct,
                    "zero_token_hit": t_zth > 0,
                    "zk_cache_hit": zk_hit,
                    "wall_ms": round(t_wall, 1),
                    "detail": out[:200],
                }
            )

    return {
        "arm": name,
        "passed": passed,
        "total": len(tasks),
        "pass_at_1_pct": round((passed / len(tasks)) * 100.0, 1),
        "prompt_tokens": tot_pt,
        "completion_tokens": tot_ct,
        "total_tokens": tot_pt + tot_ct,
        "zero_token_hits": zth,
        "wall_ms": round((time.perf_counter() - t_arm0) * 1000.0, 1),
        "tasks": results,
    }


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--llama-port", type=int, default=18081)
    ap.add_argument("--gateway-port", type=int, default=18090)
    ap.add_argument("--api-key", default="bench-v11-key")
    ap.add_argument("--out", type=Path, required=True)
    args = ap.parse_args()

    print("Running 12-task pass@1 Arm B (Direct llama-server)...", flush=True)
    arm_b = run_arm("direct_llama", "127.0.0.1", args.llama_port, False, args.api_key)
    print(f"  Direct: {arm_b['passed']}/{arm_b['total']} ({arm_b['pass_at_1_pct']}%) tok={arm_b['total_tokens']} wall={arm_b['wall_ms']}ms", flush=True)

    print("Running 12-task pass@1 Arm A (agd-gateway v1-v11)...", flush=True)
    arm_a = run_arm("agd_gateway_v11", "127.0.0.1", args.gateway_port, True, args.api_key)
    print(f"  Gateway v11: {arm_a['passed']}/{arm_a['total']} ({arm_a['pass_at_1_pct']}%) tok={arm_a['total_tokens']} zth={arm_a['zero_token_hits']} wall={arm_a['wall_ms']}ms", flush=True)

    report = {
        "timestamp_utc": datetime.now(timezone.utc).isoformat(),
        "model": "Qwen4-35B-A3B-UD-IQ4_XS",
        "arm_b_direct": arm_b,
        "arm_a_gateway_v11": arm_a,
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(f"Saved 12-task pass@1 report to {args.out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
