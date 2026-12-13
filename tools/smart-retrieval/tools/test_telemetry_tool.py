#!/usr/bin/env python3
"""
Test-vs-real distinction in telemetry (NAN_TELEMETRY_MODE / `test` field / prune).

Run with pytest from the repo root. Asserts observable behaviour: the exact
JSONL written to a temp log, telemetry_tool stdout, and on-disk file contents.
"""

import json
import os
import subprocess
import sys

import pytest

_TOOL = os.path.join(os.path.dirname(os.path.abspath(__file__)), "telemetry_tool.py")
_REPO = os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))
sys.path.append(os.path.join(_REPO, "src"))

from telemetry import Telemetry  # noqa: E402


def run_tool(args, log_path, env_extra=None):
    env = dict(os.environ, NAN_TELEMETRY_PATH=str(log_path), PYTHONIOENCODING="utf-8")
    env.update(env_extra or {})
    return subprocess.run(
        [sys.executable, _TOOL] + args, capture_output=True, text=True, env=env)


def ev(query="q", test=None, ts="2026-01-02T10:00:00Z", tool="smart_search", **kw):
    e = {"ts": ts, "tool": tool, "query": query,
         "n_results": 1, "latency_ms": 10.0, "provider": "keyword"}
    if test is not None:
        e["test"] = test
    e.update(kw)
    return e


def write_log(tmp_path, events):
    log = tmp_path / "events.jsonl"
    lines = [json.dumps(e) for e in events] + ["NOT-JSON-GARBAGE"]
    log.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return log


def read_events(log_path):
    return [json.loads(l) for l in
            open(log_path, encoding="utf-8").read().strip().split("\n")
            if not l.startswith("NOT-JSON")]


# ---------------------------------------------------------------------------
# 1. tagging
# ---------------------------------------------------------------------------

class TestTagging:
    def test_mode_test_tags_events(self, tmp_path, monkeypatch):
        monkeypatch.setenv("NAN_TELEMETRY_MODE", "test")
        log = tmp_path / "events.jsonl"
        Telemetry(log_path=log).log_event({"tool": "smart_search", "query": "x"})
        rec = read_events(log)[0]
        assert rec["test"] is True

    def test_mode_test_case_insensitive(self, tmp_path, monkeypatch):
        monkeypatch.setenv("NAN_TELEMETRY_MODE", "Test")
        log = tmp_path / "events.jsonl"
        Telemetry(log_path=log).log_event({"tool": "smart_search", "query": "x"})
        assert read_events(log)[0]["test"] is True

    def test_unset_tags_real(self, tmp_path, monkeypatch):
        monkeypatch.delenv("NAN_TELEMETRY_MODE", raising=False)
        log = tmp_path / "events.jsonl"
        Telemetry(log_path=log).log_event({"tool": "smart_search", "query": "x"})
        assert read_events(log)[0]["test"] is False

    def test_other_values_tag_real(self, tmp_path, monkeypatch):
        monkeypatch.setenv("NAN_TELEMETRY_MODE", "production")
        log = tmp_path / "events.jsonl"
        Telemetry(log_path=log).log_event({"tool": "smart_search", "query": "x"})
        assert read_events(log)[0]["test"] is False

    def test_existing_test_flag_not_overwritten(self, tmp_path, monkeypatch):
        monkeypatch.delenv("NAN_TELEMETRY_MODE", raising=False)
        log = tmp_path / "events.jsonl"
        Telemetry(log_path=log).log_event({"tool": "smart_search", "test": True})
        assert read_events(log)[0]["test"] is True

    def test_is_test_mode_reads_env_at_call_time(self, tmp_path, monkeypatch):
        import telemetry
        monkeypatch.delenv("NAN_TELEMETRY_MODE", raising=False)
        assert telemetry.is_test_mode() is False
        monkeypatch.setenv("NAN_TELEMETRY_MODE", "test")
        assert telemetry.is_test_mode() is True
        monkeypatch.setenv("NAN_TELEMETRY_MODE", "Test ")
        assert telemetry.is_test_mode() is True

# ---------------------------------------------------------------------------
# 2. report
# ---------------------------------------------------------------------------

