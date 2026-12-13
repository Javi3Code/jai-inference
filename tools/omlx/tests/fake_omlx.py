#!/usr/bin/env python3
"""Fake OMLX upstream for the omlx CLI test suite.

Serves the subset of the OMLX HTTP API the CLI touches:
  GET  <api>/models
  POST <api>/chat/completions   (streaming chunked, streaming content-length, or JSON)

  Override with OMLX_FAKE_API_PREFIX, OMLX_FAKE_MODELS_PATH, OMLX_FAKE_CHAT_PATH.

Behaviour is driven by the environment:
  OMLX_FAKE_API_KEY   expected bearer token (default: testkey)
  OMLX_FAKE_AUTH_LOG  file that receives one Authorization header per request
  OMLX_FAKE_ALLOW_ANON=1  accept requests without a bearer token
"""

import json
import os
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

API_KEY = os.environ.get("OMLX_FAKE_API_KEY", "testkey")
AUTH_LOG = os.environ.get("OMLX_FAKE_AUTH_LOG", "")
ALLOW_ANON = os.environ.get("OMLX_FAKE_ALLOW_ANON") == "1"
# OMLX_FAKE_MODELS_MODE selects the served /models list:
#   default  the two chat models the suite has always asserted
#   empty    no models, like a server with nothing loaded
#   mixed    the two chat models plus an audio_tts model and an untyped one
#   nonchat  only models Pi cannot consume (one audio_tts, one embedding)
#   types    one entry per classification case the filter has to decide
MODELS_MODE = os.environ.get("OMLX_FAKE_MODELS_MODE") or "default"
# OMLX_FAKE_NO_STATUS=1 hides the residency/device routes, like a server older
# than OMLX 0.8: /models/status and /admin/api/device-info answer 404.
NO_STATUS = os.environ.get("OMLX_FAKE_NO_STATUS") == "1"
# Records the last request body so tests can assert what the client actually sent.
BODY_LOG = os.environ.get("OMLX_FAKE_BODY_LOG", "")
# OMLX_FAKE_CHAT_DELAY is seconds to sleep before answering a chat POST, so a
# test can hold a proxy slot open and observe backpressure. Default: no delay.
CHAT_DELAY = float(os.environ.get("OMLX_FAKE_CHAT_DELAY", "0"))
# OMLX_FAKE_STREAM_FIRST_DELAY / OMLX_FAKE_STREAM_CHUNK_DELAY slow a streamed
# answer down: the first delay holds the first response byte (TTFT becomes
# observable), the second dribbles the chunks (generation wall time grows).
# Defaults: no delay, the historical instant stream.
STREAM_FIRST_DELAY = float(os.environ.get("OMLX_FAKE_STREAM_FIRST_DELAY", "0"))
STREAM_CHUNK_DELAY = float(os.environ.get("OMLX_FAKE_STREAM_CHUNK_DELAY", "0"))

USAGE = {
    "prompt_tokens": 14,
    "completion_tokens": 8,
    "total_tokens": 22,
    "prompt_tokens_details": {"cached_tokens": 12},
    "completion_tokens_details": {"reasoning_tokens": 0},
    "time_to_first_token": 0.03,
    "total_time": 0.09,
    "generation_tokens_per_second": 149.32,
}

# OMLX_FAKE_TPS_SEQUENCE="100,100,100,20" makes each chat request report the
# next tok/s in the list (clamping to the last one), so a test can drive a
# session into real degradation. Unset: the constant above, as always.
TPS_SEQUENCE = [
    float(value)
    for value in os.environ.get("OMLX_FAKE_TPS_SEQUENCE", "").split(",")
    if value.strip()
]
_tps_lock = threading.Lock()
_tps_index = [0]


def usage_for_request():
    usage = dict(USAGE)
    if TPS_SEQUENCE:
        with _tps_lock:
            index = min(_tps_index[0], len(TPS_SEQUENCE) - 1)
            _tps_index[0] += 1
        usage["generation_tokens_per_second"] = TPS_SEQUENCE[index]
    return usage

