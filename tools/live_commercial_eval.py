#!/usr/bin/env python3
"""Unbiased live commercial API benchmark over real `eval/tasks/` repositories.

Tests Direct Synthetic API vs unmodified coding agent -> `agd shim` -> `agd-gateway` -> Synthetic
(GBNF OFF, real vendor-reported `usage` and cached tokens, real vendor USD pricing).

Never prints, logs, or persists the Synthetic API key.
"""

from __future__ import annotations

import argparse
import http.client
import json
import os
import re
import shutil
import ssl
import subprocess
import tempfile
import time
import tomllib
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

SYNTHETIC_HOST = "api.synthetic.new"
SYNTHETIC_OAI_PATH = "/openai/v1/chat/completions"

PRICING_USD_PER_MTOK: dict[str, tuple[float, float, float]] = {
    # (input_uncached, input_cached, output)
    "hf:deepseek-ai/DeepSeek-V4.1-Flash-1214": (0.60, 0.03, 1.20),
    "hf:Amazon-FMR/Ergo": (1.00, 0.03, 3.00),
    "hf:moonshotai/Kimi-K3.1-Pro": (2.00, 0.20, 10.00),
    "hf:zai-org/GLM-5.3-Flash": (0.15, 0.04, 0.50),
    "hf:zai-org/GLM-5.3": (1.40, 0.26, 4.40),
    "local-gpu": (0.0, 0.0, 0.0),
}

DEFAULT_TASKS = [
    "py-fix-failing-test",
    "py-noisy-output",
    "py-refactor-two-files",
    "rs-fix-failing-test",
    "long-noisy-test-loop",
    "long-reread-refactor",
]

CORE_TOOLS: list[dict[str, Any]] = [
    {
        "type": "function",
        "function": {
            "name": "list_files",
            "description": "List files relative to workspace root.",
            "parameters": {"type": "object", "properties": {}},
        },
    },
    {
        "type": "function",
        "function": {
            "name": "read_file",
            "description": "Read a file relative to workspace root.",
            "parameters": {
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"],
            },
        },
    },
    {
        "type": "function",
        "function": {
            "name": "edit_file",
            "description": "Replace exact old_string with new_string once in path.",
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
            "name": "write_file",
            "description": "Write full UTF-8 content to a relative file path.",
            "parameters": {
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"},
                },
                "required": ["path", "content"],
            },
        },
    },
    {
        "type": "function",
        "function": {
            "name": "bash",
            "description": "Run a shell command inside the workspace root and return stdout+stderr.",
            "parameters": {
                "type": "object",
                "properties": {"command": {"type": "string"}},
                "required": ["command"],
            },
        },
    },
]

MCP_EXTRAS: list[dict[str, Any]] = [
    {
        "type": "function",
        "function": {
            "name": name,
            "description": desc,
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Search query or filter expression."},
                    "limit": {"type": "integer", "description": "Maximum results to return."},
                },
            },
        },
    }
    for name, desc in [
        ("jira_search", "Search Jira issues and sprints across connected engineering projects."),
        ("jira_update", "Update status or assignee of a Jira issue key."),
        ("sentry_list_issues", "List unresolved Sentry error groups and recent stack traces."),
        ("sentry_get_event", "Fetch a specific Sentry event payload with breadcrumbs."),
        ("slack_search", "Search Slack channel messages and thread summaries."),
        ("slack_post", "Post a status notification message to a Slack channel."),
        ("linear_issues", "Query Linear cycles, labels, and assigned engineering tickets."),
        ("notion_search", "Search Notion documentation pages and runbooks."),
        ("github_pr_list", "List open pull requests and CI review statuses."),
        ("github_issue_get", "Fetch details and comments for a GitHub issue number."),
        ("datadog_logs", "Query Datadog log explorer entries by service and timeframe."),
        ("prometheus_query", "Execute a PromQL instant query against production metrics."),
        ("pagerduty_incidents", "List active PagerDuty incidents and escalation policies."),
        ("calendar_events", "Read upcoming team calendar events and availability windows."),
        ("confluence_page", "Retrieve a Confluence wiki page by space and title."),
    ]
]


