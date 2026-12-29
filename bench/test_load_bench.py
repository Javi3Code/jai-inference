#!/usr/bin/env python3
"""Deterministic tests for bench/load_bench.py — stdlib only, no network.

Run: python3 -m unittest discover -s bench -p 'test_*.py'
"""

import builtins
import contextlib
import errno
import io
import json
import os
import shutil
import signal
import socket
import sys
import tempfile
import threading
import time
import unittest
import urllib.error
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
    # Monotonic deadline after which the stub answers 500 instead of 200,
    # so tests can drive non-200 answers through run_level. None = never.
    fail_after = None

    def do_POST(self):
        length = int(self.headers.get("Content-Length") or 0)
        if length:
            self.rfile.read(length)
        time.sleep(self.delay_s)
        if self.fail_after is not None and time.monotonic() > self.fail_after:
            payload = json.dumps({"error": "stub: fail_after deadline passed"}).encode()
            self.send_response(500)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
            return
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
        self.assertGreater(res["response_rps"], 0.0)
        # Clean run: every answered response is 2xx, the rates match.
        self.assertEqual(res["successful_rps"], res["response_rps"])
        # A clean run attributes nothing to the harness deadline budget.
        self.assertEqual(res["deadline_overrun"], 0)

    def test_deadline_guard_skips_without_hanging(self):
        # A deadline already in the past: every request is skipped, none sent.
        payload = [load_bench.build_payload("stub", load_bench.PROMPTS[0], 16)]
        res = load_bench.run_level(self.url, payload, {}, 2, 5,
                                   deadline=time.monotonic() - 1)
        self.assertEqual(res["completed"], 0)
        self.assertEqual(res["deadline_skipped"], 5)
        self.assertEqual(res["status_counts"], {})

    def test_transport_errors_counted(self):
        # Hermetic (advisory L9 item 3): never probe the fixed port 1 —
        # its outcome depends on the ambient environment (whatever happens
        # to listen there, plus proxy env vars). Bind an ephemeral port and
        # close it: the port is closed now, and the cleared environment
        # keeps any ambient proxy configuration out of the request.
        sock = socket.socket()
        sock.bind(("127.0.0.1", 0))
        dead_port = sock.getsockname()[1]
        sock.close()
        payload = [load_bench.build_payload("stub", load_bench.PROMPTS[0], 16)]
        with mock.patch.dict(os.environ, {"no_proxy": "127.0.0.1"}, clear=True):
            res = load_bench.run_level(
                "http://127.0.0.1:%d/v1/chat/completions" % dead_port,
                payload, {}, 1, 2,
                deadline=time.monotonic() + 10, timeout=1.0)
        self.assertEqual(res["completed"], 0)
        self.assertEqual(res["transport_errors"], 2)

    def test_per_request_timeout_capped_by_deadline(self):
        # A slow stub (300 ms) with a 150 ms remaining deadline and a 30 s
        # timeout: the request must be cut at ~150 ms, never run 30 s. The
        # cut happens because the harness budget ran out, so the request is
        # attributed to the harness (deadline_overrun), not to the target as
        # a transport error (finding R3-deadline-cap-not-absolute).
        _StubHandler.delay_s = 0.3
        try:
            payload = [load_bench.build_payload("stub", load_bench.PROMPTS[0], 16)]
            start = time.monotonic()
            res = load_bench.run_level(self.url, payload, {}, 1, 1,
                                       deadline=start + 0.15, timeout=30.0)
            elapsed = time.monotonic() - start
            self.assertEqual(res["completed"], 0)
            self.assertEqual(res["transport_errors"], 0)
            self.assertEqual(res["deadline_overrun"], 1)
            self.assertEqual(res["deadline_skipped"], 0)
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
                   "completed": 2, "deadline_skipped": 0,
                   "deadline_overrun": 0, "transport_errors": 0,
                   "status_counts": {"200": 2}, "latency_ms": None,
                   "response_rps": 2.0, "successful_rps": 2.0,
                   "retry_after_seen": [], "error_samples": []}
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


class TestResultFilenameUniqueness(unittest.TestCase):
    """Finding R3-result-filename-collision: result filenames must be unique
    per run, so two runs of the same profile and endpoint inside one second
    never overwrite each other (measured and not-measured paths alike)."""

    def test_same_second_runs_do_not_collide(self):
        a = load_bench.result_filename(profile="low",
                                       endpoint="http://127.0.0.1:8082")
        b = load_bench.result_filename(profile="low",
                                       endpoint="http://127.0.0.1:8082")
        self.assertNotEqual(a, b)
        self.assertTrue(a.endswith(".json"))
        self.assertTrue(b.endswith(".json"))

    def test_not_measured_filenames_are_unique(self):
        a = load_bench.result_filename(not_measured=True)
        b = load_bench.result_filename(not_measured=True)
        self.assertNotEqual(a, b)
        self.assertIn("not-measured", a)

    def test_name_carries_profile_and_endpoint_slug(self):
        name = load_bench.result_filename(profile="mid",
                                          endpoint="http://127.0.0.1:8083")
        self.assertIn("mid", name)
        self.assertIn("127.0.0.1_8083", name)


class TestHostFactsPerField(unittest.TestCase):
    """Finding R3-vm-stat-parse-fragile: a vm_stat header variant must not
    drop the whole host-facts block; the unparseable field records None and
    the remaining fields stay usable."""

    VM_VARIANT = (
        "Mach Virtual Memory Statistics: (page size of bytes)\n"
        "Pages free:                              12345.\n"
        "Pages inactive:                          23456.\n"
    )
    VM_VALID = (
        "Mach Virtual Memory Statistics: (page size of 16384 bytes)\n"
        "Pages free:                              12345.\n"
        "Pages inactive:                          23456.\n"
    )

    def _fake_run(self, vm_out):
        def run(cmd, **kwargs):
            class _R:
                stdout = ""
                returncode = 0
            r = _R()
            if cmd[0] == "sysctl":
                r.stdout = "137438953472\n"
            elif cmd[0] == "vm_stat":
                r.stdout = vm_out
            elif cmd[0] == "git":
                r.stdout = "deadbeefcafe\n"
            else:
                raise AssertionError("unexpected command %r" % (cmd,))
            return r
        return run

    def test_malformed_page_size_keeps_other_fields(self):
        with mock.patch.object(load_bench.subprocess, "run",
                               side_effect=self._fake_run(self.VM_VARIANT)):
            facts = load_bench.collect_host_facts()
        self.assertEqual(facts["memsize_bytes"], 137438953472)
        self.assertIsNone(facts["page_size_bytes"])
        self.assertEqual(facts["free_pages"], 12345)
        self.assertEqual(facts["inactive_pages"], 23456)
        self.assertIsNone(facts["free_estimate_bytes"])
        self.assertEqual(facts["git_sha"], "deadbeefcafe")

    def test_valid_output_still_parses_everything(self):
        # PRESERVE: a well-formed vm_stat still yields every field.
        with mock.patch.object(load_bench.subprocess, "run",
                               side_effect=self._fake_run(self.VM_VALID)):
            facts = load_bench.collect_host_facts()
        self.assertEqual(facts["page_size_bytes"], 16384)
        self.assertEqual(facts["free_pages"], 12345)
        self.assertEqual(facts["free_estimate_bytes"], 12345 * 16384)


class TestStubFailureHook(unittest.TestCase):
    """Finding R3-dead-stub-failure-hook: _StubHandler.fail_after is
    implemented — after the monotonic deadline the stub answers 500, so
    tests can drive non-200 answers through run_level."""

    @classmethod
    def setUpClass(cls):
        cls.server = ThreadingHTTPServer(("127.0.0.1", 0), _StubHandler)
        cls.thread = threading.Thread(target=cls.server.serve_forever,
                                      daemon=True)
        cls.thread.start()
        cls.url = "http://127.0.0.1:%d/v1/chat/completions" % cls.server.server_port

    @classmethod
    def tearDownClass(cls):
        _StubHandler.fail_after = None
        _StubHandler.delay_s = 0.01
        cls.server.shutdown()
        cls.server.server_close()

    def test_fail_after_past_drives_500_through_run_level(self):
        _StubHandler.fail_after = time.monotonic() - 1.0
        payload = [load_bench.build_payload("stub", load_bench.PROMPTS[0], 16)]
        res = load_bench.run_level(self.url, payload, {}, 1, 3,
                                   deadline=time.monotonic() + 30)
        self.assertEqual(res["status_counts"], {"500": 3})
        self.assertEqual(res["completed"], 3)
        self.assertEqual(res["transport_errors"], 0)

    def test_fail_after_unset_keeps_200(self):
        # PRESERVE: without the hook the stub still answers 200.
        _StubHandler.fail_after = None
        payload = [load_bench.build_payload("stub", load_bench.PROMPTS[0], 16)]
        res = load_bench.run_level(self.url, payload, {}, 1, 2,
                                   deadline=time.monotonic() + 30)
        self.assertEqual(res["status_counts"], {"200": 2})


