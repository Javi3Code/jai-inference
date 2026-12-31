#!/usr/bin/env python3
"""One-shot runner for the mflux local runtime profile.

This runner executes the declared CLI of
`providers/mflux/local-profile.json` for a model id REQUESTED BY THE
CALLER: it resolves the id against the LOCAL INSTALL PRESET (the tracked
declaration carries no installed-pack inventory — which packs are
installed stays local and unpublished, so `models` is empty in the
tracked declaration and the installed set is resolved from the local-only
preset), takes the one-shot admission lease (the jev-audio
discipline, self-contained — see `admission.py`), invokes the model's
PER-MODEL ENTRY — mflux 0.24.0 exposes per-family CLI entry points,
not a single generic run — with `{model_id}` filled from the
caller's id (the core never chooses, substitutes or rewrites it),
and writes a JSON receipt carrying the engine-scoped identity
`<provider>+<model-id>` (never a bare model id).

ANTI-ROUTER: the core validates, identifies, probes and
admits — it never selects, substitutes or rewrites a model, endpoint or
parameter. A model id absent from the resolved set (the local preset, or
the profile's declared list when the profile declares models) is the
named error `model-absent`, never a fallback to another pack. The
upscale route (`ByteDance-Seed/SeedVR2-3B`) is declared as a capability
but NOT ready (weights not downloaded): it is absent from the local
preset until the operator lists it, so a run against it is the same
named error — never a fallback, never a silent substitution.

ONE-SHOT: a process started per run that exits at the end — no port,
no server, no proxy, no daemon; a one-shot runtime never becomes resident
(the registry's single-server rule: mflux es un CLI one-shot, jamás un
segundo servidor residente).

Stdlib only — no third-party dependency, matching the repo's portable
python suites.

Usage:
    run.py --model MODEL_ID [--receipt PATH] [--timeout SECONDS]
           [--max-concurrent N] [--profile PATH]

  --model           the model id the caller requests — filled into the
                    resolved entry's argv template's `{model_id}`
                    placeholder; must be one of the resolved models
                    (named error `model-absent` otherwise)
  --receipt         path of the JSON receipt to write (optional; the
                    identity is also on the stdout result line)
  --timeout         wall-clock bound for the CLI child in seconds
                    (default: the admission module's run bound); a
                    non-finite value (NaN, infinity) is a validation
                    error (exit 2); a timeout ends the run with the
                    named reason `runtime-timeout`
  --max-concurrent  admission cap override (else MFLUX_MAX_CONCURRENT,
                    else 1); invalid values exit 2
  --profile         the declaration file (default: local-profile.json
                    beside this script)

The installed set (model ids + per-model entries) is resolved from the
local-only install preset: env MFLUX_LOCAL_PRESET (the explicit
override — it takes precedence and names any file), else the local
install preset ARTIFACT ~/.config/jai-inference/local-install.json —
the adapter's per-provider entry inside it — outside every repository. The artifact is `{"preset_version": 1, "providers": {"mflux":
{"models": [{"model_id": "...", "entry": {"binary": "...",
"argv_template": ["--model", "{model_id}"]}}, ...]}}}`; the override
file keeps the flat shape `{"provider": "mflux", "models": [...]}`,
and the loader accepts either shape at either path. A model without an
`entry` runs through the profile's declared default entry. A missing or
malformed preset is the named error `invalid-profile` — never a silent
empty set and never a fallback.

The preset fallback applies ONLY when the declaration's `models` is
ABSENT or an EMPTY list: a
`models` list that is present and non-empty IS the declared set and
must be well-formed — a non-list `models`, a non-object entry, a
missing or blank `model_id`, a malformed per-model `entry`, or an
`argv_template` token that is not a string is the
named error `invalid-profile`, never a preset fallback and never a
success.

Exit codes / output contract (pinned by tests/test_runner.py):
  success              exit 0, stdout `RUN OK identity=<provider>+<model-id> exit=0`
  named failure         exit 1, stdout `RUN FAIL reason=<name> detail=<...>`:
                       `model-absent` (a named error, never a fallback),
                       `invalid-profile` (the declaration or the local
                       install preset is missing, unreadable or malformed),
                       `cli-absent` (the resolved entry binary is not on
                       PATH),
                       `runtime-failed` (the CLI exited non-zero, or
                       could not be executed — an exec `OSError`; the
                       receipt carries the real exit status or the
                       failed attempt),
                       `runtime-timeout` (the CLI exceeded its bound)
  validation error     exit 2 (usage errors, invalid cap, non-finite
                       `--timeout`)
  admission refusal    exit 5, stdout empty, stderr
                       `admission refused: <why>; runtime not started` —
                       the CLI was NEVER contacted; with --receipt a
                       refusal receipt is written (the jev-audio
                       exit-5/refusal-receipt precedent)

The receipt write is non-fatal (the jev-audio precedent): a receipt-path
error warns on stderr and the run's result line still stands.
"""
import argparse
import json
import math
import os
import shutil
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path