class TestReport:
    def _log(self, tmp_path):
        return write_log(tmp_path, [
            ev(query="real-a", latency_ms=10.0),
            ev(query="real-b", latency_ms=30.0, n_results=0),
            ev(query="test-a", test=True, latency_ms=1000.0, n_results=0),
        ])

    def test_report_counts_line(self, tmp_path):
        log = self._log(tmp_path)
        r = run_tool(["report"], log)
        assert r.returncode == 0
        assert "2 real" in r.stdout
        assert "1 test" in r.stdout

    def test_report_stats_over_real_only(self, tmp_path):
        log = self._log(tmp_path)
        r = run_tool(["report"], log)
        assert "avg 20.0 ms" in r.stdout          # real events only
        assert "50.0%" in r.stdout              # 1 of 2 real events empty
        assert "1000" not in r.stdout           # test latency must not leak in

    def test_report_include_test(self, tmp_path):
        log = self._log(tmp_path)
        r = run_tool(["report", "--include-test"], log)
        assert "3 real" in r.stdout or "3" in r.stdout
        assert "avg 346.7 ms" in r.stdout       # (10+30+1000)/3
        assert "66.7%" in r.stdout              # 2 of 3 events empty

    def test_report_only_test_events(self, tmp_path):
        log = write_log(tmp_path, [ev(query="only-test", test=True)])
        r = run_tool(["report"], log)
        assert r.returncode == 0
        assert "0 real" in r.stdout
        assert "1 test" in r.stdout


# ---------------------------------------------------------------------------
# 3. queries
# ---------------------------------------------------------------------------

class TestQueries:
    def _log(self, tmp_path):
        return write_log(tmp_path, [
            ev(query="real-query", latency_ms=10.0, n_results=0),
            ev(query="test-query", test=True, latency_ms=10.0, n_results=0),
        ])

    def test_queries_exclude_test_by_default(self, tmp_path):
        log = self._log(tmp_path)
        r = run_tool(["queries"], log)
        assert r.returncode == 0
        assert "real-query" in r.stdout
        assert "test-query" not in r.stdout

    def test_queries_test_flag(self, tmp_path):
        log = self._log(tmp_path)
        r = run_tool(["queries", "--test"], log)
        assert r.returncode == 0
        assert "test-query" in r.stdout
        assert "real-query" not in r.stdout


# ---------------------------------------------------------------------------
# 4. per-tool visibility (queries covers every tool, report breaks down by tool)
# ---------------------------------------------------------------------------

def per_tool_log(tmp_path):
    """One smart_search hit and one find_related miss: pooled empty rate 50%."""
    return write_log(tmp_path, [
        ev(query="smart-real", latency_ms=10.0, n_results=2),
        {"ts": "2026-01-02T10:00:00Z", "tool": "find_related", "obs_id": 42,
         "n_results": 0, "latency_ms": 0.0, "provider": "keyword"},
    ])


class TestPerToolQueries:
    def test_queries_lists_every_tool_group(self, tmp_path):
        log = per_tool_log(tmp_path)
        r = run_tool(["queries"], log)
        assert r.returncode == 0
        assert "smart-real" in r.stdout          # smart_search group kept
        assert "find_related" in r.stdout         # find_related group no longer dropped
        assert "obs:42" in r.stdout               # group id as compact_jsonl derives it

    def test_queries_header_has_tool_column_and_group_label(self, tmp_path):
        log = per_tool_log(tmp_path)
        r = run_tool(["queries"], log)
        header = r.stdout.splitlines()[0]
        assert header.split()[0] == "tool"
        assert "group" in header
        assert "query" not in header

    def test_queries_no_events_message_is_not_tool_specific(self, tmp_path):
        log = tmp_path / "events.jsonl"
        log.write_text("", encoding="utf-8")
        r = run_tool(["queries"], log)
        assert r.returncode == 0
        assert "no real events at" in r.stdout
        assert "smart_search" not in r.stdout

    def test_queries_sort_by_empty_spans_tools(self, tmp_path):
        log = per_tool_log(tmp_path)
        r = run_tool(["queries", "--sort", "empty", "--top", "1"], log)
        assert r.returncode == 0
        assert "find_related" in r.stdout
        assert "smart-real" not in r.stdout


