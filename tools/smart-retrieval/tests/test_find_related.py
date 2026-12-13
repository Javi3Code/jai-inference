"""
Tests for find_related resolving the observation and its candidate pool from
Engram when the caller passes only obs_id (S1-S6).

The Engram read belongs to run_find_related — the single instrumented execution
path shared by both transports — so these tests exercise that tool path, not
only SmartRetrieval.find_related. No test touches ~/.engram/engram.db and none
makes a network call: the DB is a tmp_path sqlite file and the semantic
provider is a deterministic fake.
"""

import json
import os
import sqlite3
import sys

import pytest

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.append(os.path.join(REPO, "src"))
sys.path.append(os.path.join(REPO, "tools"))

from providers import KeywordProvider, Provider
from smart_retrieval import SmartRetrieval
from sources import EngramSource


class FakeSemanticProvider(Provider):
    """Deterministic 2-dim embed, no network, no disk.

    dim0 fires on 'isolation', dim1 on 'worktree', so:
      "git worktree isolation notes"  -> [1, 1]  (the target, obs 1)
      "worktree dataset isolation"    -> [1, 1]  (cosine 1.0 vs target)
      "worktree unrelated jargon"     -> [0, 1]  (cosine 0.707 vs target)
    """

    def embed(self, texts):
        return [
            [1.0 if "isolation" in t else 0.0, 1.0 if "worktree" in t else 0.0]
            for t in texts
        ]

    def rerank(self, query, docs):
        return []

    def is_available(self):
        return True

    def name(self):
        return "fake-semantic"


@pytest.fixture
def engram_db(tmp_path):
    """A minimal stand-in for ~/.engram/engram.db, inside tmp_path only."""
    db = tmp_path / "engram.db"
    conn = sqlite3.connect(db)
    conn.execute(
        "CREATE TABLE observations (id INTEGER PRIMARY KEY, title TEXT, "
        "content TEXT, created_at TEXT, deleted_at TEXT)"
    )
    rows = [
        (1, "isolation", "git worktree isolation notes", "2026-01-01", None),
        (2, "dataset isolation", "worktree dataset isolation", "2026-01-02", None),
        (3, "jargon", "worktree unrelated jargon", "2026-01-03", None),
        # A deleted trap: get() and candidates() must both ignore it. Its
        # content would match the target's terms if the deleted_at filter
        # were missing.
        (4, "draft", "worktree isolation deleted draft", "2026-01-04", "2026-01-05"),
    ]
    conn.executemany(
        "INSERT INTO observations VALUES (?, ?, ?, ?, ?)", rows
    )
    conn.commit()
    conn.close()
    return db


@pytest.fixture
def mcp_with_semantic(monkeypatch, engram_db, tmp_path):
    """tool module with a fake semantic provider and the tmp Engram DB."""
    monkeypatch.setenv("NAN_ENGRAM_DB", str(engram_db))
    monkeypatch.setenv("NAN_TELEMETRY_PATH", str(tmp_path / "events.jsonl"))
    import smart_retrieval_mcp as mcp
    retriever = SmartRetrieval(provider=FakeSemanticProvider())
    monkeypatch.setattr(mcp, "get_smart_retrieval", lambda: retriever)
    return mcp, retriever


def test_obs_id_only_returns_semantic_neighbours(mcp_with_semantic):
    """S1+S6: no content, no corpus — the tool resolves both and ranks them.

    The pool built from the observation's own terms contains obs 1 itself, so
    the absence of id 1 in the results is the self-exclusion assertion.
    """
    mcp, retriever = mcp_with_semantic
    results, error = mcp.run_find_related(obs_id=1)
    assert error is None
    ids = [r["id"] for r in results]
    assert ids[:2] == [2, 3], f"expected neighbours 2 then 3, got {ids}"
    assert 1 not in ids, "the observation itself must be excluded"
    # Ranked by similarity: 2 shares both topic words, 3 only one.
    assert results[0]["similarity"] > results[1]["similarity"]
    assert results[0]["similarity"] == pytest.approx(1.0)


def test_obs_id_only_logs_engram_source(mcp_with_semantic, tmp_path):
    """The instrumented path records that the pool came from Engram."""
    mcp, _ = mcp_with_semantic
    results, error = mcp.run_find_related(obs_id=1)
    assert error is None and results
    log = tmp_path / "events.jsonl"
    import json
    events = [json.loads(l) for l in log.read_text().strip().split("\n") if l]
    e = events[-1]
    assert e["tool"] == "find_related"
    assert e["source"] == "engram_db"
    # The fetched pool counts every candidate read, including the observation
    # itself which is still present at this stage (self-exclusion happens in
    # the ranking); so it must be at least the returned neighbourhood.
    assert e["n_candidates"] >= len(results)
    assert e["n_candidates"] == 3