class TestCliContract(unittest.TestCase):
    """Finding R3-cli-path-untested: the CLI contract the README documents
    is proved here — parse_args validation, --auth-env handling, and the
    documented refusals. No network is touched."""

    def test_endpoint_required_unless_stub(self):
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            with self.assertRaises(SystemExit) as cm:
                load_bench.parse_args(["--model", "m"])
        self.assertEqual(cm.exception.code, 2)
        self.assertIn("--endpoint is required", stderr.getvalue())

    def test_endpoint_and_stub_are_mutually_exclusive(self):
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            with self.assertRaises(SystemExit) as cm:
                load_bench.parse_args(["--stub", "--endpoint", "http://x",
                                       "--model", "m"])
        self.assertEqual(cm.exception.code, 2)
        self.assertIn("mutually exclusive", stderr.getvalue())

    def test_unknown_profile_is_rejected(self):
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            with self.assertRaises(SystemExit) as cm:
                load_bench.parse_args(["--endpoint", "http://x",
                                       "--model", "m", "--profile", "turbo"])
        self.assertEqual(cm.exception.code, 2)
        self.assertIn("unknown profile", stderr.getvalue())

    def test_default_profile_is_low_and_all_expands(self):
        args = load_bench.parse_args(["--stub", "--model", "m"])
        self.assertEqual(args.profile, ["low"])
        args = load_bench.parse_args(["--stub", "--model", "m",
                                      "--profile", "all"])
        self.assertEqual(args.profile, ["low", "mid", "high"])

    def test_repeated_headers_parse(self):
        args = load_bench.parse_args(["--stub", "--model", "m",
                                      "--header", "X-A: 1",
                                      "--header", "X-B: 2"])
        self.assertEqual(args.headers["X-A"], "1")
        self.assertEqual(args.headers["X-B"], "2")

    def test_auth_env_unset_is_rejected(self):
        env = {k: v for k, v in os.environ.items() if k != "BENCH_TEST_KEY"}
        with mock.patch.dict(os.environ, env, clear=True):
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr):
                with self.assertRaises(SystemExit) as cm:
                    load_bench.parse_args(["--stub", "--model", "m",
                                           "--auth-env", "BENCH_TEST_KEY"])
        self.assertEqual(cm.exception.code, 2)
        self.assertIn("BENCH_TEST_KEY", stderr.getvalue())

    def test_auth_env_set_builds_bearer_and_records_source_only(self):
        with mock.patch.dict(os.environ,
                             {"BENCH_TEST_KEY": "s3cret-value"}, clear=True):
            args = load_bench.parse_args(["--stub", "--model", "m",
                                          "--auth-env", "BENCH_TEST_KEY"])
        self.assertEqual(args.headers["Authorization"], "Bearer s3cret-value")
        self.assertEqual(args.auth_source, "env:BENCH_TEST_KEY")
        # The recorded auth record never carries the value.
        self.assertNotIn("s3cret-value", json.dumps({"source": args.auth_source}))


class TestRenderTable(unittest.TestCase):
    """Finding R3-cli-path-untested: render_table must format a level whose
    latency_ms is null (all requests failed) without raising."""

    def _doc(self, latency):
        level = {"concurrency": 1, "wall_s": 1.0, "attempted": 2,
                 "completed": 1, "deadline_skipped": 0,
                 "deadline_overrun": 0, "transport_errors": 1,
                 "status_counts": {}, "latency_ms": latency,
                 "response_rps": 1.0, "successful_rps": 1.0,
                 "retry_after_seen": [], "error_samples": []}
        return {"profile": "low", "endpoint": "http://x", "model": "m",
                "levels": [level]}

    def test_null_latency_renders_dashes(self):
        out = load_bench.render_table(self._doc(None))
        self.assertIn("| - | - | - |", out)

    def test_latency_values_render(self):
        # PRESERVE: real percentiles still render.
        out = load_bench.render_table(
            self._doc({"p50": 1.5, "p95": 2.5, "p99": 3.5}))
        self.assertIn("1.5", out)
        self.assertIn("3.5", out)


class TestOneRequest(unittest.TestCase):
    """Finding R3-cli-path-untested: one_request is exercised directly
    against the in-process stub (no external network)."""

    @classmethod
    def setUpClass(cls):
        cls.server = ThreadingHTTPServer(("127.0.0.1", 0), _StubHandler)
        cls.thread = threading.Thread(target=cls.server.serve_forever,
                                      daemon=True)
        cls.thread.start()
        cls.url = "http://127.0.0.1:%d/v1/chat/completions" % cls.server.server_port

    @classmethod
    def tearDownClass(cls):
        cls.server.shutdown()
        cls.server.server_close()

    def test_post_returns_status_and_latency(self):
        payload = load_bench.build_payload("stub", "hi", 8)
        res = load_bench.one_request(self.url, payload,
                                     {"Content-Type": "application/json"}, 5.0)
        self.assertEqual(res["status"], 200)
        self.assertGreater(res["latency_ms"], 0.0)
        self.assertIsNone(res["retry_after"])


class TestStubProvenance(unittest.TestCase):
    """Finding R3-stub-run-marked-measured / R4-STUB-RESULT-PROVENANCE: a
    --stub run must record its provenance in the emitted document so a
    self-test artifact is distinguishable from a real measurement."""

    def test_stub_document_carries_stub_provenance(self):
        out_dir = tempfile.mkdtemp(prefix="bench_prov_")
        self.addCleanup(shutil.rmtree, out_dir, True)
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            rc = load_bench.main(["--stub", "--profile", "low",
                                  "--model", "stub-model",
                                  "--out-dir", out_dir])
        self.assertEqual(rc, 0)
        files = [f for f in os.listdir(out_dir) if f.endswith(".json")]
        self.assertEqual(len(files), 1)
        with open(os.path.join(out_dir, files[0])) as f:
            doc = json.load(f)
        self.assertTrue(doc["measured"])
        self.assertEqual(doc["provenance"], "stub-self-test")
        # The markdown summary and results path are still printed.
        self.assertIn("| level |", stdout.getvalue())
        self.assertIn("results:", stdout.getvalue())

    def test_live_document_default_provenance(self):
        doc = load_bench.build_result_document(
            profile="low", endpoint="http://x", model="m",
            prompts=load_bench.PROMPTS, max_tokens=16, timeout_s=5.0,
            requests_per_level=2, auth_source=None,
            health={"healthz_status": 200}, levels=[], host={})
        self.assertEqual(doc["provenance"], "live-endpoint")


class TestHostFactsNeverAborts(unittest.TestCase):
    """Findings R3-001/R4-001: collect_host_facts must never raise. A
    vm_stat value that passes isdigit() but not int() (e.g. a superscript
    digit) used to escape the parse and abort the whole run with a
    traceback and no results file; the bad field must degrade to None and
    the rest of the block stay usable."""

    VM_SUPERSCRIPT = (
        "Mach Virtual Memory Statistics: (page size of 16384 bytes)\n"
        "Pages free:                              12\u00b2.\n"
        "Pages inactive:                          23456.\n"
    )

    def _fake_run(self, vm_out):
        def run(cmd, **kwargs):
            class _R:
                stdout = ""
                returncode = 0
            r = _R()
            if cmd[0] == "sysctl":
                r.stdout = "137438953472\n"
            elif cmd[0] == "vm_stat":
                r.stdout = vm_out
            elif cmd[0] == "git":
                r.stdout = "deadbeefcafe\n"
            else:
                raise AssertionError("unexpected command %r" % (cmd,))
            return r
        return run

    def test_digit_like_value_degrades_to_none_not_abort(self):
        with mock.patch.object(load_bench.subprocess, "run",
                               side_effect=self._fake_run(self.VM_SUPERSCRIPT)):
            facts = load_bench.collect_host_facts()  # must not raise
        self.assertEqual(facts["memsize_bytes"], 137438953472)
        self.assertEqual(facts["git_sha"], "deadbeefcafe")
        self.assertIsNone(facts["free_pages"])  # bad field: None
        self.assertEqual(facts["inactive_pages"], 23456)  # rest usable
        self.assertEqual(facts["page_size_bytes"], 16384)
        self.assertIsNone(facts["free_estimate_bytes"])  # free missing


class TestNotMeasuredProvenance(unittest.TestCase):
    """Finding R3-003: the not-measured write path must pass the run's
    provenance explicitly, like the measured path does. A --stub run that
    reached the not-measured path would otherwise emit a self-test artifact
    labelled "live-endpoint" (the build default). The stub branch never
    probes health today, so the scenario is unreachable end-to-end; the
    wiring is pinned at the call site and the live not-measured document's
    recorded provenance is asserted from the written file."""

    def test_not_measured_path_passes_provenance(self):
        out_dir = tempfile.mkdtemp(prefix="bench_notmeas_prov_")
        self.addCleanup(shutil.rmtree, out_dir, True)
        health = {"healthz_status": 503, "healthz_error": "HTTP 503: down"}
        real_build = load_bench.build_result_document
        captured = {}

        def spy_build(*a, **k):
            captured.update(k)
            return real_build(*a, **k)

        argv = ["--endpoint", "http://127.0.0.1:9", "--profile", "low",
                "--model", "stub-model", "--out-dir", out_dir]
        with mock.patch.object(load_bench, "probe_health",
                               return_value=dict(health)):
            with mock.patch.object(load_bench, "build_result_document",
                                   side_effect=spy_build):
                rc = load_bench.main(argv)
        self.assertEqual(rc, 3)
        self.assertIn("provenance", captured)
        self.assertEqual(captured["provenance"], "live-endpoint")
        # The written document carries the provenance too.
        files = [f for f in os.listdir(out_dir) if f.endswith(".json")]
        self.assertEqual(len(files), 1)
        with open(os.path.join(out_dir, files[0])) as f:
            doc = json.load(f)
        self.assertEqual(doc["provenance"], "live-endpoint")
        self.assertFalse(doc["measured"])


