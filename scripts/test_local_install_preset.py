#!/usr/bin/env python3
"""Tests for the local-only install preset manager.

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
  host model facts — the host's model registry, external to this
  repository — instead of duplicating its rows;
- usage/validation errors are named and exit 2: unknown profile, an entry
  for an undeclared model, an entry for a resident-server profile
  (`resident-entry`), a repeated --entry for the same provider+model
  (`duplicate-entry`), an empty entry binary (`blank-entry`), an absolute
  entry binary, a duplicate model id, and `--uninstall` combined with
  declaration flags;
- `--uninstall` refuses a target that is not a managed preset artifact
  (`not-a-preset`) and leaves it byte-intact — it removes ONLY the real
  managed artifact, at the default path or under `--out`;
- the uninstall ownership check (R1-001 / R2) accepts ONLY a preset
  actually written by the script: the managed marker (`managed_by` with
  the documented exact value) plus strict schema validation (exact
  preset version, providers mapping of valid sections/entries). Foreign
  JSON that merely carries `preset_version` + `providers`, a document
  without the marker, a wrong version or an invalid providers schema is
  the same `not-a-preset` refusal, file intact;
- the legacy refusal (R4-UninstallOldArtifactRefusal) is actionable and
  strictly scoped (R2-LegacyForeignOwnershipAmbiguity): the exact 4-key
  baseline artifact (`preset_version` + `registry_source` + `note` +
  `providers`, no marker) written by the baseline version of this
  script is still refused (`not-a-preset`, byte-intact, never
  auto-deleted) but with a distinct detail naming the legacy shape and
  the exact non-destructive migration step, while foreign JSON —
  including the minimal two-key `preset_version` + `providers` shape and
  documents with invalid or missing sections — keeps the existing
  generic refusal;
- every artifact the script writes carries the managed marker (R2), in
  the create run and the `--dry-run` plan alike, without breaking the
  idempotent re-run;
- reading an arbitrary `--out` target before JSON parse is bounded and
  total (R3-001): an oversized target is refused by the size cap before
  parsing (never read whole), and an invalid-UTF-8 target is the same
  named refusal — no unbounded `read_text`, no traceback;
- the repo-write guard resolves the CONTAINING directory too: an `--out`
  whose parent resolves inside the checkout is refused even when the path
  text looks external, and an in-checkout symlink pointing outside is
  refused so no write can land inside the checkout;
- the check-install symlink probe (R3-002) never depends on a fixed
  pre-existing path name: run against an isolated prefix that ALREADY
  carries a `repo-link` entry, the verifier's symlinked-parent guard check
  still passes, the pre-existing entry is untouched, and no probe
  directory is left behind.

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
# inventory: the tests must not carry real installed model ids.
FIXTURE_PACK_A = "fixture-org/pack-a"
FIXTURE_PACK_B = "fixture-org/pack-b"
FIXTURE_CLI = "fixture-generate-family"

# The managed marker: the dedicated field the script renders into every
# artifact it writes and emits with the atomic write, with this documented
# exact value — the ownership signal the uninstall check accepts.
MANAGED_MARKER_FIELD = "managed_by"
MANAGED_MARKER_VALUE = "scripts/local-install-preset.py"

# The documented read cap on an arbitrary target read before JSON parse
# (the script's MAX_TARGET_BYTES): the bounded-read tests pin it.
MAX_TARGET_BYTES = 1024 * 1024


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
        # The artifact points at the single source of host model facts
        # instead of duplicating its rows: the pointer field is present
        # and non-empty.
        self.assertIn("registry_source", doc)
        self.assertTrue(str(doc["registry_source"]).strip())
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

    def test_uninstall_refuses_a_file_that_is_not_a_managed_preset(self):
        # --uninstall must never unlink an arbitrary existing
        # non-directory target selected by --out.
        stray = self.home / "stray.json"
        stray.write_text('{"hello": "world"}\n', encoding="utf-8")
        proc = self.run_script("--uninstall", "--out", str(stray), expect=2)
        self.assertIn("not-a-preset", proc.stdout)
        self.assertTrue(stray.is_file(),
                        "the refusal must leave the unmanaged file intact")
        self.assertEqual('{"hello": "world"}\n',
                         stray.read_text(encoding="utf-8"),
                         "the refusal must not modify the unmanaged file")

    def test_uninstall_refuses_an_unparseable_target(self):
        stray = self.home / "stray.txt"
        stray.write_text("not json at all\n", encoding="utf-8")
        proc = self.run_script("--uninstall", "--out", str(stray), expect=2)
        self.assertIn("not-a-preset", proc.stdout)
        self.assertTrue(stray.is_file())

    def test_uninstall_removes_a_managed_artifact_at_a_custom_out(self):
        # The positive half: the real managed artifact is still removed,
        # under --out as well as at the default.
        custom = self.home / "custom" / "local-install.json"
        self.run_script("--out", str(custom),
                        "--model", "mflux=%s" % FIXTURE_PACK_A, expect=0)
        proc = self.run_script("--uninstall", "--out", str(custom), expect=0)
        self.assertFalse(custom.exists())
        self.assertIn("uninstalled", proc.stdout)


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

    def test_out_under_a_symlinked_parent_inside_the_checkout_is_refused(self):
        # The path text looks external (/tmp/...), but its parent resolves
        # inside the checkout — the real destination directory is
        # in-checkout, so the write is refused and creates nothing.
        link = Path(self.tmp) / "repo-link"
        link.symlink_to(REPO_ROOT / "scripts", target_is_directory=True)
        target = link / "local-install.json"
        proc = self.run_script("--out", str(target),
                               "--model", "mflux=%s" % FIXTURE_PACK_A,
                               expect=2)
        self.assertIn("repo-write", proc.stdout)
        self.assertFalse((REPO_ROOT / "scripts" / "local-install.json").exists(),
                         "the refusal must create nothing inside the checkout")

    def test_in_checkout_symlink_pointing_outside_is_refused(self):
        # An --out that is itself an in-checkout symlink pointing outside
        # the checkout must be refused — the resolved TARGET looks
        # external, but replacing the link would land a write inside the
        # checkout. The refusal leaves both the link and its target intact.
        outside = Path(self.tmp) / "outside-target.json"
        link = REPO_ROOT / "scripts" / "local-install-preset-symlink-probe"
        self.addCleanup(lambda: link.unlink(missing_ok=True))
        link.symlink_to(outside)
        proc = self.run_script("--out", str(link),
                               "--model", "mflux=%s" % FIXTURE_PACK_A,
                               expect=2)
        self.assertIn("repo-write", proc.stdout)
        self.assertFalse(outside.exists(),
                         "the refusal must not write through the symlink")
        self.assertTrue(link.is_symlink(),
                        "the refusal must leave the in-checkout symlink intact")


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

    def test_entry_on_a_resident_server_profile_is_a_named_error(self):
        # --entry for a resident-server profile must be rejected by name,
        # never silently dropped.
        proc = self.run_script(
            "--model", "neutrino-2=fixture-served-id",
            "--entry", "neutrino-2=fixture-served-id=fixture-entry-bin",
            expect=2)
        self.assertIn("resident-entry", proc.stdout)
        self.assertNotIn("Traceback", proc.stdout + proc.stderr)
        self.assertFalse(self.artifact.exists(),
                         "a rejected declaration must write nothing")

    def test_duplicate_entry_is_a_named_error(self):
        # A repeated --entry for the same provider+model must be rejected
        # by name, never silently overwrite the previous one.
        proc = self.run_script(
            "--model", "mflux=%s" % FIXTURE_PACK_A,
            "--entry", "mflux=%s=%s" % (FIXTURE_PACK_A, FIXTURE_CLI),
            "--entry", "mflux=%s=fixture-other-bin" % FIXTURE_PACK_A,
            expect=2)
        self.assertIn("duplicate-entry", proc.stdout)
        self.assertFalse(self.artifact.exists())

    def test_blank_entry_binary_is_a_named_error(self):
        # A trailing '=' yields an empty entry binary; it must be rejected
        # by name, never persisted as PRESET OK.
        proc = self.run_script(
            "--model", "mflux=%s" % FIXTURE_PACK_A,
            "--entry", "mflux=%s=" % FIXTURE_PACK_A, expect=2)
        self.assertIn("blank-entry", proc.stdout)
        self.assertNotIn("Traceback", proc.stdout + proc.stderr)
        self.assertFalse(self.artifact.exists(),
                         "a rejected declaration must write nothing")

    def test_malformed_model_flag_is_refused(self):
        self.run_script("--model", "mflux", expect=2)
        self.run_script("--model", "=%s" % FIXTURE_PACK_A, expect=2)
        self.run_script("--model", "mflux=", expect=2)


class UninstallOwnershipTest(PresetTestBase):
    """R1-001 / R2-ManagedPresetCheckTooWeak: the uninstall ownership
    check accepts ONLY a preset actually written by the script — the
    managed marker plus strict schema validation. Foreign JSON that
    merely carries `preset_version` + `providers` is refused with the
    existing not-managed refusal (`not-a-preset`), file byte-intact."""

    def foreign_document(self):
        """A plausible foreign document: the same top-level shape the
        script renders, minus the managed marker."""
        return {
            "preset_version": 1,
            "registry_source": "the host's model registry (external"
                               " to this repository)",
            "note": "a foreign document that merely looks like the preset",
            "providers": {
                "mflux": {
                    "provider": "mflux",
                    "shape": "one-shot-cli",
                    "declaration": "providers/mflux/local-profile.json",
                    "models": [{"model_id": FIXTURE_PACK_A}],
                },
            },
        }

    def assert_refused_and_intact(self, blob):
        """--uninstall must refuse the target by name and leave it
        byte-intact: the existing not-managed refusal behavior."""
        stray = self.home / "stray-preset.json"
        stray.write_bytes(blob)
        proc = self.run_script("--uninstall", "--out", str(stray), expect=2)
        self.assertIn("not-a-preset", proc.stdout)
        self.assertNotIn("Traceback", proc.stdout + proc.stderr)
        self.assertTrue(stray.is_file(),
                        "the refusal must leave the target intact")
        self.assertEqual(blob, stray.read_bytes(),
                         "the refusal must not modify the target")

    def test_uninstall_refuses_foreign_json_with_preset_version_and_providers(self):
        # The R1-001 case verbatim: valid-looking JSON carrying ONLY
        # `preset_version` + `providers` is NOT a managed preset — the
        # old check accepted any JSON with those two keys.
        doc = {"preset_version": 1,
               "providers": {"mflux": {
                   "provider": "mflux",
                   "shape": "one-shot-cli",
                   "declaration": "providers/mflux/local-profile.json",
                   "models": [{"model_id": FIXTURE_PACK_A}]}}}
        self.assert_refused_and_intact(
            (json.dumps(doc) + "\n").encode("utf-8"))

    def test_uninstall_refuses_a_document_without_the_managed_marker(self):
        # The marker is the ownership signal: the full written body
        # (version, registry_source, note, valid providers) WITHOUT the
        # marker is still refused — it was not written by this script.
        doc = self.foreign_document()
        self.assertNotIn(MANAGED_MARKER_FIELD, doc)
        self.assert_refused_and_intact(
            (json.dumps(doc) + "\n").encode("utf-8"))

    def test_uninstall_refuses_a_wrong_preset_version(self):
        # Strict schema: the marker alone is not enough — the preset
        # version must be the exact value this script writes.
        doc = self.foreign_document()
        doc[MANAGED_MARKER_FIELD] = MANAGED_MARKER_VALUE
        doc["preset_version"] = 2
        self.assert_refused_and_intact(
            (json.dumps(doc) + "\n").encode("utf-8"))

    def test_uninstall_refuses_an_invalid_providers_schema(self):
        # Strict schema: every providers shape below is invalid — a
        # non-mapping, a section without a valid shape, a blank
        # model_id, an absolute entry binary, a non-string argv token.
        marker = {MANAGED_MARKER_FIELD: MANAGED_MARKER_VALUE}
        base = dict(marker, preset_version=1)
        valid_section = {
            "provider": "mflux",
            "shape": "one-shot-cli",
            "declaration": "providers/mflux/local-profile.json",
            "models": [{"model_id": FIXTURE_PACK_A}],
        }
        invalid = [
            dict(base, providers=[]),  # providers is not a mapping
            dict(base, providers={"mflux": dict(valid_section,
                                                 shape="resident-server")}),
            # shape contradicts the section's own models/served_models
            dict(base, providers={"mflux": dict(valid_section,
                 models=[{"model_id": "  "}])}),  # blank model_id
            dict(base, providers={"mflux": dict(valid_section,
                 models=[{"model_id": FIXTURE_PACK_A,
                          "entry": {"binary": "/usr/local/bin/x",
                                    "argv_template":
                                        ["--model", "{model_id}"]}}])}),
            dict(base, providers={"mflux": dict(valid_section,
                 models=[{"model_id": FIXTURE_PACK_A,
                          "entry": {"binary": FIXTURE_CLI,
                                    "argv_template": [""]}}])}),
        ]
        for doc in invalid:
            self.assert_refused_and_intact(
                (json.dumps(doc) + "\n").encode("utf-8"))

    def test_uninstall_removes_the_artifact_the_script_wrote(self):
        # PRESERVE half: the real managed artifact — written by the
        # script, carrying the marker — is still removed under --out.
        custom = self.home / "custom" / "local-install.json"
        self.run_script("--out", str(custom),
                        "--model", "mflux=%s" % FIXTURE_PACK_A, expect=0)
        doc = json.loads(custom.read_text(encoding="utf-8"))
        self.assertEqual(doc.get(MANAGED_MARKER_FIELD), MANAGED_MARKER_VALUE)
        proc = self.run_script("--uninstall", "--out", str(custom), expect=0)
        self.assertFalse(custom.exists())
        self.assertIn("uninstalled", proc.stdout)


class LegacyBaselineRefusalTest(PresetTestBase):
    """R4-UninstallOldArtifactRefusal (S12): --uninstall still refuses a
    legacy markerless preset written by the baseline version of this
    script — the strict ownership refusal (R1-001) is unchanged — but the
    refusal is actionable: a distinct detail names the legacy shape and
    the exact non-destructive migration step. The legacy classification is
    strictly the exact 4-key baseline artifact (R2-
    LegacyForeignOwnershipAmbiguity): foreign JSON — including the
    minimal two-key `preset_version` + `providers` shape and documents
    with invalid/missing sections — keeps the existing generic refusal.
    Neither case ever deletes the target."""

    # Markers that ONLY the actionable legacy refusal carries — the
    # generic detail already names the managed marker field and the
    # script path, so the distinctness pins avoid them.
    LEGACY_MARKERS = ("legacy", "baseline version of this script",
                      "re-run", "migration")

    def baseline_document(self):
        """The exact shape the baseline versions of this script rendered:
        `preset_version` + `registry_source` + `note` + `providers` (the
        baseline's informational fields), structurally valid sections,
        NO managed marker — a legacy artifact, never written by the
        current write path."""
        return {
            "preset_version": 1,
            "registry_source": "the host's model registry (external"
                               " to this repository)",
            "note": "a fixture note — the baseline's informational field",
            "providers": {
                "mflux": {
                    "provider": "mflux",
                    "shape": "one-shot-cli",
                    "declaration": "providers/mflux/local-profile.json",
                    "models": [{"model_id": FIXTURE_PACK_A}],
                },
            },
        }

    def assert_actionable_legacy_refusal(self, blob):
        """The legacy refusal: named `not-a-preset` (ownership unchanged),
        actionable detail, target byte-intact, never auto-deleted."""
        stray = self.home / "legacy-preset.json"
        stray.write_bytes(blob)
        proc = self.run_script("--uninstall", "--out", str(stray), expect=2)
        self.assertIn("not-a-preset", proc.stdout,
                      "the ownership refusal (R1-001) is unchanged")
        for marker in self.LEGACY_MARKERS:
            self.assertIn(
                marker, proc.stdout,
                "the legacy refusal must be actionable — missing the "
                "marker %r in:\n%s" % (marker, proc.stdout))
        self.assertNotIn("Traceback", proc.stdout + proc.stderr)
        self.assertTrue(stray.is_file(),
                        "a legacy markerless artifact is never auto-deleted")
        self.assertEqual(blob, stray.read_bytes(),
                         "the refusal must leave the target byte-intact")

    def assert_generic_refusal(self, blob):
        """The generic refusal: named `not-a-preset`, WITHOUT any of the
        actionable legacy markers, target byte-intact."""
        stray = self.home / "foreign-preset.json"
        stray.write_bytes(blob)
        proc = self.run_script("--uninstall", "--out", str(stray), expect=2)
        self.assertIn("not-a-preset", proc.stdout)
        for marker in self.LEGACY_MARKERS:
            self.assertNotIn(
                marker, proc.stdout,
                "the generic refusal must stay distinct from the actionable "
                "legacy refusal — unexpected marker %r in:\n%s"
                % (marker, proc.stdout))
        self.assertNotIn("Traceback", proc.stdout + proc.stderr)
        self.assertTrue(stray.is_file())
        self.assertEqual(blob, stray.read_bytes(),
                         "the refusal must leave the target byte-intact")

    def test_uninstall_refuses_a_legacy_baseline_preset_with_an_actionable_message(self):
        # The baseline shape verbatim (the keys the baseline versions of
        # the script rendered), structurally valid, no marker: the
        # actionable legacy refusal, file byte-intact.
        doc = self.baseline_document()
        self.assertNotIn(MANAGED_MARKER_FIELD, doc)
        self.assert_actionable_legacy_refusal(
            (json.dumps(doc, indent=2) + "\n").encode("utf-8"))

    def test_uninstall_refuses_a_two_key_shape_generically_as_foreign(self):
        # R2-LegacyForeignOwnershipAmbiguity: the minimal two-key shape
        # (`preset_version` + `providers` alone) is NOT the baseline's
        # rendered artifact — the baseline wrote the four keys together.
        # It is foreign JSON — the same shape the R1-001 foreign case
        # names — and keeps the existing generic not-a-preset refusal,
        # never the actionable legacy message. Only the exact 4-key
        # baseline artifact gets the actionable refusal (pinned above).
        doc = {"preset_version": 1,
               "providers": {"mflux": {
                   "provider": "mflux",
                   "shape": "one-shot-cli",
                   "declaration": "providers/mflux/local-profile.json",
                   "models": [{"model_id": FIXTURE_PACK_A}]}}}
        self.assert_generic_refusal(
            (json.dumps(doc) + "\n").encode("utf-8"))

    def test_uninstall_refuses_foreign_json_with_invalid_sections_generically(self):
        # Foreign JSON that is NOT the baseline shape — a
        # `preset_version` + `providers` document with invalid/missing
        # sections, an arbitrary key set beyond the baseline, or a marker
        # that is not the documented value — keeps the existing generic
        # not-a-preset refusal, file byte-intact, never the actionable
        # legacy message.
        head = {"preset_version": 1}
        valid_section = {
            "provider": "mflux",
            "shape": "one-shot-cli",
            "declaration": "providers/mflux/local-profile.json",
            "models": [{"model_id": FIXTURE_PACK_A}],
        }
        foreign = [
            dict(head, providers=[]),  # providers is not a mapping
            dict(head, providers={"mflux": {"provider": "mflux"}}),
            # section missing shape/declaration/models
            dict(head, providers={"mflux": dict(
                provider="mflux", shape="bogus", declaration="x",
                models=[])}),
            dict(head, providers={"mflux": dict(
                valid_section, provider="other")}),  # key mismatch
            dict(head, providers={"mflux": dict(
                valid_section, models=[{"model_id": "  "}])}),
            # blank model_id
            # foreign key set: the baseline shape plus an arbitrary key
            dict(self.baseline_document(), extra="not a baseline key"),
            # a marker that is NOT the documented value is not the
            # baseline shape either
            dict(self.baseline_document(),
                 **{MANAGED_MARKER_FIELD: "some-other-tool"}),
        ]
        for doc in foreign:
            self.assert_generic_refusal(
                (json.dumps(doc) + "\n").encode("utf-8"))


class ManagedMarkerTest(PresetTestBase):
    """R2: write_atomic emits the managed marker — every artifact the
    script writes carries the dedicated field with the documented exact
    value, without breaking the idempotent re-run."""

    def test_written_artifact_carries_the_managed_marker(self):
        self.run_script("--model", "mflux=%s" % FIXTURE_PACK_A, expect=0)
        doc = self.load_artifact()
        self.assertEqual(doc.get(MANAGED_MARKER_FIELD), MANAGED_MARKER_VALUE)
        # The marker is the first field of the rendered document.
        self.assertEqual(next(iter(doc)), MANAGED_MARKER_FIELD)

    def test_dry_run_plan_carries_the_managed_marker(self):
        proc = self.run_script("--dry-run", "--model",
                               "mflux=%s" % FIXTURE_PACK_A, expect=0)
        plan = json.loads(proc.stdout[proc.stdout.index("{"):])
        self.assertEqual(plan.get(MANAGED_MARKER_FIELD), MANAGED_MARKER_VALUE)

    def test_the_marker_does_not_break_idempotency(self):
        # PRESERVE: with the marker in place, the re-run still reports
        # unchanged and rewrites nothing (byte-identical, same mtime).
        self.run_script("--model", "mflux=%s" % FIXTURE_PACK_A, expect=0)
        before = self.artifact.read_bytes()
        stat_before = self.artifact.stat()
        proc = self.run_script("--model", "mflux=%s" % FIXTURE_PACK_A,
                               expect=0)
        self.assertIn("unchanged", proc.stdout)
        self.assertEqual(before, self.artifact.read_bytes())
        self.assertEqual(stat_before.st_mtime_ns,
                         self.artifact.stat().st_mtime_ns)


class BoundedReadTest(PresetTestBase):
    """R3-001: reading an arbitrary `--out` target before JSON parse is
    bounded and total: a size cap is enforced BEFORE parsing (never an
    unbounded read_text of an arbitrary target), and decode/OS errors are
    handled before parsing — the same named refusal, never a traceback."""

    def test_uninstall_refuses_an_oversized_target_without_reading_it_whole(self):
        # A target that WOULD parse if read whole (valid JSON padded
        # past the documented cap) must never be read whole: the size
        # cap refuses it before parsing, file intact.
        doc = json.dumps({"preset_version": 1, "providers": {}})
        blob = (doc + " " * (MAX_TARGET_BYTES + 1)).encode("utf-8")
        stray = self.home / "huge-preset.json"
        stray.write_bytes(blob)
        proc = self.run_script("--uninstall", "--out", str(stray), expect=2)
        self.assertIn("not-a-preset", proc.stdout)
        self.assertNotIn("Traceback", proc.stdout + proc.stderr)
        self.assertEqual(blob, stray.read_bytes(),
                         "the refusal must not modify the oversized target")

    def test_uninstall_refuses_an_invalid_utf8_target(self):
        # A decode error before parsing is the same named refusal — the
        # target is never unlinked and no traceback surfaces.
        stray = self.home / "binary-preset.json"
        stray.write_bytes(b'\xff\xfe\x00{"preset_version": 1, '
                         b'"providers": {}}')
        proc = self.run_script("--uninstall", "--out", str(stray), expect=2)
        self.assertIn("not-a-preset", proc.stdout)
        self.assertNotIn("Traceback", proc.stdout + proc.stderr)
        self.assertTrue(stray.is_file())


class CheckInstallSymlinkProbeTest(unittest.TestCase):
    """R3-002: the check-install.sh symlink probe must not depend on a
    fixed pre-existing path name — it uses an isolated/unique probe path
    and cleans it up. The behavioral probe: seed the isolated prefix with
    a PRE-EXISTING `repo-link` entry (what a user-supplied `--home DIR`
    can carry) and run the verifier. A fixed-name probe collides with it;
    the unique probe never touches it and leaves nothing behind."""

    def test_symlink_probe_never_depends_on_a_fixed_path_name(self):
        iso = Path(tempfile.mkdtemp(prefix="jai-check-install-probe-test."))
        self.addCleanup(shutil.rmtree, iso, True)
        seeded = iso / "repo-link"  # the fixed name, pre-existing
        seeded.mkdir()
        sentinel = seeded / "must-survive"
        sentinel.write_text("do not clobber\n", encoding="utf-8")
        proc = subprocess.run(
            ["bash", str(REPO_ROOT / "scripts" / "check-install.sh"),
             "--home", str(iso)],
            capture_output=True, text=True, cwd=str(REPO_ROOT))
        combined = proc.stdout + proc.stderr
        # The symlinked-parent guard check must still pass (the probe
        # still exercises the repo-write refusal through a symlink).
        self.assertIn(
            "ok   local install preset: an --out under a symlinked "
            "in-checkout parent is refused (repo-write)",
            combined,
            "the symlinked-parent refusal check must pass even when "
            "the prefix carries a pre-existing repo-link entry:\n%s"
            % combined)
        self.assertNotIn(
            "FAIL local install preset: the repo-write guard did not "
            "refuse the symlinked-parent destination", combined)
        # The pre-existing fixed-name entry is untouched: nothing was
        # written through it, and no link was created inside it.
        self.assertEqual("do not clobber\n",
                         sentinel.read_text(encoding="utf-8"))
        self.assertFalse((seeded / "local-install.json").exists(),
                         "the probe must not write through the "
                         "pre-existing fixed-name entry")
        self.assertFalse((seeded / "scripts").exists(),
                         "the probe must not create a link inside the "
                         "pre-existing fixed-name entry")
        # The probe cleans itself up: no leftover probe directory.
        leftovers = sorted(p.name for p in iso.iterdir()
                           if p.name.startswith("probe."))
        self.assertEqual([], leftovers)


class HelpTest(PresetTestBase):

    def test_help_advertises_the_operator_flags(self):
        proc = self.run_script("--help", expect=0)
        for flag in ("--dry-run", "--uninstall", "--out", "--model", "--entry"):
            self.assertIn(flag, proc.stdout)


if __name__ == "__main__":
    unittest.main()