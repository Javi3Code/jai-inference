#!/usr/bin/env python3
"""Deterministic tests for bench/load_bench.py — stdlib only, no network.

Run: python3 -m unittest discover -s bench -p 'test_*.py'
"""

import builtins
import contextlib
import io
import json
import os
import shutil
import sys
import tempfile
import threading
import time
import unittest
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from unittest import mock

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


class TestExitStatuses(unittest.TestCase):
    """Finding R3-exit-zero-on-total-failure / R4-SILENT-ALL-FAIL-EXIT0:
    a measured run with zero completed requests must exit non-zero; the
    unmeasured health path keeps exit 3."""

    def _argv(self, out_dir, profile="low"):
        return ["--stub", "--profile", profile, "--model", "stub-model",
                "--out-dir", out_dir]

    def test_stub_run_exits_zero(self):
        # PRESERVE: a clean measured run still exits 0.
        out_dir = tempfile.mkdtemp(prefix="bench_exit_ok_")
        self.addCleanup(shutil.rmtree, out_dir, True)
        self.assertEqual(load_bench.main(self._argv(out_dir)), 0)

    def test_all_requests_failed_exits_nonzero(self):
        out_dir = tempfile.mkdtemp(prefix="bench_exit_allfail_")
        self.addCleanup(shutil.rmtree, out_dir, True)
        failed = {"status": None, "latency_ms": 1.0, "retry_after": None,
                  "error": "ConnectionRefusedError: stub"}
        stderr = io.StringIO()
        with mock.patch.object(load_bench, "one_request", return_value=dict(failed)):
            with contextlib.redirect_stderr(stderr):
                rc = load_bench.main(self._argv(out_dir))
        self.assertNotEqual(rc, 0)
        self.assertIn("ALL REQUESTS FAILED", stderr.getvalue())

    def test_unmeasured_health_path_keeps_exit_three(self):
        # PRESERVE: the unmeasured health path still exits 3.
        out_dir = tempfile.mkdtemp(prefix="bench_exit_notmeasured_")
        self.addCleanup(shutil.rmtree, out_dir, True)
        health = {"healthz_status": None, "healthz_error": "URLError: refused"}
        argv = ["--endpoint", "http://127.0.0.1:9", "--profile", "low",
                "--model", "stub-model", "--out-dir", out_dir]
        with mock.patch.object(load_bench, "probe_health", return_value=dict(health)):
            rc = load_bench.main(argv)
        self.assertEqual(rc, 3)


class TestHealthErrorDetail(unittest.TestCase):
    """Finding R4-HEALTH-ERROR-DROPPED: a non-200 /healthz answer must be
    recorded with status + truncated body snippet, not a bare code."""

    class _HealthStub(BaseHTTPRequestHandler):
        body = b"model loading: 42%"
        status = 503

        def do_GET(self):
            payload = self.body
            self.send_response(self.status)
            self.send_header("Content-Type", "text/plain")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def log_message(self, fmt, *args):
            pass

    def setUp(self):
        # Reset shared class state: tests mutate it and run in any order.
        self._HealthStub.status = 503
        self._HealthStub.body = b"model loading: 42%"
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), self._HealthStub)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.endpoint = "http://127.0.0.1:%d" % self.server.server_port

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()

    def test_http_error_records_status_and_body_snippet(self):
        health = load_bench.probe_health(self.endpoint)
        self.assertEqual(health["healthz_status"], 503)
        self.assertIsNotNone(health["healthz_error"])
        self.assertIn("503", health["healthz_error"])
        self.assertIn("42%", health["healthz_error"])

    def test_body_snippet_is_truncated(self):
        self._HealthStub.body = b"x" * 5000
        health = load_bench.probe_health(self.endpoint)
        self.assertEqual(health["healthz_status"], 503)
        self.assertLessEqual(len(health["healthz_error"]), 400)

    def test_healthy_endpoint_still_reports_no_error(self):
        # PRESERVE: a 200 health answer keeps healthz_error None.
        self._HealthStub.status = 200
        self._HealthStub.body = b"ok"
        health = load_bench.probe_health(self.endpoint)
        self.assertEqual(health["healthz_status"], 200)
        self.assertIsNone(health["healthz_error"])

    def test_unreachable_endpoint_still_reports_transport_error(self):
        # PRESERVE: an unreachable endpoint keeps status None + error text.
        health = load_bench.probe_health("http://127.0.0.1:1")
        self.assertIsNone(health["healthz_status"])
        self.assertIsNotNone(health["healthz_error"])


class TestHeaderErrorNoEcho(unittest.TestCase):
    """Finding R3-header-error-echoes-value: the malformed-header diagnostic
    must name only the offending argument position, never the value."""

    BASE = ["--endpoint", "http://127.0.0.1:8082", "--model", "m"]

    def test_malformed_header_error_does_not_echo_value(self):
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            with self.assertRaises(SystemExit) as cm:
                load_bench.parse_args(self.BASE + [
                    "--header", "Authorization Bearer supersecret123"])
        self.assertEqual(cm.exception.code, 2)
        out = stderr.getvalue()
        self.assertNotIn("supersecret123", out)
        self.assertIn("#1", out)  # names the offending position

    def test_well_formed_header_still_parses(self):
        # PRESERVE: a valid "Name: value" header still lands in headers.
        args = load_bench.parse_args(self.BASE + ["--header", "X-Foo: bar"])
        self.assertEqual(args.headers["X-Foo"], "bar")


