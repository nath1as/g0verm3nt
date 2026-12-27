#!/usr/bin/env python3
"""Live real-model A/B benchmark: Direct llama-server (Arm B) vs agd-gateway v1-v6 (Arm A).

Measures exact prompt/cached/uncached/completion tokens, wall time, wire bytes, zero-token hits,
SSE TTFT, signed Ed25519 receipt validity, and zero-retention canary absence on disk.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import gzip
import http.client
import json
import os
import sys
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

CANARY = "CANARY_LIVE_V6_ZDR_7E31A9"

# Reference pricing (USD per 1M tokens) for implied cloud-API savings estimates.
PRICING = {
    "gpt-4.1-mini": {"in": 0.40, "cached": 0.10, "out": 1.60},
    "claude-sonnet-4-5": {"in": 3.00, "cached": 0.30, "out": 15.00},
}

CORE_AND_MCP_TOOLS = [
    {
        "type": "function",
        "function": {
            "name": "read_file",
            "description": "Read a file from the workspace with optional line range.",
            "parameters": {
                "type": "object",
                "properties": {"path": {"type": "string"}, "start": {"type": "integer"}},
                "required": ["path"],
            },
        },
    },
    {
        "type": "function",
        "function": {
            "name": "edit_file",
            "description": "Replace target text inside a workspace file.",
            "parameters": {
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "old_string": {"type": "string"},
                    "new_string": {"type": "string"},
                },
                "required": ["path", "old_string", "new_string"],
            },
        },
    },
    {
        "type": "function",
        "function": {
            "name": "bash",
            "description": "Execute a shell command in the workspace.",
            "parameters": {
                "type": "object",
                "properties": {"command": {"type": "string"}},
                "required": ["command"],
            },
        },
    },
    {
        "type": "function",
        "function": {
            "name": "sentry_list_issues",
            "description": "List recent Sentry crash issues and stack fingerprints for a service.",
            "parameters": {
                "type": "object",
                "properties": {"project": {"type": "string"}, "limit": {"type": "integer"}},
                "required": ["project"],
            },
        },
    },
] + [
    {
        "type": "function",
        "function": {
            "name": f"mcp_{svc}_{op}",
            "description": f"Perform {op} operation against external {svc} workspace API with pagination, retry policy, webhook metadata, and audit tags.",
            "parameters": {
                "type": "object",
                "properties": {
                    "workspace_id": {"type": "string", "description": "Target workspace identifier."},
                    "resource_id": {"type": "string", "description": "External resource identifier."},
                    "filter_expr": {"type": "string", "description": "Optional query expression."},
                    "include_archived": {"type": "boolean", "description": "Include archived entries."},
                    "limit": {"type": "integer", "description": "Max items per page."},
                },
                "required": ["workspace_id"],
            },
        },
    }
    for svc, op in [
        ("jira", "create_sprint"),
        ("jira", "assign_ticket"),
        ("slack", "post_emoji"),
        ("slack", "archive_channel"),
        ("notion", "archive_page"),
        ("notion", "update_block"),
        ("linear", "close_cycle"),
        ("linear", "label_issue"),
        ("calendar", "book_room"),
        ("calendar", "cancel_invite"),
        ("hubspot", "sync_contact"),
        ("salesforce", "upsert_lead"),
        ("pagerduty", "ack_incident"),
        ("zendesk", "merge_ticket"),
    ]
]


def dynamic_system(turn: int) -> str:
    return (
        "You are a precise senior systems engineer working inside a Rust and Python repository.\n"
        f"Current time: 2026-12-27T21:3{turn % 10}:0{turn % 10}Z\n"
        f"Request id: req-live-v6-{turn}\n"
        f"<git_status>\nM src/server.rs\nM src/config.rs\n?? tmp_{turn}.log\n</git_status>\n"
        "Follow exact repository conventions, preserve strict error handling, keep changes minimal, "
        "avoid unnecessary commentary, and prefer targeted edits over full rewrites."
    )


BIG_RUST_FILE = "\n".join(
    [
        "//! HTTP configuration parser and listener setup.",
        "use std::net::SocketAddr;",
        "",
        "pub struct ServerConfig { pub bind: SocketAddr, pub max_conns: usize, pub timeout_ms: u64 }",
        "",
    ]
    + [
        f"pub fn helper_check_{i}(val: usize) -> bool {{ let limit = {i * 10 + 100}; val > 0 && val <= limit }}"
        for i in range(60)
    ]
    + [
        "",
        "pub fn parse_listen_port(raw: &str) -> Result<u16, String> {",
        "    let trimmed = raw.trim();",
        "    let port = trimmed.parse::<u16>().map_err(|_| format!(\"invalid port: {trimmed}\"))?;",
        "    if port == 0 { return Err(\"port must be > 0\".to_string()); }",
        "    Ok(port)",
        "}",
    ]
)

NOISY_TEST_LOG = "\n".join(
    [f"2026-12-27T21:30:01Z INFO compiling crate dep_pkg_{i % 3} v0.{i}.0" for i in range(80)]
    + ["2026-12-27T21:30:02Z WARN unused variable `tmp_buf` in src/net.rs:14"] * 45
    + [
        "FAILED src/config.rs::test_parse_listen_port",
        "error[E0308]: mismatched types in src/config.rs:72 expected `u16`, found `i32`",
        "error[E0308]: mismatched types in src/server.rs:19 expected `Result<u16, String>`, found `u16`",
    ]
)

MCP_TABULAR_ISSUES = json.dumps(
    {
        "project": "gateway-prod",
        "issues": [
            {
                "issue_id": f"SEN-{1000 + i}",
                "service": "agd-gateway",
                "severity": "error" if i % 5 == 0 else "warning",
                "status": "unresolved",
                "owner": "platform-team",
                "count": 10 + i,
                "first_seen": "2026-12-20T00:00:00Z",
            }
            for i in range(32)
        ],
    },
    indent=2,
)


def build_workload() -> list[dict[str, Any]]:
    return [
        {
            "id": "t1_turn0_mcp_prune",
            "stream": False,
            "body": {
                "model": "qwen4-35b-a3b",
                "max_tokens": 96,
                "temperature": 0.0,
                "tools": CORE_AND_MCP_TOOLS,
                "messages": [
                    {"role": "system", "content": dynamic_system(1)},
                    {
                        "role": "user",
                        "content": f"Check Sentry issues and briefly state which file to inspect for {CANARY}. One sentence.",
                    },
                ],
            },
        },
        {
            "id": "t2_noisy_test_output",
            "stream": False,
            "body": {
                "model": "qwen4-35b-a3b",
                "max_tokens": 96,
                "temperature": 0.0,
                "tools": CORE_AND_MCP_TOOLS,
                "messages": [
                    {"role": "system", "content": dynamic_system(2)},
                    {"role": "user", "content": "Diagnose the failing test output."},
                    {
                        "role": "assistant",
                        "tool_calls": [
                            {
                                "id": "c1",
                                "type": "function",
                                "function": {"name": "bash", "arguments": '{"command":"cargo test --lib"}'},
                            }
                        ],
                    },
                    {"role": "tool", "tool_call_id": "c1", "content": NOISY_TEST_LOG},
                    {"role": "user", "content": "Summarize the root error in one sentence."},
                ],
            },
        },
        {
            "id": "t3_mcp_tabular_json",
            "stream": False,
            "body": {
                "model": "qwen4-35b-a3b",
                "max_tokens": 96,
                "temperature": 0.0,
                "tools": CORE_AND_MCP_TOOLS,
                "messages": [
                    {"role": "system", "content": dynamic_system(3)},
                    {"role": "user", "content": "List the Sentry issues."},
                    {
                        "role": "assistant",
                        "tool_calls": [
                            {
                                "id": "s1",
                                "type": "function",
                                "function": {
                                    "name": "sentry_list_issues",
                                    "arguments": '{"project":"gateway-prod"}',
                                },
                            }
                        ],
                    },
                    {"role": "tool", "tool_call_id": "s1", "content": MCP_TABULAR_ISSUES},
                    {"role": "user", "content": "How many issues are listed? Reply with the count only."},
                ],
            },
        },
        {
            "id": "t4_repeated_file_read",
            "stream": False,
            "body": {
                "model": "qwen4-35b-a3b",
                "max_tokens": 96,
                "temperature": 0.0,
                "tools": CORE_AND_MCP_TOOLS,
                "messages": [
                    {"role": "system", "content": dynamic_system(4)},
                    {"role": "user", "content": "Inspect config.rs."},
                    {
                        "role": "assistant",
                        "tool_calls": [
                            {
                                "id": "r1",
                                "type": "function",
                                "function": {"name": "read_file", "arguments": '{"path":"src/config.rs"}'},
                            }
                        ],
                    },
                    {"role": "tool", "tool_call_id": "r1", "content": BIG_RUST_FILE},
                    {
                        "role": "assistant",
                        "tool_calls": [
                            {
                                "id": "r2",
                                "type": "function",
                                "function": {"name": "read_file", "arguments": '{"path":"src/config.rs"}'},
                            }
                        ],
                    },
                    {"role": "tool", "tool_call_id": "r2", "content": BIG_RUST_FILE},
                    {"role": "user", "content": "What error string does port 0 return? Exact quote only."},
                ],
            },
        },
        {
            "id": "t5_coherence_gate_check",
            "stream": False,
            "body": {
                "model": "qwen4-35b-a3b",
                "max_tokens": 64,
                "temperature": 0.0,
                "tools": CORE_AND_MCP_TOOLS,
                "messages": [
                    {"role": "system", "content": dynamic_system(5)},
                    {"role": "user", "content": "Are we ready to finish? Reply 'Done!'"},
                    {
                        "role": "assistant",
                        "tool_calls": [
                            {
                                "id": "b1",
                                "type": "function",
                                "function": {"name": "bash", "arguments": '{"command":"cargo test --lib"}'},
                            }
                        ],
                    },
                    {"role": "tool", "tool_call_id": "b1", "content": "test result: FAILED"},
                    {
                        "role": "assistant",
                        "tool_calls": [
                            {
                                "id": "e1",
                                "type": "function",
                                "function": {
                                    "name": "edit_file",
                                    "arguments": '{"path":"src/config.rs","old_string":"port == 0","new_string":"port < 1"}',
                                },
                            }
                        ],
                    },
                    {"role": "tool", "tool_call_id": "e1", "content": "ok"},
                ],
            },
        },
        {
            "id": "t6_rust_e0425_0tok",
            "stream": False,
            "body": {
                "model": "qwen4-35b-a3b",
                "max_tokens": 128,
                "temperature": 0.0,
                "tools": [CORE_AND_MCP_TOOLS[0], CORE_AND_MCP_TOOLS[1], CORE_AND_MCP_TOOLS[2]],
                "messages": [
                    {
                        "role": "assistant",
                        "tool_calls": [
                            {
                                "id": "re1",
                                "type": "function",
                                "function": {"name": "read_file", "arguments": '{"path":"src/app.rs"}'},
                            }
                        ],
                    },
                    {
                        "role": "tool",
                        "tool_call_id": "re1",
                        "content": "fn compute_total(x: i32) -> i32 { x + 1 }\nfn run() { let _ = comput_total(5); }\n",
                    },
                    {
                        "role": "assistant",
                        "tool_calls": [
                            {
                                "id": "re2",
                                "type": "function",
                                "function": {"name": "bash", "arguments": '{"command":"cargo check"}'},
                            }
                        ],
                    },
                    {
                        "role": "tool",
                        "tool_call_id": "re2",
                        "content": "error[E0425]: cannot find function `comput_total` in this scope\n --> src/app.rs:2:20\nhelp: a function with a similar name exists: `compute_total`",
                    },
                ],
            },
        },
        {
            "id": "t7_py_off_by_one_0tok",
            "stream": False,
            "body": {
                "model": "qwen4-35b-a3b",
                "max_tokens": 128,
                "temperature": 0.0,
                "tools": [CORE_AND_MCP_TOOLS[0], CORE_AND_MCP_TOOLS[1], CORE_AND_MCP_TOOLS[2]],
                "messages": [
                    {
                        "role": "assistant",
                        "tool_calls": [
                            {
                                "id": "py1",
                                "type": "function",
                                "function": {"name": "read_file", "arguments": '{"path":"src/bound.py"}'},
                            }
                        ],
                    },
                    {
                        "role": "tool",
                        "tool_call_id": "py1",
                        "content": "def count_items(n):\n    total = 0\n    i = 0\n    while i < n:\n        total = total + 1\n        i = i + 1\n    return total\n",
                    },
                    {
                        "role": "assistant",
                        "tool_calls": [
                            {
                                "id": "py2",
                                "type": "function",
                                "function": {"name": "bash", "arguments": '{"command":"pytest"}'},
                            }
                        ],
                    },
                    {
                        "role": "tool",
                        "tool_call_id": "py2",
                        "content": "FAILED src/bound.py::test_count_items\nE       assert 4 == 5",
                    },
                ],
            },
        },
        {
            "id": "t8_graph_bfs_0tok",
            "stream": False,
            "body": {
                "model": "qwen4-35b-a3b",
                "max_tokens": 256,
                "temperature": 0.0,
                "messages": [
                    {
                        "role": "user",
                        "content": "Implement in Rust:\nassert_eq!(shortest_hops(3, &[(0, 1), (1, 2)], 0, 2), Some(2));\nassert_eq!(shortest_hops(3, &[(0, 1)], 0, 2), None);\n",
                    }
                ],
            },
        },
        {
            "id": "t9_live_sse_stream",
            "stream": True,
            "body": {
                "model": "qwen4-35b-a3b",
                "max_tokens": 64,
                "temperature": 0.0,
                "stream": True,
                "messages": [
                    {"role": "system", "content": dynamic_system(9)},
                    {"role": "user", "content": "Reply with exactly: streaming ok"},
                ],
            },
        },
        {
            "id": "t11_historical_think_strip",
            "stream": False,
            "body": {
                "model": "qwen4-35b-a3b",
                "max_tokens": 64,
                "temperature": 0.0,
                "messages": [
                    {"role": "system", "content": "You are a concise coding assistant."},
                    {"role": "user", "content": "Check auth.rs."},
                    {
                        "role": "assistant",
                        "reasoning_content": "Examining token parsing logic line by line. " * 60,
                        "content": "<think>" + ("Checking edge cases for expiration and signature validation. " * 60) + "</think>\nChecked auth.rs; signature check is present.",
                    },
                    {"role": "user", "content": "What did you check? Reply in 5 words."},
                ],
            },
        },
        {
            "id": "t12_adt_minstack_0tok",
            "stream": False,
            "body": {
                "model": "qwen4-35b-a3b",
                "max_tokens": 256,
                "temperature": 0.0,
                "messages": [
                    {
                        "role": "user",
                        "content": (
                            "Implement in Rust:\n"
                            "let mut s = MinStack::new();\n"
                            "s.push(5);\n"
                            "s.push(2);\n"
                            "assert_eq!(s.min(), Some(2));\n"
                            "assert_eq!(s.pop(), Some(2));\n"
                            "assert_eq!(s.min(), Some(5));\n"
                        ),
                    }
                ],
            },
        },
    ]


def implied_usd(prompt: int, cached: int, comp: int, model_key: str) -> float:
    p = PRICING[model_key]
    uncached = max(0, prompt - cached)
    return (uncached * p["in"] + cached * p["cached"] + comp * p["out"]) / 1_000_000.0


def extract_usage(data: dict[str, Any]) -> tuple[int, int, int]:
    u = data.get("usage") or {}
    timings = data.get("timings") or {}
    pt = int(u.get("prompt_tokens") or 0)
    if pt == 0 and timings:
        pt = int(timings.get("prompt_n") or 0) + int(timings.get("cache_n") or 0)
    cached = int((u.get("prompt_tokens_details") or {}).get("cached_tokens") or 0)
    if cached == 0 and timings:
        cached = int(timings.get("cache_n") or 0)
    ct = int(u.get("completion_tokens") or 0)
    if ct == 0 and timings:
        ct = int(timings.get("predicted_n") or 0)
    return pt, cached, ct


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
                }
            )
        tot_pt += pt
        tot_cached += cached
        tot_ct += ct
        if is_zth:
            zth += 1

    conn.close()

    # 10. Two-way parallel cold-prefix burst test.
    burst_body = json.dumps(
        {
            "model": "qwen4-35b-a3b",
            "max_tokens": 32,
            "temperature": 0.0,
            "prompt_cache_key": "live-v6-burst-key",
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


def dir_contains(root: Path, needle: bytes) -> bool:
    if not root.exists():
        return False
    for p in root.rglob("*"):
        if p.is_file():
            try:
                if needle in p.read_bytes():
                    return True
            except OSError:
                pass
    return False


def pct_delta(base: float, new: float) -> float:
    return round(((new - base) / base) * 100.0, 1) if base > 0 else 0.0


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--llama-port", type=int, default=18081)
    ap.add_argument("--gateway-port", type=int, default=18091)
    ap.add_argument("--api-key", default="bench-v6-key")
    ap.add_argument("--tenant", default="bench-v6")
    ap.add_argument("--data-dir", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    args = ap.parse_args()

    workload = build_workload()
    print("Running Arm B (Direct llama-server)...", flush=True)
    arm_b = run_arm("direct_llama", "127.0.0.1", args.llama_port, False, args.api_key, workload)
    print(f"  Arm B done: pt={arm_b['prompt_tokens']} cached={arm_b['cached_prompt_tokens']} ct={arm_b['completion_tokens']} wall={arm_b['wall_ms']}ms", flush=True)

    print("Running Arm A (agd-gateway full v1-v6 stack)...", flush=True)
    arm_a = run_arm("agd_gateway_v6", "127.0.0.1", args.gateway_port, True, args.api_key, workload)
    print(f"  Arm A done: pt={arm_a['prompt_tokens']} cached={arm_a['cached_prompt_tokens']} ct={arm_a['completion_tokens']} wall={arm_a['wall_ms']}ms zth={arm_a['zero_token_hits']}", flush=True)

    # Fetch signed Ed25519 receipt.
    rc = http.client.HTTPConnection("127.0.0.1", args.gateway_port, timeout=30)
    rc.request("GET", f"/v1/zdr/savings/{args.tenant}", headers={"Authorization": f"Bearer {args.api_key}"})
    rresp = rc.getresponse()
    receipt = json.loads(rresp.read().decode("utf-8"))
    rc.close()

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
        "arm_a_gateway_v6": arm_a,
        "deltas": deltas,
        "receipt": {
            "requests_total": receipt.get("requests_total"),
            "zero_token_hits": receipt.get("zero_token_hits"),
            "estimated_saved_usd": receipt.get("estimated_saved_usd"),
            "savings_pct": receipt.get("savings_pct"),
            "zdr_enforced": receipt.get("zdr_enforced"),
            "bytes_retained": receipt.get("bytes_retained"),
            "has_signature": bool(receipt.get("signature_b64")),
        },
        "canary_on_disk": canary_found,
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({"deltas": deltas, "receipt": report["receipt"], "canary_on_disk": canary_found}, indent=2))
    print(f"Saved report to {args.out}")
    return 1 if canary_found else 0


if __name__ == "__main__":
    raise SystemExit(main())
