"""jev-audio CLI: one-shot decide + read-only doctor/capabilities.

decide validates the input (wav mono 16 kHz) and the schema locally, then
spawns the ACTIVE profile's runtime CLI once (--local-files-only, --json)
under a wall timeout (--timeout, default 120 s) in its own process group
(POSIX), parses the typed decision, measures wall latency and child peak
RSS, and records a JSON receipt. Exit status propagates
from the runtime; validation failures exit 2 without loading the model;
exit 3 marks runtime output that is not a parseable decision; exit 4 marks a
runtime timeout (the child's whole process group is killed — TERM then KILL
after a short grace — receipt records it); exit 5 marks an admission refusal
(the local concurrency cap is held: the runtime is never started and the
receipt records admission.refused). The receipt write is non-fatal: a
receipt-path error warns on stderr and stdout still carries the decision JSON.
"""
import argparse
import json
import math
import os
import resource
import signal
import subprocess
import sys
import time

from . import __version__, admission, doctor, profiles, receipt, schema


def _child_rss_gib() -> float:
    """Peak child RSS in GiB.

    ru_maxrss units are platform-dependent: Linux reports kilobytes, macOS
    (and Windows) report bytes. Pick the divisor so the receipt's
    ru_maxrss_gib is correct on both.
    """
    maxrss = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
    divisor = (1 << 20) if sys.platform.startswith("linux") else (1 << 30)
    return maxrss / divisor


# Wall-clock bound for the one-shot runtime child (the test harness uses the
# same 120 s). A hung runtime (model-load deadlock, stalled child) must never
# block the wrapper forever: the one-shot contract is start, decide, exit.
# 1826578: the bound is declared by the runtime profile; this alias
# keeps the historical module constant sourced from the default profile.
DEFAULT_TIMEOUT_S = profiles.DEFAULT_PROFILE.default_timeout_s

# Exit statuses owned by the wrapper itself (runtime statuses propagate).
EXIT_VALIDATION = 2
EXIT_MALFORMED_OUTPUT = 3
EXIT_TIMEOUT = 4
EXIT_ADMISSION_REFUSED = 5

# Grace period between SIGTERM and SIGKILL when tearing down a timed-out
# runtime's process group (R4-timeout-group-kill).
KILL_GRACE_S = 2.0

# Process groups (os.killpg / start_new_session) exist on POSIX only; on
# other platforms the teardown falls back to killing the direct child.
_POSIX = hasattr(os, "killpg")


def _kill_process_group(proc, grace_s=KILL_GRACE_S):
    """Terminate a timed-out runtime child and its whole process group.

    subprocess.run(timeout=) kills only the direct child; if the runtime
    ever spawns descendants they would survive the timeout. The child is
    started in its own session (start_new_session=True, POSIX), so the
    group leader pid is the child pid: SIGTERM the group, wait a short
    grace, then SIGKILL it. On non-POSIX platforms (no process groups)
    fall back to killing the child only. Never raises: teardown must not
    mask the timeout receipt.
    """
    if not _POSIX:
        proc.kill()
    else:
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except OSError:
            # Already gone (or not killable): fall back to the direct child.
            proc.kill()
    try:
        proc.wait(timeout=grace_s)
    except subprocess.TimeoutExpired:
        if _POSIX:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except OSError:
                pass
        try:
            proc.wait(timeout=grace_s)
        except subprocess.TimeoutExpired:
            pass
    # The group is dead by now; drain and close the pipes so the wrapper
    # does not leak descriptors. Never fatal.
    try:
        proc.communicate(timeout=grace_s)
    except Exception:
        # The drain itself failed (e.g. a descendant still holds the pipe
        # write-end open, so communicate times out again): close the pipe
        # fds explicitly so they do not leak until GC (advisory follow-up,
        # lineage review-65b758aad361eec6). Closing is guarded — the
        # helper never raises.
        for stream in (proc.stdout, proc.stderr):
            if stream is not None:
                try:
                    stream.close()
                except Exception:
                    pass


