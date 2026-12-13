"""
Tests for smart retrieval — must work with KeywordProvider (no NaN needed).
"""

import pytest
import os
import sys

# Add src to sys.path so we can import modules directly
sys.path.append(os.path.abspath("src"))

from smart_retrieval import SmartRetrieval, NaNProvider, KeywordProvider, OpenAIProvider, Provider
from providers import Provider as ProviderBase
from fusion import RRFFusion, WeightedFusion
from stores import EmbeddingStore
from tiering import tiers
from memory import MemoryFactors
from sources import EngramSource

import math
from unittest.mock import MagicMock, patch


def test_import_path():
    """Test that the single-import path works as requested."""
    from smart_retrieval import SmartRetrieval, NaNProvider, KeywordProvider, OpenAIProvider, Provider
    assert SmartRetrieval is SmartRetrieval
    assert NaNProvider is NaNProvider
    assert KeywordProvider is KeywordProvider
    assert OpenAIProvider is OpenAIProvider
    assert Provider is Provider


def test_keyword_provider_always_available():
    provider = KeywordProvider()
    assert provider.is_available() is True
    assert provider.name() == "keyword"


def test_keyword_provider_embed():
    provider = KeywordProvider()
    vecs = provider.embed(["hello world", "goodbye world"])
    assert len(vecs) == 2
    assert len(vecs[0]) == 4096


def test_smart_search_keyword_fallback():
    """smart_search must work without NaN API key."""
    retriever = SmartRetrieval(provider=KeywordProvider())
    
    keyword_results = [
        {"id": 1, "title": "T1", "content": "hello world", "keyword_score": 0.8},
        {"id": 2, "title": "T2", "content": "goodbye moon", "keyword_score": 0.5},
    ]
    
    results = retriever.smart_search("hello world", keyword_results=keyword_results)
    
    assert len(results) == 2
    assert results[0]["id"] == 1
    assert results[0]["keyword_score"] == 0.8


def test_smart_search_calibration_with_real_measured_numbers():
    """
    Regression guard for the calibration decision.
    Tests that hybrid scoring correctly handles the bimodal rerank scores.
    """
    mock_provider = MagicMock(spec=ProviderBase)
    mock_provider.is_available.return_value = True
    mock_provider.name.return_value = "nan"
    
    # Mock embeddings (cosine similarity)
    # Query vec is [1, 0], Doc vecs are:
    # 1. [1, 0] (sim 1.0)
    # 2. [0.8, 0.6] (sim 0.8)
    # 3. [0.4, 0.9] (sim 0.4)
    # 4. [0.3, 0.1] (sim 0.3)
    def side_effect_embed(texts):
        if len(texts) == 1: # query
            return [[1.0, 0.0]]
        return [[1.0, 0.0], [0.8, 0.6], [0.4, 0.9], [0.3, 0.9]]
    
    mock_provider.embed.side_effect = side_effect_embed
    
    # Mock rerank (bimodal)
    # index 0: 0.97 (identical)
    # index 1: 0.91 (clear match)
    # index 2: 0.0000034 (unrelated)
    # index 3: 0.000003 (unrelated)
    mock_provider.rerank.return_value = [
        {"index": 0, "score": 0.97},
        {"index": 1, "score": 0.91},
        {"index": 2, "score": 0.0000034},
        {"index": 3, "score": 0.000003},
    ]
    
    retriever = SmartRetrieval(provider=mock_provider, fusion=WeightedFusion(w_semantic=0.6, w_rerank=0.4), smart_threshold=0.6, soft_threshold=0.3)
    
    keyword_results = [
        {"id": 0, "content": "A", "keyword_score": 0.5},
        {"id": 1, "content": "B", "keyword_score": 0.5},
        {"id": 2, "content": "C", "keyword_score": 0.5},
        {"id": 3, "content": "D", "keyword_score": 0.5},
    ]
    
    results = retriever.smart_search("query", keyword_results=keyword_results)
    
    # Hybrid calculation check (cosine normalizes, so the vectors encode DIRECTION):
    # cos([1,0],[1.0,0.0]) = 1.000 | [0.8,0.6] = 0.800 | [0.4,0.9] = 0.406 | [0.3,0.9] = 0.316
    # 0: 0.6*1.000 + 0.4*0.97      = 0.988 (smart)
    # 1: 0.6*0.800 + 0.4*0.91      = 0.844 (smart)
    # 2: 0.6*0.406 + 0.4*0.0000034 = 0.244 (weak)
    # 3: 0.6*0.316 + 0.4*0.000003  = 0.190 (weak)
    
    # Verify sorting order: [0, 1, 2, 3]
    assert results[0]["id"] == 0
    assert results[0]["tier"] == "smart"
    assert results[1]["id"] == 1
    assert results[1]["tier"] == "soft"
    # Since we sorted by hybrid_score (0.24 vs 0.18), results[2] should be id 2
    assert results[2]["id"] == 2
    assert results[2]["tier"] == "weak"
    assert results[3]["id"] == 3
    assert results[3]["tier"] == "weak"