import admission  # self-contained sibling (same dir), stdlib only

PROVIDER_DIR = Path(__file__).resolve().parent
DEFAULT_PROFILE = PROVIDER_DIR / "local-profile.json"
DEFAULT_TIMEOUT_S = admission.DEFAULT_RUN_BOUND_S
MODEL_ID_PLACEHOLDER = "{model_id}"

# The local-only install preset: the installed set (model ids +
# per-model entries) lives OUTSIDE every repository — which packs are
# installed stays local and unpublished. The explicit env override
# first, then the local install preset artifact at its default location;
# never a path inside this repository.
PRESET_ENV_VAR = "MFLUX_LOCAL_PRESET"


def default_preset_path():
    """The local install preset's default location (outside the repo):
    the managed artifact `local-install.json` — the adapter resolves its
    installed set from its per-provider entry inside it."""
    return (Path.home() / ".config" / "jai-inference"
            / "local-install.json")

# The wire kind for mflux: a process started per run that
# exits at the end; no port, no server, no proxy.
PROVIDER_KIND = "one-shot-cli"
RECEIPT_VERSION = 1

EXIT_OK = 0
EXIT_NAMED_FAILURE = 1
EXIT_VALIDATION = 2
EXIT_ADMISSION_REFUSED = 5

# Receipt excerpts of the CLI's output are bounded (a runaway CLI must not
# produce a giant receipt); the full output is never persisted.
OUTPUT_EXCERPT_LIMIT = 4000


def _fail(reason, detail):
    """End the run with a named reason — the named-error discipline: every
    rejection is named, never silent and never retried elsewhere."""
    sys.stdout.write("RUN FAIL reason=%s detail=%s\n" % (reason, detail))
    raise SystemExit(EXIT_NAMED_FAILURE)


