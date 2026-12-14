// Package ratelimit holds the one mechanism this relay uses to meter traffic:
// a per-key token bucket kept entirely in memory.
//
// It is adapted from the telemetry collector's limiter (jai-full-agent-ai,
// internal/telemetrycollector/limiter.go): the same tokens-per-second refill
// with a burst equal to the per-minute budget, the same per-key isolation and
// the same Sweep lifecycle that bounds memory when many distinct callers come
// and go. Nothing is persisted, and a key is never logged here: callers choose
// what identifies a caller.
package ratelimit

import (
	"sync"
	"time"
)

type bucket struct {
	tokens     float64
	lastRefill time.Time
	lastSeen   time.Time
}

// Limiter meters one class of traffic. A non-positive perMinute disables
// metering entirely, which is how an empty limit in the artifact is honoured:
// Allow always reports true and RetryAfter is zero.
type Limiter struct {
	mu    sync.Mutex
	rate  float64 // tokens added per second
	burst float64 // bucket capacity, equal to the configured per-minute budget
	clock func() time.Time

	buckets map[string]*bucket
}

// New builds a limiter allowing perMinute requests per key, refilled
// continuously and capped at perMinute.
func New(perMinute int) *Limiter {
	return NewWithClock(perMinute, time.Now)
}

// NewWithClock is New with an injectable clock, so tests can refill without
// sleeping.
func NewWithClock(perMinute int, clock func() time.Time) *Limiter {
	return &Limiter{
		rate:    float64(perMinute) / 60.0,
		burst:   float64(perMinute),
		clock:   clock,
		buckets: make(map[string]*bucket),
	}
}

// Enabled reports whether this limiter meters anything at all.
func (l *Limiter) Enabled() bool { return l.burst > 0 }

// Allow reports whether a request for key may proceed, consuming one token
// when it may.
func (l *Limiter) Allow(key string) bool {
	if !l.Enabled() {
		return true
	}

	l.mu.Lock()
	defer l.mu.Unlock()

	now := l.clock()
	b, ok := l.buckets[key]
	if !ok {
		b = &bucket{tokens: l.burst, lastRefill: now}
		l.buckets[key] = b
	}
	b.lastSeen = now
	l.refill(b, now)

	if b.tokens < 1 {
		return false
	}
	b.tokens--
	return true
}

// Refund returns one token to the bucket for key, capped at the burst. It
// exists for the refusal paths: a request the relay turns away after
// consuming a token must not have spent the caller's rate budget on a request
// that never reached the upstream. An unknown key is a no-op: there is
// nothing to refund, and inventing a bucket would resurrect a swept caller.
func (l *Limiter) Refund(key string) {
	if !l.Enabled() {
		return
	}

	l.mu.Lock()
	defer l.mu.Unlock()

	b, ok := l.buckets[key]
	if !ok {
		return
	}
	l.refill(b, l.clock())
	if b.tokens < l.burst {
		b.tokens++
	}
}

// RetryAfter reports how long the caller must wait for key to have a token.
// It is zero when the caller could proceed now, so a 429 can carry an honest
// Retry-After instead of a guess.
func (l *Limiter) RetryAfter(key string) time.Duration {
	if !l.Enabled() {
		return 0
	}

	l.mu.Lock()
	defer l.mu.Unlock()

	b, ok := l.buckets[key]
	if !ok {
		return 0
	}
	l.refill(b, l.clock())
	if b.tokens >= 1 {
		return 0
	}
	seconds := (1 - b.tokens) / l.rate
	return time.Duration(seconds * float64(time.Second))
}

// Sweep evicts buckets idle for longer than maxIdle, bounding memory when many
// distinct callers come and go.
func (l *Limiter) Sweep(maxIdle time.Duration) {
	l.mu.Lock()
	defer l.mu.Unlock()

	now := l.clock()
	for key, b := range l.buckets {
		if now.Sub(b.lastSeen) > maxIdle {
			delete(l.buckets, key)
		}
	}
}

// Keys reports how many buckets are held, which is what a metrics endpoint
// exposes to make a leak visible.
func (l *Limiter) Keys() int {
	l.mu.Lock()
	defer l.mu.Unlock()
	return len(l.buckets)
}

func (l *Limiter) refill(b *bucket, now time.Time) {
	elapsed := now.Sub(b.lastRefill).Seconds()
	if elapsed <= 0 {
		return
	}
	b.tokens += elapsed * l.rate
	if b.tokens > l.burst {
		b.tokens = l.burst
	}
	b.lastRefill = now
}