def test_deleted_obs_is_unknown(mcp_with_semantic):
    """A soft-deleted observation is unreachable: same shape as unknown."""
    mcp, _ = mcp_with_semantic
    results, error = mcp.run_find_related(obs_id=4)
    assert error is None
    assert results == []


def test_unknown_obs_id_returns_empty(mcp_with_semantic):
    """S4+S6: an absent obs_id returns [] without raising."""
    mcp, _ = mcp_with_semantic
    results, error = mcp.run_find_related(obs_id=999)
    assert error is None
    assert results == []


def test_keyword_provider_returns_empty(engram_db, monkeypatch, tmp_path):
    """S3+S6: keyword-only provider returns [] and raises nothing.

    Built through the real get_smart_retrieval (NAN_PROVIDER=keyword): also
    proves the tool path does not need a semantic provider to finish cleanly.
    """
    monkeypatch.setenv("NAN_ENGRAM_DB", str(engram_db))
    monkeypatch.setenv("NAN_TELEMETRY_PATH", str(tmp_path / "events.jsonl"))
    monkeypatch.setenv("NAN_PROVIDER", "keyword")
    import smart_retrieval_mcp as mcp
    results, error = mcp.run_find_related(obs_id=1)
    assert error is None
    assert results == []
    assert isinstance(mcp.get_smart_retrieval().provider, KeywordProvider)


def test_explicit_content_and_corpus_unchanged(mcp_with_semantic, monkeypatch):
    """S2+S6: explicit content and corpus are used as-is and nothing is fetched."""
    mcp, retriever = mcp_with_semantic

    def forbid(name):
        def boom(*a, **kw):
            raise AssertionError(f"{name} must not be called when the caller supplies {name}")
        return boom

    monkeypatch.setattr(EngramSource, "get", forbid("get"))
    monkeypatch.setattr(EngramSource, "candidates", forbid("candidates"))

    corpus = [
        {"id": 50, "title": "a", "content": "worktree isolation study"},
        {"id": 51, "title": "b", "content": "unrelated cooking recipe"},
    ]
    results, error = mcp.run_find_related(
        obs_id=1, content="git worktree isolation notes", corpus=corpus, top_k=5
    )
    assert error is None
    expected = retriever.find_related(
        1, content="git worktree isolation notes", corpus=corpus, top_k=5
    )
    assert results == expected
    assert [r["id"] for r in results] == [50, 51]


def test_explicit_content_only_fetches_the_pool(mcp_with_semantic, monkeypatch):
    """S2: content given, corpus missing — the pool is fetched, content is not."""
    mcp, retriever = mcp_with_semantic
    calls = []

    real_candidates = EngramSource.candidates

    def spy_candidates(self, query, top_k=10):
        calls.append(query)
        return real_candidates(self, query, top_k=top_k)

    def forbid_get(self, obs_id):
        raise AssertionError("content was explicit: get() must not be called")

    monkeypatch.setattr(EngramSource, "candidates", spy_candidates)
    monkeypatch.setattr(EngramSource, "get", forbid_get)

    results, error = mcp.run_find_related(obs_id=1, content="git worktree isolation notes")
    assert error is None
    assert calls == ["git worktree isolation notes"], calls
    assert [r["id"] for r in results] == [2, 3]
    assert 1 not in [r["id"] for r in results]


def test_explicit_empty_corpus_counts_as_missing(mcp_with_semantic):
    """An explicitly empty corpus is no corpus: the pool is resolved instead."""
    mcp, _ = mcp_with_semantic
    results, error = mcp.run_find_related(obs_id=1, corpus=[])
    assert error is None
    assert [r["id"] for r in results] == [2, 3]


def test_pool_width_and_deleted_row_never_appear(mcp_with_semantic, monkeypatch):
    """The pool is built through EngramSource.candidates at width max(top_k, 20);
    the observation itself is excluded and a soft-deleted row never surfaces."""
    mcp, _ = mcp_with_semantic
    seen = []
    real_candidates = EngramSource.candidates

    def spy_candidates(self, query, top_k=10):
        seen.append((query, top_k))
        return real_candidates(self, query, top_k=top_k)

    monkeypatch.setattr(EngramSource, "candidates", spy_candidates)

    results, error = mcp.run_find_related(obs_id=1, top_k=5)
    assert error is None
    # Pool width: wider than the requested count so the semantic layer can
    # order a real neighbourhood.
    assert seen == [("git worktree isolation notes", 20)]
    ids = [r["id"] for r in results]
    assert 1 not in ids and 4 not in ids, ("self and soft-deleted rows must never appear", ids)
    assert ids == [2, 3]


