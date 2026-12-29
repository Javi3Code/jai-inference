#!/usr/bin/env python3
"""One-shot runner tests for the mflux local runtime profile (T3; S7, S8).

The runner (`providers/mflux/run.py`) is a one-shot stdlib runner: it
validates the requested model id against the declared set (a model absent
from the profile is the named error `model-absent`, never a fallback —
S7, ADR 0003), takes the one-shot admission lease the way
providers/jev-audio/jev_audio/admission.py does (refusal BEFORE the
runtime is contacted, exit 5 + a refusal receipt), invokes the declared
CLI for the requested model id, and writes a JSON receipt carrying the
`<provider>+<model-id>` identity.

A STUB CLI stands in for the real mflux on PATH: the real mflux is never
invoked, no weights are downloaded, and no GPU work happens here. The
admission state is hermetic (a temp dir via `MFLUX_ADMISSION_STATE`); the
real ~/.local/share state is never touched.

Exit-code / output contract pinned by these tests (the jev-audio CLI
precedent for 2/5, the neutrino-2 probe precedent for the named reasons):
  success              exit 0, stdout `RUN OK identity=<provider>+<model-id> ...`
  named failure        exit 1, stdout `RUN FAIL reason=<name> detail=<...>`
                       (model-absent, invalid-profile, cli-absent,
                       runtime-failed, runtime-timeout)
  validation error     exit 2 (usage errors, invalid cap)
  admission refusal    exit 5, stdout empty, stderr `admission refused: ...;
                       runtime not started`, refusal receipt written
"""
import contextlib
import io
import json
import os
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

TESTS_DIR = Path(__file__).resolve().parent
PROVIDER_DIR = TESTS_DIR.parent
sys.path.insert(0, str(PROVIDER_DIR))

import admission  # noqa: E402  (self-contained sibling, same dir)
import run  # noqa: E402

PROFILE = PROVIDER_DIR / "local-profile.json"
Z_IMAGE = "mflux-community/z-image-turbo-mflux-q4"
KLEIN = "mflux-community/flux2-klein-4b-mflux-q4"
ABSENT = "mflux-community/some-pack-not-installed"

# The stub records its argv and exits with MFLUX_TEST_EXIT (default 0):
# the tests assert the placeholder was filled with the CALLER's model id
# (never substituted — S7) and that the stub was / was not contacted.
STUB_BODY = (
    "import json, os, sys\n"
    "marker = os.environ['MFLUX_TEST_MARKER']\n"
    "with open(marker, 'w', encoding='utf-8') as f:\n"
    "    json.dump({'argv': sys.argv[1:]}, f)\n"
    "sys.exit(int(os.environ.get('MFLUX_TEST_EXIT', '0')))\n"
)

SLOW_STUB_BODY = (
    "import sys, time\n"
    "time.sleep(5)\n"
    "sys.exit(0)\n"
)


def _dead_pid():
    """A pid that os.kill(pid, 0) reports as not alive (POSIX probe)."""
    for pid in range(99999, 99999 + 100000):
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return pid
        except PermissionError:
            continue  # exists, owned by someone else: alive
        except OSError:
            return pid
    raise RuntimeError("could not find a dead pid")


def _write_stub(directory, name, body):
    stub = directory / name
    stub.write_text("#!%s\n%s" % (sys.executable, body))
    stub.chmod(0o755)
    return stub


