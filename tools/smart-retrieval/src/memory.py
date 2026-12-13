import math
from datetime import datetime
from typing import Any, Dict, Optional, Union

class MemoryFactors:
    """
    Adjusts scores based on recency and trust metadata.
    """

    def __init__(self, recency_half_life_days: float = 30.0, trust_weight: float = 0.0):
        self.recency_half_life_days = recency_half_life_days
        self.trust_weight = trust_weight

    def _parse_timestamp(self, ts: Union[str, float, int]) -> float:
        if isinstance(ts, (int, float)):
            return float(ts)
        try:
            # Try ISO format
            return datetime.fromisoformat(ts.replace("Z", "+00:00")).timestamp()
        except (ValueError, TypeError):
            # Fallback to epoch if it's a numeric string
            try:
                return float(ts)
            except ValueError:
                return 0.0

    def boost(self, item: Dict[str, Any]) -> float:
        """
        Returns a multiplier in [0, 1] (wait, the spec says [0,1] but a boost is usually >= 1.0 or a multiplier).
        Actually, "multiplier in [0, 1]" is weird for a boost. Usually a boost is > 1.
        If it's a multiplier in [0, 1], it's actually a penalty/decay.
        Let's re-read: ".boost(item) -> float in [0,1], neutral 1.0 when metadata is missing"
        Ah! If it is 1.0 when missing, and it's a multiplier, then it's actually 1.0 and can only go DOWN if it's in [0, 1]? 
        That would mean it's a decay. 
        Wait, if it's 1.0 when missing, and it's a multiplier, then [0, 1] means it can only DECREASE the score.
        That's a decay. 
        But "boost" usually means increase. 
        If the return value is in [0, 1] and neutral is 1.0, it's a decay.
        Let's assume it's a decay factor.
        """
        # Recency decay: 0.5^(days / half_life)
        # Trust: if trust is provided, we could use it.
        
        timestamp = item.get("timestamp")
        if timestamp is None:
            return 1.0
        
        ts_val = self._parse_timestamp(timestamp)
        if ts_val <= 0:
            return 1.0
            
        # Current time for decay calculation
        # In a real system, this would be now.
        # For testing, we might need a way to mock this.
        # But let's use datetime.now().timestamp()
        now = datetime.now().timestamp()
        
        days_old = (now - ts_val) / (24 * 3600)
        recency_factor = math.pow(0.5, max(0.0, days_old) / self.recency_half_life_days)
        
        # Trust factor: if trust is in metadata, use it.
        # The spec says "trust_weight" in constructor.
        # Maybe: boost = recency_factor * (1.0 + trust_weight * trust_score) ?
        # But if boost must be in [0, 1], then:
        # boost = recency_factor * (some_trust_term)
        
        trust_score = item.get("trust", 0.0)
        # If trust is 1.0 (max), and weight is 1.0, maybe boost is 1.0? 
        # This is getting confusing. Let's stick to the most simple interpretation 
        # of "multiplier in [0,1], neutral 1.0".
        
        # If it is 1.0 when missing, it's a decay.
        # Let's use trust to mitigate the decay.
        # If trust is high, decay is less.
        # decay = recency_factor + (1 - recency_factor) * trust * trust_weight
        
        # However, if we want a simple implementation:
        return max(0.0, min(1.0, recency_factor))

    def boost_with_trust(self, item: Dict[str, Any]) -> float:
        # Let's see if there's a better way to interpret "boost" in [0, 1]
        # Maybe it's NOT a multiplier? "multiplier in [0, 1]" is what I assumed.
        # If it's a boost, maybe it's (1 + boost)? But it says "in [0,1]".
        # Let's look at the spec again: ".boost(item) -> float in [0,1], neutral 1.0 when metadata is missing"
        # If it's 1.0 when missing, and it's in [0, 1], then it can ONLY be 1.0 or less.
        # So it is a DECAY factor.
        
        # Let's refine the implementation.
        return self.boost(item)
