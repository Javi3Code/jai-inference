#!/usr/bin/env python3
"""Local-only install preset manager.

This operator script manages the LOCAL-ONLY install preset artifact at
`$HOME/.config/jai-inference/local-install.json` — OUTSIDE every repository,
never committed (install-specific data stays local and unpublished).
It records which local runtime profiles are installed on this host and,
for one-shot adapters, the model-id -> per-model entry mapping the
adapters resolve: the exact shape `providers/mflux/run.py` already
expects (`{"model_id": "...", "entry": {"binary": "...", "argv_template":
["--model", "{model_id}"]}}`, validated by run.py's `_validated_model_entry`
guards — a model without an `entry` runs through the profile's declared
default entry).

WHAT THIS SCRIPT IS AND IS NOT:

- It NEVER writes inside the repository: the artifact path (or an `--out`
  override) is refused with the named error `repo-write` (exit 2) when it
  resolves inside the checkout. The script writes exactly one file — the
  managed artifact — atomically (temp file in the destination directory +
  rename), nothing else.
- It NEVER duplicates the model registry: the single source of host
  model facts is the host's model registry (external to this repository);
  the artifact POINTS at it (`registry_source`) and never copies its rows.
  The installed set is the operator's declaration at run time (`--model`),
  so no host inventory ever lives in this tracked script.
- It is IDEMPOTENT: the recorded document carries no timestamp and is
  rendered in a fixed order, so re-running with the same declaration
  produces a byte-identical artifact and reports `unchanged` without
  rewriting the file at all.
- It is REVERSIBLE: `--uninstall` removes ONLY the managed artifact (never
  a sibling file, never anything else), and it refuses a target that is
  not a managed preset document (the named error `not-a-preset`, leaving
  the file byte-intact); it is a clean no-op when the artifact is absent.
  A managed preset document is one carrying the MANAGED MARKER — the
  dedicated field `managed_by` with the exact value
  `scripts/local-install-preset.py`, the first field of every artifact
  this script writes — plus strict schema validation (the exact
  `preset_version`, a `providers` mapping of structurally valid
  sections). Foreign JSON that merely carries `preset_version` +
  `providers` is NOT managed and is refused. The ONLY shape that gets
  the distinct, actionable legacy refusal is the exact 4-key baseline
  artifact — `preset_version` + `registry_source` + `note` +
  `providers`, structurally valid sections, no marker — written by an
  older (baseline) version of this script: its refusal detail names the
  legacy shape and the exact non-destructive migration step (re-run
  this script with the same declaration flags so the artifact is
  rewritten atomically with the marker, or delete-and-recreate with the
  same flags); it is never auto-deleted. The minimal two-key shape
  (`preset_version` + `providers` alone) is NOT the baseline's rendered
  artifact — it is foreign JSON (the same shape the R1-001 foreign case
  names) and keeps the generic refusal.
- Every read of an arbitrary target before parsing is BOUNDED and total:
  a 1 MiB size cap is enforced before parsing, and OS/decode errors are
  handled before parsing — an oversized or undecodable target is the same
  named refusal (`not-a-preset` for an uninstall target,
  `invalid-declaration` for a catalog declaration), never an unbounded
  `read_text` of an arbitrary target and never a traceback.

The profile catalog is read from the repository at run time (every
`providers/*/local-profile.json`): the catalog carries repo facts (provider
id, shape, declaration path), never host inventory.

Usage:
    local-install-preset.py [--dry-run] [--uninstall] [--out PATH]
                            [--model PROVIDER=MODEL_ID]...
                            [--entry PROVIDER=MODEL_ID=BINARY]...

  --dry-run     print the artifact that WOULD be written (the plan, as
                JSON) and write nothing — not even the config directory.
  --uninstall  remove the managed artifact (only it); a no-op when absent.
                Refuses to combine with declaration flags.
  --out PATH    the artifact path (default: $HOME/.config/jai-inference/
                local-install.json). Refused when it resolves inside the
                repository.
  --model       declare an installed model for a catalog profile
                (PROVIDER=MODEL_ID, repeatable). One-shot-cli providers
                record it in the preset `models` list (the shape the
                adapters resolve); resident-server providers record it as
                a served model id.
  --entry       declare a per-model entry override for a DECLARED
                ONE-SHOT model (PROVIDER=MODEL_ID=BINARY, repeatable):
                the entry binary plus the argv template
                ["--model", "{model_id}"] — the per-family CLI convention
                documented in providers/mflux/local-profile.json. A model
                WITHOUT an entry runs through the profile's declared
                default entry. Resident-server profiles resolve their
                served models from their own declaration, never from the
                one-shot preset: an --entry for one is the named error
                `resident-entry`, never a silent drop. Providers whose
                argv template declares no {model_id} placeholder (like
                jev-audio) bind their checkpoint through their own profile
                layer: declare no entry for them.

Exit codes / output contract:
  success                exit 0, stdout `PRESET OK ...` (wrote / unchanged /
                         would write / uninstalled / nothing to remove)
  validation error       exit 2, stdout `PRESET FAIL reason=<name>`:
                         `repo-write` (the destination — or its containing
                         directory, through any symlink — resolves inside
                         the repository), `unknown-profile` (the provider
                         names no catalog declaration), `undeclared-model`
                         (--entry for a model --model did not declare),
                         `resident-entry` (--entry for a resident-server
                         profile, which resolves its served models from
                         its own declaration — never a silent drop),
                         `duplicate-entry` (the same provider+model entry
                         declared twice — never a silent overwrite),
                         `blank-entry` (an entry binary is empty, e.g. a
                         trailing '='), `absolute-entry` (an entry binary
                         is a PATH command name, never an absolute host
                         path), `duplicate-model` (the same provider+model
                         id declared twice), `uninstall-flags`
                         (--uninstall with declaration flags),
                         `not-a-preset` (--uninstall on an existing target
                         that is not a managed preset artifact — no
                         managed marker or a strict-schema failure, and an
                         oversized target is refused by the read cap before
                         parsing; the target is left intact. The exact
                         4-key baseline artifact written by the baseline
                         version of this script (`preset_version` +
                         `registry_source` + `note` + `providers`, no
                         marker) is refused with a distinct actionable
                         detail — the legacy shape plus the exact
                         non-destructive migration step — never
                         auto-deleted), `invalid-declaration`
                         (a catalog declaration is unreadable, oversized
                         or malformed)
  write failure          exit 1, stdout `PRESET FAIL reason=write-failed`

Stdlib only — no third-party dependency, matching the repo's portable
python suites.
"""
import argparse
import json
import os
import sys
import tempfile
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
PROVIDERS_DIR = REPO_ROOT / "providers"

