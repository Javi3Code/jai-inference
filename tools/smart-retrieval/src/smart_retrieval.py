"""
Smart retrieval — surgical enhancement of Engram memory search.
"""

import math
import os
from typing import Any, Dict, List, Optional

from providers import Provider, NaNProvider, KeywordProvider, OpenAIProvider
from stores import EmbeddingStore, RerankStore, resolve_rerank_cache_path
from fusion import RRFFusion, WeightedFusion
from tiering import tiers
from memory import MemoryFactors
from sources import EngramSource

__all__ = ["SmartRetrieval", "NaNProvider", "KeywordProvider", "OpenAIProvider", "Provider"]


class SmartRetrieval:
    """
    Main class. Two components: smart_search and find_related.
    
    Uses embeddings and reranking to enhance keyword search results.
    Provides graceful fallback to KeywordProvider if semantic provider is unavailable.
    """

    def __init__(
        self, 
        provider: Optional[Provider] = None,
        fusion: Optional[Any] = None,
        store: Optional[EmbeddingStore] = None,
        rerank_store: Optional[RerankStore] = None,
        rerank_depth: int = 20,
        top_k: int = 10,
        memory_factors: Optional[MemoryFactors] = None,
        smart_threshold: float = 0.6,
        soft_threshold: float = 0.3
    ):
        """
        Args:
            provider: Provider instance. If None, tries NaNProvider first,
                     falls back to KeywordProvider automatically.
            fusion: Fusion strategy. Defaults to WeightedFusion (0.6 cosine + 0.4 rerank).
                RRF is available and measured, but it lost badly on this corpus
                (recall@1 0.073 vs 0.507): it discards the score magnitudes that
                carry the signal at 70 documents. See bench/results/fusion_comparison.md.
            store: EmbeddingStore for caching.
            rerank_store: RerankStore for caching rerank scores. When omitted it
                follows the embedding cache: ``NAN_RERANK_CACHE_PATH`` wins, and
                otherwise the scores live next to the embeddings (in memory when
                that store is in memory), so one configuration and the same ``-``
                / ``off`` tokens govern both.
            rerank_depth: How many docs to send to reranker.
            top_k: Max number of results to return.
            memory_factors: For recency/trust boosting.
            smart_threshold: DEPRECATED and unused. Kept only so existing callers keep
                working. Tier assignment is now derived from the per-query score
                distribution in ``tiering.tiers`` -- a fixed absolute cut was the
                documented failure mode this replaced.
            soft_threshold: DEPRECATED and unused, for the same reason.
        """
        # Set by _auto_select_provider() when it could not get a semantic
        # provider and had to settle for keyword ranking. Explicitly requested
        # providers (NAN_PROVIDER=keyword) are a choice, not a degradation.
        self._auto_fallback_reason: Optional[str] = None
        # Filled by find_related() on every exit path: an empty return must be
        # explainable, because "[] with no reason" is indistinguishable from a
        # failed read in the telemetry log. Keys: reason, n_corpus,
        # provider_called (+ error_type for provider_error).
        self.related_diagnostics: Dict[str, Any] = {}
        self.provider = provider or self._auto_select_provider()
        self.fusion = fusion or WeightedFusion()
        self.store = store or EmbeddingStore()
        self.rerank_store = (
            rerank_store
            if rerank_store is not None
            else RerankStore(
                cache_path=resolve_rerank_cache_path(
                    os.environ.get("NAN_RERANK_CACHE_PATH"),
                    embedding_cache_path=getattr(self.store, "cache_path", None),
                )
            )
        )
        self.rerank_depth = rerank_depth
        self.top_k = top_k
        self.memory_factors = memory_factors or MemoryFactors()
        self.smart_threshold = smart_threshold
        self.soft_threshold = soft_threshold
        
        # Stats for degradation tracking
        self._degraded_count = 0
        self._total_calls = 0

    def _auto_select_provider(self) -> Provider:
        """Pick best available provider automatically.

        Falling back to keyword ranking is recorded in ``_auto_fallback_reason``
        instead of passing silently: without it a keyword-only run looked
        identical to a healthy semantic run (0 ms latency, ``tier: keyword``,
        ``degraded: 0.0%``) while reporting raw term counts as ``top_score``.
        The project rule is NaN always, so losing it must be visible.
        """
        nan = NaNProvider()
        if nan.is_available():
            return nan
        self._auto_fallback_reason = "no_semantic_provider"
        return KeywordProvider()

    def _cosine_similarity(self, v1: List[float], v2: List[float]) -> float:
        if len(v1) != len(v2) or not v1:
            return 0.0
        
        dot_product = sum(a * b for a, b in zip(v1, v2))
        norm_a = math.sqrt(sum(a * a for a in v1))
        norm_b = math.sqrt(sum(b * b for b in v2))
        
        if norm_a == 0 or norm_b == 0:
            return 0.0
        return max(0.0, min(1.0, dot_product / (norm_a * norm_b)))

    def _apply_contract_keys(self, r: Dict[str, Any]) -> Dict[str, Any]:
        """Ensures every result dict carries all required keys."""
        new_r = r.copy()
        
        defaults = {
            "id": None,
            "title": "",
            "content": "",
            "keyword_score": 0.0,
            "semantic_score": 0.0,
            "rerank_score": 0.0,
            "fusion_score": 0.0,
            "hybrid_score": 0.0,
            "provider": "",
            "tier": "",
        }
        for k, v in defaults.items():
            if k not in new_r:
                new_r[k] = v
        
        # Ensure numeric types are correct
        new_r["keyword_score"] = float(new_r["keyword_score"])
        new_r["semantic_score"] = float(new_r["semantic_score"])
        new_r["rerank_score"] = float(new_r["rerank_score"])
        new_r["fusion_score"] = float(new_r["fusion_score"])
        new_r["hybrid_score"] = float(new_r["hybrid_score"])
        
        return new_r

    def smart_search(
        self, 
        query: str, 
        keyword_results: Optional[List[Dict[str, Any]]] = None, 
        top_k: Optional[int] = None
    ) -> List[Dict[str, Any]]:
        """
        Enhanced search combining keyword + semantic results.
        """
        self._total_calls += 1
        k_top = top_k or self.top_k

        if not keyword_results:
            return []

        # If provider is KeywordProvider, we just rank the results (already keyword-scored)
        if isinstance(self.provider, KeywordProvider):
            ranked = []
            for r in keyword_results:
                new_r = self._apply_contract_keys(r)
                new_r["provider"] = self.provider.name()
                new_r["tier"] = "keyword"
                new_r["hybrid_score"] = new_r["keyword_score"]
                new_r["fusion_score"] = new_r["hybrid_score"]
                if self._auto_fallback_reason:
                    new_r["degraded_reason"] = self._auto_fallback_reason
                ranked.append(new_r)
            
            ranked.sort(key=lambda r: r["keyword_score"], reverse=True)
            return ranked[:k_top]

        # Attempt semantic enhancement
        try:
            contents = [r.get("content", "") for r in keyword_results]
            if not contents:
                return [self._apply_contract_keys(r) for r in keyword_results]

            # 1. Embed query and docs. The roles are stated, not implied: the
            # query carries the task (and therefore the query-side instruction
            # when one is configured), the candidates carry content. Annotating
            # the documents too would erase the asymmetry the instruction exists
            # to create.
            query_vecs = self.store.vectors(self.provider, [query], role="query")
            if not query_vecs:
                return [self._apply_contract_keys(r) for r in keyword_results]
            query_vec = query_vecs[0]

            doc_vecs = self.store.vectors(self.provider, contents, role="document")
            if not doc_vecs:
                return [self._apply_contract_keys(r) for r in keyword_results]

            # 2. Rerank only the HEAD of the first stage, chosen by first-stage
            # relevance. Selecting `range(rerank_depth)` reranked the first N in
            # arrival order: with 70 candidates every document past that window was
            # pinned at rerank 0.0 no matter how relevant, which silently penalised
            # most of the corpus and cost ~0.4 recall@1 against the same fusion
            # computed over the full pool.
            keyword_scores = [float(r.get("keyword_score", 0.0)) for r in keyword_results]
            semantic_scores = [
                self._cosine_similarity(query_vec, doc_vecs[i])
                for i in range(len(keyword_results))
            ]
            prelim = [0.5 * k + 0.5 * s for k, s in zip(keyword_scores, semantic_scores)]
            depth = max(1, min(len(contents), int(self.rerank_depth)))
            subset_indices = sorted(
                range(len(prelim)), key=lambda i: prelim[i], reverse=True
            )[:depth]

            rerank_map: Dict[int, float] = {}
            subset_contents = [contents[i] for i in subset_indices]
            if subset_contents:
                # The one ranking rerank in the module. It goes through the
                # score cache: the endpoint can only move a number by being
                # asked a different question, and every such difference is in
                # the key (endpoint, model, query, every document's content).
                rerank_results = self.rerank_store.scores(
                    self.provider, query, subset_contents
                )
                for item in rerank_results:
                    rerank_map[subset_indices[item["index"]]] = item["score"]

            rerank_scores = [rerank_map.get(i, 0.0) for i in range(len(keyword_results))]

            # 4. Fusion
            fusion_scores = self.fusion.fuse(keyword_scores, semantic_scores, rerank_scores)

            # 5. Apply Memory Factors and compute boosted hybrid scores
            boosted_scores = []
            for i, r in enumerate(keyword_results):
                boost = self.memory_factors.boost(r)
                boosted_scores.append(fusion_scores[i] * boost)

            # 6. Tiers
            all_tiers = tiers(boosted_scores)

            # 7. Construct final results
            enhanced_results = []
            for i, r in enumerate(keyword_results):
                new_r = self._apply_contract_keys(r)
                new_r["provider"] = self.provider.name()
                new_r["semantic_score"] = semantic_scores[i]
                new_r["rerank_score"] = rerank_scores[i]
                # hybrid_score is the documented ordering key and equals fusion_score;
                # keeping the raw fusion here made the two diverge whenever
                # MemoryFactors applied a boost.
                new_r["fusion_score"] = boosted_scores[i]
                new_r["hybrid_score"] = boosted_scores[i]
                new_r["tier"] = all_tiers[i]
                enhanced_results.append(new_r)

            enhanced_results.sort(key=lambda x: x["hybrid_score"], reverse=True)
            return enhanced_results[:k_top]

        except Exception as e:
            self._degraded_count += 1
            return [
                self._apply_contract_keys({
                    **r,
                    "provider": self.provider.name(),
                    "tier": "keyword",
                    "semantic_score": 0.0,
                    "rerank_score": 0.0,
                    "hybrid_score": float(r.get("keyword_score", 0.0)),
                    "degraded_reason": type(e).__name__,
                })
                for r in keyword_results
            ]

    # The closed reason vocabulary find_related() reports. Anything outside it
    # would make the log unqueryable, so new branches must reuse a name here.
    RELATED_REASONS = (
        "content_unresolved",
        "keyword_provider",
        "no_candidates",
        "no_corpus_content",
        "empty_target_embedding",
        "empty_corpus_embedding",
        "only_self",
        "provider_error",
        # A caller asking for zero results is an explainable empty, never a
        # provider failure: nothing was attempted, so nothing can have broken.
        "top_k_zero",
    )

    def _empty(
        self, reason: str, error_type: Optional[str] = None
    ) -> List[Dict[str, Any]]:
        """Record *why* find_related() is returning nothing, then return [].

        The reason vocabulary is closed: a name outside ``RELATED_REASONS``
        would make the log unqueryable, so inventing one is a programming error
        that fails loudly here instead of becoming a silently new log value.
        """
        if reason not in self.RELATED_REASONS:
            raise ValueError(
                f"unknown find_related empty reason {reason!r}; "
                f"expected one of {', '.join(self.RELATED_REASONS)}"
            )
        self.related_diagnostics["reason"] = reason
        if error_type is not None:
            # The type name identifies the failure; the message may carry
            # endpoints, payloads or credentials and must never be stored.
            self.related_diagnostics["error_type"] = error_type
        return []

    def find_related(
        self, 
        obs_id: int, 
        content: Optional[str] = None, 
        corpus: Optional[List[Dict[str, Any]]] = None, 
        top_k: int = 5
    ) -> List[Dict[str, Any]]:
        """
        Auto-discover semantically related memories.

        Every exit path leaves ``related_diagnostics`` filled (see
        ``_empty``), so a caller can record *why* the result was empty
        instead of guessing. The return contract is unchanged: an empty list.
        """
        self.related_diagnostics = {
            "reason": None,
            "n_corpus": len(corpus) if corpus else 0,
            "provider_called": False,
        }

        # A width below 1 is a caller choice, decided before any provider is
        # touched: reporting it as provider_error invented a failure that never
        # happened and hid the real reason from the telemetry log.
        if top_k < 1:
            return self._empty("top_k_zero")

        # A KeywordProvider can never rank a semantic neighbourhood, and there
        # is nothing to embed without content: both are structural, not failures.
        if isinstance(self.provider, KeywordProvider):
            return self._empty("keyword_provider")
        if content is None:
            return self._empty("content_unresolved")

        try:
            # Past this point a provider call is attempted, successful or not.
            self.related_diagnostics["provider_called"] = True
            # What the caller is looking *for*: a query, so it gets the task
            # instruction, while the corpus below stays documents.
            target_vecs = self.store.vectors(self.provider, [content], role="query")
            if not target_vecs or not target_vecs[0]:
                return self._empty("empty_target_embedding")
            target_vec = target_vecs[0]

            corpus_contents = [r.get("content", "") for r in corpus] if corpus else []
            if not corpus_contents:
                return self._empty("no_candidates")
            if not any(corpus_contents):
                return self._empty("no_corpus_content")

            corpus_vecs = self.store.vectors(
                self.provider, corpus_contents, role="document"
            )
            # An all-empty corpus embedding ranks nothing: reporting it as a
            # neighbourhood of 0.0 similarities would invent a result.
            if not corpus_vecs or all(not vec for vec in corpus_vecs):
                return self._empty("empty_corpus_embedding")

            related = []
            for i, r in enumerate(corpus):
                if r.get("id") == obs_id:
                    continue
                
                sim = self._cosine_similarity(target_vec, corpus_vecs[i])
                related.append({
                    "id": r.get("id"),
                    "title": r.get("title", ""),
                    "content": r.get("content", ""),
                    "similarity": sim
                })

            if not related:
                # Every candidate was the observation itself.
                return self._empty("only_self")

            related.sort(key=lambda x: x["similarity"], reverse=True)
            return related[:top_k]

        except Exception as e:
            return self._empty("provider_error", type(e).__name__)

    def stats(self) -> Dict[str, Any]:
        return {
            "total_calls": self._total_calls,
            "degraded_count": self._degraded_count,
            "degradation_rate": self._degraded_count / self._total_calls if self._total_calls > 0 else 0.0
        }
