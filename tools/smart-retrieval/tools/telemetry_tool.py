#!/usr/bin/env python3
"""
telemetry_tool.py — inspect and maintain smart-retrieval runtime telemetry.

Commands:
  report   Aggregate stats over the live log (default): does it work, how well,
           at what latency. Real events only by default; --include-test adds
           test-tagged (harness) calls. Always shows the real/test split.
  queries  Top groups by call count / empty results across every tool (miss
           mining). Real events only by default; --test shows only
           test-tagged calls.
  paths    Show every telemetry file this install has left behind: live log,
           rotations, compact archives — with sizes.
  compact  Archive the live log into a dated compact file, truncate the live
           log, purge archives older than --keep-days (default 30).
  prune    Drop matching events from the live log in place (OR filters:
           --test / --query / --obs-id / --before). Preview without --yes;
           malformed lines are preserved, never dropped.
  purge    Delete every telemetry file found by `paths`. --yes required.

The log location resolves from (in order): --log, $NAN_TELEMETRY_PATH,
the Pi settings file (~/.pi/agent/smart-retrieval.json), else the default
~/.engram/smart-retrieval/events.jsonl.

Usage:
  python3 tools/telemetry_tool.py report
  python3 tools/telemetry_tool.py queries --top 20
  python3 tools/telemetry_tool.py compact --keep-days 30
  python3 tools/telemetry_tool.py purge --yes
"""

import argparse
import glob
import json
import os
import sys

sys.path.insert(0, os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "src")))

import telemetry  # noqa: E402

DEFAULT_LOG = "~/.engram/smart-retrieval/events.jsonl"
SETTINGS_CANDIDATES = [
    "~/.pi/agent/smart-retrieval.json",
    os.environ.get("SMART_RETRIEVAL_SETTINGS", ""),
]


def resolve_log(args_log):
    if args_log:
        return os.path.abspath(os.path.expanduser(args_log))
    env = os.environ.get("NAN_TELEMETRY_PATH")
    if env:
        return os.path.abspath(os.path.expanduser(env))
    for candidate in SETTINGS_CANDIDATES:
        if not candidate:
            continue
        path = os.path.expanduser(candidate)
        if os.path.exists(path):
            try:
                with open(path) as f:
                    settings = json.load(f)
                value = settings.get("telemetryPath")
                if value:
                    return os.path.abspath(os.path.expanduser(value))
            except (OSError, json.JSONDecodeError):
                pass
    return os.path.abspath(os.path.expanduser(DEFAULT_LOG))


def _files_for(log_path):
    """Every telemetry artifact derived from this log path: live, rotations, archives."""
    files = []
    if os.path.exists(log_path):
        files.append(log_path)
    directory = os.path.dirname(log_path)
    if os.path.isdir(directory):
        for name in os.listdir(directory):
            full = os.path.join(directory, name)
            base = os.path.basename(log_path)
            stem = base[:-len(".jsonl")] if base.endswith(".jsonl") else base
            if name != base and (name.startswith(base + ".") or
                                 name.startswith(stem + ".compact.")):
                files.append(full)
    return sorted(set(files))


def _size_str(n):
    for unit in ("B", "KB", "MB", "GB"):
        if n < 1024 or unit == "GB":
            return f"{n:.1f} {unit}" if unit != "B" else f"{n} B"
        n /= 1024
    return f"{n} GB"


def cmd_paths(args):
    log = resolve_log(args.log)
    files = _files_for(log)
    if not files:
        print(f"no telemetry files at {log}")
        return 0
    total = 0
    for f in files:
        size = os.path.getsize(f)
        total += size
        print(f"{_size_str(size):>10}  {f}")
    print(f"{'-' * 12}  total {_size_str(total)} in {len(files)} file(s)")
    return 0


def cmd_report(args):
    log = resolve_log(args.log)
    stats = telemetry.report_stats(log, include_test=args.include_test)
    if not stats.get("total_calls"):
        print(f"no real events logged at {log} "
              f"(0 real, {stats.get('test_calls', 0)} test; "
              "telemetry off, or nothing run yet)")
        return 0
    print(f"live log : {log}")
    print(f"calls    : {stats['real_calls']} real, {stats['test_calls']} test "
          f"({stats['total_calls']} shown over {stats.get('days', 0)} day(s))")
    print(f"by tool  : {json.dumps(stats.get('by_tool', {}))}")
    print(f"degraded : {stats['degraded_rate'] * 100:.1f}% (fell back to keyword)")
    print(f"empty    : {stats['empty_rate'] * 100:.1f}% (zero results returned)")
    print(f"latency  : avg {stats['avg_latency_ms']} ms, p95 {stats['p95_latency_ms']} ms", end="")
    if args.include_test:
        print(" (incl. test)", end="")
    print()
    if stats.get("avg_top_score") is not None:
        print(f"top score: avg {stats['avg_top_score']}")
    for tool, t in sorted((stats.get("per_tool") or {}).items(),
                          key=lambda kv: (-kv[1]["calls"], kv[0])):
        calls = t["calls"] or 1
        print(f"  {tool}: {t['calls']} calls, {t['empty_rate'] * 100:.1f}% empty, "
              f"{t['degraded'] / calls * 100:.1f}% degraded, "
              f"p95 {t['p95_latency_ms']} ms")
    return 0