class TestPerToolReport:
    def test_report_per_tool_line_shows_tool_empty_rate(self, tmp_path):
        log = per_tool_log(tmp_path)
        r = run_tool(["report"], log)
        assert r.returncode == 0
        assert "50.0%" in r.stdout                     # pooled empty rate
        line = [l for l in r.stdout.splitlines()
                if l.strip().startswith("find_related:")]
        assert len(line) == 1
        assert "100.0% empty" in line[0]
        assert "0.0% degraded" in line[0]
        assert "p95" in line[0]

    def test_report_stats_per_tool_breakdown(self, tmp_path):
        import telemetry
        log = per_tool_log(tmp_path)
        stats = telemetry.report_stats(log)
        assert stats["total_calls"] == 2
        assert stats["empty_rate"] == pytest.approx(0.5)
        fr = stats["per_tool"]["find_related"]
        assert fr["calls"] == 1
        assert fr["empty"] == 1
        assert fr["empty_rate"] == 1.0
        assert fr["degraded"] == 0
        assert fr["avg_latency_ms"] == 0
        assert fr["p95_latency_ms"] == 0
        ss = stats["per_tool"]["smart_search"]
        assert ss["calls"] == 1
        assert ss["empty"] == 0
        assert ss["empty_rate"] == 0.0

    def test_report_stats_per_tool_respects_test_selection(self, tmp_path):
        import telemetry
        log = write_log(tmp_path, [
            ev(query="real", n_results=1, latency_ms=10.0),
            {"ts": "2026-01-02T10:00:00Z", "tool": "find_related", "obs_id": 7,
             "n_results": 0, "latency_ms": 0.0, "provider": "keyword",
             "test": True},
        ])
        real_stats = telemetry.report_stats(log)
        assert list(real_stats["per_tool"]) == ["smart_search"]
        assert real_stats["real_calls"] == 1 and real_stats["test_calls"] == 1
        all_stats = telemetry.report_stats(log, include_test=True)
        assert sorted(all_stats["per_tool"]) == ["find_related", "smart_search"]

    def test_report_stats_empty_log_keeps_existing_shape(self, tmp_path):
        import telemetry
        log = tmp_path / "events.jsonl"
        log.write_text("", encoding="utf-8")
        stats = telemetry.report_stats(log)
        assert stats["total_calls"] == 0
        assert stats["days"] == 0
        assert stats["real_calls"] == 0
        assert stats["test_calls"] == 0
        assert stats.get("per_tool", {}) == {}


# ---------------------------------------------------------------------------
# 5. prune
# ---------------------------------------------------------------------------

class TestPrune:
    def _log(self, tmp_path):
        return write_log(tmp_path, [
            ev(query="real-one", latency_ms=10.0),
            ev(query="real-two", latency_ms=10.0),
            ev(query="test-one", test=True),
            ev(query="test-two", test=True,
               ts="2025-06-01T00:00:00Z"),
            {"ts": "2025-01-01T00:00:00Z", "tool": "find_related", "obs_id": 42,
             "n_results": 1, "latency_ms": 10.0, "provider": "keyword", "query": "rel"},
        ])

    def test_preview_changes_nothing(self, tmp_path):
        log = self._log(tmp_path)
        before = log.read_text(encoding="utf-8")
        r = run_tool(["prune", "--test"], log)
        assert r.returncode != 0  # --yes required, like purge
        assert log.read_text(encoding="utf-8") == before

    def test_prune_test_filter(self, tmp_path):
        log = self._log(tmp_path)
        r = run_tool(["prune", "--test", "--yes"], log)
        assert r.returncode == 0
        rest = read_events(log)
        assert len(rest) == 3
        assert all(e.get("test") is not True for e in rest)
        assert log.read_text(encoding="utf-8").endswith("NOT-JSON-GARBAGE\n")

    def test_prune_query_filter_case_insensitive(self, tmp_path):
        log = self._log(tmp_path)
        r = run_tool(["prune", "--query", "REAL-ONE", "--yes"], log)
        assert r.returncode == 0
        rest = read_events(log)
        assert [e["query"] for e in rest] == ["real-two", "test-one", "test-two", "rel"]

    def test_prune_obs_id_filter(self, tmp_path):
        log = self._log(tmp_path)
        r = run_tool(["prune", "--obs-id", "42", "--yes"], log)
        assert r.returncode == 0
        assert len(read_events(log)) == 4

    def test_prune_before_filter(self, tmp_path):
        log = self._log(tmp_path)
        r = run_tool(["prune", "--before", "2025-12-31", "--yes"], log)
        assert r.returncode == 0
        rest = read_events(log)
        assert len(rest) == 3  # both 2025 events dropped, 3 real 2026 kept
        assert all(e["ts"][:4] == "2026" for e in rest)

    def test_prune_filters_or_semantics(self, tmp_path):
        log = self._log(tmp_path)
        r = run_tool(["prune", "--test", "--query", "real-one", "--yes"], log)
        assert r.returncode == 0
        rest = read_events(log)
        assert [e.get("query") for e in rest] == ["real-two", "rel"]

    def test_prune_preview_reports_counts_and_size(self, tmp_path):
        log = self._log(tmp_path)
        size = os.path.getsize(log)
        r = run_tool(["prune", "--test", "--query", "real-one"], log)
        assert f"{size}" in r.stdout
        assert r.stdout.count("\n") >= 1
        # per-filter numbers announced
        assert "1" in r.stdout  # query filter would drop 1
        assert "2" in r.stdout  # test filter would drop 2