def _emit_receipt(rec: dict, path) -> None:
    """Write the receipt (or print it to stderr); never fatal.

    A receipt error of any kind — missing parent dir, path is a directory,
    a non-serializable receipt, or any other exception — warns on stderr
    instead of aborting: the already-computed decision on stdout is the
    contract and must always be emitted (R4-002: the guard is not limited
    to OSError).
    """
    try:
        if path:
            receipt.write_receipt(rec, path)
            print(f"receipt: {path}", file=sys.stderr)
        else:
            print(json.dumps(rec, indent=2, ensure_ascii=False), file=sys.stderr)
    except Exception as e:
        target = f" to {path}" if path else " to stderr"
        print(f"jev-audio: warning: could not write receipt{target}: {e}",
              file=sys.stderr)


def _parse_labels(raw: str | None):
    if raw is None:
        return None
    raw = raw.strip()
    if raw.startswith("["):
        return json.loads(raw)
    return [part.strip() for part in raw.split(",") if part.strip()]


def _parse_numbers(raw: str | None):
    """Comma-separated or JSON numeric list; values must be finite numbers."""
    values = _parse_labels(raw)
    if values is None:
        return None
    out = []
    for v in values:
        try:
            f = float(v)
        except (TypeError, ValueError):
            raise schema.SchemaError(
                f"--score-values must be finite numbers (got {v!r})")
        if not math.isfinite(f):
            raise schema.SchemaError(
                f"--score-values must be finite numbers (got {v!r})")
        out.append(f)
    return out


def _resolve_cap(args):
    """The effective admission cap: --max-concurrent, else the
    JEV_AUDIO_MAX_CONCURRENT env var, else the conservative default.
    None means invalid (the caller exits 2). Delegates to the shared
    admission.resolve_cap so doctor/capabilities report the same cap."""
    return admission.resolve_cap(getattr(args, "max_concurrent", None))


def _add_profile_arg(p):
    """The --profile NAME flag (b9dee19): operator configuration
    selecting the ACTIVE runtime profile. Takes precedence over the
    JEV_AUDIO_PROFILE env var and the default profile; an unknown name
    keeps the clean exit-2 path. The wrapper never auto-selects or
    substitutes a profile from input content (ADR 0003 / S3)."""
    p.add_argument("--profile", dest="profile_name", default=None,
                   metavar="NAME",
                   help="runtime profile name (operator configuration; "
                        "takes precedence over the JEV_AUDIO_PROFILE env "
                        "var and the default profile). The wrapper never "
                        "selects or substitutes a profile automatically "
                        "(ADR 0003); an unknown name exits 2")


