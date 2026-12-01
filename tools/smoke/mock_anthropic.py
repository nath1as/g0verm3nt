"""Mock Anthropic-dialect SSE server for the smoke test.

Usage: python3 -I mock_anthropic.py PORT LOGFILE

Every POST is appended to LOGFILE as one JSON line (path, auth prefix, model, stream, ...)
and answered with a fixed streamed reply, REPLY below. Dependency-free.
"""

import json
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


def make_handler(log):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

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
                "messages": len(body.get("messages") or []),
            }
            log.write(json.dumps(record) + "\n")
            log.flush()
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.end_headers()
            for name, data in sse_events(body.get("model")):
                self.wfile.write(f"event: {name}\ndata: {json.dumps(data)}\n\n".encode())
                self.wfile.flush()

    return Handler


def main():
    port, logfile = int(sys.argv[1]), sys.argv[2]
    with open(logfile, "a") as log:
        ThreadingHTTPServer(("127.0.0.1", port), make_handler(log)).serve_forever()


if __name__ == "__main__":
    main()
