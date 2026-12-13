"""Losing the semantic provider must never look like a healthy run.

The project rule is NaN always. Before this contract, a run that could not reach
a semantic provider returned keyword scores with ``tier: keyword`` and no
degradation marker at all, so telemetry reported ``degraded: 0.0%`` and
``top_score`` in the raw-term-count scale (0..8) as if it were a relevance
score. These tests pin the two halves of the rule: an automatic fallback is
marked, an explicitly requested keyword provider is not.
"""

import os
import sys

sys.path.insert(
    0,
    os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "src"),
)

import smart_retrieval as sr  # noqa: E402

CANDIDATES = [{"id": 1, "keyword_score": 3.0, "content": "worktree cleanup notes"}]


def test_auto_fallback_to_keyword_is_marked_as_degraded(monkeypatch):
    """No semantic provider available and none requested: every result says why."""
    monkeypatch.setattr(sr.NaNProvider, "is_available", lambda self: False)

    retriever = sr.SmartRetrieval()
    results = retriever.smart_search("worktree", keyword_results=list(CANDIDATES))

    assert len(results) == 1
    assert results[0]["provider"] == "keyword"
    assert results[0]["tier"] == "keyword"
    assert results[0]["degraded_reason"] == "no_semantic_provider"


def test_explicit_keyword_provider_is_not_marked_as_degraded():
    """NAN_PROVIDER=keyword is a choice, so asking for it is not a degradation."""
    retriever = sr.SmartRetrieval(provider=sr.KeywordProvider())
    results = retriever.smart_search("worktree", keyword_results=list(CANDIDATES))

    assert len(results) == 1
    assert results[0]["provider"] == "keyword"
    assert "degraded_reason" not in results[0]
