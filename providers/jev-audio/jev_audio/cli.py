"""jev-audio CLI: one-shot decide + read-only doctor/capabilities.

decide validates the input (wav mono 16 kHz) and the schema locally, then
spawns the pinned runtime CLI once (--local-files-only, --json) under a wall
timeout (--timeout, default 120 s), parses the typed decision, measures wall
latency and child peak RSS, and records a JSON receipt. Exit status propagates
from the runtime; validation failures exit 2 without loading the model;
exit 3 marks runtime output that is not a parseable decision; exit 4 marks a
runtime timeout (child killed, receipt records it). The receipt write is
non-fatal: a receipt-path error warns on stderr and stdout still carries the
decision JSON.
"""
import argparse
import json
import math
import resource
import subprocess
import sys
import time

from . import __version__, doctor, pins, receipt, schema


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
DEFAULT_TIMEOUT_S = 120.0

# Exit statuses owned by the wrapper itself (runtime statuses propagate).
EXIT_VALIDATION = 2
EXIT_MALFORMED_OUTPUT = 3
EXIT_TIMEOUT = 4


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


def cmd_decide(args) -> int:
    try:
        audio = schema.validate_wav(args.audio)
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

    cmd = [str(pins.RUNTIME_CLI),
           "--model", str(pins.MODEL_DIR),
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
    try:
        proc = subprocess.run(cmd, capture_output=True, text=True,
                              timeout=args.timeout)
    except subprocess.TimeoutExpired:
        latency_ms = (time.perf_counter() - t0) * 1000.0
        rec = _build_receipt(req, audio, args, None, EXIT_TIMEOUT,
                             latency_ms, timed_out=True)
        _emit_receipt(rec, args.receipt)
        print(f"jev-audio: runtime timed out after {args.timeout:g}s "
              f"(--timeout); child killed, no decision", file=sys.stderr)
        return EXIT_TIMEOUT
    latency_ms = (time.perf_counter() - t0) * 1000.0

    decision = None
    exit_status = proc.returncode
    if proc.returncode == 0:
        try:
            out = json.loads(proc.stdout)
            decision = out["answers"][args.question_id]
        except (json.JSONDecodeError, KeyError, TypeError) as e:
            print(f"jev-audio: unparseable runtime output: {e}",
                  file=sys.stderr)
            exit_status = EXIT_MALFORMED_OUTPUT

    rec = _build_receipt(req, audio, args, decision, exit_status, latency_ms)

    if exit_status != 0:
        # Failed runs (runtime error, malformed output) still record a
        # receipt: the receipt is the per-run observability contract.
        _emit_receipt(rec, args.receipt)
        if proc.stderr.strip():
            print(proc.stderr.strip()[:2000], file=sys.stderr)
        return exit_status

    _emit_receipt(rec, args.receipt)

    print(json.dumps({"schema": req["schema"],
                      "question_id": args.question_id,
                      "answer": decision}, ensure_ascii=False))
    return 0


def _build_receipt(req, audio, args, decision, exit_status, latency_ms,
                   timed_out=False):
    observed = {"git_sha": doctor.runtime_git_sha(),
                "version": pins.RUNTIME_VERSION,
                "tokenizers_version": doctor.tokenizers_version()}
    return receipt.build_receipt(
        schema_name=req["schema"], question=req["question"],
        labels=req["labels"], score_values=req["score_values"],
        audio_info=audio, audio_sha256=audio["sha256"], decision=decision,
        exit_status=exit_status,
        latency_ms=latency_ms, peak_rss_gib=_child_rss_gib(),
        runtime_observed=observed,
        timeout_s=args.timeout, timed_out=timed_out)


def cmd_doctor(_args) -> int:
    doc = doctor.run_doctor()
    print(json.dumps(doc, indent=2, ensure_ascii=False))
    return 0 if doc["status"] == "ok" else 1


def cmd_capabilities(_args) -> int:
    print(json.dumps(doctor.capabilities(), indent=2, ensure_ascii=False))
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
    d.add_argument("--timeout", type=float, default=DEFAULT_TIMEOUT_S,
                   metavar="SECONDS",
                   help=f"finite positive wall-clock bound for the runtime "
                        f"child (default {DEFAULT_TIMEOUT_S:g}); on timeout "
                        f"the child is killed and the wrapper exits 4 with "
                        f"a receipt recording the timeout")
    d.set_defaults(func=cmd_decide)

    doc = sub.add_parser("doctor", help="read-only pin/install verification")
    doc.set_defaults(func=cmd_doctor)

    cap = sub.add_parser("capabilities",
                         help="read-only decision-surface description")
    cap.set_defaults(func=cmd_capabilities)

    args = p.parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())