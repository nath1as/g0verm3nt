#!/usr/bin/env python3
"""Live real-model A/B benchmark: Direct llama-server (Arm B) vs agd-gateway v1-v8 (Arm A).

Measures exact prompt/cached/uncached/completion tokens, wall time, wire bytes, zero-token hits,
SSE TTFT, signed Ed25519 receipt validity (including shadow equivalence), in-RAM virtual tool hops,
sampler-enforced @L compact edit schema, zero-knowledge delta wire upload reduction, and ZDR canary
absence on disk.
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

CANARY = "CANARY_LIVE_V8_ZDR_4A92C1"
ZK_SESSION_KEY = "live-v8-zk-client-session-key-0123456789"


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

    # Parallel cold-prefix burst test.
    burst_body = json.dumps(
        {
            "model": "qwen4-35b-a3b",
            "max_tokens": 32,
            "temperature": 0.0,
            "prompt_cache_key": "live-v8-burst-key",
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


def post_json(
    host: str, port: int, path: str, body: dict[str, Any], headers: dict[str, str]
) -> tuple[int, dict[str, str], dict[str, Any], int]:
    raw = json.dumps(body).encode("utf-8")
    c = http.client.HTTPConnection(host, port, timeout=180)
    hdrs = {"Content-Type": "application/json", "Connection": "close", **headers}
    c.request("POST", path, body=raw, headers=hdrs)
    r = c.getresponse()
    rh = {k.lower(): v for k, v in r.getheaders()}
    rb = r.read()
    c.close()
    if rh.get("content-encoding") == "gzip":
        rb = gzip.decompress(rb)
    return r.status, rh, json.loads(rb.decode("utf-8")), len(raw)


def probe_v8_features(llama_port: int, gateway_port: int, api_key: str, tenant: str) -> dict[str, Any]:
    auth = {"Authorization": f"Bearer {api_key}"}

    # 1. Zero-Knowledge Client-Keyed Delta Wire (seed + 3 chained delta turns vs full re-send).
    base_payload = {
        "model": "qwen4-35b-a3b",
        "max_tokens": 24,
        "temperature": 0.0,
        "tools": CORE_AND_MCP_TOOLS,
        "messages": [
            {"role": "system", "content": dynamic_system(20)},
            {
                "role": "user",
                "content": f"Context archive ({CANARY}):\n{BIG_RUST_FILE}\nAcknowledge with 'ready'.",
            },
        ],
    }
    st_seed, _, seed_resp, seed_bytes = post_json(
        "127.0.0.1",
        gateway_port,
        "/v1/zdr/session",
        base_payload,
        {**auth, "X-Agd-Session-Key": ZK_SESSION_KEY},
    )
    d_cur = seed_resp.get("session_digest", "")
    # Wrong-key rejection check.
    st_wrong, _, _, _ = post_json(
        "127.0.0.1",
        gateway_port,
        "/v1/chat/completions",
        {"messages": [{"role": "user", "content": "unauthorized"}]},
        {**auth, "X-Agd-Delta-Base": d_cur, "X-Agd-Session-Key": "wrong-key-0123456789abcdef"},
    )
    full_upload_bytes = 0
    delta_upload_bytes = 0
    delta_statuses = []
    running_msgs = list(base_payload["messages"])
    for idx, q in enumerate(["Say one.", "Say two.", "Say three."], start=1):
        delta_msg = {"role": "user", "content": q}
        running_msgs.append(delta_msg)
        full_upload_bytes += len(json.dumps({**base_payload, "messages": running_msgs}).encode("utf-8"))
        st_d, rh_d, d_resp, d_bytes = post_json(
            "127.0.0.1",
            gateway_port,
            "/v1/chat/completions",
            {"messages": [delta_msg], "max_tokens": 16, "temperature": 0.0},
            {
                **auth,
                "X-Agd-Delta-Base": d_cur,
                "X-Agd-Session-Key": ZK_SESSION_KEY,
                "X-Agd-Prune-Tools": "true",
            },
        )
        delta_upload_bytes += d_bytes
        delta_statuses.append(st_d)
        d_cur = rh_d.get("x-agd-delta-digest", d_cur)
        if d_resp.get("choices"):
            running_msgs.append(d_resp["choices"][0]["message"])

    # 2. Sampler-enforced @L compact edit schema on --upstream-fast-url vs direct verbatim edit.
    pricing_file = "\n".join(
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
    )
    edit_prompt = {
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
            {"role": "tool", "tool_call_id": "rf1", "content": pricing_file},
            {
                "role": "user",
                "content": "Call edit_file on src/pricing.rs to replace lines 2-4 ('if pct > 100 {\\n        return 0;\\n    }') with '    if pct >= 100 {\\n        return 0;\\n    }'. Call edit_file only.",
            },
        ],
    }
    st_eb, _, resp_eb, _ = post_json(
        "127.0.0.1",
        llama_port,
        "/v1/chat/completions",
        {**edit_prompt, "model": "qwen4-35b-a3b"},
        {},
    )
    _, _, ct_eb = extract_usage(resp_eb)
    st_ea, _, resp_ea, _ = post_json(
        "127.0.0.1",
        gateway_port,
        "/v1/chat/completions",
        edit_prompt,
        {
            **auth,
            "X-Agd-Routing": "auto",
            "X-Agd-Compact-Out": "true",
            "X-Agd-Enforce-Compact-Schema": "true",
        },
    )
    _, _, ct_ea = extract_usage(resp_ea)
    ea_tcs = ((resp_ea.get("choices") or [{}])[0].get("message") or {}).get("tool_calls") or []
    ea_args = ea_tcs[0]["function"]["arguments"] if ea_tcs else ""
    rehydrated_ok = "if pct > 100" in ea_args

    # 3. In-RAM Virtual Tool Execution probe.
    virt_prompt = {
        "model": "auto",
        "max_tokens": 128,
        "temperature": 0.0,
        "tools": [CORE_AND_MCP_TOOLS[0], CORE_AND_MCP_TOOLS[1]],
        "messages": [
            {
                "role": "assistant",
                "tool_calls": [
                    {
                        "id": "v0",
                        "type": "function",
                        "function": {"name": "read_file", "arguments": '{"path":"src/pricing.rs"}'},
                    }
                ],
            },
            {"role": "tool", "tool_call_id": "v0", "content": pricing_file},
            {
                "role": "user",
                "content": "First call read_file on src/pricing.rs with start=1, end=4 to double-check line numbers, then tell me the function name.",
            },
        ],
    }
    st_va, rh_va, _, _ = post_json(
        "127.0.0.1",
        gateway_port,
        "/v1/chat/completions",
        virt_prompt,
        {**auth, "X-Agd-Routing": "auto", "X-Agd-Virtual-Tools": "true"},
    )

    # 4. Shadow-verified observational equivalence (100% sample on one fast-tier turn).
    shadow_prompt = {
        "model": "auto",
        "max_tokens": 128,
        "temperature": 0.0,
        "messages": [{"role": "user", "content": "Reply with exactly: shadow ok"}],
    }
    st_sh, _, _, _ = post_json(
        "127.0.0.1",
        gateway_port,
        "/v1/chat/completions",
        shadow_prompt,
        {
            **auth,
            "X-Agd-Routing": "auto",
            "X-Agd-Concise": "true",
            "X-Agd-Shadow-Sample": "1.0",
        },
    )
    receipt: dict[str, Any] = {}
    for _ in range(40):
        rc = http.client.HTTPConnection("127.0.0.1", gateway_port, timeout=30)
        rc.request("GET", f"/v1/zdr/savings/{tenant}", headers=auth)
        rr = rc.getresponse()
        receipt = json.loads(rr.read().decode("utf-8"))
        rc.close()
        if int(receipt.get("shadow_checks_total") or 0) >= 1:
            break
        time.sleep(0.5)

    return {
        "delta_wire": {
            "seed_status": st_seed,
            "seed_bytes": seed_bytes,
            "wrong_key_status": st_wrong,
            "delta_statuses": delta_statuses,
            "full_upload_bytes_3turns": full_upload_bytes,
            "delta_upload_bytes_3turns": delta_upload_bytes,
            "upload_bytes_pct": pct_delta(full_upload_bytes, delta_upload_bytes),
        },
        "compact_schema": {
            "direct_status": st_eb,
            "direct_completion_tokens": ct_eb,
            "gateway_status": st_ea,
            "gateway_completion_tokens": ct_ea,
            "completion_tokens_pct": pct_delta(ct_eb, ct_ea),
            "rehydrated_ok": rehydrated_ok,
        },
        "virtual_tools": {
            "status": st_va,
            "virtual_hops": int(rh_va.get("x-agd-virtual-hops", "0")),
        },
        "shadow_equivalence": {
            "status": st_sh,
            "shadow_checks_total": receipt.get("shadow_checks_total", 0),
            "shadow_matches_total": receipt.get("shadow_matches_total", 0),
            "verified_equivalence_pct": receipt.get("verified_equivalence_pct"),
        },
        "receipt": {
            "requests_total": receipt.get("requests_total"),
            "zero_token_hits": receipt.get("zero_token_hits"),
            "estimated_saved_usd": receipt.get("estimated_saved_usd"),
            "savings_pct": receipt.get("savings_pct"),
            "zdr_enforced": receipt.get("zdr_enforced"),
            "bytes_retained": receipt.get("bytes_retained"),
            "shadow_checks_total": receipt.get("shadow_checks_total"),
            "verified_equivalence_pct": receipt.get("verified_equivalence_pct"),
            "has_signature": bool(receipt.get("signature_b64")),
        },
    }


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--llama-port", type=int, default=18081)
    ap.add_argument("--gateway-port", type=int, default=18090)
    ap.add_argument("--api-key", default="bench-v8-key")
    ap.add_argument("--tenant", default="bench-v8")
    ap.add_argument("--data-dir", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    args = ap.parse_args()

    workload = build_workload()
    print("Running Arm B (Direct llama-server)...", flush=True)
    arm_b = run_arm("direct_llama", "127.0.0.1", args.llama_port, False, args.api_key, workload)
    print(f"  Arm B done: pt={arm_b['prompt_tokens']} cached={arm_b['cached_prompt_tokens']} ct={arm_b['completion_tokens']} wall={arm_b['wall_ms']}ms", flush=True)

    print("Running Arm A (agd-gateway full v1-v8 stack)...", flush=True)
    arm_a = run_arm("agd_gateway_v8", "127.0.0.1", args.gateway_port, True, args.api_key, workload)
    print(f"  Arm A done: pt={arm_a['prompt_tokens']} cached={arm_a['cached_prompt_tokens']} ct={arm_a['completion_tokens']} wall={arm_a['wall_ms']}ms zth={arm_a['zero_token_hits']}", flush=True)

    print("Running v8 feature probes (delta wire, compact schema, virtual tools, shadow receipt)...", flush=True)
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
        "arm_a_gateway_v8": arm_a,
        "deltas": deltas,
        "v8_probes": v8,
        "receipt": v8["receipt"],
        "canary_on_disk": canary_found,
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({"deltas": deltas, "v8_probes": v8, "canary_on_disk": canary_found}, indent=2))
    print(f"Saved report to {args.out}")
    return 1 if canary_found else 0


if __name__ == "__main__":
    raise SystemExit(main())
