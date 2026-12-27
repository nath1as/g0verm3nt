#!/usr/bin/env python3
"""Live real-model v11 A/B benchmark: Direct llama-server vs agd-gateway v1-v11 + agd shim.

Extends live_v10_ab_bench with:
- Unmodified client -> `agd shim` delta wire + ZK volatile response cache + real-time SSE + keep-alive stats
- Live GBNF `I<n>` insert-after probe (verified via `rustc --test`)
- Live streaming GBNF patch probe (returns SSE `tool_calls` delta)
- EndpointPerfTracker KV-affinity & throughput verification on multi-turn `t4`
- Signed Ed25519 receipt + zero canary on disk verification
"""

from __future__ import annotations

import argparse
import http.client
import json
import subprocess
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

from live_v6_ab_bench import (
    BIG_RUST_FILE,
    CORE_AND_MCP_TOOLS,
    build_workload,
    dir_contains,
    extract_usage,
    pct_delta,
)
from live_v8_ab_bench import post_json, probe_v8_features
from live_v9_ab_bench import probe_v9_features
from live_v10_ab_bench import run_arm

CANARY = "CANARY_LIVE_V11_ZDR_9C4A12"


def probe_gbnf_insert_and_sse(gateway_port: int, api_key: str) -> dict[str, Any]:
    src = (
        "pub fn safe_div(a: i64, b: i64) -> Option<i64> {\n"
        "    Some(a / b)\n"
        "}\n"
        "#[cfg(test)] mod tests {\n"
        "    use super::*;\n"
        "    #[test] fn t_zero() { assert_eq!(safe_div(10, 0), None); }\n"
        "    #[test] fn t_ok() { assert_eq!(safe_div(10, 2), Some(5)); }\n"
        "}\n"
    )
    payload = {
        "model": "auto",
        "max_tokens": 128,
        "temperature": 0.0,
        "tools": [CORE_AND_MCP_TOOLS[0], CORE_AND_MCP_TOOLS[1]],
        "messages": [
            {
                "role": "assistant",
                "tool_calls": [
                    {
                        "id": "r_div",
                        "type": "function",
                        "function": {"name": "read_file", "arguments": '{"path":"src/div.rs"}'},
                    }
                ],
            },
            {"role": "tool", "tool_call_id": "r_div", "content": src},
            {
                "role": "user",
                "content": "Fix src/div.rs by inserting `if b == 0 { return None; }` so division by zero returns None. Call edit_file.",
            },
        ],
    }
    hdrs = {
        "Authorization": f"Bearer {api_key}",
        "X-Agd-Routing": "auto",
        "X-Agd-Concise": "true",
        "X-Agd-Gbnf-Patch": "true",
        "X-Agd-No-Think-Fast": "true",
    }
    st, _, resp, wms = post_json("127.0.0.1", gateway_port, "/v1/chat/completions", payload, hdrs)
    pt, _, ct = extract_usage(resp)
    msg = ((resp.get("choices") or [{}])[0].get("message")) or {}
    tcs = msg.get("tool_calls") or []
    patched = src
    patched_ok = False
    rustc_ok = False
    for tc in tcs:
        fn = tc.get("function") or {}
        if fn.get("name") == "edit_file":
            try:
                args = json.loads(fn.get("arguments") or "{}")
            except json.JSONDecodeError:
                args = {}
            old_s = args.get("old_string", "")
            new_s = args.get("new_string", "")
            if old_s and old_s in patched:
                patched = patched.replace(old_s, new_s, 1)
                patched_ok = True
    if patched_ok:
        with tempfile.TemporaryDirectory() as td:
            f = Path(td) / "div.rs"
            f.write_text(patched, encoding="utf-8")
            proc = subprocess.run(
                ["rustc", "--test", str(f), "-o", str(Path(td) / "t_div")],
                capture_output=True,
                text=True,
            )
            if proc.returncode == 0:
                run_p = subprocess.run([str(Path(td) / "t_div")], capture_output=True, text=True)
                rustc_ok = run_p.returncode == 0

    # Also verify streaming GBNF emits valid tool_calls SSE.
    sse_payload = dict(payload)
    sse_payload["stream"] = True
    c = http.client.HTTPConnection("127.0.0.1", gateway_port, timeout=120)
    c.request(
        "POST",
        "/v1/chat/completions",
        body=json.dumps(sse_payload).encode("utf-8"),
        headers={**hdrs, "Content-Type": "application/json", "Connection": "close"},
    )
    sr = c.getresponse()
    sse_body = sr.read().decode("utf-8", errors="replace")
    c.close()
    sse_ok = sr.status == 200 and "tool_calls" in sse_body and "[DONE]" in sse_body

    return {
        "status": st,
        "prompt_tokens": pt,
        "completion_tokens": ct,
        "wall_ms": round(wms, 1),
        "patched_ok": patched_ok,
        "rustc_ok": rustc_ok,
        "streaming_gbnf_sse_ok": sse_ok,
    }


