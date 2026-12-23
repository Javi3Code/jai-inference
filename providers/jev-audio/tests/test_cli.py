"""CLI surface tests (T3): doctor/capabilities read-only views, exit-status
propagation from the pinned runtime, and one real one-shot decide.

Runs against the installed pinned runtime on this host (T1 spike install);
skips cleanly if the install is absent so the suite stays portable.
"""
import contextlib
import io
import json
import os
import resource
import signal
import subprocess
import sys
import tempfile
import time
import types
import unittest
import wave
from pathlib import Path
from unittest import mock

from jev_audio import admission, cli, doctor, pins, profiles

ROOT = Path(__file__).resolve().parents[1]
CLI = [sys.executable, "-m", "jev_audio"]


def run_cli(*args, cwd=ROOT):
    return subprocess.run(CLI + list(args), cwd=str(cwd),
                          capture_output=True, text=True, timeout=120)


def runtime_installed():
    return pins.RUNTIME_CLI.exists() and pins.MODEL_DIR.is_dir()


@unittest.skipUnless(runtime_installed(), "pinned jev runtime not installed")
class DoctorCapabilities(unittest.TestCase):
    def test_doctor_exit0_and_json(self):
        p = run_cli("doctor")
        self.assertEqual(p.returncode, 0, p.stderr)
        doc = json.loads(p.stdout)
        self.assertEqual(doc["status"], "ok")
        self.assertTrue(doc["checks"]["runtime_sha_match"])
        self.assertTrue(doc["checks"]["tokenizers_pin_ok"])
        self.assertTrue(doc["checks"]["checkpoint_size_ok"])

    def test_doctor_is_read_only(self):
        before = sorted(os.listdir(pins.MODEL_DIR))
        p = run_cli("doctor")
        self.assertEqual(p.returncode, 0, p.stderr)
        after = sorted(os.listdir(pins.MODEL_DIR))
        self.assertEqual(before, after)

    def test_capabilities_lists_schemas(self):
        p = run_cli("capabilities")
        self.assertEqual(p.returncode, 0, p.stderr)
        doc = json.loads(p.stdout)
        self.assertEqual(sorted(doc["schemas"]), ["choice", "noul", "score"])
        self.assertEqual(doc["schemas"]["choice"]["max_labels"], 64)
        self.assertIn("wav mono 16 kHz", doc["input"]["format"])
        self.assertTrue(any("licence" in c.lower() or "non-commercial"
                            in c.lower() for c in doc["caveats"]))


