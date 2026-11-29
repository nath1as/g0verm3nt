"""Live Head-to-Head A/B Evaluator comparing LinearTranscript vs CacheAwarePresent.

Runs both arms on the exact same 3-stage multi-project coding & debugging workload
in isolated temporary git repositories using the same underlying model via `agy`.
"""

from __future__ import annotations

import argparse
from dataclasses import asdict, dataclass
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
from typing import Any

OPEN_TOOL_TAG = "<agd_tool_call>"
CLOSE_TOOL_TAG = "</agd_tool_call>"

DEFAULT_MODEL = "gemini-3.8-flash-low"

# Equivalent API pricing in USD per 1M tokens.
MODEL_PRICING_PER_MTOK: dict[str, dict[str, float]] = {
    "gemini-2.5-flash-lite": {
        "input": 0.10,
        "cached": 0.025,
        "output": 0.40,
    },
    "gemini-2.5-flash": {
        "input": 0.30,
        "cached": 0.075,
        "output": 2.50,
    },
    "claude-sonnet-4-6": {
        "input": 3.00,
        "cached": 0.30,
        "output": 15.00,
    },
}

_ALPHA_PARSER_PY = '''"""CSV row parsing utilities for alpha telemetry ingestion."""


def parse_csv_row(line: str) -> list[str]:
    """Parse a single CSV row into stripped cell values.

    Double-quoted fields may contain embedded commas, which must be preserved
    inside the cell rather than split, with outer quotes removed.
    Example: parse_csv_row('alpha,"beta,gamma",delta') -> ['alpha', 'beta,gamma', 'delta']
    """
    return [cell.strip() for cell in line.split(",")]
'''

_ALPHA_RUN_TESTS_PY = '''"""Verbose 450-check test suite for repo_alpha CSV row parser."""

from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from parser import parse_csv_row


def main() -> int:
    failures = 0
    for idx in range(1, 451):
        if idx == 225:
            sample = 'a,"b,c",d'
            actual = parse_csv_row(sample)
            expected = ["a", "b,c", "d"]
            if actual == expected:
                print(
                    f"[PASS {idx:03d}/450] check_quoted_comma_row_{idx:03d} "
                    f"... ok (verified quoted delimiter in 0.001s)"
                )
            else:
                print(
                    f"[FAIL {idx:03d}/450] AssertionError: "
                    f"parse_csv_row({sample!r}) returned {actual!r} != {expected!r}"
                )
                failures += 1
        elif idx == 226:
            sample = 'alpha,"beta,gamma",delta'
            actual = parse_csv_row(sample)
            expected = ["alpha", "beta,gamma", "delta"]
            if actual == expected:
                print(
                    f"[PASS {idx:03d}/450] check_quoted_multiword_{idx:03d} "
                    f"... ok (verified quoted cell preservation in 0.001s)"
                )
            else:
                print(
                    f"[FAIL {idx:03d}/450] AssertionError: "
                    f"parse_csv_row({sample!r}) returned {actual!r} != {expected!r}"
                )
                failures += 1
        else:
            row = f"col_{idx}_a,col_{idx}_b,col_{idx}_c"
            expected = [f"col_{idx}_a", f"col_{idx}_b", f"col_{idx}_c"]
            actual = parse_csv_row(row)
            if actual == expected:
                print(
                    f"[PASS {idx:03d}/450] check_schema_invariant_{idx:03d} "
                    f"... ok (verified 16 invariants in 0.001s)"
                )
            else:
                print(
                    f"[FAIL {idx:03d}/450] AssertionError: "
                    f"parse_csv_row({row!r}) returned {actual!r} != {expected!r}"
                )
                failures += 1

    print(f"SUMMARY: {450 - failures}/450 passed, {failures} failed")
    return 1 if failures else 0


if __name__ == "__main__":
    raise SystemExit(main())
'''

_BETA_LIMITER_PY = '''"""Sliding-window rate limiter utilities for beta API gateway."""


def allow_request(
    timestamps: list[float],
    now: float,
    window: float,
    limit: int,
) -> bool:
    """Return True if a request at `now` is within `limit` over `(now - window, now]`.

    Strictly half-open window: timestamps at or before `now - window`
    (i.e. `now - t >= window`) are expired and pruned in-place.
    When allowed, `now` is appended to `timestamps` in-place.
    """
    recent = [t for t in timestamps if now - t <= window]
    timestamps[:] = recent
    if len(recent) >= limit:
        return False
    timestamps.append(now)
    return True
'''

_BETA_RUN_TESTS_PY = '''"""Verbose 450-check test suite for repo_beta sliding-window rate limiter."""

from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from limiter import allow_request


def main() -> int:
    failures = 0
    for idx in range(1, 451):
        if idx == 240:
            ts = [10.0, 15.0]
            allowed = allow_request(ts, now=20.0, window=10.0, limit=2)
            if allowed is True and ts == [15.0, 20.0]:
                print(
                    f"[PASS {idx:03d}/450] check_half_open_boundary_{idx:03d} "
                    f"... ok (expired t=now-window in 0.001s)"
                )
            else:
                print(
                    f"[FAIL {idx:03d}/450] AssertionError: "
                    f"allow_request([10.0, 15.0], now=20.0, window=10.0, limit=2) "
                    f"got allowed={allowed!r}, ts={ts!r} (expected True, [15.0, 20.0])"
                )
                failures += 1
        elif idx == 241:
            ts = [10.001, 15.0]
            allowed = allow_request(ts, now=20.0, window=10.0, limit=2)
            if allowed is False and ts == [10.001, 15.0]:
                print(
                    f"[PASS {idx:03d}/450] check_active_window_cap_{idx:03d} "
                    f"... ok (rejected active saturation in 0.001s)"
                )
            else:
                print(
                    f"[FAIL {idx:03d}/450] AssertionError: "
                    f"allow_request([10.001, 15.0], now=20.0, window=10.0, limit=2) "
                    f"got allowed={allowed!r}, ts={ts!r}"
                )
                failures += 1
        else:
            t0 = float(idx)
            ts = [t0]
            allowed = allow_request(ts, now=t0 + 2.0, window=10.0, limit=3)
            if allowed is True and ts == [t0, t0 + 2.0]:
                print(
                    f"[PASS {idx:03d}/450] check_limiter_invariant_{idx:03d} "
                    f"... ok (verified 16 invariants in 0.001s)"
                )
            else:
                print(
                    f"[FAIL {idx:03d}/450] AssertionError: "
                    f"allow_request([{t0}], now={t0 + 2.0}, window=10.0, limit=3) "
                    f"got allowed={allowed!r}, ts={ts!r}"
                )
                failures += 1

    print(f"SUMMARY: {450 - failures}/450 passed, {failures} failed")
    return 1 if failures else 0


if __name__ == "__main__":
    raise SystemExit(main())
'''