def test_find_related_empty_when_nothing_related():
    """find_related should return [] when no semantic match found or no corpus."""
    retriever = SmartRetrieval(provider=KeywordProvider())
    
    # content is None
    assert retriever.find_related(obs_id=1, content=None) == []
    
    # corpus is None
    assert retriever.find_related(obs_id=1, content="test", corpus=None) == []
    
    # provider is KeywordProvider
    assert retriever.find_related(obs_id=1, content="test", corpus=[{"id": 2, "content": "test"}]) == []


def test_find_related_empty_when_unavailable():
    """find_related returns [] (not error) when NaN unavailable."""
    # Force KeywordProvider
    retriever = SmartRetrieval(provider=KeywordProvider())
    related = retriever.find_related(obs_id=999, content="some content", corpus=[{"id": 1, "content": "something"}])
    assert related == []


def test_smart_retrieval_auto_select_nan_fails():
    """Test auto-select when NaN is unavailable."""
    with patch.object(NaNProvider, 'is_available', return_value=False):
        retriever = SmartRetrieval()
        assert isinstance(retriever.provider, KeywordProvider)


def test_smart_retrieval_auto_select_nan_works():
    """Test auto-select when NaN is available."""
    with patch.object(NaNProvider, 'is_available', return_value=True):
        retriever = SmartRetrieval()
        assert isinstance(retriever.provider, NaNProvider)


def test_smart_search_empty_input():
    retriever = SmartRetrieval(provider=KeywordProvider())
    assert retriever.smart_search("query", keyword_results=None) == []
    assert retriever.smart_search("query", keyword_results=[]) == []

def test_find_related_no_self():
    """find_related should not return the original observation itself."""
    mock_provider = MagicMock(spec=ProviderBase)
    mock_provider.is_available.return_value = True
    mock_provider.name.return_value = "mock"
    mock_provider.embed.return_value = [[1.0]*4096, [1.0]*4096]
    mock_provider.rerank.return_value = []
    
    retriever = SmartRetrieval(provider=mock_provider)
    corpus = [
        {"id": 1, "title": "Self", "content": "same"},
        {"id": 2, "title": "Other", "content": "different"},
    ]
    
    related = retriever.find_related(obs_id=1, content="same", corpus=corpus)
    
    # Only ID 2 should be returned
    assert len(related) == 1
    assert related[0]["id"] == 2


CONTRACT_KEYS = {
    "id", "title", "content", "keyword_score",
    "semantic_score", "rerank_score", "hybrid_score", "provider", "tier",
}


def test_result_contract_holds_in_keyword_branch():
    """Every documented key must exist even on the pure fallback path.

    The README tells users to print r["hybrid_score"]; if the fallback branch
    omitted it, a user with no API key would get a KeyError -- the one path that
    is supposed to never fail.
    """
    retriever = SmartRetrieval(provider=KeywordProvider())
    candidates = [
        {"id": 1, "title": "a", "content": "a", "keyword_score": 0.9},
        {"id": 2, "title": "b", "content": "b", "keyword_score": 0.4},
    ]

    results = retriever.smart_search("a", keyword_results=candidates)

    assert len(results) == 2
    for r in results:
        missing = CONTRACT_KEYS - set(r)
        assert not missing, f"missing contract keys in fallback branch: {missing}"
        assert r["tier"] == "keyword"
        assert r["provider"] == "keyword"
    assert results[0]["hybrid_score"] == 0.9
    assert results[0]["id"] == 1