@unittest.skipUnless(runtime_installed(), "pinned jev runtime not installed")
class ExitStatusPropagation(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.dir = Path(self._tmp.name)

    def test_missing_audio_is_validation_error(self):
        # The wrapper validates input before spawning the runtime: a missing
        # file exits 2 and records no receipt (the run never happened).
        receipt = self.dir / "r.json"
        p = run_cli("decide", "--schema", "noul", "--question", "Q?",
                    "--audio", str(self.dir / "nope.wav"),
                    "--receipt", str(receipt))
        self.assertEqual(p.returncode, 2)
        self.assertFalse(receipt.exists())

    def test_score_values_on_noul_exits_2(self):
        # R3-silent-score-values: an explicit --score-values on noul must be
        # refused locally (exit 2, named error), never silently dropped.
        import wave as _wave
        wav = self.dir / "ok.wav"
        with _wave.open(str(wav), "wb") as w:
            w.setnchannels(1)
            w.setsampwidth(2)
            w.setframerate(16000)
            w.writeframes(b"\x00\x00" * 160)
        for bad_schema in ("noul", "choice"):
            extra = (["--labels", "a,b"] if bad_schema == "choice" else [])
            p = run_cli("decide", "--schema", bad_schema, "--question", "Q?",
                        "--score-values", "1,2,3", "--audio", str(wav), *extra)
            self.assertEqual(p.returncode, 2, f"{bad_schema}: {p.stderr}")
            self.assertIn("score-values", p.stderr)

    def test_runtime_failure_propagates_exit_status(self):
        # A valid mono 16 kHz wav with zero frames passes the wrapper's
        # format check but the runtime rejects it ("Decoded empty audio");
        # the wrapper must propagate the runtime exit status and still
        # record the failed run in the receipt.
        empty = self.dir / "empty.wav"
        import wave as _wave
        with _wave.open(str(empty), "wb") as w:
            w.setnchannels(1)
            w.setsampwidth(2)
            w.setframerate(16000)
            w.setnframes(0)
        receipt = self.dir / "r.json"
        p = run_cli("decide", "--schema", "noul", "--question", "Q?",
                    "--audio", str(empty), "--receipt", str(receipt))
        self.assertNotEqual(p.returncode, 0)
        self.assertTrue(receipt.exists(), "receipt must record the failed run")
        doc = json.loads(receipt.read_text())
        self.assertNotEqual(doc["exit_status"], 0)
        self.assertEqual(doc["exit_status"], p.returncode)
        self.assertIsNone(doc["decision"])

    def test_invalid_schema_exits_2_without_receipt(self):
        receipt = self.dir / "r.json"
        p = run_cli("decide", "--schema", "choice", "--question", "Q?",
                    "--labels", "only", "--audio", str(self.dir / "x.wav"),
                    "--receipt", str(receipt))
        self.assertEqual(p.returncode, 2)
        self.assertFalse(receipt.exists())

    def test_non_wav_input_rejected(self):
        bad = self.dir / "bad.txt"
        bad.write_text("not audio")
        p = run_cli("decide", "--schema", "noul", "--question", "Q?",
                    "--audio", str(bad))
        self.assertEqual(p.returncode, 2)


@unittest.skipUnless(runtime_installed(), "pinned jev runtime not installed")
class OneShotDecide(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.dir = Path(self._tmp.name)
        self.wav = self.dir / "tone.wav"
        import math
        import struct
        with wave.open(str(self.wav), "wb") as w:
            w.setnchannels(1)
            w.setsampwidth(2)
            w.setframerate(16000)
            frames = b"".join(
                struct.pack("<h", int(8000 * math.sin(2 * math.pi * 440 * i
                                                       / 16000)))
                for i in range(16000))
            w.writeframes(frames)

    def test_noul_decide_writes_receipt(self):
        receipt = self.dir / "receipt.json"
        p = run_cli("decide", "--schema", "noul",
                    "--question", "Is there human speech in audio_0?",
                    "--audio", str(self.wav), "--receipt", str(receipt))
        self.assertEqual(p.returncode, 0, p.stderr)
        decision = json.loads(p.stdout)
        self.assertEqual(decision["answer"]["type"], "noul")
        self.assertTrue(receipt.exists())
        doc = json.loads(receipt.read_text())
        for field in ("checkpoint", "runtime", "input", "schema", "decision",
                      "exit_status", "latency_ms", "peak_memory"):
            self.assertIn(field, doc)
        self.assertEqual(doc["exit_status"], 0)
        self.assertEqual(doc["runtime"]["git_sha"], pins.RUNTIME_SHA)
        self.assertEqual(doc["checkpoint"]["revision_sha"], pins.CHECKPOINT_SHA)
        self.assertGreater(doc["latency_ms"], 0)

    def test_choice_decide(self):
        p = run_cli("decide", "--schema", "choice",
                    "--question", "What language is spoken in audio_0?",
                    "--labels", "Spanish,English,French,German",
                    "--audio", str(self.wav))
        self.assertEqual(p.returncode, 0, p.stderr)
        decision = json.loads(p.stdout)
        self.assertEqual(decision["answer"]["type"], "choice")
        self.assertIn("probabilities", decision["answer"])

    def test_score_decide(self):
        p = run_cli("decide", "--schema", "score",
                    "--question", "Rate the speech quality.",
                    "--labels", "Very poor,Poor,Fair,Good,Excellent",
                    "--score-values", "1,2,3,4,5",
                    "--audio", str(self.wav))
        self.assertEqual(p.returncode, 0, p.stderr)
        decision = json.loads(p.stdout)
        self.assertEqual(decision["answer"]["type"], "score")


class StubRuntimeDecide(unittest.TestCase):
    """Always-run decide tests against a stub runtime (no pinned MLX needed).

    Covers the post-review findings: bounded runtime timeout
    (R3-no-runtime-timeout / R4-002), non-fatal receipt write
    (R3-receipt-write-order / R4-001), a receipt on the malformed-output
    path (R4-004), and the process-group kill on timeout
    (R4-timeout-group-kill).
    """

    GOOD = ('import json\n'
            'print(json.dumps({"answers": {"q1": '
            '{"type": "noul", "noul": 0.98}}}))\n')

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.dir = Path(self._tmp.name)
        # Hermetic admission state: in-process decide runs must not take
        # leases in the real data dir (a real decide running concurrently
        # would be refused by the cap, and the suite would pollute it).
        env = mock.patch.dict(os.environ,
                              {admission.STATE_ENV_VAR:
                               str(self.dir / "admission.json")})
        env.start()
        self.addCleanup(env.stop)
        self.wav = self.dir / "ok.wav"
        with wave.open(str(self.wav), "wb") as w:
            w.setnchannels(1)
            w.setsampwidth(2)
            w.setframerate(16000)
            w.writeframes(b"\x00\x00" * 160)

    def _stub(self, body):
        stub = self.dir / "stub-runtime"
        stub.write_text(f"#!{sys.executable}\n{body}")
        stub.chmod(0o755)
        return stub

    def _run(self, runtime_body, *args, schema="noul"):
        stub = self._stub(runtime_body)
        with mock.patch.object(pins, "RUNTIME_CLI", stub):
            out, err = io.StringIO(), io.StringIO()
            with contextlib.redirect_stdout(out), \
                    contextlib.redirect_stderr(err):
                code = cli.main(["decide", "--schema", schema,
                                 "--question", "Q?",
                                 "--audio", str(self.wav), *args])
        return code, out.getvalue(), err.getvalue()

    def test_happy_path_stdout_decision_and_receipt(self):
        # PRESERVE: the success contract — stdout carries the decision JSON,
        # the receipt file is written, stderr names the receipt path.
        receipt = self.dir / "r.json"
        code, out, err = self._run(self.GOOD, "--receipt", str(receipt))
        self.assertEqual(code, 0, err)
        decision = json.loads(out)
        self.assertEqual(decision["answer"]["noul"], 0.98)
        self.assertTrue(receipt.exists())
        doc = json.loads(receipt.read_text())
        self.assertEqual(doc["exit_status"], 0)
        self.assertIn("receipt:", err)

    def test_decide_long_timeout_does_not_reclaim_live_lease(self):
        # S3 under per-lease TTL semantics: a live long-bound lease is
        # NOT reclaimed. The seeded lease carries its own derived TTL
        # (300 + grace, matching the --timeout 300 run bound), so even
        # though its age exceeds the fixed 180 s default TTL, a decide
        # with --timeout 300 is refused (exit 5) and the lease survives
        # untouched — staleness is judged with the lease's own ttl_s,
        # never the caller's (R4-derived-ttl-reclaim-cap-violation).
        aged = time.time() - 200.0
        state = self.dir / "admission.json"
        state.write_text(json.dumps(
            [{"pid": os.getpid(), "started_at": aged,
              "decision_id": "long-bound",
              "ttl_s": 300.0 + admission.LEASE_GRACE_S}]))
        code, out, err = self._run(self.GOOD, "--timeout", "300")
        self.assertEqual(code, 5, err)
        doc = json.loads(state.read_text())
        self.assertEqual([l["decision_id"] for l in doc["leases"]],
                         ["long-bound"])

    def test_concurrent_decide_processes_exactly_one_runs(self):
        # S2: five real processes race `decide` against cap 1 (start-file
        # barrier). Exactly one runs to completion (exit 0, decision on
        # stdout); the others take the refusal path (exit 5, runtime never
        # started for them). Without the inter-process lock two children
        # can both pass the cap check and both run.
        stub = self._stub(
            "import time\n"
            "time.sleep(0.4)\n"
            "print('{\"answers\": {\"q1\": {\"type\": \"noul\", "
            "\"noul\": 0.9}}}')\n")
        state = self.dir / "admission.json"
        go = self.dir / "go"
        ready = self.dir / "ready"
        script = (
            "import sys, time\n"
            "from pathlib import Path\n"
            "from unittest import mock\n"
            "from jev_audio import cli, pins\n"
            f"stub = {str(stub)!r}\n"
            "go, ready = Path(sys.argv[1]), Path(sys.argv[2])\n"
            "ready.write_text('x')\n"
            "while not go.exists():\n"
            "    time.sleep(0.002)\n"
            "with mock.patch.object(pins, 'RUNTIME_CLI', stub):\n"
            "    sys.exit(cli.main(['decide', '--schema', 'noul',"
            " '--question', 'Q?', '--audio',"
            f" {str(self.wav)!r}, '--timeout', '30']))\n"
        )
        env = {**os.environ, admission.STATE_ENV_VAR: str(state)}
        children = [
            subprocess.Popen(
                [sys.executable, "-c", script, str(go), str(ready)],
                cwd=str(ROOT), stdout=subprocess.PIPE,
                stderr=subprocess.PIPE, text=True, env=env)
            for _ in range(5)]
        deadline = time.time() + 60
        for _ in children:
            while not ready.exists():
                if time.time() > deadline:
                    self.fail("decide child never signalled ready")
                time.sleep(0.01)
        go.touch()
        codes = []
        for p in children:
            out, err = p.communicate(timeout=120)
            codes.append(p.returncode)
        # Classify child outcomes: WIN (exit 0) / REFUSED (exit 5) /
        # OTHER. OTHER must be zero — an unexpected exit code is an
        # infrastructure fault (e.g. a state-write error on a loaded
        # runner), NOT a cap violation, and must not be misreported as
        # one.
        wins = [c for c in codes if c == 0]
        refused = [c for c in codes if c == 5]
        other = [c for c in codes if c not in (0, 5)]
        self.assertEqual(
            other, [],
            f"child outcome OTHER — an infrastructure fault (not a cap "
            f"violation), got codes {codes}")
        self.assertEqual(
            (len(wins), len(refused)), (1, 4),
            f"expected exactly one run (exit 0) and four refusals "
            f"(exit 5), got {codes}")
        doc = json.loads(state.read_text())
        # The winner released its lease in its finally path.
        self.assertEqual(doc["leases"], [])
        self.assertEqual(doc["refused_total"], 4)

    def test_runtime_timeout_exits_4_with_receipt(self):
        # R3-no-runtime-timeout: a hung runtime must not block forever; the
        # wrapper bounds the child, exits non-zero, and records the timeout.
        receipt = self.dir / "r.json"
        code, out, err = self._run(
            "import time\ntime.sleep(30)\n",
            "--receipt", str(receipt), "--timeout", "0.5")
        self.assertEqual(code, 4, err)
        self.assertEqual(out, "")
        self.assertIn("timeout", err.lower())
        doc = json.loads(receipt.read_text())
        self.assertEqual(doc["exit_status"], 4)
        self.assertTrue(doc["timeout"]["exceeded"])
        self.assertEqual(doc["timeout"]["limit_s"], 0.5)
        self.assertIsNone(doc["decision"])

    def test_timeout_kills_spawned_descendants(self):
        # R4-timeout-group-kill: subprocess.run(timeout=) kills only the
        # direct child; a runtime that forks a descendant would leave it
        # running after the timeout. The wrapper must kill the child's
        # whole process group (TERM, then KILL after a short grace).
        pidfile = self.dir / "grandchild.pid"
        body = (
            "import os, time\n"
            "pid = os.fork()\n"
            "if pid == 0:\n"
            "    time.sleep(300)\n"
            "    os._exit(0)\n"
            f"open({str(pidfile)!r}, 'w').write(str(pid))\n"
            "time.sleep(300)\n"
        )

        def _reap_leftover():
            # If the grandchild survived (a regression), do not leave it
            # running after the test.
            try:
                gpid = int(pidfile.read_text())
            except (OSError, ValueError):
                return
            try:
                os.kill(gpid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass

        self.addCleanup(_reap_leftover)
        receipt = self.dir / "r.json"
        code, out, err = self._run(body, "--receipt", str(receipt),
                                   "--timeout", "0.5")
        self.assertEqual(code, 4, err)
        self.assertEqual(out, "")
        doc = json.loads(receipt.read_text())
        self.assertTrue(doc["timeout"]["exceeded"])
        # The stub records the grandchild pid before sleeping; wait for it
        # (bounded), then require the grandchild to be gone within a
        # bounded time after the timeout fired.
        deadline = time.time() + 5.0
        gpid = None
        while time.time() < deadline and gpid is None:
            try:
                gpid = int(pidfile.read_text())
            except (OSError, ValueError):
                time.sleep(0.05)
        self.assertIsNotNone(gpid, "stub never recorded the grandchild pid")
        deadline = time.time() + 5.0
        alive = True
        while time.time() < deadline:
            try:
                os.kill(gpid, 0)
            except ProcessLookupError:
                alive = False
                break
            time.sleep(0.1)
        self.assertFalse(alive,
                         f"forked grandchild {gpid} survived the timeout kill")

    def test_timeout_must_be_positive(self):
        # R3-timeout-zero-receipt-limit: a timeout validation failure must
        # not write a receipt (the no-receipt-on-validation-failure contract).
        rpath = self.dir / "r.json"
        code, out, err = self._run(self.GOOD, "--timeout", "0",
                                   "--receipt", str(rpath))
        self.assertEqual(code, 2)
        self.assertIn("timeout", err.lower())
        self.assertFalse(rpath.exists(),
                         "timeout validation failure must write no receipt")

    def test_timeout_default_from_active_profile(self):
        # odd T1 / S1: with no --timeout the bound comes from the ACTIVE
        # profile's default_timeout_s (default profile: today's 120 s).
        receipt = self.dir / "r.json"
        code, out, err = self._run(self.GOOD, "--receipt", str(receipt))
        self.assertEqual(code, 0, err)
        doc = json.loads(receipt.read_text())
        self.assertEqual(doc["timeout"]["limit_s"],
                         profiles.DEFAULT_PROFILE.default_timeout_s)

    def test_timeout_default_follows_env_profile(self):
        # The core reads the active profile, not a hardcoded constant: an
        # env-selected profile with a different default_timeout_s bounds
        # the runtime child accordingly (no --timeout passed).
        fixture = profiles.RuntimeProfile(
            name="fixture",
            runtime_package="stub-runtime",
            runtime_version="9.9.9",
            runtime_sha="f" * 40,
            tokenizers_pin=">=0.20.0,<1.0",
            checkpoint_repo="example/fixture-model",
            checkpoint_sha="e" * 40,
            checkpoint_part1_bytes=42,
            required_channels=1,
            required_sample_rate=16000,
            required_sample_width=2,
            default_timeout_s=7.5,
        )
        receipt = self.dir / "r.json"
        with mock.patch.dict(profiles.PROFILES, {"fixture": fixture}), \
                mock.patch.dict(os.environ,
                                {profiles.PROFILE_ENV_VAR: "fixture"}):
            code, out, err = self._run(self.GOOD, "--receipt", str(receipt))
        self.assertEqual(code, 0, err)
        doc = json.loads(receipt.read_text())
        self.assertEqual(doc["timeout"]["limit_s"], 7.5)
        # The receipt identity follows the active profile too.
        self.assertEqual(doc["model_identity"],
                         "jev-audio+example/fixture-model@" + "e" * 40)

    def test_malformed_runtime_output_exits_3_with_receipt(self):
        # R4-004: runtime exit 0 with unparseable stdout still records a
        # receipt — a failed decision leaves an observability record.
        receipt = self.dir / "r.json"
        code, out, err = self._run("print('not json')\n",
                                   "--receipt", str(receipt))
        self.assertEqual(code, 3, err)
        self.assertEqual(out, "")
        self.assertTrue(receipt.exists(),
                        "malformed output must still record a receipt")
        doc = json.loads(receipt.read_text())
        self.assertEqual(doc["exit_status"], 3)
        self.assertIsNone(doc["decision"])
        self.assertFalse(doc["timeout"]["exceeded"])

    def test_missing_answers_key_exits_3_with_receipt(self):
        receipt = self.dir / "r.json"
        code, out, err = self._run(
            "import json\nprint(json.dumps({'answers': {}}))\n",
            "--receipt", str(receipt))
        self.assertEqual(code, 3, err)
        doc = json.loads(receipt.read_text())
        self.assertEqual(doc["exit_status"], 3)
        self.assertIsNone(doc["decision"])

    def test_unwritable_receipt_path_does_not_lose_decision(self):
        # R3-receipt-write-order: a receipt-path error must never lose the
        # already-computed decision on stdout.
        missing_parent = self.dir / "no" / "such" / "r.json"
        code, out, err = self._run(self.GOOD, "--receipt",
                                   str(missing_parent))
        self.assertEqual(code, 0, err)
        self.assertNotIn("Traceback", err)
        decision = json.loads(out)
        self.assertEqual(decision["answer"]["noul"], 0.98)
        self.assertIn("warning", err.lower())

    def test_receipt_path_is_directory_does_not_lose_decision(self):
        dirpath = self.dir / "receipt-dir"
        dirpath.mkdir()
        code, out, err = self._run(self.GOOD, "--receipt", str(dirpath))
        self.assertEqual(code, 0, err)
        self.assertNotIn("Traceback", err)
        self.assertIn("answer", json.loads(out))
        self.assertIn("warning", err.lower())

    def test_non_finite_timeout_exits_2(self):
        # R3-timeout-nonfinite-validation-gap: argparse type=float accepts
        # 'inf'/'nan'; the guard must reject non-finite timeouts (exit 2,
        # named error, no receipt) instead of disabling the bound ('inf'
        # -> OverflowError) or undefining it ('nan' -> ValueError).
        for bad in ("inf", "nan"):
            receipt = self.dir / "r.json"
            code, out, err = self._run(self.GOOD, "--timeout", bad,
                                       "--receipt", str(receipt))
            self.assertEqual(code, 2, f"{bad!r}: {err}")
            self.assertIn("finite", err.lower())
            self.assertNotIn("Traceback", err)
            self.assertEqual(out, "")
            self.assertFalse(receipt.exists(),
                             f"{bad!r}: validation failure writes no receipt")

    def test_build_receipt_uses_public_doctor_helpers(self):
        # R2-private-cross-module-deps: cli must call the PUBLIC doctor
        # helpers; monkeypatching them must change the recorded receipt.
        receipt = self.dir / "r.json"
        with mock.patch.object(doctor, "runtime_git_sha",
                               return_value="fake-sha"), \
                mock.patch.object(doctor, "tokenizers_version",
                                  return_value="9.9.9"):
            code, out, err = self._run(self.GOOD, "--receipt", str(receipt))
        self.assertEqual(code, 0, err)
        doc = json.loads(receipt.read_text())
        self.assertEqual(doc["runtime"]["git_sha"], "fake-sha")
        self.assertEqual(doc["runtime"]["tokenizers_version"], "9.9.9")

    def test_non_oserror_receipt_write_does_not_lose_decision(self):
        # R4-002: a non-OSError while writing the receipt (a non-serializable
        # receipt raising TypeError, or any other exception) must not crash
        # the wrapper before the decision JSON is printed on stdout.
        rpath = self.dir / "r.json"
        with mock.patch.object(cli.receipt, "write_receipt",
                               side_effect=RuntimeError("boom")):
            code, out, err = self._run(self.GOOD, "--receipt", str(rpath))
        self.assertEqual(code, 0, err)
        self.assertNotIn("Traceback", err)
        decision = json.loads(out)
        self.assertEqual(decision["answer"]["noul"], 0.98)
        self.assertIn("warning", err.lower())


class ProfileFlagSecondProfileProof(unittest.TestCase):
    """odd T3 / S2+S3: a test-only fixture profile runs the wrapper end to
    end through the existing stub-runtime harness WITHOUT any change to the
    core logic (cli/receipt/doctor/schema): the `--profile NAME` flag is
    operator configuration taking precedence over JEV_AUDIO_PROFILE and the
    default profile. The wrapper never auto-selects or substitutes a profile
    from input content (ADR 0003 / S3)."""

    GOOD = StubRuntimeDecide.GOOD

    # Test-only fixture profile: registered into profiles.PROFILES from
    # TEST CODE (mock.patch.dict) — the core registry is never modified.
    FIXTURE_8K = profiles.RuntimeProfile(
        name="fixture-8k",
        runtime_package="stub-runtime",
        runtime_version="9.9.9",
        runtime_sha="f" * 40,
        tokenizers_pin=">=0.20.0,<1.0",
        checkpoint_repo="example/fixture-model",
        checkpoint_sha="e" * 40,
        checkpoint_part1_bytes=42,
        required_channels=1,
        required_sample_rate=8000,
        required_sample_width=2,
        default_timeout_s=30.0,
    )

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.dir = Path(self._tmp.name)
        # Hermetic admission state (see StubRuntimeDecide.setUp).
        env = mock.patch.dict(os.environ,
                              {admission.STATE_ENV_VAR:
                               str(self.dir / "admission.json")})
        env.start()
        self.addCleanup(env.stop)
        os.environ.pop(profiles.PROFILE_ENV_VAR, None)
        reg = mock.patch.dict(profiles.PROFILES,
                              {"fixture-8k": self.FIXTURE_8K})
        reg.start()
        self.addCleanup(reg.stop)
        self.wav8k = self._write_wav("ok8k.wav", rate=8000)
        self.wav16k = self._write_wav("ok16k.wav", rate=16000)

    def _write_wav(self, name, rate, frames=800):
        p = self.dir / name
        with wave.open(str(p), "wb") as w:
            w.setnchannels(1)
            w.setsampwidth(2)
            w.setframerate(rate)
            w.writeframes(b"\x00\x00" * frames)
        return p

    def _run_main(self, argv):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), \
                contextlib.redirect_stderr(err):
            code = cli.main(argv)
        return code, out.getvalue(), err.getvalue()

    def _run(self, argv, runtime_body=None):
        if runtime_body is None:
            return self._run_main(argv)
        stub = self.dir / "stub-runtime"
        stub.write_text(f"#!{sys.executable}\n{runtime_body}")
        stub.chmod(0o755)
        with mock.patch.object(pins, "RUNTIME_CLI", stub):
            return self._run_main(argv)

    def test_profile_flag_accepts_8k_mono_and_rejects_16k(self):
        # S2: the fixture profile's format requirements drive validation
        # end to end: an 8 kHz mono wav passes, a 16 kHz one is rejected
        # locally (exit 2) with the fixture's requirement message.
        receipt = self.dir / "r8k.json"
        code, out, err = self._run(
            ["decide", "--schema", "noul", "--question", "Q?",
             "--audio", str(self.wav8k), "--profile", "fixture-8k",
             "--receipt", str(receipt)], self.GOOD)
        self.assertEqual(code, 0, err)
        self.assertEqual(json.loads(out)["answer"]["noul"], 0.98)

        receipt16 = self.dir / "r16k.json"
        code, out, err = self._run(
            ["decide", "--schema", "noul", "--question", "Q?",
             "--audio", str(self.wav16k), "--profile", "fixture-8k",
             "--receipt", str(receipt16)], self.GOOD)
        self.assertEqual(code, 2, err)
        self.assertEqual(out, "")
        self.assertIn("8000 Hz", err)
        self.assertIn("16000", err)
        self.assertNotIn("Traceback", err)
        self.assertFalse(receipt16.exists(),
                         "validation failure writes no receipt")

    def test_profile_flag_receipt_identity_follows_fixture(self):
        # The receipt's model_identity and runtime block carry the FIXTURE
        # profile's identity, not the pins constants.
        receipt = self.dir / "r.json"
        code, out, err = self._run(
            ["decide", "--schema", "noul", "--question", "Q?",
             "--audio", str(self.wav8k), "--profile", "fixture-8k",
             "--receipt", str(receipt)], self.GOOD)
        self.assertEqual(code, 0, err)
        doc = json.loads(receipt.read_text())
        self.assertEqual(doc["model_identity"],
                         "jev-audio+example/fixture-model@" + "e" * 40)
        self.assertEqual(doc["checkpoint"]["repo"], "example/fixture-model")
        self.assertEqual(doc["checkpoint"]["revision_sha"], "e" * 40)
        self.assertEqual(doc["runtime"]["package"], "stub-runtime")
        self.assertEqual(doc["runtime"]["pinned_sha"], "f" * 40)
        self.assertEqual(doc["runtime"]["version"], "9.9.9")
        # The fixture's default bound applies when --timeout is absent.
        self.assertEqual(doc["timeout"]["limit_s"], 30.0)

    def test_profile_flag_beats_env(self):
        # Precedence: --profile wins over JEV_AUDIO_PROFILE. With the env
        # pointing at the default profile (16 kHz contract), the 8 kHz wav
        # is accepted only if the flag's fixture-8k profile is active.
        with mock.patch.dict(os.environ,
                             {profiles.PROFILE_ENV_VAR: "default"}):
            code, out, err = self._run(
                ["decide", "--schema", "noul", "--question", "Q?",
                 "--audio", str(self.wav8k), "--profile", "fixture-8k"],
                self.GOOD)
        self.assertEqual(code, 0, err)
        self.assertEqual(json.loads(out)["answer"]["noul"], 0.98)

    def test_unknown_profile_flag_exits_2_clean(self):
        # Unknown name keeps the clean exit-2 path: named message, no
        # traceback, no receipt, nothing on stdout.
        receipt = self.dir / "r.json"
        code, out, err = self._run(
            ["decide", "--schema", "noul", "--question", "Q?",
             "--audio", str(self.wav8k), "--profile", "no-such-profile",
             "--receipt", str(receipt)])
        self.assertEqual(code, 2)
        self.assertEqual(out, "")
        self.assertIn("no-such-profile", err)
        self.assertIn("unknown profile", err)
        self.assertNotIn("Traceback", err)
        self.assertFalse(receipt.exists())

    def test_doctor_and_capabilities_report_fixture_profile(self):
        # doctor/capabilities resolve the profile too: the flag selects the
        # fixture profile in both read-only views.
        code, out, err = self._run(["doctor", "--profile", "fixture-8k"])
        # Degraded on hosts without the fixture runtime install — only the
        # exit-code set and the profile identity are asserted.
        self.assertIn(code, (0, 1), err)
        doc = json.loads(out)
        self.assertEqual(doc["profile"], "fixture-8k")

        code, out, err = self._run(["capabilities", "--profile",
                                    "fixture-8k"])
        self.assertEqual(code, 0, err)
        doc = json.loads(out)
        self.assertEqual(doc["profile"], "fixture-8k")
        self.assertEqual(doc["input"]["format"], "wav mono 8 kHz Int16 PCM")
        self.assertEqual(doc["pins"]["checkpoint_repo"],
                         "example/fixture-model")
        self.assertEqual(doc["pins"]["runtime_sha"], "f" * 40)

    def test_default_profile_byte_identical_without_flag_or_env(self):
        # Item 3: without the flag and without the env var, the default
        # profile behavior is unchanged: 16 kHz accepted with the pins
        # identity in the receipt, 8 kHz rejected with the pre-T2 message.
        receipt = self.dir / "r.json"
        code, out, err = self._run(
            ["decide", "--schema", "noul", "--question", "Q?",
             "--audio", str(self.wav16k), "--receipt", str(receipt)],
            self.GOOD)
        self.assertEqual(code, 0, err)
        doc = json.loads(receipt.read_text())
        self.assertEqual(
            doc["model_identity"],
            f"jev-audio+{pins.CHECKPOINT_REPO}@{pins.CHECKPOINT_SHA}")
        self.assertEqual(doc["timeout"]["limit_s"],
                         profiles.DEFAULT_PROFILE.default_timeout_s)

        code, out, err = self._run(
            ["decide", "--schema", "noul", "--question", "Q?",
             "--audio", str(self.wav8k)], self.GOOD)
        self.assertEqual(code, 2, err)
        self.assertIn("audio must be 16000 Hz (got 8000)", err)
        self.assertNotIn("Traceback", err)

    def test_profile_flag_documented_in_help(self):
        # The flag is documented in --help.
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            with self.assertRaises(SystemExit) as ctx:
                cli.main(["decide", "--help"])
        self.assertEqual(ctx.exception.code, 0)
        self.assertIn("--profile", out.getvalue())


class ProfileDrivenLaunch(unittest.TestCase):
    """odd jev-audit-hardening T2 / S1: the subprocess command is built from
    the ACTIVE resolved profile only — a profile can actually swap the
    engine/checkpoint by configuration. The fixture profile below declares a
    DIFFERENT runtime CLI (a stub that records its argv) and model dir; the
    wrapper must EXECUTE the profile, not the pins constants (the audit's P1
    finding: "el proceso se lanza utilizando directamente pins.RUNTIME_CLI,
    pins.MODEL_DIR")."""

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.dir = Path(self._tmp.name)
        # Hermetic admission state (see StubRuntimeDecide.setUp).
        env = mock.patch.dict(os.environ,
                              {admission.STATE_ENV_VAR:
                               str(self.dir / "admission.json")})
        env.start()
        self.addCleanup(env.stop)
        os.environ.pop(profiles.PROFILE_ENV_VAR, None)
        self.wav = self.dir / "ok.wav"
        with wave.open(str(self.wav), "wb") as w:
            w.setnchannels(1)
            w.setsampwidth(2)
            w.setframerate(16000)
            w.writeframes(b"\x00\x00" * 160)

    def _recording_stub(self, name="recording-runtime"):
        """A stub runtime that records its FULL argv (JSON, including the
        spawned executable at index 0) then decides."""
        record = self.dir / f"{name}.argv.json"
        stub = self.dir / name
        stub.write_text(
            f"#!{sys.executable}\n"
            "import json, sys\n"
            f"open({str(record)!r}, 'w').write(json.dumps(sys.argv))\n"
            "print(json.dumps({'answers': {'q1': "
            "{'type': 'noul', 'noul': 0.9}}}))\n")
        stub.chmod(0o755)
        return stub, record

    def _run_main(self, argv):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), \
                contextlib.redirect_stderr(err):
            code = cli.main(argv)
        return code, out.getvalue(), err.getvalue()

    def test_decide_launches_profile_runtime_cli_and_model_dir(self):
        # The fixture profile declares a DIFFERENT runtime CLI and model
        # dir: decide must launch the stub with the profile's command and
        # model dir — not the pins values.
        stub, record = self._recording_stub()
        model_dir = self.dir / "fixture-model"
        fixture = profiles.RuntimeProfile(
            name="fixture-launch",
            runtime_package="stub-runtime",
            runtime_version="9.9.9",
            runtime_sha="f" * 40,
            tokenizers_pin=">=0.20.0,<1.0",
            checkpoint_repo="example/fixture-model",
            checkpoint_sha="e" * 40,
            checkpoint_part1_bytes=42,
            required_channels=1,
            required_sample_rate=16000,
            required_sample_width=2,
            default_timeout_s=30.0,
            runtime_cli=str(stub),
            model_dir=str(model_dir),
        )
        with mock.patch.dict(profiles.PROFILES,
                             {"fixture-launch": fixture}):
            code, out, err = self._run_main(
                ["decide", "--schema", "noul", "--question", "Q?",
                 "--audio", str(self.wav), "--profile", "fixture-launch"])
        self.assertEqual(code, 0, err)
        self.assertTrue(record.exists(),
                        "the profile's runtime CLI was never launched")
        argv = json.loads(record.read_text())
        # argv[0] is the spawned executable: the fixture's runtime_cli.
        self.assertEqual(argv[0], str(stub))
        self.assertEqual(argv[1:], [
            "--model", str(model_dir),
            "--local-files-only",
            "--mode", "noul",
            "--question", "Q?",
            "--audio", str(self.wav),
            "--question-id", "q1",
            "--json"])
        # Not the pins values: the profile actually swapped the launch.
        self.assertNotEqual(argv[argv.index("--model") + 1],
                            str(pins.MODEL_DIR))

    def test_default_profile_launch_cmd_matches_historical_pins_shape(self):
        # PRESERVE: with the default profile the built command is
        # byte-identical to the historical pins-based command — the FULL
        # argv including the spawned executable (historical[0], R2-PRESERVE-
        # TEST-OFF-BY-ONE). The stub is installed through the existing
        # call-time pins patch mechanism (the same one T1's admission tests
        # use); the default profile inherits the pins-declared launch
        # contract at call time.
        stub, record = self._recording_stub()
        with mock.patch.object(pins, "RUNTIME_CLI", stub):
            historical = [
                str(pins.RUNTIME_CLI),
                "--model", str(pins.MODEL_DIR),
                "--local-files-only",
                "--mode", "noul",
                "--question", "Q?",
                "--audio", str(self.wav),
                "--question-id", "q1",
                "--json"]
            code, out, err = self._run_main(
                ["decide", "--schema", "noul", "--question", "Q?",
                 "--audio", str(self.wav)])
        self.assertEqual(code, 0, err)
        argv = json.loads(record.read_text())
        self.assertEqual(argv, historical)

    def test_default_profile_choice_cmd_matches_historical_pins_shape(self):
        # Same full-argv byte-identical check for the choice branch
        # (--choices), including the spawned executable (historical[0]).
        stub, record = self._recording_stub()
        with mock.patch.object(pins, "RUNTIME_CLI", stub):
            historical = [
                str(pins.RUNTIME_CLI),
                "--model", str(pins.MODEL_DIR),
                "--local-files-only",
                "--mode", "choice",
                "--question", "Q?",
                "--audio", str(self.wav),
                "--question-id", "q1",
                "--json",
                "--choices", json.dumps(["a", "b"])]
            code, out, err = self._run_main(
                ["decide", "--schema", "choice", "--question", "Q?",
                 "--labels", "a,b", "--audio", str(self.wav)])
        self.assertEqual(code, 0, err)
        argv = json.loads(record.read_text())
        self.assertEqual(argv, historical)


class PostReviewFindings(unittest.TestCase):
    """Always-run tests for the post-review findings: non-finite
    --score-values must exit 2 (R2-parse-numbers-finite), an empty score
    label list must exit 2 (R3-score-empty-labels), and _child_rss_gib must
    use the platform-correct ru_maxrss unit so the receipt's ru_maxrss_gib
    is right on Linux and macOS (R2-child-rss-gib-misleading / R4-003).
    """

    GOOD = StubRuntimeDecide.GOOD

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.dir = Path(self._tmp.name)
        # Hermetic admission state (see StubRuntimeDecide.setUp).
        env = mock.patch.dict(os.environ,
                              {admission.STATE_ENV_VAR:
                               str(self.dir / "admission.json")})
        env.start()
        self.addCleanup(env.stop)
        self.wav = self.dir / "ok.wav"
        with wave.open(str(self.wav), "wb") as w:
            w.setnchannels(1)
            w.setsampwidth(2)
            w.setframerate(16000)
            w.writeframes(b"\x00\x00" * 160)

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

    def test_non_finite_score_values_exit_2(self):
        # R2-parse-numbers-finite: float() accepts 'inf'/'nan', but the
        # contract says values must be finite; non-finite input must exit 2
        # before any model load and write no receipt.
        for bad in ("1,inf,3", "1,nan,3", "-inf,2,3", "nan"):
            receipt = self.dir / "r.json"
            code, out, err = self._run(
                self.GOOD, "--labels", "a,b,c",
                f"--score-values={bad}",
                "--receipt", str(receipt), schema="score")
            self.assertEqual(code, 2, f"{bad!r}: {err}")
            self.assertIn("finite", err.lower())
            self.assertEqual(out, "")
            self.assertFalse(receipt.exists(),
                             f"{bad!r}: validation failure writes no receipt")

    def test_finite_score_values_still_accepted(self):
        # PRESERVE: finite numeric --score-values keep working end to end.
        receipt = self.dir / "r.json"
        code, out, err = self._run(
            self.GOOD, "--labels", "a,b,c", "--score-values", "1,2,3",
            "--receipt", str(receipt), schema="score")
        self.assertEqual(code, 0, err)
        self.assertTrue(receipt.exists())

    def test_empty_score_labels_exit_2(self):
        # R3-score-empty-labels: --labels "" reduces to an empty list; the
        # score schema must reject it locally (exit 2, no receipt) instead
        # of forwarding an empty --choices list to the runtime.
        receipt = self.dir / "r.json"
        code, out, err = self._run(
            self.GOOD, "--labels", "", "--receipt", str(receipt),
            schema="score")
        self.assertEqual(code, 2, err)
        self.assertEqual(out, "")
        self.assertFalse(receipt.exists())

    def test_child_rss_gib_linux_divisor(self):
        # R2-child-rss-gib-misleading: on Linux ru_maxrss is in kilobytes;
        # 2 GiB = 2 * 2**20 KB must report as 2.0 GiB.
        with mock.patch.object(sys, "platform", "linux"), \
                mock.patch.object(
                    resource, "getrusage",
                    return_value=types.SimpleNamespace(ru_maxrss=2 * (1 << 20))):
            self.assertAlmostEqual(cli._child_rss_gib(), 2.0)

    def test_child_rss_gib_macos_divisor(self):
        # On macOS ru_maxrss is in bytes; 2 GiB = 2 * 2**30 B must report
        # as 2.0 GiB (pins the existing correct macOS behavior).
        with mock.patch.object(sys, "platform", "darwin"), \
                mock.patch.object(
                    resource, "getrusage",
                    return_value=types.SimpleNamespace(ru_maxrss=2 * (1 << 30))):
            self.assertAlmostEqual(cli._child_rss_gib(), 2.0)

    def test_receipt_keeps_ru_maxrss_gib_field(self):
        # The receipt field name stays stable (additive change only).
        receipt = self.dir / "r.json"
        code, out, err = self._run(self.GOOD, "--receipt", str(receipt))
        self.assertEqual(code, 0, err)
        doc = json.loads(receipt.read_text())
        self.assertIn("ru_maxrss_gib", doc["peak_memory"])

    def test_kill_process_group_closes_pipes_when_drain_fails(self):
        # Advisory follow-up (lineage review-65b758aad361eec6): if the
        # post-SIGKILL communicate() drain also times out (a descendant
        # holding the pipe write-end open), the pipe fds must be closed
        # explicitly instead of leaking until GC. The helper still never
        # raises, even when a close() itself fails.
        class FakePipe:
            def __init__(self, close_raises=False):
                self.closed = False
                self._close_raises = close_raises

            def close(self):
                self.closed = True
                if self._close_raises:
                    raise OSError("close failed")

        class FakeProc:
            def __init__(self, stdout, stderr):
                self.pid = 424242
                self.stdout = stdout
                self.stderr = stderr

            def kill(self):
                pass

            def wait(self, timeout=None):
                raise subprocess.TimeoutExpired("stub", timeout)

            def communicate(self, timeout=None):
                raise subprocess.TimeoutExpired("stub", timeout)

        for close_raises in (False, True):
            stdout, stderr = FakePipe(), FakePipe(close_raises=close_raises)
            proc = FakeProc(stdout, stderr)
            with mock.patch.object(cli.os, "killpg",
                                   side_effect=OSError("no such process")):
                cli._kill_process_group(proc, grace_s=0.01)  # never raises
            self.assertTrue(stdout.closed)
            self.assertTrue(stderr.closed)

    def test_kill_process_group_leaves_pipes_to_communicate_on_success(self):
        # PRESERVE: when the drain succeeds, communicate() already closed
        # the pipes; the helper must not close them again.
        class FakePipe:
            def __init__(self):
                self.closed = False

            def close(self):
                self.closed = True

        class FakeProc:
            def __init__(self):
                self.pid = 424242
                self.stdout = FakePipe()
                self.stderr = FakePipe()

            def kill(self):
                pass

            def wait(self, timeout=None):
                raise subprocess.TimeoutExpired("stub", timeout)

            def communicate(self, timeout=None):
                return ("", "")

        proc = FakeProc()
        with mock.patch.object(cli.os, "killpg",
                               side_effect=OSError("no such process")):
            cli._kill_process_group(proc, grace_s=0.01)
        self.assertFalse(proc.stdout.closed)
        self.assertFalse(proc.stderr.closed)


if __name__ == "__main__":
    unittest.main()