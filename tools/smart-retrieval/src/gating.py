from typing import List

def should_use_semantics(
    keyword_scores: List[float], 
    min_margin: float = 0.1, 
    min_top_score: float = 0.1
) -> bool:
    """
    Determines if semantic search should be fused with keyword results.
    
    The decision is based on the confidence of the keyword signal:
    If there is a clear winner (high top score and significant margin 
    over the rest), we stick to keyword order.
    If the distribution is flat or scores are low, we open the gate for semantics.
    """
    if not keyword_scores:
        return True

    top_score = max(keyword_scores)
    
    if top_score <= 0.0:
        return True

    if len(keyword_scores) <= 1:
        return False

    # Calculate margin: top_score - mean(all_others)
    sum_others = sum(keyword_scores) - top_score
    mean_others = sum_others / (len(keyword_scores) - 1)
    
    margin = top_score - mean_others
    
    # Rule: Use semantics if (top_score is low) OR (margin is low)
    # We want to stick to keyword if (top_score is high) AND (margin is high).
    is_confident = (top_score >= min_top_score) and (margin >= min_margin)
    
    return not is_confident
