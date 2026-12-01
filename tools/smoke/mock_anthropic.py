"""Mock Anthropic-dialect SSE server for the smoke test.

Usage: python3 -I mock_anthropic.py PORT LOGFILE [SCRIPTFILE]

Every POST is appended to LOGFILE as one JSON line (path, auth prefix, model, stream, ...).
Without SCRIPTFILE each is answered with a fixed streamed reply, REPLY below.

With SCRIPTFILE (a JSON list) the n-th POST is answered with the n-th entry (the last entry
repeats once the list is exhausted):

    {"text": "final words"}                        a plain text turn
    {"tool": "fs_write", "input": {...}, "id": "toolu_1"}   a tool_use turn

With the environment variable MOCK_ACCEPT_KEY set, a request whose `Authorization: Bearer` or
`x-api-key` is not exactly that key is answered with 401 (and logged with "key_ok": false); the
log never contains the key. Without it every request is accepted ("key_ok": null).

A GET whose path ends in `/models` (a provider's model listing) is answered with two model ids,
`mock-live-alpha` and `mock-live-beta`, in the OpenAI/Synthetic shape (`data[].id`). It is logged
to LOGFILE + ".get" (path and auth kind only, never the key), not to LOGFILE, so request counts
of the inference calls are unchanged. Any other GET is a 404.

With the environment variable MOCK_MARKER_SCRIPT (a JSON file `{"marker": "...", "script": [...]}`)
the mock answers as before until a user message contains the marker: that request and the ones
carrying its tool results are then answered with the entries of `script` in order (the same entry
shapes as SCRIPTFILE); afterwards it goes back to the fixed reply. This lets one mock serve both
the plain checks and one scripted tool turn.

The log line of a scripted run also records `tool_results`: the tool_result blocks of the last
message (tool_use_id, is_error and the first 400 characters of the content), so a test can see
what the daemon sent back. Dependency-free.
"""

import json
import os
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

REPLY = ("Hello from ", "mock synthetic.")


def sse_events(model):
    def delta(text):
        return {
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": text},
        }

    start = {
        "type": "message_start",
        "message": {
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": model,
            "content": [],
            "stop_reason": None,
            "usage": {"input_tokens": 12, "output_tokens": 0},
        },
    }
    block = {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}
    yield "message_start", start
    yield "content_block_start", block
    for part in REPLY:
        yield "content_block_delta", delta(part)
    yield "content_block_stop", {"type": "content_block_stop", "index": 0}
    yield "message_delta", {
        "type": "message_delta",
        "delta": {"stop_reason": "end_turn"},
        "usage": {"output_tokens": 5},
    }
    yield "message_stop", {"type": "message_stop"}


def scripted_events(model, entry):
    """SSE events for one scripted turn."""
    start = {
        "type": "message_start",
        "message": {
            "id": "msg_s",
            "type": "message",
            "role": "assistant",
            "model": model,
            "content": [],
            "stop_reason": None,
            "usage": {"input_tokens": 12, "output_tokens": 0},
        },
    }
    yield "message_start", start
    if "tool" in entry:
        yield "content_block_start", {
            "type": "content_block_start",
            "index": 0,
            "content_block": {
                "type": "tool_use",
                "id": entry.get("id", "toolu_smoke"),
                "name": entry["tool"],
                "input": entry.get("input", {}),
            },
        }
        stop = "tool_use"
    else:
        yield "content_block_start", {
            "type": "content_block_start",
            "index": 0,
            "content_block": {"type": "text", "text": entry.get("text", "")},
        }
        stop = "end_turn"
    yield "content_block_stop", {"type": "content_block_stop", "index": 0}
    yield "message_delta", {
        "type": "message_delta",
        "delta": {"stop_reason": stop},
        "usage": {"output_tokens": 5},
    }
    yield "message_stop", {"type": "message_stop"}


def tool_results(body):
    """The tool_result blocks of the last message, content cut to 400 characters."""
    messages = body.get("messages") or []
    if not messages or not isinstance(messages[-1].get("content"), list):
        return []
    out = []
    for block in messages[-1]["content"]:
        if block.get("type") != "tool_result":
            continue
        content = block.get("content")
        if isinstance(content, list):
            content = "".join(c.get("text", "") for c in content if isinstance(c, dict))
        out.append(
            {
                "tool_use_id": block.get("tool_use_id"),
                "is_error": bool(block.get("is_error")),
                "content": (content or "")[:400],
            }
        )
    return out


