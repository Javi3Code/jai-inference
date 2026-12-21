"""jev-audio CLI: one-shot decide + read-only doctor/capabilities.

decide validates the input (wav mono 16 kHz) and the schema locally, then
spawns the pinned runtime CLI once (--local-files-only, --json), parses the
typed decision, measures wall latency and child peak RSS, and records a JSON
receipt. Exit status propagates from the runtime; validation failures exit 2
without loading the model.
"""
import argparse
import json
import resource
import subprocess
import sys
import time

from . import __version__, doctor, pins, receipt, schema


def _child_rss_gib() -> float:
    return resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / (1 << 30)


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
            out.append(float(v))
        except (TypeError, ValueError):
            raise schema.SchemaError(
                f"--score-values must be finite numbers (got {v!r})")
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
        return 2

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
    proc = subprocess.run(cmd, capture_output=True, text=True)
    latency_ms = (time.perf_counter() - t0) * 1000.0
    peak_rss_gib = _child_rss_gib()

    decision = None
    if proc.returncode == 0:
        try:
            out = json.loads(proc.stdout)
            decision = out["answers"][args.question_id]
        except (json.JSONDecodeError, KeyError, TypeError) as e:
            print(f"jev-audio: unparseable runtime output: {e}",
                  file=sys.stderr)
            return 3

    observed = {"git_sha": doctor._runtime_git_sha(),
                "version": pins.RUNTIME_VERSION,
                "tokenizers_version": doctor._tokenizers_version()}
    rec = receipt.build_receipt(
        schema_name=req["schema"], question=req["question"],
        labels=req["labels"], score_values=req["score_values"],
        audio_info=audio, audio_sha256=audio["sha256"], decision=decision,
        exit_status=proc.returncode,
        latency_ms=latency_ms, peak_rss_gib=peak_rss_gib,
        runtime_observed=observed)

    if proc.returncode != 0:
        if args.receipt:
            receipt.write_receipt(rec, args.receipt)
            print(f"receipt: {args.receipt}", file=sys.stderr)
        else:
            print(json.dumps(rec, indent=2, ensure_ascii=False),
                  file=sys.stderr)
        if proc.stderr.strip():
            print(proc.stderr.strip()[:2000], file=sys.stderr)
        return proc.returncode

    if args.receipt:
        receipt.write_receipt(rec, args.receipt)
        print(f"receipt: {args.receipt}", file=sys.stderr)
    else:
        print(json.dumps(rec, indent=2, ensure_ascii=False), file=sys.stderr)

    print(json.dumps({"schema": req["schema"],
                      "question_id": args.question_id,
                      "answer": decision}, ensure_ascii=False))
    return 0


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
                                    "(choice: 2-64; score: <=10 levels)")
    d.add_argument("--score-values", help="comma-separated or JSON array of "
                                          "numeric values, same length as "
                                          "--labels")
    d.add_argument("--question-id", default="q1")
    d.add_argument("--receipt", help="path to write the JSON receipt")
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