def _emit_receipt(receipt, path):
    """Write the receipt (or stay silent when no path was given); never
    fatal — a receipt error of any kind warns on stderr and the run's
    result line still stands (the jev-audio _emit_receipt precedent)."""
    if not path:
        return
    try:
        Path(path).write_text(
            json.dumps(receipt, indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8")
        sys.stderr.write("receipt: %s\n" % path)
    except (OSError, ValueError, TypeError) as error:
        sys.stderr.write("mflux: warning: could not write receipt %s: %s\n"
                         % (path, error))


def _load_profile(path):
    try:
        profile = json.loads(Path(path).read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        _fail("invalid-profile",
              "cannot read declaration %s: %s" % (path, error))
    if not isinstance(profile, dict):
        _fail("invalid-profile",
              "declaration %s is not a JSON object" % path)
    if profile.get("shape") != "one-shot-cli":
        _fail("invalid-profile",
              "declaration %s has shape %r, expected one-shot-cli"
              % (path, profile.get("shape")))
    entry = profile.get("entry")
    if (not isinstance(entry, dict)
            or not isinstance(entry.get("binary"), str)
            or not entry.get("binary")
            or not isinstance(entry.get("argv_template"), list)
            or not entry.get("argv_template")):
        _fail("invalid-profile",
              "one-shot-cli entry must declare {binary, argv_template}")
    if any(not isinstance(token, str)
           for token in entry["argv_template"]):
        _fail("invalid-profile",
              "one-shot-cli entry's argv_template tokens must be strings "
              "(a non-string token is never passed to the CLI)")
    return profile


def _validated_model_entry(model, source):
    """Validate ONE entry of a `models` list — a profile declaration or a
    local install preset — and return its `(model_id, entry_or_None)`
    pair. A malformed entry is the named error `invalid-profile`, never a
    silent skip and never a fallback: the guards are the SAME for both
    sources (each model needs a `model_id`; an `entry` override needs
    {binary, argv_template} with the same guards as the top-level entry).
    """
    if (not isinstance(model, dict)
            or not isinstance(model.get("model_id"), str)):
        _fail("invalid-profile",
              "%s has a malformed models entry (each model needs a "
              "`model_id`)" % source)
    entry = model.get("entry")
    if entry is not None and (
            not isinstance(entry, dict)
            or not isinstance(entry.get("binary"), str)
            or not entry.get("binary")
            or not isinstance(entry.get("argv_template"), list)
            or not entry.get("argv_template")):
        _fail("invalid-profile",
              "%s has a malformed per-model entry (an `entry` override "
              "needs {binary, argv_template})" % source)
    if entry is not None and any(
            not isinstance(token, str)
            for token in entry["argv_template"]):
        _fail("invalid-profile",
              "%s has a malformed per-model entry (argv_template tokens "
              "must be strings)" % source)
    return model["model_id"], entry


def _resolve_model_id(profile, requested):
    """The caller's model id must be one of the RESOLVED set — a model
    absent from the resolved set is the named error `model-absent`, never
    a fallback, never a substitution. The resolved list is
    echoed for the operator's eye only; it is never a selection order.

    Resolution: the local-preset fallback applies ONLY when the declaration's
    `models` is ABSENT or an EMPTY list — a tracked declaration then
    carries no installed-pack inventory and the installed set (model
    ids + per-model entries) is resolved from the local-only install
    preset. A `models` list that is present and NON-EMPTY is the
    declared set (the classic shape) and must be well-formed: a non-list
    `models`, a non-object entry, a missing or blank `model_id`, a
    malformed per-model `entry`, or an `argv_template` token that is not
    a string is the named error `invalid-profile` — never a fallback to
    the preset and never a success.

    Returns `(model_id, entry_or_None)`: the per-model `entry` override
    (a dict with binary + argv_template) when the resolved entry declares
    one, else None (the top-level entry applies)."""
    declared_models = profile.get("models")
    if "models" not in profile or declared_models == []:
        # Absent or an empty list: the declaration carries no
        # installed-pack inventory — the installed set is resolved from
        # the local-only install preset (the ONLY fallback case).
        declared = _load_preset_models(profile.get("provider"))
    else:
        # Present and non-empty: the declared set, validated entry by
        # entry — malformed is the named error `invalid-profile`, never a
        # silent skip into the preset.
        if not isinstance(declared_models, list):
            _fail("invalid-profile",
                  "the profile declaration's `models` must be a list "
                  "(only an absent or empty `models` resolves the "
                  "installed set from the local install preset)")
        declared = []
        for model in declared_models:
            model_id, entry = _validated_model_entry(
                model, "the profile declaration")
            if not model_id.strip():
                _fail("invalid-profile",
                      "the profile declaration has a blank `model_id` "
                      "(each model needs a non-blank `model_id`)")
            declared.append((model_id, entry))
    for model_id, entry in declared:
        if model_id == requested:
            return requested, entry
    _fail("model-absent",
          "model %r is not declared ready in the resolved set (local "
          "install preset when the profile declares no models); no "
          "fallback, no substitution; resolved models: %s"
          % (requested, ", ".join(sorted(m for m, _ in declared)) or "(none)"))


def _preset_path():
    """The local install preset's path: the explicit env override
    MFLUX_LOCAL_PRESET first (it names any file and takes precedence),
    else the local install preset artifact at its default location
    outside every repository."""
    env = os.environ.get(PRESET_ENV_VAR)
    if env:
        return Path(env)
    return default_preset_path()


def _load_preset_models(provider_id):
    """Resolve the installed set from the local-only install preset:
    the artifact at the default location, or the file
    MFLUX_LOCAL_PRESET names (the explicit override — it takes
    precedence). A missing or malformed preset is the named error
    `invalid-profile` — never a silent empty set and never a fallback:
    without the preset the installed set cannot be resolved at all.
    Returns a list of `(model_id, entry_or_None)` pairs.

    Two shapes are accepted at either path, detected structurally (the
    loader never hardcodes a source per shape):
      - the local install preset artifact: a `providers` mapping
        carrying this adapter's per-provider section
        `{"models": [{"model_id": ..., "entry"?: {...}}, ...]}` — the
        entry the adapter resolves;
      - the flat override shape (the MFLUX_LOCAL_PRESET precedent):
        `{"provider": ..., "models": [...]}`.
    """
    path = _preset_path()
    try:
        doc = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        _fail("invalid-profile",
              "cannot read the local install preset %s: %s — the tracked "
              "declaration carries no installed-pack inventory, so "
              "the installed set is resolved from the local-only preset "
              "(env %s)" % (path, error, PRESET_ENV_VAR))
    if not isinstance(doc, dict):
        _fail("invalid-profile",
              "the local install preset %s must be a JSON object" % path)
    if isinstance(doc.get("providers"), dict):
        # The artifact shape: the adapter's per-provider entry.
        section = doc["providers"].get(provider_id)
        if not isinstance(section, dict):
            _fail("invalid-profile",
                  "the local install preset %s carries no %r provider "
                  "section — the installed set cannot be resolved from "
                  "it" % (path, provider_id))
        models = section.get("models")
        if not isinstance(models, list):
            _fail("invalid-profile",
                  "the %r provider section of the local install preset "
                  "%s must carry a `models` list" % (provider_id, path))
    elif isinstance(doc.get("models"), list):
        # The flat override shape (the MFLUX_LOCAL_PRESET precedent).
        models = doc["models"]
    else:
        _fail("invalid-profile",
              "the local install preset %s must be a JSON object with a "
              "`models` list (the flat override shape) or a `providers` "
              "mapping with a %r provider section (the local install "
              "preset artifact shape)" % (path, provider_id))
    validated = []
    for item in models:
        validated.append(_validated_model_entry(
            item, "the local install preset %s" % path))
    return validated


def _build_argv(entry, model_id, cli_path):
    """The argv the CLI is executed with: the resolved entry binary plus
    the entry's argv template with the ONLY declared placeholder
    (`{model_id}`) filled from the model id the CALLER requested — the
    runner never chooses, substitutes or rewrites it. The entry is
    the model's per-model override when one exists (mflux 0.24.0
    exposes per-family CLI entry points), else the profile's declared
    top-level entry."""
    return [cli_path] + [
        token.replace(MODEL_ID_PLACEHOLDER, model_id)
        for token in entry["argv_template"]]


def _excerpt(raw):
    """Decode and bound one captured output stream for the receipt."""
    if raw is None:
        return None
    text = raw.decode("utf-8", "replace") if isinstance(raw, bytes) else raw
    if len(text) > OUTPUT_EXCERPT_LIMIT:
        return (text[:OUTPUT_EXCERPT_LIMIT]
                + "... [truncated %d chars]" % (len(text) - OUTPUT_EXCERPT_LIMIT))
    return text


def _identity(profile, model_id):
    """The engine-scoped pair <provider>+<model-id>,
    never the bare model id. The provider key comes from the declaration
    (the identity source), never from a hardcoded constant."""
    return "%s+%s" % (profile.get("provider"), model_id)


def main(argv=None):
    parser = argparse.ArgumentParser(
        description="One-shot runner for the mflux local runtime profile "
                    "(no server, no proxy, no daemon).")
    parser.add_argument("--model", required=True,
                        help="the model id the caller requests (must be "
                             "one of the resolved models: the local "
                             "install preset when the profile declares "
                             "no models)")
    parser.add_argument("--receipt", default=None,
                        help="path of the JSON receipt to write")
    parser.add_argument("--timeout", type=float, default=DEFAULT_TIMEOUT_S,
                        help="wall-clock bound for the CLI child in "
                             "seconds (default: %.0f)" % DEFAULT_TIMEOUT_S)
    parser.add_argument("--max-concurrent", type=int, default=None,
                        help="admission cap override (else %s, else %d)"
                             % (admission.CAP_ENV_VAR,
                                admission.DEFAULT_MAX_CONCURRENT))
    parser.add_argument("--profile", default=str(DEFAULT_PROFILE),
                        help="the profile declaration file")
    args = parser.parse_args(argv)
    if not math.isfinite(args.timeout):
        parser.error("--timeout must be a finite number of seconds "
                     "(NaN and infinity are refused)")
    if args.timeout <= 0:
        parser.error("--timeout must be positive")

    # 1. Identify: load the declaration, resolve the requested model id
    #    against the resolved set (the local install preset when the
    #    profile declares no models) and the model's per-model entry.
    #    An absent model is the named error `model-absent` — checked
    #    BEFORE any admission state is touched.
    profile = _load_profile(args.profile)
    model_id, model_entry = _resolve_model_id(profile, args.model)
    identity = _identity(profile, model_id)

    # 2. Admit: the local concurrency cap is held -> refuse with a
    #    receipt and NEVER contact the runtime (the jev-audio exit-5
    #    refusal path). The lease TTL is derived from the run bound.
    cap = admission.resolve_cap(args.max_concurrent)
    if cap is None:
        sys.stderr.write(
            "mflux: validation error: --max-concurrent / %s must be a "
            "positive integer\n" % admission.CAP_ENV_VAR)
        return EXIT_VALIDATION
    try:
        lease = admission.acquire(cap, timeout_s=args.timeout)
    except admission.AdmissionRefused as exc:
        refusal = {
            "receipt_version": RECEIPT_VERSION,
            "timestamp_utc": datetime.now(timezone.utc).isoformat(),
            "provider_kind": PROVIDER_KIND,
            "provider": profile.get("provider"),
            "model_id": model_id,
            "model_identity": identity,
            "argv": None,
            "exit_status": EXIT_ADMISSION_REFUSED,
            "timeout": {"limit_s": args.timeout, "exceeded": False},
            "admission": {"refused": True, "reason": exc.reason,
                           "cap": exc.cap, "active": exc.active},
            "latency_ms": 0.0,
            "stdout": None,
            "stderr": None,
        }
        _emit_receipt(refusal, args.receipt)
        sys.stderr.write("admission refused: %s; runtime not started\n" % exc)
        return EXIT_ADMISSION_REFUSED

    # 3. Run: invoke the declared CLI for the caller's model id under a
    #    bounded wall clock; the lease is released in the finally path —
    #    a crash or a named failure must not leak a lease beyond the TTL.
    try:
        # The model's entry: the per-model override when the resolved
        # set declares one, else the profile's default entry.
        entry = model_entry or profile["entry"]
        binary = entry["binary"]
        cli_path = shutil.which(binary)
        if cli_path is None:
            _fail("cli-absent",
                  "the resolved CLI %r is not on PATH" % binary)
        argv = _build_argv(entry, model_id, cli_path)
        started = time.monotonic()
        timed_out = False
        exit_status = None
        out_raw = err_raw = None
        exec_error = None
        try:
            proc = subprocess.run(argv, capture_output=True,
                                  timeout=args.timeout)
            exit_status = proc.returncode
            out_raw, err_raw = proc.stdout, proc.stderr
        except subprocess.TimeoutExpired as exc:
            # The child is killed by subprocess.run at the bound; the
            # output captured so far still lands in the receipt.
            timed_out = True
            out_raw, err_raw = exc.stdout, exc.stderr
        except OSError as exc:
            # The exec itself failed (the resolved binary vanished or
            # became non-executable between PATH resolution and exec, or
            # the OS refused the fork): the named runtime failure
            # `runtime-failed` on the existing runtime-failure
            # exit/receipt path — never an uncaught traceback.
            exec_error = exc
        latency_ms = (time.monotonic() - started) * 1000.0
        receipt = {
            "receipt_version": RECEIPT_VERSION,
            "timestamp_utc": datetime.now(timezone.utc).isoformat(),
            "provider_kind": PROVIDER_KIND,
            "provider": profile.get("provider"),
            "model_id": model_id,
            "model_identity": identity,
            "argv": argv,
            "exit_status": exit_status,
            "timeout": {"limit_s": args.timeout, "exceeded": timed_out},
            "admission": {"refused": False, "cap": cap,
                           "run_id": lease.get("run_id")},
            "latency_ms": round(latency_ms, 3),
            "stdout": _excerpt(out_raw),
            "stderr": _excerpt(err_raw),
        }
        _emit_receipt(receipt, args.receipt)
        if exec_error is not None:
            _fail("runtime-failed",
                  "the declared CLI could not be executed: %s" % exec_error)
        if timed_out:
            _fail("runtime-timeout",
                  "the declared CLI exceeded the %gs run bound"
                  % args.timeout)
        if exit_status != 0:
            _fail("runtime-failed",
                  "the declared CLI exited %d" % exit_status)
        sys.stdout.write("RUN OK identity=%s exit=0\n" % identity)
        return EXIT_OK
    finally:
        admission.release(lease)


if __name__ == "__main__":
    raise SystemExit(main())