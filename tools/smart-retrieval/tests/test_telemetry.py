"""
Tests for runtime telemetry — opt-in JSONL event log for smart-retrieval.
Must work standalone: no NaN, no network, no repo writes.
"""

import json
import os
import sys
import time

import pytest

sys.path.append(os.path.abspath("src"))

from telemetry import Telemetry, NullTelemetry, event_fields, compact_jsonl


class TestOptIn:
    def test_disabled_by_default_writes_nothing(self, tmp_path):
        log = tmp_path / "events.jsonl"
        t = Telemetry(log_path=None)
        t.log_event({"tool": "smart_search", "query": "x"})
        assert not log.exists()

    def test_disabled_is_null_object(self, tmp_path):
        # log_path None must give the null object so callers never branch.
        t = Telemetry(log_path=None)
        assert isinstance(t, NullTelemetry) or t.enabled is False

    def test_enabled_appends_jsonl(self, tmp_path):
        log = tmp_path / "events.jsonl"
        t = Telemetry(log_path=log)
        t.log_event({"tool": "smart_search", "query": "x"})
        t.log_event({"tool": "find_related", "obs_id": 7})
        lines = log.read_text().strip().split("\n")
        assert len(lines) == 2
        parsed = [json.loads(l) for l in lines]
        assert parsed[0]["tool"] == "smart_search"
        assert parsed[1]["obs_id"] == 7

    def test_event_has_ts(self, tmp_path):
        log = tmp_path / "events.jsonl"
        t = Telemetry(log_path=log)
        t.log_event({"tool": "smart_search"})
        rec = json.loads(log.read_text().strip())
        assert "ts" in rec  # ISO timestamp, added by telemetry

    def test_missing_directory_is_created(self, tmp_path):
        log = tmp_path / "nested" / "dir" / "events.jsonl"
        t = Telemetry(log_path=log)
        t.log_event({"tool": "smart_search"})
        assert log.exists()

    def test_telemetry_never_raises(self, tmp_path):
        # A broken log path must not break retrieval. Ever.
        t = Telemetry(log_path=tmp_path / "not-a-dir" / ".." / "\x00" / "e.jsonl")
        t.log_event({"tool": "smart_search"})  # must not raise

    def test_rotates_when_over_max_bytes(self, tmp_path):
        log = tmp_path / "events.jsonl"
        t = Telemetry(log_path=log, max_bytes=300)
        for i in range(20):
            t.log_event({"tool": "smart_search", "i": i, "pad": "x" * 60})
        rotated = list(tmp_path.glob("events.*.jsonl"))
        assert rotated, "old events must be rotated out with a dated suffix"


class TestEventFields:
    def test_smart_search_fields_complete(self):
        results = [
            {"hybrid_score": 0.8, "tier": "strong"},
            {"hybrid_score": 0.4, "tier": "weak"},
        ]
        fields = event_fields(
            tool="smart_search",
            query="hello world",
            source="candidates",
            n_candidates=5,
            results=results,
            provider="nan",
            degraded=False,
            degraded_reason=None,
            latency_ms=120.5,
        )
        assert fields["query"] == "hello world"
        assert fields["query_len"] == 11
        assert fields["n_candidates"] == 5
        assert fields["n_results"] == 2
        assert fields["top_score"] == pytest.approx(0.8)
        assert fields["tiers"] == {"strong": 1, "weak": 1}
        assert fields["degraded"] is False
        assert fields["latency_ms"] == pytest.approx(120.5)

    def test_smart_search_empty_results(self):
        fields = event_fields(
            tool="smart_search",
            query="q",
            source="engram_db",
            n_candidates=0,
            results=[],
            provider="nan",
            degraded=True,
            degraded_reason="ConnectionError",
            latency_ms=10,
        )
        assert fields["n_results"] == 0
        assert fields["top_score"] is None
        assert fields["degraded_reason"] == "ConnectionError"

    def test_find_related_fields(self):
        fields = event_fields(
            tool="find_related",
            obs_id=42,
            n_corpus=10,
            results=[{"similarity": 0.9}],
            provider="nan",
            latency_ms=50,
        )
        assert fields["obs_id"] == 42
        assert fields["n_corpus"] == 10
        assert fields["n_results"] == 1
        assert fields["top_score"] == pytest.approx(0.9)

    def test_long_query_is_truncated(self):
        fields = event_fields(
            tool="smart_search",
            query="x" * 500,
            source="candidates",
            n_candidates=0,
            results=[],
            provider="nan",
            latency_ms=1,
        )
        assert len(fields["query"]) <= 200


