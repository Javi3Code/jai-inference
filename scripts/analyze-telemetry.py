#!/usr/bin/env python3
"""Reproducible analyzer for the installation's own telemetry logs.

Reads the two durable logs the running stack already writes and prints the
observed-behavior statistics recorded in docs/benchmarks.md ("Observed real
behavior (installation telemetry)"):

  - omlx request log (usage/v1 records) -- default: ~/omlx-requests.jsonl
  - nan per-request usage log           -- default: ~/Library/Logs/nan-proxy-usage.jsonl

Usage:
  python3 scripts/analyze-telemetry.py [OMLX_LOG] [NAN_LOG]

Python 3 standard library only; no network access. Unparseable lines are
skipped silently but counted and reported in each log's header. Percentiles
are nearest-rank over the sorted values.
"""

import argparse
import json
import math
import sys
from collections import Counter
from pathlib import Path

OMLX_DEFAULT = Path.home() / "omlx-requests.jsonl"
NAN_DEFAULT = Path.home() / "Library" / "Logs" / "nan-proxy-usage.jsonl"


def nearest_rank_percentile(sorted_values, p):
    """Nearest-rank percentile: value at rank ceil(p/100 * n), 1-indexed."""
    if not sorted_values:
        return None
    rank = max(1, math.ceil(p / 100.0 * len(sorted_values)))
    return sorted_values[rank - 1]


def read_jsonl(path):
    """Parse a JSONL file into (rows, skipped). Unparseable lines are counted, not raised."""
    rows = []
    skipped = 0
    with open(path, "r", encoding="utf-8", errors="replace") as fh:
        for line in fh:
            line = line.strip()
            if not line:
                continue
            try:
                rows.append(json.loads(line))
            except ValueError:
                skipped += 1
    return rows, skipped


def print_header(title, path, rows, skipped):
    first_ts = rows[0].get("ts", "-") if rows else "-"
    last_ts = rows[-1].get("ts", "-") if rows else "-"
    print(f"== {title}")
    print(f"   path: {path}")
    print(f"   rows: {len(rows):,}   first_ts: {first_ts}   last_ts: {last_ts}"
          f"   unparseable_skipped: {skipped}")


def numbers(rows, key):
    """Numeric values of `key` across rows (bools excluded), in row order."""
    out = []
    for r in rows:
        v = r.get(key)
        if isinstance(v, (int, float)) and not isinstance(v, bool):
            out.append(v)
    return out


def status_distribution(rows):
    counts = Counter(
        "null" if r.get("status") is None else str(r.get("status")) for r in rows
    )
    total = len(rows)
    return ", ".join(
        f"{key}={count:,} ({count / total * 100:.2f}%)"
        for key, count in counts.most_common()
    )


def analyze_omlx(path):
    rows, skipped = read_jsonl(path)
    print_header("omlx request log (usage/v1)", path, rows, skipped)
    if not rows:
        print("   no rows")
        return

    print(f"   status: {status_distribution(rows)}")

    waits = sorted(numbers(rows, "wait_time_ms"))
    if waits:
        p50 = nearest_rank_percentile(waits, 50)
        p90 = nearest_rank_percentile(waits, 90)
        p99 = nearest_rank_percentile(waits, 99)
        print(f"   wait_time_ms: n={len(waits):,}  p50={p50:,}  p90={p90:,}"
              f"  p99={p99:,}  max={waits[-1]:,}")
    else:
        print("   wait_time_ms: no values")

    usage_seen = sum(1 for r in rows if r.get("usage_seen") is True)
    print(f"   usage_seen: {usage_seen:,}/{len(rows):,} ({usage_seen / len(rows) * 100:.1f}%)")

    prompt = sum(numbers(rows, "prompt_tokens"))
    completion = sum(numbers(rows, "completion_tokens"))
    cached = sum(numbers(rows, "cached_tokens"))
    share = f"{cached / prompt * 100:.1f}%" if prompt else "n/a"
    print(f"   tokens: prompt={prompt:,.0f}  completion={completion:,.0f}"
          f"  cached={cached:,.0f}  (cached/prompt={share})")


def analyze_nan(path):
    rows, skipped = read_jsonl(path)
    print_header("nan usage log", path, rows, skipped)
    if not rows:
        print("   no rows")
        return

    print(f"   status: {status_distribution(rows)}")

    queue_waits = sorted(numbers(rows, "queue_wait_ms"))
    if queue_waits:
        p50 = nearest_rank_percentile(queue_waits, 50)
        p90 = nearest_rank_percentile(queue_waits, 90)
        p99 = nearest_rank_percentile(queue_waits, 99)
        share = len(queue_waits) / len(rows) * 100
        print(f"   queue_wait_ms: n={len(queue_waits):,} ({share:.1f}% of rows waited;"
              f" only rows that actually waited carry it)"
              f"  p50={p50:,}  p90={p90:,}  p99={p99:,}  max={queue_waits[-1]:,}")
    else:
        print("   queue_wait_ms: no values (no row waited)")

    durations = sorted(numbers(rows, "duration_ms"))
    if durations:
        p50 = nearest_rank_percentile(durations, 50)
        p90 = nearest_rank_percentile(durations, 90)
        p99 = nearest_rank_percentile(durations, 99)
        print(f"   duration_ms: n={len(durations):,}  p50={p50:,}  p90={p90:,}"
              f"  p99={p99:,}  max={durations[-1]:,}")
    else:
        print("   duration_ms: no values")

    upstream_errors = sum(1 for r in rows if r.get("upstream_error"))
    rejected = sum(1 for r in rows if r.get("rejected"))
    print(f"   upstream_error: {upstream_errors:,} ({upstream_errors / len(rows) * 100:.2f}%)"
          f"   rejected: {rejected:,} ({rejected / len(rows) * 100:.2f}%)")

    models = Counter(r["model"] for r in rows if r.get("model"))
    top = ", ".join(f"{name}={count:,}" for name, count in models.most_common(5))
    print(f"   top models: {top}")


def main(argv=None):
    parser = argparse.ArgumentParser(
        description="Print observed-behavior statistics from the installation's "
                    "omlx request log and nan usage log."
    )
    parser.add_argument(
        "omlx_log", nargs="?", default=str(OMLX_DEFAULT),
        help=f"omlx request log path (default: {OMLX_DEFAULT})",
    )
    parser.add_argument(
        "nan_log", nargs="?", default=str(NAN_DEFAULT),
        help=f"nan usage log path (default: {NAN_DEFAULT})",
    )
    args = parser.parse_args(argv)

    for path in (args.omlx_log, args.nan_log):
        if not Path(path).is_file():
            print(f"error: log not found: {path}", file=sys.stderr)
            return 1

    analyze_omlx(args.omlx_log)
    print()
    analyze_nan(args.nan_log)
    return 0


if __name__ == "__main__":
    sys.exit(main())