def test_corpus_only_resolves_content_but_keeps_the_corpus(mcp_with_semantic, monkeypatch):
    """A caller-supplied corpus is never replaced by an Engram pool."""
    mcp, _ = mcp_with_semantic
    gets = []
    real_get = EngramSource.get

    def spy_get(self, obs_id):
        gets.append(obs_id)
        return real_get(self, obs_id)

    def forbid_candidates(self, query, top_k=10):
        raise AssertionError("candidates() must not be called when the caller supplies a corpus")

    monkeypatch.setattr(EngramSource, "get", spy_get)
    monkeypatch.setattr(EngramSource, "candidates", forbid_candidates)

    corpus = [
        {"id": 50, "title": "a", "content": "worktree isolation study"},
        {"id": 51, "title": "b", "content": "unrelated cooking recipe"},
    ]
    results, error = mcp.run_find_related(obs_id=1, corpus=corpus)
    assert error is None
    assert gets == [1], "the content must be resolved by id when it is missing"
    assert [r["id"] for r in results] == [50, 51], "results must come from the caller's corpus"


def test_keyword_provider_never_touches_engram(engram_db, monkeypatch, tmp_path):
    """S3: a keyword-only setup returns [] and performs no Engram read at all."""
    monkeypatch.setenv("NAN_ENGRAM_DB", str(engram_db))
    monkeypatch.setenv("NAN_TELEMETRY_PATH", str(tmp_path / "events.jsonl"))
    monkeypatch.setenv("NAN_PROVIDER", "keyword")
    import smart_retrieval_mcp as mcp

    def no_read(*a, **kw):
        raise AssertionError("a keyword provider must not trigger any Engram read")

    monkeypatch.setattr(EngramSource, "get", no_read)
    monkeypatch.setattr(EngramSource, "candidates", no_read)

    results, error = mcp.run_find_related(obs_id=1)
    assert error is None
    assert results == []


# ---------------------------------------------------------------------------
# EngramSource.get unit probes: the single-row read the tool path depends on.
# ---------------------------------------------------------------------------

def test_source_get_returns_a_dict_row(engram_db):
    """get() reads by id through the row-factory connection: dict, not tuple."""
    source = EngramSource(db_path=str(engram_db))
    row = source.get(1)
    assert row == {"id": 1, "title": "isolation", "content": "git worktree isolation notes"}


def test_source_get_is_parameterised_and_rejects_injection(engram_db):
    """A non-id payload must never match: the WHERE clause is parameterised."""
    source = EngramSource(db_path=str(engram_db))
    assert source.get("1 OR 1=1") is None
    assert source.get(999) is None


def test_source_get_filters_soft_deleted(engram_db):
    """deleted_at IS NULL is part of the read, not a caller concern."""
    source = EngramSource(db_path=str(engram_db))
    assert source.get(4) is None
    assert source.get(2) is not None


def test_source_get_returns_none_on_broken_connection(tmp_path):
    """An unreadable store means None, never a traceback."""
    bad = tmp_path / "not-a-db.dat"
    bad.write_bytes(b"this is not sqlite\x00\x01\x02")
    source = EngramSource(db_path=str(bad))
    assert source.get(1) is None


def test_keyword_provider_explicit_args_stay_quiet(no_deleted_at_db, monkeypatch, capsys, tmp_path):
    """Regression guard: a KeywordProvider legitimately returns [] from explicit
    inputs without ever embedding, so it must be quiet and non-degraded."""
    monkeypatch.setenv("NAN_ENGRAM_DB", str(no_deleted_at_db))
    monkeypatch.setenv("NAN_TELEMETRY_PATH", str(tmp_path / "events.jsonl"))
    monkeypatch.setenv("NAN_PROVIDER", "keyword")
    import smart_retrieval_mcp as mcp

    def no_read(*a, **kw):
        raise AssertionError("a keyword provider must not trigger any Engram read")

    monkeypatch.setattr(EngramSource, "get", no_read)
    monkeypatch.setattr(EngramSource, "candidates", no_read)

    corpus = [{"id": 50, "title": "a", "content": "worktree isolation study"}]
    results, error = mcp.run_find_related(
        obs_id=1, content="git worktree isolation notes", corpus=corpus
    )
    assert error is None
    assert results == []

    captured = capsys.readouterr()
    assert captured.err == "", f"a legitimate keyword empty must be quiet, got: {captured.err!r}"
    e = _last_event(tmp_path)
    assert e["degraded"] is False
    assert e["degraded_reason"] is None


def test_last_error_is_cleared_at_the_start_of_each_read(engram_db, tmp_path):
    """A stale last_error must not bleed into a subsequent successful read."""
    # A last_error probe needs a schema-healthy store; the broken-store
    # fixtures cannot answer a successful read (their SQL always fails).
    source = EngramSource(db_path=str(engram_db))

    source.last_error = "stale: from a previous failed read"
    row = source.get(1)
    assert row is not None and row["title"] == "isolation"
    assert source.last_error is None

    source.last_error = "stale: from a previous failed read"
    rows = source.candidates("git worktree isolation", top_k=5)
    assert rows, "the read itself must succeed"
    assert source.last_error is None