@dataclass
class UsageTotals:
    """Aggregated token usage and call telemetry for an evaluation arm."""

    input_tokens: int = 0
    cache_read_tokens: int = 0
    output_tokens: int = 0
    thinking_tokens: int = 0
    gross_prompt_tokens: int = 0
    net_payload_tokens: int = 0
    llm_calls: int = 0

    def add_call(
        self,
        input_tokens: int,
        cache_read_tokens: int,
        output_tokens: int,
        thinking_tokens: int,
        wrapper_baseline_tokens: int,
    ) -> None:
        gross = input_tokens + cache_read_tokens
        net = compute_net_payload_tokens(
            input_tokens=input_tokens,
            cache_read_tokens=cache_read_tokens,
            wrapper_baseline_tokens=wrapper_baseline_tokens,
            num_calls=1,
        )
        self.input_tokens += input_tokens
        self.cache_read_tokens += cache_read_tokens
        self.output_tokens += output_tokens
        self.thinking_tokens += thinking_tokens
        self.gross_prompt_tokens += gross
        self.net_payload_tokens += net
        self.llm_calls += 1


def compute_net_payload_tokens(
    input_tokens: int,
    cache_read_tokens: int,
    wrapper_baseline_tokens: int,
    num_calls: int = 1,
) -> int:
    """Subtract wrapper baseline tokens from gross prompt tokens, clamped at 0."""
    gross_prompt = max(0, int(input_tokens)) + max(0, int(cache_read_tokens))
    baseline = max(0, int(wrapper_baseline_tokens)) * max(0, int(num_calls))
    return max(0, gross_prompt - baseline)


def compute_equivalent_costs(
    net_payload_tokens: int,
    output_tokens: int,
    cache_read_tokens: int = 0,
    gross_prompt_tokens: int = 0,
) -> dict[str, dict[str, Any]]:
    """Compute equivalent API USD on net payload + output tokens across reference models."""
    net_payload = max(0, int(net_payload_tokens))
    out_toks = max(0, int(output_tokens))
    cached_obs = max(0, int(cache_read_tokens))
    gross_obs = max(0, int(gross_prompt_tokens))

    if gross_obs > 0 and cached_obs > 0:
        cache_ratio = min(1.0, max(0.0, cached_obs / gross_obs))
        net_cached_tokens = round(net_payload * cache_ratio)
        net_uncached_tokens = net_payload - net_cached_tokens
    else:
        net_cached_tokens = 0
        net_uncached_tokens = net_payload

    results: dict[str, dict[str, Any]] = {}
    for model_name, rates in MODEL_PRICING_PER_MTOK.items():
        blended_usd = (
            (net_uncached_tokens / 1_000_000.0) * rates["input"]
            + (net_cached_tokens / 1_000_000.0) * rates["cached"]
            + (out_toks / 1_000_000.0) * rates["output"]
        )
        uncached_usd = (
            (net_payload / 1_000_000.0) * rates["input"]
            + (out_toks / 1_000_000.0) * rates["output"]
        )
        results[model_name] = {
            "cost_usd": round(blended_usd, 6),
            "uncached_cost_usd": round(uncached_usd, 6),
            "net_uncached_tokens": net_uncached_tokens,
            "net_cached_tokens": net_cached_tokens,
            "output_tokens": out_toks,
        }
    return results


def compute_wire_costs(
    input_tokens: int,
    cache_read_tokens: int,
    output_tokens: int,
) -> dict[str, dict[str, Any]]:
    """Compute actual provider wire USD directly on uncached + cached + output tokens."""
    uncached = max(0, int(input_tokens))
    cached = max(0, int(cache_read_tokens))
    out_toks = max(0, int(output_tokens))

    results: dict[str, dict[str, Any]] = {}
    for model_name, rates in MODEL_PRICING_PER_MTOK.items():
        wire_usd = (
            (uncached / 1_000_000.0) * rates["input"]
            + (cached / 1_000_000.0) * rates["cached"]
            + (out_toks / 1_000_000.0) * rates["output"]
        )
        results[model_name] = {
            "wire_cost_usd": round(wire_usd, 6),
            "input_tokens": uncached,
            "cache_read_tokens": cached,
            "output_tokens": out_toks,
        }
    return results


def _init_git_repo(repo_dir: Path, files: dict[str, str], commit_msg: str) -> Path:
    """Create a clean git repository committed at HEAD with local git identity."""
    repo_dir.mkdir(parents=True, exist_ok=True)
    for rel_path, content in files.items():
        target = repo_dir / rel_path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(content, encoding="utf-8")

    subprocess.run(["git", "-C", str(repo_dir), "init"], check=True, capture_output=True, text=True)
    subprocess.run(
        ["git", "-C", str(repo_dir), "config", "user.name", "Eval Runner"],
        check=True,
        capture_output=True,
        text=True,
    )
    subprocess.run(
        ["git", "-C", str(repo_dir), "config", "user.email", "eval@example.invalid"],
        check=True,
        capture_output=True,
        text=True,
    )
    subprocess.run(["git", "-C", str(repo_dir), "add", "."], check=True, capture_output=True, text=True)
    subprocess.run(
        ["git", "-C", str(repo_dir), "commit", "-m", commit_msg],
        check=True,
        capture_output=True,
        text=True,
    )
    return repo_dir


