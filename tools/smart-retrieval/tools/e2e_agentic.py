#!/usr/bin/env python3
"""Agentic end-to-end check: a real chat model driving the retrieval tools.

The point of this harness is the *loop*, not the tools. A tool-calling model is
offered ``smart_search`` and ``find_related`` as function definitions, exactly
as an agent would be; whatever it chooses is executed over the same stdio MCP
server an agent talks to, the result is fed back, and the loop continues until
the model answers or a bound is reached. A passing run therefore proves three
things at once: the model decided to call a tool, the retrieval stack behind
that tool actually ran (local embeddings, remote rerank, whatever the server's
own environment configures), and the model's answer was produced after it saw
the result.

Everything is configuration. The agent endpoint, model and credential come from
the environment; so does the retrieval side, because the MCP server is spawned
with this process's environment and resolves its own endpoints from it. Nothing
here names an endpoint, a model, a host or a product.

Exit contract (the only thing a caller should branch on):

    0  a tool was called, every call succeeded, and the answer came afterwards
    2  missing or unusable configuration or invocation: skipped, nothing attempted
    3  the model answered without choosing a tool
    4  a tool call failed (MCP transport, JSON-RPC error, or a tool-level error)
    5  the model kept calling tools past ``AGENT_MAX_STEPS``
    6  the chat endpoint failed or the model produced no final answer

Environment:

    AGENT_BASE_URL    required  base URL of the OpenAI-compatible chat endpoint
    AGENT_MODEL       required  model id that supports tool calling
    AGENT_API_KEY     optional  bearer token for the chat endpoint
    AGENT_MAX_STEPS   optional  tool-calling rounds allowed (default 8)
    AGENT_TIMEOUT     optional  per-request timeout in seconds (default 120)
    AGENT_PROMPT      optional  the user turn handed to the model
    AGENT_MCP_SERVER  optional  stdio MCP server script (default: the sibling
                                smart_retrieval_mcp.py)

Usage:

    python3 tools/e2e_agentic.py
    python3 tools/e2e_agentic.py --json
"""

import collections
import json
import os
import queue
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request

EXIT_OK = 0
EXIT_CONFIG = 2
EXIT_NO_TOOL_CALL = 3
EXIT_TOOL_FAILED = 4
EXIT_STEP_LIMIT = 5
EXIT_AGENT_ERROR = 6

DEFAULT_MAX_STEPS = 8
DEFAULT_TIMEOUT = 120.0

# Neutral on purpose: the harness may not nudge the model into a tool call, or
# a pass would measure this prompt instead of the tools it is meant to test.
SYSTEM_PROMPT = (
    "You are an agent with access to tools. Answer the user; use a tool when "
    "you need information you do not already have."
)

DEFAULT_PROMPT = (
    'Search for what you know about "retrieval quality" and answer in one '
    "sentence, naming whatever you found."
)

_TOOLS_DIR = os.path.dirname(os.path.abspath(__file__))
DEFAULT_MCP_SERVER = os.path.join(_TOOLS_DIR, "smart_retrieval_mcp.py")

ARG_PREVIEW = 160


class ConfigError(Exception):
    """The environment does not describe a runnable check."""


class AgentError(Exception):
    """The chat endpoint failed or answered with something unusable."""


class McpError(Exception):
    """The stdio MCP server failed, timed out, or refused a request."""


class ToolCallFailed(Exception):
    """The MCP server ran the tool and reported a tool-level error."""


# --- configuration ---------------------------------------------------------


class Config:
    def __init__(self, base_url, model, api_key, max_steps, timeout, prompt, mcp_server):
        self.base_url = base_url
        self.model = model
        self.api_key = api_key
        self.max_steps = max_steps
        self.timeout = timeout
        self.prompt = prompt
        self.mcp_server = mcp_server


def _positive_int(name, raw, default):
    value = (raw or "").strip()
    if not value:
        return default
    try:
        number = int(value)
    except ValueError:
        raise ConfigError(f"{name}={value!r} is not an integer")
    if number < 1:
        raise ConfigError(f"{name}={number} must be at least 1")
    return number


def _positive_float(name, raw, default):
    value = (raw or "").strip()
    if not value:
        return default
    try:
        number = float(value)
    except ValueError:
        raise ConfigError(f"{name}={value!r} is not a number")
    if number <= 0:
        raise ConfigError(f"{name}={number} must be greater than 0")
    return number