class TestCompact:
    def _write(self, path, records):
        with open(path, "w") as f:
            for r in records:
                f.write(json.dumps(r) + "\n")

    def test_compact_merges_by_day_and_query(self, tmp_path):
        log = tmp_path / "events.jsonl"
        day = "2026-12-01"
        self._write(log, [
            {"ts": f"{day}T10:00:00", "tool": "smart_search", "query": "alpha",
             "source": "candidates", "n_candidates": 5, "n_results": 3,
             "top_score": 0.8, "degraded": False, "latency_ms": 100, "tiers": {}},
            {"ts": f"{day}T11:00:00", "tool": "smart_search", "query": "alpha",
             "source": "candidates", "n_candidates": 4, "n_results": 0,
             "top_score": None, "degraded": True, "degraded_reason": "Timeout",
             "latency_ms": 200, "tiers": {}},
            {"ts": f"{day}T12:00:00", "tool": "find_related", "obs_id": 1,
             "n_corpus": 10, "n_results": 2, "top_score": 0.9,
             "degraded": False, "latency_ms": 50},
        ])
        summary = compact_jsonl(log)
        assert summary["days"] == 1
        key = ("smart_search", "alpha")
        agg = summary["groups"][key]
        assert agg["calls"] == 2
        assert agg["n_results_total"] == 3
        assert agg["degraded"] == 1
        assert agg["avg_latency_ms"] == pytest.approx(150.0)
        assert agg["empty"] == 1

    def test_report_stats(self, tmp_path):
        log = tmp_path / "events.jsonl"
        day = "2026-12-01"
        self._write(log, [
            {"ts": f"{day}T10:00:00", "tool": "smart_search", "query": "a",
             "source": "candidates", "n_candidates": 5, "n_results": 3,
             "top_score": 0.8, "degraded": False, "latency_ms": 100},
            {"ts": f"{day}T11:00:00", "tool": "smart_search", "query": "b",
             "source": "candidates", "n_candidates": 5, "n_results": 0,
             "top_score": None, "degraded": False, "latency_ms": 120},
        ])
        from telemetry import report_stats
        stats = report_stats(log)
        assert stats["total_calls"] == 2
        assert stats["degraded_rate"] == 0.0
        assert stats["empty_rate"] == pytest.approx(0.5)
        assert stats["avg_latency_ms"] == pytest.approx(110.0)
        assert stats["days"] >= 1

    def test_compact_writes_dated_archive_and_truncates(self, tmp_path):
        log = tmp_path / "events.jsonl"
        day = "2026-12-01"
        self._write(log, [
            {"ts": f"{day}T10:00:00", "tool": "smart_search", "query": "alpha",
             "source": "candidates", "n_candidates": 5, "n_results": 3,
             "top_score": 0.8, "degraded": False, "latency_ms": 100, "tiers": {}},
        ])
        from telemetry import write_compact_archive
        out = write_compact_archive(log, keep_days=0)
        # after compaction with keep_days=0 the live log is emptied
        assert log.read_text().strip() == ""
        # a dated archive exists next to it
        archives = list(tmp_path.glob("events.compact.*.jsonl"))
        assert archives
        recs = [json.loads(l) for l in archives[0].read_text().strip().split("\n") if l]
        assert recs[0]["tool"] == "smart_search"


class TestEventFieldsEmptyReason:
    """T1 (S1, S3): empty_reason is additive — passed through when given,
    omitted when None, and it never moves or renames an existing field."""

    def test_empty_reason_is_passed_through(self):
        fields = event_fields(
            tool="find_related",
            obs_id=42,
            source="engram_db",
            n_corpus=0,
            results=[],
            provider="nan",
            latency_ms=0.0,
            empty_reason="no_candidates",
        )
        assert fields["empty_reason"] == "no_candidates"
        assert fields["source"] == "engram_db"
        assert fields["n_results"] == 0

    def test_empty_reason_is_omitted_when_none(self):
        fields = event_fields(
            tool="find_related",
            obs_id=42,
            source="engram_db",
            n_corpus=20,
            results=[{"similarity": 0.9}],
            provider="nan",
            latency_ms=12.0,
        )
        assert "empty_reason" not in fields

    def test_existing_find_related_fields_are_unchanged(self):
        """Backward compatibility: a reader that ignores empty_reason keeps working."""
        base = event_fields(
            tool="find_related",
            obs_id=42,
            source="candidates",
            n_candidates=3,
            n_corpus=3,
            results=[{"similarity": 0.9}],
            provider="nan",
            latency_ms=12.0,
        )
        with_reason = event_fields(
            tool="find_related",
            obs_id=42,
            source="candidates",
            n_candidates=3,
            n_corpus=3,
            results=[],
            provider="nan",
            latency_ms=12.0,
            empty_reason="only_self",
        )
        assert {k: v for k, v in with_reason.items() if k != "empty_reason"} == {
            **base,
            "n_results": 0,
            "top_score": None,
        }