def test_heuristic_legitimate_empties_stay_quiet(mcp_with_semantic, capsys, tmp_path):
    """The rankable-empty detector must hold its fire on empty results no
    healthy semantic pipeline could have avoided producing."""
    import smart_retrieval_mcp as mcp
    mcp, _ = mcp_with_semantic

    # (a) unknown id, no explicit inputs: nothing was resolved to rank.
    results, error = mcp.run_find_related(obs_id=999)
    assert error is None and results == []

    # (b) stopword-only content, no explicit corpus: tokenisation leaves
    # nothing to search for, so the resolved pool is legitimately empty.
    # NOTE: guarded by an EngramSource spy — a failed resolution must not
    # count as "quiet" here, so the spy asserts nothing was fetched.
    calls = []
    real_candidates = EngramSource.candidates

    def spy_candidates(self, query, top_k=10):
        calls.append(query)
        return real_candidates(self, query, top_k=top_k)

    monkeypatch_bg = None
    from unittest.mock import patch
    with patch.object(EngramSource, "candidates", spy_candidates):
        results2, error2 = mcp.run_find_related(obs_id=1, content="de la el y en para")
    assert error2 is None and results2 == []
    # The pool read ran on the stopword content and tokenisation left no terms,
    # so EngramSource returned [] WITHOUT an SQL read — a legitimate empty.
    assert calls == ["de la el y en para"], calls

    # (c) explicit inputs where the only candidate is the observation itself.
    corpus = [{"id": 1, "title": "self", "content": "git worktree isolation notes"}]
    results3, error3 = mcp.run_find_related(
        obs_id=1, content="git worktree isolation notes", corpus=corpus
    )
    assert error3 is None and results3 == []

    all_events = [json for json in (json.loads(l) for l in (tmp_path / "events.jsonl").read_text().split("\n") if l)]
    fr_events = [e for e in all_events if e["tool"] == "find_related"]
    for e in fr_events:
        assert e["degraded"] is False, f"legitimate empties must stay non-degraded: {e}"
        assert e["degraded_reason"] is None
    captured = capsys.readouterr()
    assert captured.err == "", f"no stderr line allowed anywhere: {captured.err!r}"


# ---------------------------------------------------------------------------
# Degraded fetch path: an Engram read failure must be diagnosable (logged, and
# marked degraded in telemetry) while still returning [] without raising.
# ---------------------------------------------------------------------------

def _last_event(tmp_path):
    import json
    log = tmp_path / "events.jsonl"
    assert log.exists(), "a find_related event must be logged even on a failed fetch"
    events = [json.loads(l) for l in log.read_text().strip().split("\n") if l]
    return events[-1]


def test_read_failure_returns_empty_logs_and_degrades(mcp_with_semantic, monkeypatch, capsys, tmp_path):
    """A throwing Engram read means [], one named log line, and a degraded event."""
    mcp, _ = mcp_with_semantic

    def boom(self, obs_id):
        raise sqlite3.OperationalError("disk I/O error")

    monkeypatch.setattr(EngramSource, "get", boom)

    results, error = mcp.run_find_related(obs_id=1)
    assert error is None
    assert results == [], "a failed fetch must degrade to []"

    captured = capsys.readouterr()
    assert "find_related" in captured.err, "the log line must say which tool failed"
    assert "OperationalError" in captured.err, "the log line must name the cause"

    e = _last_event(tmp_path)
    assert e["degraded"] is True
    assert e["degraded_reason"] == "engram_read_failed"


def test_unavailable_source_is_degraded_engram_unavailable(mcp_with_semantic, monkeypatch, capsys, tmp_path):
    """An unavailable store logs and degrades, it never pretends obs 999 was looked up."""
    mcp, _ = mcp_with_semantic
    monkeypatch.setattr(EngramSource, "is_available", lambda self: False)

    results, error = mcp.run_find_related(obs_id=1)
    assert error is None
    assert results == []

    captured = capsys.readouterr()
    assert "find_related" in captured.err
    e = _last_event(tmp_path)
    assert e["degraded"] is True
    assert e["degraded_reason"] == "engram_unavailable"


def test_import_failure_is_engram_unavailable(mcp_with_semantic, monkeypatch, capsys, tmp_path):
    """A missing EngramSource module is an unavailable store, not a silent skip."""
    mcp, _ = mcp_with_semantic

    def no_source():
        raise ImportError("No module named 'sources'")

    monkeypatch.setattr(mcp, "get_engram_source", no_source)

    results, error = mcp.run_find_related(obs_id=1)
    assert error is None
    assert results == []

    captured = capsys.readouterr()
    assert "find_related" in captured.err
    e = _last_event(tmp_path)
    assert e["degraded"] is True
    assert e["degraded_reason"] == "engram_unavailable"


