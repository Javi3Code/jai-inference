#!/usr/bin/env python3
"""Reproducible HTTP load harness for any OpenAI-compatible chat completions endpoint.

Standard library only. Never retries on its own: it measures what the target
answers. Never invents a credential: the only auth it can send is an explicit
--header you pass. Never touches a live install: it writes nothing to disk.
"""

import argparse
import json
import math
import sys
import threading
import time
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

DEFAULT_MODEL = "local-model"
DEFAULT_PROMPT = "Reply with ok."
DEFAULT_MAX_TOKENS = 16
DEFAULT_TIMEOUT_S = 30.0
DEFAULT_STUB_DELAY_MS = 50


def parse_args(argv):
    p = argparse.ArgumentParser(
        prog="bench-load.py",
        description=(
            "Drive an OpenAI-compatible chat completions endpoint at several "
            "concurrency levels and report wall time, status counts, latency "
            "percentiles and throughput. The harness never retries, never "
            "reads credentials from config or the environment, and never "
            "writes to disk."
        ),
        epilog=(
            "Stub mode (--stub) starts an in-process OpenAI-compatible stub "
            "server on 127.0.0.1 and points the run at it (or at --stub-via-proxy "
            "URL, a proxy you configured to forward to the printed stub URL), so "
            "a baseline run costs zero provider credits and needs no credential. "
            "Stub numbers measure the harness and the stub, not a model provider."
        ),
    )
    p.add_argument("--url", help="OpenAI-compatible chat completions endpoint "
                   "(required unless --stub)")
    p.add_argument("--concurrency", default="1", metavar="LIST",
                   help="comma-separated concurrency levels, e.g. 1,4,10,20 "
                        "(default: 1)")
    p.add_argument("--requests", type=int, default=10, metavar="N",
                   help="requests per concurrency level (default: 10)")
    p.add_argument("--model", default=DEFAULT_MODEL,
                   help="model name sent in the payload (default: %s)" % DEFAULT_MODEL)
    p.add_argument("--prompt", default=DEFAULT_PROMPT,
                   help="user prompt text (default: %r)" % DEFAULT_PROMPT)
    p.add_argument("--max-tokens", type=int, default=DEFAULT_MAX_TOKENS, metavar="N",
                   help="max_tokens per request (default: %d)" % DEFAULT_MAX_TOKENS)
    p.add_argument("--timeout", type=float, default=DEFAULT_TIMEOUT_S, metavar="SECONDS",
                   help="per-request timeout in seconds (default: %g)" % DEFAULT_TIMEOUT_S)
    p.add_argument("--header", action="append", default=[], metavar='"Name: value"',
                   help="extra request header, repeatable; use for a caller "
                        "credential only if the deployment requires one — the "
                        "harness never invents one (e.g. --header \"Authorization: Bearer $TOKEN\")")
    p.add_argument("--json", action="store_true",
                   help="print the results as JSON instead of a markdown table")
    p.add_argument("--stub", action="store_true",
                   help="start an in-process OpenAI-compatible stub server "
                        "(127.0.0.1, fixed delay, deterministic JSON answer with "
                        "usage tokens) and run against it")
    p.add_argument("--stub-delay-ms", type=int, default=DEFAULT_STUB_DELAY_MS, metavar="MS",
                   help="fixed per-request delay of the stub server in "
                        "milliseconds (default: %d)" % DEFAULT_STUB_DELAY_MS)
    p.add_argument("--stub-port", type=int, default=0, metavar="PORT",
                   help="pin the stub server port (default: 0, ephemeral); use "
                        "a fixed port when a proxy must forward to the stub")
    p.add_argument("--stub-via-proxy", metavar="URL",
                   help="with --stub: bench this proxy URL instead of the stub "
                        "directly, to compare direct vs through-proxy overhead; "
                        "the proxy must forward to the printed stub URL")
    args = p.parse_args(argv)

    if not args.stub and not args.url:
        p.error("--url is required unless --stub is given")
    if args.stub_via_proxy and not args.stub:
        p.error("--stub-via-proxy requires --stub")
    if args.stub and args.url:
        p.error("--url and --stub are mutually exclusive: --stub picks the target")
    if args.requests < 1:
        p.error("--requests must be >= 1")
    if args.timeout <= 0:
        p.error("--timeout must be > 0")
    if args.stub_delay_ms < 0:
        p.error("--stub-delay-ms must be >= 0")
    if args.stub_port < 0 or args.stub_port > 65535:
        p.error("--stub-port must be between 0 and 65535")
    try:
        levels = [int(x) for x in args.concurrency.split(",")]
    except ValueError:
        p.error("--concurrency must be a comma-separated list of integers, e.g. 1,4,10,20")
    if any(x < 1 for x in levels):
        p.error("--concurrency levels must all be >= 1")
    args.levels = levels
    args.headers = {}
    for raw in args.header:
        if ":" not in raw:
            p.error("--header must look like \"Name: value\", got: %r" % raw)
        name, _, value = raw.partition(":")
        args.headers[name.strip()] = value.strip()
    return args


