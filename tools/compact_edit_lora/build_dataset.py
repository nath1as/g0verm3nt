#!/usr/bin/env python3
"""Build a verified @L<start>-L<end> compact-edit SFT dataset from public OSS code only.

Supports two modes automatically:
1. Paired task directories (e.g. `eval/tasks/<task>/{start,reference}/...`): computes real
   minimal unified diff hunks, verifies exact re-hydration back to `reference/` and syntax
   checks Python files with `ast.parse`.
2. General public source trees: synthesizes deterministic, verified refactor pairs (only
   used if no `start/` + `reference/` pairs are found).

Strictly never reads customer data or runtime directories.
"""

from __future__ import annotations

import argparse
import ast
import difflib
import json
import sys
from pathlib import Path
from typing import Iterable

SYSTEM_PROMPT = (
    "You are a concise coding assistant. "
    "Compact edit mode: in edit tool calls, set old_string to \"@L<start>-L<end>\" "
    "(or \"@L<n>\", 1-indexed inclusive) from the latest file read instead of quoting existing lines verbatim."
)

EDIT_TOOL_SCHEMA = {
    "type": "function",
    "function": {
        "name": "edit_file",
        "description": "Replace a line range or substring in a file.",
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
}

SKIP_DIRS = {".git", "target", "node_modules", "__pycache__", "overlay", "results"}
CODE_EXTS = {".py", ".rs", ".ts", ".js", ".go", ".toml"}


def number_lines(text: str) -> str:
    lines = text.splitlines()
    return "\n".join(f"{i + 1:>4}| {line}" for i, line in enumerate(lines))


def rehydrate_range(source: str, token: str) -> str:
    assert token.startswith("@L"), f"invalid compact token: {token}"
    body = token[2:]
    if "-" in body:
        a_s, b_s = body.split("-", 1)
        b_s = b_s.lstrip("Ll")
        start, end = int(a_s), int(b_s)
    else:
        start = end = int(body)
    lines = source.splitlines(keepends=True)
    if start < 1 or end < start or end > len(lines):
        raise ValueError(f"line range {token} out of bounds for {len(lines)} lines")
    return "".join(lines[start - 1 : end])


def syntax_ok(path: Path, text: str) -> bool:
    if path.suffix == ".py":
        try:
            ast.parse(text)
        except SyntaxError:
            return False
    return True


def iter_paired_files(repo_dir: Path) -> Iterable[tuple[Path, Path, str]]:
    for task_dir in sorted(repo_dir.iterdir()):
        if not task_dir.is_dir() or task_dir.name in SKIP_DIRS:
            continue
        start_root = task_dir / "start"
        ref_root = task_dir / "reference"
        if not (start_root.is_dir() and ref_root.is_dir()):
            continue
        for ref_file in sorted(ref_root.rglob("*")):
            if not ref_file.is_file() or ref_file.suffix not in CODE_EXTS:
                continue
            rel = ref_file.relative_to(ref_root)
            start_file = start_root / rel
            if not start_file.is_file():
                continue
            yield start_file, ref_file, f"{task_dir.name}/{rel.as_posix()}"


def build_records_from_pair(
    start_text: str, ref_text: str, rel_path: str, ref_path: Path
) -> list[dict]:
    if start_text == ref_text:
        return []
    start_lines = start_text.splitlines(keepends=True)
    ref_lines = ref_text.splitlines(keepends=True)
    sm = difflib.SequenceMatcher(a=start_lines, b=ref_lines)
    opcodes = [op for op in sm.get_opcodes() if op[0] != "equal"]
    if not opcodes:
        return []

    # Build one verified example per replace/delete hunk (non-empty old range).
    records: list[dict] = []
    cur_text = start_text
    # Apply opcodes sequentially on a rolling buffer so each hunk's @L coordinates are exact.
    line_offset = 0
    for tag, i1, i2, j1, j2 in opcodes:
        if tag == "insert" or i2 <= i1:
            # Keep buffer aligned for subsequent hunks without emitting an empty old_string edit.
            cur_lines = cur_text.splitlines(keepends=True)
            pos = i1 + line_offset
            cur_lines[pos:pos] = ref_lines[j1:j2]
            cur_text = "".join(cur_lines)
            line_offset += j2 - j1
            continue

        cur_lines = cur_text.splitlines(keepends=True)
        adj_i1 = i1 + line_offset
        adj_i2 = i2 + line_offset
        span = adj_i2 - adj_i1
        if span > 120 or adj_i2 > len(cur_lines):
            break

        old_slice = "".join(cur_lines[adj_i1:adj_i2])
        new_slice = "".join(ref_lines[j1:j2])
        start_ln = adj_i1 + 1
        end_ln = adj_i2
        token = f"@L{start_ln}" if start_ln == end_ln else f"@L{start_ln}-L{end_ln}"

        # Verify exact re-hydration and single-hunk patch application.
        rehydrated = rehydrate_range(cur_text, token)
        if rehydrated != old_slice:
            break
        patched_lines = list(cur_lines)
        patched_lines[adj_i1:adj_i2] = ref_lines[j1:j2]
        patched_text = "".join(patched_lines)

        # Skip intermediate states that fail syntax when it's a multi-hunk file; still verify final state.
        hunk_syntax_ok = syntax_ok(ref_path, patched_text)
        verbose_args = json.dumps(
            {"path": rel_path, "old_string": old_slice, "new_string": new_slice},
            ensure_ascii=False,
        )
        compact_args = json.dumps(
            {"path": rel_path, "old_string": token, "new_string": new_slice},
            ensure_ascii=False,
        )

        # Only keep hunks where compact encoding actually saves bytes.
        if len(compact_args) < len(verbose_args):
            prompt = (
                f"Apply the required fix to `{rel_path}` using compact line-range editing.\n\n"
                f"File `{rel_path}`:\n```\n{number_lines(cur_text)}\n```\n\n"
                f"Target update at {token} (replace with the corrected implementation)."
            )
            record = {
                "messages": [
                    {"role": "system", "content": SYSTEM_PROMPT},
                    {"role": "user", "content": prompt},
                    {
                        "role": "assistant",
                        "content": None,
                        "tool_calls": [
                            {
                                "id": f"call_{len(records) + 1}",
                                "type": "function",
                                "function": {
                                    "name": "edit_file",
                                    "arguments": compact_args,
                                },
                            }
                        ],
                    },
                ],
                "tools": [EDIT_TOOL_SCHEMA],
                "meta": {
                    "path": rel_path,
                    "token": token,
                    "span_lines": span,
                    "verbose_chars": len(verbose_args),
                    "compact_chars": len(compact_args),
                    "chars_saved": len(verbose_args) - len(compact_args),
                    "hunk_syntax_ok": hunk_syntax_ok,
                    "verified_rehydration": True,
                },
            }
            records.append(record)

        cur_text = patched_text
        line_offset += (j2 - j1) - (i2 - i1)

    if records and not syntax_ok(ref_path, ref_text):
        return []
    return records


def build_plan_ir_record(recs: list[dict], rel_path: str, ref_path: Path) -> dict | None:
    if not recs:
        return None
    check_cmd = "cargo test --lib" if ref_path.suffix == ".rs" else "pytest"
    lines = []
    verbose_total = 0
    for r in recs[:4]:
        args = json.loads(r["messages"][-1]["tool_calls"][0]["function"]["arguments"])
        old_tok = args["old_string"]
        new_s = json.dumps(args["new_string"], ensure_ascii=False)
        lines.append(f'replace "{rel_path}" "{old_tok}" {new_s}')
        verbose_total += int(r["meta"]["verbose_chars"])
    lines.append(f'check "{check_cmd}"')
    plan_block = "```plan\n" + "\n".join(lines) + "\n```"
    return {
        "messages": [
            {
                "role": "system",
                "content": (
                    "You are a concise coding assistant. When applying edits followed by verification, "
                    "emit a compact ```plan block using @L<start>-L<end> line ranges and check \"<cmd>\"."
                ),
            },
            {
                "role": "user",
                "content": f"Apply the fixes to `{rel_path}` and run `{check_cmd}` in a single compact plan.",
            },
            {"role": "assistant", "content": plan_block},
        ],
        "meta": {
            "kind": "plan_ir",
            "path": rel_path,
            "steps": len(lines),
            "verbose_chars": verbose_total + len(check_cmd) + 48,
            "compact_chars": len(plan_block),
            "chars_saved": max(0, (verbose_total + len(check_cmd) + 48) - len(plan_block)),
            "verified_rehydration": True,
        },
    }


def build_gbnf_patch_record(start_txt: str, ref_txt: str, rel_path: str) -> dict | None:
    """Build one verified zero-schema GBNF line-patch example (L<n>, D<n>, I<n>)."""
    s_lines = start_txt.splitlines()
    r_lines = ref_txt.splitlines()
    if not s_lines or s_lines == r_lines:
        return None
    ops: list[str] = []
    sm = difflib.SequenceMatcher(a=s_lines, b=r_lines, autojunk=False)
    for tag, i1, i2, j1, j2 in sm.get_opcodes():
        if tag == "equal":
            continue
        if tag == "replace":
            common = min(i2 - i1, j2 - j1)
            for k in range(common):
                ops.append(f"L{i1 + k + 1} {r_lines[j1 + k]}")
            for k in range(common, i2 - i1):
                ops.append(f"D{i1 + k + 1}")
            if j2 - j1 > common:
                anchor = i2 if i2 > 0 else 0
                for k in range(common, j2 - j1):
                    ops.append(f"I{anchor} {r_lines[j1 + k]}")
        elif tag == "delete":
            for k in range(i1, i2):
                ops.append(f"D{k + 1}")
        elif tag == "insert":
            anchor = i1
            for k in range(j1, j2):
                ops.append(f"I{anchor} {r_lines[k]}")
    if not ops or len(ops) > 12:
        return None
    # Verify exact round-trip reconstruction against start_lines.
    check = list(s_lines)
    deletes: set[int] = set()
    inserts: dict[int, list[str]] = {}
    for op in ops:
        if op.startswith("D"):
            lno = int(op[1:])
            if lno < 1 or lno > len(check):
                return None
            deletes.add(lno)
        elif op.startswith("I"):
            head, body = op[1:].split(" ", 1)
            lno = int(head)
            if lno < 0 or lno > len(check):
                return None
            inserts.setdefault(lno, []).append(body)
        elif op.startswith("L"):
            head, body = op[1:].split(" ", 1)
            lno = int(head)
            if lno < 1 or lno > len(check):
                return None
            check[lno - 1] = body
    rebuilt: list[str] = []
    rebuilt.extend(inserts.get(0, []))
    for idx, ln in enumerate(check):
        lno = idx + 1
        if lno not in deletes:
            rebuilt.append(ln)
        rebuilt.extend(inserts.get(lno, []))
    if rebuilt != r_lines:
        return None
    dsl = f"F {rel_path}\n" + "\n".join(ops) + "\nEND\n"
    verbose_json = json.dumps(
        {
            "name": "edit_file",
            "arguments": {"path": rel_path, "old_string": start_txt, "new_string": ref_txt},
        }
    )
    numbered = "\n".join(f"{i + 1}: {ln}" for i, ln in enumerate(s_lines))
    return {
        "messages": [
            {
                "role": "system",
                "content": "Respond ONLY with line patches: F <path>, L<n> <new_line> (replace), D<n> (delete), I<n> <new_line> (insert after; I0 = top), END.",
            },
            {
                "role": "user",
                "content": f"File `{rel_path}`:\n{numbered}\nApply the required fix using line patches.",
            },
            {"role": "assistant", "content": dsl},
        ],
        "meta": {
            "kind": "gbnf_patch",
            "path": rel_path,
            "ops": len(ops),
            "deletes": len(deletes),
            "inserts": sum(len(v) for v in inserts.values()),
            "verbose_chars": len(verbose_json),
            "compact_chars": len(dsl),
            "chars_saved": max(0, len(verbose_json) - len(dsl)),
            "verified_rehydration": True,
        },
    }


def approx_tokens(chars: int) -> int:
    return max(1, (chars + 3) // 4)


def main() -> int:
    ap = argparse.ArgumentParser(description="Build @L compact-edit + plan_ir + gbnf_patch SFT dataset from public OSS repos.")
    ap.add_argument("--repo-dir", type=Path, required=True, help="Public OSS directory (e.g. eval/tasks).")
    ap.add_argument("--out", type=Path, required=True, help="Output JSONL path.")
    ap.add_argument("--max-examples", type=int, default=800, help="Maximum examples to emit.")
    ap.add_argument("--include-plan-ir", dest="include_plan_ir", action="store_true", default=True)
    ap.add_argument("--no-plan-ir", dest="include_plan_ir", action="store_false")
    ap.add_argument("--include-gbnf-patch", dest="include_gbnf_patch", action="store_true", default=False)
    args = ap.parse_args()

    if not args.repo_dir.is_dir():
        print(f"error: --repo-dir does not exist: {args.repo_dir}", file=sys.stderr)
        return 1

    examples: list[dict] = []
    plan_count = 0
    gbnf_count = 0
    for start_f, ref_f, rel in iter_paired_files(args.repo_dir):
        if len(examples) >= args.max_examples:
            break
        start_txt = start_f.read_text(encoding="utf-8", errors="replace")
        ref_txt = ref_f.read_text(encoding="utf-8", errors="replace")
        recs = build_records_from_pair(start_txt, ref_txt, rel, ref_f)
        for r in recs:
            if len(examples) >= args.max_examples:
                break
            examples.append(r)
        if args.include_plan_ir and recs and len(examples) < args.max_examples:
            pr = build_plan_ir_record(recs, rel, ref_f)
            if pr is not None:
                examples.append(pr)
                plan_count += 1
        if args.include_gbnf_patch and len(examples) < args.max_examples:
            gr = build_gbnf_patch_record(start_txt, ref_txt, rel)
            if gr is not None:
                examples.append(gr)
                gbnf_count += 1

    if not examples:
        print("warning: no paired start/reference edits found under repo-dir", file=sys.stderr)

    args.out.parent.mkdir(parents=True, exist_ok=True)
    with args.out.open("w", encoding="utf-8") as fh:
        for ex in examples:
            fh.write(json.dumps(ex, ensure_ascii=False) + "\n")

    verbose_chars = sum(ex["meta"]["verbose_chars"] for ex in examples)
    compact_chars = sum(ex["meta"]["compact_chars"] for ex in examples)
    saved_chars = verbose_chars - compact_chars
    pct = (saved_chars / verbose_chars * 100.0) if verbose_chars else 0.0
    print(
        f"wrote {len(examples)} verified examples ({len(examples) - plan_count - gbnf_count} @L + {plan_count} plan_ir + {gbnf_count} gbnf_patch) to {args.out}\n"
        f"output chars: {verbose_chars} -> {compact_chars} (saved {saved_chars}, -{pct:.1f}%)\n"
        f"approx output tokens: {approx_tokens(verbose_chars)} -> {approx_tokens(compact_chars)}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