def key_state(headers):
    """None when no key is required, else whether the request carried it."""
    required = os.environ.get("MOCK_ACCEPT_KEY")
    if not required:
        return None
    bearer = headers.get("authorization") or ""
    return bearer == "Bearer " + required or headers.get("x-api-key") == required


def message_text(message):
    content = message.get("content")
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return "".join(b.get("text", "") for b in content if isinstance(b, dict))
    return ""


def has_tool_result(message):
    content = message.get("content")
    return isinstance(content, list) and any(
        isinstance(b, dict) and b.get("type") == "tool_result" for b in content
    )


def make_handler(log, script, get_log=None, marker=None):
    counter = {"n": 0}
    turn = {"on": False, "idx": 0}

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            path = self.path.split("?", 1)[0]
            if not path.endswith("/models"):
                self.send_response(404)
                self.send_header("content-length", "0")
                self.end_headers()
                return
            if get_log is not None:
                get_log.write(
                    json.dumps(
                        {
                            "path": self.path,
                            "bearer": (self.headers.get("authorization") or "")[:7],
                            "xkey": bool(self.headers.get("x-api-key")),
                            "key_ok": key_state(self.headers),
                        }
                    )
                    + "\n"
                )
                get_log.flush()
            payload = json.dumps(
                {"data": [{"id": "mock-live-alpha"}, {"id": "mock-live-beta"}]}
            ).encode()
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def do_POST(self):
            length = int(self.headers.get("content-length", 0))
            try:
                body = json.loads(self.rfile.read(length))
            except ValueError:
                body = {}
            record = {
                "path": self.path,
                "auth": (self.headers.get("authorization") or "")[:7],  # "Bearer " only
                "xkey": bool(self.headers.get("x-api-key")),
                "model": body.get("model"),
                "stream": body.get("stream"),
                "tools": len(body.get("tools") or []),
                "tool_names": [t.get("name") for t in (body.get("tools") or [])],
                "messages": len(body.get("messages") or []),
                "max_tokens": body.get("max_tokens"),
                "key_ok": key_state(self.headers),
            }
            if script or marker:
                record["tool_results"] = tool_results(body)
            log.write(json.dumps(record) + "\n")
            log.flush()
            if record["key_ok"] is False:
                payload = json.dumps(
                    {"type": "error", "error": {"type": "authentication_error", "message": "invalid x-api-key"}}
                ).encode()
                self.send_response(401)
                self.send_header("content-type", "application/json")
                self.send_header("content-length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
                return
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.end_headers()
            messages = body.get("messages") or []
            last = messages[-1] if messages else {}
            if marker and not has_tool_result(last) and marker["marker"] in message_text(last):
                turn["on"], turn["idx"] = True, 0
            if script:
                entry = script[min(counter["n"], len(script) - 1)]
                counter["n"] += 1
                events = scripted_events(body.get("model"), entry)
            elif marker and turn["on"]:
                entries = marker["script"]
                entry = entries[min(turn["idx"], len(entries) - 1)]
                turn["idx"] += 1
                if turn["idx"] >= len(entries):
                    turn["on"] = False
                events = scripted_events(body.get("model"), entry)
            else:
                events = sse_events(body.get("model"))
            for name, data in events:
                self.wfile.write(f"event: {name}\ndata: {json.dumps(data)}\n\n".encode())
                self.wfile.flush()

    return Handler


def main():
    port, logfile = int(sys.argv[1]), sys.argv[2]
    script = None
    if len(sys.argv) > 3:
        with open(sys.argv[3]) as f:
            script = json.load(f)
    marker = None
    if os.environ.get("MOCK_MARKER_SCRIPT"):
        with open(os.environ["MOCK_MARKER_SCRIPT"]) as f:
            marker = json.load(f)
    with open(logfile, "a") as log, open(logfile + ".get", "a") as get_log:
        ThreadingHTTPServer(
            ("127.0.0.1", port), make_handler(log, script, get_log, marker)
        ).serve_forever()


if __name__ == "__main__":
    main()