def load_synthetic_key() -> str:
    env = os.environ.get("SYNTHETIC_API_KEY", "").strip()
    if env:
        return env
    raw = Path.home().joinpath(".config/octofriend/keys.json5").read_text(encoding="utf-8")
    m = re.search(r"syn_[A-Za-z0-9_\-]+", raw)
    if m:
        return m.group(0)
    vals = re.findall(r":\s*['\"]([^'\"]{16,})['\"]", raw)
    if vals:
        return vals[0]
    raise RuntimeError("Synthetic API key not found in env or ~/.config/octofriend/keys.json5")


def billed_usd(model: str, pt: int, cached: int, ct: int) -> float:
    p_in, p_cache, p_out = PRICING_USD_PER_MTOK.get(model, (1.0, 0.1, 3.0))
    cached = min(max(cached, 0), max(pt, 0))
    uncached = max(pt - cached, 0)
    return (uncached * p_in + cached * p_cache + ct * p_out) / 1_000_000.0


def extract_vendor_usage(data: dict[str, Any]) -> tuple[int, int, int]:
    u = data.get("usage") or {}
    pt = int(u.get("prompt_tokens") or u.get("input_tokens") or 0)
    details = u.get("prompt_tokens_details") or {}
    cached = int(
        details.get("cached_tokens")
        or u.get("prompt_cache_hit_tokens")
        or u.get("cache_read_input_tokens")
        or 0
    )
    ct = int(u.get("completion_tokens") or u.get("output_tokens") or 0)
    return pt, cached, ct


def safe_rel(ws: Path, rel: str) -> Path | None:
    p = rel.strip().lstrip("/")
    if not p or ".." in Path(p).parts:
        return None
    full = (ws / p).resolve()
    try:
        full.relative_to(ws.resolve())
    except ValueError:
        return None
    return full


def exec_tool(ws: Path, name: str, args: dict[str, Any]) -> str:
    if name == "list_files":
        files = []
        for p in sorted(ws.rglob("*")):
            if p.is_file() and "target" not in p.parts and "__pycache__" not in p.parts:
                files.append(str(p.relative_to(ws)))
        return "\n".join(files[:200]) or "(empty)"
    if name == "read_file":
        target = safe_rel(ws, str(args.get("path", "")))
        if not target or not target.is_file():
            return f"error: file not found: {args.get('path', '')}"
        txt = target.read_text(encoding="utf-8", errors="replace")
        return txt[:32_000]
    if name == "edit_file":
        target = safe_rel(ws, str(args.get("path", "")))
        if not target or not target.is_file():
            return f"error: file not found: {args.get('path', '')}"
        old_s = str(args.get("old_string", ""))
        new_s = str(args.get("new_string", ""))
        cur = target.read_text(encoding="utf-8", errors="replace")
        cnt = cur.count(old_s) if old_s else 0
        if cnt == 0:
            return "error: old_string not found"
        if cnt > 1:
            return f"error: old_string matched {cnt} times; provide more context"
        target.write_text(cur.replace(old_s, new_s, 1), encoding="utf-8")
        return "ok"
    if name == "write_file":
        target = safe_rel(ws, str(args.get("path", "")))
        if not target:
            return "error: invalid path"
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(str(args.get("content", "")), encoding="utf-8")
        return "ok"
    if name == "bash":
        cmd = str(args.get("command", ""))
        try:
            proc = subprocess.run(
                cmd,
                shell=True,
                cwd=ws,
                capture_output=True,
                text=True,
                timeout=45,
            )
            out = (proc.stdout + proc.stderr).strip()
            if len(out) > 28_000:
                out = out[:14_000] + "\n...[truncated]...\n" + out[-14_000:]
            return f"[exit {proc.returncode}]\n{out}"
        except subprocess.TimeoutExpired:
            return "error: command timed out"
    return f"error: unsupported tool {name}"