def create_ab_workspaces(base_dir: Path) -> tuple[Path, Path]:
    """Create isolated `repo_alpha` and `repo_beta` git repos cleanly committed at HEAD."""
    base_dir = Path(base_dir)
    base_dir.mkdir(parents=True, exist_ok=True)

    gitignore = "__pycache__/\n*.pyc\n"
    repo_alpha = _init_git_repo(
        base_dir / "repo_alpha",
        {
            ".gitignore": gitignore,
            "parser.py": _ALPHA_PARSER_PY,
            "run_tests.py": _ALPHA_RUN_TESTS_PY,
        },
        "Initial buggy CSV parser",
    )
    repo_beta = _init_git_repo(
        base_dir / "repo_beta",
        {
            ".gitignore": gitignore,
            "limiter.py": _BETA_LIMITER_PY,
            "run_tests.py": _BETA_RUN_TESTS_PY,
        },
        "Initial buggy rate limiter",
    )
    return repo_alpha, repo_beta


def _strip_optional_code_fence(raw: str) -> str:
    s = raw.strip()
    if s.startswith("```"):
        nl = s.find("\n")
        if nl != -1:
            after_header = s[nl + 1 :]
            trimmed_end = after_header.rstrip()
            if trimmed_end.endswith("```"):
                s = trimmed_end[:-3].strip()
            else:
                s = after_header.strip()
        elif s.endswith("```"):
            s = s[3:-3].strip()
    return s


def _parse_tool_call_payload(inner: str, fallback_index: int) -> dict[str, Any] | None:
    cleaned = _strip_optional_code_fence(inner)
    try:
        obj = json.loads(cleaned)
    except json.JSONDecodeError:
        return None
    if not isinstance(obj, dict):
        return None
    name = obj.get("name")
    if not isinstance(name, str) or not name.strip():
        return None
    call_id = obj.get("id")
    if not isinstance(call_id, str) or not call_id.strip():
        call_id = f"agy_call_{fallback_index}"
    else:
        call_id = call_id.strip()

    raw_args = obj.get("arguments")
    if raw_args is None:
        arguments: Any = {}
    elif isinstance(raw_args, str):
        try:
            parsed = json.loads(raw_args)
            arguments = parsed if isinstance(parsed, dict) else raw_args
        except json.JSONDecodeError:
            arguments = raw_args
    else:
        arguments = raw_args

    return {"id": call_id, "name": name.strip(), "arguments": arguments}


def parse_agy_tool_calls(raw: str) -> tuple[str, list[dict[str, Any]]]:
    """Parse `<agd_tool_call>...</agd_tool_call>` blocks and surrounding prose."""
    text_parts: list[str] = []
    tool_calls: list[dict[str, Any]] = []
    cursor = 0
    next_idx = 1

    while cursor < len(raw):
        start = raw.find(OPEN_TOOL_TAG, cursor)
        if start == -1:
            tail = raw[cursor:].strip()
            if tail:
                text_parts.append(tail)
            break

        after_open = start + len(OPEN_TOOL_TAG)
        end = raw.find(CLOSE_TOOL_TAG, after_open)
        if end == -1:
            tail = raw[cursor:].strip()
            if tail:
                text_parts.append(tail)
            break

        inner = raw[after_open:end]
        parsed = _parse_tool_call_payload(inner, next_idx)
        if parsed is not None:
            before = raw[cursor:start].strip()
            if before:
                text_parts.append(before)
            tool_calls.append(parsed)
            next_idx += 1
        else:
            chunk = raw[cursor : end + len(CLOSE_TOOL_TAG)].strip()
            if chunk:
                text_parts.append(chunk)

        cursor = end + len(CLOSE_TOOL_TAG)

    return "\n".join(text_parts), tool_calls


def _cleanup_agy_conversation(agy_bin: str, conversation_id: str) -> None:
    if not conversation_id:
        return
    try:
        subprocess.run(
            [agy_bin, "conversations", "clean", "--yes", conversation_id],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=10,
            check=False,
        )
    except (subprocess.SubprocessError, OSError):
        pass


def call_agy_streaming(
    agy_bin: str,
    model: str,
    prompt_text: str,
    timeout_sec: int = 180,
    minimal_agent: bool = False,
) -> dict[str, Any]:
    """Invoke `agy` over headless NDJSON stdin/stdout and clean up conversation."""
    clean_model = model.split(":", 1)[1] if model.startswith("agy:") else model
    conversation_id = ""
    assembled_parts: list[str] = []
    usage = {
        "input_tokens": 0,
        "cache_read_tokens": 0,
        "output_tokens": 0,
        "thinking_tokens": 0,
    }
    saw_result = False
    result_response = ""
    result_error: str | None = None

    with tempfile.TemporaryDirectory(prefix="ab_agy_sbx_") as sbx_dir:
        os.chmod(sbx_dir, 0o700)
        cmd = [
            agy_bin,
            "--disable-slash-commands",
            "--sandbox",
        ]
        if minimal_agent:
            sbx_root = Path(sbx_dir)
            (sbx_root / ".git").mkdir(exist_ok=True)
            agents_dir = sbx_root / ".agents" / "agents"
            agents_dir.mkdir(parents=True, exist_ok=True)
            (agents_dir / "agd-infer.md").write_text(
                "---\n"
                "name: agd-infer\n"
                "description: Stateless inference engine for agathodaemon.\n"
                "mainAgent: true\n"
                "subagent: false\n"
                "tools: []\n"
                "skills: []\n"
                "---\n"
                "You are a concise stateless inference engine.\n",
                encoding="utf-8",
            )
            cmd.extend(["--agent", "agd-infer"])
        cmd.extend(
            [
                "--model",
                clean_model,
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--print=",
            ]
        )
        env = os.environ.copy()
        env["AGD_NO_HOOKS"] = "1"
        payload = json.dumps({"event": "user", "message": {"content": prompt_text}}) + "\n"

        try:
            proc = subprocess.run(
                cmd,
                input=payload,
                cwd=sbx_dir,
                env=env,
                capture_output=True,
                text=True,
                timeout=timeout_sec,
            )
            for raw_line in proc.stdout.splitlines():
                line = raw_line.strip()
                if not line:
                    continue
                event_obj = json.loads(line)
                ev_name = event_obj.get("event")
                if ev_name == "init":
                    cid = event_obj.get("conversation_id") or (
                        event_obj.get("init", {}).get("conversation_id")
                        if isinstance(event_obj.get("init"), dict)
                        else ""
                    )
                    if isinstance(cid, str) and cid:
                        conversation_id = cid
                elif ev_name == "step_update":
                    su = event_obj.get("step_update")
                    if not isinstance(su, dict):
                        su = event_obj
                    if su.get("step_type") == "agent_response":
                        delta = su.get("text_delta")
                        if isinstance(delta, str) and delta:
                            assembled_parts.append(delta)
                elif ev_name == "result":
                    saw_result = True
                    res = event_obj.get("result")
                    if not isinstance(res, dict):
                        res = event_obj
                    cid = res.get("conversation_id") or event_obj.get("conversation_id")
                    if isinstance(cid, str) and cid:
                        conversation_id = cid
                    status = str(res.get("status", ""))
                    if status.upper() == "ERROR":
                        err = res.get("error", "unknown error")
                        if isinstance(err, dict):
                            result_error = str(err.get("message", json.dumps(err)))
                        else:
                            result_error = str(err)
                    resp = res.get("response")
                    if isinstance(resp, str) and resp:
                        result_response = resp
                    raw_usage = res.get("usage")
                    if isinstance(raw_usage, dict):
                        for key in usage:
                            val = raw_usage.get(key)
                            if isinstance(val, (int, float)):
                                usage[key] = int(val)

            if result_error is not None:
                raise RuntimeError(f"agy returned error: {result_error}")
            if not saw_result and proc.returncode != 0:
                raise RuntimeError(
                    f"agy failed with code {proc.returncode}: {proc.stderr.strip()}"
                )
        finally:
            _cleanup_agy_conversation(agy_bin, conversation_id)

    assembled_text = "".join(assembled_parts) or result_response
    return {
        "text": assembled_text,
        "usage": usage,
        "conversation_id": conversation_id,
    }


