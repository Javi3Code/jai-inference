"""Aggregate repeated benchmark runs into a median and a spread per metric.

One run of this harness is a point estimate, and the harness is not bit-for-bit
reproducible: the ranking depends on a remote rerank call, and the earlier
feature documented recall@1 moving 0.640 / 0.653 / 0.627 across three identical
runs (L23 of that feature's log). A claim therefore needs a distribution, and a
distribution is computed from the per-run aggregates the benchmark already
wrote -- this module adds no measurement of its own.

It is also a guard: runs whose arms embedded under different cache identities are
not three samples of one thing, so they are refused instead of averaged -- and a
run that recorded ``429`` throttle responses is refused too, unless ``--force``
says otherwise, because a throttled run's rows are degraded rather than measured.

Usage:
    python3 bench/aggregate_runs.py run-1/ab-summary.json run-2/ab-summary.json \
        run-3/ab-summary.json
    python3 bench/aggregate_runs.py --json run-*/summary.json
    python3 bench/aggregate_runs.py --force run-*/ab-summary.json   # include throttled runs
"""

from __future__ import annotations

import argparse
import json
import statistics
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence

# The metrics a repeated-run claim needs: the quality rows the summary table
# publishes, plus the three latency statistics the A/B table adds. Names must
# match ``run_benchmark``'s output, so this list is data, not a second schema.
METRIC_KEYS = (
    "recall@1",
    "recall@5",
    "recall@10",
    "mrr@10",
    "ndcg@5",
    "ndcg@10",
    "latency_mean_ms",
    "latency_p50_ms",
    "latency_p95_ms",
)

# Present in the A/B table only. Two runs whose arm embedded with a different
# endpoint or model are different experiments, not two samples.
IDENTITY_KEYS = ("embed_base_url", "embed_model", "cache_identity")


def throttle_total(report: Dict[str, Any]) -> int:
    """How many 429 responses that run recorded, 0 when it recorded none.

    A run written before this guard existed has no ``throttling`` block, and a
    missing block is read as "no throttle recorded" rather than crashing: those
    artifacts predate the counter and cannot be retroactively blamed.
    """
    block = report.get("throttling") or {}
    total = block.get("total")
    if isinstance(total, (int, float)):
        return int(total)
    arms = block.get("arms") or {}
    return sum(
        sum(counts.values()) if isinstance(counts, dict) else int(counts)
        for counts in arms.values()
    )


def throttled_runs(reports: Sequence[Dict[str, Any]]) -> List[tuple]:
    """``(run number, 429 count)`` for every run that saw a throttle."""
    return [
        (index, total)
        for index, total in ((i, throttle_total(report)) for i, report in enumerate(reports, start=1))
        if total
    ]


def arm_blocks(report: Dict[str, Any]) -> Dict[str, Dict[str, Any]]:
    """The per-arm aggregates of one run, preferring the A/B view.

    An A/B report carries the same numbers twice: ``arms`` is the standard
    ablation table, ``ab_comparison.arms`` is the same aggregates plus the
    latency mean and the endpoint identity. Reading the A/B view when it exists
    keeps each run's numbers attributable to the arm that produced them.
    """
    ab = (report.get("ab_comparison") or {}).get("arms")
    if ab:
        return ab
    return report.get("arms") or {}