def test_successful_read_is_not_marked_degraded(mcp_with_semantic, tmp_path):
    """The happy path must keep degraded absent/false, like smart_search events."""
    mcp, _ = mcp_with_semantic
    results, error = mcp.run_find_related(obs_id=1)
    assert error is None and results
    e = _last_event(tmp_path)
    assert not e.get("degraded")
    assert e.get("degraded_reason") is None


# ---------------------------------------------------------------------------
# Probe set from the second verification round: shared pool resolution, the
# deliberately-quiet unknown id, swallowed read failures, and provider
# failures surfaced as degraded events instead of silent emptiness.
# ---------------------------------------------------------------------------

def test_pool_is_shared_with_smart_search(mcp_with_semantic, monkeypatch):
    """Both tools resolve their pool through the same EngramSource.candidates
    call at the documented width, find_related excludes the observation
    itself, and similarities come back non-increasing."""
    mcp, _ = mcp_with_semantic
    calls = []
    real_candidates = EngramSource.candidates

    def spy_candidates(self, query, top_k=10):
        calls.append((query, top_k))
        return real_candidates(self, query, top_k=top_k)

    monkeypatch.setattr(EngramSource, "candidates", spy_candidates)

    ss_results, ss_error = mcp.run_smart_search(
        "git worktree isolation", keyword_results=None, top_k=20
    )
    fr_results, fr_error = mcp.run_find_related(obs_id=1, top_k=20)
    assert ss_error is None and fr_error is None
    assert len(calls) == 2, f"both resolvers must read the pool once each: {calls}"
    assert {width for _, width in calls} == {20}, calls
    ids = [r["id"] for r in fr_results]
    assert 1 not in ids, "the observation itself must be excluded"
    sims = [r["similarity"] for r in fr_results]
    assert sims == sorted(sims, reverse=True), sims


def test_unknown_id_is_deliberately_quiet(mcp_with_semantic, capsys, tmp_path):
    """An unknown id is a normal empty result: no stderr line, no degraded flag.
    Silence is meaningful only because failures elsewhere are loud."""
    mcp, _ = mcp_with_semantic
    results, error = mcp.run_find_related(obs_id=999)
    assert error is None
    assert results == []
    captured = capsys.readouterr()
    assert captured.err == "", f"unknown id must stay quiet, got: {captured.err!r}"
    e = _last_event(tmp_path)
    assert e["degraded"] is False
    assert e["degraded_reason"] is None


@pytest.fixture
def no_deleted_at_db(tmp_path):
    """A store whose schema lost the deleted_at column the reads depend on."""
    db = tmp_path / "engram.db"
    conn = sqlite3.connect(db)
    conn.execute(
        "CREATE TABLE observations (id INTEGER PRIMARY KEY, title TEXT, "
        "content TEXT, created_at TEXT)"
    )
    conn.execute(
        "INSERT INTO observations VALUES "
        "(1, 'isolation', 'git worktree isolation notes', '2026-01-01')"
    )
    conn.commit()
    conn.close()
    return db


def _diagnosable_schema_failure(monkeypatch, mcp, capsys, tmp_path, db):
    monkeypatch.setenv("NAN_ENGRAM_DB", str(db))
    monkeypatch.setenv("NAN_TELEMETRY_PATH", str(tmp_path / "events.jsonl"))
    retriever = SmartRetrieval(provider=FakeSemanticProvider())
    monkeypatch.setattr(mcp, "get_smart_retrieval", lambda: retriever)

    results, error = mcp.run_find_related(obs_id=1)
    assert error is None
    assert results == [], "a broken read must degrade to [], never a raise"

    captured = capsys.readouterr()
    lines = [l for l in captured.err.splitlines() if l.strip()]
    assert len(lines) == 1, f"exactly one diagnostic line expected, got: {lines}"
    assert "find_related" in lines[0]

    e = _last_event(tmp_path)
    assert e["degraded"] is True
    assert e["degraded_reason"] == "engram_read_failed"


def test_sql_failure_inside_get_is_diagnosable(
    no_deleted_at_db, monkeypatch, capsys, tmp_path
):
    """Schema drift surfacing in get() must be logged and marked degraded."""
    import smart_retrieval_mcp as mcp
    _diagnosable_schema_failure(monkeypatch, mcp, capsys, tmp_path, no_deleted_at_db)


