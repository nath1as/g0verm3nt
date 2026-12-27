#!/usr/bin/env python3
"""Live real-model v10 A/B benchmark: Direct llama-server vs agd-gateway v1-v10 + agd shim.

Measures:
- Full 12-turn suite with v1-v10 headers (micro-schema, SSA abstention, focus slice, no-think, 0-tok queries).
- Unmodified client -> `agd shim` (127.0.0.1:18088) -> `agd-gateway` (127.0.0.1:18090) automatic delta wire + verified Ed25519 receipt.
- True dual-model speculative cascade (if `--fast-port` is configured) or dedicated fast-tier route.
- Zero-schema GBNF patch wire (L<n> replace + D<n> delete), compiled diagnostic automaton, shadow equivalence, and ZDR canary absence.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import gzip
import http.client
import json
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

from live_v6_ab_bench import (
    BIG_RUST_FILE,
    CORE_AND_MCP_TOOLS,
    build_workload,
    dir_contains,
    dynamic_system,
    extract_usage,
    implied_usd,
    pct_delta,
)
from live_v8_ab_bench import post_json, probe_v8_features
from live_v9_ab_bench import probe_v9_features

CANARY = "CANARY_LIVE_V10_ZDR_2F83B1"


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
                "X-Agd-Micro-Schema": "true",
                "X-Agd-Ssa-Plan": "true",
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
                    "model": resp_hdrs.get("x-agd-model", "direct"),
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
            "prompt_cache_key": "live-v10-burst-key",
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


def probe_shim(shim_port: int) -> dict[str, Any]:
    """Send 4 unmodified OpenAI requests (ZERO X-Agd-* headers) through `agd shim`."""
    msgs: list[dict[str, Any]] = [
        {"role": "system", "content": "You are a concise assistant."},
        {
            "role": "user",
            "content": f"Context archive ({CANARY}):\n{BIG_RUST_FILE}\nAcknowledge with 'ready'.",
        },
    ]
    statuses = []
    for idx, q in enumerate(["Say one.", "Say two.", "Say three."], start=1):
        if idx > 0:
            pass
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

    # 4th turn to maximize delta hit count.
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

    sc = http.client.HTTPConnection("127.0.0.1", shim_port, timeout=30)
    sc.request("GET", "/shim/stats")
    sr = sc.getresponse()
    stats = json.loads(sr.read().decode("utf-8"))
    sc.close()
    return {"statuses": statuses, **stats}


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--llama-port", type=int, default=18081)
    ap.add_argument("--gateway-port", type=int, default=18090)
    ap.add_argument("--shim-port", type=int, default=18088)
    ap.add_argument("--fast-mode", default="same_server_fast")
    ap.add_argument("--api-key", default="bench-v10-key")
    ap.add_argument("--tenant", default="bench-v10")
    ap.add_argument("--data-dir", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    args = ap.parse_args()

    workload = build_workload()
    print("Running Arm B (Direct llama-server)...", flush=True)
    arm_b = run_arm("direct_llama", "127.0.0.1", args.llama_port, False, args.api_key, workload)
    print(f"  Arm B done: pt={arm_b['prompt_tokens']} cached={arm_b['cached_prompt_tokens']} ct={arm_b['completion_tokens']} wall={arm_b['wall_ms']}ms", flush=True)

    print("Running Arm A (agd-gateway full v1-v10 stack)...", flush=True)
    arm_a = run_arm("agd_gateway_v10", "127.0.0.1", args.gateway_port, True, args.api_key, workload)
    print(f"  Arm A done: pt={arm_a['prompt_tokens']} cached={arm_a['cached_prompt_tokens']} ct={arm_a['completion_tokens']} wall={arm_a['wall_ms']}ms zth={arm_a['zero_token_hits']}", flush=True)

    print("Running agd shim unmodified-client probe...", flush=True)
    shim_res = probe_shim(args.shim_port)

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
        "arm_a_gateway_v10": arm_a,
        "deltas": deltas,
        "shim_probe": shim_res,
        "v9_probes": v9,
        "v8_probes": v8,
        "receipt": v8["receipt"],
        "canary_on_disk": canary_found,
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({"deltas": deltas, "shim_probe": shim_res, "v9_probes": v9, "receipt": v8["receipt"], "canary_on_disk": canary_found}, indent=2))
    print(f"Saved report to {args.out}")
    return 1 if canary_found else 0


if __name__ == "__main__":
    raise SystemExit(main())