class TestAtomicResultsWrite(unittest.TestCase):
    """Finding R4-001: the incremental per-level write must be atomic —
    serialize the full document, write a temp file in the same directory,
    os.replace. A failed write must preserve the previous on-disk content;
    the old mode "w" truncated before json.dump, so a failure mid-write
    destroyed already-recorded levels."""

    def test_failed_second_write_preserves_first_level(self):
        tmp = tempfile.mkdtemp(prefix="bench_atomic_")
        self.addCleanup(shutil.rmtree, tmp, True)
        level_a = {"concurrency": 1, "wall_s": 1.0, "attempted": 2,
                   "completed": 2, "deadline_skipped": 0,
                   "deadline_overrun": 0, "transport_errors": 0,
                   "status_counts": {"200": 2}, "latency_ms": None,
                   "response_rps": 2.0, "successful_rps": 2.0,
                   "retry_after_seen": [], "error_samples": []}
        level_b = dict(level_a, concurrency=2)
        levels = [level_a, level_b]

        def fake_run_level(*a, **k):
            return dict(levels.pop(0))

        real_replace = os.replace
        calls = {"n": 0}

        def flaky_replace(src, dst):
            calls["n"] += 1
            if calls["n"] == 2:
                raise OSError(28, "No space left on device")
            return real_replace(src, dst)

        argv = ["--stub", "--profile", "low", "--model", "stub-model",
                "--out-dir", tmp]
        stderr = io.StringIO()
        with mock.patch.object(load_bench, "run_level", side_effect=fake_run_level):
            with mock.patch.object(load_bench.os, "replace",
                                   side_effect=flaky_replace):
                with contextlib.redirect_stderr(stderr):
                    rc = load_bench.main(argv)
        self.assertEqual(rc, 2)
        self.assertIn("No space left", stderr.getvalue())
        files = os.listdir(tmp)
        self.assertEqual(len(files), 1)  # no leftover temp file
        with open(os.path.join(tmp, files[0])) as f:
            doc = json.load(f)
        self.assertEqual(len(doc["levels"]), 1)  # level 1 preserved
        self.assertEqual(doc["levels"][0]["concurrency"], 1)


class TestWriteFailureStopsRun(unittest.TestCase):
    """Finding R4-002/R3-partial-write-continues: after a results-write
    failure the run must stop — no success-shaped table or "results:" line
    for a file that was never written, and remaining profiles must not run
    at full load. Exit stays 2."""

    def test_first_write_failure_stops_profiles_and_hides_summary(self):
        tmp = tempfile.mkdtemp(prefix="bench_stop_")
        self.addCleanup(shutil.rmtree, tmp, True)
        calls = {"n": 0}

        def counting_run_level(*a, **k):
            calls["n"] += 1
            return {"concurrency": 1, "wall_s": 1.0, "attempted": 2,
                    "completed": 2, "deadline_skipped": 0,
                    "deadline_overrun": 0, "transport_errors": 0,
                    "status_counts": {"200": 2}, "latency_ms": None,
                    "response_rps": 2.0, "successful_rps": 2.0,
                    "retry_after_seen": [], "error_samples": []}

        real_open = builtins.open

        def failing_open(path, mode="r", *a, **k):
            if "w" in mode:
                raise OSError(28, "No space left on device")
            return real_open(path, mode, *a, **k)

        argv = ["--stub", "--profile", "all", "--model", "stub-model",
                "--out-dir", tmp]
        stdout = io.StringIO()
        stderr = io.StringIO()
        with mock.patch.object(load_bench, "run_level",
                               side_effect=counting_run_level):
            with mock.patch.object(builtins, "open", side_effect=failing_open):
                with contextlib.redirect_stdout(stdout):
                    with contextlib.redirect_stderr(stderr):
                        rc = load_bench.main(argv)
        self.assertEqual(rc, 2)
        self.assertIn("No space left", stderr.getvalue())
        # No success-shaped output for an unwritten file.
        self.assertNotIn("results:", stdout.getvalue())
        self.assertNotIn("| level |", stdout.getvalue())
        # The profile loop stopped at the first failure: only the first
        # level of the first profile ran (low c1), not the rest.
        self.assertEqual(calls["n"], 1)
        self.assertEqual(os.listdir(tmp), [])  # nothing was written


class TestHealthErrorBodyClosed(unittest.TestCase):
    """Finding R3-health-body-unclosed: the HTTPError branch of probe_health
    must close the error response so the failure path releases the
    connection deterministically."""

    def test_http_error_response_is_closed(self):
        fp = io.BytesIO(b"model loading: 42%")
        err = urllib.error.HTTPError(
            "http://127.0.0.1/healthz", 503, "Service Unavailable", {}, fp)
        with mock.patch.object(load_bench.urllib.request, "urlopen",
                               side_effect=err):
            health = load_bench.probe_health("http://127.0.0.1")
        self.assertEqual(health["healthz_status"], 503)
        self.assertIn("42%", health["healthz_error"])
        self.assertTrue(fp.closed)


class TestHealthBodyTruncationMarker(unittest.TestCase):
    """Finding R3-truncation-marker-missed: the health-body read is bounded
    in bytes but the truncation test compared decoded characters, so a
    multi-byte body cut at the byte bound stored without a "..." marker.
    The marker must be added when content was cut (byte-bound aware)."""

    class _MultiByteStub(BaseHTTPRequestHandler):
        body = b""
        status = 503

        def do_GET(self):
            self.send_response(self.status)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Content-Length", str(len(self.body)))
            self.end_headers()
            self.wfile.write(self.body)

        def log_message(self, fmt, *args):
            pass

    def setUp(self):
        self._MultiByteStub.body = b""
        self._MultiByteStub.status = 503
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), self._MultiByteStub)
        self.thread = threading.Thread(target=self.server.serve_forever,
                                       daemon=True)
        self.thread.start()
        self.endpoint = "http://127.0.0.1:%d" % self.server.server_port

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()

    def test_multibyte_body_cut_at_byte_bound_gets_marker(self):
        # 300 two-byte chars = 600 bytes; the 201-byte read bound cuts it.
        # Decoded that is ~100 chars, so a character-count test would not
        # fire — the marker must come from the byte bound.
        self._MultiByteStub.body = "é".encode("utf-8") * 300
        health = load_bench.probe_health(self.endpoint)
        self.assertEqual(health["healthz_status"], 503)
        self.assertTrue(health["healthz_error"].endswith("..."),
                        health["healthz_error"][-20:])

    def test_short_body_gets_no_marker(self):
        # PRESERVE: a body under the byte bound keeps its exact content.
        self._MultiByteStub.body = "todo bien".encode("utf-8")
        health = load_bench.probe_health(self.endpoint)
        self.assertIn("todo bien", health["healthz_error"])
        self.assertFalse(health["healthz_error"].endswith("..."))


class TestWrittenDocumentContents(unittest.TestCase):
    """Finding R3-final-doc-unproved: the happy-path written document must
    carry totals derived from the levels actually written (recomputed after
    levels are added, never frozen from the empty build-time list), and a
    test must assert the written file's contents on a successful run."""

    def test_summarize_levels_derives_from_levels(self):
        levels = [
            {"completed": 3, "attempted": 3, "deadline_skipped": 0,
             "deadline_overrun": 0, "transport_errors": 0},
            {"completed": 2, "attempted": 3, "deadline_skipped": 0,
             "deadline_overrun": 1, "transport_errors": 0},
        ]
        t = load_bench.summarize_levels(levels)
        self.assertEqual(t["levels"], 2)
        self.assertEqual(t["completed"], 5)
        self.assertEqual(t["attempted"], 6)
        self.assertEqual(t["deadline_overrun"], 1)
        self.assertEqual(load_bench.summarize_levels([]),
                         {"levels": 0, "completed": 0, "attempted": 0,
                          "deadline_skipped": 0, "deadline_overrun": 0,
                          "transport_errors": 0})

    def test_happy_path_file_carries_totals_and_all_levels(self):
        out_dir = tempfile.mkdtemp(prefix="bench_doc_")
        self.addCleanup(shutil.rmtree, out_dir, True)
        with contextlib.redirect_stdout(io.StringIO()):
            rc = load_bench.main(["--stub", "--profile", "low",
                                  "--model", "stub-model",
                                  "--out-dir", out_dir])
        self.assertEqual(rc, 0)
        files = [f for f in os.listdir(out_dir) if f.endswith(".json")]
        self.assertEqual(len(files), 1)
        with open(os.path.join(out_dir, files[0])) as f:
            doc = json.load(f)
        # low profile = levels [1, 2]: both levels are in the written file.
        self.assertEqual(len(doc["levels"]), 2)
        self.assertEqual([lv["concurrency"] for lv in doc["levels"]], [1, 2])
        # Totals are derived from the written levels, not frozen empty.
        self.assertEqual(doc["totals"]["levels"], 2)
        self.assertEqual(doc["totals"]["completed"],
                         sum(lv["completed"] for lv in doc["levels"]))
        self.assertEqual(doc["totals"]["attempted"],
                         sum(lv["attempted"] for lv in doc["levels"]))
        self.assertEqual(doc["totals"]["transport_errors"], 0)
        for lv in doc["levels"]:
            self.assertEqual(lv["status_counts"], {"200": 10})  # default rpl


class TestResultFilenameSchemes(unittest.TestCase):
    """Finding R3-004: result_filename stripped only http://, so https://
    endpoints kept scheme characters in the filename. Both schemes must be
    stripped."""

    def test_https_endpoint_slug_strips_scheme(self):
        name = load_bench.result_filename(
            profile="low", endpoint="https://api.example.com:8443")
        self.assertNotIn("https", name)
        self.assertNotIn("http", name)
        self.assertIn("api.example.com_8443", name)

    def test_http_endpoint_slug_unchanged(self):
        # PRESERVE: the http shape keeps its existing slug.
        name = load_bench.result_filename(profile="mid",
                                          endpoint="http://127.0.0.1:8083")
        self.assertIn("mid", name)
        self.assertIn("127.0.0.1_8083", name)