@pytest.fixture
def no_created_at_db(tmp_path):
    """A store whose schema lost created_at, which candidates() orders by."""
    db = tmp_path / "engram.db"
    conn = sqlite3.connect(db)
    conn.execute(
        "CREATE TABLE observations (id INTEGER PRIMARY KEY, title TEXT, "
        "content TEXT, deleted_at TEXT)"
    )
    conn.execute(
        "INSERT INTO observations VALUES "
        "(1, 'isolation', 'git worktree isolation notes', NULL)"
    )
    conn.commit()
    conn.close()
    return db


def test_sql_failure_inside_candidates_is_diagnosable(
    no_created_at_db, monkeypatch, capsys, tmp_path
):
    """Schema drift surfacing in the pool read must be logged and marked degraded."""
    import smart_retrieval_mcp as mcp
    _diagnosable_schema_failure(monkeypatch, mcp, capsys, tmp_path, no_created_at_db)


def test_provider_failure_is_diagnosable(mcp_with_semantic, monkeypatch, capsys, tmp_path):
    """A provider that dies inside embedding, with explicit content and corpus
    (so no Engram read is involved), returns [], logs once, and marks degraded."""
    mcp, _ = mcp_with_semantic

    class ExplodingProvider(FakeSemanticProvider):
        def embed(self, texts):
            raise RuntimeError("embeddings endpoint down")

    monkeypatch.setattr(
        mcp, "get_smart_retrieval", lambda: SmartRetrieval(provider=ExplodingProvider())
    )

    corpus = [{"id": 50, "title": "a", "content": "worktree isolation study"}]
    results, error = mcp.run_find_related(
        obs_id=1, content="git worktree isolation notes", corpus=corpus
    )
    assert error is None
    assert results == []

    captured = capsys.readouterr()
    lines = [l for l in captured.err.splitlines() if l.strip()]
    assert len(lines) == 1, f"exactly one diagnostic line expected, got: {lines}"
    assert "find_related" in lines[0]

    e = _last_event(tmp_path)
    assert e["degraded"] is True
    assert e["degraded_reason"] == "provider_error"



# ---------------------------------------------------------------------------
# T1 (S1, S3): every find_related call must leave an explainable diagnostic
# behind. The live log showed five find_related empties with n_corpus 0, no
# source and no reason — indistinguishable from a failed read. The reason
# vocabulary below is closed; the tests pin each branch to exactly one reason
# so a log reader can tell "nothing to compare against" from "the provider
# died".
# ---------------------------------------------------------------------------

class EmptyEmbedProvider(FakeSemanticProvider):
    """The embedding call succeeds and returns nothing at all."""

    def embed(self, texts):
        return []


class TargetOnlyEmbedProvider(Provider):
    """Embeds the target text only; every corpus text comes back unembedded."""

    def embed(self, texts):
        return [[1.0, 1.0] if "isolation" in t else [] for t in texts]

    def rerank(self, query, docs):
        return []

    def is_available(self):
        return True

    def name(self):
        return "target-only"


class ExplodingEmbedProvider(FakeSemanticProvider):
    def embed(self, texts):
        raise RuntimeError("embeddings endpoint down at api.nan.builders")


TARGET = "git worktree isolation notes"


def test_successful_call_records_no_reason():
    """reason None and provider_called True are the honest happy-path pair."""
    r = SmartRetrieval(provider=FakeSemanticProvider())
    corpus = [{"id": 2, "title": "b", "content": "worktree dataset isolation"}]
    results = r.find_related(obs_id=1, content=TARGET, corpus=corpus)
    assert results
    assert r.related_diagnostics == {
        "reason": None, "n_corpus": 1, "provider_called": True
    }


def test_content_unresolved_reason():
    r = SmartRetrieval(provider=FakeSemanticProvider())
    assert r.find_related(obs_id=1, content=None) == []
    assert r.related_diagnostics == {
        "reason": "content_unresolved", "n_corpus": 0, "provider_called": False
    }
    # n_corpus describes what was there to compare against, not what ran.
    corpus = [{"id": 2, "content": "worktree dataset isolation"}]
    assert r.find_related(obs_id=1, content=None, corpus=corpus) == []
    assert r.related_diagnostics["reason"] == "content_unresolved"
    assert r.related_diagnostics["n_corpus"] == 1


def test_keyword_provider_reason():
    """Semantic ranking is impossible: the reason is structural, not a failure."""
    r = SmartRetrieval(provider=KeywordProvider())
    corpus = [{"id": 2, "content": "test"}]
    assert r.find_related(obs_id=1, content="test", corpus=corpus) == []
    assert r.related_diagnostics == {
        "reason": "keyword_provider", "n_corpus": 1, "provider_called": False
    }


def test_no_candidates_reason():
    r = SmartRetrieval(provider=FakeSemanticProvider())
    assert r.find_related(obs_id=1, content=TARGET, corpus=[]) == []
    assert r.related_diagnostics["reason"] == "no_candidates"
    assert r.related_diagnostics["n_corpus"] == 0
    assert r.find_related(obs_id=1, content=TARGET, corpus=None) == []
    assert r.related_diagnostics["reason"] == "no_candidates"