def calibrate_agy_wrapper(agy_bin: str, model: str, timeout_sec: int = 120) -> dict[str, Any]:
    """Measure constant `agy` wrapper prompt tokens for both default and `--agent agd-infer`."""
    resp = call_agy_streaming(
        agy_bin=agy_bin,
        model=model,
        prompt_text="Reply OK",
        timeout_sec=timeout_sec,
        minimal_agent=False,
    )
    usage = resp["usage"]
    baseline = int(usage["input_tokens"]) + int(usage["cache_read_tokens"])

    agd_resp = call_agy_streaming(
        agy_bin=agy_bin,
        model=model,
        prompt_text="Reply OK",
        timeout_sec=timeout_sec,
        minimal_agent=True,
    )
    agd_usage = agd_resp["usage"]
    agd_baseline = int(agd_usage["input_tokens"]) + int(agd_usage["cache_read_tokens"])

    return {
        "wrapper_baseline_tokens": baseline,
        "agd_wrapper_baseline_tokens": agd_baseline,
        "calibration_usage": usage,
        "agd_calibration_usage": agd_usage,
        "reply_preview": resp["text"].strip()[:80],
    }


def _resolve_within_workspace(workspace_root: Path, rel_path: str) -> Path:
    root = workspace_root.resolve()
    candidate = (root / rel_path).resolve()
    if candidate != root and root not in candidate.parents:
        raise ValueError(f"path escapes workspace: {rel_path}")
    return candidate


def _execute_linear_tool(workspace_root: Path, call: dict[str, Any]) -> tuple[str, bool]:
    name = call["name"]
    args = call["arguments"] if isinstance(call["arguments"], dict) else {}
    try:
        if name == "read_file":
            path = _resolve_within_workspace(workspace_root, str(args["path"]))
            return path.read_text(encoding="utf-8"), False
        if name == "write_file":
            path = _resolve_within_workspace(workspace_root, str(args["path"]))
            content = str(args["content"])
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content, encoding="utf-8")
            return f"wrote {len(content)} bytes to {args['path']}", False
        if name == "run_cmd":
            command = str(args["command"])
            cwd_arg = args.get("cwd")
            cwd = _resolve_within_workspace(workspace_root, str(cwd_arg)) if cwd_arg else workspace_root
            proc = subprocess.run(
                command,
                shell=True,
                cwd=str(cwd),
                capture_output=True,
                text=True,
                timeout=60,
            )
            output = f"exit_code: {proc.returncode}\nstdout:\n{proc.stdout}"
            if proc.stderr:
                output += f"\nstderr:\n{proc.stderr}"
            return output, False
        return f"unknown tool: {name}", True
    except Exception as exc:
        return f"tool error ({name}): {exc}", True


def _render_linear_prompt(messages: list[dict[str, Any]]) -> str:
    tools_desc = "\n".join(
        [
            '{"name":"read_file","description":"Read full UTF-8 file contents relative to workspace root.","input_schema":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}}',
            '{"name":"write_file","description":"Write full UTF-8 file contents relative to workspace root.","input_schema":{"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]}}',
            '{"name":"run_cmd","description":"Run a shell command in workspace root or relative cwd.","input_schema":{"type":"object","properties":{"command":{"type":"string"},"cwd":{"type":"string"}},"required":["command"]}}',
        ]
    )
    parts = [
        "[HARNESS_PROTOCOL]\n"
        "You are acting strictly as a stateless LLM inference engine.\n"
        "NEVER invoke built-in editor/filesystem tools; your current working directory is an empty sandbox.\n"
        "To run tools in the target workspace, emit one or more "
        '<agd_tool_call>{"id":"call_1","name":"<tool_name>","arguments":{...}}</agd_tool_call> '
        "blocks using ONLY tools from <available_tools> and stop immediately.\n"
        "Otherwise reply directly with no <agd_tool_call> tags.\n\n"
        "<available_tools>\n"
        f"{tools_desc}\n"
        "</available_tools>\n\n"
        "<conversation_history>",
    ]
    for msg in messages:
        role = msg["role"]
        if role == "user":
            parts.append(f"<user>\n{msg['content']}\n</user>")
        elif role == "assistant":
            parts.append(f"<assistant>\n{msg['content']}\n</assistant>")
        elif role == "tool":
            parts.append(
                f"<tool_result id=\"{msg['tool_call_id']}\" is_error=\"{str(msg['is_error']).lower()}\">\n"
                f"{msg['content']}\n"
                "</tool_result>"
            )
    parts.append("</conversation_history>")
    return "\n".join(parts)


