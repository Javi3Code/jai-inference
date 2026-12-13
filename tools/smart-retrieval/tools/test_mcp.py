"""End-to-end check of the stdio MCP server, hermetic by construction.

Why the child environment is scrubbed -- do not undo it:
this suite used to hand the server the developer's own environment. With a real
``NAN_API_KEY`` exported, running it performed **live** rerank calls and
persisted the scores into the real state directory
(``~/.engram/smart-retrieval/rerank.json``, beside ``embeddings.json``): a test
that spends quota and writes, outside the worktree, into state that outlives it.
So the server gets a scrubbed environment instead -- every ``NAN_*`` and
``OPENAI_*`` variable dropped (no credential, no endpoint, no cache path), the
provider pinned to ``keyword`` so provider selection is deterministic, and both
caches pointed at ``-`` so not one byte reaches the disk. A test that wants a
live call must opt in explicitly with ``run_suite(harness_env(extra={...}))``.
``test_harness_is_hermetic`` is what keeps this true.
"""

import subprocess
import json
import sys
import os
import tempfile
import threading
import traceback
import unittest.mock
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

# Everything that could let the developer's shell change what this suite does:
# a credential, an endpoint, a model or cache-path override. Scrubbed by prefix,
# so a new NAN_* knob cannot silently reintroduce the leak.
SCRUBBED_PREFIXES = ("NAN_", "OPENAI_")


def harness_env(extra=None):
    """The environment the suite gives the server: no credential, no disk.

    ``NAN_CACHE_PATH`` and ``NAN_RERANK_CACHE_PATH`` both get ``-`` on purpose.
    One is not enough: the rerank cache defaults to the embedding cache's
    directory, so leaving either unset lets the suite write into the state
    directory the user's live configuration points at.

    ``extra`` is the explicit opt-in for a test that really wants a live call.
    """
    env = {
        key: value
        for key, value in os.environ.items()
        if not key.startswith(SCRUBBED_PREFIXES)
    }
    env.update(
        {
            "NAN_PROVIDER": "keyword",
            "NAN_CACHE_PATH": "-",
            "NAN_RERANK_CACHE_PATH": "-",
            "NAN_USE_ENGRAM_CANDIDATES": "false",
            "NAN_TELEMETRY_MODE": "test",
            "PYTHONIOENCODING": "utf-8",
        }
    )
    env.update(extra or {})
    return env


def run_suite(env=None):
    # Path to the server
    current_dir = os.path.dirname(os.path.abspath(__file__))
    server_script = os.path.join(current_dir, "smart_retrieval_mcp.py")

    # Start the server. Tests run with NAN_TELEMETRY_MODE=test so the
    # harness's own telemetry events are tagged `test: true` and can be
    # pruned from the live log later (telemetry_tool.py prune --test).
    env = harness_env() if env is None else env
    env["NAN_TELEMETRY_MODE"] = "test"
    process = subprocess.Popen(
        [sys.executable, server_script],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        bufsize=1, # line buffered
        env=env,
    )

    def send_request(request):
        process.stdin.write(json.dumps(request) + "\n")
        process.stdin.flush()
        
        # Read response
        while True:
            line = process.stdout.readline()
            if not line:
                raise EOFError("Server closed stdout")
            try:
                resp = json.loads(line)
                return resp
            except json.JSONDecodeError:
                continue # Skip non-JSON lines if any

    try:
        # 1. Initialize
        init_req = {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}
        init_resp = send_request(init_req)
        assert init_resp["id"] == 1
        assert "result" in init_resp
        print("PASSED: initialize")

        # 2. List tools
        list_req = {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}
        list_resp = send_request(list_req)
        assert list_resp["id"] == 2
        assert len(list_resp["result"]["tools"]) == 2
        print("PASSED: tools/list")

        # 3. Call smart_search (with keyword_results to avoid Engram dependencies in test)
        search_req = {
            "jsonrpc": "2.0", 
            "id": 3, 
            "method": "tools/call", 
            "params": {
                "name": "smart_search",
                "arguments": {
                    "query": "test query",
                    "top_k": 1,
                    "keyword_results": [{"id": 1, "content": "test content", "keyword_score": 0.5}]
                }
            }
        }
        search_resp = send_request(search_req)
        assert search_resp["id"] == 3
        # The harness pins NAN_PROVIDER=keyword and carries no credential, so the
        # keyword provider answers and no semantic call is attempted.
        assert "result" in search_resp
        assert "content" in search_resp["result"]
        print("PASSED: smart_search (keyword fallback)")

        # 4. Call find_related
        rel_req = {
            "jsonrpc": "2.0", 
            "id": 4, 
            "method": "tools/call", 
            "params": {
                "name": "find_related",
                "arguments": {
                    "obs_id": 1,
                    "content": "test content",
                    "corpus": [{"id": 1, "content": "test content"}, {"id": 2, "content": "other content"}],
                    "top_k": 1
                }
            }
        }
        # Note: the harness gives the server no credential, so the keyword
        # provider answers and the call must not fail; that is what is asserted.
        rel_resp = send_request(rel_req)
        assert rel_resp["id"] == 4
        assert "result" in rel_resp
        print("PASSED: find_related")

        # 5. Test error handling (missing parameter)
        err_req = {
            "jsonrpc": "2.0", 
            "id": 5, 
            "method": "tools/call", 
            "params": {
                "name": "smart_search",
                "arguments": {} # missing query
            }
        }
        err_resp = send_request(err_req)
        assert err_resp["id"] == 5
        assert "error" in err_resp
        print("PASSED: error handling (missing param)")

    except Exception as e:
        print(f"FAILED: {e}")
        traceback.print_exc()
        raise
    finally:
        process.stdin.close()
        process.terminate()
        process.wait()


