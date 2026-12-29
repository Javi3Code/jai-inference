#!/usr/bin/env python3
"""Tests for the local-only install preset manager (T5; S4, S5).

`scripts/local-install-preset.py` is the operator script that manages the
LOCAL-ONLY install preset artifact at
`$HOME/.config/jai-inference/local-install.json` (outside every repository,
never committed): it records which local runtime profiles are installed on
this host and, for one-shot adapters, the model-id -> per-model entry
mapping the adapters resolve — the exact shape `providers/mflux/run.py`
already expects (`{"model_id": "...", "entry": {"binary": "...",
"argv_template": [...]}}`, validated by run.py's `_validated_model_entry`
guards).

The suite drives the script ONLY through its public CLI (subprocess,
stdlib-only, hermetic HOME via a fresh temp dir per test):

- `--dry-run` writes nothing (not even the config directory);
- create + re-run is idempotent (byte-identical artifact, the second run
  reports no change and rewrites nothing);
- `--uninstall` removes ONLY the managed artifact — never a sibling file,
  never anything else — and is a clean no-op when the artifact is absent;
- no path inside the repository is ever written: an `--out` inside the
  checkout is the named refusal `repo-write` (exit 2) and creates nothing;
- the recorded mapping carries the shape run.py resolves (non-blank
  model_id; an entry override needs {binary, argv_template} with a
  non-absolute binary), and the artifact points at the single source of
  host model facts `local_llm/docs/models/registry.md` instead of
  duplicating its rows (S5);
- usage/validation errors are named and exit 2: unknown profile, an entry
  for an undeclared model, an absolute entry binary, a duplicate model id,
  and `--uninstall` combined with declaration flags.

Stdlib only — no pytest, no third-party dependency, matching the repo's
portable python suites.
"""
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPT = REPO_ROOT / "scripts" / "local-install-preset.py"

# A model id used by the tests is a synthetic fixture, never this host's
# inventory: the tests must not carry real installed model ids (S4).
FIXTURE_PACK_A = "fixture-org/pack-a"
FIXTURE_PACK_B = "fixture-org/pack-b"
FIXTURE_CLI = "fixture-generate-family"


class PresetTestBase(unittest.TestCase):
    """Each test gets a fresh temp HOME; the script's default artifact
    path then resolves inside the temp dir, never the real user config."""

    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="jai-local-preset-test.")
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.home = Path(self.tmp) / "home"
        self.home.mkdir()
        self.artifact = (self.home / ".config" / "jai-inference"
                         / "local-install.json")

    def run_script(self, *args, expect=None, home=True):
        env = dict(os.environ)
        if home:
            env["HOME"] = str(self.home)
        proc = subprocess.run(
            [sys.executable, str(SCRIPT), *args],
            capture_output=True, text=True, env=env, cwd=str(REPO_ROOT))
        if expect is not None:
            self.assertEqual(
                proc.returncode, expect,
                "exit %d (expected %d)\nstdout: %s\nstderr: %s"
                % (proc.returncode, expect, proc.stdout, proc.stderr))
        return proc

    def load_artifact(self):
        return json.loads(self.artifact.read_text(encoding="utf-8"))


class DryRunTest(PresetTestBase):

    def test_dry_run_writes_nothing(self):
        proc = self.run_script(
            "--dry-run",
            "--model", "mflux=%s" % FIXTURE_PACK_A,
            "--model", "mflux=%s" % FIXTURE_PACK_B,
            "--entry", "mflux=%s=%s" % (FIXTURE_PACK_B, FIXTURE_CLI),
            expect=0)
        self.assertFalse(
            self.artifact.exists(),
            "--dry-run must not create the artifact")
        self.assertFalse(
            (self.home / ".config").exists(),
            "--dry-run must not even create the config directory")
        self.assertIn("would write", proc.stdout)
        self.assertIn(str(self.artifact), proc.stdout)
        # The dry-run plan itself must carry the declared set.
        plan = proc.stdout[proc.stdout.index("{"):]
        doc = json.loads(plan)
        models = doc["providers"]["mflux"]["models"]
        self.assertEqual([m["model_id"] for m in models],
                         [FIXTURE_PACK_A, FIXTURE_PACK_B])
        self.assertEqual(
            models[1]["entry"],
            {"binary": FIXTURE_CLI,
             "argv_template": ["--model", "{model_id}"]})

    def test_dry_run_is_deterministic(self):
        first = self.run_script("--dry-run", "--model",
                                "mflux=%s" % FIXTURE_PACK_A, expect=0)
        second = self.run_script("--dry-run", "--model",
                                 "mflux=%s" % FIXTURE_PACK_A, expect=0)
        self.assertEqual(first.stdout, second.stdout)
        self.assertFalse(self.artifact.exists())