def _run_linear_loop(
    agy_bin: str,
    model: str,
    workspace_root: Path,
    messages: list[dict[str, Any]],
    totals: UsageTotals,
    wrapper_baseline_tokens: int,
    max_turns: int = 12,
    timeout_sec: int = 180,
) -> str:
    """Append-only linear transcript loop carrying full un-elided tool outputs."""
    final_text = ""
    for _ in range(max_turns):
        prompt = _render_linear_prompt(messages)
        resp = call_agy_streaming(agy_bin=agy_bin, model=model, prompt_text=prompt, timeout_sec=timeout_sec)
        u = resp["usage"]
        totals.add_call(
            input_tokens=u["input_tokens"],
            cache_read_tokens=u["cache_read_tokens"],
            output_tokens=u["output_tokens"],
            thinking_tokens=u["thinking_tokens"],
            wrapper_baseline_tokens=wrapper_baseline_tokens,
        )
        raw_text = resp["text"]
        messages.append({"role": "assistant", "content": raw_text})
        plain_text, calls = parse_agy_tool_calls(raw_text)
        if not calls:
            final_text = plain_text or raw_text
            break
        for call in calls:
            out, is_err = _execute_linear_tool(workspace_root, call)
            messages.append(
                {
                    "role": "tool",
                    "tool_call_id": call["id"],
                    "is_error": is_err,
                    "content": out,
                }
            )
    else:
        raise RuntimeError(f"linear loop exceeded max_turns={max_turns}")
    return final_text


def _verify_repos_pass(workspace_root: Path) -> dict[str, Any]:
    alpha_proc = subprocess.run(
        [sys.executable, str(workspace_root / "repo_alpha" / "run_tests.py")],
        capture_output=True,
        text=True,
        timeout=30,
    )
    beta_proc = subprocess.run(
        [sys.executable, str(workspace_root / "repo_beta" / "run_tests.py")],
        capture_output=True,
        text=True,
        timeout=30,
    )
    return {
        "alpha_passed": alpha_proc.returncode == 0,
        "beta_passed": beta_proc.returncode == 0,
        "alpha_returncode": alpha_proc.returncode,
        "beta_returncode": beta_proc.returncode,
        "both_passed": alpha_proc.returncode == 0 and beta_proc.returncode == 0,
    }


def run_linear_arm(
    agy_bin: str,
    model: str,
    workspace_root: Path,
    wrapper_baseline_tokens: int,
    max_turns_per_stage: int = 12,
    timeout_sec: int = 180,
) -> dict[str, Any]:
    """Run Arm A (LinearTranscript baseline) across all 3 stages in one transcript."""
    started = time.monotonic()
    totals = UsageTotals()
    messages: list[dict[str, Any]] = []

    messages.append(
        {
            "role": "user",
            "content": (
                "Stage 1 (repo_alpha): Inspect `repo_alpha/parser.py` using `read_file`, "
                "run `python3 run_tests.py` with `cwd=\"repo_alpha\"` using `run_cmd`, "
                "fix `repo_alpha/parser.py` using `write_file` so quoted commas are preserved, "
                "and re-run `python3 run_tests.py` (`cwd=\"repo_alpha\"`) to confirm exit code 0."
            ),
        }
    )
    stage1_reply = _run_linear_loop(
        agy_bin, model, workspace_root, messages, totals, wrapper_baseline_tokens, max_turns_per_stage, timeout_sec
    )

    messages.append(
        {
            "role": "user",
            "content": (
                "Stage 2 (repo_beta): Switch to `repo_beta`. Inspect `repo_beta/limiter.py` using `read_file`, "
                "run `python3 run_tests.py` with `cwd=\"repo_beta\"` using `run_cmd`, "
                "fix the half-open boundary bug in `repo_beta/limiter.py` using `write_file` so events at `now - window` expire, "
                "and re-run `python3 run_tests.py` (`cwd=\"repo_beta\"`) to confirm exit code 0."
            ),
        }
    )
    stage2_reply = _run_linear_loop(
        agy_bin, model, workspace_root, messages, totals, wrapper_baseline_tokens, max_turns_per_stage, timeout_sec
    )

    # Stage 3: Sub-call inheriting full accumulated linear transcript, then synthesis.
    audit_messages = list(messages)
    audit_messages.append(
        {
            "role": "user",
            "content": (
                "Audit Subagent: Inspect `repo_beta/limiter.py` and verify that the sliding-window "
                "rate limiter uses the strictly half-open window `now - window < t <= now` and appends `now` when allowed. "
                "Reply with a concise PASS/FAIL audit."
            ),
        }
    )
    audit_reply = _run_linear_loop(
        agy_bin, model, workspace_root, audit_messages, totals, wrapper_baseline_tokens, max_turns_per_stage, timeout_sec
    )

    messages.append(
        {
            "role": "user",
            "content": (
                f"Stage 3 Synthesis (audit subagent reported: {audit_reply}): "
                "Produce a 2-bullet cross-project summary of the fixes in `repo_alpha` and `repo_beta`."
            ),
        }
    )
    stage3_reply = _run_linear_loop(
        agy_bin, model, workspace_root, messages, totals, wrapper_baseline_tokens, max_turns_per_stage, timeout_sec
    )

    wall_ms = int((time.monotonic() - started) * 1000)
    verification = _verify_repos_pass(workspace_root)
    costs = compute_equivalent_costs(
        net_payload_tokens=totals.net_payload_tokens,
        output_tokens=totals.output_tokens,
        cache_read_tokens=totals.cache_read_tokens,
        gross_prompt_tokens=totals.gross_prompt_tokens,
    )
    wire_costs = compute_wire_costs(
        input_tokens=totals.input_tokens,
        cache_read_tokens=totals.cache_read_tokens,
        output_tokens=totals.output_tokens,
    )
    return {
        "arm": "A_LinearTranscript",
        "usage": asdict(totals),
        "wall_ms": wall_ms,
        "verification": verification,
        "equivalent_costs_usd": costs,
        "wire_costs_usd": wire_costs,
        "stage_replies": {
            "stage_1": stage1_reply,
            "stage_2": stage2_reply,
            "stage_3_audit": audit_reply,
            "stage_3_summary": stage3_reply,
        },
        "transcript_message_count": len(messages),
    }


