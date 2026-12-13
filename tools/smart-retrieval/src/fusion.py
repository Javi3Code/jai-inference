from typing import List, Any
from gating import should_use_semantics

class RRFFusion:
    """
    Reciprocal Rank Fusion. 
    Ranks only, avoids comparing different magnitude scales.
    """

    def __init__(self, k: int = 60):
        self.k = k

    def fuse(self, keyword_scores: List[float], semantic_scores: List[float], rerank_scores: List[float]) -> List[float]:
        """
        Returns RRF scores. Note: RRF is rank-based.
        """
        n = len(keyword_scores)
        if n == 0:
            return []

        def get_ranks(scores: List[float]) -> List[float]:
            if not scores:
                return [float('inf')] * n
            sorted_indices = sorted(range(len(scores)), key=lambda i: scores[i], reverse=True)
            ranks = [0.0] * len(scores)
            for rank, idx in enumerate(sorted_indices, start=1):
                ranks[idx] = rank
            return ranks

        k_ranks = get_ranks(keyword_scores)
        s_ranks = get_ranks(semantic_scores)
        r_ranks = get_ranks(rerank_scores)

        fused_scores = []
        for i in range(n):
            score = 0.0
            if k_ranks[i] != float('inf'):
                score += 1.0 / (self.k + k_ranks[i])
            if s_ranks[i] != float('inf'):
                score += 1.0 / (self.k + s_ranks[i])
            if r_ranks[i] != float('inf'):
                score += 1.0 / (self.k + r_ranks[i])
            fused_scores.append(score)
        
        return fused_scores

    def name(self) -> str:
        return f"RRF(k={self.k})"


class WeightedFusion:
    """
    Weighted sum of scores.
    """

    def __init__(self, w_keyword: float = 0.2, w_semantic: float = 0.5, w_rerank: float = 0.3):
        self.w_keyword = w_keyword
        self.w_semantic = w_semantic
        self.w_rerank = w_rerank

    def fuse(self, keyword_scores: List[float], semantic_scores: List[float], rerank_scores: List[float]) -> List[float]:
        return [
            (self.w_keyword * k) + (self.w_semantic * s) + (self.w_rerank * r)
            for k, s, r in zip(keyword_scores, semantic_scores, rerank_scores)
        ]

    def name(self) -> str:
        return f"Weighted(k={self.w_keyword}, s={self.w_semantic}, r={self.w_rerank})"


class KeywordOnlyFusion:
    """
    Returns only keyword scores.
    """
    def fuse(self, keyword_scores: List[float], semantic_scores: List[float], rerank_scores: List[float]) -> List[float]:
        return keyword_scores

    def name(self) -> str:
        return "Keyword-Only"


class GatedFusion:
    """
    Uses semantic fusion only if the keyword signal is weak.
    """
    def __init__(
        self, 
        base_fusion: Any, 
        min_margin: float = 0.1, 
        min_top_score: float = 0.1
    ):
        self.base_fusion = base_fusion
        self.min_margin = min_margin
        self.min_top_score = min_top_score

    def fuse(self, keyword_scores: List[float], semantic_scores: List[float], rerank_scores: List[float]) -> List[float]:
        if should_use_semantics(keyword_scores, self.min_margin, self.min_top_score):
            return self.base_fusion.fuse(keyword_scores, semantic_scores, rerank_scores)
        else:
            return keyword_scores

    def name(self) -> str:
        return f"Gated({self.base_fusion.name()})"
