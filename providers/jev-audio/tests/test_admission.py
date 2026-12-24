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
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import wave
from pathlib import Path
from unittest import mock

from jev_audio import admission, cli, pins, profiles

ROOT = Path(__file__).resolve().parents[1]

try:
    import fcntl
except ImportError:  # non-POSIX: no flock, concurrency tests skip
    fcntl = None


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

    def test_admission_refused_message_guards_none_cap_active(self):
        # R2-admission-refused-cap-optional-misleading: a refusal
        # constructed without cap/active (e.g. an unknown reason) must
        # never print "None"; the NORMAL-path text (cap/active present)
        # stays byte-identical.
        guarded = admission.AdmissionRefused(None, None)
        self.assertNotIn("None", str(guarded))
        self.assertEqual(guarded.cap, None)
        self.assertEqual(guarded.active, None)
        normal = admission.AdmissionRefused(1, 1)
        self.assertEqual(str(normal),
                         "concurrency cap 1 held (1 active lease(s))")

    def test_admission_refused_mixed_none_message_keeps_known_value(self):
        # R3-mixed-none-message-loses-value / R3-mixed-none-test-gap: when
        # only ONE of cap/active is known, the message must keep the value
        # that IS known instead of collapsing to the both-unknown guarded
        # string; no branch may ever print "None".
        cap_known = admission.AdmissionRefused(2, None)
        self.assertEqual(str(cap_known),
                         "concurrency cap 2 held "
                         "(active lease count unknown)")
        active_known = admission.AdmissionRefused(None, 3)
        self.assertEqual(str(active_known),
                         "concurrency cap held (3 active lease(s))")
        both_none = admission.AdmissionRefused(None, None)
        self.assertEqual(str(both_none),
                         "concurrency cap held "
                         "(active lease count unknown)")
        for exc in (cap_known, active_known, both_none):
            self.assertNotIn("None", str(exc))
        # Attributes cap/active/reason are unchanged across all branches.
        self.assertEqual(
            (cap_known.cap, cap_known.active, cap_known.reason),
            (2, None, "concurrency_cap"))
        self.assertEqual(
            (active_known.cap, active_known.active, active_known.reason),
            (None, 3, "concurrency_cap"))
        self.assertEqual(
            (both_none.cap, both_none.active, both_none.reason),
            (None, None, "concurrency_cap"))

    def test_refusal_message_single_source(self):
        # R2-duplicated-refusal-message: the operator-facing refusal text
        # is the AdmissionRefused message itself (str(e)), not a rebuilt
        # copy in cli.py — the stderr line is the exception's own text
        # wrapped by the CLI prefix/suffix.
        self._seed([{"pid": os.getpid(), "started_at": time.time(),
                     "decision_id": "held-by-other"}])
        code, out, err = self._run(self.GOOD)
        self.assertEqual(code, 5, err)
        refusal = admission.AdmissionRefused(1, 1)
        self.assertIn(f"admission refused: {refusal}; runtime not started",
                      err)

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

    def test_status_judges_each_lease_with_its_own_effective_ttl(self):
        # R3-status-ttl-staleness-mismatch / R4-status-ignores-per-lease-
        # ttl: status() must judge each stored lease's staleness with THAT
        # lease's own effective ttl_s (the same _effective_ttl() rule
        # acquire()'s reclaim filter uses), never the fixed
        # DEFAULT_LEASE_TTL_S. A long-bound live lease (ttl_s=360, aged
        # 200 s — older than the fixed default — live owner pid) is within
        # its own bound and must count as live/active.
        aged = time.time() - 200.0
        self._seed([{"pid": os.getpid(), "started_at": aged,
                     "decision_id": "long-bound", "ttl_s": 360.0}])
        status = admission.status()
        self.assertEqual(status["active"], 1)
        self.assertEqual([l["decision_id"] for l in status["leases"]],
                         ["long-bound"])
        self.assertEqual(status["leases"][0]["ttl_s"], 360.0)

    def test_status_marks_legacy_lease_past_default_ttl_stale(self):
        # Fallback pin: a legacy lease with no stored ttl_s is judged with
        # DEFAULT_LEASE_TTL_S — aged past it with a live pid, it is stale
        # and excluded from the live records.
        aged = time.time() - (admission.DEFAULT_LEASE_TTL_S + 10)
        self._seed([{"pid": os.getpid(), "started_at": aged,
                     "decision_id": "legacy"}])
        status = admission.status()
        self.assertEqual(status["active"], 0)
        self.assertEqual(status["leases"], [])


@unittest.skipUnless(
    fcntl is not None and hasattr(fcntl, "flock") and admission._POSIX,
    "inter-process flock and pid liveness probe are POSIX")