def _query_agd_status(agd_bin: Path, sock: Path) -> dict[str, Any] | None:
    proc = subprocess.run(
        [str(agd_bin), "status", "--json", "--socket", str(sock)],
        capture_output=True,
        text=True,
        timeout=10,
    )
    if proc.returncode != 0:
        return None
    return json.loads(proc.stdout)


def _status_is_idle(status: dict[str, Any]) -> bool:
    if "continuum_idle" in status:
        idle = bool(status["continuum_idle"])
    else:
        idle = bool(status.get("idle", False))
    return (
        idle
        and status.get("queued_follow_ups", 0) == 0
        and status.get("queued_steers", 0) == 0
        and status.get("active_workers", 0) == 0
    )


def _send_stage_and_wait(
    agd_bin: Path,
    sock: Path,
    daemon_proc: subprocess.Popen[str],
    prompt: str,
    timeout_sec: int,
    poll_interval: float = 0.3,
) -> dict[str, Any]:
    subprocess.run(
        [str(agd_bin), "send", "--source", "live_ab_eval", "--socket", str(sock), prompt],
        check=True,
        capture_output=True,
        text=True,
        timeout=30,
    )
    # Give daemon a brief beat to pick up the queued turn before polling idle.
    time.sleep(0.15)
    deadline = time.monotonic() + timeout_sec
    last_status: dict[str, Any] = {}
    while True:
        if time.monotonic() >= deadline:
            raise TimeoutError(f"agathodaemond stage did not settle within {timeout_sec}s")
        if daemon_proc.poll() is not None:
            raise RuntimeError(
                f"agathodaemond exited unexpectedly with code {daemon_proc.returncode}"
            )
        try:
            current = _query_agd_status(agd_bin, sock)
        except (subprocess.SubprocessError, json.JSONDecodeError, OSError):
            current = None
        if isinstance(current, dict):
            last_status = current
            if _status_is_idle(current):
                return last_status
            if current.get("pending_approvals"):
                raise RuntimeError(
                    f"agathodaemond blocked on pending_approvals: {current['pending_approvals']}"
                )
        time.sleep(poll_interval)


def _shutdown_daemon(agd_bin: Path, sock: Path, daemon_proc: subprocess.Popen[str]) -> None:
    if daemon_proc.poll() is None:
        try:
            subprocess.run(
                [str(agd_bin), "shutdown", "--socket", str(sock)],
                capture_output=True,
                text=True,
                timeout=5,
                check=False,
            )
        except (subprocess.SubprocessError, OSError):
            pass
    try:
        daemon_proc.wait(timeout=5)
        return
    except subprocess.TimeoutExpired:
        pass
    daemon_proc.terminate()
    try:
        daemon_proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        daemon_proc.kill()
        daemon_proc.wait(timeout=5)


def extract_agd_usage_totals(
    status: dict[str, Any],
    wrapper_baseline_tokens: int,
) -> UsageTotals:
    """Extract `total_usage` and `llm_calls` from `agd status --json`, falling back cleanly."""
    raw_usage = status.get("total_usage")
    usage_dict = raw_usage if isinstance(raw_usage, dict) else {}

    input_tokens = int(usage_dict.get("input_tokens", 0) or 0)
    cache_read_tokens = int(
        usage_dict.get("cached_input_tokens", usage_dict.get("cache_read_tokens", 0)) or 0
    )
    output_tokens = int(usage_dict.get("output_tokens", 0) or 0)
    thinking_tokens = int(
        usage_dict.get("reasoning_tokens", usage_dict.get("thinking_tokens", 0)) or 0
    )
    llm_calls = int(status.get("llm_calls", 0) or 0)

    gross_prompt = input_tokens + cache_read_tokens
    net_payload = compute_net_payload_tokens(
        input_tokens=input_tokens,
        cache_read_tokens=cache_read_tokens,
        wrapper_baseline_tokens=wrapper_baseline_tokens,
        num_calls=llm_calls,
    )
    return UsageTotals(
        input_tokens=input_tokens,
        cache_read_tokens=cache_read_tokens,
        output_tokens=output_tokens,
        thinking_tokens=thinking_tokens,
        gross_prompt_tokens=gross_prompt,
        net_payload_tokens=net_payload,
        llm_calls=llm_calls,
    )