def load_config(env=None):
    env = os.environ if env is None else env
    missing = [name for name in ("AGENT_BASE_URL", "AGENT_MODEL") if not (env.get(name) or "").strip()]
    if missing:
        raise ConfigError("missing " + " and ".join(missing))
    mcp_server = (env.get("AGENT_MCP_SERVER") or DEFAULT_MCP_SERVER).strip()
    if not os.path.isfile(mcp_server):
        raise ConfigError(f"AGENT_MCP_SERVER does not exist: {mcp_server}")
    return Config(
        base_url=env["AGENT_BASE_URL"].strip(),
        model=env["AGENT_MODEL"].strip(),
        api_key=(env.get("AGENT_API_KEY") or "").strip() or None,
        max_steps=_positive_int("AGENT_MAX_STEPS", env.get("AGENT_MAX_STEPS"), DEFAULT_MAX_STEPS),
        timeout=_positive_float("AGENT_TIMEOUT", env.get("AGENT_TIMEOUT"), DEFAULT_TIMEOUT),
        prompt=(env.get("AGENT_PROMPT") or "").strip() or DEFAULT_PROMPT,
        mcp_server=mcp_server,
    )


# --- stdio MCP client ------------------------------------------------------


def _content_text(result):
    """Flatten an MCP tools/call result into the text the model sees."""
    parts = []
    for item in result.get("content") or []:
        if isinstance(item, dict) and item.get("type") == "text":
            parts.append(item.get("text") or "")
        elif isinstance(item, str):
            parts.append(item)
    if parts:
        return "\n".join(part for part in parts if part)
    return json.dumps(result)


class McpClient:
    """Line-delimited JSON-RPC over a child process, with bounded waits.

    A reader thread feeds a queue so a silent server produces a timeout naming
    the method instead of a hung harness.
    """

    def __init__(self, command, env=None, timeout=DEFAULT_TIMEOUT):
        self.timeout = timeout
        self._stdout_queue = queue.Queue()
        self._stderr_tail = collections.deque(maxlen=20)
        self._next_id = 0
        self._proc = subprocess.Popen(
            command,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
            env=os.environ.copy() if env is None else env,
        )
        threading.Thread(
            target=self._pump, args=(self._proc.stdout, self._stdout_queue.put), daemon=True
        ).start()
        threading.Thread(target=self._pump_stderr, daemon=True).start()

    def _pump(self, stream, sink):
        try:
            for line in stream:
                sink(line)
        finally:
            sink(None)

    def _pump_stderr(self):
        for line in self._proc.stderr:
            self._stderr_tail.append(line.rstrip("\n"))

    def _stderr_hint(self):
        tail = " | ".join(line for line in self._stderr_tail if line)
        return f" (stderr: {tail[-400:]})" if tail else ""

    def _send(self, payload):
        try:
            self._proc.stdin.write(json.dumps(payload) + "\n")
            self._proc.stdin.flush()
        except (BrokenPipeError, OSError) as exc:
            raise McpError(f"the MCP server closed its input ({exc}){self._stderr_hint()}") from exc

    def _request(self, method, params):
        self._next_id += 1
        request_id = self._next_id
        self._send({"jsonrpc": "2.0", "id": request_id, "method": method, "params": params})
        deadline = time.monotonic() + self.timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise McpError(
                    f"timed out after {self.timeout:g}s waiting for {method}{self._stderr_hint()}"
                )
            try:
                line = self._stdout_queue.get(timeout=remaining)
            except queue.Empty:
                raise McpError(
                    f"timed out after {self.timeout:g}s waiting for {method}{self._stderr_hint()}"
                ) from None
            if line is None:
                raise McpError(f"the MCP server exited before answering {method}{self._stderr_hint()}")
            try:
                message = json.loads(line)
            except ValueError:
                continue  # a stray non-JSON line is not our answer
            if not isinstance(message, dict) or message.get("id") != request_id:
                continue  # notifications and unrelated traffic
            if "error" in message:
                error = message.get("error")
                detail = error.get("message") if isinstance(error, dict) else str(error)
                raise McpError(f"{method} failed: {detail}")
            return message.get("result") or {}

    def _notify(self, method, params):
        self._send({"jsonrpc": "2.0", "method": method, "params": params})

    def initialize(self):
        self._request(
            "initialize",
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "smart-retrieval-e2e", "version": "1.0.0"},
            },
        )
        self._notify("notifications/initialized", {})

    def list_tools(self):
        return self._request("tools/list", {}).get("tools") or []

    def call_tool(self, name, arguments):
        result = self._request("tools/call", {"name": name, "arguments": arguments})
        text = _content_text(result)
        try:
            payload = json.loads(text)
        except ValueError:
            payload = None
        # The server reports a tool-level failure by returning {"error": "..."}
        # inside a successful JSON-RPC result, so an error payload means the
        # retrieval did not happen and must not count as a working call.
        if isinstance(payload, dict) and isinstance(payload.get("error"), str):
            raise ToolCallFailed(payload["error"])
        return text

    def close(self):
        try:
            self._proc.stdin.close()
        except Exception:
            pass
        try:
            self._proc.terminate()
            self._proc.wait(timeout=10)
        except Exception:
            try:
                self._proc.kill()
                self._proc.wait(timeout=5)
            except Exception:
                pass