class RunnerTest(unittest.TestCase):

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.dir = Path(self._tmp.name)
        self.bin = self.dir / "bin"
        self.bin.mkdir()
        self.state = self.dir / "admission.json"
        self.marker = self.dir / "marker.json"
        self.receipt = self.dir / "receipt.json"
        # Hermetic PATH (stub dir first) and hermetic admission state:
        # never touch the real mflux install or the real state dir.
        env = mock.patch.dict(os.environ, {
            "PATH": str(self.bin) + os.pathsep + os.environ.get("PATH", ""),
            admission.STATE_ENV_VAR: str(self.state),
            "MFLUX_TEST_MARKER": str(self.marker),
        })
        env.start()
        self.addCleanup(env.stop)

    def _run(self, *args):
        """One in-process runner invocation; return (code, stdout, stderr).

        The runner signals named failures with SystemExit(1) (the
        `_fail` path), so the code is normalized here."""
        out, err = io.StringIO(), io.StringIO()
        try:
            with contextlib.redirect_stdout(out), \
                    contextlib.redirect_stderr(err):
                code = run.main(list(args))
        except SystemExit as exc:
            code = exc.code
        return code, out.getvalue(), err.getvalue()

    def _seed_lease(self, run_id="held-by-other", pid=None, age_s=0.0,
                    ttl_s=3600.0):
        lease = {"pid": os.getpid() if pid is None else pid,
                 "started_at": time.time() - age_s,
                 "run_id": run_id, "ttl_s": ttl_s}
        self.state.write_text(json.dumps(
            {"leases": [lease], "refused_total": 0}))
        return lease

    def _leases(self):
        if not self.state.exists():
            return None
        return json.loads(self.state.read_text()).get("leases", [])

    # --- success path: receipt identity -----------------------------------

    def test_success_writes_receipt_with_engine_scoped_identity(self):
        _write_stub(self.bin, "mflux", STUB_BODY)
        code, out, err = self._run("--model", Z_IMAGE,
                                   "--receipt", str(self.receipt))
        self.assertEqual(code, 0, err)
        self.assertIn("RUN OK identity=mflux+%s" % Z_IMAGE, out)
        doc = json.loads(self.receipt.read_text())
        # ADR 0002 axis 3: the engine-scoped pair, never the bare id.
        self.assertEqual(doc["model_identity"], "mflux+" + Z_IMAGE)
        self.assertEqual(doc["provider_kind"], "one-shot-cli")
        self.assertEqual(doc["provider"], "mflux")
        self.assertEqual(doc["model_id"], Z_IMAGE)
        self.assertEqual(doc["exit_status"], 0)
        self.assertFalse(doc["admission"]["refused"])
        # The stub was contacted with exactly the declared argv: the
        # {model_id} placeholder filled from the CALLER's id (S7).
        self.assertEqual(
            json.loads(self.marker.read_text())["argv"],
            ["run", "--model", Z_IMAGE])

    def test_second_declared_pack_runs_with_its_own_identity(self):
        _write_stub(self.bin, "mflux", STUB_BODY)
        code, out, err = self._run("--model", KLEIN,
                                   "--receipt", str(self.receipt))
        self.assertEqual(code, 0, err)
        doc = json.loads(self.receipt.read_text())
        self.assertEqual(doc["model_identity"], "mflux+" + KLEIN)
        self.assertEqual(
            json.loads(self.marker.read_text())["argv"],
            ["run", "--model", KLEIN])

    # --- S7: named errors, never a fallback --------------------------------

    def test_unknown_model_id_is_named_error_never_a_fallback(self):
        _write_stub(self.bin, "mflux", STUB_BODY)
        code, out, err = self._run("--model", ABSENT,
                                   "--receipt", str(self.receipt))
        self.assertEqual(code, 1, out)
        self.assertIn("RUN FAIL reason=model-absent", out)
        self.assertIn(ABSENT, out)
        self.assertNotIn("RUN OK", out)
        self.assertFalse(self.receipt.exists())
        # The CLI was never contacted: no fallback or substitution to a
        # declared pack (S7, ADR 0003).
        self.assertFalse(self.marker.exists())

    def test_missing_model_argument_is_a_usage_error(self):
        code, out, err = self._run("--receipt", str(self.receipt))
        self.assertEqual(code, 2)
        self.assertIn("--model", err)

    # --- admission lease: refusal before contact (jev-audio precedent) ----

    def test_admission_refuses_second_concurrent_run(self):
        # A live lease for the current pid holds the default cap of 1: a
        # second run must be refused BEFORE the runtime is contacted.
        _write_stub(self.bin, "mflux", STUB_BODY)
        self._seed_lease()
        code, out, err = self._run("--model", Z_IMAGE,
                                   "--receipt", str(self.receipt))
        self.assertEqual(code, 5, err)
        self.assertEqual(out, "")
        self.assertIn("admission refused", err)
        self.assertIn("runtime not started", err)
        doc = json.loads(self.receipt.read_text())
        self.assertEqual(
            doc["admission"],
            {"refused": True, "reason": "concurrency_cap",
             "cap": 1, "active": 1})
        self.assertEqual(doc["exit_status"], 5)
        self.assertIsNone(doc["argv"])
        # The refusal receipt carries the same envelope fields as any
        # other receipt (the jev-audio refusal-receipt precedent).
        self.assertEqual(doc["provider_kind"], "one-shot-cli")
        self.assertEqual(doc["model_identity"], "mflux+" + Z_IMAGE)
        # The runtime was never contacted; the held lease survives.
        self.assertFalse(self.marker.exists())
        self.assertEqual([l["run_id"] for l in self._leases()],
                         ["held-by-other"])
        state = json.loads(self.state.read_text())
        self.assertEqual(state["refused_total"], 1)

    def test_successful_run_releases_lease(self):
        _write_stub(self.bin, "mflux", STUB_BODY)
        code, out, err = self._run("--model", Z_IMAGE)
        self.assertEqual(code, 0, err)
        self.assertEqual(self._leases(), [])

    def test_dead_pid_lease_is_reclaimed_and_does_not_refuse(self):
        _write_stub(self.bin, "mflux", STUB_BODY)
        self._seed_lease(pid=_dead_pid(), run_id="stale-dead")
        code, out, err = self._run("--model", Z_IMAGE)
        self.assertEqual(code, 0, err)
        self.assertEqual(self._leases(), [])

    def test_aged_lease_is_reclaimed_by_ttl(self):
        _write_stub(self.bin, "mflux", STUB_BODY)
        self._seed_lease(age_s=admission.DEFAULT_LEASE_TTL_S + 10)
        code, out, err = self._run("--model", Z_IMAGE)
        self.assertEqual(code, 0, err)
        self.assertEqual(self._leases(), [])

    def test_max_concurrent_flag_allows_second_run(self):
        _write_stub(self.bin, "mflux", STUB_BODY)
        self._seed_lease()
        code, out, err = self._run("--model", Z_IMAGE,
                                   "--max-concurrent", "2")
        self.assertEqual(code, 0, err)
        # The foreign lease survives; this run released only its own.
        self.assertEqual([l["run_id"] for l in self._leases()],
                         ["held-by-other"])

    def test_invalid_max_concurrent_exits_2(self):
        for bad in ("0", "-1"):
            code, out, err = self._run("--model", Z_IMAGE,
                                       "--max-concurrent", bad)
            self.assertEqual(code, 2,
                             f"--max-concurrent {bad}: {err}")
            self.assertIn("max-concurrent", err.lower())
            self.assertFalse(self.marker.exists())

    # --- named CLI/runtime failures -----------------------------------------

    def test_cli_absent_is_named_error_and_releases_the_lease(self):
        # A PATH WITHOUT the stub: the declared CLI is absent -> the
        # named reason `cli-absent`, and the held lease is released
        # anyway (the finally path never leaks a lease).
        empty = self.dir / "empty-bin"
        empty.mkdir()
        with mock.patch.dict(os.environ, {"PATH": str(empty)}):
            code, out, err = self._run("--model", Z_IMAGE)
        self.assertEqual(code, 1, out)
        self.assertIn("RUN FAIL reason=cli-absent", out)
        self.assertFalse(self.marker.exists())
        self.assertEqual(self._leases(), [])

    def test_runtime_failure_is_named_with_child_exit_in_receipt(self):
        _write_stub(self.bin, "mflux", STUB_BODY)
        with mock.patch.dict(os.environ, {"MFLUX_TEST_EXIT": "3"}):
            code, out, err = self._run("--model", Z_IMAGE,
                                       "--receipt", str(self.receipt))
        self.assertEqual(code, 1, out)
        self.assertIn("RUN FAIL reason=runtime-failed", out)
        doc = json.loads(self.receipt.read_text())
        self.assertEqual(doc["exit_status"], 3)
        self.assertFalse(doc["admission"]["refused"])
        self.assertEqual(self._leases(), [])

    def test_timeout_is_a_named_failure_and_bounds_the_run(self):
        _write_stub(self.bin, "mflux", SLOW_STUB_BODY)
        code, out, err = self._run("--model", Z_IMAGE,
                                   "--receipt", str(self.receipt),
                                   "--timeout", "0.3")
        self.assertEqual(code, 1, out)
        self.assertIn("RUN FAIL reason=runtime-timeout", out)
        doc = json.loads(self.receipt.read_text())
        self.assertTrue(doc["timeout"]["exceeded"])
        self.assertIsNone(doc["exit_status"])
        self.assertEqual(doc["timeout"]["limit_s"], 0.3)
        self.assertEqual(self._leases(), [])


if __name__ == "__main__":
    unittest.main()