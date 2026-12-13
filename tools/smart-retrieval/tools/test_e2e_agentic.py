#!/usr/bin/env python3
"""Offline tests for the agentic end-to-end harness (tools/e2e_agentic.py).

Every case here runs the harness as a subprocess and asserts on two things at
once: the exit code (the harness's contract) and what the fake chat server
actually received — so "the model chose a tool, the tool really ran over stdio,
its result went back to the model" is proven by the requests, not by prose.

Nothing here touches the network or needs a credential: the chat endpoint is a
local ``http.server`` and the retrieval side is pinned to KeywordProvider with
the disk cache disabled, which is the module's own documented offline mode.

Run with pytest from anywhere:
    python3 -m pytest tools/test_e2e_agentic.py -q
"""

import json
import os
import subprocess
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

_TOOLS = os.path.dirname(os.path.abspath(__file__))
_HARNESS = os.path.join(_TOOLS, "e2e_agentic.py")

TEST_MODEL = "fake-tool-model"
TEST_KEY = "test-key-not-a-secret"

# The exit contract the harness publishes. Kept here as the oracle: if the
# implementation renumbers a code without this test noticing, the contract
# would silently move.
EXIT_OK = 0
EXIT_CONFIG = 2
EXIT_NO_TOOL_CALL = 3
EXIT_TOOL_FAILED = 4
EXIT_STEP_LIMIT = 5
EXIT_AGENT_ERROR = 6

SEARCH_ARGS = {
    "query": "retrieval quality",
    "top_k": 2,
    "keyword_results": [
        {"id": 1, "content": "retrieval quality matters", "keyword_score": 0.9},
        {"id": 2, "content": "unrelated note", "keyword_score": 0.1},
    ],
}

RELATED_ARGS = {
    "obs_id": 1,
    "content": "retrieval quality",
    "corpus": [
        {"id": 1, "content": "retrieval quality matters"},
        {"id": 2, "content": "unrelated note"},
    ],
    "top_k": 1,
}


def tool_call(name, arguments, call_id="call_1"):
    return {
        "id": call_id,
        "type": "function",
        "function": {"name": name, "arguments": json.dumps(arguments)},
    }


class FakeChatServer:
    """A local OpenAI-compatible /chat/completions endpoint with a script.

    ``messages`` is the sequence of assistant messages the endpoint returns, in
    order; the last one repeats if the harness asks more times than the script
    provides (how the step-limit case makes the model insist forever).
    """

    def __init__(self, messages):
        self.script = list(messages)
        self.requests = []
        self._lock = threading.Lock()
        self._httpd = ThreadingHTTPServer(("127.0.0.1", 0), self._handler())
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)

    @property
    def base_url(self):
        host, port = self._httpd.server_address[:2]
        return f"http://{host}:{port}/v1"

    def _handler(self):
        harness_server = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_POST(self):  # noqa: N802 - stdlib naming
                length = int(self.headers.get("Content-Length") or 0)
                raw = self.rfile.read(length) if length else b"{}"
                try:
                    body = json.loads(raw.decode("utf-8"))
                except ValueError:
                    body = {}
                with harness_server._lock:
                    index = len(harness_server.requests)
                    harness_server.requests.append(
                        {
                            "path": self.path,
                            "authorization": self.headers.get("Authorization"),
                            "body": body,
                        }
                    )
                    script = harness_server.script
                    reply = script[min(index, len(script) - 1)] if script else {"role": "assistant", "content": ""}
                payload = {
                    "id": f"chatcmpl-{index}",
                    "object": "chat.completion",
                    "created": 0,
                    "model": body.get("model") or TEST_MODEL,
                    "choices": [
                        {"index": 0, "message": reply, "finish_reason": "stop"}
                    ],
                }
                data = json.dumps(payload).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def log_message(self, *args):  # silence stderr chatter
                pass

        return Handler

    def __enter__(self):
        self._thread.start()
        return self

    def __exit__(self, *exc):
        self._httpd.shutdown()
        self._httpd.server_close()
        self._thread.join(timeout=10)
        return False


def _env(extra=None, omit=()):
    """A hermetic environment: no credential, no endpoint, no disk cache.

    NAN_*/AGENT_* are scrubbed from the caller's shell first, so a developer
    with a live configuration exported cannot change what these tests measure.
    """
    env = {
        key: value
        for key, value in os.environ.items()
        if not key.startswith(("NAN_", "AGENT_"))
    }
    env.update(
        {
            "NAN_PROVIDER": "keyword",
            "NAN_CACHE_PATH": "-",
            "NAN_USE_ENGRAM_CANDIDATES": "false",
            "NAN_TELEMETRY_MODE": "test",
            "PYTHONIOENCODING": "utf-8",
        }
    )
    env.update(extra or {})
    for key in omit:
        env.pop(key, None)
    return env


def run_harness(server, args=(), extra=None, omit=()):
    env = _env(
        extra={
            "AGENT_BASE_URL": server.base_url,
            "AGENT_MODEL": TEST_MODEL,
            "AGENT_API_KEY": TEST_KEY,
            "AGENT_TIMEOUT": "30",
            **(extra or {}),
        },
        omit=omit,
    )
    return subprocess.run(
        [sys.executable, _HARNESS] + list(args),
        capture_output=True,
        text=True,
        env=env,
        timeout=180,
    )


def output_of(proc):
    return proc.stdout + proc.stderr


# --- the loop works -------------------------------------------------------