# --- the agent side --------------------------------------------------------


def tool_definition(tool):
    """An MCP tool description in OpenAI function-calling shape."""
    return {
        "type": "function",
        "function": {
            "name": tool.get("name") or "",
            "description": tool.get("description") or "",
            "parameters": tool.get("inputSchema") or {"type": "object", "properties": {}},
        },
    }


def chat(cfg, messages, tools):
    """One OpenAI-compatible chat completion. Returns the assistant message."""
    url = cfg.base_url.rstrip("/") + "/chat/completions"
    body = {"model": cfg.model, "messages": messages, "stream": False}
    if tools:
        body["tools"] = tools
        body["tool_choice"] = "auto"
    headers = {"Content-Type": "application/json", "Accept": "application/json"}
    if cfg.api_key:
        headers["Authorization"] = f"Bearer {cfg.api_key}"
    request = urllib.request.Request(
        url, data=json.dumps(body).encode("utf-8"), headers=headers, method="POST"
    )
    try:
        with urllib.request.urlopen(request, timeout=cfg.timeout) as response:
            raw = response.read()
    except urllib.error.HTTPError as exc:
        detail = exc.read().decode("utf-8", "replace")[:400]
        raise AgentError(f"the chat endpoint answered HTTP {exc.code}: {detail}") from exc
    except (urllib.error.URLError, OSError) as exc:
        raise AgentError(f"the chat endpoint is unreachable: {exc}") from exc
    try:
        payload = json.loads(raw.decode("utf-8"))
    except (ValueError, UnicodeDecodeError) as exc:
        raise AgentError("the chat endpoint returned a body that is not JSON") from exc
    choices = payload.get("choices") or []
    if not choices:
        raise AgentError("the chat endpoint returned no choices")
    message = choices[0].get("message")
    if not isinstance(message, dict):
        raise AgentError("the chat endpoint returned no assistant message")
    return message


def extract_tool_calls(message, step):
    """Every tool call in one assistant message, in either wire dialect."""
    calls = []
    for index, call in enumerate(message.get("tool_calls") or []):
        if not isinstance(call, dict):
            continue
        function = call.get("function") or {}
        calls.append(
            {
                "id": call.get("id") or f"call_{step}_{index}",
                "name": function.get("name") or "",
                "arguments": function.get("arguments"),
            }
        )
    if not calls:
        # Tolerated legacy dialect: a single function_call instead of tool_calls.
        legacy = message.get("function_call")
        if isinstance(legacy, dict):
            calls.append(
                {
                    "id": f"call_{step}_0",
                    "name": legacy.get("name") or "",
                    "arguments": legacy.get("arguments"),
                }
            )
    return calls


def assistant_history(message, calls):
    """The assistant turn as it must be replayed to the model."""
    turn = {"role": "assistant", "content": message.get("content")}
    if calls:
        turn["tool_calls"] = [
            {
                "id": call["id"],
                "type": "function",
                "function": {"name": call["name"], "arguments": call["arguments"]},
            }
            for call in calls
        ]
    return turn


def parse_arguments(raw):
    """Tool arguments are a JSON object; a string or a dict is accepted."""
    if raw is None or raw == "":
        return {}, None
    if isinstance(raw, dict):
        return raw, None
    try:
        parsed = json.loads(raw)
    except (TypeError, ValueError):
        return None, f"the model emitted arguments that are not JSON: {str(raw)[:120]}"
    if not isinstance(parsed, dict):
        return None, f"the model emitted arguments that are not an object: {str(raw)[:120]}"
    return parsed, None