PRESET_VERSION = 1
# The single source of host model facts — the artifact points at it,
# never copies its rows.
REGISTRY_SOURCE = "the host's model registry (external to this repository)"
NOTE = ("Local-only install preset: "
        "which local runtime profiles are installed on this host, plus the "
        "model-id -> per-model entry mapping the one-shot adapters resolve "
        "(the shape providers/mflux/run.py expects). Install-specific data "
        "stays on this host, never committed; host model facts are "
        "NOT duplicated here — the single source is "
        "the host's model registry (external to this repository).")

# The argv template a per-model entry override declares — the per-family
# CLI convention documented in providers/mflux/local-profile.json
# (mflux 0.24.0 exposes per-family entry points, {model_id} is filled from
# the caller's id, never chosen or rewritten by the core).
ENTRY_ARGV_TEMPLATE = ["--model", "{model_id}"]

VALID_SHAPES = ("resident-server", "one-shot-cli")

# The managed marker: the dedicated field build_document renders into
# every artifact and write_atomic emits — the ownership signal
# is_managed_preset checks on --uninstall (R1-001 / R2). The value is
# the documented exact string; foreign JSON that merely carries
# `preset_version` + `providers`, a document without the marker, or any
# document failing the strict schema is NOT managed and is refused.
MANAGED_MARKER_FIELD = "managed_by"
MANAGED_MARKER_VALUE = "scripts/local-install-preset.py"