def cmd_decide(args) -> int:
    try:
        # 0bf877f: the wav format contract is validated against the
        # ACTIVE profile (resolved once in main); validation errors keep
        # exit 2 below.
        audio = schema.validate_wav(args.audio, args.profile)
        req = schema.validate_request(
            args.schema, args.question,
            labels=_parse_labels(args.labels),
            score_values=_parse_numbers(args.score_values))
    except schema.SchemaError as e:
        print(f"jev-audio: {e}", file=sys.stderr)
        return 2
    except json.JSONDecodeError as e:
        print(f"jev-audio: invalid JSON list: {e}", file=sys.stderr)
        return EXIT_VALIDATION
    if (args.timeout is None or not math.isfinite(args.timeout)
            or args.timeout <= 0):
        print("jev-audio: --timeout must be a finite positive number of "
              "seconds", file=sys.stderr)
        return EXIT_VALIDATION

    cap = _resolve_cap(args)
    if cap is None:
        print("jev-audio: --max-concurrent / "
              f"{admission.CAP_ENV_VAR} must be an integer >= 1",
              file=sys.stderr)
        return EXIT_VALIDATION

    # Admission BEFORE the runtime is contacted (ADR 0002 axis 5): when the
    # local concurrency cap is held, refuse with a receipt and never spawn
    # the engine. The lease TTL is derived from the run bound (1e2b322):
    # a lease is never stale while this run is alive and within --timeout.
    # The state-lock wait is bounded (LOCK_WAIT_S): a lock held elsewhere
    # beyond the bound refuses on the same exit-5 path with reason
    # "lock_timeout" — the runtime is never started either way.
    try:
        lease = admission.acquire(cap, timeout_s=args.timeout)
    except admission.AdmissionRefused as e:
        if e.reason == "lock_timeout":
            admission_field = {"refused": True, "reason": "lock_timeout"}
            message = (f"admission refused: admission state lock held "
                       f"elsewhere beyond {admission.LOCK_WAIT_S:g}s; "
                       f"runtime not started")
        else:
            admission_field = {"refused": True,
                               "reason": "concurrency_cap",
                               "cap": e.cap,
                               "active": e.active}
            message = (f"admission refused: concurrency cap {e.cap} held "
                       f"({e.active} active lease(s)); runtime not started")
        rec = _build_receipt(req, audio, args, None,
                             EXIT_ADMISSION_REFUSED, 0.0,
                             admission=admission_field,
                             profile=args.profile)
        _emit_receipt(rec, args.receipt)
        print(f"jev-audio: {message}", file=sys.stderr)
        return EXIT_ADMISSION_REFUSED

    admission_info = {"refused": False, "cap": cap,
                      "decision_id": lease["decision_id"]}
    try:
        # a73b792 (odd/tasks/jev-audit-hardening.md S1): the subprocess
        # command is built from the ACTIVE resolved profile only — the
        # profile declares how to execute its runtime (launch_contract
        # resolves the declared
        # command/model dir, inheriting the pins-declared contract when the
        # profile does not declare one, at call time). The launch path never
        # reads the pins constants directly: the wrapper executes the
        # profile, not merely describes it.
        runtime_cli, model_dir = profiles.launch_contract(args.profile)
        cmd = [runtime_cli,
               "--model", model_dir,
               "--local-files-only",
               "--mode", req["schema"],
               "--question", req["question"],
               "--audio", audio["path"],
               "--question-id", args.question_id,
               "--json"]
        if req["schema"] in ("choice", "score"):
            cmd += ["--choices", json.dumps(req["labels"])]
        if req["schema"] == "score" and req["score_values"] is not None:
            cmd += ["--score-values", json.dumps(req["score_values"])]

        t0 = time.perf_counter()
        popen_kwargs = {"stdout": subprocess.PIPE, "stderr": subprocess.PIPE,
                        "text": True}
        if _POSIX:
            # The runtime may fork descendants; put the child in its own
            # process group so a timeout can kill the whole group
            # (R4-timeout-group-kill).
            popen_kwargs["start_new_session"] = True
        proc = subprocess.Popen(cmd, **popen_kwargs)
        try:
            proc_stdout, proc_stderr = proc.communicate(timeout=args.timeout)
        except subprocess.TimeoutExpired:
            _kill_process_group(proc)
            latency_ms = (time.perf_counter() - t0) * 1000.0
            rec = _build_receipt(req, audio, args, None, EXIT_TIMEOUT,
                                 latency_ms, timed_out=True,
                                 admission=admission_info,
                                 profile=args.profile)
            _emit_receipt(rec, args.receipt)
            print(f"jev-audio: runtime timed out after {args.timeout:g}s "
                  f"(--timeout); child killed, no decision",
                  file=sys.stderr)
            return EXIT_TIMEOUT
        latency_ms = (time.perf_counter() - t0) * 1000.0

        decision = None
        exit_status = proc.returncode
        if proc.returncode == 0:
            try:
                out = json.loads(proc_stdout)
                decision = out["answers"][args.question_id]
            except (json.JSONDecodeError, KeyError, TypeError) as e:
                print(f"jev-audio: unparseable runtime output: {e}",
                      file=sys.stderr)
                exit_status = EXIT_MALFORMED_OUTPUT

        rec = _build_receipt(req, audio, args, decision, exit_status,
                             latency_ms, admission=admission_info,
                             profile=args.profile)

        if exit_status != 0:
            # Failed runs (runtime error, malformed output) still record a
            # receipt: the receipt is the per-run observability contract.
            _emit_receipt(rec, args.receipt)
            if proc_stderr.strip():
                print(proc_stderr.strip()[:2000], file=sys.stderr)
            return exit_status

        _emit_receipt(rec, args.receipt)

        print(json.dumps({"schema": req["schema"],
                          "question_id": args.question_id,
                          "answer": decision}, ensure_ascii=False))
        return 0
    finally:
        # Release in a finally path: a crash must not leak a lease beyond
        # the TTL.
        admission.release(lease)