# The fake upstream can live under any prefix and use any endpoint names, so the
# suite can prove that nothing in the client is tied to /v1, /models or
# /chat/completions.
API_PREFIX = os.environ.get("OMLX_FAKE_API_PREFIX", "/v1")
MODELS_PATH = os.environ.get("OMLX_FAKE_MODELS_PATH") or API_PREFIX + "/models"
CHAT_PATH = os.environ.get("OMLX_FAKE_CHAT_PATH") or API_PREFIX + "/chat/completions"

CHAT_MODELS = [
    {
        "id": "fake-small",
        "object": "model",
        "owned_by": "omlx",
        "model_type": "llm",
        "max_model_len": 8192,
    },
    {
        "id": "fake-vision",
        "object": "model",
        "owned_by": "omlx",
        "model_type": "vlm",
        "max_model_len": 32768,
    },
]

# A server that also serves speech and one entry with no model_type at all,
# like a real OMLX instance with a TTS model loaded next to its chat models.
MIXED_MODELS = CHAT_MODELS + [
    {
        "id": "fake-tts",
        "object": "model",
        "owned_by": "omlx",
        "model_type": "audio_tts",
        "max_model_len": 131072,
    },
    {
        "id": "fake-untyped",
        "object": "model",
        "owned_by": "omlx",
        "max_model_len": 4096,
    },
]

NON_CHAT_MODELS = [
    {
        "id": "fake-tts",
        "object": "model",
        "owned_by": "omlx",
        "model_type": "audio_tts",
        "max_model_len": 131072,
    },
    {
        "id": "fake-embed",
        "object": "model",
        "owned_by": "omlx",
        "model_type": "embedding",
        "max_model_len": 8192,
    },
]

# Every classification case the Pi filter has to decide, one model each:
# chat-capable types in any case and padding, explicitly non-chat types, and
# entries whose type carries no information at all (blank, null, number, absent).
CLASSIFICATION_MODELS = [
    {"id": "m-llm-upper", "object": "model", "owned_by": "omlx", "model_type": "LLM", "max_model_len": 8192},
    {"id": "m-llm-padded", "object": "model", "owned_by": "omlx", "model_type": "llm  ", "max_model_len": 8192},
    {"id": "m-llm-plain", "object": "model", "owned_by": "omlx", "model_type": "llm", "max_model_len": 8192},
    {"id": "m-vlm-upper", "object": "model", "owned_by": "omlx", "model_type": "VLM", "max_model_len": 32768},
    {"id": "m-vlm-plain", "object": "model", "owned_by": "omlx", "model_type": "vlm", "max_model_len": 32768},
    {"id": "m-vlm-spaced", "object": "model", "owned_by": "omlx", "model_type": " vlm ", "max_model_len": 32768},
    {"id": "m-tts-plain", "object": "model", "owned_by": "omlx", "model_type": "audio_tts", "max_model_len": 131072},
    {"id": "m-tts-mixed", "object": "model", "owned_by": "omlx", "model_type": "Audio_TTS ", "max_model_len": 131072},
    {"id": "m-embedding", "object": "model", "owned_by": "omlx", "model_type": "embedding", "max_model_len": 8192},
    {"id": "m-emptytype", "object": "model", "owned_by": "omlx", "model_type": "", "max_model_len": 8192},
    {"id": "m-blankspace", "object": "model", "owned_by": "omlx", "model_type": "   ", "max_model_len": 8192},
    {"id": "m-nulltype", "object": "model", "owned_by": "omlx", "model_type": None, "max_model_len": 8192},
    {"id": "m-numbertype", "object": "model", "owned_by": "omlx", "model_type": 7, "max_model_len": 8192},
    {"id": "m-notype", "object": "model", "owned_by": "omlx", "max_model_len": 8192},
]