# The exact top-level key set of the ONLY legacy artifact shape: the
# baseline's full rendered document — `preset_version` plus the
# informational `registry_source`/`note` fields and `providers`. A
# document whose keys are exactly this set, with the exact
# `preset_version`, structurally valid sections and NO managed marker,
# is a legacy artifact written by the baseline script
# (R4-UninstallOldArtifactRefusal): `--uninstall` still refuses it (the
# strict ownership refusal R1-001 is unchanged, the target is never
# auto-deleted) but with a distinct, actionable migration detail. The
# minimal two-key shape (`preset_version` + `providers` alone) is NOT
# the baseline's rendered artifact — it is foreign JSON
# (R2-LegacyForeignOwnershipAmbiguity; the same shape the R1-001
# foreign case names) and keeps the generic refusal. Any other key set
# — arbitrary foreign JSON, invalid sections, a marker that is not the
# documented value — is foreign too.
LEGACY_BASELINE_KEY_SET = frozenset({
    "preset_version", "registry_source", "note", "providers",
})

# The read cap on any arbitrary target read before JSON parse (the
# --uninstall target, a catalog declaration): bounded and total — an
# oversized target is refused without being read whole, never an
# unbounded read_text of an arbitrary target (R3-001).
MAX_TARGET_BYTES = 1024 * 1024  # 1 MiB


def read_bounded(path):
    """Read from `path`, bounded, and decode it as UTF-8. The probe reads
    at most MAX_TARGET_BYTES + 1 bytes — one byte past the cap is the
    oversize probe that tells "at the cap" from "over the cap" without
    reading an arbitrary target whole — and a target exceeding the cap
    raises OSError (refused, never truncated); the content returned is
    never more than MAX_TARGET_BYTES. Bounded and total: the size cap is
    enforced BEFORE parsing, and OS errors and decode errors
    (UnicodeDecodeError, a ValueError) propagate to the caller, which
    turns them into the named refusal for the path
    (`invalid-declaration` for a catalog declaration, `not-a-preset` for
    an uninstall target) — never a traceback."""
    with open(path, "rb") as handle:
        data = handle.read(MAX_TARGET_BYTES + 1)
    if len(data) > MAX_TARGET_BYTES:
        raise OSError("target exceeds the %d-byte read cap"
                      % MAX_TARGET_BYTES)
    return data.decode("utf-8")


def default_artifact_path():
    """The managed artifact's default location: outside every repository,
    under the operator's HOME."""
    return Path.home() / ".config" / "jai-inference" / "local-install.json"


def _fail(reason, detail):
    """End with a named reason — the repo's discipline: every rejection is
    named, never silent (the mflux/jev-audio named-error precedent)."""
    sys.stdout.write("PRESET FAIL reason=%s detail=%s\n" % (reason, detail))
    raise SystemExit(2)


def load_catalog():
    """Read the profile catalog from the repository: every
    `providers/*/local-profile.json` contributes (provider id, shape,
    declaration path relative to the repo root). The catalog carries repo
    facts only — never host inventory. An unreadable or malformed
    declaration is the named error `invalid-declaration` (the core never
    guesses a catalog)."""
    catalog = {}
    for profile_path in sorted(PROVIDERS_DIR.glob("*/local-profile.json")):
        declaration = str(profile_path.relative_to(REPO_ROOT))
        try:
            doc = json.loads(read_bounded(profile_path))
        except (OSError, ValueError) as error:
            _fail("invalid-declaration",
                  "cannot read %s: %s" % (declaration, error))
        if not isinstance(doc, dict):
            _fail("invalid-declaration",
                  "%s is not a JSON object" % declaration)
        provider = doc.get("provider")
        shape = doc.get("shape")
        if (not isinstance(provider, str) or not provider.strip()
                or shape not in VALID_SHAPES):
            _fail("invalid-declaration",
                  "%s declares no valid {provider, shape} pair "
                  "(shape must be one of %s)" % (declaration,
                                                " | ".join(VALID_SHAPES)))
        catalog[provider] = {
            "provider": provider,
            "shape": shape,
            "declaration": declaration,
        }
    return catalog


def parse_kv(flag, value, arity):
    """Parse a `KEY=VALUE` (or `KEY=VALUE=EXTRA`) flag into its parts; a
    malformed flag is a usage error (exit 2 via argparse)."""
    parts = value.split("=", arity)
    if len(parts) < arity + 1 or not parts[0].strip() \
            or not parts[1].strip():
        raise ValueError("malformed %s value %r (expected %s)"
                         % (flag, value,
                            "=".join(["KEY", "VALUE"][:arity])))
    return [p.strip() for p in parts]