class AdmissionConcurrencyTest(unittest.TestCase):
    """odd T1 / S2+S3: the read->check->write lease cycle is protected by
    an inter-process lock, and the lease TTL is derived from the configured
    run bound (a live run within its bound is never reclaimed)."""

    RACE_CHILDREN = 6
    RACE_ROUNDS = 8

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.dir = Path(self._tmp.name)
        self.state = self.dir / "admission.json"
        env = mock.patch.dict(os.environ,
                              {admission.STATE_ENV_VAR: str(self.state)})
        env.start()
        self.addCleanup(env.stop)

    # --- S2: inter-process lock around the lease cycle ---------------------

    def test_acquire_blocks_while_state_lock_is_held(self):
        # The whole read->check->write cycle must be serialized by an
        # inter-process lock: while another holder keeps the state lock,
        # acquire() must block instead of racing through the check.
        lock_path = self.state.with_name(self.state.name + ".lock")
        fd = os.open(str(lock_path), os.O_CREAT | os.O_RDWR, 0o644)
        fcntl.flock(fd, fcntl.LOCK_EX)
        done = []

        def _worker():
            admission.acquire(1)
            done.append(True)

        t = threading.Thread(target=_worker, daemon=True)
        t.start()
        t.join(timeout=0.5)
        try:
            self.assertTrue(
                t.is_alive(),
                "acquire() must block while the admission state lock is "
                "held by another process")
        finally:
            fcntl.flock(fd, fcntl.LOCK_UN)
            os.close(fd)
        t.join(timeout=10)
        self.assertEqual(done, [True])
        self.assertFalse(t.is_alive())

    def test_concurrent_processes_cap_one_exactly_one_winner(self):
        # S2: real separate processes race acquire() against cap 1,
        # synchronized on a start file. Exactly one may win per round; the
        # others must take the refusal path. os.replace alone is not a
        # transaction: without the inter-process lock two processes can
        # both read the same lease list, both pass the cap check, and both
        # write a lease.
        script = (
            "import os, sys, time\n"
            "from pathlib import Path\n"
            "from jev_audio import admission\n"
            "state, go, ready = sys.argv[1], Path(sys.argv[2]), "
            "Path(sys.argv[3])\n"
            "os.environ[admission.STATE_ENV_VAR] = state\n"
            "ready.write_text('x')\n"
            "while not go.exists():\n"
            "    time.sleep(0.002)\n"
            "try:\n"
            "    admission.acquire(1)\n"
            "    print('WIN')\n"
            "    # Stay alive while the losers check: a real run holds its\n"
            "    # lease for the duration of the runtime child. Exiting\n"
            "    # immediately would let the next process reclaim the\n"
            "    # dead-pid lease (correct reclaim, wrong test).\n"
            "    time.sleep(1.0)\n"
            "except admission.AdmissionRefused:\n"
            "    print('REFUSED')\n"
        )
        for rnd in range(self.RACE_ROUNDS):
            state = self.dir / f"state-{rnd}.json"
            go = self.dir / f"go-{rnd}"
            ready = self.dir / f"ready-{rnd}"
            children = [
                subprocess.Popen(
                    [sys.executable, "-c", script, str(state), str(go),
                     str(ready)],
                    cwd=str(ROOT), stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE, text=True)
                for _ in range(self.RACE_CHILDREN)]
            deadline = time.time() + 30
            for _ in children:
                while not ready.exists():
                    if time.time() > deadline:
                        self.fail("race child never signalled ready")
                    time.sleep(0.01)
            go.touch()
            outs = []
            for p in children:
                out, err = p.communicate(timeout=30)
                self.assertEqual(p.returncode, 0, err)
                outs.append(out.strip())
            wins = [o for o in outs if o == "WIN"]
            refused = [o for o in outs if o == "REFUSED"]
            other = [o for o in outs if o not in ("WIN", "REFUSED")]
            self.assertEqual(
                other, [],
                f"round {rnd}: child outcome OTHER — an infrastructure "
                f"fault (e.g. a state-write error on a loaded runner), "
                f"NOT a cap violation: {outs}")
            self.assertEqual(
                (len(wins), len(refused)),
                (1, self.RACE_CHILDREN - 1),
                f"round {rnd}: expected exactly one winner, got {outs}")
            doc = json.loads(state.read_text())
            self.assertEqual(len(doc["leases"]), 1)

    # --- S3: TTL derived from the configured run bound ---------------------

    def test_default_lease_ttl_derived_from_default_profile_bound(self):
        # R3-TTL-DRIFT-UNPROVED: DEFAULT_LEASE_TTL_S must stay DERIVED from
        # the default profile's run bound plus the grace, and equal the
        # historical baseline (120.0 + 60.0 = 180.0). If a future profile
        # change moves the bound, this fails instead of silently changing
        # every default lease lifetime.
        self.assertEqual(
            admission.DEFAULT_LEASE_TTL_S,
            profiles.DEFAULT_PROFILE.default_timeout_s
            + admission.LEASE_GRACE_S)
        self.assertEqual(admission.DEFAULT_LEASE_TTL_S, 180.0)

    def test_lease_within_run_bound_not_reclaimed_when_timeout_exceeds_default_ttl(self):
        # S3: a lease must never be considered stale while its owner pid is
        # alive and within its run bound. The long-bound run's lease
        # carries its own derived TTL (300 + grace), so a 200 s old lease
        # (older than the fixed DEFAULT_LEASE_TTL_S) is still held ->
        # refusal.
        aged = time.time() - 200.0
        self.state.write_text(json.dumps(
            [{"pid": os.getpid(), "started_at": aged,
              "decision_id": "long-bound",
              "ttl_s": 300.0 + admission.LEASE_GRACE_S}]))
        with self.assertRaises(admission.AdmissionRefused):
            admission.acquire(1, timeout_s=300.0)
        doc = json.loads(self.state.read_text())
        self.assertEqual([l["decision_id"] for l in doc["leases"]],
                         ["long-bound"])

    def test_lease_beyond_its_own_run_bound_is_reclaimed(self):
        # Boundary: a lease whose own bound was timeout_s=10 carries TTL
        # 10 + LEASE_GRACE_S (60) = 70 s. A 100 s old lease with a live
        # pid is beyond ITS OWN bound and must be reclaimed, so the new
        # run acquires.
        aged = time.time() - 100.0
        self.state.write_text(json.dumps(
            [{"pid": os.getpid(), "started_at": aged,
              "decision_id": "over-bound",
              "ttl_s": 10.0 + admission.LEASE_GRACE_S}]))
        lease = admission.acquire(1, timeout_s=10.0)
        doc = json.loads(self.state.read_text())
        self.assertEqual([l["decision_id"] for l in doc["leases"]],
                         [lease["decision_id"]])

    def test_short_bound_caller_does_not_reclaim_long_bound_live_lease(self):
        # R4-derived-ttl-reclaim-cap-violation: staleness must be judged
        # with EACH stored lease's OWN effective ttl_s, never the caller's
        # derived TTL. A long-bound lease (stored ttl_s=360, aged 200 s,
        # live owner pid) is still within its bound, so a short-bound
        # caller (timeout_s=10 -> caller ttl 70) must NOT reclaim it: the
        # cap stays held and the call refuses.
        aged = time.time() - 200.0
        self.state.write_text(json.dumps(
            [{"pid": os.getpid(), "started_at": aged,
              "decision_id": "long-bound", "ttl_s": 360.0}]))
        with self.assertRaises(admission.AdmissionRefused):
            admission.acquire(1, timeout_s=10.0)
        doc = json.loads(self.state.read_text())
        self.assertEqual([l["decision_id"] for l in doc["leases"]],
                         ["long-bound"])
        self.assertEqual(doc["refused_total"], 1)

    def test_legacy_lease_without_ttl_s_falls_back_to_default_ttl(self):
        # A legacy lease with no stored ttl_s is judged with
        # DEFAULT_LEASE_TTL_S even when the caller supplies a much larger
        # run bound: aged past the default TTL with a live pid, it is
        # reclaimed and the new run acquires.
        aged = time.time() - (admission.DEFAULT_LEASE_TTL_S + 10)
        self.state.write_text(json.dumps(
            [{"pid": os.getpid(), "started_at": aged,
              "decision_id": "legacy"}]))
        lease = admission.acquire(1, timeout_s=300.0)
        doc = json.loads(self.state.read_text())
        self.assertEqual([l["decision_id"] for l in doc["leases"]],
                         [lease["decision_id"]])

    def test_acquire_rejects_non_positive_or_non_finite_timeout(self):
        # The run bound must be a finite positive number; anything else is
        # a caller bug (ValueError), never a silently huge TTL.
        for bad in (0, -1.0, float("inf"), float("nan")):
            with self.assertRaises(ValueError):
                admission.acquire(1, timeout_s=bad)