def aggregate(
    reports: Sequence[Dict[str, Any]],
    metrics: Sequence[str] = METRIC_KEYS,
    *,
    force: bool = False,
) -> Dict[str, Any]:
    """Median, min, max and the raw values per arm and metric.

    Only arms present in *every* run are reported, and a metric missing from any
    run is dropped from that arm: a spread computed over different query sets or
    different arms is not a spread. Values are kept so a reader can check the
    median instead of trusting it.

    A run that saw ``429`` is refused unless *force* is set. Throttling degrades
    rows in a way that looks exactly like a worse method, so folding one into a
    distribution publishes a non-measurement as evidence; forcing it is allowed
    but the runs and their counts are carried in the result.
    """
    if not reports:
        return {"runs": 0, "arms": {}}

    throttled = throttled_runs(reports)
    if throttled and not force:
        detail = ", ".join(f"run {index} saw {total}" for index, total in throttled)
        raise ValueError(
            f"429 responses recorded ({detail}); a throttled run is not a measurement "
            "because its rows are degraded, not measured. Re-run those runs at a lower "
            "--rpm, or pass --force to fold them in anyway"
        )

    blocks = [arm_blocks(report) for report in reports]
    for arm in sorted(set().union(*(set(block) for block in blocks))):
        identities = {
            tuple(block[arm][key] for key in IDENTITY_KEYS)
            for block in blocks
            if arm in block and all(block[arm].get(key) is not None for key in IDENTITY_KEYS)
        }
        if len(identities) > 1:
            raise ValueError(
                f"arm {arm!r} used different embeddings across runs "
                f"({sorted(identities)!r}); those runs are not one distribution"
            )

    common_arms = set(blocks[0])
    for block in blocks[1:]:
        common_arms &= set(block)

    out: Dict[str, Any] = {"runs": len(reports), "arms": {}}
    if throttled:
        out["throttled"] = throttled
    for arm in sorted(common_arms):
        entry: Dict[str, Any] = {}
        for metric in metrics:
            if not all(metric in block[arm] for block in blocks):
                continue
            values = [float(block[arm][metric]) for block in blocks]
            entry[metric] = {
                "values": values,
                "median": statistics.median(values),
                "min": min(values),
                "max": max(values),
                "spread": max(values) - min(values),
            }
        if entry:
            out["arms"][arm] = entry
    return out


def _cell(metric: str, stats: Dict[str, Any]) -> str:
    if metric.endswith("_ms"):
        return f"{stats['median']:.1f} ({stats['min']:.1f}–{stats['max']:.1f}) ms"
    return f"{stats['median']:.3f} ({stats['min']:.3f}–{stats['max']:.3f})"


def render_markdown(agg: Dict[str, Any]) -> List[str]:
    """Median with the observed min-max range, one column per arm."""
    arms = list(agg.get("arms") or {})
    out = [f"Repeated runs: **{agg.get('runs', 0)} runs**", ""]
    if agg.get("throttled"):
        detail = ", ".join(f"run {index} saw {total}" for index, total in agg["throttled"])
        out.append(
            f"> **Warning:** 429 responses recorded ({detail}) and forced in. Those runs are "
            "degraded, so this distribution is not evidence."
        )
        out.append("")
    if not arms:
        out.append("No arm appears in every run, so there is nothing to aggregate.")
        return out
    out.append("Each cell is median (min–max) across the runs, same queries and same corpus.")
    out.append("")
    out.append("| Metric | " + " | ".join(f"`{arm}`" for arm in arms) + " |")
    out.append("| :--- | " + " | ".join("---:" for _ in arms) + " |")
    metrics = [m for m in METRIC_KEYS if any(m in agg["arms"][arm] for arm in arms)]
    for metric in metrics:
        cells = [
            _cell(metric, agg["arms"][arm][metric]) if metric in agg["arms"][arm] else "n/a"
            for arm in arms
        ]
        out.append(f"| {metric} | " + " | ".join(cells) + " |")
    out.append("")
    return out


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reports", nargs="+", help="per-run summary JSON files")
    parser.add_argument("--json", action="store_true", help="emit the aggregate as JSON")
    parser.add_argument(
        "--force",
        action="store_true",
        help="include runs that recorded 429 responses, which are degraded, not measured",
    )
    args = parser.parse_args(argv)

    reports = []
    for path in args.reports:
        try:
            reports.append(json.loads(Path(path).read_text(encoding="utf-8")))
        except (OSError, json.JSONDecodeError) as exc:
            print(f"error: cannot read {path}: {exc}")
            return 2

    try:
        agg = aggregate(reports, force=args.force)
    except ValueError as exc:
        print(f"error: {exc}")
        return 2

    if agg.get("throttled"):
        detail = ", ".join(f"run {index} saw {total}" for index, total in agg["throttled"])
        print(f"warning: including throttled runs ({detail}); this distribution is not evidence")

    if args.json:
        print(json.dumps(agg, indent=2, ensure_ascii=False))
    else:
        print("\n".join(render_markdown(agg)))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
