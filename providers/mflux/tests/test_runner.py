#!/usr/bin/env python3
"""One-shot runner tests for the mflux local runtime profile.

The runner (`providers/mflux/run.py`) is a one-shot stdlib runner: it
resolves the caller's model id against the LOCAL INSTALL PRESET (the
tracked declaration carries no installed-pack inventory),
takes the one-shot admission lease the way
providers/jev-audio/jev_audio/admission.py does (refusal BEFORE the
runtime is contacted, exit 5 + a refusal receipt), invokes the model's
PER-MODEL ENTRY — the per-family CLI the local runtime actually exposes
(mflux 0.24.0 has no generic `mflux run`) — for the requested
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
try:
    import fcntl  # POSIX flock — the admission state lock precedent
except ImportError:  # non-POSIX: the lock-timeout tests skip
    fcntl = None
import io
import json
import os
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

TESTS_DIR = Path(__file__).resolve().parent
PROVIDER_DIR = TESTS_DIR.parent
REPO_ROOT = PROVIDER_DIR.parent.parent
# The real T5 generator (scripts/local-install-preset.py): the e2e shape
# agreement test drives it through its public CLI only, stdlib only.
INSTALL_PRESET_SCRIPT = REPO_ROOT / "scripts" / "local-install-preset.py"
sys.path.insert(0, str(PROVIDER_DIR))

import admission  # noqa: E402  (self-contained sibling, same dir)
import run  # noqa: E402

PROFILE = PROVIDER_DIR / "local-profile.json"

# EXAMPLE model ids — deliberately not this host's installed packs (the
# tracked test suite never carries the installed-pack inventory).
MODEL_A = "example-org/image-pack-alpha"
MODEL_B = "example-org/image-pack-beta"
MODEL_UP = "example-org/upscale-pack"
MODEL_PLAIN = "example-org/plain-pack"
# A declaration that lists its OWN models (the classic shape): the
# declared set, never the preset, when `models` is present and non-empty.
MODEL_DECLARED = "example-org/declared-pack-alpha"
MODEL_DECLARED_ENTRY = "example-org/declared-pack-beta"
ABSENT = "example-org/pack-not-installed"
# A model of ANOTHER provider's section in the local install preset
# artifact: it must NEVER resolve mflux models — the adapter's
# per-provider entry is the adapter's alone.
MODEL_JEV = "example-org/audio-decision-pack"

# Sentinel for `_write_profile`: the key is left untouched unless given.
_UNSET = object()

# The per-family CLI entry points the local runtime exposes (mflux 0.24.0
# has per-family CLIs, not a single generic run). The preset maps each
# example model id to its family entry.
ENTRY_A = {"binary": "mflux-generate-z-image-turbo",
           "argv_template": ["--model", "{model_id}"]}
ENTRY_B = {"binary": "mflux-generate-flux2",
           "argv_template": ["--model", "{model_id}"]}
ENTRY_UP = {"binary": "mflux-upscale-seedvr2",
            "argv_template": ["--input", "{model_id}"]}

# The stub records its argv and exits with MFLUX_TEST_EXIT (default 0):
# the tests assert the per-model entry selected the right CLI and the
# {model_id} placeholder was filled with the CALLER's model id (never
# substituted), and that the stub was / was not contacted.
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

# Sabotage stubs: the stub runs BETWEEN acquire and the runner's
# finally-path release, so it can force the release-path I/O failures. Both exit with MFLUX_TEST_EXIT (default 0): whatever the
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

    # --- helpers for the install-preset-artifact tests ---------------------

    def _install_preset_document(self, models, extra_sections=None):
        """An in-memory local install preset artifact: the adapter's
        per-provider entry (the models list the one-shot adapters
        resolve) plus any other provider sections — which must NEVER
        resolve this adapter's models."""
        providers = {
            "mflux": {
                "provider": "mflux",
                "shape": "one-shot-cli",
                "declaration": "providers/mflux/local-profile.json",
                "models": models,
            },
        }
        if extra_sections:
            providers.update(extra_sections)
        return {
            "preset_version": 1,
            "registry_source": "the host's model registry (external to this repository)",
            "providers": providers,
        }

    def _install_preset_home(self, text=None, document=None):
        """Point the runner's DEFAULT resolution at a temp HOME carrying
        a local install preset artifact at the default location (outside
        every repository); write `text` (raw) or the
        `document` (JSON) into it. Returns the artifact path."""
        home = self.dir / "home"
        artifact = home / ".config" / "jai-inference" / "local-install.json"
        artifact.parent.mkdir(parents=True, exist_ok=True)
        if text is not None:
            artifact.write_text(text, encoding="utf-8")
        elif document is not None:
            artifact.write_text(
                json.dumps(document, indent=2, ensure_ascii=False) + "\n",
                encoding="utf-8")
        patcher = mock.patch.dict(os.environ, {"HOME": str(home)})
        patcher.start()
        self.addCleanup(patcher.stop)
        return artifact

    def _drop_preset_env(self):
        """Remove MFLUX_LOCAL_PRESET for the current test so the
        runner's DEFAULT resolution path is exercised (never the env
        override): patch.dict snapshots the env and restores the
        variable when the cleanup stops it."""
        patcher = mock.patch.dict(os.environ)
        patcher.start()
        self.addCleanup(patcher.stop)
        del os.environ["MFLUX_LOCAL_PRESET"]

    # --- success path: per-model entry selection + receipt identity ------

    def test_success_uses_the_per_model_entry_and_engine_scoped_identity(self):
        code, out, err = self._run("--model", MODEL_A,
                                   "--receipt", str(self.receipt))
        self.assertEqual(code, 0, err)
        self.assertIn("RUN OK identity=mflux+%s" % MODEL_A, out)
        doc = json.loads(self.receipt.read_text())
        # The engine-scoped pair, never the bare id.
        self.assertEqual(doc["model_identity"], "mflux+" + MODEL_A)
        self.assertEqual(doc["provider_kind"], "one-shot-cli")
        self.assertEqual(doc["provider"], "mflux")
        self.assertEqual(doc["model_id"], MODEL_A)
        self.assertEqual(doc["exit_status"], 0)
        self.assertFalse(doc["admission"]["refused"])
        # The model ran through ITS per-family CLI entry — not a
        # generic `mflux run` — with {model_id} filled from the CALLER's
        # id (never substituted).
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
        # entry. The default entry binary is stubbed in setUp.
        code, out, err = self._run("--model", MODEL_PLAIN,
                                   "--receipt", str(self.receipt))
        self.assertEqual(code, 0, err)
        doc = json.loads(self.receipt.read_text())
        self.assertEqual(doc["model_identity"], "mflux+" + MODEL_PLAIN)
        self.assertEqual(
            json.loads(self.marker.read_text())["argv"],
            ["--model", MODEL_PLAIN])

    # --- Named errors, never a fallback ------------------------------------

    def test_model_absent_from_the_preset_is_named_never_a_fallback(self):
        code, out, err = self._run("--model", ABSENT,
                                   "--receipt", str(self.receipt))
        self.assertEqual(code, 1, out)
        self.assertIn("RUN FAIL reason=model-absent", out)
        self.assertIn(ABSENT, out)
        self.assertNotIn("RUN OK", out)
        self.assertFalse(self.receipt.exists())
        # The CLI was never contacted: no fallback or substitution to a
        # preset model.
        self.assertFalse(self.marker.exists())

    def test_missing_preset_is_a_named_error(self):
        # The tracked declaration carries no installed-pack inventory:
        # without the local preset the installed set cannot be resolved,
        # and that is the named error `invalid-profile` — never a silent
        # empty set and never a fallback.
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

    # --- The local-preset fallback applies ONLY when the declaration's
    #     `models` is absent or an EMPTY list; a `models` list that is
    #     present and non-empty but malformed is the named error
    #     `invalid-profile` — never a preset fallback and never a success.

    def test_absent_models_declaration_resolves_from_the_local_preset(self):
        # The absent-declaration shape: the tracked declaration carries no
        # installed-pack inventory, so the installed set is resolved from
        # the local-only install preset.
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
        # error `model-absent`, never a fallback into the preset.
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

    # --- Wiring: the local install preset artifact --------------------------
    #
    # The artifact ($HOME/.config/jai-inference/local-install.json,
    # produced by scripts/local-install-preset.py) is the runner's
    # DEFAULT resolution target: the adapter resolves its installed set
    # from its per-provider entry inside the artifact
    # (`providers.<provider>.models`). The explicit env override
    # MFLUX_LOCAL_PRESET takes precedence (it names any file, either
    # shape); the named errors are unchanged: a malformed preset is
    # `invalid-profile`, a model not listed is `model-absent` (never
    # a fallback, never a silent empty set).

    def test_install_preset_artifact_resolves_the_installed_set(self):
        # The artifact IS the default resolution target (the wiring gap
        # is closed): with NO env override, the installed set comes from
        # the adapter's per-provider entry inside the artifact.
        self._install_preset_home(document=self._install_preset_document(
            [{"model_id": MODEL_A, "entry": ENTRY_A},
             {"model_id": MODEL_PLAIN}],
            extra_sections={
                # Other providers' sections never resolve mflux models.
                "jev-audio": {
                    "provider": "jev-audio",
                    "shape": "one-shot-cli",
                    "declaration": "providers/jev-audio/local-profile.json",
                    "models": [{"model_id": MODEL_JEV}],
                },
                "neutrino-2": {
                    "provider": "neutrino-2",
                    "shape": "resident-server",
                    "declaration": "providers/neutrino-2/local-profile.json",
                    "served_models": ["neutrino-2"],
                },
            }))
        self._drop_preset_env()
        code, out, err = self._run("--model", MODEL_A,
                                   "--receipt", str(self.receipt))
        self.assertEqual(code, 0, err)
        self.assertIn("RUN OK identity=mflux+%s" % MODEL_A, out)
        self.assertEqual(
            json.loads(self.marker.read_text())["argv"],
            ["--model", MODEL_A])
        # A model WITHOUT an entry override in the artifact runs through
        # the profile's declared default entry.
        self.marker.unlink()
        code, out, err = self._run("--model", MODEL_PLAIN)
        self.assertEqual(code, 0, err)
        self.assertEqual(
            json.loads(self.marker.read_text())["argv"],
            ["--model", MODEL_PLAIN])
        # The per-provider entry is THE adapter's alone: a model listed
        # under ANOTHER provider's section is model-absent here — never a
        # cross-provider resolution.
        self.marker.unlink()
        code, out, err = self._run("--model", MODEL_JEV)
        self.assertEqual(code, 1, out)
        self.assertIn("RUN FAIL reason=model-absent", out)
        self.assertFalse(self.marker.exists())

    def test_env_override_takes_precedence_over_the_install_preset(self):
        # Both sources exist and DISAGREE: the explicit env override
        # (MFLUX_LOCAL_PRESET, the flat shape) wins — the artifact at the
        # default location is never consulted while the override is set.
        # A model only in the artifact is `model-absent`, never a
        # fallback across sources. (Precedence pin: it holds before
        # AND after the wiring because the override never yielded to
        # anything — the RED that makes the artifact a competing source
        # is the resolution test above.)
        self._install_preset_home(document=self._install_preset_document(
            [{"model_id": MODEL_A, "entry": ENTRY_A}]))
        self._write_preset(models=[
            {"model_id": MODEL_B, "entry": ENTRY_B}])
        code, out, err = self._run("--model", MODEL_B,
                                   "--receipt", str(self.receipt))
        self.assertEqual(code, 0, err)
        self.assertIn("RUN OK identity=mflux+%s" % MODEL_B, out)
        # The override's per-model entry selected the family CLI.
        self.assertEqual(
            json.loads(self.receipt.read_text())["argv"][0].split("/")[-1],
            "mflux-generate-flux2")
        self.marker.unlink()
        code, out, err = self._run("--model", MODEL_A)
        self.assertEqual(code, 1, out)
        self.assertIn("RUN FAIL reason=model-absent", out)
        self.assertFalse(self.marker.exists())

    def test_env_override_accepts_the_install_preset_shape(self):
        # The override seam accepts EITHER shape: pointing
        # MFLUX_LOCAL_PRESET at a local-install-preset artifact resolves
        # through the per-provider entry too (the loader is structural,
        # never one shape per source).
        override = self.dir / "override-install-preset.json"
        override.write_text(json.dumps(self._install_preset_document(
            [{"model_id": MODEL_A, "entry": ENTRY_A}])))
        with mock.patch.dict(
                os.environ, {"MFLUX_LOCAL_PRESET": str(override)}):
            code, out, err = self._run("--model", MODEL_A,
                                       "--receipt", str(self.receipt))
        self.assertEqual(code, 0, err)
        self.assertIn("RUN OK identity=mflux+%s" % MODEL_A, out)

    def test_missing_install_preset_artifact_is_invalid_profile(self):
        # The default target is REQUIRED: no artifact at the default
        # location -> the named error `invalid-profile` naming the
        # artifact — never a silent empty set, never a fallback.
        self._install_preset_home()
        self._drop_preset_env()
        code, out, err = self._run("--model", MODEL_A)
        self.assertEqual(code, 1, out)
        self.assertIn("RUN FAIL reason=invalid-profile", out)
        self.assertIn("local-install.json", out)
        self.assertFalse(self.marker.exists())

    def test_malformed_install_preset_artifact_is_invalid_profile(self):
        # Every malformed artifact is the named error `invalid-profile`,
        # naming the artifact; the CLI is never contacted and no receipt
        # is written. Includes an artifact that carries NO section for
        # this provider (the installed set cannot be resolved from it).
        artifact = self._install_preset_home()
        self._drop_preset_env()
        cases = {
            "not json": "not json at all",
            "json array": "[1, 2]",
            "neither shape": '{"provider": "mflux"}',
            "providers not a mapping": '{"providers": "nope"}',
            "no mflux section": ('{"providers": {"neutrino-2": '
                                '{"served_models": ["neutrino-2"]}}}'),
            "section without models": ('{"providers": {"mflux": '
                                       '{"provider": "mflux"}}}'),
            "models not a list": ('{"providers": {"mflux": '
                                  '{"models": "nope"}}}'),
            "malformed model entry": ('{"providers": {"mflux": '
                                      '{"models": ["hello"]}}}'),
        }
        for name, text in cases.items():
            with self.subTest(case=name):
                artifact.write_text(text, encoding="utf-8")
                self.marker.unlink(missing_ok=True)
                code, out, err = self._run("--model", MODEL_A)
                self.assertEqual(code, 1, out)
                self.assertIn("RUN FAIL reason=invalid-profile", out)
                # The failure names THE artifact (the default target),
                # never a silent skip into another source.
                self.assertIn("local-install.json", out)
                self.assertNotIn("RUN OK", out)
                self.assertFalse(self.marker.exists())
                self.assertFalse(self.receipt.exists())

    def test_model_absent_from_the_install_preset_artifact_is_named(self):
        # A model the artifact does not list is the named error
        # `model-absent` — checked before any admission state is touched,
        # never a fallback to a listed model.
        self._install_preset_home(document=self._install_preset_document(
            [{"model_id": MODEL_A, "entry": ENTRY_A}]))
        self._drop_preset_env()
        code, out, err = self._run("--model", MODEL_B)
        self.assertEqual(code, 1, out)
        self.assertIn("RUN FAIL reason=model-absent", out)
        self.assertIn(MODEL_B, out)
        # The resolved set is echoed for the operator's eye only.
        self.assertIn(MODEL_A, out)
        self.assertNotIn("RUN OK", out)
        self.assertFalse(self.marker.exists())
        self.assertFalse(self.receipt.exists())

    def test_real_install_preset_script_output_is_what_the_runner_resolves(self):
        # End-to-end shape agreement: the artifact the REAL
        # generator writes at the default location is exactly what the
        # runner's default resolution consumes — the two halves of the
        # contract pinned together, through their public surfaces only.
        home = self.dir / "home-e2e"
        proc = subprocess.run(
            [sys.executable, str(INSTALL_PRESET_SCRIPT),
             "--model", "mflux=%s" % MODEL_A,
             "--model", "mflux=%s" % MODEL_PLAIN,
             "--entry", "mflux=%s=%s" % (MODEL_A, ENTRY_A["binary"])],
            capture_output=True, text=True,
            env=dict(os.environ, HOME=str(home)))
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertIn("PRESET OK wrote", proc.stdout)
        self.assertIn(str(home / ".config" / "jai-inference"
                          / "local-install.json"), proc.stdout)
        patcher = mock.patch.dict(os.environ, {"HOME": str(home)})
        patcher.start()
        self.addCleanup(patcher.stop)
        self._drop_preset_env()
        code, out, err = self._run("--model", MODEL_A,
                                   "--receipt", str(self.receipt))
        self.assertEqual(code, 0, err)
        self.assertIn("RUN OK identity=mflux+%s" % MODEL_A, out)
        self.assertEqual(
            json.loads(self.marker.read_text())["argv"],
            ["--model", MODEL_A])
        # The model the generator recorded WITHOUT an entry override runs
        # through the profile's declared default entry.
        self.marker.unlink()
        code, out, err = self._run("--model", MODEL_PLAIN)
        self.assertEqual(code, 0, err)
        self.assertEqual(
            json.loads(self.marker.read_text())["argv"],
            ["--model", MODEL_PLAIN])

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

    # --- Best-effort lease release (the finally-path contract) -------------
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

    # --- The five pending advisories (odd S2 / T2) --------------------------
    #
    # Each advisory is pinned through the public entry points (run.main /
    # admission.acquire) with the named-error and exit-code conventions of
    # providers/mflux/README.md: validation errors exit 2, named failures
    # exit 1, admission refusals exit 5 with a refusal receipt and the
    # runtime never contacted.

    def test_non_finite_timeout_is_a_validation_error(self):
        # --timeout accepts only finite numbers: NaN and infinity are
        # refused as validation errors (exit 2) like the <= 0 refusal —
        # never passed through to the lease or the CLI child.
        for bad in ("nan", "NaN", "inf", "-inf", "Infinity"):
            with self.subTest(timeout=bad):
                code, out, err = self._run("--model", MODEL_A,
                                           "--timeout", bad,
                                           "--receipt", str(self.receipt))
                self.assertEqual(code, 2, err)
                self.assertEqual(out, "")
                self.assertIn("--timeout", err)
                self.assertNotIn("Traceback", err)
                # Nothing was contacted or written; no admission state.
                self.assertFalse(self.marker.exists())
                self.assertFalse(self.receipt.exists())
                self.assertFalse(self.state.exists())

    def test_nonpositive_timeout_is_still_a_validation_error(self):
        # The previous <= 0 refusal holds after the finiteness guard.
        for bad in ("0", "-1"):
            with self.subTest(timeout=bad):
                code, out, err = self._run("--model", MODEL_A,
                                          "--timeout", bad)
                self.assertEqual(code, 2, err)
                self.assertIn("--timeout", err)
                self.assertFalse(self.marker.exists())
                self.assertFalse(self.state.exists())

    def test_non_string_argv_tokens_are_invalid_profile(self):
        # A non-string argv_template token — in the declaration's entry,
        # in a declared per-model entry, or in a preset per-model entry —
        # is the named error `invalid-profile`, never a Python
        # TypeError/AttributeError leaking from the argv build.
        good_entry = {"binary": ENTRY_A["binary"],
                      "argv_template": ["--model", "{model_id}"]}
        bad_entry = {"binary": ENTRY_A["binary"],
                     "argv_template": ["--model", 42]}
        base = json.loads(PROFILE.read_text())
        # (profile entry, declared models, preset models): the
        # "declaration entry" case rides the DEFAULT entry (a preset
        # model WITHOUT a per-model override), so the malformed
        # declaration entry is the one the argv build would use.
        cases = {
            "declaration entry": (bad_entry, [],
                                  [{"model_id": MODEL_A}]),
            "declared model entry": (good_entry,
                                     [{"model_id": MODEL_A,
                                       "entry": bad_entry}],
                                     [{"model_id": MODEL_A,
                                       "entry": ENTRY_A}]),
        }
        for name, (entry, models, preset_models) in cases.items():
            with self.subTest(case=name):
                doc = json.loads(json.dumps(base))
                doc["entry"] = entry
                doc["models"] = models
                path = self.dir / ("profile-%s.json"
                                   % name.replace(" ", "_"))
                path.write_text(json.dumps(doc))
                self._write_preset(preset_models)
                code, out, err = self._run("--model", MODEL_A,
                                           "--profile", str(path))
                self.assertEqual(code, 1, out)
                self.assertIn("RUN FAIL reason=invalid-profile", out)
                self.assertIn("argv_template", out)
                self.assertIn("must be strings", out)
                self.assertNotIn("Traceback", out + err)
                self.assertFalse(self.marker.exists())
                self.assertFalse(self.receipt.exists())
        # The preset per-model entry is validated with the same guards.
        with self.subTest(case="preset model entry"):
            self._write_preset([{"model_id": MODEL_A,
                                 "entry": bad_entry}])
            code, out, err = self._run("--model", MODEL_A)
            self.assertEqual(code, 1, out)
            self.assertIn("RUN FAIL reason=invalid-profile", out)
            self.assertIn("argv_template", out)
            self.assertIn("must be strings", out)
            self.assertNotIn("Traceback", out + err)
            self.assertFalse(self.marker.exists())
            self.assertFalse(self.receipt.exists())

    def test_acquire_os_error_is_a_named_admission_refusal(self):
        # An OS failure on the admission state-lock path (lock open /
        # mkdir): the named admission refusal `state_error` — exit 5,
        # refusal receipt, the runtime never contacted — never a bare
        # traceback, and no stale lease or state is left behind.
        # R3-003: the OSError is INJECTED deterministically on the lock
        # path — the same branch a read-only state directory would
        # take — so the test proves the `state_error` branch regardless
        # of privilege (a chmod-based failure would NOT fail in a
        # root-like environment where chmod grants no denial).
        injected = OSError(13, "Permission denied")

        def failing_state_lock(path):
            raise injected

        with mock.patch.object(admission, "_state_lock", failing_state_lock):
            code, out, err = self._run("--model", MODEL_A,
                                       "--receipt", str(self.receipt))
        self.assertEqual(code, 5, err)
        self.assertEqual(out, "")
        self.assertIn("admission refused", err)
        self.assertIn("admission state unavailable", err)
        self.assertIn("runtime not started", err)
        self.assertNotIn("Traceback", err)
        doc = json.loads(self.receipt.read_text())
        self.assertEqual(
            doc["admission"],
            {"refused": True, "reason": "state_error",
             "cap": None, "active": None})
        self.assertEqual(doc["exit_status"], 5)
        self.assertFalse(self.marker.exists())
        # No stale lease or state: neither the state file nor its lock
        # sibling was created.
        self.assertFalse(self.state.exists())
        self.assertFalse((self.dir / "admission.json.lock").exists())
        # R2-001: a `state_error` refusal increments NO durable counter
        # — the state surface is unavailable (the refusal IS that OS
        # failure), so the docs state exactly which refusals the
        # durable counters include; nothing is pretended. The refusal
        # still surfaces via stderr and the refusal receipt.
        self.assertFalse(Path(str(self.state) + ".locktimeouts").exists())
        self.assertEqual(admission.status()["refused_total"], 0)

    def test_state_error_refusal_detail_is_bounded(self):
        # R2-002: the bounded-text limit covers BOTH uses — the
        # release-failure warning AND the `state_error` refusal detail:
        # a pathological OSError message is truncated in the refusal
        # message, never floods stderr, and the bound has a name that
        # covers both uses.
        huge = OSError("x" * 500)

        def failing_state_lock(path):
            raise huge

        with mock.patch.object(admission, "_state_lock", failing_state_lock):
            with self.assertRaises(admission.AdmissionRefused) as ctx:
                admission.acquire(1, state_file=str(self.state))
        self.assertEqual(ctx.exception.reason, "state_error")
        message = str(ctx.exception)
        self.assertIn("[truncated", message)
        self.assertNotIn("x" * 250, message)
        self.assertLess(len(message), 400)
        # The bound's name covers both uses (warning texts AND the
        # state_error refusal detail) — R2-002.
        self.assertEqual(admission.BOUNDED_ERROR_TEXT_LIMIT, 200)

    @unittest.skipIf(fcntl is None, "flock unavailable (non-POSIX)")
    def test_lock_timeout_refusal_increments_the_durable_counter(self):
        # The state lock held elsewhere beyond the bounded wait refuses
        # with `lock_timeout` — and the refusal is durably COUNTED: in
        # the DEDICATED bounded lock-timeout counter (one small JSON
        # document under its own lock, NEVER the state file's leases
        # list), folded into the reported refused_total. The lock is
        # held through a second open file description (flock locks are
        # per description, so the contention is real in-process); the
        # bounded wait is shrunk for the test.
        self.state.write_text(json.dumps(
            {"leases": [], "refused_total": 0}))
        before = self.state.read_bytes()
        holder = os.open(str(self.state) + ".lock",
                         os.O_CREAT | os.O_RDWR, 0o644)
        fcntl.flock(holder, fcntl.LOCK_EX)
        self.addCleanup(lambda: (fcntl.flock(holder, fcntl.LOCK_UN),
                                 os.close(holder)))
        with mock.patch.object(admission, "LOCK_WAIT_S", 0.2), \
                mock.patch.object(admission, "LOCK_POLL_S", 0.01):
            with self.assertRaises(admission.AdmissionRefused) as ctx:
                admission.acquire(1, state_file=str(self.state))
        self.assertEqual(ctx.exception.reason, "lock_timeout")
        # The refusal is counted — durably — in the DEDICATED bounded
        # counter file (a single small JSON document) and folded into
        # the reported refused_total.
        counter = Path(str(self.state) + ".locktimeouts")
        doc = json.loads(counter.read_text(encoding="utf-8"))
        self.assertEqual(doc, {"lock_timeout_refused_total": 1})
        self.assertEqual(admission.status()["refused_total"], 1)
        # The state file itself was NEVER rewritten by the refusal
        # accounting (the reviewed race): byte-identical, the leases
        # list untouched.
        self.assertEqual(self.state.read_bytes(), before)

    @unittest.skipIf(fcntl is None, "flock unavailable (non-POSIX)")
    def test_lock_timeout_refusal_at_runner_level_is_named_and_counted(self):
        # End to end through run.main: the held lock makes the runner's
        # acquire refuse with `lock_timeout` — exit 5, refusal receipt
        # naming the reason, the runtime never contacted — and the
        # dedicated bounded counter records the refusal.
        self.state.write_text(json.dumps(
            {"leases": [], "refused_total": 0}))
        before = self.state.read_bytes()
        holder = os.open(str(self.state) + ".lock",
                         os.O_CREAT | os.O_RDWR, 0o644)
        fcntl.flock(holder, fcntl.LOCK_EX)
        self.addCleanup(lambda: (fcntl.flock(holder, fcntl.LOCK_UN),
                                 os.close(holder)))
        with mock.patch.object(admission, "LOCK_WAIT_S", 0.2), \
                mock.patch.object(admission, "LOCK_POLL_S", 0.01):
            code, out, err = self._run("--model", MODEL_A,
                                       "--receipt", str(self.receipt))
        self.assertEqual(code, 5, err)
        self.assertEqual(out, "")
        self.assertIn("admission refused", err)
        self.assertIn("runtime not started", err)
        self.assertNotIn("Traceback", err)
        doc = json.loads(self.receipt.read_text())
        self.assertTrue(doc["admission"]["refused"])
        self.assertEqual(doc["admission"]["reason"], "lock_timeout")
        self.assertFalse(self.marker.exists())
        # The refusal is durably counted in the dedicated bounded
        # counter and folded into the reported refused_total; the state
        # file itself was NEVER rewritten by the accounting.
        self.assertEqual(admission.status()["refused_total"], 1)
        counter = Path(str(self.state) + ".locktimeouts")
        self.assertTrue(counter.exists())
        self.assertEqual(json.loads(counter.read_text(encoding="utf-8")),
                         {"lock_timeout_refused_total": 1})
        self.assertEqual(self.state.read_bytes(), before)

    @unittest.skipIf(fcntl is None, "flock unavailable (non-POSIX)")
    def test_lock_timeout_recording_never_reads_or_writes_the_state_file(self):
        # The reviewed race (R2-001 / R4-LockTimeoutCounterRace): the
        # old unlocked whole-state read-modify-write could clobber the
        # lock holder's saved lease list under contention. Pin the fix
        # at the mechanism level: the lock-timeout refusal accounting
        # must NEVER read or write the state file — it counts in the
        # dedicated bounded counter (its own lock, atomic replace) instead
        # — so the holder's leases
        # survive by construction and the refusal is still counted.
        self.state.write_text(json.dumps({"leases": [], "refused_total": 0}))
        holder = os.open(str(self.state) + ".lock",
                         os.O_CREAT | os.O_RDWR, 0o644)
        fcntl.flock(holder, fcntl.LOCK_EX)
        self.addCleanup(lambda: (fcntl.flock(holder, fcntl.LOCK_UN),
                                 os.close(holder)))
        state_accesses = []
        real_load, real_save = admission._load, admission._save_atomic

        def instrumented_load(path):
            state_accesses.append(("load", str(path)))
            return real_load(path)

        def instrumented_save(path, leases, refused_total):
            state_accesses.append(("save", str(path)))
            return real_save(path, leases, refused_total)

        with mock.patch.object(admission, "_load", instrumented_load), \
                mock.patch.object(admission, "_save_atomic",
                                  instrumented_save), \
                mock.patch.object(admission, "LOCK_WAIT_S", 0.2), \
                mock.patch.object(admission, "LOCK_POLL_S", 0.01):
            with self.assertRaises(admission.AdmissionRefused) as ctx:
                admission.acquire(1, state_file=str(self.state))
        self.assertEqual(ctx.exception.reason, "lock_timeout")
        # The state file was never touched: no unlocked read-modify-
        # write, no lease rewrite.
        self.assertEqual(state_accesses, [])
        self.assertEqual(
            json.loads(self.state.read_text()),
            {"leases": [], "refused_total": 0})
        # The refusal is still durably counted (separate counter).
        self.assertEqual(admission.status()["refused_total"], 1)

    @unittest.skipIf(fcntl is None, "flock unavailable (non-POSIX)")
    def test_lock_timeout_counting_preserves_the_holders_lease(self):
        # Concurrent scenario (deterministic): the lock holder saves its
        # active lease UNDER the lock, then a timed-out waiter counts
        # its refusal while the holder still holds the lock. The
        # holder's lease must SURVIVE, the state file's own fields must
        # be untouched by the waiter's accounting, and the refusal must
        # still be durably counted.
        self.state.write_text(json.dumps({"leases": [], "refused_total": 0}))
        holder = os.open(str(self.state) + ".lock",
                         os.O_CREAT | os.O_RDWR, 0o644)
        fcntl.flock(holder, fcntl.LOCK_EX)
        self.addCleanup(lambda: (fcntl.flock(holder, fcntl.LOCK_UN),
                                 os.close(holder)))
        holder_lease = {"pid": os.getpid(), "started_at": time.time(),
                        "run_id": "holder-lease", "ttl_s": 3600.0}
        # The holder's lease cycle completes UNDER the lock (the
        # realistic writer) before the waiter's accounting runs.
        admission._save_atomic(self.state, [holder_lease], 0)
        with mock.patch.object(admission, "LOCK_WAIT_S", 0.2), \
                mock.patch.object(admission, "LOCK_POLL_S", 0.01):
            with self.assertRaises(admission.AdmissionRefused) as ctx:
                admission.acquire(1, state_file=str(self.state))
        self.assertEqual(ctx.exception.reason, "lock_timeout")
        state = json.loads(self.state.read_text())
        # The holder's lease SURVIVES the waiter's refusal accounting.
        self.assertEqual([l["run_id"] for l in state["leases"]],
                         ["holder-lease"])
        # The state file's own counter field is untouched by the
        # accounting (the old unlocked read-modify-write rewrote the
        # whole state here, clobbering the lease list under contention).
        self.assertEqual(state["refused_total"], 0)
        # The waiter's refusal is still durably counted.
        self.assertEqual(admission.status()["refused_total"], 1)

    @unittest.skipIf(fcntl is None, "flock unavailable (non-POSIX)")
    def test_lock_timeout_counter_is_bounded_under_many_refusals(self):
        # R3-002 / R4-LockTimeoutCounterLoad: the counter is BOUNDED in
        # storage AND read cost: many lock_timeout refusals leave a
        # SINGLE small JSON document (atomic replace under its own
        # dedicated lock), never an unbounded append-only file that
        # status() would read and parse whole on every call. The
        # counter NEVER carries leases, and the state file is never
        # touched by the accounting.
        self.state.write_text(json.dumps(
            {"leases": [], "refused_total": 0}))
        before = self.state.read_bytes()
        holder = os.open(str(self.state) + ".lock",
                         os.O_CREAT | os.O_RDWR, 0o644)
        fcntl.flock(holder, fcntl.LOCK_EX)
        self.addCleanup(lambda: (fcntl.flock(holder, fcntl.LOCK_UN),
                                 os.close(holder)))
        refusals = 30
        with mock.patch.object(admission, "LOCK_WAIT_S", 0.03), \
                mock.patch.object(admission, "LOCK_POLL_S", 0.005):
            for _ in range(refusals):
                with self.assertRaises(admission.AdmissionRefused) as ctx:
                    admission.acquire(1, state_file=str(self.state))
                self.assertEqual(ctx.exception.reason, "lock_timeout")
        counter = Path(str(self.state) + ".locktimeouts")
        # Bounded storage: one small document, regardless of refusal count.
        self.assertLess(counter.stat().st_size, 512)
        doc = json.loads(counter.read_text(encoding="utf-8"))
        self.assertEqual(doc, {"lock_timeout_refused_total": refusals})
        # The counter NEVER carries leases — only the count.
        self.assertEqual(sorted(doc), ["lock_timeout_refused_total"])
        # Bounded read cost: status() reads that one bounded document.
        self.assertEqual(admission.status()["refused_total"], refusals)
        self.assertEqual(self.state.read_bytes(), before)

    @unittest.skipIf(fcntl is None, "flock unavailable (non-POSIX)")
    def test_lock_timeout_counter_lock_contention_warns_and_keeps_the_refusal(self):
        # R3-001 discipline: the counter write is COMPLETE or the loss
        # is never SILENT. The counter has its OWN dedicated lock; if
        # that lock is held beyond the bounded counter wait, the count
        # is NOT recorded — but a bounded stderr warning surfaces, and
        # the named lock_timeout refusal itself still stands (a counter
        # I/O failure never replaces the named refusal).
        self.state.write_text(json.dumps(
            {"leases": [], "refused_total": 0}))
        counter_lock = os.open(str(self.state) + ".locktimeouts.lock",
                               os.O_CREAT | os.O_RDWR, 0o644)
        fcntl.flock(counter_lock, fcntl.LOCK_EX)
        self.addCleanup(lambda: (fcntl.flock(counter_lock, fcntl.LOCK_UN),
                                 os.close(counter_lock)))
        holder = os.open(str(self.state) + ".lock",
                         os.O_CREAT | os.O_RDWR, 0o644)
        fcntl.flock(holder, fcntl.LOCK_EX)
        self.addCleanup(lambda: (fcntl.flock(holder, fcntl.LOCK_UN),
                                 os.close(holder)))
        err = io.StringIO()
        with mock.patch.object(admission, "LOCK_WAIT_S", 0.2), \
                mock.patch.object(admission, "LOCK_POLL_S", 0.01), \
                mock.patch.object(admission, "COUNTER_LOCK_WAIT_S", 0.1), \
                mock.patch.object(admission, "COUNTER_LOCK_POLL_S", 0.01), \
                contextlib.redirect_stderr(err):
            with self.assertRaises(admission.AdmissionRefused) as ctx:
                admission.acquire(1, state_file=str(self.state))
        self.assertEqual(ctx.exception.reason, "lock_timeout")
        self.assertIn("could not record the admission refusal",
                      err.getvalue())
        self.assertNotIn("Traceback", err.getvalue())
        # The count was NOT recorded this time (warned, never silent)...
        self.assertEqual(admission.status()["refused_total"], 0)
        # ...and the state file was never touched by the accounting.
        self.assertEqual(json.loads(self.state.read_text()),
                         {"leases": [], "refused_total": 0})

    def test_oversized_counter_file_fails_closed_before_parse(self):
        # R3-001 / S14: the counter loader must NEVER read the whole
        # file unbounded — the read cap is enforced BEFORE parsing, so
        # an oversized external artifact fails CLOSED deterministically
        # (count 0: a valid padded counter INSIDE the oversized
        # document is not trusted, which proves the cap fires before the
        # parse), with a bounded warning and no uncaught exception. The
        # state file and leases are never touched, and the next recorded
        # refusal's COMPLETE atomic replace HEALS the artifact (bounded
        # storage restored).
        counter = Path(str(self.state) + ".locktimeouts")
        # A fixed pad far beyond any sane read cap: a whole-file read
        # would parse the padded counter 5; the bounded loader must NOT.
        oversized = json.dumps(
            {"lock_timeout_refused_total": 5,
             "pad": "x" * 16384})
        counter.write_text(oversized)
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            self.assertEqual(
                admission._lock_timeout_refusal_count(self.state), 0)
        self.assertIn("could not be trusted", err.getvalue())
        self.assertNotIn("Traceback", err.getvalue())
        # status() folds the fail-closed 0 — the padded 5 inside the
        # oversized document was never parsed (cap before parse).
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(admission.status()["refused_total"], 0)
        self.assertFalse(self.state.exists())
        # The next recorded refusal HEALS the oversized artifact: one
        # small document, bounded storage restored, state untouched.
        with contextlib.redirect_stderr(io.StringIO()):
            admission._record_lock_timeout_refusal(self.state)
        doc = json.loads(counter.read_text(encoding="utf-8"))
        self.assertEqual(doc, {"lock_timeout_refused_total": 1})
        self.assertLess(counter.stat().st_size, 512)
        self.assertFalse(self.state.exists())

    def test_corrupt_counter_file_fails_closed_with_warning(self):
        # R3-001 / S14: a corrupt (non-JSON) counter document fails
        # CLOSED deterministically — count 0, a bounded stderr warning,
        # no uncaught exception — and the state file is never touched.
        counter = Path(str(self.state) + ".locktimeouts")
        counter.write_text("not json at all {{{")
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            self.assertEqual(
                admission._lock_timeout_refusal_count(self.state), 0)
        self.assertIn("could not be trusted", err.getvalue())
        self.assertNotIn("Traceback", err.getvalue())
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(admission.status()["refused_total"], 0)
        self.assertFalse(self.state.exists())

    def test_deeply_nested_counter_document_fails_closed_not_recursionerror(self):
        # R3-001 / S14: the parser of a deeply nested document can raise
        # RecursionError — the loader must catch it and fail CLOSED
        # (count 0, bounded warning), never propagate an uncaught
        # RecursionError through status()/accounting. This host's C
        # scanner tolerates nesting within the read cap, so the parser
        # fault is injected deterministically (the R3-003 precedent: a
        # failure branch never depends on privilege/environment).
        counter = Path(str(self.state) + ".locktimeouts")
        counter.write_text(json.dumps({"lock_timeout_refused_total": 0}))
        err = io.StringIO()
        with mock.patch.object(admission.json, "loads",
                               side_effect=RecursionError("too deep")), \
                contextlib.redirect_stderr(err):
            self.assertEqual(
                admission._lock_timeout_refusal_count(self.state), 0)
        self.assertIn("could not be trusted", err.getvalue())
        self.assertNotIn("Traceback", err.getvalue())
        # status() folds the fail-closed 0 — no uncaught RecursionError.
        with mock.patch.object(admission.json, "loads",
                               side_effect=RecursionError("too deep")), \
                contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(admission.status()["refused_total"], 0)
        self.assertFalse(self.state.exists())

    def test_unreadable_counter_file_fails_closed_with_warning(self):
        # R3-001 / S14 + the R3-003 discipline: the unreadable case is
        # deterministic regardless of privilege — the counter path IS a
        # DIRECTORY, so opening it is an OSError on every platform (a
        # chmod-based denial would NOT fail in a root-like environment).
        # The loader fails CLOSED (count 0, bounded warning, no uncaught
        # exception), the accounting path never propagates, and neither
        # the state file nor leases are touched.
        counter = Path(str(self.state) + ".locktimeouts")
        counter.mkdir()
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            self.assertEqual(
                admission._lock_timeout_refusal_count(self.state), 0)
        self.assertIn("could not be trusted", err.getvalue())
        self.assertNotIn("Traceback", err.getvalue())
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(admission.status()["refused_total"], 0)
        self.assertFalse(self.state.exists())
        # The accounting path over an unreadable counter warns (bounded)
        # and never raises an uncaught exception.
        err2 = io.StringIO()
        with contextlib.redirect_stderr(err2):
            admission._record_lock_timeout_refusal(self.state)
        self.assertIn("could not be trusted", err2.getvalue())
        self.assertNotIn("Traceback", err2.getvalue())
        self.assertFalse(self.state.exists())

    def test_subprocess_oserror_is_a_named_runtime_failure(self):
        # An OSError from the exec itself (the resolved binary vanished
        # or became non-executable, or the OS refused the fork) is the
        # named runtime failure `runtime-failed` on the existing
        # runtime-failure exit/receipt path — never an uncaught
        # traceback — and the lease is still released.
        with mock.patch("run.subprocess.run",
                        side_effect=OSError(2, "Exec format error")):
            code, out, err = self._run("--model", MODEL_A,
                                       "--receipt", str(self.receipt))
        self.assertEqual(code, 1, out)
        self.assertIn("RUN FAIL reason=runtime-failed", out)
        self.assertNotIn("Traceback", out + err)
        doc = json.loads(self.receipt.read_text())
        self.assertIsNone(doc["exit_status"])
        self.assertFalse(doc["timeout"]["exceeded"])
        self.assertFalse(doc["admission"]["refused"])
        # The child never ran; the lease did not leak.
        self.assertFalse(self.marker.exists())
        self.assertEqual(self._leases(), [])


if __name__ == "__main__":
    unittest.main()