@unittest.skipUnless(
    fcntl is not None and hasattr(fcntl, "flock") and admission._POSIX,
    "inter-process flock and pid liveness probe are POSIX")
class AdmissionConcurrentWaveTest(unittest.TestCase):
    """The flock-serialized admission holds up under REAL concurrent OS
    processes doing an acquire->hold->release wave against a small durable
    cap: six real processes race through the lease cycle and the test
    proves (1) the cap is never exceeded at any observed instant, (2) no
    read->check->write race admits past the cap (every held lease stays
    visible in the durable state until its owner releases it — a clobbered
    lease means a race admitted past the cap), (3) every lease is released
    and the state returns to baseline, and (4) the flock serialization
    actually engaged (lock file used; the deterministic contention proof —
    concurrent processes demonstrably engaging the admission path together
    — lives in test_concurrent_processes_engage_the_admission_path_together
    below, since a timing-dependent wave cannot guarantee refusals).
    """

    CAP = 2
    WORKERS = 6
    ROUNDS_PER_WORKER = 2
    HOLD_S = 0.2
    # Challengers in the deterministic contention proof: with CAP=2 the
    # holder plus the first successful challenger fill the cap, so the
    # remaining CHALLENGERS-1 MUST be refused.
    CHALLENGERS = 4

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.dir = Path(self._tmp.name)
        self.state = self.dir / "admission.json"
        env = mock.patch.dict(os.environ,
                              {admission.STATE_ENV_VAR: str(self.state)})
        env.start()
        self.addCleanup(env.stop)

    def _terminate_children(self, children):
        """Never leak worker processes when the test fails: terminate any
        child still running (e.g. one spinning in its go-file wait because
        the ready deadline fired or an earlier assertion failed), then kill
        anything that ignores SIGTERM.

        Best-effort (R3-terminate-cleanup-can-raise): this runs from a
        finally path and must NEVER raise — a cleanup failure would replace
        the real test failure (and in the wave test skip every post-wave
        assertion). Every wait is guarded: a child that exits between
        poll() and terminate() is not re-signalled, and a child that will
        not die even after SIGKILL is left for the OS to reap instead of
        letting TimeoutExpired escape and mask the underlying outcome."""
        for child in children:
            if child.poll() is None:
                try:
                    child.terminate()
                except ProcessLookupError:
                    pass  # exited between poll() and terminate()
        for child in children:
            try:
                child.wait(timeout=5)
            except subprocess.TimeoutExpired:
                child.kill()
                try:
                    child.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    pass  # unkillable: best-effort cleanup must not raise

    def _communicate_all(self, children, timeout):
        """Drain every child's pipes CONCURRENTLY and return the (out, err)
        pairs in spawn order.

        A serial communicate() loop spends the full per-child timeout on
        the first stuck child before even looking at the others (the holder
        is children[0] in the contention proof), so one hung child delays
        the failure report by the timeout of every child after it
        (R3-contention-failure-path-latency). Here every child is drained
        in its own thread with the same per-child budget, so the diagnostic
        path is bounded by the SLOWEST child, not the sum. Failure detection
        is unchanged: every child still gets the full timeout and any
        TimeoutExpired still propagates. Does not kill — cleanup stays in
        the caller's finally."""
        results = [None] * len(children)
        errors = [None] * len(children)

        def _drain(index):
            try:
                results[index] = children[index].communicate(timeout=timeout)
            except subprocess.TimeoutExpired as exc:
                errors[index] = exc

        threads = [threading.Thread(target=_drain, args=(i,))
                   for i in range(len(children))]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        for error in errors:
            if error is not None:
                raise error
        return results

    def test_real_concurrent_processes_wave_respects_cap_and_releases(self):
        # Each worker: race acquire(cap) with a bounded retry budget, hold
        # the lease for HOLD_S, then release. While holding, the worker
        # re-reads the durable state and records whether ITS OWN lease is
        # still there: under the flock serialization a held lease is only
        # ever removed by its own release, so it must still be visible.
        # A read->check->write race (no lock) clobbers concurrent leases
        # via the atomic replace, so a holder would find its own lease
        # gone — that is the cap violation this test pins.
        script = (
            "import json, os, sys, time\n"
            "from pathlib import Path\n"
            "from jev_audio import admission\n"
            "state, go = Path(sys.argv[1]), Path(sys.argv[2])\n"
            "ready, result = Path(sys.argv[3]), Path(sys.argv[4])\n"
            "cap, rounds = int(sys.argv[5]), int(sys.argv[6])\n"
            "hold_s = float(sys.argv[7])\n"
            "os.environ[admission.STATE_ENV_VAR] = str(state)\n"
            "ready.write_text('x')\n"
            "while not go.exists():\n"
            "    time.sleep(0.002)\n"
            "res = {'wins': 0, 'refusals': 0, 'errors': [],\n"
            "       'observed_max': 0, 'lost_leases': 0, 'holds': []}\n"
            "for _ in range(rounds):\n"
            "    lease = None\n"
            "    for _attempt in range(100):\n"
            "        try:\n"
            "            lease = admission.acquire(cap)\n"
            "            break\n"
            "        except admission.AdmissionRefused as exc:\n"
            "            if exc.reason != 'concurrency_cap':\n"
            "                res['errors'].append(str(exc))\n"
            "                break\n"
            "            res['refusals'] += 1\n"
            "            time.sleep(0.05)\n"
            "    if lease is None:\n"
            "        res['errors'].append('attempt budget exhausted')\n"
            "        continue\n"
            "    doc = json.loads(state.read_text())\n"
            "    res['observed_max'] = max(res['observed_max'],\n"
            "                              len(doc['leases']))\n"
            "    start = time.time()\n"
            "    time.sleep(hold_s)\n"
            "    end = time.time()\n"
            "    doc = json.loads(state.read_text())\n"
            "    if not any(l.get('decision_id') == lease['decision_id']\n"
            "               for l in doc.get('leases', [])):\n"
            "        res['lost_leases'] += 1\n"
            "    res['holds'].append([start, end])\n"
            "    admission.release(lease)\n"
            "    res['wins'] += 1\n"
            "result.write_text(json.dumps(res))\n"
        )
        children, results, ready_paths = [], [], []
        for i in range(self.WORKERS):
            go = self.dir / f"go-{i}"
            ready = self.dir / f"ready-{i}"
            result = self.dir / f"result-{i}.json"
            children.append(subprocess.Popen(
                [sys.executable, "-c", script, str(self.state), str(go),
                 str(ready), str(result), str(self.CAP),
                 str(self.ROUNDS_PER_WORKER), str(self.HOLD_S)],
                cwd=str(ROOT), stdout=subprocess.PIPE,
                stderr=subprocess.PIPE, text=True))
            results.append(result)
            ready_paths.append(ready)

        # Independent observer: sample the live lease count through the
        # public status() view for the whole wave; the cap must never be
        # exceeded at any observed instant.
        stop = threading.Event()
        observed = {"max_active": 0, "samples": 0, "errors": []}

        def _observe():
            while not stop.is_set():
                try:
                    observed["max_active"] = max(
                        observed["max_active"],
                        admission.status()["active"])
                    observed["samples"] += 1
                except Exception as exc:  # infrastructure fault, not a
                    observed["errors"].append(str(exc))  # cap violation
                time.sleep(0.005)

        observer = threading.Thread(target=_observe, daemon=True)
        observer.start()
        try:
            deadline = time.time() + 30
            for i, child in enumerate(children):
                while not ready_paths[i].exists():
                    if time.time() > deadline:
                        self.fail(f"worker {i} never signalled ready")
                    time.sleep(0.01)
                (self.dir / f"go-{i}").touch()
            for i, (out, err) in enumerate(
                    self._communicate_all(children, timeout=60)):
                self.assertEqual(children[i].returncode, 0,
                                 f"worker {i} failed: {err}")
                self.assertEqual(out, "", f"worker {i} stdout: {out}")

            # The wave is over: every worker exited. Stop the observer and
            # run ALL durable-state assertions HERE — inside the try and
            # BEFORE the finally cleanup (R3-wave-cleanup-before-lease-
            # assertions). A worker still inside its release path must
            # never be SIGTERM-killed by cleanup before the lease
            # assertions observe the state, or cleanup could manufacture
            # the exact "leases leaked past the wave" failure this test
            # exists to detect (a killed releaser leaves its lease in the
            # durable state, which the baseline check would then misread
            # as a product leak). The finally below still guarantees no
            # orphaned children on ANY failure path.
            stop.set()
            observer.join(timeout=10)

            # Per-worker outcomes: every worker won every round with no
            # infrastructure errors, never observed past the cap, and never
            # lost its own held lease from the durable state.
            all_results = []
            for i, path in enumerate(results):
                self.assertTrue(path.exists(),
                                f"worker {i} wrote no result")
                res = json.loads(path.read_text())
                all_results.append(res)
                self.assertEqual(
                    res["errors"], [],
                    f"worker {i} errors: {res['errors']}")
                self.assertEqual(
                    res["wins"], self.ROUNDS_PER_WORKER,
                    f"worker {i} did not win every round: {res}")
                self.assertLessEqual(
                    res["observed_max"], self.CAP,
                    f"worker {i} observed past the cap: {res}")
                self.assertEqual(
                    res["lost_leases"], 0,
                    f"worker {i} lost its own held lease from the durable "
                    f"state — a read->check->write race admitted past the "
                    f"cap: {res}")

            # (1) The cap is never exceeded at any observed instant: neither
            # the independent observer nor any worker's post-acquire sample.
            # The observer must have actually sampled during the wave — a
            # thread that never sampled would satisfy the bound vacuously.
            self.assertEqual(observed["errors"], [])
            self.assertGreater(
                observed["samples"], 0,
                "the observer never sampled the live lease count during the "
                "wave — the cap bound would be vacuous")
            self.assertLessEqual(
                observed["max_active"], self.CAP,
                "the live lease count exceeded the cap during the wave")

            # (2) No read->check->write race admitted past the cap: at no
            # instant were more than CAP workers simultaneously inside their
            # hold windows (a hold window is a period where the worker
            # provably holds its lease).
            events = []
            for res in all_results:
                for start, end in res["holds"]:
                    events.append((start, 1))
                    events.append((end, -1))
            events.sort()  # ties: releases (-1) sort before acquisitions (+1)
            current = peak = 0
            for _, delta in events:
                current += delta
                peak = max(peak, current)
            self.assertLessEqual(
                peak, self.CAP,
                f"{peak} workers held leases simultaneously — the cap "
                f"({self.CAP}) was exceeded under concurrency")

            # (3) Every lease was released: the durable state returns to the
            # baseline (no leaked leases) after the wave.
            doc = json.loads(self.state.read_text())
            self.assertEqual(doc["leases"], [],
                             "leases leaked past the wave")

            # (4) The flock serialization actually engaged: the acquire path
            # created the state lock file. Contention itself is proven
            # deterministically by the sibling test below — a load-dependent
            # wave can legitimately complete with zero refusals, so refusal
            # counts recorded by the workers are evidence, never an assertion.
            self.assertTrue(
                self.state.with_name(self.state.name + ".lock").is_file(),
                "the admission state lock file was never used")
        finally:
            stop.set()
            observer.join(timeout=10)
            self._terminate_children(children)

    def test_concurrent_processes_engage_the_admission_path_together(self):
        # Deterministic, load-independent contention proof. The wave above
        # races processes whose overlap depends on machine load; here the
        # overlap is FORCED by a handshake: the holder takes a lease and
        # keeps it until every challenger has attempted an acquire through
        # the same flock-serialized path, and the challengers only start
        # once the holder's lease is durable. With CAP=2 the holder plus
        # the first successful challenger fill the cap, so every remaining
        # challenger MUST be refused with concurrency_cap — the refusals
        # can only happen if the concurrent processes really engaged the
        # admission path together, and no timing assumption is involved.
        # The holder additionally observes the other live lease while it
        # still holds its own.
        held = self.dir / "held"
        release = self.dir / "release"
        holder_result = self.dir / "holder-result.json"
        challenger_results = [self.dir / f"challenger-{j}.json"
                              for j in range(self.CHALLENGERS)]
        done_files = [self.dir / f"done-{j}"
                      for j in range(self.CHALLENGERS)]

        holder_script = (
            "import json, os, sys, time\n"
            "from pathlib import Path\n"
            "from jev_audio import admission\n"
            "state, held, release, result = (\n"
            "    Path(sys.argv[1]), Path(sys.argv[2]), Path(sys.argv[3]),\n"
            "    Path(sys.argv[4]))\n"
            "done = [Path(p) for p in sys.argv[5].split(',')]\n"
            "cap = int(sys.argv[6])\n"
            "os.environ[admission.STATE_ENV_VAR] = str(state)\n"
            "lease = admission.acquire(cap)\n"
            "held.write_text('x')\n"
            "deadline = time.time() + 30\n"
            "while not all(d.exists() for d in done):\n"
            "    if time.time() > deadline:\n"
            "        # Release before bailing out: a holder that exits (or"
            "        # is killed) while still holding its lease would leave"
            "        # a dangling lease in the durable state that the final"
            "        # leases == [] check could misread as a product leak"
            "        # (R3-contention-cleanup-order). release() is"
            "        # best-effort and never raises.\n"
            "        admission.release(lease)\n"
            "        result.write_text(json.dumps({'error': 'challengers "
            "never finished'}))\n"
            "        sys.exit(1)\n"
            "    time.sleep(0.005)\n"
            "doc = json.loads(state.read_text())\n"
            "leases = doc.get('leases', [])\n"
            "result.write_text(json.dumps({\n"
            "    'acquired': True,\n"
            "    'own_lease_visible': any(\n"
            "        l.get('decision_id') == lease['decision_id']\n"
            "        for l in leases),\n"
            "    'other_live_leases': sum(\n"
            "        1 for l in leases\n"
            "        if l.get('decision_id') != lease['decision_id'])}))\n"
            "release.write_text('x')\n"
            "admission.release(lease)\n"
        )
        challenger_script = (
            "import json, os, sys, time\n"
            "from pathlib import Path\n"
            "from jev_audio import admission\n"
            "state, held, release, done, result = (\n"
            "    Path(sys.argv[1]), Path(sys.argv[2]), Path(sys.argv[3]),\n"
            "    Path(sys.argv[4]), Path(sys.argv[5]))\n"
            "cap = int(sys.argv[6])\n"
            "os.environ[admission.STATE_ENV_VAR] = str(state)\n"
            "deadline = time.time() + 30\n"
            "while not held.exists():\n"
            "    if time.time() > deadline:\n"
            "        result.write_text(json.dumps({'error': 'holder never "
            "signalled'}))\n"
            "        sys.exit(1)\n"
            "    time.sleep(0.002)\n"
            "res = {'acquired': False, 'refused_reason': None, 'errors': []}\n"
            "lease = None\n"
            "try:\n"
            "    lease = admission.acquire(cap)\n"
            "    res['acquired'] = True\n"
            "except admission.AdmissionRefused as exc:\n"
            "    res['refused_reason'] = exc.reason\n"
            "    if exc.reason != 'concurrency_cap':\n"
            "        res['errors'].append(str(exc))\n"
            "done.write_text('x')\n"
            "# Keep a won lease until the holder releases, so the cap stays\n"
            "# filled for every challenger attempt (the deterministic part\n"
            "# of the proof).\n"
            "deadline = time.time() + 30\n"
            "while not release.exists():\n"
            "    if time.time() > deadline:\n"
            "        res['errors'].append('holder never released')\n"
            "        break\n"
            "    time.sleep(0.005)\n"
            "if lease is not None:\n"
            "    admission.release(lease)\n"
            "result.write_text(json.dumps(res))\n"
        )
        done_arg = ",".join(str(p) for p in done_files)
        children = [subprocess.Popen(
            [sys.executable, "-c", holder_script, str(self.state),
             str(held), str(release), str(holder_result), done_arg,
             str(self.CAP)],
            cwd=str(ROOT), stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True)]
        for j in range(self.CHALLENGERS):
            children.append(subprocess.Popen(
                [sys.executable, "-c", challenger_script, str(self.state),
                 str(held), str(release), str(done_files[j]),
                 str(challenger_results[j]), str(self.CAP)],
                cwd=str(ROOT), stdout=subprocess.PIPE,
                stderr=subprocess.PIPE, text=True))
        try:
            for i, (out, err) in enumerate(
                    self._communicate_all(children, timeout=60)):
                self.assertEqual(
                    children[i].returncode, 0,
                    f"contention worker {i} failed: {err}")
                self.assertEqual(
                    out, "", f"contention worker {i} stdout: {out}")

            # All assertions run HERE — inside the try and BEFORE the
            # finally cleanup (R3-contention-cleanup-order): the final
            # leases == [] check must observe the state before any forced
            # cleanup can kill a releasing holder or challenger, or cleanup
            # could leave a dangling lease the check misreads as a product
            # leak. The finally still guarantees no orphaned children on
            # any failure path.
            holder = json.loads(holder_result.read_text())
            self.assertTrue(
                holder["acquired"], f"holder did not acquire: {holder}")
            self.assertTrue(
                holder["own_lease_visible"],
                "the holder lost its own lease during the contention "
                f"proof: {holder}")
            self.assertGreaterEqual(
                holder["other_live_leases"], 1,
                "the holder never observed another live lease while "
                "holding its own — the concurrent processes did not "
                f"engage together: {holder}")

            acquired = refused = 0
            for j, path in enumerate(challenger_results):
                self.assertTrue(path.exists(),
                                f"challenger {j} wrote no result")
                res = json.loads(path.read_text())
                self.assertEqual(res["errors"], [],
                                 f"challenger {j} errors: {res['errors']}")
                # R3-refusal-reason-contract-unasserted: the refusal
                # reason is a FIRST-CLASS observable, asserted here per
                # challenger and INDEPENDENT of the aggregate counts below.
                # The challengers capture exc.reason into refused_reason;
                # every challenger that did not acquire was refused, and
                # EVERY refusal must carry concurrency_cap directly (not
                # merely via the errors list / refused count).
                if not res["acquired"]:
                    self.assertEqual(
                        res["refused_reason"], "concurrency_cap",
                        f"challenger {j} refused for the wrong reason: "
                        f"{res}")
                if res["acquired"]:
                    acquired += 1
                else:
                    refused += 1
            self.assertEqual(
                acquired, 1,
                "exactly one challenger may join the holder at CAP=2: "
                f"{acquired} acquired")
            self.assertEqual(
                refused, self.CHALLENGERS - 1,
                "with the cap filled by holder + one challenger, the "
                f"other {self.CHALLENGERS - 1} challengers must be "
                f"refused; got {refused}")

            # The forced refusals are durable: the counter recorded them
            # and no lease leaked past the proof.
            doc = json.loads(self.state.read_text())
            self.assertGreaterEqual(
                doc["refused_total"], self.CHALLENGERS - 1,
                "the durable refusal counter missed the forced refusals")
            self.assertEqual(doc["leases"], [],
                             "leases leaked past the contention proof")
        finally:
            self._terminate_children(children)


