#!/usr/bin/env python3
"""Unit tests for tools/export_lora_traces.py."""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import export_lora_traces as exp


def make_record(
    *,
    rec_type: str,
    session_id: str,
    seq: int,
    role: str,
    content: list[dict],
    model: str | None = None,
) -> dict:
    rec: dict = {
        "type": rec_type,
        "sessionId": session_id,
        "seq": seq,
        "isSidechain": False,
        "timestampMs": 1000 + seq,
        "message": {"role": role, "content": content},
    }
    if model is not None:
        rec["model"] = model
    return rec


class ExportLoraTracesTest(unittest.TestCase):
    def test_converts_tool_call_exchange_and_redacts_secrets(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            mirror_dir = Path(tmp) / "mirror"
            mirror_dir.mkdir()
            epoch = mirror_dir / "epoch-000001.jsonl"
            out = Path(tmp) / "sft.jsonl"

            records = [
                # Turn 1: clean multi-step tool trace with a secret inside tool output
                make_record(
                    rec_type="user",
                    session_id="cont-1",
                    seq=1,
                    role="user",
                    content=[{"type": "text", "text": "Fix bug in app.py"}],
                ),
                make_record(
                    rec_type="assistant",
                    session_id="cont-1",
                    seq=1,
                    role="assistant",
                    model="synthetic:syn:large:text",
                    content=[
                        {
                            "type": "tool_use",
                            "id": "call_1",
                            "name": "fs_read",
                            "input": {"path": "app.py"},
                        }
                    ],
                ),
                make_record(
                    rec_type="user",
                    session_id="cont-1",
                    seq=1,
                    role="user",
                    content=[
                        {
                            "type": "tool_result",
                            "tool_use_id": "call_1",
                            "content": "API_KEY=syn_abc1234567890xyz sk-ant-secret1234567890",
                            "is_error": False,
                        }
                    ],
                ),
                make_record(
                    rec_type="assistant",
                    session_id="cont-1",
                    seq=1,
                    role="assistant",
                    model="synthetic:syn:large:text",
                    content=[{"type": "text", "text": "Fixed app.py."}],
                ),
                # Turn 2: failed stop hook -> dropped by default
                make_record(
                    rec_type="user",
                    session_id="cont-1",
                    seq=2,
                    role="user",
                    content=[{"type": "text", "text": "Run tests"}],
                ),
                make_record(
                    rec_type="assistant",
                    session_id="cont-1",
                    seq=2,
                    role="assistant",
                    model="synthetic:syn:large:text",
                    content=[{"type": "text", "text": "Looks done."}],
                ),
                make_record(
                    rec_type="user",
                    session_id="cont-1",
                    seq=2,
                    role="user",
                    content=[{"type": "text", "text": "[stop_hook_redirect] tests failing"}],
                ),
                # Turn 3: high tool error rate (100% -> dropped by max_tool_error_rate=0.25)
                make_record(
                    rec_type="user",
                    session_id="cont-1",
                    seq=3,
                    role="user",
                    content=[{"type": "text", "text": "Inspect file"}],
                ),
                make_record(
                    rec_type="assistant",
                    session_id="cont-1",
                    seq=3,
                    role="assistant",
                    model="synthetic:syn:large:text",
                    content=[
                        {
                            "type": "tool_use",
                            "id": "call_3",
                            "name": "fs_read",
                            "input": {"path": "missing.py"},
                        }
                    ],
                ),
                make_record(
                    rec_type="user",
                    session_id="cont-1",
                    seq=3,
                    role="user",
                    content=[
                        {
                            "type": "tool_result",
                            "tool_use_id": "call_3",
                            "content": "not found",
                            "is_error": True,
                        }
                    ],
                ),
                make_record(
                    rec_type="assistant",
                    session_id="cont-1",
                    seq=3,
                    role="assistant",
                    model="synthetic:syn:large:text",
                    content=[{"type": "text", "text": "File missing."}],
                ),
            ]
            epoch.write_text("\n".join(json.dumps(r) for r in records) + "\n", encoding="utf-8")

            stats = exp.export_dataset(
                [epoch],
                out,
                model_filter="syn:large",
                max_tool_error_rate=0.25,
                min_steps=1,
            )
            self.assertEqual(stats["turns_total"], 3)
            self.assertEqual(stats["turns_kept"], 1)
            self.assertEqual(stats["dropped"]["failed"], 1)
            self.assertEqual(stats["dropped"]["tool_error_rate"], 1)

            rows = [json.loads(l) for l in out.read_text(encoding="utf-8").splitlines() if l.strip()]
            self.assertEqual(len(rows), 1)
            msgs = rows[0]["messages"]
            self.assertEqual([m["role"] for m in msgs], ["system", "user", "assistant", "tool", "assistant"])
            self.assertEqual(msgs[2]["tool_calls"][0]["function"]["name"], "fs_read")
            self.assertEqual(msgs[2]["tool_calls"][0]["function"]["arguments"], '{"path":"app.py"}')
            self.assertNotIn("syn_abc1234567890xyz", msgs[3]["content"])
            self.assertNotIn("sk-ant-secret1234567890", msgs[3]["content"])
            self.assertIn("[REDACTED_SYN]", msgs[3]["content"])
            self.assertIn("[REDACTED_SK]", msgs[3]["content"])


if __name__ == "__main__":
    unittest.main()
