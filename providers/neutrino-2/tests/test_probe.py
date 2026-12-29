#!/usr/bin/env python3
"""Probe-runner tests for the Neutrino-2 local runtime profile (T2; S7, S8).

The runner (`providers/neutrino-2/probe.py`) is a one-shot stdlib probe:
it executes the declared probe of `providers/neutrino-2/local-profile.json`
against a target base URL with a bounded timeout and exits 0 only when the
runtime answers the declared health status AND the models list contains
the declared model id. Any other outcome exits non-zero with a NAMED
reason — unreachable, unexpected-status, model-absent — never a silent
retry, never a fallback to another model or endpoint (S7, ADR 0003).

The fake server is in-process (stdlib http.server, the repo's fake-server
pattern from `providers/omlx/tests/fake_omlx.py`), on an ephemeral
loopback port; nothing here touches the live `:8010` endpoint, starts no
resident process and binds no port of its own beyond the fake's.

Exit-code / stdout contract pinned by these tests:
  success            exit 0, stdout starts with "PROBE OK identity="
  any probe failure  exit 1, stdout starts with "PROBE FAIL reason=<name>"
"""

import json
import socket
import subprocess
import sys
import unittest
import urllib.request
from pathlib import Path

TESTS_DIR = Path(__file__).resolve().parent
PROVIDER_DIR = TESTS_DIR.parent
PROBE = PROVIDER_DIR / "probe.py"
PROFILE = PROVIDER_DIR / "local-profile.json"

sys.path.insert(0, str(TESTS_DIR))
import fake_neutrino2  # noqa: E402  (suite-local fake, same dir)

# The probe's own default timeout must never dominate a test; every run
# passes an explicit small --timeout, and the subprocess gets a generous
# outer bound so a hung runner fails as a test failure, not a hang.
SUBPROCESS_TIMEOUT_SECONDS = 60


def run_probe(base_url, timeout="5"):
    """One-shot probe run against `base_url` with the real declaration."""
    return subprocess.run(
        [sys.executable, str(PROBE),
         "--base-url", base_url,
         "--profile", str(PROFILE),
         "--timeout", timeout],
        capture_output=True, text=True,
        timeout=SUBPROCESS_TIMEOUT_SECONDS,
    )


class ProbeAgainstFakeServerTest(unittest.TestCase):
    """Each test owns one fake server instance and shuts it down itself."""

    def _start(self, mode):
        server, port = fake_neutrino2.start(mode)
        self.addCleanup(lambda: (server.shutdown(), server.server_close()))
        return "http://127.0.0.1:%d" % port

    def test_probe_ok_when_runtime_answers_and_model_is_listed(self):
        base_url = self._start("ok")
        result = run_probe(base_url)
        self.assertEqual(result.returncode, 0,
                         "probe must exit 0 on a healthy runtime serving "
                         "the declared model; got:\n%s" % result.stdout)
        self.assertTrue(result.stdout.startswith("PROBE OK identity="),
                        "success line must carry the <provider>+<model-id> "
                         "identity; got: %r" % result.stdout)
        self.assertIn("neutrino-2+neutrino-2", result.stdout)

    def test_unreachable_runtime_is_a_named_reason(self):
        # Nothing listens on the port: bind, release, probe. The runner
        # must report the named reason `unreachable`, never retry silently.
        probe_socket = socket.socket()
        probe_socket.bind(("127.0.0.1", 0))
        port = probe_socket.getsockname()[1]
        probe_socket.close()
        result = run_probe("http://127.0.0.1:%d" % port, timeout="2")
        self.assertEqual(result.returncode, 1,
                         "unreachable runtime must exit non-zero")
        self.assertIn("PROBE FAIL reason=unreachable", result.stdout)

    def test_unexpected_health_status_is_a_named_reason(self):
        base_url = self._start("bad-health-status")
        result = run_probe(base_url)
        self.assertEqual(result.returncode, 1)
        self.assertIn("PROBE FAIL reason=unexpected-status", result.stdout)

    def test_unexpected_models_list_status_is_a_named_reason(self):
        base_url = self._start("bad-models-status")
        result = run_probe(base_url)
        self.assertEqual(result.returncode, 1)
        self.assertIn("PROBE FAIL reason=unexpected-status", result.stdout)

    def test_redirect_on_declared_health_path_is_unexpected_status_not_followed(self):
        # Native review R3-RedirectFollowedAsHealthy / R4-
        # RedirectBypassesDeclaredHealthStatus: the declared health path
        # answers 302 with Location to /health-target, which answers 200.
        # A runner that transparently follows redirects would report the
        # target's final 200 as the declared path's answer (PROBE OK).
        # The probe must instead report the declared path's 3xx with the
        # named reason `unexpected-status` and never contact the redirect
        # target at all.
        fake_neutrino2.REQUESTED_PATHS.clear()
        base_url = self._start("redirect-health")
        result = run_probe(base_url)
        self.assertEqual(result.returncode, 1,
                         "a 3xx on the declared health path must fail the "
                         "probe, never PROBE OK; got:\n%s" % result.stdout)
        self.assertIn("PROBE FAIL reason=unexpected-status", result.stdout)
        self.assertNotIn("PROBE OK", result.stdout)
        self.assertEqual(
            fake_neutrino2.REQUESTED_PATHS, ["/health"],
            "the probe must request only the declared path: the redirect "
            "target must never be contacted "
            "(R3-RedirectFollowedAsHealthy / "
            "R4-RedirectBypassesDeclaredHealthStatus)")

    def test_missing_model_id_is_a_named_error_never_a_fallback(self):
        # S7 (ADR 0003): the fake serves a DIFFERENT model id; the runner
        # must fail with the named reason `model-absent` — it may not fall
        # back to the listed model, substitute it, or rewrite the request.
        base_url = self._start("missing-model")
        result = run_probe(base_url)
        self.assertEqual(result.returncode, 1,
                         "a model absent from the declared set must fail "
                         "the probe")
        self.assertIn("PROBE FAIL reason=model-absent", result.stdout)
        self.assertIn("neutrino-2", result.stdout)
        # The runner must never present the foreign model as accepted.
        self.assertNotIn("PROBE OK", result.stdout)

    def test_bounded_timeout_ends_with_a_named_reason(self):
        # The fake /health sleeps 2 s; the runner's bounded timeout (0.5 s)
        # must fire first and the run must end with a named reason — the
        # probe never hangs past its bound.
        base_url = self._start("slow-health")
        result = run_probe(base_url, timeout="0.5")
        self.assertEqual(result.returncode, 1)
        self.assertIn("PROBE FAIL reason=unreachable", result.stdout)