@unittest.skipUnless(
    fcntl is not None and hasattr(fcntl, "flock") and admission._POSIX,
    "inter-process flock and pid liveness probe are POSIX")
class AdmissionLockWaitTest(unittest.TestCase):
    """R4-admission-lock-wait-unbounded: the state lock wait is BOUNDED.
    While another holder keeps the lock, acquire() refuses with the typed
    AdmissionRefused(reason="lock_timeout") instead of blocking forever;
    the runtime is never started (the CLI keeps its exit-5 refusal path).
    """

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.dir = Path(self._tmp.name)
        self.state = self.dir / "admission.json"
        env = mock.patch.dict(os.environ,
                              {admission.STATE_ENV_VAR: str(self.state)})
        env.start()
        self.addCleanup(env.stop)
        self.wav = self.dir / "ok.wav"
        with wave.open(str(self.wav), "wb") as w:
            w.setnchannels(1)
            w.setsampwidth(2)
            w.setframerate(16000)
            w.writeframes(b"\x00\x00" * 160)

    def test_lock_timeout_refuses_with_typed_reason(self):
        # Hold the state lock externally; acquire() must give up after the
        # bounded wait and raise AdmissionRefused with reason lock_timeout.
        lock_path = self.state.with_name(self.state.name + ".lock")
        fd = os.open(str(lock_path), os.O_CREAT | os.O_RDWR, 0o644)
        fcntl.flock(fd, fcntl.LOCK_EX)
        try:
            with mock.patch.object(admission, "LOCK_WAIT_S", 0.2):
                t0 = time.monotonic()
                with self.assertRaises(admission.AdmissionRefused) as ctx:
                    admission.acquire(1)
                elapsed = time.monotonic() - t0
            self.assertEqual(ctx.exception.reason, "lock_timeout")
            self.assertLess(elapsed, 5.0,
                            "the bounded wait must not block indefinitely")
            # A lock_timeout refusal writes no lease and no state file.
            self.assertFalse(self.state.exists())
        finally:
            fcntl.flock(fd, fcntl.LOCK_UN)
            os.close(fd)

    def test_cli_lock_timeout_exits_5_without_starting_runtime(self):
        # The CLI keeps its exit-5 refusal-receipt path on a lock timeout:
        # the receipt records admission.refused with reason lock_timeout
        # and the runtime is never started.
        lock_path = self.state.with_name(self.state.name + ".lock")
        fd = os.open(str(lock_path), os.O_CREAT | os.O_RDWR, 0o644)
        fcntl.flock(fd, fcntl.LOCK_EX)
        try:
            stub = self.dir / "stub-runtime"
            stub.write_text(
                f"#!{sys.executable}\nprint('runtime must not run')\n")
            stub.chmod(0o755)
            receipt = self.dir / "r.json"
            env = {**os.environ,
                   admission.STATE_ENV_VAR: str(self.state)}
            script = (
                "import sys\n"
                "from unittest import mock\n"
                "from jev_audio import admission, cli\n"
                "with mock.patch.object(admission, 'LOCK_WAIT_S', 0.2), "
                "mock.patch.object(cli.subprocess, 'Popen') as popen:\n"
                "    code = cli.main(['decide', '--schema', 'noul',"
                " '--question', 'Q?', '--audio',"
                f" {str(self.wav)!r}, '--receipt', {str(receipt)!r}])\n"
                "    popen.assert_not_called()\n"
                "sys.exit(code)\n"
            )
            p = subprocess.run([sys.executable, "-c", script],
                               cwd=str(ROOT), env=env, capture_output=True,
                               text=True, timeout=60)
            self.assertEqual(p.returncode, 5, p.stderr)
            doc = json.loads(receipt.read_text())
            self.assertEqual(doc["exit_status"], 5)
            self.assertIsNone(doc["decision"])
            self.assertTrue(doc["admission"]["refused"])
            self.assertEqual(doc["admission"]["reason"], "lock_timeout")
            self.assertIn("lock", p.stderr.lower())
            self.assertNotIn("Traceback", p.stderr)
        finally:
            fcntl.flock(fd, fcntl.LOCK_UN)
            os.close(fd)

    def test_acquire_retries_until_lock_released(self):
        # R3-lock-retry-success-path-untested: the bounded wait RETRIES on
        # contention; a holder that releases before the deadline lets
        # acquire() succeed with a lease instead of refusing.
        lock_path = self.state.with_name(self.state.name + ".lock")
        fd = os.open(str(lock_path), os.O_CREAT | os.O_RDWR, 0o644)
        fcntl.flock(fd, fcntl.LOCK_EX)
        result = []

        def _worker():
            result.append(admission.acquire(1))

        t = threading.Thread(target=_worker, daemon=True)
        t.start()
        # The holder releases well within LOCK_WAIT_S (10 s default).
        time.sleep(0.3)
        fcntl.flock(fd, fcntl.LOCK_UN)
        os.close(fd)
        t.join(timeout=10)
        self.assertFalse(t.is_alive(), "acquire() never completed")
        self.assertEqual(len(result), 1)
        self.assertEqual(result[0]["pid"], os.getpid())
        doc = json.loads(self.state.read_text())
        self.assertEqual([l["decision_id"] for l in doc["leases"]],
                         [result[0]["decision_id"]])

    def test_non_contention_oserror_propagates_immediately(self):
        # R2-lock-wait-broad-oserror-mislabel: only lock contention
        # (flock LOCK_NB raising BlockingIOError / EWOULDBLOCK) is
        # retried; any other OSError from flock re-raises immediately
        # with its real cause — never burned through the bounded wait and
        # mislabelled a lock_timeout refusal.
        import errno as _errno
        lock_path = self.state.with_name(self.state.name + ".lock")
        fd = os.open(str(lock_path), os.O_CREAT | os.O_RDWR, 0o644)
        try:
            with mock.patch.object(
                    admission.fcntl, "flock",
                    side_effect=OSError(_errno.EBADF, "bad descriptor")), \
                    mock.patch.object(admission, "LOCK_WAIT_S", 0.2):
                t0 = time.monotonic()
                with self.assertRaises(OSError) as ctx:
                    admission.acquire(1)
                elapsed = time.monotonic() - t0
            self.assertEqual(ctx.exception.errno, _errno.EBADF)
            self.assertNotIsInstance(ctx.exception,
                                    admission.AdmissionRefused)
            self.assertLess(elapsed, 1.0,
                            "non-contention errors must not wait out the "
                            "bounded lock wait")
        finally:
            os.close(fd)

    def test_release_swallows_lock_timeout(self):
        # R3-release-lock-timeout-new-exception: release() is best-effort
        # cleanup from a finally path — a lock timeout there must NOT
        # raise AdmissionRefused (the typed lock_timeout refusal stays
        # acquire-only semantics).
        lock_path = self.state.with_name(self.state.name + ".lock")
        fd = os.open(str(lock_path), os.O_CREAT | os.O_RDWR, 0o644)
        fcntl.flock(fd, fcntl.LOCK_EX)
        lease = {"pid": os.getpid(), "started_at": time.time(),
                 "decision_id": "held-by-other"}
        try:
            with mock.patch.object(admission, "LOCK_WAIT_S", 0.2):
                # Must return without raising, even though the lock is
                # held and the bounded wait expires.
                admission.release(lease, state_file=self.state)
        finally:
            fcntl.flock(fd, fcntl.LOCK_UN)
            os.close(fd)

    def test_lock_timeout_message_single_source(self):
        # R2-duplicated-refusal-message: the operator-facing lock_timeout
        # refusal text is the typed exception's own message (str(e)), not
        # a rebuilt copy in cli.py.
        lock_path = self.state.with_name(self.state.name + ".lock")
        fd = os.open(str(lock_path), os.O_CREAT | os.O_RDWR, 0o644)
        fcntl.flock(fd, fcntl.LOCK_EX)
        try:
            stub = self.dir / "stub-runtime"
            stub.write_text(f"#!{sys.executable}\nprint('no')\n")
            stub.chmod(0o755)
            with mock.patch.object(admission, "LOCK_WAIT_S", 0.2), \
                    mock.patch.object(pins, "RUNTIME_CLI", stub), \
                    mock.patch.object(cli.subprocess, "Popen") as popen:
                err = io.StringIO()
                with contextlib.redirect_stderr(err):
                    code = cli.main(["decide", "--schema", "noul",
                                     "--question", "Q?",
                                     "--audio", str(self.wav)])
                refusal = admission.AdmissionRefused(
                    None, None, reason="lock_timeout")
            self.assertEqual(code, 5)
            popen.assert_not_called()
            self.assertIn(f"admission refused: {refusal}; runtime not "
                          f"started", err.getvalue())
        finally:
            fcntl.flock(fd, fcntl.LOCK_UN)
            os.close(fd)