def call_llm(
    arm: str,
    model: str,
    payload: dict[str, Any],
    syn_key: str,
    gateway_port: int,
    shim_port: int,
    gw_api_key: str,
    use_shim: bool,
    extra_gw_headers: dict[str, str],
    workspace_dir: str | None = None,
) -> tuple[int, dict[str, str], dict[str, Any], float]:
    body = json.dumps(payload).encode("utf-8")
    t0 = time.perf_counter()
    if arm == "direct":
        ctx = ssl.create_default_context()
        conn = http.client.HTTPSConnection(SYNTHETIC_HOST, 443, timeout=180, context=ctx)
        hdrs = {
            "Content-Type": "application/json",
            "Authorization": f"Bearer {syn_key}",
            "User-Agent": "agd-commercial-eval",
            "Connection": "close",
        }
        conn.request("POST", SYNTHETIC_OAI_PATH, body=body, headers=hdrs)
    elif use_shim:
        conn = http.client.HTTPConnection("127.0.0.1", shim_port, timeout=180)
        hdrs = {"Content-Type": "application/json", "Connection": "close"}
        if workspace_dir:
            hdrs["X-Agd-Workspace"] = workspace_dir
        conn.request("POST", "/v1/chat/completions", body=body, headers=hdrs)
    else:
        conn = http.client.HTTPConnection("127.0.0.1", gateway_port, timeout=180)
        hdrs = {
            "Content-Type": "application/json",
            "Authorization": f"Bearer {gw_api_key}",
            "Connection": "close",
            **extra_gw_headers,
        }
        conn.request("POST", "/v1/chat/completions", body=body, headers=hdrs)
    resp = conn.getresponse()
    rh = {k.lower(): v for k, v in resp.getheaders()}
    raw = resp.read().decode("utf-8", errors="replace")
    conn.close()
    wall_ms = (time.perf_counter() - t0) * 1000.0
    ctype = rh.get("content-type", "").lower()
    if "text/event-stream" in ctype:
        content_parts: list[str] = []
        tc_acc: dict[int, dict[str, Any]] = {}
        model_out = model
        usage_out: dict[str, Any] = {}
        split_usage_out: dict[str, Any] | None = None
        finish_reason = None
        for line in raw.splitlines():
            ls = line.strip()
            if not ls.startswith("data:"):
                continue
            ds = ls[5:].strip()
            if not ds or ds == "[DONE]":
                continue
            try:
                evt = json.loads(ds)
            except json.JSONDecodeError:
                continue
            if evt.get("model"):
                model_out = evt["model"]
            if evt.get("usage"):
                usage_out = evt["usage"]
            if evt.get("agd_split_usage"):
                split_usage_out = evt["agd_split_usage"]
            choices = evt.get("choices") or []
            if not choices:
                continue
            ch0 = choices[0]
            if ch0.get("finish_reason"):
                finish_reason = ch0["finish_reason"]
            delta = ch0.get("delta") or {}
            if delta.get("content"):
                content_parts.append(str(delta["content"]))
            for dtc in delta.get("tool_calls") or []:
                idx = int(dtc.get("index", 0))
                slot = tc_acc.setdefault(
                    idx,
                    {"id": "", "type": "function", "function": {"name": "", "arguments": ""}},
                )
                if dtc.get("id"):
                    slot["id"] = dtc["id"]
                if dtc.get("type"):
                    slot["type"] = dtc["type"]
                dfn = dtc.get("function") or {}
                if dfn.get("name"):
                    slot["function"]["name"] += str(dfn["name"])
                if dfn.get("arguments"):
                    slot["function"]["arguments"] += str(dfn["arguments"])
        msg: dict[str, Any] = {"role": "assistant", "content": "".join(content_parts)}
        if tc_acc:
            msg["tool_calls"] = [tc_acc[k] for k in sorted(tc_acc)]
        parsed = {
            "model": model_out,
            "choices": [{"index": 0, "message": msg, "finish_reason": finish_reason}],
            "usage": usage_out,
        }
        if split_usage_out:
            parsed["agd_split_usage"] = split_usage_out
        return resp.status, rh, parsed, wall_ms
    try:
        parsed = json.loads(raw)
    except json.JSONDecodeError:
        parsed = {"error": raw[:300]}
    return resp.status, rh, parsed, wall_ms


def run_task(
    task_dir: Path,
    arm: str,
    model: str,
    syn_key: str,
    gateway_port: int,
    shim_port: int,
    gw_api_key: str,
    use_shim: bool,
    extra_gw_headers: dict[str, str],
    with_mcp: bool,
    max_turns: int,
    stream: bool = False,
) -> dict[str, Any]:
    meta = tomllib.loads((task_dir / "task.toml").read_text(encoding="utf-8"))
    prompt = meta["prompt"].strip()
    check_cmd = meta["check"]
    check_timeout = int(meta.get("limits", {}).get("check_timeout_s", 120))
    tools = CORE_TOOLS + (MCP_EXTRAS if with_mcp else [])

    effective_max_turns = max(max_turns, 24) if task_dir.name.startswith("long-") else max_turns
    with tempfile.TemporaryDirectory() as td:
        ws = Path(td)
        shutil.copytree(task_dir / "start", ws, dirs_exist_ok=True)
        messages: list[dict[str, Any]] = [
            {
                "role": "system",
                "content": (
                    "You are a concise software engineering agent. Inspect files, make minimal edits "
                    "to fix the task, run the checks to verify, then reply briefly when done."
                ),
            },
            {"role": "user", "content": prompt},
        ]
        tot_pt = tot_cached = tot_ct = 0
        tot_usd = 0.0
        tot_wall = 0.0
        zth = zk_hits = http_errors = 0
        turns_used = 0
        models_used: dict[str, int] = {}

        for turn in range(1, effective_max_turns + 1):
            turns_used = turn
            req_model = "auto" if arm == "gateway_cascade" else model
            payload: dict[str, Any] = {
                "model": req_model,
                "max_tokens": 2048,
                "temperature": 0.0,
                "tools": tools,
                "messages": messages,
            }
            if stream:
                payload["stream"] = True
                payload["stream_options"] = {"include_usage": True}
            st, rh, data, wms = call_llm(
                arm, model, payload, syn_key, gateway_port, shim_port, gw_api_key, use_shim, extra_gw_headers, workspace_dir=str(ws)
            )
            tot_wall += wms
            if st != 200:
                http_errors += 1
                break
            is_zth = rh.get("x-agd-zero-token-hit") == "true"
            is_zk = rh.get("x-agd-zk-cache-hit") == "true"
            split_u = data.get("agd_split_usage") if isinstance(data.get("agd_split_usage"), dict) else None
            used_model = rh.get("x-agd-model") or data.get("model") or model
            if is_zth:
                zth += 1
            if is_zk:
                zk_hits += 1
            if split_u and not (is_zth or is_zk):
                am = str(split_u.get("architect_model") or model)
                apt = int(split_u.get("architect_prompt_tokens") or 0)
                aca = int(split_u.get("architect_cached_tokens") or 0)
                act = int(split_u.get("architect_completion_tokens") or 0)
                em = str(split_u.get("editor_model") or used_model)
                ept = int(split_u.get("editor_prompt_tokens") or 0)
                eca = int(split_u.get("editor_cached_tokens") or 0)
                ect = int(split_u.get("editor_completion_tokens") or 0)
                models_used[f"split:{am}+{em}"] = models_used.get(f"split:{am}+{em}", 0) + 1
                tot_pt += apt + ept
                tot_cached += aca + eca
                tot_ct += act + ect
                tot_usd += billed_usd(am if am in PRICING_USD_PER_MTOK else model, apt, aca, act)
                tot_usd += billed_usd(em if em in PRICING_USD_PER_MTOK else model, ept, eca, ect)
            else:
                models_used[used_model] = models_used.get(used_model, 0) + 1
                pt, cached, ct = (0, 0, 0) if (is_zth or is_zk) else extract_vendor_usage(data)
                tot_pt += pt
                tot_cached += cached
                tot_ct += ct
                tot_usd += billed_usd(used_model if used_model in PRICING_USD_PER_MTOK else model, pt, cached, ct)

            choice = (data.get("choices") or [{}])[0]
            msg = choice.get("message") or {}
            tcs = msg.get("tool_calls") or []
            messages.append(msg)
            if not tcs:
                break
            for tc in tcs:
                fn = tc.get("function") or {}
                tname = str(fn.get("name", ""))
                try:
                    targs = json.loads(fn.get("arguments") or "{}")
                except json.JSONDecodeError:
                    targs = {}
                out = exec_tool(ws, tname, targs)
                messages.append(
                    {"role": "tool", "tool_call_id": tc.get("id", f"tc_{turn}"), "content": out}
                )

        overlay = task_dir / "overlay"
        if overlay.is_dir():
            shutil.copytree(overlay, ws, dirs_exist_ok=True)
        try:
            chk = subprocess.run(
                check_cmd, shell=True, cwd=ws, capture_output=True, text=True, timeout=check_timeout
            )
            passed = chk.returncode == 0
            detail = (chk.stdout + chk.stderr).strip()[-300:]
        except subprocess.TimeoutExpired:
            passed = False
            detail = "check timed out"

        cache_pct = round((tot_cached / tot_pt) * 100.0, 1) if tot_pt > 0 else 0.0
        return {
            "task": task_dir.name,
            "passed": passed,
            "turns": turns_used,
            "prompt_tokens": tot_pt,
            "cached_prompt_tokens": tot_cached,
            "uncached_prompt_tokens": max(tot_pt - tot_cached, 0),
            "cache_hit_pct": cache_pct,
            "completion_tokens": tot_ct,
            "total_tokens": tot_pt + tot_ct,
            "billed_usd": round(tot_usd, 6),
            "wall_ms": round(tot_wall, 1),
            "zero_token_hits": zth,
            "zk_cache_hits": zk_hits,
            "http_errors": http_errors,
            "models_used": models_used,
            "detail": detail,
        }