def run_agd_arm(
    agd_bin: Path,
    daemon_bin: Path,
    agy_bin: str,
    model: str,
    workspace_root: Path,
    wrapper_baseline_tokens: int,
    timeout_sec: int = 300,
) -> dict[str, Any]:
    """Run Arm B (CacheAwarePresent via live `agathodaemond` + `agd`) across all 3 stages."""
    started = time.monotonic()
    clean_model = model.split(":", 1)[1] if model.startswith("agy:") else model
    qualified_model = f"agy:{clean_model}"

    with tempfile.TemporaryDirectory(prefix="ab_agd_rt_") as rt_str:
        rt_dir = Path(rt_str)
        os.chmod(rt_dir, 0o700)
        sock = rt_dir / "daemon.sock"
        store_dir = rt_dir / "store"
        store_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
        config_path = rt_dir / "config.toml"
        config_path.write_text(
            f'default_model = "{qualified_model}"\n\n'
            "[providers.agy]\n"
            "enabled = true\n"
            f'agy_bin = "{agy_bin}"\n'
            "sandbox = true\n"
            "clean_conversations = true\n",
            encoding="utf-8",
        )
        policy_path = rt_dir / "policy.toml"
        policy_path.write_text(
            '[[rules]]\nprincipal = "*"\ntool = "*"\ntarget = "*"\n'
            'categories = ["credential_path", "core_protected"]\n'
            'verdict = { verdict = "deny", reason = "protected path" }\n\n'
            '[[rules]]\nprincipal = "*"\ntool = "*"\ntarget = "*"\n'
            'categories = ["worktree_edit", "worktree_test", "host_shell"]\n'
            'verdict = { verdict = "sandbox", profile = "worktree_rw_net_disabled" }\n\n'
            '[[rules]]\nprincipal = "*"\ntool = "*"\ntarget = "*"\n'
            'verdict = "allow"\n',
            encoding="utf-8",
        )
        hooks_path = rt_dir / "hooks.toml"
        hooks_path.write_text("hooks = []\n", encoding="utf-8")
        daemon_log = rt_dir / "daemon.log"

        with daemon_log.open("w", encoding="utf-8") as log_file:
            daemon_proc = subprocess.Popen(
                [
                    str(daemon_bin),
                    "--socket",
                    str(sock),
                    "--store",
                    str(store_dir),
                    "--workspace",
                    str(workspace_root),
                    "--config",
                    str(config_path),
                    "--policy",
                    str(policy_path),
                    "--hooks",
                    str(hooks_path),
                ],
                stdout=log_file,
                stderr=subprocess.STDOUT,
                text=True,
            )

        try:
            ready_deadline = time.monotonic() + 15.0
            while True:
                if daemon_proc.poll() is not None:
                    log_tail = daemon_log.read_text(encoding="utf-8", errors="replace")[-1000:]
                    raise RuntimeError(
                        f"agathodaemond exited early ({daemon_proc.returncode}): {log_tail}"
                    )
                try:
                    st = _query_agd_status(agd_bin, sock)
                except (subprocess.SubprocessError, json.JSONDecodeError, OSError):
                    st = None
                if isinstance(st, dict):
                    break
                if time.monotonic() >= ready_deadline:
                    raise TimeoutError("agathodaemond failed readiness probe within 15s")
                time.sleep(0.15)

            stage1_prompt = (
                "Stage 1: Fix `repo_alpha/parser.py` so `parse_csv_row` preserves commas inside double-quoted fields "
                "(use `fs_read` and `fs_edit_hashline` or `fs_write`). Verify `python3 repo_alpha/run_tests.py` exits 0 "
                "using `bash`, and save a 1-sentence fix note using `shard_write` into shard `project:alpha` key `fixes/parser`."
            )
            _send_stage_and_wait(agd_bin, sock, daemon_proc, stage1_prompt, timeout_sec)

            stage2_prompt = (
                "Stage 2: Fix `repo_beta/limiter.py` so `allow_request` uses the strictly half-open window "
                "`now - window < t <= now` (expiring events at `now - window`). Verify `python3 repo_beta/run_tests.py` exits 0 "
                "using `bash`, and save a 1-sentence fix note using `shard_write` into shard `project:beta` key `fixes/limiter`."
            )
            _send_stage_and_wait(agd_bin, sock, daemon_proc, stage2_prompt, timeout_sec)

            stage3_prompt = (
                "Stage 3: Use `subagent_spawn` (`role: \"explore\"`) to verify `repo_beta/limiter.py` invariants, "
                "and use `shard_recall` to recall `fixes/parser` from `project:alpha`. "
                "Then reply with a concise 2-bullet cross-project summary of both fixes."
            )
            final_status = _send_stage_and_wait(agd_bin, sock, daemon_proc, stage3_prompt, timeout_sec)
            final_status = _query_agd_status(agd_bin, sock) or final_status
        finally:
            _shutdown_daemon(agd_bin, sock, daemon_proc)

    wall_ms = int((time.monotonic() - started) * 1000)
    totals = extract_agd_usage_totals(final_status, wrapper_baseline_tokens)
    verification = _verify_repos_pass(workspace_root)
    costs = compute_equivalent_costs(
        net_payload_tokens=totals.net_payload_tokens,
        output_tokens=totals.output_tokens,
        cache_read_tokens=totals.cache_read_tokens,
        gross_prompt_tokens=totals.gross_prompt_tokens,
    )
    wire_costs = compute_wire_costs(
        input_tokens=totals.input_tokens,
        cache_read_tokens=totals.cache_read_tokens,
        output_tokens=totals.output_tokens,
    )
    return {
        "arm": "B_CacheAwarePresent",
        "usage": asdict(totals),
        "wall_ms": wall_ms,
        "verification": verification,
        "equivalent_costs_usd": costs,
        "wire_costs_usd": wire_costs,
        "daemon_status": final_status,
    }