class LeaseTtlObservabilityTest(unittest.TestCase):
    """R4-lease-ttl-no-observability: every lease record carries its
    EFFECTIVE ttl_s (the value used for staleness), additive in the state
    file, so an operator inspecting admission.json can tell a 120 s-bounded
    lease from a multi-hour one."""

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.dir = Path(self._tmp.name)
        self.state = self.dir / "admission.json"
        env = mock.patch.dict(os.environ,
                              {admission.STATE_ENV_VAR: str(self.state)})
        env.start()
        self.addCleanup(env.stop)

    def test_lease_record_carries_default_ttl(self):
        lease = admission.acquire(1)
        doc = json.loads(self.state.read_text())
        self.assertEqual(doc["leases"][0]["ttl_s"],
                         admission.DEFAULT_LEASE_TTL_S)
        self.assertEqual(lease["ttl_s"], admission.DEFAULT_LEASE_TTL_S)

    def test_lease_record_carries_derived_ttl_from_run_bound(self):
        # With timeout_s=300 the effective TTL is 300 + LEASE_GRACE_S, and
        # the record carries exactly that derived value.
        lease = admission.acquire(1, timeout_s=300.0)
        doc = json.loads(self.state.read_text())
        expected = 300.0 + admission.LEASE_GRACE_S
        self.assertEqual(doc["leases"][0]["ttl_s"], expected)
        self.assertEqual(lease["ttl_s"], expected)


if __name__ == "__main__":
    unittest.main()