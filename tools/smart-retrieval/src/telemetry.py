"""
Runtime telemetry for smart-retrieval — opt-in, append-only JSONL events.

Design contract:
- Opt-in. No log path => NullTelemetry; callers never branch and nothing is written.
- Never raise. A telemetry failure must never break retrieval; every write is
  best-effort and swallowed.
- Self-rotating. When the live file passes ``max_bytes`` it is rotated to a
  dated sibling so the log can never grow unbounded.
- Query text is stored truncated to 200 chars: enough to audit misses and
  mine real queries, small enough to keep files compact.
"""

import json
import os
import time
from collections import defaultdict
from datetime import datetime, timedelta, timezone
from typing import Any, Dict, List, Optional, Tuple

__all__ = ["Telemetry", "NullTelemetry", "get_telemetry", "is_test_mode",
           "event_fields", "report_stats", "compact_jsonl", "prune_events",
           "write_compact_archive"]

QUERY_MAX_LEN = 200
DEFAULT_MAX_BYTES = 1 * 1024 * 1024  # 1 MiB live log before rotation
TEST_MODE_ENV = "NAN_TELEMETRY_MODE"


def _utcnow_iso() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def is_test_mode(env: Optional[Dict[str, str]] = None) -> bool:
    """True when events should be tagged ``test``.

    ``NAN_TELEMETRY_MODE=test`` (case-insensitive) marks harness/test runs so
    they can be pruned from the log later. Anything else, including unset,
    is a real call. Read at call time, never at import time, because the
    value is a per-process property (the MCP resolves env per call).
    """
    if env is None:
        env = os.environ
    return str(env.get(TEST_MODE_ENV, "")).strip().lower() == "test"


class NullTelemetry:
    """The disabled state. Every method is a no-op; ``enabled`` is False."""

    enabled = False

    def log_event(self, event: Dict[str, Any]) -> None:
        pass


class Telemetry(NullTelemetry):
    """Append-only JSONL event log with size-based rotation.

    Events are one JSON object per line. ``ts`` (UTC ISO) is stamped on every
    event if absent.
    """

    enabled = True

    def __init__(self, log_path: Optional[Any] = None, max_bytes: int = DEFAULT_MAX_BYTES):
        path = _expand(log_path)
        if not path:
            # Re-declare as the null object so isinstance checks are honest.
            self.__class__ = NullTelemetry  # type: ignore[misc]
            self.enabled = False
            return
        self.path = path
        self.max_bytes = max_bytes

    def log_event(self, event: Dict[str, Any]) -> None:
        try:
            record = dict(event)
            record.setdefault("ts", _utcnow_iso())
            record.setdefault("test", is_test_mode())
            line = json.dumps(record, ensure_ascii=False)
            directory = os.path.dirname(self.path)
            if directory:
                os.makedirs(directory, exist_ok=True)
            self._maybe_rotate()
            with open(self.path, "a", encoding="utf-8") as f:
                f.write(line + "\n")
        except Exception:
            # Never raise: telemetry is best-effort by contract.
            pass

    def _maybe_rotate(self) -> None:
        try:
            if not os.path.exists(self.path):
                return
            if os.path.getsize(self.path) < self.max_bytes:
                return
            stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
            rotated = f"{self.path}.{stamp}.jsonl"
            os.replace(self.path, rotated)
        except Exception:
            pass


def _expand(path: Optional[Any]) -> Optional[str]:
    """Normalize a path-like to an absolute string, or None if unusable."""
    if path is None:
        return None
    try:
        s = os.fspath(path)
        return os.path.abspath(os.path.expanduser(s))
    except Exception:
        return None


def get_telemetry(log_path: Optional[str] = None, max_bytes: int = DEFAULT_MAX_BYTES
                  ) -> NullTelemetry:
    """Build a Telemetry from a raw setting value (string, null, missing)."""
    return Telemetry(log_path=log_path, max_bytes=max_bytes)


def _truncate(text: Optional[str], limit: int = QUERY_MAX_LEN) -> Optional[str]:
    if text is None:
        return None
    return text if len(text) <= limit else text[:limit]


def _score_of(result: Dict[str, Any]) -> Optional[float]:
    for key in ("hybrid_score", "fusion_score", "similarity"):
        value = result.get(key)
        if isinstance(value, (int, float)):
            return float(value)
    return None