def test_mcp():
    run_suite()


class _RecordingEndpoint:
    """A local OpenAI-compatible endpoint that records what reaches it.

    It answers both ``/v1/embeddings`` and ``/v1/rerank`` so that a run which
    *does* reach it finishes instead of failing: the point is to observe the
    request, not to dress a leak up as a network error. Loopback only and
    closed on exit, so no test here touches the network.
    """

    def __init__(self):
        self.requests = []
        recorded = self.requests

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self):
                raw = self.rfile.read(int(self.headers.get("Content-Length") or 0))
                body = json.loads(raw or b"{}")
                recorded.append({"path": self.path, "body": body})
                if self.path.endswith("/embeddings"):
                    payload = {
                        "data": [
                            {"index": i, "embedding": [float(len(text)), 1.0]}
                            for i, text in enumerate(body.get("input", []))
                        ]
                    }
                elif self.path.endswith("/rerank"):
                    payload = {
                        "results": [
                            {"index": i, "relevance_score": 1.0 / (i + 1)}
                            for i in range(len(body.get("documents", [])))
                        ]
                    }
                else:
                    payload = {}
                data = json.dumps(payload).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def log_message(self, *args):  # never write test noise to stderr
                pass

        self._httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.base_url = f"http://127.0.0.1:{self._httpd.server_address[1]}/v1"
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)

    def __enter__(self):
        self._thread.start()
        return self

    def __exit__(self, *exc):
        self._httpd.shutdown()
        self._httpd.server_close()
        self._thread.join(timeout=10)
        return False


def files_under(root):
    return [
        os.path.join(dirpath, name)
        for dirpath, _dirnames, filenames in os.walk(root)
        for name in filenames
    ]


def test_harness_is_hermetic():
    """The suite makes no request and writes nothing into the state directory.

    The shell is hostile on purpose: a credential plus a local endpoint that
    answers like a real one, and a temporary ``HOME`` so a leak is visible here
    instead of landing in the developer's real ``~/.engram/smart-retrieval/``.

    Before the harness scrubbed the child environment, exactly this run
    selected the semantic provider, spent four live requests and left
    ``embeddings.json`` and ``rerank.json`` in that state directory. Both
    assertions below are what the scrub is for, so a failure here means the
    leak is back.
    """
    with _RecordingEndpoint() as endpoint, tempfile.TemporaryDirectory() as home:
        hostile = {
            "HOME": home,
            "NAN_API_KEY": "sk-not-a-real-key",
            "NAN_BASE_URL": endpoint.base_url,
            "NAN_TIMEOUT": "5",
            "NAN_MAX_RETRIES": "0",
        }
        with unittest.mock.patch.dict(os.environ, hostile):
            run_suite()

        assert endpoint.requests == [], (
            "the harness made live request(s): "
            f"{[record['path'] for record in endpoint.requests]}"
        )
        assert files_under(home) == [], (
            "the harness wrote into the state directory: " f"{files_under(home)}"
        )


if __name__ == "__main__":
    test_mcp()