def served_models():
    """The list GET <models> returns for the configured OMLX_FAKE_MODELS_MODE."""
    return {
        "default": CHAT_MODELS,
        "empty": [],
        "mixed": MIXED_MODELS,
        "nonchat": NON_CHAT_MODELS,
        "types": CLASSIFICATION_MODELS,
    }.get(MODELS_MODE, CHAT_MODELS)

PIECES = ["Hola", ", mun", "do"]
DONE_TEXT = "".join(PIECES)


def log_auth(value):
    if AUTH_LOG:
        with open(AUTH_LOG, "a", encoding="utf-8") as handle:
            handle.write(value + "\n")


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):  # keep the test output readable
        if os.environ.get("OMLX_FAKE_VERBOSE") == "1":
            sys.stderr.write("fake: " + (fmt % args) + "\n")

    # -- helpers ---------------------------------------------------------
    def _authorized(self):
        header = self.headers.get("Authorization", "")
        log_auth(header)
        if ALLOW_ANON:
            return True
        return header == "Bearer " + API_KEY

    def _read_body(self):
        length = int(self.headers.get("Content-Length") or 0)
        if length <= 0:
            return b""
        return self.rfile.read(length)

    def _send_json(self, status, payload):
        body = json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)
        self.close_connection = True

    def _send_unauthorized(self):
        self._send_json(401, {"error": {"message": "invalid api key", "type": "auth_error"}})

    def _send_chunk(self, payload):
        self.wfile.write(b"%x\r\n" % len(payload))
        self.wfile.write(payload)
        self.wfile.write(b"\r\n")
        self.wfile.flush()

    def _sse_events(self):
        events = []
        for piece in PIECES:
            events.append(
                "data: "
                + json.dumps({"choices": [{"index": 0, "delta": {"content": piece}}]})
                + "\n\n"
            )
        events.append("data: [DONE]\n\n")
        return [event.encode("utf-8") for event in events]

    # -- routes ----------------------------------------------------------
    ADMIN_STATS = {
        "total_requests": 83,
        "total_prompt_tokens": 2629467,
        "total_completion_tokens": 20227,
        "total_cached_tokens": 2567581,
        "cache_efficiency": 97.6,
        "avg_generation_tps": 164.5,
        "uptime_seconds": 11495.1,
    }
    ADMIN_USAGE = {
        "range": "today",
        "totals": {
            "requests": 92,
            "prompt_tokens": 2727969,
            "completion_tokens": 48073,
            "cached_tokens": 2654995,
        },
        "dropped_requests": 0,
    }

    # Real /v1/models/status shape: counters, memory ceiling, and per-model
    # rows with extra keys the client must drop when selecting the S7 set.
    # One loaded pinned model, one not-loaded model.
    MODELS_STATUS = {
        "model_count": 2,
        "loaded_count": 1,
        "final_ceiling": 130642149376,
        "current_model_memory": 79890890342,
        "models": [
            {
                "id": "fake-small",
                "loaded": True,
                "is_loading": False,
                "pinned": True,
                "estimated_size": 2147483648,
                "resident_estimated_size": 2204913664,
                "actual_size": 2147483648,
                "model_type": "llm",
                "max_model_len": 8192,
                "owned_by": "omlx",
            },
            {
                "id": "fake-vision",
                "loaded": False,
                "is_loading": False,
                "pinned": False,
                "estimated_size": 4294967296,
                "resident_estimated_size": 0,
                "actual_size": 0,
                "model_type": "vlm",
                "max_model_len": 32768,
                "owned_by": "omlx",
            },
        ],
    }
    # /admin/api/device-info lives at the server root, like the other admin endpoints.
    DEVICE_INFO = {
        "chip_name": "M5",
        "chip_variant": "Max",
        "memory_gb": 128,
        "gpu_cores": 40,
        "metal_performance": 1.0,
    }

    def do_GET(self):
        path = self.path.split("?", 1)[0]
        if path == API_PREFIX + "/models/status":
            if NO_STATUS:
                self._send_json(404, {"error": {"message": "not found", "type": "invalid_request"}})
                return
            if not self._authorized():
                self._send_unauthorized()
                return
            self._send_json(200, self.MODELS_STATUS)
            return
        if path == "/admin/api/device-info":
            if NO_STATUS:
                self._send_json(404, {"error": {"message": "not found", "type": "invalid_request"}})
                return
            if not self._authorized():
                self._send_unauthorized()
                return
            self._send_json(200, self.DEVICE_INFO)
            return
        if path == "/admin/api/stats":
            if not self._authorized():
                self._send_unauthorized()
                return
            self._send_json(200, self.ADMIN_STATS)
            return
        if path == "/admin/api/usage":
            if not self._authorized():
                self._send_unauthorized()
                return
            from urllib.parse import parse_qs, urlsplit

            query = parse_qs(urlsplit(self.path).query)
            range_value = (query.get("range") or ["today"])[0]
            if range_value not in ("today", "yesterday", "7d", "30d", "90d", "month"):
                self._send_json(422, {"detail": "invalid range"})
                return
            payload = dict(self.ADMIN_USAGE)
            payload["range"] = range_value
            if query.get("model"):
                payload["model"] = query["model"][0]
            self._send_json(200, payload)
            return
        if path == CHAT_PATH:
            self.send_response(405)
            self.send_header("Allow", "POST")
            self.send_header("Content-Length", "0")
            self.send_header("Connection", "close")
            self.end_headers()
            self.close_connection = True
            return
        if path != MODELS_PATH:
            self._send_json(404, {"error": {"message": "not found", "type": "invalid_request"}})
            return
        if not self._authorized():
            self._send_unauthorized()
            return
        self._send_json(200, {"object": "list", "data": served_models()})

    def do_POST(self):
        path, _, query = self.path.partition("?")
        if path != CHAT_PATH:
            self._send_json(404, {"error": {"message": "not found", "type": "invalid_request"}})
            return
        body = self._read_body()
        if CHAT_DELAY > 0:
            time.sleep(CHAT_DELAY)
        if BODY_LOG:
            with open(BODY_LOG, "w", encoding="utf-8") as handle:
                handle.write(body.decode("utf-8", "replace"))
        if not self._authorized():
            self._send_unauthorized()
            return
        try:
            request = json.loads(body or b"{}")
        except ValueError:
            self._send_json(400, {"error": {"message": "bad json", "type": "invalid_request"}})
            return

        user_text = ""
        for message in request.get("messages") or []:
            if message.get("role") == "user":
                user_text = message.get("content") or ""

        if request.get("stream") and request.get("model") != "fake-json":
            include_usage = bool((request.get("stream_options") or {}).get("include_usage"))
            self._send_stream(query, include_usage)
            return

        self._send_json(
            200,
            {
                "id": "chatcmpl-fake",
                "object": "chat.completion",
                "model": request.get("model") or "fake-small",
                "choices": [
                    {
                        "index": 0,
                        "message": {"role": "assistant", "content": DONE_TEXT + "|" + user_text},
                        "finish_reason": "stop",
                    }
                ],
                "usage": usage_for_request(),
            },
        )

    def _send_stream(self, query, include_usage=False):
        events = self._sse_events()
        if include_usage:
            events.insert(-1, ("data: " + json.dumps({"choices": [], "usage": usage_for_request()}) + "\n\n").encode("utf-8"))
        if STREAM_FIRST_DELAY > 0:
            time.sleep(STREAM_FIRST_DELAY)
        if "framing=length" in query:
            body = b"".join(events)
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(body)
            self.close_connection = True
            return

        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Transfer-Encoding", "chunked")
        self.send_header("Connection", "close")
        self.end_headers()
        for event in events:
            if STREAM_CHUNK_DELAY > 0:
                time.sleep(STREAM_CHUNK_DELAY)
            self._send_chunk(event)
        self.wfile.write(b"0\r\n\r\n")
        self.wfile.flush()
        self.close_connection = True


def main():
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 0
    server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    sys.stdout.write("%d\n" % server.server_address[1])
    sys.stdout.flush()
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
