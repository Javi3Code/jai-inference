#!/usr/bin/env python3
"""Local-only install preset manager (T5; S4, S5 — odd/tasks/local-provider-core.md).

This operator script manages the LOCAL-ONLY install preset artifact at
`$HOME/.config/jai-inference/local-install.json` — OUTSIDE every repository,
never committed (S4: install-specific data stays local and unpublished).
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
- It NEVER duplicates the model registry (S5): the single source of host
  model facts is `local_llm/docs/models/registry.md`; the artifact POINTS
  at it (`registry_source`) and never copies its rows. The installed set
  is the operator's declaration at run time (`--model`), so no host
  inventory ever lives in this tracked script.
- It is IDEMPOTENT: the recorded document carries no timestamp and is
  rendered in a fixed order, so re-running with the same declaration
  produces a byte-identical artifact and reports `unchanged` without
  rewriting the file at all.
- It is REVERSIBLE: `--uninstall` removes ONLY the managed artifact (never
  a sibling file, never anything else), and it refuses a target that is
  not a managed preset document (the named error `not-a-preset`, leaving
  the file byte-intact); it is a clean no-op when the artifact is absent.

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
                         that is not a managed preset artifact — refused,
                         the target left intact), `invalid-declaration`
                         (a catalog declaration is unreadable or malformed)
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
# S5: the single source of host model facts — the artifact points at it,
# never copies its rows.
REGISTRY_SOURCE = "local_llm/docs/models/registry.md"
NOTE = ("Local-only install preset (T5, odd/tasks/local-provider-core.md): "
        "which local runtime profiles are installed on this host, plus the "
        "model-id -> per-model entry mapping the one-shot adapters resolve "
        "(the shape providers/mflux/run.py expects). Install-specific data "
        "(S4): stays on this host, never committed; host model facts are "
        "NOT duplicated here — the single source is "
        "local_llm/docs/models/registry.md (S5).")

# The argv template a per-model entry override declares — the per-family
# CLI convention documented in providers/mflux/local-profile.json (R3-001:
# mflux 0.24.0 exposes per-family entry points, {model_id} is filled from
# the caller's id, never chosen or rewritten by the core — S7).
ENTRY_ARGV_TEMPLATE = ["--model", "{model_id}"]

VALID_SHAPES = ("resident-server", "one-shot-cli")


def default_artifact_path():
    """The managed artifact's default location: outside every repository
    (S4), under the operator's HOME."""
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
            doc = json.loads(profile_path.read_text(encoding="utf-8"))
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
    flag order."""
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


def is_managed_preset(path):
    """True only when `path` holds THIS script's managed document: a JSON
    object carrying the preset's own `preset_version` and `providers`
    keys. `--uninstall` refuses (the named error `not-a-preset`) anything
    that is not this shape, so it can never unlink an arbitrary file that
    merely happens to sit at the selected --out (R1-UninstallArbitraryFile).
    """
    try:
        doc = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return False
    return isinstance(doc, dict) and "preset_version" in doc \
        and "providers" in doc


def check_destination(path):
    """The repo-write guard (S4): the managed artifact lives OUTSIDE every
    repository — a destination that resolves inside the checkout is the
    named refusal `repo-write`, in every mode (create, dry-run, uninstall):
    this script never writes, and never deletes, anything in the repo.
    Both the resolved TARGET and the resolved CONTAINING DIRECTORY are
    checked (R2-002): a symlinked parent can land the write inside the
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
              "outside every repository (S4)" % (path, repo))
    if path.exists() and path.is_dir():
        _fail("repo-write",
              "the artifact path %s is a directory, not a file" % path)


def write_atomic(path, data):
    """Write the artifact atomically: a temp file in the destination
    directory + rename — the directory entry is replaced in one step and
    a failed write never leaves a partial artifact. This is the script's
    ONLY write; nothing else is created, anywhere."""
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
                    "$HOME/.config/jai-inference/local-install.json (T5; "
                    "S4, S5): which local runtime profiles are installed "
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
            # R1-UninstallArbitraryFile: remove ONLY a managed preset
            # artifact — any other existing target is refused by name and
            # left byte-intact.
            if not is_managed_preset(out):
                _fail("not-a-preset",
                      "the artifact path %s is not a managed local-install "
                      "preset (no preset_version/providers document); "
                      "--uninstall removes only the managed artifact and "
                      "leaves everything else intact" % out)
            out.unlink()  # removes ONLY the managed artifact, nothing else
            sys.stdout.write("PRESET OK uninstalled %s\n" % out)
        else:
            sys.stdout.write("PRESET OK nothing to remove (%s absent)\n" % out)
        return 0

    catalog = load_catalog()

    # Parse the declaration flags: every rejection is named (S7
    # discipline), and nothing is written before validation completes.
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
        # R1-IgnoredResidentEntry / R2-001 / R3-001 /
        # R4-ResidentEntrySilentlyIgnored: a resident-server profile
        # resolves its served models from its own declaration, never from
        # the one-shot preset — an --entry for one is rejected by name,
        # never silently dropped while exiting 0.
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
        # R3-001: a repeated --entry for the same provider+model is
        # rejected by name, never a silent overwrite of the previous one.
        if (provider, model_id) in entries:
            _fail("duplicate-entry",
                  "the entry for model %r, profile %r, is declared twice"
                  % (model_id, provider))
        # R4-BlankEntryBinaryAccepted: a trailing '=' yields an empty
        # entry binary — rejected by name, never persisted as PRESET OK.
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