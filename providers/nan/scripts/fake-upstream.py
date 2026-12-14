#!/usr/bin/env python3
"""Dependency-free stub of the NaN API for credit-free relay testing.

Serves the OpenAI-compatible surface nan-proxy forwards, in the shapes its
tests and clients expect, so a whole request collection can be exercised
against the relay without spending a credit:

  GET  /healthz              stub health
  GET  /v1/models            tiny catalogue
  POST /v1/chat/completions  plain JSON, or SSE when "stream": true
  POST /v1/responses         reasoning-effort surface
  POST /v1/embeddings
  POST /v1/rerank
  POST /v2/rerank
  GET  /v1/usage

Resilience error shapes are selected by sentinel values in the request model
field, so no flags are needed:

  model "stub-429"  -> 429 with Retry-After header, code rate_limit_exceeded
  model "stub-402"  -> 402, code insufficient_balance
  model "stub-404"  -> 404, code model_not_found
  model "stub-500"  -> 500, code internal_server_error
  model "stub-stream-abort" -> SSE stream on /v1/chat/completions: two data
                               chunks, then the connection is aborted (TCP
                               RST), so the peer never sees a terminating
                               event or [DONE]

Usage:

  python3 scripts/fake-upstream.py --port 18083
  python3 scripts/fake-upstream.py --port 18083 --delay 5000   # slow upstream

Every request is logged to stderr as "<path> <status> auth=yes|no"; the
Authorization value itself is never logged or stored. Ctrl-C exits cleanly.
"""

import argparse
import json
import socket
import struct
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

MODELS = [
    "glm5.3",
    "glm5.3-flash",
    "mimo-v2.6-flash",
    "deepseek-v4-flash",
    "qwen3.8-flash",
    "hy4-flash",
    "hy4",
    "deepseek-v4-pro",
    "gemma4",
    "qwen3.6",
    "qwen4-35b-a3b",
]

# Sentinel model -> (status, error type, error code, message, extra headers).
# The type follows the same status mapping the relay's own tests pin:
# 429 is rate_limit_error, other 4xx invalid_request_error, 5xx server_error.
SENTINELS = {
    "stub-429": (429, "rate_limit_error", "rate_limit_exceeded",
                 "rate limit exceeded", {"Retry-After": "1"}),
    "stub-402": (402, "invalid_request_error", "insufficient_balance",
                 "insufficient balance", {}),
    "stub-404": (404, "invalid_request_error", "model_not_found",
                 "model not found", {}),
    "stub-500": (500, "server_error", "internal_server_error",
                 "upstream server error", {}),
}

# Sentinel model whose response is an SSE stream that dies mid-flight: the
# connection is aborted after a couple of chunks, so a proxy sees a
# mid-stream read failure instead of a clean end of stream. This is the
# sentinel that exercises nan_proxy_stream_interrupted_total end to end.
STREAM_ABORT_MODEL = "stub-stream-abort"
STREAM_ABORT_CHUNKS = 2

DELAY_MS = 0  # set from --delay before the server starts


def error_payload(status, err_type, code, message):
    return {"error": {"message": message, "type": err_type, "code": code}}