def test_no_corpus_content_reason():
    """A corpus of rows with no content is not a corpus."""
    r = SmartRetrieval(provider=FakeSemanticProvider())
    corpus = [{"id": 2, "title": "empty"}, {"id": 3, "content": ""}]
    assert r.find_related(obs_id=1, content=TARGET, corpus=corpus) == []
    assert r.related_diagnostics["reason"] == "no_corpus_content"
    assert r.related_diagnostics["n_corpus"] == 2
    assert r.related_diagnostics["provider_called"] is True


def test_empty_target_embedding_reason():
    r = SmartRetrieval(provider=EmptyEmbedProvider())
    corpus = [{"id": 2, "content": "worktree dataset isolation"}]
    assert r.find_related(obs_id=1, content=TARGET, corpus=corpus) == []
    assert r.related_diagnostics["reason"] == "empty_target_embedding"
    assert r.related_diagnostics["provider_called"] is True


def test_empty_corpus_embedding_reason():
    r = SmartRetrieval(provider=TargetOnlyEmbedProvider())
    corpus = [
        {"id": 2, "content": "worktree dataset"},
        {"id": 3, "content": "cooking recipe"},
    ]
    assert r.find_related(obs_id=1, content=TARGET, corpus=corpus) == []
    assert r.related_diagnostics["reason"] == "empty_corpus_embedding"
    assert r.related_diagnostics["provider_called"] is True


def test_only_self_reason():
    r = SmartRetrieval(provider=FakeSemanticProvider())
    corpus = [{"id": 1, "content": TARGET}]
    assert r.find_related(obs_id=1, content=TARGET, corpus=corpus) == []
    assert r.related_diagnostics["reason"] == "only_self"
    assert r.related_diagnostics["n_corpus"] == 1


def test_provider_error_records_type_never_message():
    r = SmartRetrieval(provider=ExplodingEmbedProvider())
    corpus = [{"id": 2, "content": "worktree dataset isolation"}]
    assert r.find_related(obs_id=1, content=TARGET, corpus=corpus) == []
    d = r.related_diagnostics
    assert d["reason"] == "provider_error"
    assert d["error_type"] == "RuntimeError"
    assert d["provider_called"] is True
    assert "embeddings endpoint down" not in str(d), "the message must never be recorded"


def test_diagnostics_are_reset_on_every_call():
    r = SmartRetrieval(provider=FakeSemanticProvider())
    assert r.find_related(obs_id=1, content=None) == []
    assert r.related_diagnostics["reason"] == "content_unresolved"
    corpus = [{"id": 2, "title": "b", "content": "worktree dataset isolation"}]
    assert r.find_related(obs_id=1, content=TARGET, corpus=corpus)
    assert r.related_diagnostics["reason"] is None
    assert "error_type" not in r.related_diagnostics


# --- the reason reaches the telemetry event, and source is always a string ---

def test_empty_event_carries_empty_reason_and_a_string_source(mcp_with_semantic, monkeypatch, tmp_path):
    mcp, _ = mcp_with_semantic
    monkeypatch.setattr(
        mcp, "get_smart_retrieval", lambda: SmartRetrieval(provider=KeywordProvider())
    )
    results, error = mcp.run_find_related(obs_id=1)
    assert error is None and results == []
    e = _last_event(tmp_path)
    assert e["n_results"] == 0
    assert e["empty_reason"] == "keyword_provider"
    assert isinstance(e["source"], str)
    assert e["source"] == "none"


def test_successful_event_has_no_empty_reason(mcp_with_semantic, tmp_path):
    """Additive field: a non-empty result must not carry empty_reason at all."""
    mcp, _ = mcp_with_semantic
    results, error = mcp.run_find_related(obs_id=1)
    assert error is None and results
    e = _last_event(tmp_path)
    assert "empty_reason" not in e
    assert e["source"] == "engram_db"


def test_empty_reason_no_candidates_after_a_fetched_empty_pool(
    mcp_with_semantic, monkeypatch, tmp_path
):
    mcp, _ = mcp_with_semantic
    monkeypatch.setattr(EngramSource, "candidates", lambda self, query, top_k=10: [])
    results, error = mcp.run_find_related(obs_id=1)
    assert error is None and results == []
    e = _last_event(tmp_path)
    assert e["empty_reason"] == "no_candidates"
    assert e["source"] == "engram_db"
    assert isinstance(e["source"], str)