class StandaloneEntryPortTest(unittest.TestCase):
    """Pin the standalone entry's port contract (R2-FakeStandalonePortIgnored).

    `fake_neutrino2.py [port] [mode]` must bind — and report — exactly the
    port requested on the command line, never an ephemeral port the helper
    picked for itself: a caller that asks for a fixed port and silently
    targets a different listener is the defect this class pins. The fixed
    port is an OS-assigned ephemeral port reserved and released first (the
    same pattern as the unreachable test above), so no test ever binds a
    well-known port.
    """

    FAKE = TESTS_DIR / "fake_neutrino2.py"

    def _reserve_ephemeral_port(self):
        s = socket.socket()
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
        s.close()
        return port

    def _run_standalone(self, *args):
        """Run the standalone entry; return (proc, first stdout line)."""
        proc = subprocess.Popen(
            [sys.executable, str(self.FAKE)] + list(args),
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.addCleanup(self._reap, proc)
        return proc, proc.stdout.readline().strip()

    @staticmethod
    def _reap(proc):
        if proc.poll() is None:
            proc.kill()
        proc.wait()
        for stream in (proc.stdout, proc.stderr):
            stream.close()

    def test_standalone_binds_and_reports_the_requested_fixed_port(self):
        fixed_port = self._reserve_ephemeral_port()
        proc, reported = self._run_standalone(str(fixed_port))
        if not reported.isdigit():
            self.fail("standalone entry must print the bound port as its "
                      "first stdout line; got %r (stderr: %s)"
                      % (reported, proc.stderr.read()))
        self.assertEqual(int(reported), fixed_port,
            "the standalone entry must bind the requested fixed port, not "
            "an ephemeral port it chose itself "
            "(R2-FakeStandalonePortIgnored)")
        # The requested port must not merely be printed: it must actually
        # be the listener answering on that port.
        with urllib.request.urlopen(
                "http://127.0.0.1:%d/health" % fixed_port, timeout=5) as resp:
            self.assertEqual(resp.status, 200)
            self.assertEqual(json.loads(resp.read()), {"status": "ok"})

    def test_standalone_without_a_port_keeps_the_ephemeral_default(self):
        # PRESERVE: with no port argument the entry keeps binding an
        # ephemeral port and reporting it — the previous behaviour.
        proc, reported = self._run_standalone()
        if not reported.isdigit():
            self.fail("standalone entry must print the bound port as its "
                      "first stdout line; got %r (stderr: %s)"
                      % (reported, proc.stderr.read()))
        port = int(reported)
        self.assertNotEqual(port, 0,
            "the no-port run must report a real bound (ephemeral) port")
        with urllib.request.urlopen(
                "http://127.0.0.1:%d/health" % port, timeout=5) as resp:
            self.assertEqual(resp.status, 200)


class DeclarationPinsTest(unittest.TestCase):
    """Structural pins on the tracked declaration itself (T2 facts).

    The schema-validity of this file is pinned by
    scripts/test_local_profile_contract.py; this class pins the concrete
    T2 values the profile must declare — provider key, resident-server
    shape, loopback entry, served model id, probe paths — so a silent
    edit of the declaration cannot slip through.
    """

    @classmethod
    def setUpClass(cls):
        cls.profile = json.loads(PROFILE.read_text())

    def test_declaration_pins_the_t2_facts(self):
        self.assertEqual(self.profile["provider"], "neutrino-2")
        self.assertEqual(self.profile["shape"], "resident-server")
        entry = self.profile["entry"]
        self.assertEqual(entry.get("host", "127.0.0.1"), "127.0.0.1")
        self.assertEqual(entry["port"], 8010)
        self.assertEqual(entry["health_path"], "/health")
        model_ids = [m["model_id"] for m in self.profile["models"]]
        self.assertEqual(model_ids, ["neutrino-2"])
        probe = self.profile["probe"]
        self.assertEqual(probe["path"], "/health")
        self.assertEqual(probe["expected_status"], 200)
        # The declaration also pins the models-list probe for the model.
        self.assertEqual(
            self.profile["models"][0]["probe"]["health_path"], "/v1/models")
        # Capability: chat only — the closed task vocabulary has no
        # tool-calling kind; tool-calling rides the chat surface and is
        # declared as a note, never an invented kind (S7).
        tasks = [c["task"] for c in self.profile["capabilities"]]
        self.assertEqual(tasks, ["chat"])


if __name__ == "__main__":
    unittest.main()