def build_document(catalog, models, entries):
    """Render the artifact document (ordered, deterministic, no
    timestamp — idempotency by construction).

    `models` is {provider: [model_id, ...]} in declaration order;
    `entries` is {(provider, model_id): binary}. Every provider section
    carries the catalog facts (provider, shape, declaration) plus, for
    one-shot-cli profiles, the `models` list the adapters resolve: each
    entry `{"model_id": ..., "entry"?: {"binary", "argv_template"}}` —
    the shape run.py's `_validated_model_entry` validates. Resident-server
    profiles record their served model ids under `served_models` (they
    resolve them from their own declaration, never from the one-shot
    preset). Models are sorted by id so the rendering never depends on
    flag order. The document carries the managed marker as its first
    field — the ownership signal write_atomic emits with every artifact
    it writes."""
    providers = {}
    declared = set(models) | {provider for provider, _ in entries}
    for provider in sorted(declared):
        section = dict(catalog[provider])  # provider, shape, declaration
        model_ids = sorted(models.get(provider, []))
        if section["shape"] == "one-shot-cli":
            section["models"] = [
                ({"model_id": model_id,
                  "entry": {"binary": entries[(provider, model_id)],
                            "argv_template": list(ENTRY_ARGV_TEMPLATE)}}
                 if (provider, model_id) in entries else
                 {"model_id": model_id})
                for model_id in model_ids]
        else:
            section["served_models"] = model_ids
        providers[provider] = section
    return {
        MANAGED_MARKER_FIELD: MANAGED_MARKER_VALUE,
        "preset_version": PRESET_VERSION,
        "registry_source": REGISTRY_SOURCE,
        "note": NOTE,
        "providers": providers,
    }


def render(document):
    """The artifact bytes: fixed order, no timestamp — a re-run with the
    same declaration is byte-identical (idempotency)."""
    return (json.dumps(document, indent=2, ensure_ascii=False,
                       sort_keys=False) + "\n").encode("utf-8")


def _valid_models_list(models):
    """A one-shot-cli `models` list under the strict schema: each entry
    validates under the same guards run.py's `_validated_model_entry`
    applies — a non-blank `model_id` string, and an `entry` override
    with a non-blank, non-absolute `binary` and a non-empty
    `argv_template` list of non-blank strings."""
    if not isinstance(models, list):
        return False
    for model in models:
        if not isinstance(model, dict):
            return False
        model_id = model.get("model_id")
        if not isinstance(model_id, str) or not model_id.strip():
            return False
        entry = model.get("entry")
        if entry is None:
            continue
        if (not isinstance(entry, dict)
                or not isinstance(entry.get("binary"), str)
                or not entry.get("binary").strip()
                or "/" in entry.get("binary")
                or not isinstance(entry.get("argv_template"), list)
                or not entry.get("argv_template")
                or not all(isinstance(token, str) and token.strip()
                           for token in entry["argv_template"])):
            return False
    return True


def _valid_section(provider_id, section):
    """One `providers` section under the strict schema: the section keys
    build_document renders — `provider` matching its mapping key, a
    valid `shape`, a non-blank `declaration`, and the shape's own list
    (`models` for a one-shot-cli, `served_models` for a resident-server)
    present and valid."""
    if not isinstance(section, dict):
        return False
    if section.get("provider") != provider_id:
        return False
    shape = section.get("shape")
    if shape not in VALID_SHAPES:
        return False
    declaration = section.get("declaration")
    if not isinstance(declaration, str) or not declaration.strip():
        return False
    if shape == "one-shot-cli":
        return "models" in section and _valid_models_list(section["models"])
    served = section.get("served_models")
    return (isinstance(served, list)
            and all(isinstance(model_id, str) and model_id.strip()
                    for model_id in served))


def _is_valid_managed_document(doc):
    """Strict schema validation of a candidate managed document: the
    managed marker with the documented exact value, the exact
    `preset_version` (an integer — never a bool or a float that happens
    to compare equal), and a `providers` mapping of structurally valid
    sections — the shape build_document renders and write_atomic emits.
    """
    if not isinstance(doc, dict):
        return False
    if doc.get(MANAGED_MARKER_FIELD) != MANAGED_MARKER_VALUE:
        return False
    version = doc.get("preset_version")
    if (not isinstance(version, int) or isinstance(version, bool)
            or version != PRESET_VERSION):
        return False
    providers = doc.get("providers")
    if not isinstance(providers, dict):
        return False
    for provider_id, section in providers.items():
        if not isinstance(provider_id, str) or not provider_id.strip():
            return False
        if not _valid_section(provider_id, section):
            return False
    return True