def test_result_contract_holds_in_semantic_branch():
    mock_provider = MagicMock(spec=ProviderBase)
    mock_provider.is_available.return_value = True
    mock_provider.name.return_value = "mock"
    mock_provider.embed.side_effect = lambda texts: (
        [[1.0, 0.0]] if texts == ["q"] else [[1.0, 0.0], [0.0, 1.0]]
    )
    mock_provider.rerank.return_value = [
        {"index": 0, "score": 0.95},
        {"index": 1, "score": 0.01},
    ]

    retriever = SmartRetrieval(provider=mock_provider)
    candidates = [
        {"id": 1, "title": "a", "content": "a", "keyword_score": 0.2},
        {"id": 2, "title": "b", "content": "b", "keyword_score": 0.2},
    ]

    results = retriever.smart_search("q", keyword_results=candidates)

    assert results
    for r in results:
        missing = CONTRACT_KEYS - set(r)
        assert not missing, f"missing contract keys in semantic branch: {missing}"
        assert r["provider"] == "mock"
        assert r["tier"] in {"smart", "soft", "weak"}
    # cosine sim 1.0 dominates: the semantically aligned candidate wins despite equal keyword scores
    assert results[0]["id"] == 1
    assert results[0]["tier"] == "smart"


def test_caller_dicts_are_not_mutated():
    """Two arms must be able to share one candidate list without cross-contamination."""
    mock_provider = MagicMock(spec=ProviderBase)
    mock_provider.is_available.return_value = True
    mock_provider.name.return_value = "mock"
    mock_provider.embed.side_effect = lambda texts: (
        [[1.0, 0.0]] if texts == ["q"] else [[1.0, 0.0]]
    )
    mock_provider.rerank.return_value = [{"index": 0, "score": 0.9}]

    candidates = [{"id": 1, "title": "a", "content": "a", "keyword_score": 0.5}]
    snapshot = dict(candidates[0])

    SmartRetrieval(provider=mock_provider).smart_search("q", keyword_results=candidates)
    SmartRetrieval(provider=KeywordProvider()).smart_search("q", keyword_results=candidates)

    assert candidates[0] == snapshot, "smart_search must not write into the caller's dicts"


def test_keyword_branch_actually_ranks():
    """The fallback must SORT by keyword score, not echo the caller's order.

    Regression guard for a real defect: an earlier version returned
    `[..for r in keyword_results][:top_k]`, so the keyword path silently
    stopped ranking while still returning plausible-looking output. The
    benchmark caught it as recall@1 collapsing from 0.354 to 0.083.
    """
    retriever = SmartRetrieval(provider=KeywordProvider())
    worst_first = [
        {"id": 1, "title": "a", "content": "a", "keyword_score": 0.1},
        {"id": 2, "title": "b", "content": "b", "keyword_score": 0.5},
        {"id": 3, "title": "c", "content": "c", "keyword_score": 0.9},
    ]

    results = retriever.smart_search("q", keyword_results=worst_first, top_k=2)

    assert [r["id"] for r in results] == [3, 2], f"fallback did not rank: got {results}"
    assert results[0]["hybrid_score"] == 0.9


def test_degradation_path_keeps_full_contract():
    """R3-002: when the provider blows up, the fallback must still honour the schema."""
    mock_provider = MagicMock(spec=ProviderBase)
    mock_provider.is_available.return_value = True
    mock_provider.name.return_value = "mock"
    mock_provider.embed.side_effect = RuntimeError("endpoint down")

    candidates = [{"id": 7, "title": "t", "content": "c", "keyword_score": 0.4}]
    results = SmartRetrieval(provider=mock_provider).smart_search("q", keyword_results=candidates)

    assert len(results) == 1
    missing = CONTRACT_KEYS - set(results[0])
    assert not missing, f"degraded path dropped contract keys: {missing}"
    assert results[0]["tier"] == "keyword"
    assert results[0]["degraded_reason"] == "RuntimeError"
