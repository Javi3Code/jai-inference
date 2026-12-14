package ratelimit

import (
	"testing"
	"time"
)

// fixedClock keeps the bucket's refill frozen, so a token count is a decision
// in the test instead of a wait.
func fixedClock() func() time.Time {
	base := time.Now()
	return func() time.Time { return base }
}

func TestRefundReturnsOneTokenCappedAtBurst(t *testing.T) {
	limiter := NewWithClock(2, fixedClock())

	if !limiter.Allow("k") || !limiter.Allow("k") {
		t.Fatal("the burst is two tokens: the first two calls must pass")
	}
	if limiter.Allow("k") {
		t.Fatal("the burst is spent: the third call must be refused")
	}

	limiter.Refund("k")
	if !limiter.Allow("k") {
		t.Fatal("a refunded token must let the next call pass")
	}
	if limiter.Allow("k") {
		t.Fatal("the refund returned exactly one token, not two")
	}

	// Refunding beyond the burst must not stack past capacity.
	limiter.Refund("k")
	limiter.Refund("k")
	limiter.Refund("k")
	if !limiter.Allow("k") || !limiter.Allow("k") {
		t.Fatal("the bucket refilled to the burst after repeated refunds")
	}
	if limiter.Allow("k") {
		t.Fatal("refunds must be capped at the burst, not stack above it")
	}
}

func TestRefundOnAnUnknownKeyIsANoOp(t *testing.T) {
	limiter := NewWithClock(1, fixedClock())
	limiter.Refund("ghost")
	if limiter.Keys() != 0 {
		t.Fatalf("a refund must not invent a bucket: keys = %d", limiter.Keys())
	}
}

func TestRefundOnADisabledLimiterIsANoOp(t *testing.T) {
	limiter := NewWithClock(0, fixedClock())
	limiter.Refund("k")
	if limiter.Keys() != 0 {
		t.Fatalf("a disabled limiter meters nothing: keys = %d", limiter.Keys())
	}
}