def test_empty_reason_and_degraded_reason_are_different_axes(
    mcp_with_semantic, monkeypatch, tmp_path
):
    """S3: an unavailable store now says both why it was empty and that it failed."""
    mcp, _ = mcp_with_semantic
    monkeypatch.setattr(EngramSource, "is_available", lambda self: False)
    results, error = mcp.run_find_related(obs_id=1)
    assert error is None and results == []
    e = _last_event(tmp_path)
    assert e["empty_reason"] == "content_unresolved"
    assert e["degraded_reason"] == "engram_unavailable"
    assert e["source"] == "none"


# ---------------------------------------------------------------------------
# D3/D4: a caller asking for zero results is an explainable empty, not a
# provider failure, and the reason vocabulary is enforced rather than merely
# documented. The pre-fix wrapper guessed "rankable inputs produced nothing, so
# the provider must have died" and reported a false provider_error.
# ---------------------------------------------------------------------------

def test_related_reasons_is_a_closed_nine_member_vocabulary():
    """The ninth member is added without renaming or reordering the other eight."""
    assert SmartRetrieval.RELATED_REASONS == (
        "content_unresolved",
        "keyword_provider",
        "no_candidates",
        "no_corpus_content",
        "empty_target_embedding",
        "empty_corpus_embedding",
        "only_self",
        "provider_error",
        "top_k_zero",
    )


def test_top_k_zero_never_calls_the_provider():
    """top_k below 1 is decided before any embedding: nothing was attempted."""

    class CountingProvider(FakeSemanticProvider):
        def __init__(self):
            self.embed_calls = []

        def embed(self, texts):
            self.embed_calls.append(list(texts))
            return super().embed(texts)

    provider = CountingProvider()
    r = SmartRetrieval(provider=provider)
    corpus = [{"id": 2, "title": "b", "content": "worktree dataset isolation"}]
    assert r.find_related(obs_id=1, content=TARGET, corpus=corpus, top_k=0) == []
    assert provider.embed_calls == [], "no provider call may happen for top_k=0"
    assert r.related_diagnostics == {
        "reason": "top_k_zero", "n_corpus": 1, "provider_called": False
    }
    # Negative widths mean the same thing; the contract is "below 1".
    assert r.find_related(obs_id=1, content=TARGET, corpus=corpus, top_k=-3) == []
    assert r.related_diagnostics["reason"] == "top_k_zero"


def test_top_k_zero_is_not_a_degraded_provider_failure(
    mcp_with_semantic, capsys, tmp_path
):
    """The verifier's reproduction: rankable inputs, top_k=0, and nothing failed."""
    mcp, retriever = mcp_with_semantic
    corpus = [
        {"id": 50, "title": "a", "content": "worktree isolation study"},
        {"id": 51, "title": "b", "content": "unrelated cooking recipe"},
    ]
    results, error = mcp.run_find_related(
        obs_id=1, content=TARGET, corpus=corpus, top_k=0
    )
    assert results == []
    assert error is None
    assert retriever.related_diagnostics["reason"] == "top_k_zero"
    assert retriever.related_diagnostics["provider_called"] is False

    e = _last_event(tmp_path)
    assert e["n_results"] == 0
    assert e["empty_reason"] == "top_k_zero"
    assert e["degraded"] is False
    assert e["degraded_reason"] is None
    assert e["degraded_reason"] != "provider_error"

    captured = capsys.readouterr()
    assert captured.err == "", (
        f"a caller-requested empty must be quiet, got: {captured.err!r}"
    )


def test_genuine_provider_failure_still_degrades(
    mcp_with_semantic, monkeypatch, capsys, tmp_path
):
    """The fix must not be 'never degrade': a dead provider is still provider_error."""
    mcp, _ = mcp_with_semantic
    monkeypatch.setattr(
        mcp, "get_smart_retrieval",
        lambda: SmartRetrieval(provider=ExplodingEmbedProvider()),
    )
    corpus = [{"id": 50, "title": "a", "content": "worktree isolation study"}]
    results, error = mcp.run_find_related(obs_id=1, content=TARGET, corpus=corpus)
    assert results == []
    assert error is None

    e = _last_event(tmp_path)
    assert e["empty_reason"] == "provider_error"
    assert e["degraded"] is True
    assert e["degraded_reason"] == "provider_error"

    lines = [l for l in capsys.readouterr().err.splitlines() if l.strip()]
    assert len(lines) == 1, f"exactly one diagnostic line expected, got: {lines}"
    assert "find_related" in lines[0]
    assert "RuntimeError" in lines[0], "the type must be named, never the message"


def test_empty_rejects_an_invented_reason():
    """D4: the closed vocabulary is enforced, so no branch can invent a reason."""
    r = SmartRetrieval(provider=FakeSemanticProvider())
    r.related_diagnostics = {"reason": None, "n_corpus": 0, "provider_called": False}
    with pytest.raises(ValueError, match="not_a_real_reason"):
        r._empty("not_a_real_reason")
    assert r.related_diagnostics["reason"] is None, (
        "a rejected reason must not be recorded"
    )