def format_markdown_report(report: dict[str, Any]) -> str:
    """Render a crisp Markdown head-to-head A/B comparison report."""
    a = report["arm_a"]
    b = report["arm_b"]
    ua = a["usage"]
    ub = b["usage"]
    cal = report["calibration"]
    agd_base = cal.get("agd_wrapper_baseline_tokens", cal["wrapper_baseline_tokens"])

    def _pct_delta(base_val: float, new_val: float) -> str:
        if base_val <= 0:
            return "n/a"
        delta = ((new_val - base_val) / base_val) * 100.0
        return f"{delta:+.1f}%"

    lines = [
        "# Live Head-to-Head A/B Evaluation Report",
        "",
        f"- **Model:** `{report['model']}`",
        f"- **Calibration Wrapper Baseline (Default `agy` / Arm A):** `{cal['wrapper_baseline_tokens']}` tokens/call",
        f"- **Calibration Wrapper Baseline (`--agent agd-infer` / Arm B):** `{agd_base}` tokens/call",
        "",
        "## Workload & Token Telemetry",
        "",
        "| Metric | Arm A (LinearTranscript) | Arm B (CacheAwarePresent) | Delta (B vs A) |",
        "| --- | ---: | ---: | ---: |",
        f"| `repo_alpha` tests pass | {a['verification']['alpha_passed']} | {b['verification']['alpha_passed']} | - |",
        f"| `repo_beta` tests pass | {a['verification']['beta_passed']} | {b['verification']['beta_passed']} | - |",
        f"| LLM calls | {ua['llm_calls']} | {ub['llm_calls']} | {_pct_delta(ua['llm_calls'], ub['llm_calls'])} |",
        f"| Gross prompt tokens | {ua['gross_prompt_tokens']} | {ub['gross_prompt_tokens']} | {_pct_delta(ua['gross_prompt_tokens'], ub['gross_prompt_tokens'])} |",
        f"| Input tokens (uncached) | {ua['input_tokens']} | {ub['input_tokens']} | {_pct_delta(ua['input_tokens'], ub['input_tokens'])} |",
        f"| Cache read tokens | {ua['cache_read_tokens']} | {ub['cache_read_tokens']} | {_pct_delta(ua['cache_read_tokens'], ub['cache_read_tokens'])} |",
        f"| **Net payload tokens** | **{ua['net_payload_tokens']}** | **{ub['net_payload_tokens']}** | **{_pct_delta(ua['net_payload_tokens'], ub['net_payload_tokens'])}** |",
        f"| Output tokens | {ua['output_tokens']} | {ub['output_tokens']} | {_pct_delta(ua['output_tokens'], ub['output_tokens'])} |",
        f"| Thinking tokens | {ua['thinking_tokens']} | {ub['thinking_tokens']} | {_pct_delta(ua['thinking_tokens'], ub['thinking_tokens'])} |",
        f"| Wall time (ms) | {a['wall_ms']} | {b['wall_ms']} | {_pct_delta(a['wall_ms'], b['wall_ms'])} |",
        "",
        "## Equivalent API Cost (USD on Net Payload + Output Tokens)",
        "",
        "| Reference Model | Arm A (USD) | Arm B (USD) | Savings |",
        "| --- | ---: | ---: | ---: |",
    ]
    for model_name in MODEL_PRICING_PER_MTOK:
        ca = a["equivalent_costs_usd"][model_name]["cost_usd"]
        cb = b["equivalent_costs_usd"][model_name]["cost_usd"]
        lines.append(
            f"| `{model_name}` | ${ca:.6f} | ${cb:.6f} | {_pct_delta(ca, cb)} |"
        )
    if "wire_costs_usd" in a and "wire_costs_usd" in b:
        lines.extend(
            [
                "",
                "## Actual Provider Wire Cost (USD on Raw Uncached + Cached + Output Tokens)",
                "",
                "| Reference Model | Arm A Wire (USD) | Arm B Wire (USD) | Wire Savings |",
                "| --- | ---: | ---: | ---: |",
            ]
        )
        for model_name in MODEL_PRICING_PER_MTOK:
            wa = a["wire_costs_usd"][model_name]["wire_cost_usd"]
            wb = b["wire_costs_usd"][model_name]["wire_cost_usd"]
            lines.append(
                f"| `{model_name}` | ${wa:.6f} | ${wb:.6f} | {_pct_delta(wa, wb)} |"
            )
    return "\n".join(lines)


def _default_binary_path(name: str) -> Path:
    repo_root = Path(__file__).resolve().parent.parent
    for profile in ("release", "debug"):
        candidate = repo_root / "target" / profile / name
        if candidate.exists():
            return candidate
    found = shutil.which(name)
    return Path(found) if found else repo_root / "target" / "release" / name


def _default_agy_bin() -> str:
    preferred = Path("/home/nathias/.local/bin/agy")
    if preferred.is_file() and os.access(preferred, os.X_OK):
        return str(preferred)
    return shutil.which("agy") or str(preferred)


def run_ab_evaluation(
    agd_bin: Path,
    daemon_bin: Path,
    agy_bin: str,
    model: str = DEFAULT_MODEL,
    max_turns_per_stage: int = 12,
    timeout_sec: int = 300,
) -> dict[str, Any]:
    """Execute calibration, Arm A, and Arm B end-to-end on fresh isolated workspaces."""
    calibration = calibrate_agy_wrapper(agy_bin=agy_bin, model=model, timeout_sec=timeout_sec)
    baseline_a = calibration["wrapper_baseline_tokens"]
    baseline_b = calibration.get("agd_wrapper_baseline_tokens", baseline_a)

    with tempfile.TemporaryDirectory(prefix="ab_eval_ws_") as tmp_dir:
        tmp_path = Path(tmp_dir)
        ws_a = tmp_path / "arm_a"
        ws_b = tmp_path / "arm_b"
        create_ab_workspaces(ws_a)
        create_ab_workspaces(ws_b)

        arm_a = run_linear_arm(
            agy_bin=agy_bin,
            model=model,
            workspace_root=ws_a,
            wrapper_baseline_tokens=baseline_a,
            max_turns_per_stage=max_turns_per_stage,
            timeout_sec=timeout_sec,
        )
        arm_b = run_agd_arm(
            agd_bin=agd_bin,
            daemon_bin=daemon_bin,
            agy_bin=agy_bin,
            model=model,
            workspace_root=ws_b,
            wrapper_baseline_tokens=baseline_b,
            timeout_sec=timeout_sec,
        )

    return {
        "model": model,
        "calibration": calibration,
        "arm_a": arm_a,
        "arm_b": arm_b,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Live Head-to-Head A/B Evaluator: LinearTranscript vs CacheAwarePresent."
    )
    parser.add_argument("--agd-bin", type=Path, default=_default_binary_path("agd"))
    parser.add_argument("--daemon-bin", type=Path, default=_default_binary_path("agathodaemond"))
    parser.add_argument("--agy-bin", type=str, default=_default_agy_bin())
    parser.add_argument("--model", type=str, default=DEFAULT_MODEL)
    parser.add_argument("--output-json", type=Path, default=None)
    parser.add_argument("--max-turns-per-stage", type=int, default=12)
    parser.add_argument("--timeout-sec", type=int, default=300)
    args = parser.parse_args(argv)

    report = run_ab_evaluation(
        agd_bin=args.agd_bin,
        daemon_bin=args.daemon_bin,
        agy_bin=args.agy_bin,
        model=args.model,
        max_turns_per_stage=args.max_turns_per_stage,
        timeout_sec=args.timeout_sec,
    )
    md = format_markdown_report(report)
    print(md)
    print("\n## JSON Summary\n")
    print(json.dumps(report, indent=2))
    if args.output_json is not None:
        args.output_json.parent.mkdir(parents=True, exist_ok=True)
        args.output_json.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