def classify(status):
    """Bucket an HTTP status into 2xx / 429 / 5xx / other."""
    if 200 <= status < 300:
        return "2xx"
    if status == 429:
        return "429"
    if 500 <= status < 600:
        return "5xx"
    return "other"


def percentile(sorted_values, q):
    """Nearest-rank percentile of a non-empty sorted list, q in (0, 1]."""
    k = max(0, math.ceil(q * len(sorted_values)) - 1)
    return sorted_values[k]


def one_request(url, payload, headers, timeout):
    """Send exactly one POST. Never retries. Returns a result dict."""
    req = urllib.request.Request(url, data=payload, headers=headers, method="POST")
    start = time.perf_counter()
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            resp.read()
            return {
                "status": resp.status,
                "latency_ms": (time.perf_counter() - start) * 1000.0,
                "retry_after": resp.headers.get("Retry-After"),
            }
    except urllib.error.HTTPError as e:
        e.read()  # drain so the connection can be reused/closed cleanly
        return {
            "status": e.code,
            "latency_ms": (time.perf_counter() - start) * 1000.0,
            "retry_after": e.headers.get("Retry-After"),
        }
    except Exception as e:  # connection errors, timeouts, bad responses
        return {
            "status": None,
            "latency_ms": (time.perf_counter() - start) * 1000.0,
            "retry_after": None,
            "error": "%s: %s" % (type(e).__name__, e),
        }


def run_level(url, concurrency, requests, payload, headers, timeout):
    """Run one concurrency level through a thread pool and collect results."""
    started = time.perf_counter()
    with ThreadPoolExecutor(max_workers=concurrency) as pool:
        results = list(pool.map(
            lambda _: one_request(url, payload, headers, timeout), range(requests)))
    wall_s = time.perf_counter() - started

    status_counts = {"2xx": 0, "429": 0, "5xx": 0, "other": 0}
    errors = []
    latencies = sorted(r["latency_ms"] for r in results)
    retry_after = sorted({r["retry_after"] for r in results if r["retry_after"]})
    completed = 0
    for r in results:
        if r["status"] is None:
            errors.append(r["error"])
        else:
            completed += 1
            status_counts[classify(r["status"])] += 1
    return {
        "concurrency": concurrency,
        "wall_s": round(wall_s, 3),
        "attempted": requests,
        "completed": completed,
        "errors": len(errors),
        "error_samples": errors[:3],
        "status_counts": status_counts,
        "latency_ms": {
            "p50": round(percentile(latencies, 0.50), 1),
            "p95": round(percentile(latencies, 0.95), 1),
            "p99": round(percentile(latencies, 0.99), 1),
        },
        # External review 0.2.0 S3: `completed`/the response rate count every
        # answered response, including 429/5xx — honest about what was
        # measured, but not about useful work. Split the rate: successful_rps
        # counts only 2xx answers.
        "response_rps": round(completed / wall_s, 2) if wall_s > 0 else 0.0,
        "successful_rps": round(status_counts["2xx"] / wall_s, 2) if wall_s > 0 else 0.0,
        "retry_after_seen": retry_after,
    }