class TestDeadlineOverrunBoundary(unittest.TestCase):
    """Findings R3-005/R3-002: the overrun boundary must be pinned — a
    request completing just before the deadline stays in the aggregates; a
    request completing after is counted as deadline_overrun and excluded
    from status_counts/latency_ms."""

    @classmethod
    def setUpClass(cls):
        cls.server = ThreadingHTTPServer(("127.0.0.1", 0), _StubHandler)
        cls.thread = threading.Thread(target=cls.server.serve_forever,
                                      daemon=True)
        cls.thread.start()
        cls.url = "http://127.0.0.1:%d/v1/chat/completions" % cls.server.server_port

    @classmethod
    def tearDownClass(cls):
        _StubHandler.delay_s = 0.01
        cls.server.shutdown()
        cls.server.server_close()

    def test_request_completing_just_before_deadline_stays_in_aggregates(self):
        # Stub answers in ~10 ms; deadline 0.5 s away: the request completes
        # well before the deadline and must be booked as a measurement.
        payload = [load_bench.build_payload("stub", load_bench.PROMPTS[0], 16)]
        res = load_bench.run_level(self.url, payload, {}, 1, 1,
                                   deadline=time.monotonic() + 0.5)
        self.assertEqual(res["completed"], 1)
        self.assertEqual(res["deadline_overrun"], 0)
        self.assertEqual(res["status_counts"], {"200": 1})
        self.assertIsNotNone(res["latency_ms"])
        self.assertIn("p50", res["latency_ms"])

    def test_request_completing_after_deadline_is_overrun_not_measurement(self):
        # Stub answers in ~300 ms; deadline 100 ms away: the in-flight
        # request crosses the deadline. It must be counted as
        # deadline_overrun and excluded from status_counts and latency_ms.
        _StubHandler.delay_s = 0.3
        try:
            payload = [load_bench.build_payload("stub", load_bench.PROMPTS[0], 16)]
            res = load_bench.run_level(self.url, payload, {}, 1, 1,
                                       deadline=time.monotonic() + 0.1,
                                       timeout=30.0)
            self.assertEqual(res["completed"], 0)
            self.assertEqual(res["deadline_overrun"], 1)
            self.assertEqual(res["status_counts"], {})
            self.assertIsNone(res["latency_ms"])
            self.assertEqual(res["transport_errors"], 0)
        finally:
            _StubHandler.delay_s = 0.01


class TestHostFactsSampledOnce(unittest.TestCase):
    """Advisory L9 item 1: host facts describe the host state of the run;
    they must be sampled once at run start, not once per profile/level."""

    def test_stub_run_samples_host_facts_once(self):
        out_dir = tempfile.mkdtemp(prefix="bench_hostfacts_once_")
        self.addCleanup(shutil.rmtree, out_dir, True)
        real = load_bench.collect_host_facts
        calls = {"n": 0}

        def counting():
            calls["n"] += 1
            return real()

        with mock.patch.object(load_bench, "collect_host_facts",
                               side_effect=counting):
            with contextlib.redirect_stdout(io.StringIO()):
                rc = load_bench.main(["--stub", "--profile", "all",
                                      "--model", "stub-model",
                                      "--out-dir", out_dir])
        self.assertEqual(rc, 0)
        # --profile all runs three profiles; host facts are still sampled
        # exactly once for the whole run.
        self.assertEqual(calls["n"], 1)


class TestCapRefusalStatesHowToChange(unittest.TestCase):
    """Advisory L9 item 2: the hard cap stays (no CLI override by design —
    an override would silently reintroduce the unbounded executor queue the
    cap exists to prevent), but the refusal must state the cap value and
    exactly how to change it."""

    BASE = ["--endpoint", "http://127.0.0.1:8082", "--model", "m"]

    def test_refusal_names_cap_and_change_path(self):
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            with self.assertRaises(SystemExit) as cm:
                load_bench.parse_args(self.BASE + [
                    "--requests-per-level",
                    str(load_bench.MAX_REQUESTS_PER_LEVEL + 1)])
        self.assertEqual(cm.exception.code, 2)
        out = stderr.getvalue()
        self.assertIn(str(load_bench.MAX_REQUESTS_PER_LEVEL), out)
        # "How to change it": the refusal names the constant to edit.
        self.assertIn("MAX_REQUESTS_PER_LEVEL", out)


class TestNonOSErrorWriteFailureClassified(unittest.TestCase):
    """Advisory L9 item 4: the write callers caught only OSError, so a
    non-OSError (e.g. a serialization TypeError) escaped as a traceback.
    It must be caught, classified in the message with its exception type,
    and exit 2 — reported, never silently swallowed. KeyboardInterrupt and
    SystemExit are never caught (they are not write failures)."""

    def _argv(self, out_dir):
        return ["--stub", "--profile", "low", "--model", "stub-model",
                "--out-dir", out_dir]

    def test_non_oserror_from_replace_exits_two_with_classification(self):
        tmp = tempfile.mkdtemp(prefix="bench_nonos_replace_")
        self.addCleanup(shutil.rmtree, tmp, True)

        def boom(src, dst):
            raise TypeError("document is not serializable")

        stderr = io.StringIO()
        with mock.patch.object(load_bench.os, "replace", side_effect=boom):
            with contextlib.redirect_stderr(stderr):
                rc = load_bench.main(self._argv(tmp))
        self.assertEqual(rc, 2)
        out = stderr.getvalue()
        self.assertIn("TypeError", out)
        self.assertIn("not serializable", out)

    def test_non_oserror_on_not_measured_write_exits_two(self):
        out_dir = tempfile.mkdtemp(prefix="bench_nonos_notmeasured_")
        self.addCleanup(shutil.rmtree, out_dir, True)
        health = {"healthz_status": 503, "healthz_error": "HTTP 503: down"}
        argv = ["--endpoint", "http://127.0.0.1:9", "--profile", "low",
                "--model", "stub-model", "--out-dir", out_dir]
        stderr = io.StringIO()
        with mock.patch.object(load_bench, "probe_health",
                               return_value=dict(health)):
            with mock.patch.object(load_bench.json, "dump",
                                   side_effect=TypeError("not serializable")):
                with contextlib.redirect_stderr(stderr):
                    rc = load_bench.main(argv)
        self.assertEqual(rc, 2)
        self.assertIn("TypeError", stderr.getvalue())

    def test_keyboard_interrupt_still_propagates(self):
        # The broadened handler must not swallow control-flow exceptions.
        tmp = tempfile.mkdtemp(prefix="bench_nonos_ki_")
        self.addCleanup(shutil.rmtree, tmp, True)

        def boom(src, dst):
            raise KeyboardInterrupt()

        with mock.patch.object(load_bench.os, "replace", side_effect=boom):
            with self.assertRaises(KeyboardInterrupt):
                load_bench.main(self._argv(tmp))


class TestHealthCloseGuard(unittest.TestCase):
    """Advisory L9 item 5: the unguarded `finally: e.close()` in
    probe_health let a close() failure mask the original read error and
    escape the function entirely. The close must be guarded: the health
    dict is still returned with the degraded detail."""

    def test_close_failure_does_not_mask_read_failure(self):
        class _BadFP:
            def read(self, n=-1):
                raise OSError("read failed")

            def close(self):
                raise RuntimeError("close failed")

        err = urllib.error.HTTPError(
            "http://127.0.0.1/healthz", 503, "Service Unavailable", {},
            _BadFP())
        with mock.patch.object(load_bench.urllib.request, "urlopen",
                               side_effect=err):
            health = load_bench.probe_health("http://127.0.0.1")
        self.assertEqual(health["healthz_status"], 503)
        self.assertIn("503", health["healthz_error"])


class TestSummarizeLevelsGuard(unittest.TestCase):
    """Advisory L9 item 6: summarize_levels indexed lv[...] unguarded; a
    level missing an aggregate key raised a bare KeyError. It must raise an
    explicit, named error instead — honest: no fabricated zeros."""

    def test_missing_key_raises_named_error(self):
        with self.assertRaises(ValueError) as cm:
            load_bench.summarize_levels([{"completed": 1}])
        self.assertIn("attempted", str(cm.exception))

    def test_full_levels_still_sum(self):
        # PRESERVE: fully-shaped levels still aggregate exactly.
        t = load_bench.summarize_levels([
            {"completed": 1, "attempted": 2, "deadline_skipped": 0,
             "deadline_overrun": 0, "transport_errors": 0}])
        self.assertEqual(t["completed"], 1)
        self.assertEqual(t["attempted"], 2)