def describe_payload(text):
    """One line about a tool result, plus what the rows say about retrieval.

    The provider and degradation fields are the only evidence a run has about
    which retrieval path actually answered: a silent keyword fallback would
    otherwise look exactly like a working semantic stack. They are reported,
    not assumed.
    """
    try:
        payload = json.loads(text)
    except ValueError:
        return f"{len(text)} bytes of text", [], []
    if isinstance(payload, dict):
        return ("error payload" if "error" in payload else "object"), [], []
    if not isinstance(payload, list):
        return type(payload).__name__, [], []
    rows = [row for row in payload if isinstance(row, dict)]
    providers = sorted(
        {
            str(row["provider"]).strip()
            for row in rows
            if isinstance(row.get("provider"), str) and row["provider"].strip()
        }
    )
    degraded = sorted(
        {
            str(row["degraded_reason"]).strip()
            for row in rows
            if isinstance(row.get("degraded_reason"), str) and row["degraded_reason"].strip()
        }
    )
    label = f"{len(payload)} result{'s' if len(payload) != 1 else ''}"
    if providers:
        label += f" (provider: {', '.join(providers)})"
    if degraded:
        label += f" (degraded: {', '.join(degraded)})"
    return label, providers, degraded


class Outreach:
    """Where the human transcript goes: stdout normally, nowhere under --json."""

    def __init__(self, enabled):
        self.enabled = enabled

    def say(self, line=""):
        if self.enabled:
            sys.stdout.write(line + "\n")
            sys.stdout.flush()


def dispatch(client, call, explain):
    """Execute one tool call over MCP and record what happened."""
    record = {
        "id": call["id"],
        "name": call["name"] or "(unnamed)",
        "ok": False,
        "error": None,
        "summary": "",
        "providers": [],
        "degraded": [],
        "content": "",
    }
    if not call["name"]:
        arguments, argument_error = None, "the tool call has no function name"
    else:
        arguments, argument_error = parse_arguments(call["arguments"])
    if argument_error:
        record["error"] = argument_error
        record["content"] = json.dumps({"error": argument_error})
        return record
    explain.say(f"         arguments: {json.dumps(arguments)[:ARG_PREVIEW]}")
    try:
        text = client.call_tool(call["name"], arguments)
    except (McpError, ToolCallFailed) as exc:
        record["error"] = str(exc)
        record["content"] = json.dumps({"error": str(exc)})
        return record
    record["ok"] = True
    record["summary"], record["providers"], record["degraded"] = describe_payload(text)
    record["content"] = text
    return record