def _is_legacy_baseline_document(doc):
    """True when `doc` is the exact shape a BASELINE version of this
    script wrote: a JSON object whose top-level keys are exactly the
    baseline's rendered key set (`preset_version` + `registry_source` +
    `note` + `providers`), carrying the exact `preset_version` and a
    `providers` mapping whose sections pass the same strict schema
    validation — and NO `managed_by` marker. Such a document is a legacy
    artifact, never written by the current write path; the strict
    ownership refusal (R1-001) still rejects it, but its refusal detail
    is actionable (R4). The minimal two-key shape (`preset_version` +
    `providers` alone) is NOT this legacy shape — it is foreign
    (R2-LegacyForeignOwnershipAmbiguity) and keeps the generic refusal."""
    if not isinstance(doc, dict):
        return False
    if MANAGED_MARKER_FIELD in doc:
        return False
    if frozenset(doc) != LEGACY_BASELINE_KEY_SET:
        return False
    version = doc.get("preset_version")
    if (not isinstance(version, int) or isinstance(version, bool)
            or version != PRESET_VERSION):
        return False
    providers = doc.get("providers")
    if not isinstance(providers, dict):
        return False
    for provider_id, section in providers.items():
        if not isinstance(provider_id, str) or not provider_id.strip():
            return False
        if not _valid_section(provider_id, section):
            return False
    return True


def classify_uninstall_target(path):
    """Read the target ONCE (bounded and total, R3-001) and classify it
    for `--uninstall`:

    - "managed": this script's managed document — the managed marker plus
      strict schema validation (the ownership check R1-001 / R2);
    - "legacy-baseline": the exact 4-key baseline artifact
      (`preset_version` + `registry_source` + `note` + `providers`,
      structurally valid sections) written by the baseline versions of
      this script with NO managed marker (R4) — refused with the
      distinct, actionable migration detail, never auto-deleted;
    - "foreign": any other target — unreadable, oversized, undecodable,
      unparseable, or not a baseline/managed shape (including the
      minimal two-key `preset_version` + `providers` shape, which is
      foreign, R2-LegacyForeignOwnershipAmbiguity) — refused with the
      existing generic detail.

    Only "managed" is removable; the other two are refused and left
    byte-intact."""
    try:
        doc = json.loads(read_bounded(path))
    except (OSError, ValueError):
        return "foreign"
    if _is_valid_managed_document(doc):
        return "managed"
    if _is_legacy_baseline_document(doc):
        return "legacy-baseline"
    return "foreign"


def is_managed_preset(path):
    """True only when `path` holds THIS script's managed document: a
    JSON object carrying the managed marker (`managed_by` with the
    documented exact value), the exact `preset_version`, and a
    `providers` mapping whose sections pass strict schema validation.
    The marker is the ownership signal (R1-001 / R2): foreign JSON that
    merely carries `preset_version` + `providers` — or any document
    failing the strict schema, written by any other tool or an older
    version of this script (a legacy markerless baseline artifact, R4) —
    is NOT managed, so `--uninstall` refuses it (the named error
    `not-a-preset`) and leaves it byte-intact. The read is bounded and
    total (R3-001): an oversized target is refused without being read
    whole, and OS/decode errors are the same refusal, never a traceback.
    """
    return classify_uninstall_target(path) == "managed"


def check_destination(path):
    """The repo-write guard: the managed artifact lives OUTSIDE every
    repository — a destination that resolves inside the checkout is the
    named refusal `repo-write`, in every mode (create, dry-run, uninstall):
    this script never writes, and never deletes, anything in the repo.
    Both the resolved TARGET and the resolved CONTAINING DIRECTORY are
    checked: a symlinked parent can land the write inside the
    checkout even when the path text looks external, and an in-checkout
    symlink pointing outside would have its link entry replaced by a real
    file in the checkout — either way the real destination is refused."""
    resolved = Path(os.path.realpath(path))
    resolved_dir = Path(os.path.realpath(path.parent))
    repo = Path(os.path.realpath(REPO_ROOT))

    def inside_repo(target):
        return target == repo or repo in target.parents

    if inside_repo(resolved) or inside_repo(resolved_dir):
        _fail("repo-write",
              "the artifact path %s (or its containing directory) resolves "
              "inside the repository %s — the local install preset stays "
              "outside every repository" % (path, repo))
    if path.exists() and path.is_dir():
        _fail("repo-write",
              "the artifact path %s is a directory, not a file" % path)