class StubHandler(BaseHTTPRequestHandler):
    """Deterministic OpenAI-compatible answer with a fixed bounded delay."""

    def do_POST(self):
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length) if length else b""
        model = DEFAULT_MODEL
        try:
            model = json.loads(body).get("model") or model
        except (ValueError, AttributeError):
            pass
        time.sleep(self.server.stub_delay_s)
        answer = {
            "id": "chatcmpl-stub-0001",
            "object": "chat.completion",
            "model": model,
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "stub-ok"},
                "finish_reason": "stop",
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15},
        }
        payload = json.dumps(answer).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, fmt, *fmt_args):  # keep the harness output clean
        pass


def start_stub(delay_ms, port):
    server = ThreadingHTTPServer(("127.0.0.1", port), StubHandler)
    server.stub_delay_s = delay_ms / 1000.0
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, thread


def render_markdown(meta, levels):
    lines = [
        "# bench-load run",
        "",
        "- target: %s" % meta["target"],
        "- model: %s | prompt: %r | max_tokens: %d | timeout: %gs" % (
            meta["model"], meta["prompt"], meta["max_tokens"], meta["timeout_s"]),
        "- requests per level: %d" % meta["requests_per_level"],
    ]
    if meta["stub"]:
        lines.append("- stub: started, delay %d ms, url %s" % (
            meta["stub"]["delay_ms"], meta["stub"]["url"]))
    lines += [
        "",
        "| concurrency | wall_s | completed | 2xx | 429 | 5xx | other | err "
        "| p50_ms | p95_ms | p99_ms | response_rps | successful_rps | Retry-After |",
        "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |",
    ]
    for lv in levels:
        lines.append("| %d | %g | %d | %d | %d | %d | %d | %d | %g | %g | %g | %g | %g | %s |" % (
            lv["concurrency"], lv["wall_s"], lv["completed"],
            lv["status_counts"]["2xx"], lv["status_counts"]["429"],
            lv["status_counts"]["5xx"], lv["status_counts"]["other"], lv["errors"],
            lv["latency_ms"]["p50"], lv["latency_ms"]["p95"], lv["latency_ms"]["p99"],
            lv["response_rps"], lv["successful_rps"],
            ", ".join(lv["retry_after_seen"]) if lv["retry_after_seen"] else "-"))
    return "\n".join(lines)


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)
    stub_server = None
    stub_url = None
    try:
        if args.stub:
            stub_server, _ = start_stub(args.stub_delay_ms, args.stub_port)
            stub_url = "http://127.0.0.1:%d/v1/chat/completions" % stub_server.server_port
            print("stub server listening at %s (delay %d ms)" % (
                stub_url, args.stub_delay_ms), file=sys.stderr)
        target = args.stub_via_proxy or stub_url or args.url

        payload = json.dumps({
            "model": args.model,
            "messages": [{"role": "user", "content": args.prompt}],
            "max_tokens": args.max_tokens,
        }).encode("utf-8")
        headers = {"Content-Type": "application/json"}
        headers.update(args.headers)

        levels = [run_level(target, c, args.requests, payload, headers, args.timeout)
                  for c in args.levels]
        meta = {
            "generated_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "target": target,
            "model": args.model,
            "prompt": args.prompt,
            "max_tokens": args.max_tokens,
            "timeout_s": args.timeout,
            "requests_per_level": args.requests,
            "headers_sent": sorted(args.headers),
            "stub": ({"delay_ms": args.stub_delay_ms, "url": stub_url}
                     if args.stub else None),
        }
        if args.json:
            print(json.dumps({"meta": meta, "levels": levels}, indent=2))
        else:
            print(render_markdown(meta, levels))
        return 0
    except Exception as e:
        print("bench-load failed: %s: %s" % (type(e).__name__, e), file=sys.stderr)
        return 1
    finally:
        if stub_server is not None:
            stub_server.shutdown()
            stub_server.server_close()


if __name__ == "__main__":
    sys.exit(main())