class TestAtomicWriteFsync(unittest.TestCase):
    """Advisory L9 item 7: the atomic write must fsync the temp file before
    the rename and fsync the directory after it, so a written results
    document survives a host crash."""

    def test_fsync_called_for_file_and_directory(self):
        tmp = tempfile.mkdtemp(prefix="bench_fsync_")
        self.addCleanup(shutil.rmtree, tmp, True)
        path = os.path.join(tmp, "results.json")
        calls = []
        real_fsync = os.fsync

        def spy(fd):
            calls.append(fd)
            return real_fsync(fd)

        with mock.patch.object(load_bench.os, "fsync", side_effect=spy):
            load_bench.write_results_atomic(path, {"a": 1})
        self.assertGreaterEqual(len(calls), 2)  # temp file fd + directory fd
        with open(path) as f:
            self.assertEqual(json.load(f), {"a": 1})

    def test_directory_fsync_failure_after_rename_is_durability_warning(self):
        # Advisory follow-up (lineage review-65b758aad361eec6): after
        # os.replace succeeds the file is on disk. A directory-fsync
        # failure (e.g. EINVAL on a filesystem without directory fsync)
        # must not be reported as a write failure: the helper warns on
        # stderr and returns normally, leaving the written file in place.
        tmp = tempfile.mkdtemp(prefix="bench_dirsync_")
        self.addCleanup(shutil.rmtree, tmp, True)
        path = os.path.join(tmp, "results.json")
        real_fsync = os.fsync
        state = {"calls": 0}

        def flaky_fsync(fd):
            state["calls"] += 1
            if state["calls"] == 1:
                return real_fsync(fd)  # temp-file fsync succeeds
            raise OSError(errno.EINVAL, "Invalid argument")  # directory fsync

        err = io.StringIO()
        with mock.patch.object(load_bench.os, "fsync",
                               side_effect=flaky_fsync), \
                contextlib.redirect_stderr(err):
            load_bench.write_results_atomic(path, {"a": 1})  # must not raise
        with open(path) as f:
            self.assertEqual(json.load(f), {"a": 1})
        self.assertEqual(state["calls"], 2)
        self.assertIn("WARNING", err.getvalue())
        self.assertIn("fsync", err.getvalue())
        self.assertEqual(load_bench._pending_tmp_files, set())
        self.assertEqual(os.listdir(tmp), ["results.json"])

    def test_real_write_failure_still_raises_and_cleans_temp(self):
        # PRESERVE: a genuine write failure (before the rename) must still
        # raise so the caller reports "cannot write results file" and the
        # exit-code contract is unchanged; the temp file is unlinked and
        # the target is never created.
        tmp = tempfile.mkdtemp(prefix="bench_wrfail_")
        self.addCleanup(shutil.rmtree, tmp, True)
        path = os.path.join(tmp, "results.json")

        def failing_replace(src, dst):
            raise OSError(errno.ENOSPC, "No space left on device")

        err = io.StringIO()
        with mock.patch.object(load_bench.os, "replace",
                               side_effect=failing_replace), \
                contextlib.redirect_stderr(err):
            with self.assertRaises(OSError):
                load_bench.write_results_atomic(path, {"a": 1})
        self.assertEqual(err.getvalue(), "")  # no durability warning
        self.assertFalse(os.path.exists(path))
        self.assertEqual(load_bench._pending_tmp_files, set())
        self.assertEqual(os.listdir(tmp), [])


class TestTempFileCleanup(unittest.TestCase):
    """Advisory L9 item 8: temp files must not leak on normal/exception
    paths; an exit sweep covers paths that skip the local cleanup. The
    residual window (SIGKILL / default SIGTERM / power loss, which never
    run atexit handlers) is documented in the code and bench/README.md."""

    def test_sweep_removes_registered_temp_files(self):
        tmp = tempfile.mkdtemp(prefix="bench_sweep_")
        self.addCleanup(shutil.rmtree, tmp, True)
        fake = os.path.join(tmp, ".load_bench_tmp_deadbeef.json")
        with open(fake, "w") as f:
            f.write("x")
        load_bench._register_tmp_file(fake)
        self.assertIn(fake, load_bench._pending_tmp_files)
        load_bench._sweep_tmp_files()
        self.assertFalse(os.path.exists(fake))
        self.assertNotIn(fake, load_bench._pending_tmp_files)

    def test_write_registers_and_deregisters(self):
        tmp = tempfile.mkdtemp(prefix="bench_reg_")
        self.addCleanup(shutil.rmtree, tmp, True)
        path = os.path.join(tmp, "results.json")
        seen = {}
        real_replace = os.replace

        def spy_replace(src, dst):
            seen["registered_during_write"] = (
                src in load_bench._pending_tmp_files)
            return real_replace(src, dst)

        with mock.patch.object(load_bench.os, "replace",
                               side_effect=spy_replace):
            load_bench.write_results_atomic(path, {"a": 1})
        self.assertTrue(seen["registered_during_write"])
        self.assertEqual(load_bench._pending_tmp_files, set())


class TestRateMetricsSplit(unittest.TestCase):
    """External review 0.2.0 S3: the old `throughput_rps` counted every
    answered HTTP response including 429/5xx, so the name overstated
    useful work. The level aggregate must split the rate into
    `response_rps` (all answered responses) and `successful_rps` (2xx
    only); `completed` stays the total-response count; the ambiguous
    `throughput_rps` name must be gone from the aggregate and the table."""

    @classmethod
    def setUpClass(cls):
        cls.server = ThreadingHTTPServer(("127.0.0.1", 0), _StubHandler)
        cls.thread = threading.Thread(target=cls.server.serve_forever,
                                      daemon=True)
        cls.thread.start()
        cls.url = "http://127.0.0.1:%d/v1/chat/completions" % cls.server.server_port

    @classmethod
    def tearDownClass(cls):
        _StubHandler.delay_s = 0.01
        cls.server.shutdown()
        cls.server.server_close()

    def _run_mixed(self):
        # Deterministic mixed-status level: 2x 200, 1x 429, 1x 500.
        scripted = [
            {"status": 200, "latency_ms": 10.0, "retry_after": None},
            {"status": 429, "latency_ms": 12.0, "retry_after": "1"},
            {"status": 500, "latency_ms": 11.0, "retry_after": None},
            {"status": 200, "latency_ms": 9.0, "retry_after": None},
        ]
        with mock.patch.object(load_bench, "one_request",
                               side_effect=[dict(r) for r in scripted]):
            return load_bench.run_level(
                "http://stub.invalid/v1/chat/completions",
                [load_bench.build_payload("m", "p", 8)], {}, 1, 4,
                deadline=time.monotonic() + 30)

    def test_mixed_statuses_split_response_and_successful_rps(self):
        res = self._run_mixed()
        # completed stays the total-response count (preserved semantics).
        self.assertEqual(res["completed"], 4)
        self.assertEqual(res["status_counts"],
                         {"200": 2, "429": 1, "500": 1})
        self.assertNotIn("throughput_rps", res)
        self.assertIn("response_rps", res)
        self.assertIn("successful_rps", res)
        self.assertGreater(res["response_rps"], 0.0)
        # 2 of 4 answered responses are 2xx: the successful rate is half
        # the response rate (relative tolerance: wall_s is rounded in the
        # aggregate, so an exact recomputation can drift).
        self.assertAlmostEqual(res["successful_rps"],
                               res["response_rps"] / 2.0,
                               delta=max(0.02, res["response_rps"] * 0.01))

    def test_all_2xx_successful_rps_equals_response_rps(self):
        # Real stub, clean run: every answered response is 2xx, so the
        # two rates coincide and both stay positive.
        payload = [load_bench.build_payload("stub", load_bench.PROMPTS[0], 16)]
        res = load_bench.run_level(self.url, payload, {}, 1, 3,
                                   deadline=time.monotonic() + 30)
        self.assertEqual(res["status_counts"], {"200": 3})
        self.assertEqual(res["completed"], 3)
        self.assertGreater(res["response_rps"], 0.0)
        self.assertEqual(res["successful_rps"], res["response_rps"])

    def test_render_table_shows_both_rate_columns(self):
        level = {"concurrency": 1, "wall_s": 1.0, "attempted": 2,
                 "completed": 2, "deadline_skipped": 0,
                 "deadline_overrun": 0, "transport_errors": 0,
                 "status_counts": {"200": 1, "429": 1},
                 "latency_ms": None,
                 "response_rps": 2.0, "successful_rps": 1.0,
                 "retry_after_seen": [], "error_samples": []}
        out = load_bench.render_table(
            {"profile": "low", "endpoint": "http://x", "model": "m",
             "levels": [level]})
        self.assertIn("response_rps", out)
        self.assertIn("successful_rps", out)
        self.assertNotIn("throughput_rps", out)


class TestSoakArgValidation(unittest.TestCase):
    """S4 soak mode CLI contract: --soak / --soak-minutes bounds, the
    --profile incompatibility, and exit 2 on every refusal."""

    BASE = ["--endpoint", "http://127.0.0.1:8082", "--model", "m"]

    def _refused(self, argv):
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            with self.assertRaises(SystemExit) as cm:
                load_bench.parse_args(argv)
        self.assertEqual(cm.exception.code, 2)
        return stderr.getvalue()

    def test_soak_without_minutes_refused(self):
        out = self._refused(self.BASE + ["--soak"])
        self.assertIn("--soak-minutes", out)

    def test_soak_minutes_without_soak_refused(self):
        out = self._refused(self.BASE + ["--soak-minutes", "5"])
        self.assertIn("--soak", out)

    def test_soak_minutes_above_cap_refused(self):
        out = self._refused(self.BASE + ["--soak", "--soak-minutes", "721"])
        self.assertIn("720", out)

    def test_soak_minutes_below_one_refused(self):
        out = self._refused(self.BASE + ["--soak", "--soak-minutes", "0"])
        self.assertIn("--soak-minutes", out)

    def test_soak_and_profile_are_incompatible(self):
        out = self._refused(self.BASE + ["--soak", "--soak-minutes", "5",
                                         "--profile", "low"])
        self.assertIn("--profile", out)

    def test_soak_minutes_at_cap_accepted(self):
        args = load_bench.parse_args(self.BASE + ["--soak",
                                                  "--soak-minutes", "720"])
        self.assertTrue(args.soak)
        self.assertEqual(args.soak_minutes, 720)

    def test_soak_minutes_one_accepted(self):
        args = load_bench.parse_args(self.BASE + ["--soak",
                                                  "--soak-minutes", "1"])
        self.assertEqual(args.soak_minutes, 1)

    def test_soak_cap_constant_is_720(self):
        self.assertEqual(load_bench.SOAK_MAX_MINUTES, 720)

    def test_soak_with_explicit_requests_per_level_refused(self):
        # R4-soak-requests-per-level-ignored: an explicit
        # --requests-per-level with --soak is a hard conflict (exit 2),
        # consistent with the --profile conflict.
        out = self._refused(self.BASE + ["--soak", "--soak-minutes", "5",
                                         "--requests-per-level", "5"])
        self.assertIn("--requests-per-level", out)

    def test_soak_without_requests_per_level_uses_default(self):
        # PRESERVE: the no-flag path still works and lands on the default.
        args = load_bench.parse_args(self.BASE + ["--soak",
                                                  "--soak-minutes", "5"])
        self.assertEqual(args.requests_per_level,
                         load_bench.DEFAULT_REQUESTS_PER_LEVEL)


