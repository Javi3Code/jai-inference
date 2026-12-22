"""Local admission cap tests (odd T1 / S1): refusal BEFORE contacting the
runtime, exit 5, the receipt admission field, stale-lease reclaim (dead pid
on POSIX / aged TTL), lease release on success, atomic state writes, and the
--max-concurrent / JEV_AUDIO_MAX_CONCURRENT overrides.

Runs against a stub runtime; the pinned MLX install is not required.
"""
import contextlib
import io
import json
import os
import sys
import tempfile
import time
import unittest
import wave
from pathlib import Path
from unittest import mock

from jev_audio import admission, cli, pins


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


class AdmissionCapTest(unittest.TestCase):
    GOOD = ('import json\n'
            'print(json.dumps({"answers": {"q1": '
            '{"type": "noul", "noul": 0.98}}}))\n')

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.dir = Path(self._tmp.name)
        self.state = self.dir / "admission.json"
        self.wav = self.dir / "ok.wav"
        with wave.open(str(self.wav), "wb") as w:
            w.setnchannels(1)
            w.setsampwidth(2)
            w.setframerate(16000)
            w.writeframes(b"\x00\x00" * 160)
        # Hermetic admission state: never touch the real data dir.
        env = mock.patch.dict(os.environ,
                              {admission.STATE_ENV_VAR: str(self.state)})
        env.start()
        self.addCleanup(env.stop)

    def _run(self, runtime_body, *args, schema="noul"):
        stub = self.dir / "stub-runtime"
        stub.write_text(f"#!{sys.executable}\n{runtime_body}")
        stub.chmod(0o755)
        with mock.patch.object(pins, "RUNTIME_CLI", stub):
            out, err = io.StringIO(), io.StringIO()
            with contextlib.redirect_stdout(out), \
                    contextlib.redirect_stderr(err):
                code = cli.main(["decide", "--schema", schema,
                                 "--question", "Q?",
                                 "--audio", str(self.wav), *args])
        return code, out.getvalue(), err.getvalue()

    def _seed(self, leases):
        self.state.write_text(json.dumps(leases))

    def _leases(self):
        """Lease list from the state file, normalised across formats:
        the legacy bare list and the T3 {leases, refused_total} dict."""
        if not self.state.exists():
            return None
        doc = json.loads(self.state.read_text())
        if isinstance(doc, dict):
            return doc.get("leases", [])
        return doc

    # --- refusal ---------------------------------------------------------

    def test_cap_one_refuses_second_concurrent_decide(self):
        # A live lease for the current pid holds the default cap of 1: a
        # second decide must be refused before the runtime is contacted.
        self._seed([{"pid": os.getpid(), "started_at": time.time(),
                     "decision_id": "held-by-other"}])
        receipt = self.dir / "r.json"
        code, out, err = self._run(self.GOOD, "--receipt", str(receipt))
        self.assertEqual(code, 5, err)
        self.assertEqual(out, "")
        self.assertIn("cap", err.lower())
        # The held lease survives the refusal untouched.
        leases = self._leases()
        self.assertEqual([l["decision_id"] for l in leases],
                         ["held-by-other"])

    def test_refusal_exits_5_and_writes_admission_receipt(self):
        self._seed([{"pid": os.getpid(), "started_at": time.time(),
                     "decision_id": "held-by-other"}])
        receipt = self.dir / "r.json"
        code, out, err = self._run(self.GOOD, "--receipt", str(receipt))
        self.assertEqual(code, 5, err)
        doc = json.loads(receipt.read_text())
        self.assertEqual(doc["exit_status"], 5)
        self.assertIsNone(doc["decision"])
        self.assertEqual(
            doc["admission"],
            {"refused": True, "reason": "concurrency_cap",
             "cap": 1, "active": 1})

    def test_refusal_receipt_carries_envelope_fields(self):
        # odd T2 / S2: the refusal receipt carries the same ADR 0002 shared
        # envelope fields as a success receipt (wire kind + engine-scoped
        # model identity), asserted against pins.py values.
        self._seed([{"pid": os.getpid(), "started_at": time.time(),
                     "decision_id": "held-by-other"}])
        receipt = self.dir / "r.json"
        code, out, err = self._run(self.GOOD, "--receipt", str(receipt))
        self.assertEqual(code, 5, err)
        doc = json.loads(receipt.read_text())
        self.assertEqual(doc["provider_kind"], "one-shot-cli")
        self.assertEqual(
            doc["model_identity"],
            f"jev-audio+{pins.CHECKPOINT_REPO}@{pins.CHECKPOINT_SHA}")

    def test_refusal_does_not_start_runtime_subprocess(self):
        self._seed([{"pid": os.getpid(), "started_at": time.time(),
                     "decision_id": "held-by-other"}])
        receipt = self.dir / "r.json"
        with mock.patch.object(cli.subprocess, "Popen") as popen:
            code, out, err = self._run(self.GOOD, "--receipt",
                                       str(receipt))
        self.assertEqual(code, 5, err)
        popen.assert_not_called()

    # --- stale lease reclaim ----------------------------------------------

    @unittest.skipUnless(admission._POSIX, "pid liveness probe is POSIX")
    def test_dead_pid_lease_is_reclaimed_and_does_not_refuse(self):
        self._seed([{"pid": _dead_pid(), "started_at": time.time(),
                     "decision_id": "stale-dead"}])
        receipt = self.dir / "r.json"
        code, out, err = self._run(self.GOOD, "--receipt", str(receipt))
        self.assertEqual(code, 0, err)
        # The stale entry was reclaimed; the successful run released its
        # own lease, so the state is an empty list.
        self.assertEqual(self._leases(), [])

    def test_aged_lease_is_reclaimed_by_ttl(self):
        aged = time.time() - (admission.DEFAULT_LEASE_TTL_S + 10)
        self._seed([{"pid": os.getpid(), "started_at": aged,
                     "decision_id": "stale-aged"}])
        code, out, err = self._run(self.GOOD)
        self.assertEqual(code, 0, err)
        self.assertEqual(self._leases(), [])

    # --- release + state hygiene -------------------------------------------

    def test_successful_run_releases_lease(self):
        receipt = self.dir / "r.json"
        code, out, err = self._run(self.GOOD, "--receipt", str(receipt))
        self.assertEqual(code, 0, err)
        self.assertEqual(self._leases(), [])
        doc = json.loads(receipt.read_text())
        self.assertFalse(doc["admission"]["refused"])

    def test_atomic_write_leaves_no_temp_residue(self):
        code, out, err = self._run(self.GOOD)
        self.assertEqual(code, 0, err)
        residue = [p.name for p in self.dir.iterdir()
                   if p.name.endswith(".tmp")
                   or p.name.startswith(".admission")]
        self.assertEqual(residue, [])
        self.assertTrue(self.state.is_file())

    # --- cap overrides ------------------------------------------------------

    def test_max_concurrent_flag_allows_two(self):
        self._seed([{"pid": os.getpid(), "started_at": time.time(),
                     "decision_id": "held-by-other"}])
        code, out, err = self._run(self.GOOD, "--max-concurrent", "2")
        self.assertEqual(code, 0, err)
        # The foreign lease survives; this run released only its own.
        self.assertEqual([l["decision_id"] for l in self._leases()],
                         ["held-by-other"])

    def test_env_var_cap_override_allows_two(self):
        self._seed([{"pid": os.getpid(), "started_at": time.time(),
                     "decision_id": "held-by-other"}])
        with mock.patch.dict(os.environ,
                             {admission.CAP_ENV_VAR: "2"}):
            code, out, err = self._run(self.GOOD)
        self.assertEqual(code, 0, err)

    def test_invalid_max_concurrent_exits_2(self):
        for bad_flag in ("0", "-1"):
            receipt = self.dir / "r.json"
            code, out, err = self._run(self.GOOD, "--max-concurrent",
                                       bad_flag, "--receipt", str(receipt))
            self.assertEqual(code, 2,
                             f"--max-concurrent {bad_flag}: {err}")
            self.assertIn("max-concurrent", err.lower())
            self.assertFalse(receipt.exists())
        for bad_env in ("abc", "0", "-1"):
            with mock.patch.dict(os.environ,
                                 {admission.CAP_ENV_VAR: bad_env}):
                code, out, err = self._run(self.GOOD)
            self.assertEqual(code, 2,
                             f"{admission.CAP_ENV_VAR}={bad_env}: {err}")
            self.assertNotIn("Traceback", err)

    def test_default_cap_is_one(self):
        self.assertEqual(admission.DEFAULT_MAX_CONCURRENT, 1)
        # No flag, no env: a held lease refuses (cap 1).
        self._seed([{"pid": os.getpid(), "started_at": time.time(),
                     "decision_id": "held-by-other"}])
        code, out, err = self._run(self.GOOD)
        self.assertEqual(code, 5, err)

    # --- T3 observability: durable refusal counter -------------------------

    def test_refused_total_increments_across_refusals_and_persists(self):
        # Two sequential refused decides: the counter increments on every
        # refusal and persists atomically in the state file; the held lease
        # survives untouched.
        self._seed([{"pid": os.getpid(), "started_at": time.time(),
                     "decision_id": "held-by-other"}])
        for expected in (1, 2):
            code, out, err = self._run(self.GOOD)
            self.assertEqual(code, 5, err)
            doc = json.loads(self.state.read_text())
            self.assertEqual(doc["refused_total"], expected)
            self.assertEqual([l["decision_id"] for l in doc["leases"]],
                             ["held-by-other"])

    def test_successful_run_does_not_increment_refused_total(self):
        code, out, err = self._run(self.GOOD)
        self.assertEqual(code, 0, err)
        doc = json.loads(self.state.read_text())
        self.assertEqual(doc["refused_total"], 0)

    def test_legacy_state_file_without_counter_loads_as_zero(self):
        # A bare-list state file (pre-T3 format) loads with refused_total 0;
        # a refused run migrates it to the counter format at 0 + 1.
        self._seed([{"pid": os.getpid(), "started_at": time.time(),
                     "decision_id": "held-by-other"}])
        self.assertEqual(admission.status()["refused_total"], 0)
        code, out, err = self._run(self.GOOD)
        self.assertEqual(code, 5, err)
        doc = json.loads(self.state.read_text())
        self.assertEqual(doc["refused_total"], 1)

    def test_status_active_counts_live_seeded_leases(self):
        now = time.time()
        self._seed([{"pid": os.getpid(), "started_at": now,
                     "decision_id": "a"},
                    {"pid": os.getpid(), "started_at": now,
                     "decision_id": "b"}])
        status = admission.status()
        self.assertEqual(status["active"], 2)
        self.assertEqual(status["cap"], admission.DEFAULT_MAX_CONCURRENT)
        self.assertEqual(status["refused_total"], 0)

    def test_status_ignores_stale_leases_in_active_count(self):
        aged = time.time() - (admission.DEFAULT_LEASE_TTL_S + 10)
        self._seed([{"pid": os.getpid(), "started_at": aged,
                     "decision_id": "stale-aged"}])
        self.assertEqual(admission.status()["active"], 0)


if __name__ == "__main__":
    unittest.main()