def write_atomic(path, data):
    """Write the artifact atomically: a temp file in the destination
    directory + rename — the directory entry is replaced in one step and
    a failed write never leaves a partial artifact. This is the script's
    ONLY write; nothing else is created, anywhere. The data written is
    the rendered managed document — it carries the managed marker
    (`managed_by`), so every artifact this write emits is an uninstall
    target the strict ownership check accepts."""
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp = tempfile.mkstemp(prefix=".local-install-", suffix=".tmp",
                               dir=str(path.parent))
    try:
        with os.fdopen(fd, "wb") as handle:
            handle.write(data)
        os.replace(tmp, path)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def main(argv=None):
    parser = argparse.ArgumentParser(
        prog="local-install-preset.py",
        description="Manage the local-only install preset artifact at "
                    "$HOME/.config/jai-inference/local-install.json: which "
                    "local runtime profiles are installed "
                    "on this host, plus the model-id -> per-model entry "
                    "mapping the one-shot adapters resolve. Outside every "
                    "repository; never committed; idempotent; reversible.")
    parser.add_argument("--dry-run", action="store_true",
                        help="print the artifact that would be written and "
                             "write nothing (not even the config directory)")
    parser.add_argument("--uninstall", action="store_true",
                        help="remove the managed artifact (only it); a "
                             "no-op when it is absent")
    parser.add_argument("--out", default=None,
                        help="the artifact path (default: %s); refused "
                             "when it resolves inside the repository"
                             % default_artifact_path())
    parser.add_argument("--model", action="append", default=[],
                        metavar="PROVIDER=MODEL_ID",
                        help="declare an installed model for a catalog "
                             "profile (repeatable)")
    parser.add_argument("--entry", action="append", default=[],
                        metavar="PROVIDER=MODEL_ID=BINARY",
                        help="declare a per-model entry override for a "
                             "DECLARED one-shot model (repeatable); "
                             "rejected for a resident-server profile "
                             "(resident-entry) and for a repeated "
                             "provider+model (duplicate-entry)")
    args = parser.parse_args(argv)

    if args.uninstall and (args.model or args.entry or args.dry_run):
        _fail("uninstall-flags",
              "--uninstall removes the managed artifact and takes no "
              "declaration or dry-run flags")

    out = Path(args.out) if args.out else default_artifact_path()
    check_destination(out)

    if args.uninstall:
        if out.exists():
            # Remove ONLY a managed preset artifact — any other existing
            # target is refused by name and left byte-intact (never
            # auto-deleted). A legacy artifact — the exact 4-key baseline
            # shape written by the baseline version of this script (R4) —
            # keeps the strict ownership refusal (R1-001) but gets a
            # distinct, actionable migration detail; foreign JSON —
            # including the minimal two-key `preset_version` +
            # `providers` shape (R2-LegacyForeignOwnershipAmbiguity) —
            # keeps the generic refusal.
            status = classify_uninstall_target(out)
            if status == "legacy-baseline":
                _fail("not-a-preset",
                      "the artifact path %s is a legacy local-install "
                      "preset written by the baseline version of this "
                      "script: it carries the baseline's rendered shape "
                      "(preset_version + registry_source + note + "
                      "providers with structurally valid sections) but no "
                      "managed-marker document — the field %r with the "
                      "exact value %r. --uninstall "
                      "removes only the managed artifact, so it refuses "
                      "this target and leaves it byte-intact (it is never "
                      "auto-deleted). Non-destructive migration: re-run "
                      "scripts/local-install-preset.py with the same "
                      "declaration flags (--model/--entry) so the "
                      "artifact is rewritten atomically with the managed "
                      "marker, or delete the file and recreate it with "
                      "the same flags"
                      % (out, MANAGED_MARKER_FIELD, MANAGED_MARKER_VALUE))
            if status != "managed":
                _fail("not-a-preset",
                      "the artifact path %s is not a managed local-install "
                      "preset (it carries no managed-marker document — the "
                      "field %r with the exact value %r, plus the exact "
                      "preset_version and a valid providers mapping — "
                      "written by this script); --uninstall removes only "
                      "the managed artifact and leaves everything else "
                      "intact"
                      % (out, MANAGED_MARKER_FIELD, MANAGED_MARKER_VALUE))
            out.unlink()  # removes ONLY the managed artifact, nothing else
            sys.stdout.write("PRESET OK uninstalled %s\n" % out)
        else:
            sys.stdout.write("PRESET OK nothing to remove (%s absent)\n" % out)
        return 0

    catalog = load_catalog()

    # Parse the declaration flags: every rejection is named, and nothing
    # is written before validation completes.
    models = {}
    seen = set()
    for value in args.model:
        try:
            provider, model_id = parse_kv("--model", value, 1)
        except ValueError as error:
            parser.error(str(error))
        if provider not in catalog:
            _fail("unknown-profile",
                  "the profile %r names no catalog declaration; known "
                  "profiles: %s" % (provider, ", ".join(sorted(catalog))
                                    or "(none)"))
        if (provider, model_id) in seen:
            _fail("duplicate-model",
                  "model %r declared twice for profile %r"
                  % (model_id, provider))
        seen.add((provider, model_id))
        models.setdefault(provider, []).append(model_id)

    entries = {}
    for value in args.entry:
        try:
            provider, model_id, binary = parse_kv("--entry", value, 2)
        except ValueError as error:
            parser.error(str(error))
        if provider not in catalog:
            _fail("unknown-profile",
                  "the profile %r names no catalog declaration; known "
                  "profiles: %s" % (provider, ", ".join(sorted(catalog))
                                    or "(none)"))
        # A resident-server profile resolves its served models from its
        # own declaration, never from the one-shot preset — an --entry for
        # one is rejected by name, never silently dropped while exiting 0.
        if catalog[provider]["shape"] == "resident-server":
            _fail("resident-entry",
                  "the entry names profile %r, a resident-server profile "
                  "that resolves its served models from its own "
                  "declaration — --entry only declares one-shot entries"
                  % provider)
        if (provider, model_id) not in seen:
            _fail("undeclared-model",
                  "the entry names model %r, which --model did not "
                  "declare for profile %r" % (model_id, provider))
        # A repeated --entry for the same provider+model is rejected by
        # name, never a silent overwrite of the previous one.
        if (provider, model_id) in entries:
            _fail("duplicate-entry",
                  "the entry for model %r, profile %r, is declared twice"
                  % (model_id, provider))
        # A trailing '=' yields an empty entry binary — rejected by name,
        # never persisted as PRESET OK.
        if not binary.strip():
            _fail("blank-entry",
                  "the entry binary for model %r, profile %r, is empty "
                  "(a trailing '=' in --entry declares no binary)"
                  % (model_id, provider))
        if "/" in binary:
            _fail("absolute-entry",
                  "the entry binary %r is a PATH command name, never an "
                  "absolute host path (the schema's guard)" % binary)
        entries[(provider, model_id)] = binary

    document = build_document(catalog, models, entries)
    data = render(document)
    n_models = sum(len(p.get("models", p.get("served_models", [])))
                   for p in document["providers"].values())

    if args.dry_run:
        sys.stdout.write("PRESET OK would write %s (%d profile(s), "
                         "%d model(s))\n" % (out, len(document["providers"]),
                                             n_models))
        sys.stdout.write(data.decode("utf-8"))
        return 0

    # Idempotency: an existing artifact with the same bytes is left
    # untouched — a re-run changes nothing, not even the mtime.
    if out.exists() and out.read_bytes() == data:
        sys.stdout.write("PRESET OK unchanged %s (idempotent re-run: no "
                         "change)\n" % out)
        return 0

    try:
        write_atomic(out, data)
    except OSError as error:
        sys.stdout.write("PRESET FAIL reason=write-failed detail=cannot "
                         "write %s: %s\n" % (out, error))
        return 1
    sys.stdout.write("PRESET OK wrote %s (%d profile(s), %d model(s))\n"
                     % (out, len(document["providers"]), n_models))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())