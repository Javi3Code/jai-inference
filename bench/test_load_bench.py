#!/usr/bin/env python3
"""Deterministic tests for bench/load_bench.py — stdlib only, no network.

Run: python3 -m unittest discover -s bench -p 'test_*.py'
"""

import json
import os
import sys
import threading
import time
import unittest
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import load_bench  # noqa: E402


class TestPercentile(unittest.TestCase):
    def test_nearest_rank(self):
        vals = list(range(1, 101))  # 1..100
        self.assertEqual(load_bench.percentile(vals, 0.50), 50)
        self.assertEqual(load_bench.percentile(vals, 0.95), 95)
        self.assertEqual(load_bench.percentile(vals, 0.99), 99)

    def test_single_value(self):
        self.assertEqual(load_bench.percentile([42.0], 0.99), 42.0)

    def test_sorted_input_contract(self):
        # percentile() documents a sorted list; callers sort before calling.
        self.assertEqual(load_bench.percentile(sorted([5.0, 1.0, 3.0]), 0.50), 3.0)


class TestStatusCounts(unittest.TestCase):
    def test_buckets_by_exact_status(self):
        counts = load_bench.count_statuses([200, 200, 429, 502, 503])
        self.assertEqual(counts, {"200": 2, "429": 1, "502": 1, "503": 1})

    def test_empty(self):
        self.assertEqual(load_bench.count_statuses([]), {})


class TestProfiles(unittest.TestCase):
    def test_named_profiles_within_hard_caps(self):
        for name, levels in load_bench.PROFILES.items():
            self.assertGreaterEqual(len(levels), 1, name)
            for c in levels:
                self.assertLessEqual(c, load_bench.MAX_CONCURRENCY,
                                     "profile %s exceeds max concurrency" % name)

    def test_low_mid_high_definitions(self):
        self.assertEqual(load_bench.PROFILES["low"], [1, 2])
        self.assertEqual(load_bench.PROFILES["mid"], [4])
        self.assertEqual(load_bench.PROFILES["high"], [8])

    def test_duration_cap(self):
        self.assertLessEqual(load_bench.MAX_PROFILE_SECONDS, 60)


class TestPromptSet(unittest.TestCase):
    def test_fixed_small_set(self):
        self.assertGreaterEqual(len(load_bench.PROMPTS), 2)
        self.assertLessEqual(len(load_bench.PROMPTS), 8)
        for p in load_bench.PROMPTS:
            self.assertIsInstance(p, str)
            self.assertTrue(p.strip())


class _StubHandler(BaseHTTPRequestHandler):
    delay_s = 0.01
    fail_after = None  # monotonic deadline after which the stub returns 500

    def do_POST(self):
        length = int(self.headers.get("Content-Length") or 0)
        if length:
            self.rfile.read(length)
        time.sleep(self.delay_s)
        answer = {
            "id": "chatcmpl-stub", "object": "chat.completion",
            "model": "stub", "choices": [],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
        }
        payload = json.dumps(answer).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, fmt, *args):
        pass


class TestRunAgainstStub(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = ThreadingHTTPServer(("127.0.0.1", 0), _StubHandler)
        cls.thread = threading.Thread(target=cls.server.serve_forever, daemon=True)
        cls.thread.start()
        cls.url = "http://127.0.0.1:%d/v1/chat/completions" % cls.server.server_port

    @classmethod
    def tearDownClass(cls):
        cls.server.shutdown()
        cls.server.server_close()

    def test_run_level_reports_all_observables(self):
        payload = [load_bench.build_payload("stub", load_bench.PROMPTS[0], 16)]
        res = load_bench.run_level(self.url, payload, {}, 2, 5,
                                   deadline=time.monotonic() + 30)
        self.assertEqual(res["concurrency"], 2)
        self.assertEqual(res["attempted"], 5)
        self.assertEqual(res["completed"], 5)
        self.assertEqual(res["deadline_skipped"], 0)
        self.assertEqual(res["status_counts"], {"200": 5})
        self.assertIn("p50", res["latency_ms"])
        self.assertIn("p95", res["latency_ms"])
        self.assertIn("p99", res["latency_ms"])
        self.assertGreater(res["throughput_rps"], 0.0)

    def test_deadline_guard_skips_without_hanging(self):
        # A deadline already in the past: every request is skipped, none sent.
        payload = [load_bench.build_payload("stub", load_bench.PROMPTS[0], 16)]
        res = load_bench.run_level(self.url, payload, {}, 2, 5,
                                   deadline=time.monotonic() - 1)
        self.assertEqual(res["completed"], 0)
        self.assertEqual(res["deadline_skipped"], 5)
        self.assertEqual(res["status_counts"], {})

    def test_transport_errors_counted(self):
        payload = [load_bench.build_payload("stub", load_bench.PROMPTS[0], 16)]
        res = load_bench.run_level("http://127.0.0.1:1/v1/chat/completions",
                                   payload, {}, 1, 2,
                                   deadline=time.monotonic() + 10, timeout=1.0)
        self.assertEqual(res["completed"], 0)
        self.assertEqual(res["transport_errors"], 2)

    def test_per_request_timeout_capped_by_deadline(self):
        # A slow stub (300 ms) with a 150 ms remaining deadline and a 30 s
        # timeout: the request must be cut at ~150 ms, never run 30 s.
        _StubHandler.delay_s = 0.3
        try:
            payload = [load_bench.build_payload("stub", load_bench.PROMPTS[0], 16)]
            start = time.monotonic()
            res = load_bench.run_level(self.url, payload, {}, 1, 1,
                                       deadline=start + 0.15, timeout=30.0)
            elapsed = time.monotonic() - start
            self.assertEqual(res["completed"], 0)
            self.assertEqual(res["transport_errors"], 1)
            self.assertLess(elapsed, 5.0)
        finally:
            _StubHandler.delay_s = 0.01


class TestResultDocument(unittest.TestCase):
    def test_host_facts_and_schema_keys(self):
        host = load_bench.collect_host_facts()
        self.assertIn("memsize_bytes", host)
        self.assertIn("free_estimate_bytes", host)
        self.assertIn("git_sha", host)
        doc = load_bench.build_result_document(
            profile="low", endpoint="http://x", model="m",
            prompts=load_bench.PROMPTS, max_tokens=16, timeout_s=5.0,
            requests_per_level=2, auth_source=None,
            health={"healthz_status": 200}, levels=[], host=host)
        for key in ("generated_at", "profile", "endpoint", "model",
                    "requests_per_level", "auth", "host", "levels", "measured"):
            self.assertIn(key, doc)
        self.assertTrue(doc["measured"])
        # The auth record never carries a credential value.
        self.assertNotIn("value", json.dumps(doc["auth"]))


if __name__ == "__main__":
    unittest.main()