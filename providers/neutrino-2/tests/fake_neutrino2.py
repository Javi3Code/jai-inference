#!/usr/bin/env python3
"""Fake Neutrino-2 resident endpoint for the probe suite (stdlib only).

Serves the read-only subset of the Fermion OpenAI-compatible surface the
probe runner touches — the same in-process fake-server pattern as
`providers/omlx/tests/fake_omlx.py`, for Python instead of Rust:

  GET /health        -> 200 {"status": "ok"}
  GET /v1/models     -> 200 {"object": "list", "data": [...]}

Behaviour is driven by the `mode` passed to `start()`:

  ok                 health 200; /v1/models lists the served model id
                     `neutrino-2` (the shape the real declaration pins).
  missing-model      health 200; /v1/models lists ANOTHER model id only —
                     the declared model is absent (S7: a named error,
                     never a fallback).
  bad-health-status  /health answers 503 instead of the declared 200.
  bad-models-status  /v1/models answers 500 instead of 200.
  slow-health        /health sleeps 2 seconds before answering — for the
                     bounded-timeout test (the probe's timeout must fire
                     first and the run must end with a named reason).
  redirect-health    /health answers 302 with Location: /health-target
                     (which answers 200) — for the no-redirect pin: the
                     probe must report the declared path's 3xx as
                     `unexpected-status` and never contact the target
                     (native review R3/R4).

Every request path the handler serves is appended to `REQUESTED_PATHS`
(the test process owns the fake, so tests can assert exactly which
paths a probe run contacted).

No third-party dependency, no resident process beyond this module's own
thread: `start()` binds a loopback port (ephemeral by default, or the exact
port the caller requests) and returns the server plus its port; tests shut
it down in teardown.
"""

import json
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

# The model id the real declaration (providers/neutrino-2/local-profile.json)
# pins; the fake serves it in `ok` mode so the probe's model-presence check
# exercises the same id end to end.
SERVED_MODEL_ID = "neutrino-2"

_MODE = "ok"

_HEALTH_BODY = {"status": "ok"}

# Every path this handler has served, in order; tests read it to prove
# which paths a probe run contacted (the probe must never contact a
# redirect target it was told to ignore).
REQUESTED_PATHS = []


def _models_payload(mode):
    if mode == "missing-model":
        return {"object": "list", "data": [
            {"id": "some-other-model", "object": "model",
             "owned_by": "fermion-research"},
        ]}
    return {"object": "list", "data": [
        {"id": SERVED_MODEL_ID, "object": "model",
         "owned_by": "fermion-research", "context_window": 32768},
    ]}


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):  # keep the test output readable
        pass

    def _send_json(self, status, payload):
        body = json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)
        self.close_connection = True

    def _send_redirect(self, location):
        self.send_response(302)
        self.send_header("Location", location)
        self.send_header("Content-Length", "0")
        self.end_headers()
        self.close_connection = True

    def do_GET(self):
        path = self.path.split("?", 1)[0]
        REQUESTED_PATHS.append(path)
        mode = _MODE
        if path == "/health":
            if mode == "slow-health":
                time.sleep(2.0)
            if mode == "bad-health-status":
                self._send_json(503, {"error": "degraded"})
                return
            if mode == "redirect-health":
                # The declared health path answers a redirect to a path
                # that WOULD answer 200: a runner that follows redirects
                # sees a healthy runtime; the probe must not (R3/R4).
                self._send_redirect("/health-target")
                return
            self._send_json(200, _HEALTH_BODY)
            return
        if path == "/health-target" and mode == "redirect-health":
            self._send_json(200, _HEALTH_BODY)
            return
        if path == "/v1/models":
            if mode == "bad-models-status":
                self._send_json(500, {"error": "internal"})
                return
            self._send_json(200, _models_payload(mode))
            return
        self._send_json(404, {"error": "not found"})


def start(mode="ok", port=0):
    """Start the fake endpoint in-process on a loopback port.

    `port` 0 (the default) binds an ephemeral port; a nonzero `port`
    binds exactly that port. Returns (server, port). The caller owns
    teardown: `server.shutdown()` then `server.server_close()`.
    """
    global _MODE
    _MODE = mode
    server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, server.server_address[1]


if __name__ == "__main__":
    # Standalone use (mirrors fake_omlx.py's print-the-port contract) so a
    # human can point a manual curl at it: fake_neutrino2.py [port] [mode].
    import sys

    port = int(sys.argv[1]) if len(sys.argv) > 1 else 0
    mode = sys.argv[2] if len(sys.argv) > 2 else "ok"
    server, bound = start(mode, port)
    sys.stdout.write("%d\n" % bound)
    sys.stdout.flush()
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass