#!/usr/bin/env python3
"""Live real-model A/B benchmark: Direct llama-server (Arm B) vs agd-gateway v1-v9 (Arm A).

Measures exact prompt/cached/uncached/completion tokens, wall time, wire bytes, zero-token hits,
SSE TTFT, zero-schema GBNF patch wire (compiled via rustc), PureFast no-think suppression,
goal-conditioned focus slicing, zero-token history queries, compiled diagnostic automaton,
virtual tool execution, zero-knowledge delta wire upload reduction, signed Ed25519 shadow
equivalence receipt, and ZDR canary absence on disk.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import gzip
import http.client
import json
import subprocess
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

from live_v6_ab_bench import (
    CORE_AND_MCP_TOOLS,
    build_workload,
    dir_contains,
    dynamic_system,
    extract_usage,
    implied_usd,
    pct_delta,
)
from live_v8_ab_bench import ZK_SESSION_KEY, post_json, probe_v8_features

CANARY = "CANARY_LIVE_V9_ZDR_8D12F4"


def run_arm(
    name: str,
    host: str,
    port: int,
    use_gateway: bool,
    api_key: str,
    workload: list[dict[str, Any]],
) -> dict[str, Any]:
    conn = http.client.HTTPConnection(host, port, timeout=180)
    turns: list[dict[str, Any]] = []
    tot_pt = tot_cached = tot_ct = tot_wire_in = tot_wire_out = zth = 0
    sse_ttft_ms = 0.0
    t_arm0 = time.perf_counter()

    base_headers = {"Content-Type": "application/json", "Connection": "keep-alive"}
    if use_gateway:
        base_headers.update(
            {
                "Authorization": f"Bearer {api_key}",
                "Accept-Encoding": "gzip",
                "Content-Encoding": "gzip",
                "X-Agd-Routing": "auto",
                "X-Agd-Concise": "true",
                "X-Agd-Compact-Out": "true",
                "X-Agd-Stabilize-Prefix": "true",
                "X-Agd-Epistemic-Guard": "true",
                "X-Agd-Auto-Propagate": "true",
                "X-Agd-Dedup-Calls": "true",
                "X-Agd-Tight-Output": "true",
                "X-Agd-Adaptive-Triage": "true",
                "X-Agd-Auto-Verify": "true",
                "X-Agd-Coherence-Gate": "true",
                "X-Agd-Prune-Tools": "true",
                "X-Agd-Prefix-Coalesce": "true",
                "X-Agd-Clarify-Ambiguous": "true",
                "X-Agd-Virtual-Tools": "true",
                "X-Agd-No-Think-Fast": "true",
                "X-Agd-Focus-Slice": "true",
                "X-Agd-Zero-Token-Queries": "true",
                "X-Agd-Diag-Automaton": "true",
            }
        )

    for item in workload:
        raw_body = json.dumps(item["body"]).encode("utf-8")
        headers = dict(base_headers)
        if use_gateway and not item["stream"]:
            send_body = gzip.compress(raw_body)
            headers["Content-Encoding"] = "gzip"
        else:
            send_body = raw_body
            headers.pop("Content-Encoding", None)
        if item["stream"]:
            headers["Connection"] = "close"
            headers.pop("Accept-Encoding", None)

        tot_wire_in += len(send_body)
        t0 = time.perf_counter()
        conn.request("POST", "/v1/chat/completions", body=send_body, headers=headers)
        resp = conn.getresponse()
        resp_hdrs = {k.lower(): v for k, v in resp.getheaders()}

        if item["stream"]:
            first_chunk_ms = None
            chunks = 0
            pt = cached = ct = 0
            raw_out = 0
            while True:
                line = resp.readline()
                if not line:
                    break
                raw_out += len(line)
                if line.startswith(b"data:") and first_chunk_ms is None:
                    first_chunk_ms = (time.perf_counter() - t0) * 1000.0
                if line.startswith(b"data: {"):
                    chunks += 1
                    try:
                        evt = json.loads(line[5:].strip())
                        ep, ec, eo = extract_usage(evt)
                        pt = max(pt, ep)
                        cached = max(cached, ec)
                        ct = max(ct, eo)
                    except json.JSONDecodeError:
                        pass
            wall_ms = (time.perf_counter() - t0) * 1000.0
            sse_ttft_ms = first_chunk_ms or wall_ms
            tot_wire_out += raw_out
            is_zth = resp_hdrs.get("x-agd-zero-token-hit") == "true"
            conn.close()
            conn = http.client.HTTPConnection(host, port, timeout=180)
            turns.append(
                {
                    "id": item["id"],
                    "status": resp.status,
                    "prompt_tokens": pt,
                    "cached_prompt_tokens": cached,
                    "completion_tokens": ct,
                    "wall_ms": round(wall_ms, 1),
                    "ttft_ms": round(sse_ttft_ms, 1),
                    "chunks": chunks,
                    "zero_token_hit": is_zth,
                }
            )
        else:
            raw_resp = resp.read()
            wall_ms = (time.perf_counter() - t0) * 1000.0
            tot_wire_out += len(raw_resp)
            if resp_hdrs.get("content-encoding") == "gzip":
                raw_resp = gzip.decompress(raw_resp)
            data = json.loads(raw_resp.decode("utf-8"))
            pt, cached, ct = extract_usage(data)
            is_zth = resp_hdrs.get("x-agd-zero-token-hit") == "true"
            if resp_hdrs.get("connection", "").lower() == "close":
                conn.close()
                conn = http.client.HTTPConnection(host, port, timeout=180)
            turns.append(
                {
                    "id": item["id"],
                    "status": resp.status,
                    "prompt_tokens": pt,
                    "cached_prompt_tokens": cached,
                    "completion_tokens": ct,
                    "wall_ms": round(wall_ms, 1),
                    "zero_token_hit": is_zth,
                    "route": resp_hdrs.get("x-agd-route", "direct"),
                    "virtual_hops": int(resp_hdrs.get("x-agd-virtual-hops", "0")),
                }
            )
        tot_pt += pt
        tot_cached += cached
        tot_ct += ct
        if is_zth:
            zth += 1

    conn.close()

    burst_body = json.dumps(
        {
            "model": "qwen4-35b-a3b",
            "max_tokens": 32,
            "temperature": 0.0,
            "prompt_cache_key": "live-v9-burst-key",
            "messages": [
                {"role": "system", "content": dynamic_system(10) + "\n" + ("Rule line.\n" * 60)},
                {"role": "user", "content": "Say ok"},
            ],
        }
    ).encode("utf-8")

    def one_burst(_: int) -> tuple[int, int, int, float]:
        bc = http.client.HTTPConnection(host, port, timeout=180)
        hdrs = {"Content-Type": "application/json", "Connection": "close"}
        if use_gateway:
            hdrs.update(
                {
                    "Authorization": f"Bearer {api_key}",
                    "X-Agd-Stabilize-Prefix": "true",
                    "X-Agd-Prefix-Coalesce": "true",
                    "X-Agd-No-Think-Fast": "true",
                }
            )
        bt0 = time.perf_counter()
        bc.request("POST", "/v1/chat/completions", body=burst_body, headers=hdrs)
        br = bc.getresponse()
        bdata = json.loads(br.read().decode("utf-8"))
        bc.close()
        bp, bca, bct = extract_usage(bdata)
        return bp, bca, bct, (time.perf_counter() - bt0) * 1000.0

    t_b0 = time.perf_counter()
    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as ex:
        burst_res = list(ex.map(one_burst, [0, 1]))
    burst_wall = (time.perf_counter() - t_b0) * 1000.0
    burst_pt = sum(x[0] for x in burst_res)
    burst_cached = sum(x[1] for x in burst_res)
    burst_ct = sum(x[2] for x in burst_res)
    tot_pt += burst_pt
    tot_cached += burst_cached
    tot_ct += burst_ct
    turns.append(
        {
            "id": "t10_parallel_cold_burst",
            "status": 200,
            "prompt_tokens": burst_pt,
            "cached_prompt_tokens": burst_cached,
            "completion_tokens": burst_ct,
            "wall_ms": round(burst_wall, 1),
            "zero_token_hit": False,
        }
    )

    total_wall_ms = (time.perf_counter() - t_arm0) * 1000.0
    uncached = max(0, tot_pt - tot_cached)
    return {
        "arm": name,
        "prompt_tokens": tot_pt,
        "cached_prompt_tokens": tot_cached,
        "uncached_prompt_tokens": uncached,
        "completion_tokens": tot_ct,
        "total_tokens": tot_pt + tot_ct,
        "wall_ms": round(total_wall_ms, 1),
        "wire_bytes_in": tot_wire_in,
        "wire_bytes_out": tot_wire_out,
        "zero_token_hits": zth,
        "sse_ttft_ms": round(sse_ttft_ms, 1),
        "implied_usd_gpt41mini": round(implied_usd(tot_pt, tot_cached, tot_ct, "gpt-4.1-mini"), 6),
        "implied_usd_claude_sonnet": round(implied_usd(tot_pt, tot_cached, tot_ct, "claude-sonnet-4-5"), 6),
        "turns": turns,
    }


def probe_v9_features(llama_port: int, gateway_port: int, api_key: str) -> dict[str, Any]:
    auth = {"Authorization": f"Bearer {api_key}"}

    # 1. Zero-schema GBNF line-patch wire vs direct OpenAI edit_file tool call.
    pricing_src = "\n".join(
        [
            "pub fn compute_discount(price: u64, pct: u64) -> u64 {",
            "    if pct > 100 {",
            "        return 0;",
            "    }",
            "    let raw = price * pct / 100;",
            "    let capped = raw.min(price);",
            "    price - capped",
            "}",
        ]
    ) + "\n"
    edit_req = {
        "model": "auto",
        "max_tokens": 192,
        "temperature": 0.0,
        "tools": [CORE_AND_MCP_TOOLS[0], CORE_AND_MCP_TOOLS[1]],
        "messages": [
            {
                "role": "assistant",
                "tool_calls": [
                    {
                        "id": "rf1",
                        "type": "function",
                        "function": {"name": "read_file", "arguments": '{"path":"src/pricing.rs"}'},
                    }
                ],
            },
            {"role": "tool", "tool_call_id": "rf1", "content": pricing_src},
            {
                "role": "user",
                "content": "Fix src/pricing.rs line 2 so pct >= 100 returns 0 instead of pct > 100.",
            },
        ],
    }
    st_db, _, resp_db, _ = post_json(
        "127.0.0.1", llama_port, "/v1/chat/completions", {**edit_req, "model": "qwen4-35b-a3b"}, {}
    )
    pt_db, _, ct_db = extract_usage(resp_db)
    st_ga, _, resp_ga, _ = post_json(
        "127.0.0.1",
        gateway_port,
        "/v1/chat/completions",
        edit_req,
        {**auth, "X-Agd-Routing": "auto", "X-Agd-Gbnf-Patch": "true"},
    )
    pt_ga, _, ct_ga = extract_usage(resp_ga)
    tcs = ((resp_ga.get("choices") or [{}])[0].get("message") or {}).get("tool_calls") or []
    patched_ok = False
    rustc_ok = False
    if tcs:
        args = json.loads(tcs[0]["function"]["arguments"])
        old_s = args.get("old_string", "")
        new_s = args.get("new_string", "")
        if old_s and old_s in pricing_src and "pct >= 100" in new_s:
            patched = pricing_src.replace(old_s, new_s, 1)
            patched_ok = True
            with tempfile.TemporaryDirectory() as td:
                src_p = Path(td) / "pricing.rs"
                src_p.write_text(patched, encoding="utf-8")
                rc = subprocess.run(
                    ["rustc", "--crate-type", "lib", str(src_p), "-o", str(Path(td) / "libpricing.rlib")],
                    capture_output=True,
                    text=True,
                    check=False,
                )
                rustc_ok = rc.returncode == 0

    # 2. Compiled diagnostic automaton (0 upstream tokens).
    diag_req = {
        "model": "auto",
        "tools": [CORE_AND_MCP_TOOLS[0], CORE_AND_MCP_TOOLS[1]],
        "messages": [
            {"role": "user", "content": "Run cargo test."},
            {
                "role": "tool",
                "content": (
                    "error[E0308]: mismatched types\n"
                    " --> src/config.rs:72:9\n"
                    "error[E0308]: mismatched types\n"
                    " --> src/server.rs:19:5\n"
                    "FAILED src/config.rs::test_parse_listen_port"
                ),
            },
        ],
    }
    t_da0 = time.perf_counter()
    st_da, rh_da, resp_da, _ = post_json(
        "127.0.0.1",
        gateway_port,
        "/v1/chat/completions",
        diag_req,
        {**auth, "X-Agd-Diag-Automaton": "true"},
    )
    da_ms = (time.perf_counter() - t_da0) * 1000.0
    da_zth = rh_da.get("x-agd-zero-token-hit") == "true"
    da_tcs = ((resp_da.get("choices") or [{}])[0].get("message") or {}).get("tool_calls") or []
    da_tool = da_tcs[0]["function"]["name"] if da_tcs else ""

    return {
        "gbnf_patch": {
            "direct_status": st_db,
            "direct_prompt_tokens": pt_db,
            "direct_completion_tokens": ct_db,
            "gateway_status": st_ga,
            "gateway_prompt_tokens": pt_ga,
            "gateway_completion_tokens": ct_ga,
            "prompt_tokens_pct": pct_delta(pt_db, pt_ga),
            "completion_tokens_pct": pct_delta(ct_db, ct_ga),
            "patched_ok": patched_ok,
            "rustc_ok": rustc_ok,
        },
        "diag_automaton": {
            "status": st_da,
            "zero_token_hit": da_zth,
            "wall_ms": round(da_ms, 2),
            "synthesized_tool": da_tool,
        },
    }


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--llama-port", type=int, default=18081)
    ap.add_argument("--gateway-port", type=int, default=18090)
    ap.add_argument("--api-key", default="bench-v9-key")
    ap.add_argument("--tenant", default="bench-v9")
    ap.add_argument("--data-dir", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    args = ap.parse_args()

    workload = build_workload()
    print("Running Arm B (Direct llama-server)...", flush=True)
    arm_b = run_arm("direct_llama", "127.0.0.1", args.llama_port, False, args.api_key, workload)
    print(f"  Arm B done: pt={arm_b['prompt_tokens']} cached={arm_b['cached_prompt_tokens']} ct={arm_b['completion_tokens']} wall={arm_b['wall_ms']}ms", flush=True)

    print("Running Arm A (agd-gateway full v1-v9 stack)...", flush=True)
    arm_a = run_arm("agd_gateway_v9", "127.0.0.1", args.gateway_port, True, args.api_key, workload)
    print(f"  Arm A done: pt={arm_a['prompt_tokens']} cached={arm_a['cached_prompt_tokens']} ct={arm_a['completion_tokens']} wall={arm_a['wall_ms']}ms zth={arm_a['zero_token_hits']}", flush=True)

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
        "arm_b_direct": arm_b,
        "arm_a_gateway_v9": arm_a,
        "deltas": deltas,
        "v9_probes": v9,
        "v8_probes": v8,
        "receipt": v8["receipt"],
        "canary_on_disk": canary_found,
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({"deltas": deltas, "v9_probes": v9, "v8_probes": v8, "canary_on_disk": canary_found}, indent=2))
    print(f"Saved report to {args.out}")
    return 1 if canary_found else 0


if __name__ == "__main__":
    raise SystemExit(main())