class CreateAndIdempotencyTest(PresetTestBase):

    def create(self, *extra):
        return self.run_script(
            "--model", "mflux=%s" % FIXTURE_PACK_A,
            "--model", "jev-audio=%s" % FIXTURE_PACK_B,
            "--model", "neutrino-2=fixture-model",
            *extra, expect=0)

    def test_create_writes_the_artifact_under_home(self):
        proc = self.create()
        self.assertTrue(self.artifact.is_file())
        self.assertIn("wrote", proc.stdout)
        self.assertIn(str(self.artifact), proc.stdout)

    def test_rerun_is_idempotent(self):
        self.create()
        before = self.artifact.read_bytes()
        stat_before = self.artifact.stat()
        proc = self.create()
        self.assertIn("unchanged", proc.stdout)
        self.assertEqual(
            before, self.artifact.read_bytes(),
            "a re-run must produce a byte-identical artifact")
        self.assertEqual(
            stat_before.st_mtime_ns, self.artifact.stat().st_mtime_ns,
            "a re-run must not rewrite the artifact at all")

    def test_recorded_shape_is_the_one_run_py_resolves(self):
        self.create()
        doc = self.load_artifact()
        # S5: the artifact points at the single source of host model
        # facts instead of duplicating its rows.
        self.assertEqual(
            doc["registry_source"], "local_llm/docs/models/registry.md")
        mflux = doc["providers"]["mflux"]
        self.assertEqual(mflux["shape"], "one-shot-cli")
        self.assertEqual(
            mflux["declaration"], "providers/mflux/local-profile.json")
        models = mflux["models"]
        self.assertEqual([m["model_id"] for m in models], [FIXTURE_PACK_A])
        # run.py's _validated_model_entry guards, asserted on the record:
        for model in models:
            self.assertIsInstance(model.get("model_id"), str)
            self.assertTrue(model["model_id"].strip())
            entry = model.get("entry")
            if entry is not None:
                self.assertIsInstance(entry.get("binary"), str)
                self.assertTrue(entry["binary"].strip())
                self.assertIsInstance(entry.get("argv_template"), list)
                self.assertTrue(entry["argv_template"])
        # The resident-server profile is recorded without a models list
        # of per-model entries (it resolves its served id from its own
        # declaration, never from the one-shot preset).
        neutrino = doc["providers"]["neutrino-2"]
        self.assertEqual(neutrino["shape"], "resident-server")
        self.assertNotIn("models", neutrino)

    def test_entry_override_records_binary_and_argv_template(self):
        self.create("--entry", "mflux=%s=%s" % (FIXTURE_PACK_A, FIXTURE_CLI))
        doc = self.load_artifact()
        self.assertEqual(
            doc["providers"]["mflux"]["models"][0]["entry"],
            {"binary": FIXTURE_CLI,
             "argv_template": ["--model", "{model_id}"]})

    def test_no_declaration_yields_an_empty_record(self):
        self.run_script(expect=0)
        doc = self.load_artifact()
        self.assertEqual(doc["providers"], {})