def test_tool_call_is_dispatched_and_its_real_result_is_fed_back():
    server = FakeChatServer(
        [
            {"role": "assistant", "content": None, "tool_calls": [tool_call("smart_search", SEARCH_ARGS)]},
            {"role": "assistant", "content": "The note says retrieval quality matters."},
        ]
    )
    with server:
        proc = run_harness(server)

    assert proc.returncode == EXIT_OK, output_of(proc)
    assert len(server.requests) == 2, output_of(proc)

    first = server.requests[0]
    assert first["path"] == "/v1/chat/completions"
    assert first["authorization"] == f"Bearer {TEST_KEY}"
    assert first["body"]["model"] == TEST_MODEL
    offered = {t["function"]["name"] for t in first["body"]["tools"]}
    assert offered == {"smart_search", "find_related"}
    search_schema = next(
        t["function"]["parameters"]
        for t in first["body"]["tools"]
        if t["function"]["name"] == "smart_search"
    )
    assert "query" in search_schema["properties"]

    second = server.requests[1]["body"]["messages"]
    assistant_with_calls = [
        m for m in second if m.get("role") == "assistant" and m.get("tool_calls")
    ]
    assert assistant_with_calls, second
    assert assistant_with_calls[-1]["tool_calls"][0]["id"] == "call_1"

    tool_messages = [m for m in second if m.get("role") == "tool"]
    assert tool_messages, second
    assert tool_messages[0]["tool_call_id"] == "call_1"
    # The result is the MCP server's own payload, not an echo of the arguments.
    payload = json.loads(tool_messages[0]["content"])
    assert isinstance(payload, list) and payload
    assert any("retrieval quality matters" in str(row.get("content")) for row in payload)

    assert "retrieval quality matters" in proc.stdout


def test_find_related_is_offered_and_dispatched():
    server = FakeChatServer(
        [
            {"role": "assistant", "content": None, "tool_calls": [tool_call("find_related", RELATED_ARGS)]},
            {"role": "assistant", "content": "Nothing else looks related."},
        ]
    )
    with server:
        proc = run_harness(server)

    assert proc.returncode == EXIT_OK, output_of(proc)
    second = server.requests[1]["body"]["messages"]
    tool_messages = [m for m in second if m.get("role") == "tool"]
    assert tool_messages
    # find_related answers with a JSON list; an empty list is a real answer,
    # not a failed call.
    assert isinstance(json.loads(tool_messages[0]["content"]), list)


# --- each failure mode is non-zero and named ------------------------------


def test_answering_without_calling_a_tool_exits_with_its_own_code():
    server = FakeChatServer([{"role": "assistant", "content": "I already know this."}])
    with server:
        proc = run_harness(server)

    assert proc.returncode == EXIT_NO_TOOL_CALL, output_of(proc)
    assert len(server.requests) == 1
    assert "no tool call" in output_of(proc).lower()


def test_unknown_tool_name_fails_the_run_even_if_the_model_answers_afterwards():
    server = FakeChatServer(
        [
            {
                "role": "assistant",
                "content": None,
                "tool_calls": [tool_call("not_a_tool", {})],
            },
            {"role": "assistant", "content": "Answered anyway."},
        ]
    )
    with server:
        proc = run_harness(server)

    assert proc.returncode == EXIT_TOOL_FAILED, output_of(proc)
    assert "not_a_tool" in output_of(proc)
    # The failed call was still reported back, so the loop could continue.
    assert len(server.requests) == 2


def test_step_limit_exits_with_its_own_code():
    server = FakeChatServer(
        [
            {
                "role": "assistant",
                "content": None,
                "tool_calls": [tool_call("smart_search", SEARCH_ARGS)],
            }
        ]
    )
    with server:
        proc = run_harness(server, extra={"AGENT_MAX_STEPS": "2"})

    assert proc.returncode == EXIT_STEP_LIMIT, output_of(proc)
    assert len(server.requests) == 2
    assert "step limit" in output_of(proc).lower()


@pytest.mark.parametrize("missing", ["AGENT_BASE_URL", "AGENT_MODEL"])
def test_missing_configuration_skips_with_a_distinct_code_and_no_request(missing):
    server = FakeChatServer([{"role": "assistant", "content": "unused"}])
    with server:
        proc = run_harness(server, omit=(missing,))

    assert proc.returncode == EXIT_CONFIG, output_of(proc)
    lowered = output_of(proc).lower()
    assert "skip" in lowered
    assert missing.lower() in lowered
    assert server.requests == []


def test_unreachable_chat_endpoint_exits_with_its_own_code():
    # A closed port: the endpoint is configured but nothing answers there.
    with FakeChatServer([{"role": "assistant", "content": "unused"}]) as server:
        base_url = server.base_url
    proc = run_harness(type("Closed", (), {"base_url": base_url})())

    assert proc.returncode == EXIT_AGENT_ERROR, output_of(proc)
    assert "unreachable" in output_of(proc).lower() or "http" in output_of(proc).lower()


# --- machine-readable output ----------------------------------------------


def test_json_mode_reports_the_same_outcome_machine_readably():
    server = FakeChatServer(
        [
            {"role": "assistant", "content": None, "tool_calls": [tool_call("smart_search", SEARCH_ARGS)]},
            {"role": "assistant", "content": "The note says retrieval quality matters."},
        ]
    )
    with server:
        proc = run_harness(server, args=["--json"])

    assert proc.returncode == EXIT_OK, output_of(proc)
    doc = json.loads(proc.stdout)
    assert doc["status"] == "ok"
    assert doc["exit_code"] == EXIT_OK
    assert [c["name"] for c in doc["tool_calls"]] == ["smart_search"]
    assert doc["tool_calls"][0]["ok"] is True
    assert doc["final_answer"] == "The note says retrieval quality matters."
    # The harness reports which retrieval path actually answered, so a run that
    # silently fell back cannot look like a run that exercised embeddings.
    assert doc["tool_calls"][0]["providers"] == ["keyword"]
    assert any("semantic" in note.lower() for note in doc["notes"]), doc