def event_fields(
    tool: str,
    results: List[Dict[str, Any]],
    provider: str,
    latency_ms: float,
    query: Optional[str] = None,
    obs_id: Optional[int] = None,
    source: Optional[str] = None,
    n_candidates: Optional[int] = None,
    n_corpus: Optional[int] = None,
    degraded: bool = False,
    degraded_reason: Optional[str] = None,
    empty_reason: Optional[str] = None,
) -> Dict[str, Any]:
    """Build the canonical event payload for one tool invocation."""
    event: Dict[str, Any] = {
        "tool": tool,
        "provider": provider,
        "n_results": len(results),
        "latency_ms": round(float(latency_ms), 1),
        "degraded": bool(degraded),
        "degraded_reason": degraded_reason,
    }
    if query is not None:
        event["query"] = _truncate(query)
        event["query_len"] = len(query)
    if obs_id is not None:
        event["obs_id"] = obs_id
    if source is not None:
        event["source"] = source
    if n_candidates is not None:
        event["n_candidates"] = n_candidates
    if n_corpus is not None:
        event["n_corpus"] = n_corpus
    if empty_reason is not None:
        # Additive: present only when a call returned nothing, so readers that
        # ignore it keep working and non-empty events keep their old shape.
        event["empty_reason"] = empty_reason

    scores = [s for s in (_score_of(r) for r in results) if s is not None]
    event["top_score"] = round(max(scores), 4) if scores else None
    if results:
        tiers: Dict[str, int] = defaultdict(int)
        for r in results:
            tier = r.get("tier")
            if isinstance(tier, str) and tier:
                tiers[tier] += 1
        if tiers:
            event["tiers"] = dict(tiers)
    return event


# ---------------------------------------------------------------------------
# Reporting / compaction (offline tools; these may raise on bad input)
# ---------------------------------------------------------------------------