class TestOutputDirGuarded(unittest.TestCase):
    """Finding R4-UNBOUNDED-OUT-DIR: output setup is guarded with an explicit
    error message, and each level's aggregate is written as it completes."""

    def test_unwritable_out_dir_exits_with_message_not_traceback(self):
        tmp = tempfile.mkdtemp(prefix="bench_outdir_")
        self.addCleanup(shutil.rmtree, tmp, True)
        blocker = os.path.join(tmp, "a-file")
        with open(blocker, "w") as f:
            f.write("x")
        bad_dir = os.path.join(blocker, "sub")  # parent is a regular file
        stderr = io.StringIO()
        argv = ["--stub", "--profile", "low", "--model", "stub-model",
                "--out-dir", bad_dir]
        with contextlib.redirect_stderr(stderr):
            rc = load_bench.main(argv)
        self.assertEqual(rc, 2)
        self.assertIn("output directory", stderr.getvalue())

    def test_later_write_failure_keeps_earlier_levels(self):
        # The first level's aggregate is on disk before the second write
        # fails, so a later write failure does not lose earlier results.
        tmp = tempfile.mkdtemp(prefix="bench_partial_")
        self.addCleanup(shutil.rmtree, tmp, True)
        level_a = {"concurrency": 1, "wall_s": 1.0, "attempted": 2,
                   "completed": 2, "deadline_skipped": 0, "transport_errors": 0,
                   "status_counts": {"200": 2}, "latency_ms": None,
                   "throughput_rps": 2.0, "retry_after_seen": [],
                   "error_samples": []}
        level_b = dict(level_a, concurrency=2, completed=1)
        levels = [level_a, level_b]

        def fake_run_level(*a, **k):
            return dict(levels.pop(0))

        real_open = builtins.open
        calls = {"n": 0}

        def flaky_open(path, mode="r", *a, **k):
            calls["n"] += 1
            if calls["n"] == 2:
                raise OSError(28, "No space left on device")
            return real_open(path, mode, *a, **k)

        argv = ["--stub", "--profile", "low", "--model", "stub-model",
                "--out-dir", tmp]
        stderr = io.StringIO()
        with mock.patch.object(load_bench, "run_level", side_effect=fake_run_level):
            with mock.patch.object(builtins, "open", side_effect=flaky_open):
                with contextlib.redirect_stderr(stderr):
                    rc = load_bench.main(argv)
        self.assertEqual(rc, 2)
        self.assertIn("No space left", stderr.getvalue())
        files = [f for f in os.listdir(tmp) if f.endswith(".json")]
        self.assertEqual(len(files), 1)
        with real_open(os.path.join(tmp, files[0])) as f:
            doc = json.load(f)
        self.assertEqual(len(doc["levels"]), 1)
        self.assertEqual(doc["levels"][0]["concurrency"], 1)


class TestRequestsPerLevelCap(unittest.TestCase):
    """Finding R4-UNCAPPED-REQUESTS-QUEUE: --requests-per-level has a sane
    upper bound so the executor queue cannot grow without limit."""

    BASE = ["--endpoint", "http://127.0.0.1:8082", "--model", "m"]

    def test_cap_constant_exists_and_is_sane(self):
        self.assertTrue(hasattr(load_bench, "MAX_REQUESTS_PER_LEVEL"))
        self.assertGreater(load_bench.MAX_REQUESTS_PER_LEVEL,
                           load_bench.DEFAULT_REQUESTS_PER_LEVEL)
        self.assertLessEqual(load_bench.MAX_REQUESTS_PER_LEVEL, 10000)

    def test_value_above_cap_is_refused(self):
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            with self.assertRaises(SystemExit) as cm:
                load_bench.parse_args(self.BASE + [
                    "--requests-per-level", str(load_bench.MAX_REQUESTS_PER_LEVEL + 1)])
        self.assertEqual(cm.exception.code, 2)
        self.assertIn("requests-per-level", stderr.getvalue())

    def test_value_at_cap_is_accepted(self):
        args = load_bench.parse_args(self.BASE + [
            "--requests-per-level", str(load_bench.MAX_REQUESTS_PER_LEVEL)])
        self.assertEqual(args.requests_per_level, load_bench.MAX_REQUESTS_PER_LEVEL)

    def test_lower_bound_still_enforced(self):
        # PRESERVE: the existing lower-bound validation still holds.
        with contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit) as cm:
                load_bench.parse_args(self.BASE + ["--requests-per-level", "0"])
        self.assertEqual(cm.exception.code, 2)


if __name__ == "__main__":
    unittest.main()