class TestSoakTrendHeuristic(unittest.TestCase):
    """S4 degradation trend: the documented heuristic over synthetic
    windows — last-window p95 > 2x first-window p95, or error rate rising
    across windows; a single window never flags a trend."""

    def _win(self, p95, error_rate):
        return {"latency_ms": {"p50": p95 / 2.0, "p95": p95, "p99": p95},
                "error_rate": error_rate}

    def test_single_window_never_flags_trend(self):
        trend, reasons = load_bench.compute_degradation_trend(
            [self._win(100.0, 0.0)])
        self.assertFalse(trend)
        self.assertTrue(reasons)  # explains why: not enough windows

    def test_empty_windows_never_flag_trend(self):
        trend, reasons = load_bench.compute_degradation_trend([])
        self.assertFalse(trend)
        self.assertTrue(reasons)

    def test_stable_windows_do_not_flag_trend(self):
        trend, reasons = load_bench.compute_degradation_trend(
            [self._win(100.0, 0.0), self._win(110.0, 0.0),
             self._win(95.0, 0.0)])
        self.assertFalse(trend)

    def test_p95_doubling_flags_trend(self):
        trend, reasons = load_bench.compute_degradation_trend(
            [self._win(100.0, 0.0), self._win(210.0, 0.0)])
        self.assertTrue(trend)
        self.assertTrue(any("p95" in r for r in reasons))

    def test_p95_exactly_2x_does_not_flag(self):
        # The rule is strict: last > 2x first, not >=.
        trend, reasons = load_bench.compute_degradation_trend(
            [self._win(100.0, 0.0), self._win(200.0, 0.0)])
        self.assertFalse(trend)

    def test_rising_error_rate_flags_trend(self):
        trend, reasons = load_bench.compute_degradation_trend(
            [self._win(100.0, 0.0), self._win(101.0, 0.25)])
        self.assertTrue(trend)
        self.assertTrue(any("error rate" in r for r in reasons))

    def test_missing_latency_does_not_crash(self):
        windows = [{"latency_ms": None, "error_rate": 0.0},
                   {"latency_ms": None, "error_rate": 0.0}]
        trend, reasons = load_bench.compute_degradation_trend(windows)
        self.assertFalse(trend)

    def test_zero_first_p95_can_flag_latency_trend(self):
        # R3-soak-trend-p95-zero: a first window with p95 == 0.0 must not
        # be skipped by truthiness; the documented rule (last p95 > 2x
        # first p95) still evaluates: 10.0 > 2*0.0 flags the latency rule.
        trend, reasons = load_bench.compute_degradation_trend(
            [self._win(0.0, 0.0), self._win(10.0, 0.0)])
        self.assertTrue(trend)
        self.assertTrue(any("p95" in r for r in reasons))

    def test_both_p95_zero_do_not_flag(self):
        # PRESERVE boundary: 0.0 > 2*0.0 is false, so equal zero p95s stay
        # unflagged even with the explicit None checks.
        trend, reasons = load_bench.compute_degradation_trend(
            [self._win(0.0, 0.0), self._win(0.0, 0.0)])
        self.assertFalse(trend)

    def test_missing_error_rate_skips_rule_not_flags(self):
        # R4-soak-error-rate-or-zero: a missing/None error_rate is not a
        # genuine 0.0; the error-rate rule must be skipped with a note,
        # never flagged on missing data.
        windows = [
            {"latency_ms": {"p50": 1.0, "p95": 2.0, "p99": 3.0},
             "error_rate": None},
            {"latency_ms": {"p50": 1.0, "p95": 2.0, "p99": 3.0},
             "error_rate": 0.5},
        ]
        trend, reasons = load_bench.compute_degradation_trend(windows)
        self.assertFalse(trend)
        self.assertTrue(any("missing" in r for r in reasons))

    def test_zero_to_rising_error_rate_still_flags(self):
        # PRESERVE: a genuine 0.0 -> 0.5 rise still flags the rule.
        trend, reasons = load_bench.compute_degradation_trend(
            [self._win(100.0, 0.0), self._win(100.0, 0.5)])
        self.assertTrue(trend)
        self.assertTrue(any("error rate" in r for r in reasons))


class TestSoakAgainstStub(unittest.TestCase):
    """S4 end-to-end soak mode against the in-process stub: window
    aggregates in the results document, trend flag, exit statuses, and
    provenance. Test-only speed comes from monkeypatching the module's
    duration/window constants; production bounds stay intact."""

    def _run_soak(self, out_dir, extra_argv=None):
        argv = ["--stub", "--soak", "--soak-minutes", "1",
                "--model", "stub-model", "--out-dir", out_dir]
        argv += (extra_argv or [])
        stdout = io.StringIO()
        stderr = io.StringIO()
        with mock.patch.object(load_bench, "SOAK_SECONDS_PER_MINUTE", 0.3), \
                mock.patch.object(load_bench, "SOAK_WINDOW_SECONDS", 0.05):
            with contextlib.redirect_stdout(stdout):
                with contextlib.redirect_stderr(stderr):
                    rc = load_bench.main(argv)
        return rc, stdout.getvalue(), stderr.getvalue()

    def _one_doc(self, out_dir):
        files = [f for f in os.listdir(out_dir) if f.endswith(".json")]
        self.assertEqual(len(files), 1)
        with open(os.path.join(out_dir, files[0])) as f:
            return json.load(f)

    def test_soak_stub_run_produces_windows_and_exits_zero(self):
        out_dir = tempfile.mkdtemp(prefix="bench_soak_ok_")
        self.addCleanup(shutil.rmtree, out_dir, True)
        rc, stdout, stderr = self._run_soak(out_dir)
        self.assertEqual(rc, 0, stderr)
        doc = self._one_doc(out_dir)
        self.assertTrue(doc["measured"])
        self.assertEqual(doc["provenance"], "stub-self-test")
        self.assertEqual(doc["profile"], "soak")
        soak = doc["soak"]
        self.assertEqual(soak["minutes"], 1)
        self.assertEqual(soak["concurrency"], load_bench.SOAK_CONCURRENCY)
        self.assertGreaterEqual(len(doc["levels"]), 2)  # >1 window
        # Window indices are sequential from 0.
        self.assertEqual([w["window"] for w in doc["levels"]],
                         list(range(len(doc["levels"]))))
        total = 0
        for w in doc["levels"]:
            self.assertGreaterEqual(w["completed"], 1)
            self.assertIn("p50", w["latency_ms"])
            self.assertIn("p95", w["latency_ms"])
            self.assertIn("error_rate", w)
            self.assertEqual(w["status_counts"], {"200": w["completed"]})
            total += w["completed"]
        # Totals are derived from the written windows.
        self.assertEqual(doc["totals"]["completed"], total)
        self.assertEqual(doc["totals"]["levels"], len(doc["levels"]))
        # Clean stub: no degradation.
        self.assertFalse(soak["degradation_trend"])
        # Soak documents record requests_per_level as None (the knob does
        # not apply to soak; an explicit value is a parse-time conflict).
        self.assertIsNone(doc["requests_per_level"])
        # The auth record never carries a credential value.
        self.assertNotIn("value", json.dumps(doc["auth"]))
        self.assertIn("results:", stdout)

    def test_write_failure_still_finalises_trend_from_shipped_levels(self):
        # R3-soak-trend-recomputed-not-finalised: when a window's write
        # fails, the finalisation pass must recompute the trend from the
        # levels actually in the document and best-effort write once more,
        # so the persisted verdict matches the shipped levels.
        #
        # The window runner is replaced with a deterministic synthetic
        # window: the real runner's window count is wall-clock dependent
        # (CI 51780925130, Ubuntu Python 3.12: a slow runner fit only 2
        # windows in the 0.3 s budget, so the third patched write call
        # hit the best-effort finalisation write — whose failure never
        # sets the exit status — and the run exited 0 instead of 2).
        # The synthetic window keeps the loop, the third incremental
        # write failure, the finalisation recompute and the exit-status
        # decision deterministic; real window execution against the stub
        # stays covered by TestSoakRunWindow. A fake monotonic clock
        # swapped into load_bench's module-level `time` name makes the
        # window budget purely logical, so no host stall — even 300 ms —
        # can shrink the budget or skip the third incremental write.
        out_dir = tempfile.mkdtemp(prefix="bench_soak_final_")
        self.addCleanup(shutil.rmtree, out_dir, True)
        real_write = load_bench.write_results_atomic
        calls = {"n": 0}
        windows = {"n": 0}

        class _ClockShim:
            """load_bench-local time shim: a fake monotonic clock for the
            soak loop's window budget; every other attribute (strftime,
            gmtime, perf_counter, sleep) delegates to the real time
            module, and the stub server keeps the real clock."""

            def __init__(self):
                self.t = 1000.0

            def monotonic(self):
                return self.t

            def __getattr__(self, name):
                return getattr(time, name)

        clock = _ClockShim()

        def synthetic_window(*args, **kwargs):
            # Level-shaped aggregate with a deterministic rising error
            # rate and p95 (0 -> 2 -> 4 non-2xx answers of 10), so the
            # finalisation recompute is non-vacuous: the persisted trend
            # flag must flip from the document's initial False.
            i = windows["n"]
            windows["n"] += 1
            completed = 10
            errors = 2 * i
            ok = completed - errors
            wall_s = 0.05
            # Advance the fake clock by one window so the loop budget is
            # consumed logically, never by wall-clock time.
            clock.t += load_bench.SOAK_WINDOW_SECONDS
            return {
                "window": None,  # stamped by the caller
                "concurrency": load_bench.SOAK_CONCURRENCY,
                "wall_s": wall_s,
                "attempted": completed,
                "completed": completed,
                "deadline_skipped": 0,
                "deadline_overrun": 0,
                "transport_errors": 0,
                "status_counts": ({"200": ok, "500": errors} if errors
                                  else {"200": ok}),
                "latency_ms": {"p50": float(i + 1), "p95": 10.0 * (i + 1),
                               "p99": 12.0 * (i + 1)},
                "response_rps": round(completed / wall_s, 2),
                "successful_rps": round(ok / wall_s, 2),
                "error_rate": round(errors / completed, 4),
                "retry_after_seen": [],
                "error_samples": [],
            }

        def flaky_write(path, doc):
            calls["n"] += 1
            if calls["n"] == 3:  # the third window's incremental write fails
                raise OSError(28, "No space left on device")
            return real_write(path, doc)

        stderr = io.StringIO()
        with mock.patch.object(load_bench, "SOAK_SECONDS_PER_MINUTE", 0.3), \
                mock.patch.object(load_bench, "SOAK_WINDOW_SECONDS", 0.05), \
                mock.patch.object(load_bench, "run_soak_window",
                                  side_effect=synthetic_window), \
                mock.patch.object(load_bench, "time", clock), \
                mock.patch.object(load_bench, "write_results_atomic",
                                  side_effect=flaky_write):
            with contextlib.redirect_stdout(io.StringIO()):
                with contextlib.redirect_stderr(stderr):
                    rc = load_bench.main(
                        ["--stub", "--soak", "--soak-minutes", "1",
                         "--model", "stub-model", "--out-dir", out_dir])
        self.assertEqual(rc, 2)
        self.assertIn("No space left", stderr.getvalue())
        files = [f for f in os.listdir(out_dir) if f.endswith(".json")]
        self.assertEqual(len(files), 1)
        with open(os.path.join(out_dir, files[0])) as f:
            doc = json.load(f)
        # The finalisation write persisted every booked window, including
        # the one whose incremental write failed.
        self.assertEqual(len(doc["levels"]), 3)
        trend, reasons = load_bench.compute_degradation_trend(doc["levels"])
        self.assertEqual(doc["soak"]["degradation_trend"], trend)
        self.assertEqual(doc["soak"]["trend_reasons"], reasons)
        # The synthetic windows carry a deterministic rising trend
        # (error_rate 0.0 -> 0.4, p95 10 -> 30 ms), so the finalised
        # verdict must be flagged True — a stale or unrecomputed verdict
        # (the document's initial False) fails here.
        self.assertTrue(doc["soak"]["degradation_trend"])

    def test_soak_all_requests_failed_exits_four(self):
        out_dir = tempfile.mkdtemp(prefix="bench_soak_fail_")
        self.addCleanup(shutil.rmtree, out_dir, True)
        failed = {"status": None, "latency_ms": 1.0, "retry_after": None,
                  "error": "ConnectionRefusedError: stub"}
        stderr = io.StringIO()
        with mock.patch.object(load_bench, "one_request",
                               return_value=dict(failed)):
            with mock.patch.object(load_bench, "SOAK_SECONDS_PER_MINUTE",
                                   0.2), \
                    mock.patch.object(load_bench, "SOAK_WINDOW_SECONDS", 0.05):
                with contextlib.redirect_stdout(io.StringIO()):
                    with contextlib.redirect_stderr(stderr):
                        rc = load_bench.main(
                            ["--stub", "--soak", "--soak-minutes", "1",
                             "--model", "stub-model", "--out-dir", out_dir])
        self.assertEqual(rc, 4)
        self.assertIn("ALL REQUESTS FAILED", stderr.getvalue())

    def test_soak_write_failure_exits_two(self):
        out_dir = tempfile.mkdtemp(prefix="bench_soak_write_")
        self.addCleanup(shutil.rmtree, out_dir, True)
        real_open = builtins.open

        def failing_open(path, mode="r", *a, **k):
            if "w" in mode:
                raise OSError(28, "No space left on device")
            return real_open(path, mode, *a, **k)

        stderr = io.StringIO()
        with mock.patch.object(load_bench, "SOAK_SECONDS_PER_MINUTE", 0.2), \
                mock.patch.object(load_bench, "SOAK_WINDOW_SECONDS", 0.05):
            with mock.patch.object(builtins, "open", side_effect=failing_open):
                with contextlib.redirect_stdout(io.StringIO()):
                    with contextlib.redirect_stderr(stderr):
                        rc = load_bench.main(
                            ["--stub", "--soak", "--soak-minutes", "1",
                             "--model", "stub-model", "--out-dir", out_dir])
        self.assertEqual(rc, 2)
        self.assertIn("No space left", stderr.getvalue())


