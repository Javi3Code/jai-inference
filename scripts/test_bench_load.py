#!/usr/bin/env python3
"""Focused tests for scripts/bench-load.py (external review 0.2.0 S3).

The old `throughput_rps` counted every answered HTTP response, including
429/5xx, which reads as useful work. The rate is split into `response_rps`
(all answered responses per wall_s) and `successful_rps` (2xx only per
wall_s). These tests drive `run_level` against a local stub server that
answers with mixed statuses and check the aggregate and the markdown table.
"""

import importlib.util
import itertools
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

SCRIPT_PATH = Path(__file__).resolve().parent / "bench-load.py"


def load_bench_load():
    spec = importlib.util.spec_from_file_location("bench_load", SCRIPT_PATH)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


bench_load = load_bench_load()


class _StatusStubHandler(BaseHTTPRequestHandler):
    """Answers POSTs with a deterministic cycle of statuses from the server."""

    def do_POST(self):
        length = int(self.headers.get("Content-Length") or 0)
        if length:
            self.rfile.read(length)
        with self.server.cycle_lock:
            status = next(self.server.cycle)
        body = b"{}"
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, fmt, *fmt_args):  # keep test output clean
        pass


class _StatusStubServer(ThreadingHTTPServer):
    def __init__(self, statuses):
        super().__init__(("127.0.0.1", 0), _StatusStubHandler)
        self.cycle = itertools.cycle(statuses)
        self.cycle_lock = threading.Lock()


class RateSplitTests(unittest.TestCase):
    def setUp(self):
        self.payload = b'{"model": "m", "messages": []}'
        self.headers = {"Content-Type": "application/json"}

    def _run(self, statuses, requests, concurrency):
        server = _StatusStubServer(statuses)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            url = "http://127.0.0.1:%d/v1/chat/completions" % server.server_port
            return bench_load.run_level(url, concurrency, requests,
                                        self.payload, self.headers, 10.0)
        finally:
            server.shutdown()
            server.server_close()

    def test_mixed_statuses_split_response_and_successful_rps(self):
        # 8 requests over [200, 429, 503, 200]: 8 answered, 4 of them 2xx.
        res = self._run([200, 429, 503, 200], requests=8, concurrency=4)
        self.assertNotIn("throughput_rps", res)
        self.assertIn("response_rps", res)
        self.assertIn("successful_rps", res)
        self.assertEqual(res["completed"], 8)
        self.assertEqual(res["status_counts"]["2xx"], 4)
        self.assertGreater(res["response_rps"], 0.0)
        self.assertGreater(res["successful_rps"], 0.0)
        # Half of the answered responses are 2xx, so the successful rate is
        # about half of the response rate (both rounded to 2 decimals).
        self.assertAlmostEqual(res["successful_rps"],
                               res["response_rps"] / 2.0,
                               delta=max(0.02, res["response_rps"] * 0.05))

    def test_all_2xx_successful_rps_equals_response_rps(self):
        res = self._run([200], requests=4, concurrency=2)
        self.assertNotIn("throughput_rps", res)
        self.assertGreater(res["response_rps"], 0.0)
        self.assertEqual(res["successful_rps"], res["response_rps"])

    def test_markdown_table_reports_both_rates(self):
        level = {
            "concurrency": 2,
            "wall_s": 1.0,
            "completed": 4,
            "errors": 0,
            "error_samples": [],
            "status_counts": {"2xx": 2, "429": 1, "5xx": 1, "other": 0},
            "latency_ms": {"p50": 1.0, "p95": 2.0, "p99": 3.0},
            "response_rps": 4.0,
            "successful_rps": 2.0,
            "retry_after_seen": [],
        }
        out = bench_load.render_markdown(
            {"target": "t", "model": "m", "prompt": "p", "max_tokens": 1,
             "timeout_s": 1.0, "requests_per_level": 4, "stub": None},
            [level])
        self.assertIn("response_rps", out)
        self.assertIn("successful_rps", out)
        self.assertNotIn("throughput_rps", out)


if __name__ == "__main__":
    unittest.main()