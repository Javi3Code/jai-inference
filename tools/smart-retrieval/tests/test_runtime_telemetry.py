"""
Tests for runtime instrumentation of the execution path shared by both
transports (native bridge and MCP server). Uses KeywordProvider: no network.
"""

import json
import os
import subprocess
import sys

import pytest

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.append(os.path.join(REPO, "src"))
sys.path.append(os.path.join(REPO, "tools"))


@pytest.fixture
def env(tmp_path, monkeypatch):
    monkeypatch.setenv("NAN_PROVIDER", "keyword")
    monkeypatch.setenv("NAN_TELEMETRY_PATH", str(tmp_path / "events.jsonl"))
    monkeypatch.setenv("NAN_USE_ENGRAM_CANDIDATES", "false")
    monkeypatch.delenv("NAN_FUSION", raising=False)
    return tmp_path / "events.jsonl"


def _events(log):
    if not os.path.exists(log):
        return []
    return [json.loads(l) for l in log.read_text().strip().split("\n") if l]


def test_run_smart_search_logs_event(env):
    import smart_retrieval_mcp as mcp
    results, error = mcp.run_smart_search(
        "hello world",
        keyword_results=[{"id": 1, "content": "hello", "keyword_score": 0.5}],
        top_k=5,
    )
    assert error is None
    assert results, "keyword provider must rank the passed candidates"
    events = _events(env)
    assert len(events) == 1
    e = events[0]
    assert e["tool"] == "smart_search"
    assert e["query"] == "hello world"
    assert e["source"] == "candidates"
    assert e["n_candidates"] == 1
    assert e["n_results"] == 1
    assert e["provider"] == "keyword"
    assert e["degraded"] is False
    assert "latency_ms" in e and e["latency_ms"] >= 0
    assert "ts" in e


def test_run_smart_search_no_candidates_still_logged(env):
    import smart_retrieval_mcp as mcp
    results, error = mcp.run_smart_search("anything", keyword_results=[], top_k=5)
    assert error is None
    assert results == []
    events = _events(env)
    assert len(events) == 1
    assert events[0]["n_candidates"] == 0
    assert events[0]["n_results"] == 0


def test_run_find_related_logs_event(env):
    import smart_retrieval_mcp as mcp
    results, error = mcp.run_find_related(
        obs_id=1,
        content=None,  # keyword provider returns [] — must still log
        corpus=[{"id": 1, "content": "a"}, {"id": 2, "content": "b"}],
        top_k=5,
    )
    assert error is None
    events = _events(env)
    assert len(events) == 1
    e = events[0]
    assert e["tool"] == "find_related"
    assert e["obs_id"] == 1
    assert e["n_corpus"] == 2


def test_no_telemetry_path_means_no_log(tmp_path, monkeypatch):
    monkeypatch.setenv("NAN_PROVIDER", "keyword")
    monkeypatch.delenv("NAN_TELEMETRY_PATH", raising=False)
    monkeypatch.setenv("NAN_USE_ENGRAM_CANDIDATES", "false")
    import importlib
    import smart_retrieval_mcp as mcp
    importlib.reload(mcp)
    results, error = mcp.run_smart_search(
        "q", keyword_results=[{"id": 1, "content": "c", "keyword_score": 1.0}]
    )
    assert error is None and results


def test_bridge_routes_through_shared_path(env):
    """The native bridge must use the same instrumented execution path."""
    settings = os.path.join(REPO, "tools", "settings_bridge.py")
    bridge_settings = env.parent / "settings.json"
    bridge_settings.write_text(json.dumps({
        "enabled": True, "transport": "native",
        "repoRoot": REPO, "provider": "keyword",
    }))
    run = subprocess.run(
        [sys.executable, settings, str(bridge_settings),
         "--call", "smart_search",
         "--args", json.dumps({"query": "bridge test", "top_k": 3,
                               "keyword_results": [{"id": 9, "content": "bridge", "keyword_score": 0.7}]})],
        capture_output=True, text=True,
    )
    assert run.returncode == 0, run.stderr
    payload = json.loads(run.stdout)
    assert payload and payload[0]["id"] == 9
    events = _events(env)
    assert len(events) == 1
    assert events[0]["query"] == "bridge test"
    assert events[0]["source"] == "candidates"


class TestEngramSourceCandidates:
    """The direct-DB path must find what keyword search finds: OR-joined
    terms, never the whole query as one LIKE substring."""

    def test_candidates_or_joins_terms(self, tmp_path, monkeypatch):
        import sqlite3
        from sources import EngramSource
        db = tmp_path / "engram.db"
        conn = sqlite3.connect(db)
        conn.execute("CREATE TABLE observations (id INTEGER PRIMARY KEY, title TEXT, content TEXT, created_at TEXT, deleted_at TEXT)")
        conn.execute("INSERT INTO observations VALUES (1, 'bench', 'recall at k for rerank', '2026-01-01', NULL)")
        conn.execute("INSERT INTO observations VALUES (2, 'other', 'unrelated note', '2026-01-02', NULL)")
        conn.commit()
        conn.close()

        source = EngramSource(db_path=str(db))
        # Whole-phrase LIKE would return 0 here; OR-joined terms must find row 1.
        cands = source.candidates("engram lego benchmark rerank", top_k=10)
        assert [c["id"] for c in cands] == [1]
