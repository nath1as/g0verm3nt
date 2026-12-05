#!/usr/bin/env python3
"""Export clean ChatML / OpenAI tool-calling SFT JSONL from agathodaemon mirrors.

Reads `mirror/epoch-*.jsonl` produced by `JsonlExchangeMirror` (optionally
filtering by model, tool error rate, minimum steps, and completion status),
redacts secret patterns, and writes one SFT example per qualifying exchange.
"""

from __future__ import annotations

import argparse
import glob
import json
import os
import re
import sys
from pathlib import Path
from typing import Any

DEFAULT_SYSTEM_PROMPT = (
    "You are an efficient coding assistant. Emit tool calls directly with zero prose, "
    "batch independent reads/searches, verify edits with `verify_cmd` or tests, and give "
    "terse final answers."
)

SECRET_PATTERNS: list[tuple[re.Pattern[str], str]] = [
    (re.compile(r"\bsk-(?:ant-|proj-)?[A-Za-z0-9_-]{16,}\b"), "[REDACTED_SK]"),
    (re.compile(r"\bsyn_[A-Za-z0-9_-]{12,}\b"), "[REDACTED_SYN]"),
    (re.compile(r"\bgh[pousr]_[A-Za-z0-9]{20,}\b"), "[REDACTED_GH]"),
    (re.compile(r"\bAIza[0-9A-Za-z_-]{20,}\b"), "[REDACTED_GAPI]"),
    (re.compile(r"\bAKIA[0-9A-Z]{16}\b"), "[REDACTED_AWS]"),
    (re.compile(r"(?i)\b(Bearer\s+)[A-Za-z0-9._-]{16,}"), r"\1[REDACTED_TOKEN]"),
]


def redact_secrets(text: str) -> str:
    for pat, repl in SECRET_PATTERNS:
        text = pat.sub(repl, text)
    return text


def redact_obj(obj: Any) -> Any:
    if isinstance(obj, str):
        return redact_secrets(obj)
    if isinstance(obj, list):
        return [redact_obj(x) for x in obj]
    if isinstance(obj, dict):
        return {k: redact_obj(v) for k, v in obj.items()}
    return obj


def _extract_text_blocks(blocks: list[dict[str, Any]]) -> str:
    parts: list[str] = []
    for b in blocks:
        if b.get("type") == "text":
            txt = b.get("text")
            if isinstance(txt, str) and txt:
                parts.append(txt)
    return "\n\n".join(parts)


