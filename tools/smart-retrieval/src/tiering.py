from typing import List
import math

def tiers(scores: List[float], min_results: int = 1) -> List[str]:
    """
    Assigns tiers ('smart', 'soft', 'weak') based on per-query statistics.
    Uses z-score and top-k margin instead of fixed absolute thresholds.
    """
    n = len(scores)
    if n == 0:
        return []
    
    # We need to handle the case where all scores are the same
    if all(s == scores[0] for s in scores):
        # If all are equal, we can't really do z-score meaningfully.
        # We treat them as 'weak' unless they are high (but we have no absolute threshold).
        # However, the spec says "no fixed absolute cut".
        # Let's use a simple heuristic for the "all equal" case: 
        # if they are all zero, they are weak. If not, they are whatever the margin says.
        # But margin requires a difference.
        return ["weak"] * n

    # 1. Calculate mean and std for z-score
    mean = sum(scores) / n
    variance = sum((s - mean) ** 2 for s in scores) / n
    std = math.sqrt(variance)

    # 2. Calculate top-k margin
    # We'll take the top-1 score and see how much it leads.
    sorted_scores = sorted(scores, reverse=True)
    top_score = sorted_scores[0]
    
    # margin = top_score - next_best_score
    # if n > 1, else margin = top_score
    next_score = sorted_scores[1] if n > 1 else 0.0
    margin = top_score - next_score

    results = []
    for s in scores:
        # A result is 'smart' if it's a clear outlier (high z-score) 
        # OR if it has a large margin above the rest.
        # Since we don't have absolute thresholds, we rely on relative difference.
        
        # z_score = (s - mean) / std if std > 0 else 0
        z = (s - mean) / std if std > 0 else 0
        
        # We'll define tiers based on z-score relative to the distribution.
        # 'smart' if z > 1.5 (approx top 7%)
        # 'soft' if z > 0.5 (approx top 30%)
        # 'weak' otherwise.
        
        # Wait, the spec says "per-query z-score + top-k margin".
        # This suggests a combination.
        
        if z > 1.5 or (s == top_score and margin > 0 and n > 1):
             # If it's the top one and there's a gap, it's smart.
             # Or if it's just statistically very high.
             label = "smart"
        elif z > 0.5:
             label = "soft"
        else:
             label = "weak"
             
        results.append(label)

    # Apply min_results floor: if we have many results, 
    # we might want to ensure at least min_results are not 'weak'
    # BUT the spec says: "min_results floor so a query with weak signal still returns results."
    # This actually means min_results refers to the number of results returned, 
    # not the tiering. The tiering logic itself should be robust.
    
    return results
