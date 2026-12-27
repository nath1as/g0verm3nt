#!/usr/bin/env python3
"""Real 6-task end-to-end coding pass@1 evaluation: Direct llama-server vs agd-gateway v1-v10.

Includes real-harness 2-message lookback zero-token fixes, GBNF D<n> line deletion,
statement-level Rust syntax guard, micro-schema compaction, and Flat-SSA abstention.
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


def call_chat_v10(
    host: str, port: int, use_gateway: bool, api_key: str, payload: dict[str, Any], gbnf: bool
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
    c = http.client.HTTPConnection(host, port, timeout=180)
    t0 = time.perf_counter()
    c.request("POST", "/v1/chat/completions", body=json.dumps(payload).encode("utf-8"), headers=hdrs)
    r = c.getresponse()
    rh = {k.lower(): v for k, v in r.getheaders()}
    body = r.read().decode("utf-8")
    c.close()
    return r.status, rh, json.loads(body), (time.perf_counter() - t0) * 1000.0


def run_arm(name: str, host: str, port: int, use_gateway: bool, api_key: str) -> dict[str, Any]:
    tasks = make_tasks()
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
                _, rh, resp, wms = call_chat_v10(host, port, use_gateway, api_key, payload, gbnf=False)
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
            if task["lang"] == "python":
                (ws / "src" / "__init__.py").write_text("", encoding="utf-8")
                (ws / "test_task.py").write_text(task["test_code"], encoding="utf-8")
            _, init_out = run_task_tests(ws, task)

            messages: list[dict[str, Any]] = [
                {
                    "role": "assistant",
                    "tool_calls": [
                        {
                            "id": "r0",
                            "type": "function",
                            "function": {"name": "read_file", "arguments": json.dumps({"path": task["file"]})},
                        }
                    ],
                },
                {"role": "tool", "tool_call_id": "r0", "content": task["code"]},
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
            for turn in range(1, 4):
                used_turns = turn
                payload = {
                    "model": "auto" if use_gateway else "qwen4-35b-a3b",
                    "max_tokens": 256,
                    "temperature": 0.0,
                    "tools": AGENT_TOOLS,
                    "messages": messages,
                }
                _, rh, resp, wms = call_chat_v10(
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
                messages.append({"role": "user", "content": f"Tests still failing:\n{out}\nFix it with edit_file."})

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
    ap.add_argument("--api-key", default="bench-v10-key")
    ap.add_argument("--out", type=Path, required=True)
    args = ap.parse_args()

    print("Running pass@1 Arm B (Direct llama-server)...", flush=True)
    arm_b = run_arm("direct_llama", "127.0.0.1", args.llama_port, False, args.api_key)
    print(f"  Direct: {arm_b['passed']}/{arm_b['total']} ({arm_b['pass_at_1_pct']}%) tok={arm_b['total_tokens']} wall={arm_b['wall_ms']}ms", flush=True)

    print("Running pass@1 Arm A (agd-gateway v1-v10)...", flush=True)
    arm_a = run_arm("agd_gateway_v10", "127.0.0.1", args.gateway_port, True, args.api_key)
    print(f"  Gateway v10: {arm_a['passed']}/{arm_a['total']} ({arm_a['pass_at_1_pct']}%) tok={arm_a['total_tokens']} zth={arm_a['zero_token_hits']} wall={arm_a['wall_ms']}ms", flush=True)

    report = {
        "timestamp_utc": datetime.now(timezone.utc).isoformat(),
        "model": "Qwen4-35B-A3B-UD-IQ4_XS",
        "arm_b_direct": arm_b,
        "arm_a_gateway_v10": arm_a,
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(f"Saved pass@1 report to {args.out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