def run(cfg, explain):
    """Drive the loop and return the report. The exit code lives in the report."""
    report = {
        "status": "ok",
        "exit_code": EXIT_OK,
        "message": "",
        "model": cfg.model,
        "steps": [],
        "tool_calls": [],
        "retrieval_providers": [],
        "notes": [],
        "final_answer": None,
    }

    client = McpClient([sys.executable, cfg.mcp_server], timeout=cfg.timeout)
    try:
        client.initialize()
        tools = client.list_tools()
        if not tools:
            report.update(
                status="tool_failed",
                exit_code=EXIT_TOOL_FAILED,
                message="the MCP server exposed no tools",
            )
            return report
        definitions = [tool_definition(tool) for tool in tools]
        explain.say("tools offered: " + ", ".join(t["function"]["name"] for t in definitions))

        messages = [
            {"role": "system", "content": SYSTEM_PROMPT},
            {"role": "user", "content": cfg.prompt},
        ]
        final_answer = None
        hit_limit = False

        for step in range(1, cfg.max_steps + 1):
            explain.say(f"step {step}: asking the model")
            try:
                message = chat(cfg, messages, definitions)
            except AgentError as exc:
                report.update(status="agent_error", exit_code=EXIT_AGENT_ERROR, message=str(exc))
                return report
            calls = extract_tool_calls(message, step)
            messages.append(assistant_history(message, calls))
            report["steps"].append(
                {"step": step, "tool_calls": [call["name"] for call in calls]}
            )
            if not calls:
                final_answer = (message.get("content") or "").strip()
                explain.say(f"         answer: {final_answer[:400] or '(empty)'}")
                break
            for call in calls:
                explain.say(f"         tool call: {call['name'] or '(unnamed)'}")
                record = dispatch(client, call, explain)
                report["tool_calls"].append(record)
                explain.say(
                    "         result: " + (record["summary"] if record["ok"] else f"error: {record['error']}")
                )
                messages.append(
                    {"role": "tool", "tool_call_id": record["id"], "content": record["content"]}
                )
        else:
            hit_limit = True
    except McpError as exc:
        report.update(
            status="tool_failed",
            exit_code=EXIT_TOOL_FAILED,
            message=f"the MCP server failed: {exc}",
        )
        report["final_answer"] = None
        return report
    finally:
        client.close()

    report["final_answer"] = final_answer
    failed = [call for call in report["tool_calls"] if not call["ok"]]

    # Report which retrieval path answered. A silent keyword fallback would
    # otherwise look exactly like a working semantic stack, and the whole point
    # of this check is the composition behind the tool.
    observed = sorted({name for call in report["tool_calls"] for name in call["providers"]})
    degraded = sorted({reason for call in report["tool_calls"] for reason in call["degraded"]})
    report["retrieval_providers"] = observed
    if any(call["ok"] for call in report["tool_calls"]):
        if not observed:
            report["notes"].append(
                "no result row named a provider, so this run does not show which "
                "retrieval path produced the results"
            )
        elif set(observed) == {"keyword"}:
            report["notes"].append(
                "every result row came from the keyword provider: the semantic layer "
                "was not exercised (check the embed credential and embed endpoint of "
                "this environment)"
            )
        if degraded:
            report["notes"].append("result rows reported degradation: " + ", ".join(degraded))
    for note in report["notes"]:
        explain.say(f"note: {note}")

    if not report["tool_calls"]:
        report.update(
            status="no_tool_call",
            exit_code=EXIT_NO_TOOL_CALL,
            message="the model answered without choosing a tool: no tool call was made",
        )
    elif failed:
        names = ", ".join(sorted({call["name"] for call in failed}))
        report.update(
            status="tool_failed",
            exit_code=EXIT_TOOL_FAILED,
            message=f"tool call failed ({names}): {failed[0]['error']}",
        )
    elif hit_limit:
        report.update(
            status="step_limit",
            exit_code=EXIT_STEP_LIMIT,
            message=(
                f"step limit reached after {cfg.max_steps} steps without a final answer "
                f"(AGENT_MAX_STEPS={cfg.max_steps})"
            ),
        )
    elif not final_answer:
        report.update(
            status="agent_error",
            exit_code=EXIT_AGENT_ERROR,
            message="the model returned no final answer after seeing the tool result",
        )
    return report


def main(argv=None):
    argv = list(sys.argv[1:] if argv is None else argv)
    as_json = False
    for argument in argv:
        if argument == "--json":
            as_json = True
        elif argument in ("-h", "--help"):
            sys.stdout.write(__doc__ or "")
            return EXIT_OK
        else:
            sys.stderr.write(f"unknown argument: {argument}\n")
            return EXIT_CONFIG

    explain = Outreach(enabled=not as_json)
    try:
        cfg = load_config()
    except ConfigError as exc:
        message = f"skip: {exc}. Set AGENT_BASE_URL and AGENT_MODEL to run the check."
        if as_json:
            json.dump({"status": "skipped", "exit_code": EXIT_CONFIG, "message": message},
                      sys.stdout)
            sys.stdout.write("\n")
        else:
            sys.stdout.write(message + "\n")
        return EXIT_CONFIG

    if not as_json:
        explain.say("agentic end-to-end check")
        explain.say(f"  model      : {cfg.model}")
        explain.say(f"  mcp server : {os.path.basename(cfg.mcp_server)}")
        explain.say(f"  prompt     : {cfg.prompt}")
        explain.say()

    report = run(cfg, explain)

    if as_json:
        json.dump(report, sys.stdout, indent=2, sort_keys=True)
        sys.stdout.write("\n")
    else:
        calls = report["tool_calls"]
        succeeded = sum(1 for call in calls if call["ok"])
        explain.say()
        verdict = "PASS" if report["exit_code"] == EXIT_OK else (
            "FAIL" if report["exit_code"] != EXIT_CONFIG else "SKIP"
        )
        explain.say(f"result: {verdict} ({succeeded}/{len(calls)} tool calls succeeded)")
        if report["retrieval_providers"]:
            explain.say("retrieval: " + ", ".join(report["retrieval_providers"]))
        if report["message"]:
            explain.say(f"reason: {report['message']}")
        if report["final_answer"]:
            explain.say(f"answer: {report['final_answer']}")
        explain.say(f"exit: {report['exit_code']}")
    return report["exit_code"]


if __name__ == "__main__":
    sys.exit(main())