class TestSoakRunWindow(unittest.TestCase):
    """S4 unit-level: run_soak_window aggregates a bounded continuous
    window against the in-process stub."""

    @classmethod
    def setUpClass(cls):
        cls.server = ThreadingHTTPServer(("127.0.0.1", 0), _StubHandler)
        cls.thread = threading.Thread(target=cls.server.serve_forever,
                                      daemon=True)
        cls.thread.start()
        cls.url = "http://127.0.0.1:%d/v1/chat/completions" % cls.server.server_port

    @classmethod
    def tearDownClass(cls):
        _StubHandler.delay_s = 0.01
        cls.server.shutdown()
        cls.server.server_close()

    def test_window_aggregates_continuous_load(self):
        payload = [load_bench.build_payload("stub", load_bench.PROMPTS[0], 16)]
        res = load_bench.run_soak_window(
            self.url, payload, {}, 1, time.monotonic() + 0.3)
        self.assertGreaterEqual(res["completed"], 1)
        self.assertEqual(res["status_counts"], {"200": res["completed"]})
        self.assertEqual(res["error_rate"], 0.0)
        self.assertIn("p50", res["latency_ms"])
        self.assertIn("p95", res["latency_ms"])
        self.assertGreater(res["response_rps"], 0.0)
        self.assertLessEqual(res["deadline_overrun"], res["attempted"])

    def test_window_past_deadline_completes_nothing(self):
        payload = [load_bench.build_payload("stub", load_bench.PROMPTS[0], 16)]
        res = load_bench.run_soak_window(
            self.url, payload, {}, 1, time.monotonic() - 1)
        self.assertEqual(res["completed"], 0)
        self.assertEqual(res["attempted"], 0)
        self.assertEqual(res["error_rate"], 0.0)
        self.assertIsNone(res["latency_ms"])

    def test_window_exercises_skipped_path_when_deadline_passes_mid_window(self):
        # R3-soak-window-past-deadline-untested: with a slow stub (300 ms)
        # and a 100 ms window at concurrency 1, the first request is in
        # flight when the deadline passes (deadline_overrun) and the queued
        # second request starts only after it: remaining <= 0, so it is
        # counted as deadline_skipped and never sent.
        _StubHandler.delay_s = 0.3
        try:
            payload = [load_bench.build_payload("stub", load_bench.PROMPTS[0], 16)]
            res = load_bench.run_soak_window(
                self.url, payload, {}, 1, time.monotonic() + 0.1)
            self.assertEqual(res["completed"], 0)
            self.assertGreaterEqual(res["deadline_overrun"], 1)
            self.assertGreaterEqual(res["deadline_skipped"], 1)
        finally:
            _StubHandler.delay_s = 0.01

    def test_error_rate_uses_known_outcomes_only(self):
        # R3-soak-error-rate-denominator / R4-soak-overrun-error-rate-blind-spot:
        # 1 transport error (a known outcome, an error) + 1 overrun (its
        # outcome is discarded). error_rate is over known outcomes only:
        # 1/1 = 1.0, not 1/2 = 0.5. attempted stays the total budget
        # including overruns.
        calls = {"n": 0}

        def fake_one_request(url, payload, headers, timeout):
            calls["n"] += 1
            if calls["n"] == 1:
                return {"status": None, "latency_ms": 1.0,
                        "retry_after": None,
                        "error": "ConnectionRefusedError: stub"}
            time.sleep(0.15)  # completes after the deadline -> overrun
            return {"status": 200, "latency_ms": 150.0, "retry_after": None}

        with mock.patch.object(load_bench, "one_request",
                               side_effect=fake_one_request):
            res = load_bench.run_soak_window(
                "http://stub.invalid/v1/chat/completions",
                [load_bench.build_payload("m", "p", 8)], {}, 1,
                time.monotonic() + 0.1)
        self.assertEqual(res["completed"], 0)
        self.assertEqual(res["transport_errors"], 1)
        self.assertEqual(res["deadline_overrun"], 1)
        self.assertEqual(res["attempted"], 2)
        self.assertEqual(res["error_rate"], 1.0)

    def test_overrun_window_records_fields(self):
        # The task's worked example: 1 success + 1 overrun -> error_rate
        # 0.0 over the single known outcome, attempted 2 (budget incl.
        # overruns), deadline_overrun 1.
        calls = {"n": 0}

        def fake_one_request(url, payload, headers, timeout):
            calls["n"] += 1
            if calls["n"] == 1:
                time.sleep(0.05)  # completes before the deadline
                return {"status": 200, "latency_ms": 50.0, "retry_after": None}
            time.sleep(0.15)  # completes after the deadline -> overrun
            return {"status": 200, "latency_ms": 150.0, "retry_after": None}

        with mock.patch.object(load_bench, "one_request",
                               side_effect=fake_one_request):
            res = load_bench.run_soak_window(
                "http://stub.invalid/v1/chat/completions",
                [load_bench.build_payload("m", "p", 8)], {}, 1,
                time.monotonic() + 0.1)
        self.assertEqual(res["completed"], 1)
        self.assertEqual(res["deadline_overrun"], 1)
        self.assertEqual(res["attempted"], 2)
        self.assertEqual(res["error_rate"], 0.0)