class UninstallTest(PresetTestBase):

    def test_uninstall_removes_only_the_managed_artifact(self):
        self.run_script("--model", "mflux=%s" % FIXTURE_PACK_A, expect=0)
        sibling = (self.home / ".config" / "jai-inference"
                   / "mflux-local-preset.json")
        sibling.write_text('{"provider": "mflux", "models": []}\n',
                           encoding="utf-8")
        proc = self.run_script("--uninstall", expect=0)
        self.assertFalse(self.artifact.exists(),
                         "--uninstall must remove the managed artifact")
        self.assertTrue(sibling.is_file(),
                        "--uninstall must not touch a sibling file")
        self.assertIn("uninstalled", proc.stdout)

    def test_uninstall_without_an_artifact_is_a_clean_noop(self):
        proc = self.run_script("--uninstall", expect=0)
        self.assertIn("nothing to remove", proc.stdout)
        # Idempotent: uninstalling twice changes nothing.
        self.run_script("--uninstall", expect=0)

    def test_uninstall_refuses_declaration_flags(self):
        self.run_script("--uninstall", "--model", "mflux=%s" % FIXTURE_PACK_A,
                        expect=2)
        self.run_script("--uninstall", "--entry",
                        "mflux=%s=%s" % (FIXTURE_PACK_A, FIXTURE_CLI),
                        expect=2)


class RepoWriteGuardTest(PresetTestBase):

    def test_out_inside_the_repository_is_refused(self):
        target = REPO_ROOT / "scripts" / "local-install-preset-must-not-exist.json"
        self.addCleanup(
            lambda: target.unlink(missing_ok=True) if target.exists() else None)
        proc = self.run_script("--out", str(target),
                               "--model", "mflux=%s" % FIXTURE_PACK_A,
                               expect=2)
        self.assertIn("repo-write", proc.stdout + proc.stderr)
        self.assertFalse(target.exists(),
                         "the refusal must create nothing inside the repo")

    def test_uninstall_cannot_target_the_repository(self):
        target = REPO_ROOT / "scripts" / "local-install-preset-must-not-exist.json"
        self.addCleanup(
            lambda: target.unlink(missing_ok=True) if target.exists() else None)
        proc = self.run_script("--out", str(target), "--uninstall", expect=2)
        self.assertIn("repo-write", proc.stdout + proc.stderr)
        self.assertFalse(target.exists())

    def test_default_path_is_outside_the_repository(self):
        self.run_script("--model", "mflux=%s" % FIXTURE_PACK_A, expect=0)
        self.assertTrue(self.artifact.is_relative_to(self.home))
        self.assertNotIn(str(REPO_ROOT), str(self.artifact))


class ValidationTest(PresetTestBase):

    def test_unknown_profile_is_a_named_error(self):
        proc = self.run_script("--model", "not-a-profile=%s" % FIXTURE_PACK_A,
                                expect=2)
        self.assertIn("unknown-profile", proc.stdout + proc.stderr)

    def test_entry_for_an_undeclared_model_is_a_named_error(self):
        proc = self.run_script("--entry",
                               "mflux=%s=%s" % (FIXTURE_PACK_A, FIXTURE_CLI),
                               expect=2)
        self.assertIn("undeclared-model", proc.stdout + proc.stderr)

    def test_absolute_entry_binary_is_refused(self):
        proc = self.run_script(
            "--model", "mflux=%s" % FIXTURE_PACK_A,
            "--entry", "mflux=%s=/usr/local/bin/%s" % (FIXTURE_PACK_A,
                                                       FIXTURE_CLI),
            expect=2)
        self.assertIn("absolute", (proc.stdout + proc.stderr).lower())

    def test_duplicate_model_id_is_refused(self):
        proc = self.run_script("--model", "mflux=%s" % FIXTURE_PACK_A,
                               "--model", "mflux=%s" % FIXTURE_PACK_A,
                               expect=2)
        self.assertIn("duplicate", (proc.stdout + proc.stderr).lower())

    def test_malformed_model_flag_is_refused(self):
        self.run_script("--model", "mflux", expect=2)
        self.run_script("--model", "=%s" % FIXTURE_PACK_A, expect=2)
        self.run_script("--model", "mflux=", expect=2)


class HelpTest(PresetTestBase):

    def test_help_advertises_the_operator_flags(self):
        proc = self.run_script("--help", expect=0)
        for flag in ("--dry-run", "--uninstall", "--out", "--model", "--entry"):
            self.assertIn(flag, proc.stdout)


if __name__ == "__main__":
    unittest.main()