def _read_events(log_path: Any) -> List[Dict[str, Any]]:
    path = _expand(log_path)
    if not path or not os.path.exists(path):
        return []
    events: List[Dict[str, Any]] = []
    with open(path, "r", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            try:
                events.append(json.loads(line))
            except json.JSONDecodeError:
                continue  # tolerate a truncated last line
    return events


def _group_key(event: Dict[str, Any]) -> Tuple[str, str]:
    tool = event.get("tool", "?")
    if tool == "find_related":
        return (tool, f"obs:{event.get('obs_id')}")
    return (tool, str(event.get("query", "")))


def _day_of(event: Dict[str, Any]) -> str:
    ts = event.get("ts", "")
    return ts[:10] if isinstance(ts, str) and ts[:2] == "20" else "unknown"


def _split_test(events: List[Dict[str, Any]]) -> Tuple[List[Dict[str, Any]], List[Dict[str, Any]]]:
    """Old events without a ``test`` field are treated as real (additive schema)."""
    real = [e for e in events if not e.get("test")]
    test = [e for e in events if e.get("test")]
    return real, test


def compact_jsonl(log_path: Any, include_test: bool = False,
                  test_only: bool = False) -> Dict[str, Any]:
    """Aggregate events into per-(day, group) summaries.

    By default only real events are aggregated; pass ``test_only`` for the
    test-tagged ones or ``include_test`` for everything.
    """
    events = _read_events(log_path)
    real, test = _split_test(events)
    if test_only:
        events = test
    elif not include_test:
        events = real
    groups: Dict[Tuple[str, str], Dict[str, Any]] = {}
    days = set()
    for e in events:
        days.add(_day_of(e))
        key = _group_key(e)
        g = groups.setdefault(key, {
            "tool": key[0], "group": key[1], "calls": 0, "n_results_total": 0,
            "empty": 0, "degraded": 0, "latency_total_ms": 0.0,
            "top_scores": [], "sources": set(), "degraded_reasons": set(),
        })
        g["calls"] += 1
        g["n_results_total"] += int(e.get("n_results", 0) or 0)
        g["empty"] += 1 if not e.get("n_results") else 0
        g["degraded"] += 1 if e.get("degraded") else 0
        g["latency_total_ms"] += float(e.get("latency_ms", 0) or 0)
        if e.get("top_score") is not None:
            g["top_scores"].append(float(e["top_score"]))
        if e.get("source"):
            g["sources"].add(e["source"])
        if e.get("degraded_reason"):
            g["degraded_reasons"].add(e["degraded_reason"])
    out_groups = {}
    for key, g in groups.items():
        out_groups[key] = {
            "tool": g["tool"], "group": g["group"], "calls": g["calls"],
            "n_results_total": g["n_results_total"], "empty": g["empty"],
            "degraded": g["degraded"],
            "avg_latency_ms": round(g["latency_total_ms"] / g["calls"], 1),
            "avg_top_score": (round(sum(g["top_scores"]) / len(g["top_scores"]), 4)
                              if g["top_scores"] else None),
            "sources": sorted(g["sources"]),
            "degraded_reasons": sorted(g["degraded_reasons"]),
        }
    return {"days": len(days), "day_range": sorted(days), "groups": out_groups}


def report_stats(log_path: Any, include_test: bool = False) -> Dict[str, Any]:
    """Human-level stats over the live log: does it work, and how well?

    By default the stats describe real events only; ``include_test`` folds
    the test-tagged ones back in. ``real_calls``/``test_calls`` always
    describe the full log so callers can show the split.
    """
    events = _read_events(log_path)
    real, test = _split_test(events)
    selected = events if include_test else real
    calls = len(selected)
    if not calls:
        return {"total_calls": 0, "days": 0,
                "real_calls": len(real), "test_calls": len(test),
                "per_tool": {}}
    degraded = sum(1 for e in selected if e.get("degraded"))
    empty = sum(1 for e in selected if not e.get("n_results"))
    latencies = [float(e.get("latency_ms", 0) or 0) for e in selected]
    scores = [float(e["top_score"]) for e in selected if e.get("top_score") is not None]
    days = {_day_of(e) for e in selected}
    by_tool: Dict[str, int] = defaultdict(int)
    for e in selected:
        by_tool[str(e.get("tool", "?"))] += 1
    sorted_lat = sorted(latencies)
    p95 = sorted_lat[max(0, int(0.95 * len(sorted_lat)) - 1)]
    # Additive per-tool breakdown over the same selection: the pooled rate can
    # hide the tool that is actually failing (smart_search healthy while
    # find_related returns nothing).
    per_tool: Dict[str, Dict[str, Any]] = {}
    for tool in by_tool:
        tool_events = [e for e in selected if str(e.get("tool", "?")) == tool]
        tool_lat = sorted(float(e.get("latency_ms", 0) or 0) for e in tool_events)
        tool_empty = sum(1 for e in tool_events if not e.get("n_results"))
        tool_degraded = sum(1 for e in tool_events if e.get("degraded"))
        per_tool[tool] = {
            "calls": len(tool_events),
            "empty": tool_empty,
            "degraded": tool_degraded,
            "empty_rate": round(tool_empty / len(tool_events), 4),
            "avg_latency_ms": int(round(sum(tool_lat) / len(tool_lat))),
            "p95_latency_ms": int(round(tool_lat[max(0, int(0.95 * len(tool_lat)) - 1)])),
        }
    return {
        "total_calls": calls,
        "real_calls": len(real),
        "test_calls": len(test),
        "days": len(days),
        "by_tool": dict(by_tool),
        "per_tool": per_tool,
        "degraded_rate": round(degraded / calls, 4),
        "empty_rate": round(empty / calls, 4),
        "avg_latency_ms": round(sum(latencies) / len(latencies), 1),
        "p95_latency_ms": round(p95, 1),
        "avg_top_score": round(sum(scores) / len(scores), 4) if scores else None,
    }


def _parse_ts(value: Any) -> Optional[datetime]:
    """Parse a record ``ts`` (or a filter date) into an aware UTC datetime."""
    if not isinstance(value, str) or not value.strip():
        return None
    v = value.strip()
    if v.endswith("Z"):
        v = v[:-1] + "+00:00"
    try:
        dt = datetime.fromisoformat(v)
    except ValueError:
        return None
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    return dt


def prune_events(log_path: Any, test: bool = False,
                 query_substring: Optional[str] = None,
                 obs_id: Optional[int] = None,
                 before: Optional[str] = None,
                 dry_run: bool = True) -> Dict[str, Any]:
    """Drop matching events from the live log, rewriting it in place.

    Filters are combinable with OR semantics: an event is dropped when any
    given filter matches. Lines that are not valid JSON (truncated last
    line, garbage) are preserved verbatim and never dropped. With
    ``dry_run`` nothing is written; the result describes what would happen.
    """
    path = _expand(log_path)
    if not path or not os.path.exists(path):
        raise FileNotFoundError(f"no live log at {path}")
    with open(path, "r", encoding="utf-8") as f:
        raw_lines = f.readlines()
    size_before = os.path.getsize(path)
    before_dt = _parse_ts(before) if before else None
    q_lower = (query_substring or "").lower()

    def matches(record: Dict[str, Any]) -> Tuple[bool, Dict[str, bool]]:
        per: Dict[str, bool] = {}
        if test:
            per["test"] = bool(record.get("test"))
        if query_substring:
            q = record.get("query")
            per["query"] = isinstance(q, str) and q_lower in q.lower()
        if obs_id is not None:
            try:
                per["obs_id"] = int(record.get("obs_id")) == int(obs_id)
            except (TypeError, ValueError):
                per["obs_id"] = False
        if before_dt is not None:
            ts = _parse_ts(record.get("ts"))
            per["before"] = ts is not None and ts < before_dt
        return (any(per.values()), per)

    per_filter: Dict[str, int] = {k: 0 for k in ("test", "query", "obs_id", "before")}
    kept_lines: List[str] = []
    dropped = events = 0
    for raw in raw_lines:
        if not raw.strip():
            kept_lines.append(raw)
            continue
        try:
            record = json.loads(raw)
        except json.JSONDecodeError:
            kept_lines.append(raw)  # malformed: preserved, never dropped
            continue
        if not isinstance(record, dict):
            kept_lines.append(raw)
            continue
        events += 1
        drop, per = matches(record)
        for k, hit in per.items():
            if hit:
                per_filter[k] += 1
        if drop:
            dropped += 1
        else:
            kept_lines.append(raw)
    out = {
        "lines": len(raw_lines), "events": events, "dropped": dropped,
        "kept": events - dropped, "per_filter": per_filter,
        "size_before": size_before,
        "size_after": size_before - sum(len(l) for l in raw_lines) \
                      + sum(len(l) for l in kept_lines),
    }
    if not dry_run:
        with open(path, "w", encoding="utf-8") as f:
            f.writelines(kept_lines)
    return out


def write_compact_archive(log_path: Any, keep_days: int = 30,
                          archive_dir: Optional[str] = None) -> Optional[str]:
    """Compact the live log into a dated archive; keep the last ``keep_days``.

    The live log is truncated (its history now lives in the archive) and any
    archive older than ``keep_days`` is deleted. Returns the archive path.
    """
    path = _expand(log_path)
    if not path or not os.path.exists(path):
        return None
    summary = compact_jsonl(path)
    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    directory = archive_dir or os.path.dirname(path)
    os.makedirs(directory, exist_ok=True)
    stem = os.path.basename(path)
    if stem.endswith(".jsonl"):
        stem = stem[: -len(".jsonl")]
    archive = os.path.join(directory, f"{stem}.compact.{stamp}.jsonl")
    with open(archive, "w", encoding="utf-8") as f:
        for key, g in sorted(summary["groups"].items()):
            g = dict(g)
            g["days_covered"] = summary["days"]
            f.write(json.dumps(g, ensure_ascii=False) + "\n")
    # Truncate the live log: its content is now archived.
    with open(path, "w", encoding="utf-8") as f:
        f.write("")
    # Purge stale archives.
    if keep_days >= 0:
        cutoff = datetime.now(timezone.utc) - timedelta(days=keep_days)
        prefix = f"{stem}.compact."
        for name in os.listdir(directory):
            if name == os.path.basename(archive):
                continue  # never purge the archive we just wrote
            if not name.startswith(prefix) or not name.endswith(".jsonl"):
                continue
            stamp_part = name[len(prefix):-len(".jsonl")]
            try:
                file_time = datetime.strptime(stamp_part, "%Y%m%dT%H%M%SZ").replace(
                    tzinfo=timezone.utc)
            except ValueError:
                continue
            if file_time < cutoff:
                try:
                    os.remove(os.path.join(directory, name))
                except OSError:
                    pass
    return archive
