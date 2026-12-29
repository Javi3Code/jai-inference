#!/usr/bin/env python3
"""One-shot runner tests for the mflux local runtime profile (T3; S7, S8;
R1-001 / R3-001 corrections).

The runner (`providers/mflux/run.py`) is a one-shot stdlib runner: it
resolves the caller's model id against the LOCAL INSTALL PRESET (the
tracked declaration carries no installed-pack inventory — S4/R1-001),
takes the one-shot admission lease the way
providers/jev-audio/jev_audio/admission.py does (refusal BEFORE the
runtime is contacted, exit 5 + a refusal receipt), invokes the model's
PER-MODEL ENTRY — the per-family CLI the local runtime actually exposes
(mflux 0.24.0 has no generic `mflux run`; R3-001) — for the requested
model id, and writes a JSON receipt carrying the `<provider>+<model-id>`
identity.

A STUB CLI stands in for the real per-family CLIs on PATH: the real mflux
is never invoked, no weights are downloaded, and no GPU work happens here.
The model list and the per-model entries come from a TEMP PRESET written
per test (`MFLUX_LOCAL_PRESET`) — the tests never need, and never carry,
this host's installed-pack inventory. The admission state is hermetic (a
temp dir via `MFLUX_ADMISSION_STATE`); the real ~/.local/share state is
never touched.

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

# EXAMPLE model ids — deliberately not this host's installed packs (S4:
# the tracked test suite never carries the installed-pack inventory).
MODEL_A = "example-org/image-pack-alpha"
MODEL_B = "example-org/image-pack-beta"
MODEL_UP = "example-org/upscale-pack"
MODEL_PLAIN = "example-org/plain-pack"
# A declaration that lists its OWN models (the classic shape, R2 pin): the
# declared set, never the preset, when `models` is present and non-empty.
MODEL_DECLARED = "example-org/declared-pack-alpha"
MODEL_DECLARED_ENTRY = "example-org/declared-pack-beta"
ABSENT = "example-org/pack-not-installed"

# Sentinel for `_write_profile`: the key is left untouched unless given.
_UNSET = object()

# The per-family CLI entry points the local runtime exposes (mflux 0.24.0
# has per-family CLIs, not a single generic run — R3-001). The preset
# maps each example model id to its family entry.
ENTRY_A = {"binary": "mflux-generate-z-image-turbo",
           "argv_template": ["--model", "{model_id}"]}
ENTRY_B = {"binary": "mflux-generate-flux2",
           "argv_template": ["--model", "{model_id}"]}
ENTRY_UP = {"binary": "mflux-upscale-seedvr2",
            "argv_template": ["--input", "{model_id}"]}

# The stub records its argv and exits with MFLUX_TEST_EXIT (default 0):
# the tests assert the per-model entry selected the right CLI and the
# {model_id} placeholder was filled with the CALLER's model id (never
# substituted — S7), and that the stub was / was not contacted.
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

# R3-001 sabotage stubs: the stub runs BETWEEN acquire and the runner's
# finally-path release, so it can force the release-path I/O failures the
# finding names. Both exit with MFLUX_TEST_EXIT (default 0): whatever the
# release failure is, the run's own outcome must stand.
SABOTAGE_LOCK_BODY = (
    "import os, sys\n"
    "# Replace the admission lock file with a DIRECTORY: the release\n"
    "# path's os.open on the lock then fails with an OSError — a lock\n"
    "# I/O failure during lease release.\n"
    "lock = os.environ['MFLUX_ADMISSION_STATE'] + '.lock'\n"
    "os.unlink(lock)\n"
    "os.mkdir(lock)\n"
    "sys.exit(int(os.environ.get('MFLUX_TEST_EXIT', '0')))\n"
)
SABOTAGE_SAVE_BODY = (
    "import os, sys\n"
    "# Make the state directory unwritable AFTER acquire created it: the\n"
    "# release path's atomic save (temp file in that directory) then\n"
    "# fails with a PermissionError — a state-write I/O failure.\n"
    "state = os.environ['MFLUX_ADMISSION_STATE']\n"
    "os.chmod(os.path.dirname(state), 0o500)\n"
    "sys.exit(int(os.environ.get('MFLUX_TEST_EXIT', '0')))\n"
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
        self.preset = self.dir / "local-preset.json"
        # The default local preset for the tests: three example models,
        # each with its per-family entry, plus one model WITHOUT an entry
        # override (the top-level profile entry applies to it).
        self._write_preset(models=[
            {"model_id": MODEL_A, "entry": ENTRY_A},
            {"model_id": MODEL_B, "entry": ENTRY_B},
            {"model_id": MODEL_UP, "entry": ENTRY_UP},
            {"model_id": MODEL_PLAIN},
        ])
        # Hermetic PATH (stub dir first), hermetic admission state, and a
        # hermetic local preset: never touch the real mflux install, the
        # real state dir, or any host inventory.
        env = mock.patch.dict(os.environ, {
            "PATH": str(self.bin) + os.pathsep + os.environ.get("PATH", ""),
            admission.STATE_ENV_VAR: str(self.state),
            # The preset seam is part of the runner's contract: the env
            # var name is pinned here (the implementation must honour it).
            "MFLUX_LOCAL_PRESET": str(self.preset),
            "MFLUX_TEST_MARKER": str(self.marker),
        })
        env.start()
        self.addCleanup(env.stop)
        # Stub every per-family CLI the tests may select (plus the
        # profile's top-level default entry binary).
        for name in ("mflux-generate-z-image-turbo", "mflux-generate-flux2",
                     "mflux-upscale-seedvr2"):
            _write_stub(self.bin, name, STUB_BODY)

    def _write_preset(self, models):
        self.preset.write_text(json.dumps(
            {"provider": "mflux", "models": models}))

    def _write_profile(self, models=_UNSET, drop_models=False):
        """Write a temp profile declaration built from the tracked one,
        with `models` set to `models` — or the key REMOVED when
        `drop_models` is set (the absent-declaration shape)."""
        profile = json.loads(PROFILE.read_text())
        if drop_models:
            profile.pop("models", None)
        elif models is not _UNSET:
            profile["models"] = models
        path = self.dir / "profile.json"
        path.write_text(json.dumps(profile))
        return str(path)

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

    # --- success path: per-model entry selection + receipt identity ------

    def test_success_uses_the_per_model_entry_and_engine_scoped_identity(self):
        code, out, err = self._run("--model", MODEL_A,
                                   "--receipt", str(self.receipt))
        self.assertEqual(code, 0, err)
        self.assertIn("RUN OK identity=mflux+%s" % MODEL_A, out)
        doc = json.loads(self.receipt.read_text())
        # ADR 0002 axis 3: the engine-scoped pair, never the bare id.
        self.assertEqual(doc["model_identity"], "mflux+" + MODEL_A)
        self.assertEqual(doc["provider_kind"], "one-shot-cli")
        self.assertEqual(doc["provider"], "mflux")
        self.assertEqual(doc["model_id"], MODEL_A)
        self.assertEqual(doc["exit_status"], 0)
        self.assertFalse(doc["admission"]["refused"])
        # R3-001: the model ran through ITS per-family CLI entry — not a
        # generic `mflux run` — with {model_id} filled from the CALLER's
        # id (S7: never substituted).
        self.assertEqual(
            json.loads(self.marker.read_text())["argv"],
            ["--model", MODEL_A])

    def test_second_model_uses_its_own_family_entry(self):
        code, out, err = self._run("--model", MODEL_B,
                                   "--receipt", str(self.receipt))
        self.assertEqual(code, 0, err)
        doc = json.loads(self.receipt.read_text())
        self.assertEqual(doc["model_identity"], "mflux+" + MODEL_B)
        self.assertEqual(
            json.loads(self.marker.read_text())["argv"],
            ["--model", MODEL_B])

    def test_upscale_model_uses_the_upscale_entry(self):
        code, out, err = self._run("--model", MODEL_UP,
                                   "--receipt", str(self.receipt))
        self.assertEqual(code, 0, err)
        doc = json.loads(self.receipt.read_text())
        self.assertEqual(doc["model_identity"], "mflux+" + MODEL_UP)
        self.assertEqual(
            json.loads(self.marker.read_text())["argv"],
            ["--input", MODEL_UP])

    def test_model_without_entry_override_uses_the_profile_default_entry(self):
        # A preset model with no per-model entry falls back to the
        # profile's declared default entry — never to another model's
        # entry (S7). The default entry binary is stubbed in setUp.
        code, out, err = self._run("--model", MODEL_PLAIN,
                                   "--receipt", str(self.receipt))
        self.assertEqual(code, 0, err)
        doc = json.loads(self.receipt.read_text())
        self.assertEqual(doc["model_identity"], "mflux+" + MODEL_PLAIN)
        self.assertEqual(
            json.loads(self.marker.read_text())["argv"],
            ["--model", MODEL_PLAIN])

    # --- S7: named errors, never a fallback --------------------------------

    def test_model_absent_from_the_preset_is_named_never_a_fallback(self):
        code, out, err = self._run("--model", ABSENT,
                                   "--receipt", str(self.receipt))
        self.assertEqual(code, 1, out)
        self.assertIn("RUN FAIL reason=model-absent", out)
        self.assertIn(ABSENT, out)
        self.assertNotIn("RUN OK", out)
        self.assertFalse(self.receipt.exists())
        # The CLI was never contacted: no fallback or substitution to a
        # preset model (S7, ADR 0003).
        self.assertFalse(self.marker.exists())

    def test_missing_preset_is_a_named_error(self):
        # The tracked declaration carries no installed-pack inventory
        # (S4/R1-001): without the local preset the installed set cannot
        # be resolved, and that is the named error `invalid-profile` —
        # never a silent empty set and never a fallback.
        self.preset.unlink()
        code, out, err = self._run("--model", MODEL_A,
                                   "--receipt", str(self.receipt))
        self.assertEqual(code, 1, out)
        self.assertIn("RUN FAIL reason=invalid-profile", out)
        self.assertIn("preset", out)
        self.assertFalse(self.marker.exists())

    def test_malformed_preset_is_a_named_error(self):
        self.preset.write_text(json.dumps(
            {"provider": "mflux", "models": "not-a-list"}))
        code, out, err = self._run("--model", MODEL_A)
        self.assertEqual(code, 1, out)
        self.assertIn("RUN FAIL reason=invalid-profile", out)
        self.assertFalse(self.marker.exists())

    def test_missing_model_argument_is_a_usage_error(self):
        code, out, err = self._run("--receipt", str(self.receipt))
        self.assertEqual(code, 2)
        self.assertIn("--model", err)

    # --- R2-MalformedProfilePresetFallback: the local-preset fallback
    #     applies ONLY when the declaration's `models` is absent or an
    #     EMPTY list; a `models` list that is present and non-empty but
    #     malformed is the named error `invalid-profile` — never a preset
    #     fallback and never a success.

    def test_absent_models_declaration_resolves_from_the_local_preset(self):
        # The absent-declaration shape: the tracked declaration carries no
        # installed-pack inventory (S4/R1-001), so the installed set is
        # resolved from the local-only install preset (T5).
        profile = self._write_profile(drop_models=True)
        code, out, err = self._run("--model", MODEL_A, "--profile", profile,
                                   "--receipt", str(self.receipt))
        self.assertEqual(code, 0, err)
        self.assertIn("RUN OK identity=mflux+%s" % MODEL_A, out)

    def test_empty_models_declaration_resolves_from_the_local_preset(self):
        # The empty-declaration shape: an EMPTY `models` list is the only
        # non-absent declaration that resolves the installed set from the
        # local preset.
        profile = self._write_profile([])
        code, out, err = self._run("--model", MODEL_A, "--profile", profile,
                                   "--receipt", str(self.receipt))
        self.assertEqual(code, 0, err)
        self.assertIn("RUN OK identity=mflux+%s" % MODEL_A, out)

    def test_malformed_nonempty_models_is_invalid_profile_not_preset_fallback(self):
        # The local preset is CORRUPTED for this test: had a malformed
        # declaration ever fallen back to it, the run would either succeed
        # via the preset or fail with the preset's own read error — the
        # assertions below pin that the preset is never consulted and the
        # failure names the declaration.
        self.preset.write_text("not json at all")
        cases = {
            "models is not a list": (
                "not-a-list", "must be a list"),
            "models entry is not an object": (
                ["hello"], "malformed models entry"),
            "models entry missing model_id": (
                [{"entry": ENTRY_A}], "malformed models entry"),
            "models entry with blank model_id": (
                [{"model_id": "   "}], "blank `model_id`"),
            "per-model entry missing argv_template": (
                [{"model_id": "x",
                  "entry": {"binary": "mflux-generate-flux2"}}],
                "malformed per-model entry"),
            "per-model entry is not an object": (
                [{"model_id": "x", "entry": "nope"}],
                "malformed per-model entry"),
        }
        for name, (models, expected) in cases.items():
            with self.subTest(case=name):
                self.marker.unlink(missing_ok=True)
                profile = self._write_profile(models)
                code, out, err = self._run("--model", MODEL_A,
                                          "--profile", profile)
                self.assertEqual(code, 1, out)
                self.assertIn("RUN FAIL reason=invalid-profile", out)
                # The failure names the DECLARATION's malformed `models`,
                # never a silent skip into the preset.
                self.assertIn(expected, out)
                # The corrupted preset was never read: a preset fallback
                # would surface its own read error instead.
                self.assertNotIn("cannot read", out)
                # Never a success: the CLI was never contacted and no
                # receipt was written.
                self.assertNotIn("RUN OK", out)
                self.assertFalse(self.marker.exists())
                self.assertFalse(self.receipt.exists())

    def test_nonempty_models_declaration_is_the_declared_set_not_the_preset(self):
        # A VALID non-empty `models` list IS the declared set (the classic
        # shape): the preset is not consulted — a model the declaration
        # lists runs (with its per-model entry override when it declares
        # one), and a model that exists ONLY in the preset is the named
        # error `model-absent`, never a fallback into the preset (S7).
        profile = self._write_profile([
            {"model_id": MODEL_DECLARED},
            {"model_id": MODEL_DECLARED_ENTRY, "entry": ENTRY_B},
        ])
        code, out, err = self._run("--model", MODEL_DECLARED,
                                   "--profile", profile,
                                   "--receipt", str(self.receipt))
        self.assertEqual(code, 0, err)
        self.assertIn("RUN OK identity=mflux+%s" % MODEL_DECLARED, out)
        self.assertEqual(
            json.loads(self.marker.read_text())["argv"],
            ["--model", MODEL_DECLARED])
        code, out, err = self._run("--model", MODEL_DECLARED_ENTRY,
                                   "--profile", profile)
        self.assertEqual(code, 0, err)
        # The per-model entry override applies to a DECLARED model too.
        self.assertEqual(
            json.loads(self.marker.read_text())["argv"],
            ["--model", MODEL_DECLARED_ENTRY])
        # MODEL_A exists ONLY in the preset: with a non-empty declaration
        # the preset is not consulted, so it is `model-absent`.
        code, out, err = self._run("--model", MODEL_A, "--profile", profile)
        self.assertEqual(code, 1, out)
        self.assertIn("RUN FAIL reason=model-absent", out)

    # --- admission lease: refusal before contact (jev-audio precedent) ----

    def test_admission_refuses_second_concurrent_run(self):
        # A live lease for the current pid holds the default cap of 1: a
        # second run must be refused BEFORE the runtime is contacted.
        self._seed_lease()
        code, out, err = self._run("--model", MODEL_A,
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
        self.assertEqual(doc["model_identity"], "mflux+" + MODEL_A)
        # The runtime was never contacted; the held lease survives.
        self.assertFalse(self.marker.exists())
        self.assertEqual([l["run_id"] for l in self._leases()],
                         ["held-by-other"])
        state = json.loads(self.state.read_text())
        self.assertEqual(state["refused_total"], 1)

    def test_successful_run_releases_lease(self):
        code, out, err = self._run("--model", MODEL_A)
        self.assertEqual(code, 0, err)
        self.assertEqual(self._leases(), [])

    def test_dead_pid_lease_is_reclaimed_and_does_not_refuse(self):
        self._seed_lease(pid=_dead_pid(), run_id="stale-dead")
        code, out, err = self._run("--model", MODEL_A)
        self.assertEqual(code, 0, err)
        self.assertEqual(self._leases(), [])

    def test_aged_lease_is_reclaimed_by_ttl(self):
        self._seed_lease(age_s=admission.DEFAULT_LEASE_TTL_S + 10)
        code, out, err = self._run("--model", MODEL_A)
        self.assertEqual(code, 0, err)
        self.assertEqual(self._leases(), [])

    def test_max_concurrent_flag_allows_second_run(self):
        self._seed_lease()
        code, out, err = self._run("--model", MODEL_A,
                                   "--max-concurrent", "2")
        self.assertEqual(code, 0, err)
        # The foreign lease survives; this run released only its own.
        self.assertEqual([l["run_id"] for l in self._leases()],
                         ["held-by-other"])

    def test_invalid_max_concurrent_exits_2(self):
        for bad in ("0", "-1"):
            code, out, err = self._run("--model", MODEL_A,
                                       "--max-concurrent", bad)
            self.assertEqual(code, 2,
                             f"--max-concurrent {bad}: {err}")
            self.assertIn("max-concurrent", err.lower())
            self.assertFalse(self.marker.exists())

    # --- named CLI/runtime failures -----------------------------------------

    def test_cli_absent_is_named_error_and_releases_the_lease(self):
        # A PATH WITHOUT the stubs: the per-model entry binary is absent
        # -> the named reason `cli-absent`, and the held lease is
        # released anyway (the finally path never leaks a lease).
        empty = self.dir / "empty-bin"
        empty.mkdir()
        with mock.patch.dict(os.environ, {"PATH": str(empty)}):
            code, out, err = self._run("--model", MODEL_A)
        self.assertEqual(code, 1, out)
        self.assertIn("RUN FAIL reason=cli-absent", out)
        self.assertFalse(self.marker.exists())
        self.assertEqual(self._leases(), [])

    def test_runtime_failure_is_named_with_child_exit_in_receipt(self):
        with mock.patch.dict(os.environ, {"MFLUX_TEST_EXIT": "3"}):
            code, out, err = self._run("--model", MODEL_A,
                                       "--receipt", str(self.receipt))
        self.assertEqual(code, 1, out)
        self.assertIn("RUN FAIL reason=runtime-failed", out)
        doc = json.loads(self.receipt.read_text())
        self.assertEqual(doc["exit_status"], 3)
        self.assertFalse(doc["admission"]["refused"])
        self.assertEqual(self._leases(), [])

    def test_timeout_is_a_named_failure_and_bounds_the_run(self):
        _write_stub(self.bin, "mflux-generate-z-image-turbo", SLOW_STUB_BODY)
        code, out, err = self._run("--model", MODEL_A,
                                   "--receipt", str(self.receipt),
                                   "--timeout", "0.3")
        self.assertEqual(code, 1, out)
        self.assertIn("RUN FAIL reason=runtime-timeout", out)
        doc = json.loads(self.receipt.read_text())
        self.assertTrue(doc["timeout"]["exceeded"])
        self.assertIsNone(doc["exit_status"])
        self.assertEqual(doc["timeout"]["limit_s"], 0.3)
        self.assertEqual(self._leases(), [])

    # --- R3-001: best-effort lease release (the finally-path contract) -----
    #
    # release() runs from the runner's finally path: an OSError there
    # (lock I/O or state-write failure) must NEVER change the run's
    # outcome — no replaced result, no uncaught exception — and must not
    # be silent either: it surfaces only as a bounded stderr warning.

    def test_release_lock_io_failure_keeps_the_run_outcome(self):
        # A lock I/O failure during release (the lock file replaced by a
        # directory while the run holds its lease): the run still exits 0
        # with RUN OK and its receipt; the failure is only a bounded
        # stderr warning, never an uncaught OSError.
        _write_stub(self.bin, "mflux-generate-z-image-turbo",
                    SABOTAGE_LOCK_BODY)
        code, out, err = self._run("--model", MODEL_A,
                                   "--receipt", str(self.receipt))
        self.assertEqual(code, 0, err)
        self.assertIn("RUN OK identity=mflux+%s" % MODEL_A, out)
        doc = json.loads(self.receipt.read_text())
        self.assertEqual(doc["exit_status"], 0)
        self.assertFalse(doc["admission"]["refused"])
        # Surfaced, never silent, never a traceback.
        self.assertIn("lease release failed", err)
        self.assertNotIn("Traceback", err)
        # Best-effort gave up: the lease is still on disk and is
        # reclaimed lazily by the TTL / dead-pid rules at the next
        # acquire — the release failure must not corrupt the state.
        self.assertEqual([l["run_id"] for l in self._leases()],
                         [doc["admission"]["run_id"]])

    def test_release_state_write_failure_does_not_replace_a_named_failure(self):
        # A state-write I/O failure during release (the state directory
        # made unwritable while the run holds its lease) must not replace
        # the named-failure result: the run still exits 1 with
        # RUN FAIL runtime-failed and its receipt carries the real child
        # exit status — the failure is only a bounded stderr warning.
        state_dir = self.dir / "state"
        state = state_dir / "admission.json"
        self.addCleanup(
            lambda: os.chmod(str(state_dir), 0o755)
            if state_dir.exists() else None)
        _write_stub(self.bin, "mflux-generate-z-image-turbo",
                    SABOTAGE_SAVE_BODY)
        with mock.patch.dict(os.environ, {admission.STATE_ENV_VAR: str(state)}):
            with mock.patch.dict(os.environ, {"MFLUX_TEST_EXIT": "3"}):
                code, out, err = self._run("--model", MODEL_A,
                                           "--receipt", str(self.receipt))
        self.assertEqual(code, 1, out)
        self.assertIn("RUN FAIL reason=runtime-failed", out)
        doc = json.loads(self.receipt.read_text())
        self.assertEqual(doc["exit_status"], 3)
        self.assertFalse(doc["admission"]["refused"])
        self.assertIn("lease release failed", err)
        self.assertNotIn("Traceback", err)

    def test_release_failure_warning_is_bounded_and_release_never_raises(self):
        # Direct unit pin: a release-path OSError of any size (even a
        # pathological long message) never raises out of release() and
        # the stderr warning it writes is BOUNDED (truncated, like the
        # runner's receipt excerpts).
        self._seed_lease(run_id="rel-bound")
        huge = OSError("x" * 500)
        err = io.StringIO()
        with contextlib.redirect_stderr(err), \
                mock.patch.object(admission, "_save_atomic",
                                  side_effect=huge):
            admission.release({"pid": os.getpid(), "run_id": "rel-bound"},
                              state_file=str(self.state))
        text = err.getvalue()
        self.assertIn("lease release failed", text)
        self.assertIn("[truncated", text)
        self.assertNotIn("x" * 250, text)
        self.assertLess(len(text), 400)


if __name__ == "__main__":
    unittest.main()