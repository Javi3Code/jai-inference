#!/usr/bin/env python3
"""One-shot runner for the mflux local runtime profile (T3; S7, S8).

This runner executes the declared CLI of
`providers/mflux/local-profile.json` for a model id REQUESTED BY THE
CALLER: it validates the id against the declared set, takes the one-shot
admission lease (the jev-audio discipline, self-contained — see
`admission.py`), invokes the declared binary with the declared argv
template (`{model_id}` filled from the caller's id — the core never
chooses, substitutes or rewrites it, S7), and writes a JSON receipt
carrying the engine-scoped identity `<provider>+<model-id>` (ADR 0002
axis 3; never a bare model id).

ANTI-ROUTER (S7, ADR 0003): the core validates, identifies, probes and
admits — it never selects, substitutes or rewrites a model, endpoint or
parameter. A model id absent from the declared set is the named error
`model-absent`, never a fallback to another pack. The upscale model
(`ByteDance-Seed/SeedVR2-3B`) is declared as a capability but NOT ready
(weights not downloaded): it is absent from `models`, so a run against it
is the same named error — never a fallback, never a silent substitution.

ONE-SHOT (S8): a process started per run that exits at the end — no port,
no server, no proxy, no daemon; a one-shot runtime never becomes resident
(the registry's single-server rule: mflux es un CLI one-shot, jamás un
segundo servidor residente).

Stdlib only — no third-party dependency, matching the repo's portable
python suites.

Usage:
    run.py --model MODEL_ID [--receipt PATH] [--timeout SECONDS]
           [--max-concurrent N] [--profile PATH]

  --model           the model id the caller requests — filled into the
                    declared argv template's `{model_id}` placeholder;
                    must be one of the declared models (named error
                    `model-absent` otherwise)
  --receipt         path of the JSON receipt to write (optional; the
                    identity is also on the stdout result line)
  --timeout         wall-clock bound for the CLI child in seconds
                    (default: the admission module's run bound); a
                    timeout ends the run with the named reason
                    `runtime-timeout`
  --max-concurrent  admission cap override (else MFLUX_MAX_CONCURRENT,
                    else 1); invalid values exit 2
  --profile         the declaration file (default: local-profile.json
                    beside this script)

Exit codes / output contract (pinned by tests/test_runner.py):
  success              exit 0, stdout `RUN OK identity=<provider>+<model-id> exit=0`
  named failure         exit 1, stdout `RUN FAIL reason=<name> detail=<...>`:
                       `model-absent` (S7 named error, never a fallback),
                       `invalid-profile` (the declaration is missing,
                       unreadable or not a one-shot-cli profile),
                       `cli-absent` (the declared binary is not on PATH),
                       `runtime-failed` (the CLI exited non-zero; the
                       receipt carries the real exit status),
                       `runtime-timeout` (the CLI exceeded its bound)
  validation error     exit 2 (usage errors, invalid cap)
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

# ADR 0002 axis 1 wire kind for mflux: a process started per run that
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
    """End the run with a named reason — the S7 discipline: every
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
    return profile


def _resolve_model_id(profile, requested):
    """The caller's model id must be one of the declared set — a model
    absent from the profile is the named error `model-absent`, never a
    fallback, never a substitution (S7, ADR 0003). The declared list is
    echoed for the operator's eye only; it is never a selection order."""
    declared = [m.get("model_id")
                for m in profile.get("models") or []
                if isinstance(m, dict) and isinstance(m.get("model_id"), str)]
    if requested in declared:
        return requested
    _fail("model-absent",
          "model %r is not declared ready in the profile; no fallback, "
          "no substitution (S7, ADR 0003); declared models: %s"
          % (requested, ", ".join(sorted(declared)) or "(none)"))


def _build_argv(profile, model_id, cli_path):
    """The argv the CLI is executed with: the resolved binary plus the
    declared argv template with the ONLY declared placeholder
    (`{model_id}`) filled from the model id the CALLER requested — the
    runner never chooses, substitutes or rewrites it (S7)."""
    return [cli_path] + [
        token.replace(MODEL_ID_PLACEHOLDER, model_id)
        for token in profile["entry"]["argv_template"]]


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
    """ADR 0002 axis 3: the engine-scoped pair <provider>+<model-id>,
    never the bare model id. The provider key comes from the declaration
    (the identity source), never from a hardcoded constant."""
    return "%s+%s" % (profile.get("provider"), model_id)


def main(argv=None):
    parser = argparse.ArgumentParser(
        description="One-shot runner for the mflux local runtime profile "
                    "(no server, no proxy, no daemon; S7, S8).")
    parser.add_argument("--model", required=True,
                        help="the model id the caller requests (must be "
                             "one of the declared models)")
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
    if args.timeout <= 0:
        parser.error("--timeout must be positive")

    # 1. Identify: load the declaration, resolve the requested model id.
    #    An absent model is the named error `model-absent` — checked
    #    BEFORE any admission state is touched (S7).
    profile = _load_profile(args.profile)
    model_id = _resolve_model_id(profile, args.model)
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
        binary = profile["entry"]["binary"]
        cli_path = shutil.which(binary)
        if cli_path is None:
            _fail("cli-absent",
                  "the declared CLI %r is not on PATH" % binary)
        argv = _build_argv(profile, model_id, cli_path)
        started = time.monotonic()
        timed_out = False
        exit_status = None
        out_raw = err_raw = None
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