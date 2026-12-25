// Package ratelimit holds the one mechanism this relay uses to meter traffic:
// a per-key exact rolling-window admission counter kept entirely in memory.
//
// A key may be admitted at most perMinute times in any rolling 60-second
// window: N admissions are allowed at once and the (N+1)th waits until the
// oldest admission leaves the window (or one is refunded). There is no
// continuous refill, so a burst cannot outrun the per-key budget the local
// gate mirrors — the relay parks overflow instead of letting the upstream
// answer 429. The window holds at most perMinute timestamps per key, so a
// key's memory is bounded by its budget no matter how long the relay runs.
// Nothing is persisted, and a key is never logged here: callers choose what
// identifies a caller.
package ratelimit

import (
	"sync"
	"time"
)

// rateWindow is the sliding window the per-key budget covers: at most one
// limit's worth of admissions in any rolling rateWindow span.
const rateWindow = 60 * time.Second

type admission struct {
	id uint64
	at time.Time
}

type bucket struct {
	// admissions are the key's unexpired admissions, oldest first. The slice
	// never grows past the limiter's limit: expired entries are dropped on
	// every touch and a refund removes one entry, so memory is bounded by the
	// budget rather than by time.
	admissions []admission
	lastSeen   time.Time
}

// Limiter meters one class of traffic. A non-positive perMinute disables
// metering entirely, which is how an empty limit in the artifact is honoured:
// Allow always reports true and RetryAfter is zero.
type Limiter struct {
	mu     sync.Mutex
	limit  int // admissions allowed in any rolling 60 s window, per key
	clock  func() time.Time
	nextID uint64 // fresh identity per admission; 0 means "no admission"

	buckets map[string]*bucket
}

// New builds a limiter allowing perMinute admissions per key in any rolling
// 60-second window.
func New(perMinute int) *Limiter {
	return NewWithClock(perMinute, time.Now)
}

// NewWithClock is New with an injectable clock, so tests can advance the
// window without sleeping.
func NewWithClock(perMinute int, clock func() time.Time) *Limiter {
	return &Limiter{
		limit:   perMinute,
		clock:   clock,
		buckets: make(map[string]*bucket),
	}
}

// Enabled reports whether this limiter meters anything at all.
func (l *Limiter) Enabled() bool { return l.limit > 0 }

// Allow reports whether a request for key may proceed, recording the
// admission in the key's window when it may. The (limit+1)th admission inside
// one rolling 60-second window is refused until the oldest one leaves it.
func (l *Limiter) Allow(key string) bool {
	ok, _ := l.AllowID(key)
	return ok
}

// AllowID is Allow with the admission's identity: the id is 0 when the request
// was refused or the limiter is disabled, so there is nothing to refund.
func (l *Limiter) AllowID(key string) (bool, uint64) {
	if !l.Enabled() {
		return true, 0
	}

	l.mu.Lock()
	defer l.mu.Unlock()

	now := l.clock()
	b, ok := l.buckets[key]
	if !ok {
		b = &bucket{}
		l.buckets[key] = b
	}
	b.lastSeen = now
	b.prune(now)

	if len(b.admissions) >= l.limit {
		return false, 0
	}
	l.nextID++
	b.admissions = append(b.admissions, admission{id: l.nextID, at: now})
	return true, l.nextID
}

// Refund removes the most recent admission; it is the legacy form for callers
// that do not track an identity (the relay refunds with RefundID). An unknown
// key or an empty window is a no-op: it never invents a bucket nor stacks above
// the budget.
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
	if n := len(b.admissions); n > 0 {
		b.admissions = b.admissions[:n-1]
	}
}

// RefundID returns the admission carrying the given identity, so an out-of-order
// refund never deletes another live one. Expired admissions are pruned first; an
// unknown or expired id is a no-op that never stacks above the budget.
func (l *Limiter) RefundID(key string, id uint64) {
	if !l.Enabled() {
		return
	}

	l.mu.Lock()
	defer l.mu.Unlock()

	b, ok := l.buckets[key]
	if !ok {
		return
	}
	b.prune(l.clock())
	for i, a := range b.admissions {
		if a.id == id {
			b.admissions = append(b.admissions[:i], b.admissions[i+1:]...)
			return
		}
	}
}

// RetryAfter reports how long the caller must wait for key to have a window
// slot: the time until the oldest admission leaves the rolling 60-second
// window. It is zero when the caller could proceed now, so a 429 can carry an
// honest Retry-After instead of a guess.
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
	now := l.clock()
	b.prune(now)
	if len(b.admissions) < l.limit {
		return 0
	}
	wait := rateWindow - now.Sub(b.admissions[0].at)
	if wait <= 0 {
		return 0
	}
	return wait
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

// prune drops the admissions that have left the rolling window, keeping the
// slice oldest-first. It runs under the limiter's mutex on every touch.
func (b *bucket) prune(now time.Time) {
	i := 0
	for i < len(b.admissions) && now.Sub(b.admissions[i].at) >= rateWindow {
		i++
	}
	if i > 0 {
		b.admissions = append(b.admissions[:0], b.admissions[i:]...)
	}
}