def cmd_queries(args):
    log = resolve_log(args.log)
    summary = telemetry.compact_jsonl(log, include_test=False,
                                      test_only=args.test)
    # Every tool is shown: dropping find_related hid the calls that were empty.
    groups = list(summary["groups"].values())
    if not groups:
        which = "test" if args.test else "real"
        print(f"no {which} events at {log}")
        return 0
    header = (f"{'tool':<12} {'calls':>5} {'empty':>5} {'degr':>4} {'avg_ms':>7}  group")
    print(header + "   [test-tagged events only]" if args.test else header)
    def sort_key(g):
        if args.sort == "empty":
            return (g["empty"], g["calls"])
        if args.sort == "latency":
            return (g["avg_latency_ms"], g["calls"])
        return (g["calls"],)
    for g in sorted(groups, key=sort_key, reverse=True)[: args.top]:
        group = (g["group"][:60] + "…") if len(g["group"]) > 61 else g["group"]
        print(f"{g['tool']:<12} {g['calls']:>5} {g['empty']:>5} {g['degraded']:>4} "
              f"{g['avg_latency_ms']:>7.0f}  {group}")
    return 0


def cmd_compact(args):
    log = resolve_log(args.log)
    if not os.path.exists(log):
        print(f"no live log at {log}")
        return 0
    archive = telemetry.write_compact_archive(log, keep_days=args.keep_days)
    print(f"archived : {archive}")
    print(f"live log truncated; archives older than {args.keep_days} day(s) purged")
    return cmd_paths(args)


def cmd_prune(args):
    log = resolve_log(args.log)
    filters = ["--test", f"--query {args.query}" if args.query else None,
               f"--obs-id {args.obs_id}" if args.obs_id is not None else None,
               f"--before {args.before}" if args.before else None]
    active = [f for f in filters if f]
    if not active:
        print("prune: no filter given (combinable, OR semantics): "
              "--test, --query SUBSTR, --obs-id ID, --before YYYY-MM-DD")
        return 1
    try:
        result = telemetry.prune_events(
            log, test=args.test, query_substring=args.query,
            obs_id=args.obs_id, before=args.before, dry_run=not args.yes)
    except FileNotFoundError:
        print(f"no live log at {log}")
        return 0
    ts_obs = int(bool(args.obs_id is not None))
    for name, f in (("test", args.test), ("query", args.query is not None),
                    ("obs_id", args.obs_id is not None), ("before", args.before is not None)):
        if f:
            print(f"would drop {result['per_filter'][name]:>4} event(s) by {name}")
    print(f"events    : {result['events']}, would drop {result['dropped']}, "
          f"keep {result['kept']}")
    print(f"file size : {_size_str(result['size_before'])} -> "
          f"{_size_str(result['size_after'])}")
    print("malformed (invalid JSON) lines are preserved, never dropped")
    if not args.yes:
        print("re-run with --yes to apply")
        return 1
    print(f"pruned at {log}")
    return 0


def cmd_purge(args):
    log = resolve_log(args.log)
    files = _files_for(log)
    if not files:
        print(f"no telemetry files at {log}")
        return 0
    if not args.yes:
        print("would delete:")
        for f in files:
            print(f"  {_size_str(os.path.getsize(f)):>10}  {f}")
        print("re-run with --yes to delete")
        return 1
    for f in files:
        os.remove(f)
        print(f"deleted  {f}")
    return 0


def main():
    parser = argparse.ArgumentParser(
        description="Inspect and maintain smart-retrieval runtime telemetry.")
    parser.add_argument("--log", help="Path to the live events.jsonl "
                        "(default: $NAN_TELEMETRY_PATH, settings, or "
                        "~/.engram/smart-retrieval/events.jsonl)")
    sub = parser.add_subparsers(dest="command")

    p_report = sub.add_parser("report", help="Aggregate stats over the live log "
                              "(real events only by default)")
    p_report.add_argument("--include-test", action="store_true",
                          help="Include test-tagged (NAN_TELEMETRY_MODE=test) events")
    p_queries = sub.add_parser("queries", help="Per-query aggregation (miss mining; "
                               "real events only by default)")
    p_queries.add_argument("--top", type=int, default=20)
    p_queries.add_argument("--sort", choices=["calls", "empty", "latency"], default="calls")
    p_queries.add_argument("--test", action="store_true",
                           help="Show only test-tagged events")
    sub.add_parser("paths", help="List every telemetry file with sizes")
    p_compact = sub.add_parser("compact", help="Archive + truncate + purge old archives")
    p_compact.add_argument("--keep-days", type=int, default=30)
    p_prune = sub.add_parser("prune", help="Drop matching events from the live log "
                             "(--test / --query / --obs-id / --before, OR semantics)")
    p_prune.add_argument("--test", action="store_true",
                         help="Drop test-tagged events (NAN_TELEMETRY_MODE=test)")
    p_prune.add_argument("--query", help="Drop events whose query contains "
                         "SUBSTR (case-insensitive)")
    p_prune.add_argument("--obs-id", type=int,
                         help="Drop find_related events for this observation id")
    p_prune.add_argument("--before",
                         help="Drop events with ts strictly before this date (YYYY-MM-DD)")
    p_prune.add_argument("--yes", action="store_true", help="Actually rewrite the log")
    p_purge = sub.add_parser("purge", help="Delete every telemetry file")
    p_purge.add_argument("--yes", action="store_true", help="Actually delete")

    args = parser.parse_args()
    handlers = {"report": cmd_report, "queries": cmd_queries, "paths": cmd_paths,
                "compact": cmd_compact, "prune": cmd_prune, "purge": cmd_purge}
    command = args.command or "report"
    sys.exit(handlers[command](args))


if __name__ == "__main__":
    main()