class Handler(BaseHTTPRequestHandler):
    server_version = "nan-fake-upstream/1.0"
    protocol_version = "HTTP/1.1"

    # -- plumbing ---------------------------------------------------------

    def log_request_line(self, status):
        auth = "yes" if self.headers.get("Authorization") else "no"
        sys.stderr.write("%s %d auth=%s\n" % (self.path, status, auth))
        sys.stderr.flush()

    def send_json(self, status, payload, headers=None):
        body = json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        for name, value in (headers or {}).items():
            self.send_header(name, value)
        self.end_headers()
        self.wfile.write(body)
        self.log_request_line(status)

    def send_error_response(self, model):
        status, err_type, code, message, headers = SENTINELS[model]
        time.sleep(DELAY_MS / 1000.0)
        self.send_json(status, error_payload(status, err_type, code, message),
                       headers)

    def read_body(self):
        try:
            length = int(self.headers.get("Content-Length") or 0)
        except ValueError:
            length = 0
        raw = self.rfile.read(length) if length > 0 else b""
        if not raw:
            return None
        try:
            return json.loads(raw)
        except json.JSONDecodeError:
            return None

    def sentinel_model(self, body):
        model = body.get("model") if isinstance(body, dict) else None
        return model if model in SENTINELS else None

    # -- routes ------------------------------------------------------------

    def do_GET(self):
        time.sleep(DELAY_MS / 1000.0)
        path = self.path.split("?", 1)[0]
        if path == "/healthz":
            self.send_json(200, {"ok": True})
        elif path == "/v1/models":
            self.send_json(200, {
                "object": "list",
                "data": [{"id": m, "object": "model", "created": 0,
                          "owned_by": "nan"} for m in MODELS],
            })
        elif path == "/v1/usage":
            self.send_json(200, {
                "object": "usage",
                "credits_used": 0,
                "credits_remaining": 0,
                "requests_last_minute": 0,
                "note": "nan fake upstream stub",
            })
        else:
            self.send_json(404, error_payload(404, "invalid_request_error",
                                              "not_found", "route not found"))

    def do_POST(self):
        path = self.path.split("?", 1)[0]
        body = self.read_body()
        if body is None:
            time.sleep(DELAY_MS / 1000.0)
            self.send_json(400, error_payload(400, "invalid_request_error",
                                              "invalid_json",
                                              "request body is not valid JSON"))
            return
        if (isinstance(body, dict) and body.get("model") == STREAM_ABORT_MODEL
                and path == "/v1/chat/completions"):
            self.send_stream_abort(body["model"])
            return
        sentinel = self.sentinel_model(body)
        if sentinel:
            self.send_error_response(sentinel)
            return
        time.sleep(DELAY_MS / 1000.0)
        model = body.get("model") or "stub"
        if path == "/v1/chat/completions":
            if body.get("stream") is True:
                self.send_sse(model)
            else:
                self.send_json(200, self.chat_completion(model))
        elif path == "/v1/responses":
            self.send_json(200, {
                "id": "resp-stub",
                "object": "response",
                "created": int(time.time()),
                "status": "completed",
                "model": model,
                "output": [{
                    "type": "message",
                    "content": [{"type": "output_text", "text": "stub reply"}],
                }],
            })
        elif path == "/v1/embeddings":
            self.send_json(200, {
                "object": "list",
                "model": model,
                "data": [{"object": "embedding", "index": 0,
                          "embedding": [0.0, 0.0, 0.0, 0.0]}],
            })
        elif path in ("/v1/rerank", "/v2/rerank"):
            query = body.get("query") or ""
            documents = body.get("documents") or body.get("docs") or []
            results = [{"index": i, "relevance_score": round(0.9 - 0.1 * i, 3)}
                       for i in range(len(documents))]
            self.send_json(200, {"model": model, "query": query,
                                 "results": results})
        else:
            self.send_json(404, error_payload(404, "invalid_request_error",
                                              "not_found", "route not found"))

    # -- payload builders ---------------------------------------------------

    def chat_completion(self, model):
        return {
            "id": "chatcmpl-stub",
            "object": "chat.completion",
            "created": int(time.time()),
            "model": model,
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "stub reply"},
                "finish_reason": "stop",
            }],
            "usage": {"prompt_tokens": 0, "completion_tokens": 0,
                      "total_tokens": 0},
        }

    def send_sse(self, model):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.close_connection = True
        self.end_headers()
        chunk = {
            "id": "chatcmpl-stub",
            "object": "chat.completion.chunk",
            "created": int(time.time()),
            "model": model,
            "choices": [{"index": 0,
                         "delta": {"role": "assistant", "content": "stub"},
                         "finish_reason": None}],
        }
        self.wfile.write(b"data: " + json.dumps(chunk).encode("utf-8") + b"\n\n")
        done = {"id": "chatcmpl-stub", "object": "chat.completion.chunk",
                "created": int(time.time()), "model": model,
                "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}
        self.wfile.write(b"data: " + json.dumps(done).encode("utf-8") + b"\n\n")
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()
        self.log_request_line(200)

    def send_stream_abort(self, model):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.end_headers()
        for index in range(STREAM_ABORT_CHUNKS):
            chunk = {
                "id": "chatcmpl-stub",
                "object": "chat.completion.chunk",
                "created": int(time.time()),
                "model": model,
                "choices": [{"index": 0,
                             "delta": {"content": "partial %d" % index},
                             "finish_reason": None}],
            }
            self.wfile.write(b"data: " + json.dumps(chunk).encode("utf-8") + b"\n\n")
        self.wfile.flush()
        self.log_request_line(200)
        # Abort without a terminating event: SO_LINGER with a zero timeout
        # turns the close into a TCP RST, so the peer sees a dead connection
        # mid-stream, never a clean end of stream and never [DONE]. The
        # wfile is deliberately left open: the framework flushes it again
        # after the handler returns, and _SocketWriter holds no buffer, so
        # that flush is a no-op instead of an error on a closed file.
        self.close_connection = True
        try:
            self.connection.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER,
                                       struct.pack("ii", 1, 0))
        except OSError:
            pass
        self.connection.close()

    def log_message(self, format, *args):  # silence the default stderr line
        pass


def main():
    global DELAY_MS
    parser = argparse.ArgumentParser(description="NaN API stub for relay tests")
    parser.add_argument("--port", type=int, default=18083,
                        help="listen port (default 18083)")
    parser.add_argument("--delay", type=int, default=0,
                        help="milliseconds to add before every response "
                             "(reproduce slow-upstream timeouts)")
    args = parser.parse_args()
    DELAY_MS = max(0, args.delay)

    server = ThreadingHTTPServer(("127.0.0.1", args.port), Handler)
    print("fake-upstream: listening on http://127.0.0.1:%d/v1 (delay %d ms)"
          % (args.port, DELAY_MS), flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    print("fake-upstream: stopped", flush=True)


if __name__ == "__main__":
    main()