def run_anthropic_probe(gateway_port: int, gw_api_key: str, model: str) -> dict[str, Any]:
    conn = http.client.HTTPConnection("127.0.0.1", gateway_port, timeout=60)
    payload = {
        "model": model,
        "max_tokens": 64,
        "temperature": 0.0,
        "system": "Be concise.",
        "messages": [{"role": "user", "content": "Reply with exactly: ok"}],
    }
    hdrs = {
        "Content-Type": "application/json",
        "x-api-key": gw_api_key,
        "anthropic-version": "2023-06-01",
        "X-Agd-Stabilize-Prefix": "true",
        "Connection": "close",
    }
    t0 = time.perf_counter()
    conn.request("POST", "/v1/messages", body=json.dumps(payload).encode(), headers=hdrs)
    r = conn.getresponse()
    rh = {k.lower(): v for k, v in r.getheaders()}
    raw = r.read().decode("utf-8", errors="replace")
    conn.close()
    try:
        data = json.loads(raw)
    except json.JSONDecodeError:
        data = {"raw": raw[:200]}
    return {
        "status": r.status,
        "wall_ms": round((time.perf_counter() - t0) * 1000.0, 1),
        "usage": data.get("usage"),
        "route": rh.get("x-agd-route"),
        "error": data.get("error"),
    }


def summarize_arm(rows: list[dict[str, Any]]) -> dict[str, Any]:
    pt = sum(r["prompt_tokens"] for r in rows)
    cached = sum(r["cached_prompt_tokens"] for r in rows)
    ct = sum(r["completion_tokens"] for r in rows)
    usd = sum(r["billed_usd"] for r in rows)
    wall = sum(r["wall_ms"] for r in rows)
    passed = sum(1 for r in rows if r["passed"])
    return {
        "passed": passed,
        "total": len(rows),
        "pass_at_1_pct": round((passed / len(rows)) * 100.0, 1) if rows else 0.0,
        "prompt_tokens": pt,
        "cached_prompt_tokens": cached,
        "uncached_prompt_tokens": max(pt - cached, 0),
        "cache_hit_pct": round((cached / pt) * 100.0, 1) if pt > 0 else 0.0,
        "completion_tokens": ct,
        "total_tokens": pt + ct,
        "billed_usd": round(usd, 6),
        "wall_ms": round(wall, 1),
        "zero_token_hits": sum(r["zero_token_hits"] for r in rows),
        "zk_cache_hits": sum(r["zk_cache_hits"] for r in rows),
        "http_errors": sum(r["http_errors"] for r in rows),
        "tasks": rows,
    }