def _build_receipt(req, audio, args, decision, exit_status, latency_ms,
                   timed_out=False, admission=None, profile=None):
    if profile is None:
        profile = profiles.resolve_profile()
    observed = {"git_sha": doctor.runtime_git_sha(profile),
                "version": profile.runtime_version,
                "tokenizers_version": doctor.tokenizers_version()}
    return receipt.build_receipt(
        schema_name=req["schema"], question=req["question"],
        labels=req["labels"], score_values=req["score_values"],
        audio_info=audio, audio_sha256=audio["sha256"], decision=decision,
        exit_status=exit_status,
        latency_ms=latency_ms, peak_rss_gib=_child_rss_gib(),
        runtime_observed=observed,
        timeout_s=args.timeout, timed_out=timed_out,
        admission=admission, profile=profile)


def cmd_doctor(args) -> int:
    doc = doctor.run_doctor(args.profile)
    print(json.dumps(doc, indent=2, ensure_ascii=False))
    return 0 if doc["status"] == "ok" else 1


def cmd_capabilities(args) -> int:
    print(json.dumps(doctor.capabilities(args.profile), indent=2,
                     ensure_ascii=False))
    return 0


def main(argv=None) -> int:
    p = argparse.ArgumentParser(
        prog="jev-audio",
        description="One-shot Jev audio-decision wrapper (choice/noul/score). "
                    "Never a server.")
    p.add_argument("--version", action="version", version=__version__)
    sub = p.add_subparsers(dest="command", required=True)

    d = sub.add_parser("decide", help="run one decision on a wav input")
    d.add_argument("--schema", required=True,
                   choices=list(schema.SCHEMAS))
    d.add_argument("--question", required=True)
    d.add_argument("--audio", required=True, help="wav mono 16 kHz Int16")
    d.add_argument("--labels", help="comma-separated or JSON array "
                                    "(choice: 2-64; score: 2-10 levels)")
    d.add_argument("--score-values", help="comma-separated or JSON array of "
                                          "numeric values, same length as "
                                          "--labels")
    d.add_argument("--question-id", default="q1")
    d.add_argument("--receipt", help="path to write the JSON receipt")
    d.add_argument("--timeout", type=float, default=None,
                   metavar="SECONDS",
                   help=f"finite positive wall-clock bound for the runtime "
                        f"child (default {DEFAULT_TIMEOUT_S:g}, from the "
                        f"active profile); on timeout "
                        f"the child's whole process group is killed and the "
                        f"wrapper exits 4 with a receipt recording the "
                        f"timeout. The admission lease for this run is "
                        f"bounded by this timeout plus a grace period (it "
                        f"is never reclaimed while this run is alive and "
                        f"within its bound)")
    d.add_argument("--max-concurrent", type=int, default=None,
                   metavar="N",
                   help=f"local admission cap: at most N concurrent decide "
                        f"runs (default "
                        f"{admission.DEFAULT_MAX_CONCURRENT}; env "
                        f"{admission.CAP_ENV_VAR}). When the cap is held, "
                        f"decide refuses BEFORE contacting the runtime, "
                        f"exits 5, and writes a receipt whose admission "
                        f"field records the refusal. A state lock held "
                        f"elsewhere beyond the bounded wait "
                        f"({admission.LOCK_WAIT_S:g}s) refuses the same "
                        f"way (reason lock_timeout)")
    _add_profile_arg(d)
    d.set_defaults(func=cmd_decide)

    doc = sub.add_parser("doctor", help="read-only pin/install verification")
    _add_profile_arg(doc)
    doc.set_defaults(func=cmd_doctor)

    cap = sub.add_parser("capabilities",
                         help="read-only decision-surface description")
    _add_profile_arg(cap)
    cap.set_defaults(func=cmd_capabilities)

    args = p.parse_args(argv)
    # 1826578 + b9dee19: resolve the ACTIVE runtime profile once per
    # run (explicit --profile name -> registry; else JEV_AUDIO_PROFILE env;
    # else the default profile). An unknown name is a clean exit-2
    # validation error, never a traceback. The profile is attached to args
    # and passed explicitly to the command handlers.
    try:
        args.profile = profiles.resolve_profile(
            getattr(args, "profile_name", None))
    except profiles.ProfileError as e:
        print(f"jev-audio: {e}", file=sys.stderr)
        return EXIT_VALIDATION
    if getattr(args, "timeout", None) is None:
        # The wall-clock bound defaults to the active profile's bound.
        args.timeout = args.profile.default_timeout_s
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())