def probe_shim_v11(shim_port: int) -> dict[str, Any]:
    """Send 4 multi-turn requests + 1 identical retry + 1 SSE stream through `agd shim`."""
    msgs: list[dict[str, Any]] = [
        {"role": "system", "content": "You are a concise assistant."},
        {
            "role": "user",
            "content": f"Context archive ({CANARY}):\n{BIG_RUST_FILE}\nAcknowledge with 'ready'.",
        },
    ]
    statuses = []
    turn0_payload = {
        "model": "auto",
        "max_tokens": 16,
        "temperature": 0.0,
        "tools": CORE_AND_MCP_TOOLS,
        "messages": list(msgs),
    }
    for q in ["Say one.", "Say two.", "Say three."]:
        payload = {
            "model": "auto",
            "max_tokens": 16,
            "temperature": 0.0,
            "tools": CORE_AND_MCP_TOOLS,
            "messages": msgs,
        }
        st, _, data, _ = post_json("127.0.0.1", shim_port, "/v1/chat/completions", payload, {})
        statuses.append(st)
        reply = ((data.get("choices") or [{}])[0].get("message") or {"role": "assistant", "content": "ok"})
        msgs.append(reply)
        msgs.append({"role": "user", "content": q})

    st4, _, _, _ = post_json(
        "127.0.0.1",
        shim_port,
        "/v1/chat/completions",
        {
            "model": "auto",
            "max_tokens": 16,
            "temperature": 0.0,
            "tools": CORE_AND_MCP_TOOLS,
            "messages": msgs,
        },
        {},
    )
    statuses.append(st4)

    # Identical retry of Turn 0 -> should trigger ZK volatile response cache hit (<10 ms)!
    t0 = time.perf_counter()
    st_zk, rh_zk, _, _ = post_json("127.0.0.1", shim_port, "/v1/chat/completions", turn0_payload, {})
    zk_ms = (time.perf_counter() - t0) * 1000.0
    statuses.append(st_zk)

    # Live SSE stream pass-through through agd shim.
    sc_sse = http.client.HTTPConnection("127.0.0.1", shim_port, timeout=60)
    sse_req = json.dumps(
        {
            "model": "auto",
            "stream": True,
            "max_tokens": 16,
            "temperature": 0.0,
            "messages": [{"role": "user", "content": "Say stream ok."}],
        }
    ).encode("utf-8")
    t_s0 = time.perf_counter()
    sc_sse.request(
        "POST",
        "/v1/chat/completions",
        body=sse_req,
        headers={"Content-Type": "application/json", "Connection": "close"},
    )
    sr_sse = sc_sse.getresponse()
    first_ms = None
    sse_chunks = 0
    while True:
        ln = sr_sse.readline()
        if not ln:
            break
        if ln.startswith(b"data:"):
            if first_ms is None:
                first_ms = (time.perf_counter() - t_s0) * 1000.0
            sse_chunks += 1
    sc_sse.close()

    sc = http.client.HTTPConnection("127.0.0.1", shim_port, timeout=30)
    sc.request("GET", "/shim/stats")
    sr = sc.getresponse()
    stats = json.loads(sr.read().decode("utf-8"))
    sc.close()
    return {
        "statuses": statuses,
        "zk_retry_hit_hdr": rh_zk.get("x-agd-zk-cache-hit") == "true",
        "zk_retry_wall_ms": round(zk_ms, 2),
        "sse_status": sr_sse.status,
        "sse_ttft_ms": round(first_ms or 0.0, 1),
        "sse_chunks": sse_chunks,
        **stats,
    }


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--llama-port", type=int, default=18081)
    ap.add_argument("--gateway-port", type=int, default=18090)
    ap.add_argument("--shim-port", type=int, default=18088)
    ap.add_argument("--fast-mode", default="dual_model_inkling_2_mini")
    ap.add_argument("--api-key", default="bench-v11-key")
    ap.add_argument("--tenant", default="bench-v11")
    ap.add_argument("--data-dir", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    args = ap.parse_args()

    workload = build_workload()
    print("Running Arm B (Direct llama-server)...", flush=True)
    arm_b = run_arm("direct_llama", "127.0.0.1", args.llama_port, False, args.api_key, workload)
    print(f"  Arm B done: pt={arm_b['prompt_tokens']} cached={arm_b['cached_prompt_tokens']} ct={arm_b['completion_tokens']} wall={arm_b['wall_ms']}ms", flush=True)

    print("Running Arm A (agd-gateway full v1-v11 stack)...", flush=True)
    arm_a = run_arm("agd_gateway_v11", "127.0.0.1", args.gateway_port, True, args.api_key, workload)
    print(f"  Arm A done: pt={arm_a['prompt_tokens']} cached={arm_a['cached_prompt_tokens']} ct={arm_a['completion_tokens']} wall={arm_a['wall_ms']}ms zth={arm_a['zero_token_hits']}", flush=True)

    print("Running agd shim v11 probe (delta + ZK cache + SSE + keep-alive)...", flush=True)
    shim_res = probe_shim_v11(args.shim_port)

    print("Running v11 GBNF I<n> + streaming SSE probe...", flush=True)
    v11_gbnf = probe_gbnf_insert_and_sse(args.gateway_port, args.api_key)

    print("Running v9 + v8 feature probes...", flush=True)
    v9 = probe_v9_features(args.llama_port, args.gateway_port, args.api_key)
    v8 = probe_v8_features(args.llama_port, args.gateway_port, args.api_key, args.tenant)
    canary_found = dir_contains(args.data_dir, CANARY.encode("utf-8"))

    deltas = {
        "prompt_tokens_pct": pct_delta(arm_b["prompt_tokens"], arm_a["prompt_tokens"]),
        "uncached_prompt_tokens_pct": pct_delta(arm_b["uncached_prompt_tokens"], arm_a["uncached_prompt_tokens"]),
        "completion_tokens_pct": pct_delta(arm_b["completion_tokens"], arm_a["completion_tokens"]),
        "total_tokens_pct": pct_delta(arm_b["total_tokens"], arm_a["total_tokens"]),
        "wall_ms_pct": pct_delta(arm_b["wall_ms"], arm_a["wall_ms"]),
        "wire_bytes_in_pct": pct_delta(arm_b["wire_bytes_in"], arm_a["wire_bytes_in"]),
        "implied_usd_gpt41mini_pct": pct_delta(arm_b["implied_usd_gpt41mini"], arm_a["implied_usd_gpt41mini"]),
        "implied_usd_claude_sonnet_pct": pct_delta(arm_b["implied_usd_claude_sonnet"], arm_a["implied_usd_claude_sonnet"]),
    }

    report = {
        "timestamp_utc": datetime.now(timezone.utc).isoformat(),
        "model": "Qwen4-35B-A3B-UD-IQ4_XS",
        "fast_tier_mode": args.fast_mode,
        "arm_b_direct": arm_b,
        "arm_a_gateway_v11": arm_a,
        "deltas": deltas,
        "shim_probe": shim_res,
        "v11_gbnf_insert_sse": v11_gbnf,
        "v9_probes": v9,
        "v8_probes": v8,
        "receipt": v8["receipt"],
        "canary_on_disk": canary_found,
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({
        "deltas": deltas,
        "shim_probe": shim_res,
        "v11_gbnf_insert_sse": v11_gbnf,
        "v9_probes": v9,
        "receipt": v8["receipt"],
        "canary_on_disk": canary_found,
    }, indent=2))
    print(f"Saved report to {args.out}")
    return 1 if canary_found else 0


if __name__ == "__main__":
    raise SystemExit(main())