def load_apperception_outcomes(path: Path) -> dict[int, dict[str, Any]]:
    """Load optional `agd apperception export` JSONL keyed by turn_id."""
    by_turn: dict[int, dict[str, Any]] = {}
    with path.open("r", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            try:
                rec = json.loads(line)
            except json.JSONDecodeError:
                continue
            tid = rec.get("turn_id")
            if isinstance(tid, int):
                by_turn[tid] = rec
    return by_turn


def group_mirror_exchanges(paths: list[Path]) -> list[tuple[str, int, list[dict[str, Any]]]]:
    """Group mirror JSONL records into ordered `(session_id, seq, records)` exchanges."""
    grouped: dict[tuple[str, int], list[dict[str, Any]]] = {}
    order: list[tuple[str, int]] = []
    for p in sorted(paths):
        with p.open("r", encoding="utf-8") as f:
            for raw_line in f:
                line = raw_line.strip()
                if not line:
                    continue
                try:
                    rec = json.loads(line)
                except json.JSONDecodeError:
                    continue
                session_id = str(rec.get("sessionId") or "unknown")
                seq = rec.get("seq")
                if not isinstance(seq, int):
                    continue
                key = (session_id, seq)
                if key not in grouped:
                    grouped[key] = []
                    order.append(key)
                grouped[key].append(rec)
    return [(sid, seq, grouped[(sid, seq)]) for sid, seq in order]


def convert_exchange(
    session_id: str,
    seq: int,
    records: list[dict[str, Any]],
    *,
    system_prompt: str,
    include_thinking: bool = False,
) -> tuple[dict[str, Any] | None, dict[str, Any]]:
    """Convert one mirror exchange into a ChatML SFT example + quality metadata."""
    messages: list[dict[str, Any]] = []
    if system_prompt:
        messages.append({"role": "system", "content": system_prompt})

    assistant_steps = 0
    tool_calls_count = 0
    tool_errors_count = 0
    failed = False
    model_name: str | None = None
    open_tool_ids: list[str] = []

    for rec in records:
        msg = rec.get("message") or {}
        role = msg.get("role") or rec.get("type")
        blocks = msg.get("content") or []
        if not isinstance(blocks, list):
            blocks = []

        if model_name is None:
            cand = rec.get("model") or msg.get("model")
            if isinstance(cand, str) and cand.strip():
                model_name = cand.strip()

        if role == "user":
            tool_results = [b for b in blocks if isinstance(b, dict) and b.get("type") == "tool_result"]
            text_parts = [
                b.get("text", "")
                for b in blocks
                if isinstance(b, dict) and b.get("type") == "text" and isinstance(b.get("text"), str)
            ]
            for t in text_parts:
                if t.startswith("[stop_hook_redirect]"):
                    failed = True

            if tool_results:
                tool_msgs: list[dict[str, Any]] = []
                for tr in tool_results:
                    tid = str(tr.get("tool_use_id") or "")
                    content = tr.get("content")
                    if not isinstance(content, str):
                        content = json.dumps(content)
                    if content == "[budget_exhausted]":
                        failed = True
                    if tr.get("is_error") is True:
                        tool_errors_count += 1
                    if tid in open_tool_ids:
                        open_tool_ids.remove(tid)
                    tool_msgs.append(
                        {
                            "role": "tool",
                            "tool_call_id": tid,
                            "content": content,
                        }
                    )
                notices = "\n".join(t for t in text_parts if t and not t.startswith("[stop_hook_redirect]"))
                if notices and tool_msgs:
                    tool_msgs[-1]["content"] = f"{tool_msgs[-1]['content']}\n{notices}".strip()
                messages.extend(tool_msgs)
            else:
                text = "\n\n".join(t for t in text_parts if t)
                if text and not any(t.startswith("[stop_hook_redirect]") for t in text_parts):
                    messages.append({"role": "user", "content": text})

        elif role == "assistant":
            assistant_steps += 1
            text_parts: list[str] = []
            thinking_parts: list[str] = []
            tool_calls: list[dict[str, Any]] = []
            for b in blocks:
                if not isinstance(b, dict):
                    continue
                btype = b.get("type")
                if btype == "text" and isinstance(b.get("text"), str) and b["text"]:
                    text_parts.append(b["text"])
                elif btype == "thinking" and include_thinking:
                    th = b.get("thinking")
                    if isinstance(th, str) and th:
                        thinking_parts.append(f"<think>\n{th}\n</think>")
                elif btype == "tool_use":
                    cid = str(b.get("id") or f"call_{tool_calls_count + 1}")
                    name = str(b.get("name") or "")
                    arg_input = b.get("input", {})
                    args_str = (
                        arg_input
                        if isinstance(arg_input, str)
                        else json.dumps(arg_input, separators=(",", ":"), ensure_ascii=False)
                    )
                    tool_calls.append(
                        {
                            "id": cid,
                            "type": "function",
                            "function": {"name": name, "arguments": args_str},
                        }
                    )
                    open_tool_ids.append(cid)
                    tool_calls_count += 1

            combined_text = "\n".join(thinking_parts + text_parts).strip()
            msg_out: dict[str, Any] = {"role": "assistant"}
            if combined_text or not tool_calls:
                msg_out["content"] = combined_text
            else:
                msg_out["content"] = ""
            if tool_calls:
                msg_out["tool_calls"] = tool_calls
            messages.append(msg_out)

    # An exchange is incomplete/failed if dangling tool calls remain or it didn't end cleanly on assistant.
    if open_tool_ids or not messages or messages[-1].get("role") != "assistant":
        failed = True
    if messages and messages[-1].get("role") == "assistant" and messages[-1].get("tool_calls"):
        failed = True

    meta = {
        "session_id": session_id,
        "seq": seq,
        "model": model_name,
        "steps": assistant_steps,
        "tool_calls": tool_calls_count,
        "tool_errors": tool_errors_count,
        "failed": failed,
    }

    has_user = any(m.get("role") == "user" for m in messages)
    has_assistant = assistant_steps > 0
    if not has_user or not has_assistant:
        return None, meta

    example = redact_obj({"messages": messages, "meta": meta})
    return example, meta


def export_dataset(
    mirror_paths: list[Path],
    out_path: Path,
    *,
    model_filter: str | None = None,
    max_tool_error_rate: float = 0.25,
    min_steps: int = 1,
    include_failed: bool = False,
    include_thinking: bool = False,
    system_prompt: str = DEFAULT_SYSTEM_PROMPT,
    apperception_path: Path | None = None,
) -> dict[str, Any]:
    exchanges = group_mirror_exchanges(mirror_paths)
    app_by_turn = load_apperception_outcomes(apperception_path) if apperception_path else {}

    stats: dict[str, Any] = {
        "files_scanned": len(mirror_paths),
        "turns_total": len(exchanges),
        "turns_kept": 0,
        "dropped": {
            "empty_or_invalid": 0,
            "failed": 0,
            "min_steps": 0,
            "tool_error_rate": 0,
            "model_filter": 0,
        },
        "total_messages": 0,
        "total_tool_calls": 0,
        "estimated_tokens": 0,
    }

    out_path.parent.mkdir(parents=True, exist_ok=True)
    with out_path.open("w", encoding="utf-8") as out_f:
        for sid, seq, recs in exchanges:
            example, meta = convert_exchange(
                sid,
                seq,
                recs,
                system_prompt=system_prompt,
                include_thinking=include_thinking,
            )
            if example is None:
                stats["dropped"]["empty_or_invalid"] += 1
                continue

            app_rec = app_by_turn.get(seq)
            if app_rec and isinstance(app_rec.get("outcome"), dict):
                app_out = app_rec["outcome"]
                if app_out.get("turn_outcome") not in (None, "completed"):
                    meta["failed"] = True
                    example["meta"]["failed"] = True
                example["meta"]["apperception_escalated"] = bool(app_out.get("escalated", False))

            if model_filter:
                m_val = meta.get("model") or ""
                if model_filter.lower() not in m_val.lower():
                    stats["dropped"]["model_filter"] += 1
                    continue

            if not include_failed and meta["failed"]:
                stats["dropped"]["failed"] += 1
                continue

            if meta["steps"] < min_steps:
                stats["dropped"]["min_steps"] += 1
                continue

            tc = meta["tool_calls"]
            err_rate = (meta["tool_errors"] / tc) if tc > 0 else 0.0
            if err_rate > max_tool_error_rate:
                stats["dropped"]["tool_error_rate"] += 1
                continue

            line = json.dumps(example, ensure_ascii=False)
            out_f.write(line + "\n")
            stats["turns_kept"] += 1
            stats["total_messages"] += len(example["messages"])
            stats["total_tool_calls"] += tc
            stats["estimated_tokens"] += len(line) // 4

    return stats


def resolve_mirror_files(mirror_dir: Path | None, store_dir: Path | None) -> list[Path]:
    if mirror_dir is None:
        base = store_dir if store_dir is not None else Path.home() / ".local" / "share" / "agathodaemon"
        mirror_dir = base / "mirror"
    files = sorted(Path(p) for p in glob.glob(str(mirror_dir / "epoch-*.jsonl")))
    return files


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Export ChatML tool-calling SFT JSONL from agathodaemon mirror logs."
    )
    parser.add_argument("--mirror-dir", type=Path, default=None, help="Directory with epoch-*.jsonl files")
    parser.add_argument("--store", type=Path, default=None, help="Store home (uses <store>/mirror if --mirror-dir omitted)")
    parser.add_argument("--apperception", type=Path, default=None, help="Optional `agd apperception export` JSONL file")
    parser.add_argument("--out", type=Path, required=True, help="Output SFT JSONL path")
    parser.add_argument("--model-filter", type=str, default=None, help="Keep only turns whose model metadata matches substring")
    parser.add_argument("--max-tool-error-rate", type=float, default=0.25, help="Max allowed tool error ratio (default 0.25)")
    parser.add_argument("--min-steps", type=int, default=1, help="Minimum assistant steps per exchange (default 1)")
    parser.add_argument("--include-failed", action="store_true", help="Include failed/blocked/incomplete turns")
    parser.add_argument("--include-thinking", action="store_true", help="Wrap reasoning blocks in <think>...")
    parser.add_argument("--system-prompt", type=str, default=DEFAULT_SYSTEM_PROMPT, help="System prompt prepended to each trace")
    args = parser.parse_args(argv)

    mirror_files = resolve_mirror_files(args.mirror_dir, args.store)
    stats = export_dataset(
        mirror_files,
        args.out,
        model_filter=args.model_filter,
        max_tool_error_rate=args.max_tool_error_rate,
        min_steps=args.min_steps,
        include_failed=args.include_failed,
        include_thinking=args.include_thinking,
        system_prompt=args.system_prompt,
        apperception_path=args.apperception,
    )
    print(
        f"exported {stats['turns_kept']}/{stats['turns_total']} turns "
        f"from {stats['files_scanned']} mirror file(s) -> {args.out}\n"
        f"  messages={stats['total_messages']} tool_calls={stats['total_tool_calls']} "
        f"est_tokens={stats['estimated_tokens']}\n"
        f"  dropped={stats['dropped']}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