class TestSoakStopMechanism(unittest.TestCase):
    """R4-soak-no-signal-handling: the soak stop flag/handler helpers and
    the early-stop loop behaviour, tested without real signals (no
    timing-flaky signal tests)."""

    def setUp(self):
        load_bench._soak_stop_event.clear()
        self.addCleanup(load_bench._soak_stop_event.clear)

    def test_handler_sets_stop_flag(self):
        self.assertFalse(load_bench.soak_stop_requested())
        load_bench._soak_stop_handler(signal.SIGINT, None)
        self.assertTrue(load_bench.soak_stop_requested())
        load_bench._soak_stop_event.clear()
        self.assertFalse(load_bench.soak_stop_requested())

    def test_install_and_restore_roundtrip(self):
        previous = load_bench._install_soak_signal_handlers()
        self.assertIs(signal.getsignal(signal.SIGINT),
                      load_bench._soak_stop_handler)
        self.assertIs(signal.getsignal(signal.SIGTERM),
                      load_bench._soak_stop_handler)
        load_bench._restore_soak_signal_handlers(previous)
        self.assertIsNot(signal.getsignal(signal.SIGINT),
                         load_bench._soak_stop_handler)

    def _fake_window(self, completed):
        return {"window": None, "concurrency": 1, "wall_s": 0.05,
                "attempted": completed, "completed": completed,
                "deadline_skipped": 0, "deadline_overrun": 0,
                "transport_errors": 0,
                "status_counts": {"200": completed} if completed else {},
                "latency_ms": ({"p50": 1.0, "p95": 2.0, "p99": 3.0}
                               if completed else None),
                "response_rps": 20.0 if completed else 0.0,
                "successful_rps": 20.0 if completed else 0.0,
                "error_rate": 0.0, "retry_after_seen": [],
                "error_samples": []}

    def test_soak_stops_at_window_boundary_and_finalises(self):
        out_dir = tempfile.mkdtemp(prefix="bench_soak_stop_")
        self.addCleanup(shutil.rmtree, out_dir, True)

        def fake_window(*a, **k):
            # The stop arrives during the first window; the loop must not
            # start a second one (the 5 s patched duration would otherwise
            # run ~100 windows).
            load_bench._soak_stop_event.set()
            return self._fake_window(1)

        stderr = io.StringIO()
        with mock.patch.object(load_bench, "SOAK_SECONDS_PER_MINUTE", 5.0), \
                mock.patch.object(load_bench, "SOAK_WINDOW_SECONDS", 0.05), \
                mock.patch.object(load_bench, "run_soak_window",
                                  side_effect=fake_window):
            with contextlib.redirect_stdout(io.StringIO()):
                with contextlib.redirect_stderr(stderr):
                    rc = load_bench.main(
                        ["--stub", "--soak", "--soak-minutes", "1",
                         "--model", "stub-model", "--out-dir", out_dir])
        self.assertEqual(rc, 0)  # at least one window completed
        self.assertIn("stopped early", stderr.getvalue())
        files = [f for f in os.listdir(out_dir) if f.endswith(".json")]
        self.assertEqual(len(files), 1)
        with open(os.path.join(out_dir, files[0])) as f:
            doc = json.load(f)
        self.assertEqual(len(doc["levels"]), 1)  # no second window started
        trend, reasons = load_bench.compute_degradation_trend(doc["levels"])
        self.assertEqual(doc["soak"]["degradation_trend"], trend)
        self.assertEqual(doc["soak"]["trend_reasons"], reasons)

    def test_soak_stop_with_no_completed_requests_exits_four(self):
        out_dir = tempfile.mkdtemp(prefix="bench_soak_stop4_")
        self.addCleanup(shutil.rmtree, out_dir, True)

        def fake_window(*a, **k):
            load_bench._soak_stop_event.set()
            return self._fake_window(0)

        stderr = io.StringIO()
        with mock.patch.object(load_bench, "SOAK_SECONDS_PER_MINUTE", 5.0), \
                mock.patch.object(load_bench, "SOAK_WINDOW_SECONDS", 0.05), \
                mock.patch.object(load_bench, "run_soak_window",
                                  side_effect=fake_window):
            with contextlib.redirect_stdout(io.StringIO()):
                with contextlib.redirect_stderr(stderr):
                    rc = load_bench.main(
                        ["--stub", "--soak", "--soak-minutes", "1",
                         "--model", "stub-model", "--out-dir", out_dir])
        self.assertEqual(rc, 4)
        self.assertIn("stopped early", stderr.getvalue())
        self.assertIn("ALL REQUESTS FAILED", stderr.getvalue())

    def test_soak_branch_installs_and_restores_handlers(self):
        # R3-001: prove the end-to-end signal wiring — the soak branch must
        # install the stop handlers before the first window and restore the
        # previous handlers after the run. Mocked helpers driving a real
        # short stub soak; no real-signal timing involved.
        out_dir = tempfile.mkdtemp(prefix="bench_soak_wiring_")
        self.addCleanup(shutil.rmtree, out_dir, True)
        seq = []

        def spy_install():
            seq.append("install")
            return {}

        def spy_restore(previous):
            seq.append("restore")

        real_window = load_bench.run_soak_window

        def spy_window(*a, **k):
            seq.append("window")
            return real_window(*a, **k)

        with mock.patch.object(load_bench, "_install_soak_signal_handlers",
                               side_effect=spy_install), \
                mock.patch.object(load_bench, "_restore_soak_signal_handlers",
                                  side_effect=spy_restore), \
                mock.patch.object(load_bench, "run_soak_window",
                                  side_effect=spy_window), \
                mock.patch.object(load_bench, "SOAK_SECONDS_PER_MINUTE", 0.2), \
                mock.patch.object(load_bench, "SOAK_WINDOW_SECONDS", 0.05):
            with contextlib.redirect_stdout(io.StringIO()):
                rc = load_bench.main(
                    ["--stub", "--soak", "--soak-minutes", "1",
                     "--model", "stub-model", "--out-dir", out_dir])
        self.assertEqual(rc, 0)
        self.assertEqual(seq[0], "install")   # installed before the first window
        self.assertEqual(seq[-1], "restore")  # restored after the run
        self.assertIn("window", seq)
        self.assertLess(seq.index("install"), seq.index("window"))

    def test_soak_stop_message_not_suppressed_by_write_failure(self):
        # R3-002: a signal stop coinciding with a window write failure must
        # report both facts; the stop indication is no longer gated on
        # write_failed. Exit contract unchanged (write failure -> 2).
        out_dir = tempfile.mkdtemp(prefix="bench_soak_stopfail_")
        self.addCleanup(shutil.rmtree, out_dir, True)

        def fake_window(*a, **k):
            load_bench._soak_stop_event.set()
            return self._fake_window(1)

        def failing_write(path, doc):
            raise OSError(28, "No space left on device")

        stderr = io.StringIO()
        with mock.patch.object(load_bench, "SOAK_SECONDS_PER_MINUTE", 5.0), \
                mock.patch.object(load_bench, "SOAK_WINDOW_SECONDS", 0.05), \
                mock.patch.object(load_bench, "run_soak_window",
                                  side_effect=fake_window), \
                mock.patch.object(load_bench, "write_results_atomic",
                                  side_effect=failing_write):
            with contextlib.redirect_stdout(io.StringIO()):
                with contextlib.redirect_stderr(stderr):
                    rc = load_bench.main(
                        ["--stub", "--soak", "--soak-minutes", "1",
                         "--model", "stub-model", "--out-dir", out_dir])
        self.assertEqual(rc, 2)
        self.assertIn("stopped early", stderr.getvalue())
        self.assertIn("No space left", stderr.getvalue())

    def test_handlers_stay_installed_through_final_write(self):
        # R4-001: the final best-effort write must run with the soak stop
        # handlers still installed; a SIGINT there must not escape as an
        # unhandled KeyboardInterrupt. Deterministic: the stop flag is set
        # during the only window, so exactly one incremental write plus one
        # finalisation write happen.
        out_dir = tempfile.mkdtemp(prefix="bench_soak_handlerwin_")
        self.addCleanup(shutil.rmtree, out_dir, True)
        seen = {"handler_during_final_write": None}
        real_write = load_bench.write_results_atomic
        calls = {"n": 0}

        def spy_write(path, doc):
            calls["n"] += 1
            if calls["n"] == 2:  # the finalisation write
                seen["handler_during_final_write"] = (
                    signal.getsignal(signal.SIGINT)
                    is load_bench._soak_stop_handler)
            return real_write(path, doc)

        def fake_window(*a, **k):
            load_bench._soak_stop_event.set()
            return self._fake_window(1)

        with mock.patch.object(load_bench, "SOAK_SECONDS_PER_MINUTE", 5.0), \
                mock.patch.object(load_bench, "SOAK_WINDOW_SECONDS", 0.05), \
                mock.patch.object(load_bench, "run_soak_window",
                                  side_effect=fake_window), \
                mock.patch.object(load_bench, "write_results_atomic",
                                  side_effect=spy_write):
            with contextlib.redirect_stdout(io.StringIO()):
                rc = load_bench.main(
                    ["--stub", "--soak", "--soak-minutes", "1",
                     "--model", "stub-model", "--out-dir", out_dir])
        self.assertEqual(rc, 0)
        self.assertEqual(calls["n"], 2)  # one window + finalisation
        self.assertIs(seen["handler_during_final_write"], True)


if __name__ == "__main__":
    unittest.main()