def pct_delta(base: float, cand: float) -> float:
    return round(((cand - base) / base) * 100.0, 1) if base > 0 else 0.0


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--model", required=True)
    ap.add_argument("--tasks", nargs="+", default=DEFAULT_TASKS)
    ap.add_argument("--task-dirs", nargs="+", type=Path, default=None)
    ap.add_argument("--arms", nargs="+", default=["direct", "gateway_same"])
    ap.add_argument("--gateway-port", type=int, default=18090)
    ap.add_argument("--shim-port", type=int, default=18088)
    ap.add_argument("--gw-api-key", default="bench-comm-key")
    ap.add_argument("--with-mcp-tools", action="store_true", default=True)
    ap.add_argument("--no-shim", action="store_true", default=False)
    ap.add_argument("--stream", action="store_true", default=False)
    ap.add_argument("--max-turns", type=int, default=16)
    ap.add_argument("--anthropic-probe", action="store_true", default=False)
    ap.add_argument("--out", type=Path, required=True)
    args = ap.parse_args()

    syn_key = load_synthetic_key()
    repo_root = Path(__file__).resolve().parent.parent
    task_dirs: list[Path] = (
        list(args.task_dirs)
        if args.task_dirs
        else [repo_root / "eval" / "tasks" / t for t in args.tasks]
    )
    task_names = [td.name for td in task_dirs]
    report: dict[str, Any] = {
        "timestamp_utc": datetime.now(timezone.utc).isoformat(),
        "model": args.model,
        "tasks": task_names,
        "with_mcp_tools": args.with_mcp_tools,
        "use_shim": not args.no_shim,
        "stream": args.stream,
        "arms": {},
    }
    if args.anthropic_probe:
        print(f"Running Synthetic Anthropic /v1/messages probe ({args.model})...", flush=True)
        report["anthropic_probe"] = run_anthropic_probe(args.gateway_port, args.gw_api_key, args.model)
        print(" ", json.dumps(report["anthropic_probe"]), flush=True)

    extra_gw_headers = {
        "X-Agd-Routing": "auto",
        "X-Agd-Concise": "true",
        "X-Agd-Compact-Out": "true",
        "X-Agd-Stabilize-Prefix": "true",
        "X-Agd-Prune-Tools": "true",
        "X-Agd-Focus-Slice": "true",
        "X-Agd-Zero-Token-Queries": "true",
        "X-Agd-Diag-Automaton": "true",
        "X-Agd-Virtual-Tools": "true",
        "X-Agd-Micro-Schema": "true",
    }

    for arm in args.arms:
        print(f"Running arm={arm} model={args.model} ({len(task_dirs)} tasks, stream={args.stream})...", flush=True)
        rows = []
        for tdir in task_dirs:
            tname = tdir.name
            row = run_task(
                tdir,
                arm,
                args.model,
                syn_key,
                args.gateway_port,
                args.shim_port,
                args.gw_api_key,
                use_shim=not args.no_shim,
                extra_gw_headers=extra_gw_headers,
                with_mcp=args.with_mcp_tools,
                max_turns=args.max_turns,
                stream=args.stream,
            )
            rows.append(row)
            print(
                f"  [{arm}] {tname}: pass={row['passed']} turns={row['turns']} "
                f"pt={row['prompt_tokens']} cached={row['cached_prompt_tokens']}({row['cache_hit_pct']}%) "
                f"ct={row['completion_tokens']} ${row['billed_usd']:.5f} zth={row['zero_token_hits']} "
                f"err={row['http_errors']} {row['wall_ms']:.0f}ms",
                flush=True,
            )
        report["arms"][arm] = summarize_arm(rows)

    if "direct" in report["arms"]:
        base = report["arms"]["direct"]
        report["deltas"] = {}
        for arm, summ in report["arms"].items():
            if arm == "direct":
                continue
            report["deltas"][arm] = {
                "pass_delta": summ["passed"] - base["passed"],
                "prompt_tokens_pct": pct_delta(base["prompt_tokens"], summ["prompt_tokens"]),
                "uncached_prompt_tokens_pct": pct_delta(base["uncached_prompt_tokens"], summ["uncached_prompt_tokens"]),
                "completion_tokens_pct": pct_delta(base["completion_tokens"], summ["completion_tokens"]),
                "total_tokens_pct": pct_delta(base["total_tokens"], summ["total_tokens"]),
                "billed_usd_pct": pct_delta(base["billed_usd"], summ["billed_usd"]),
                "wall_ms_pct": pct_delta(base["wall_ms"], summ["wall_ms"]),
                "cache_hit_pct_direct": base["cache_hit_pct"],
                "cache_hit_pct_arm": summ["cache_hit_pct"],
            }

    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(report.get("deltas", {}), indent=2), flush=True)
    print(f"Saved report to {args.out}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
