package ratelimit

import (
	"sync"
	"testing"
	"time"
)

// A clock the test moves by hand: nothing here sleeps.
type fakeClock struct {
	mu sync.Mutex
	at time.Time
}

func newClock() *fakeClock { return &fakeClock{at: time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC)} }

func (c *fakeClock) Now() time.Time {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.at
}

func (c *fakeClock) Advance(d time.Duration) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.at = c.at.Add(d)
}

// TestExactBudgetThenRefusal pins the window contract: with perMinute N, N
// admissions are allowed at once and the (N+1)th is refused, with an honest
// wait reported for the refusal.
func TestExactBudgetThenRefusal(t *testing.T) {
	clock := newClock()
	limiter := NewWithClock(3, clock.Now)

	for i := 0; i < 3; i++ {
		if !limiter.Allow("1.2.3.4") {
			t.Fatalf("request %d should be allowed inside the budget", i+1)
		}
	}
	if limiter.Allow("1.2.3.4") {
		t.Fatal("the fourth request must be refused: the rolling window is full")
	}
	if wait := limiter.RetryAfter("1.2.3.4"); wait <= 0 {
		t.Fatalf("a refused caller must be told how long to wait, got %v", wait)
	}
}

// TestOldestAdmissionMustLeaveTheWindowBeforeTheNextAdmits pins the exact 60 s
// boundary: the refusal holds at 59 s and the admission lands at exactly 60 s,
// when the oldest admission leaves the window.
func TestOldestAdmissionMustLeaveTheWindowBeforeTheNextAdmits(t *testing.T) {
	clock := newClock()
	limiter := NewWithClock(3, clock.Now)
	for i := 0; i < 3; i++ {
		limiter.Allow("key")
	}

	clock.Advance(59 * time.Second)
	if limiter.Allow("key") {
		t.Fatal("the window is still full at 59 s: the oldest admission has not left yet")
	}
	if wait := limiter.RetryAfter("key"); wait <= 0 || wait > time.Second {
		t.Fatalf("at 59 s the honest wait is the last second of the window, got %v", wait)
	}

	clock.Advance(time.Second) // exactly 60 s after the oldest admission
	if !limiter.Allow("key") {
		t.Fatal("at exactly 60 s the oldest admission has left the window: the next must be admitted")
	}
}

// TestNoAdmissionRefillsInsideTheWindow is the semantic change this limiter
// makes: there is no continuous refill. A window spent at t=0 admits nothing
// at t=1 s — the old token bucket refilled one token per second at 60/min and
// would admit here.
func TestNoAdmissionRefillsInsideTheWindow(t *testing.T) {
	clock := newClock()
	limiter := NewWithClock(60, clock.Now)
	for i := 0; i < 60; i++ {
		limiter.Allow("key")
	}

	clock.Advance(time.Second)
	if limiter.Allow("key") {
		t.Fatal("a spent window admits nothing one second later: there is no continuous refill")
	}
	clock.Advance(58 * time.Second) // t = 59 s
	if limiter.Allow("key") {
		t.Fatal("a spent window admits nothing at 59 s either")
	}
	clock.Advance(time.Second) // t = 60 s
	if !limiter.Allow("key") {
		t.Fatal("at exactly 60 s the oldest admission leaves the window and must be admitted")
	}
}

// TestRollingWindowNeverAdmitsMoreThanTheBudget brute-forces a tick timeline:
// five admissions at t=0, then one attempt per second for four minutes (with
// refunds mixed in). Every recorded admission must leave every rolling 60 s
// window with at most five admissions. Under the old token bucket this fails:
// partial refills slip extra admissions inside the window (from t=12 s on for
// five tokens per minute).
func TestRollingWindowNeverAdmitsMoreThanTheBudget(t *testing.T) {
	clock := newClock()
	const n = 5
	limiter := NewWithClock(n, clock.Now)

	var admitted []time.Time
	attempt := func() {
		if limiter.Allow("key") {
			admitted = append(admitted, clock.Now())
		}
	}
	for i := 0; i < n; i++ {
		attempt()
	}

	// t = 30 s: the old bucket had refilled 2.5 tokens by now and would admit;
	// the window must refuse until the oldest admission leaves at 60 s.
	clock.Advance(30 * time.Second)
	if limiter.Allow("key") {
		t.Fatal("at 30 s a spent window must refuse: a partial refill must not slip an admission inside the window")
	}

	for s := 31; s <= 240; s++ {
		clock.Advance(time.Second)
		attempt()
		// Refunds free slots too, and a freed slot re-admits: mix them in so the
		// brute force covers admissions that follow a refund as well. A refund
		// removes the most recent admission, so the recorded set drops its last
		// entry too — recorded stays exactly the live set the limiter holds.
		if s%17 == 0 {
			limiter.Refund("key")
			if len(admitted) > 0 {
				admitted = admitted[:len(admitted)-1]
			}
			attempt()
		}
	}

	for _, a := range admitted {
		count := 0
		for _, b := range admitted {
			if !b.Before(a) && b.Before(a.Add(60*time.Second)) {
				count++
			}
		}
		if count > n {
			t.Fatalf("rolling 60 s window starting at %v admitted %d requests, want at most %d (all: %v)", a, count, n, admitted)
		}
	}
}

// TestSteadyOnePerSecondIsNeverRefused: with perMinute 60, one admission every
// second never meets a full window, so steady traffic is never refused.
func TestSteadyOnePerSecondIsNeverRefused(t *testing.T) {
	clock := newClock()
	limiter := NewWithClock(60, clock.Now)
	for s := 0; s < 120; s++ {
		if s > 0 {
			clock.Advance(time.Second)
		}
		if !limiter.Allow("key") {
			t.Fatalf("steady one-per-second traffic must never be refused, first refusal at t=%ds", s)
		}
	}
}

// TestRefundFreesASlotImmediately: a refund removes an admission from the
// window, so the next Allow passes with no clock movement at all.
func TestRefundFreesASlotImmediately(t *testing.T) {
	clock := newClock()
	limiter := NewWithClock(2, clock.Now)

	limiter.Allow("k")
	limiter.Allow("k")
	if limiter.Allow("k") {
		t.Fatal("the window of two is full: the third call must be refused")
	}

	limiter.Refund("k")
	if !limiter.Allow("k") {
		t.Fatal("a refund must free the window slot at once, with no clock movement")
	}
	if limiter.Allow("k") {
		t.Fatal("the refund freed exactly one slot, not two")
	}
}

// TestRefundRemovesTheMostRecentAdmission pins which admission a refund
// removes: the most recent one (the caller just spent it), so the reported
// wait then runs to the oldest admission still inside the window.
func TestRefundRemovesTheMostRecentAdmission(t *testing.T) {
	clock := newClock()
	limiter := NewWithClock(3, clock.Now)

	limiter.Allow("k") // t0
	clock.Advance(10 * time.Second)
	limiter.Allow("k") // t0+10s
	clock.Advance(10 * time.Second)
	limiter.Allow("k") // t0+20s, window full
	if limiter.Allow("k") {
		t.Fatal("the window of three is full")
	}

	limiter.Refund("k") // removes the t0+20s admission
	// The freed slot admits at once, with no clock movement.
	if !limiter.Allow("k") {
		t.Fatal("the refund must free the slot at once")
	}
	// The window is full again with t0, t0+10s and the new t0+20s admission:
	// the wait runs to t0+60s, i.e. 40 s. Had the refund removed the oldest
	// admission instead, the wait would read 30 s.
	if wait := limiter.RetryAfter("k"); wait < 39*time.Second || wait > 41*time.Second {
		t.Fatalf("the wait must run to the oldest remaining admission, got %v", wait)
	}
}

// TestWindowMemoryIsBounded: the window holds at most perMinute timestamps
// per key no matter how many admissions and advances run through it, and
// expired admissions are released once the key goes quiet.
func TestWindowMemoryIsBounded(t *testing.T) {
	clock := newClock()
	const n = 10
	limiter := NewWithClock(n, clock.Now)

	for i := 0; i < 5000; i++ {
		limiter.Allow("k") // mostly refused once the window is full
		if i%100 == 0 {
			clock.Advance(time.Second)
		}
		if i%50 == 0 {
			limiter.Refund("k")
		}
	}

	b, ok := limiter.buckets["k"]
	if !ok {
		t.Fatal("the key must still hold its bucket")
	}
	if len(b.admissions) > n {
		t.Fatalf("the window holds %d admissions, want at most %d", len(b.admissions), n)
	}

	// After the key goes quiet for more than the window, the next touch
	// releases every expired admission: the key starts from empty.
	clock.Advance(61 * time.Second)
	if !limiter.Allow("k") {
		t.Fatal("a window older than 60 s is empty: the first admission must pass")
	}
	if len(b.admissions) != 1 {
		t.Fatalf("expired admissions must be released, got %d stored", len(b.admissions))
	}
}

func TestKeysAreIsolated(t *testing.T) {
	clock := newClock()
	limiter := NewWithClock(1, clock.Now)

	if !limiter.Allow("a") {
		t.Fatal("first caller has its own budget")
	}
	if limiter.Allow("a") {
		t.Fatal("the first caller spent its budget")
	}
	if !limiter.Allow("b") {
		t.Fatal("a second caller must not inherit the first one's spending")
	}
}

func TestDisabledLimiterAllowsEverything(t *testing.T) {
	limiter := New(0)
	for i := 0; i < 100; i++ {
		if !limiter.Allow("any") {
			t.Fatal("an empty limit in the artifact must not meter anything")
		}
	}
	if limiter.Enabled() {
		t.Fatal("a non-positive budget is not an enabled limiter")
	}
	if wait := limiter.RetryAfter("any"); wait != 0 {
		t.Fatalf("a disabled limiter never asks for a wait, got %v", wait)
	}
}

func TestSweepEvictsIdleKeysOnly(t *testing.T) {
	clock := newClock()
	limiter := NewWithClock(10, clock.Now)
	limiter.Allow("idle")
	clock.Advance(30 * time.Minute)
	limiter.Allow("active")
	if got := limiter.Keys(); got != 2 {
		t.Fatalf("both keys are held before the sweep, got %d", got)
	}

	limiter.Sweep(10 * time.Minute)
	if got := limiter.Keys(); got != 1 {
		t.Fatalf("the idle key must be evicted, got %d keys", got)
	}
	if wait := limiter.RetryAfter("active"); wait != 0 {
		t.Fatalf("the active key's window is not full, got wait %v", wait)
	}
}

// TestRetryAfterShrinksAsTheWindowAges: the reported wait is the time until
// the oldest admission leaves the window, so it shrinks as time passes.
func TestRetryAfterShrinksAsTheWindowAges(t *testing.T) {
	clock := newClock()
	limiter := NewWithClock(60, clock.Now)
	for i := 0; i < 60; i++ {
		limiter.Allow("key")
	}
	first := limiter.RetryAfter("key")
	if first < 59*time.Second || first > 61*time.Second {
		t.Fatalf("a full window must wait for the oldest admission to leave, got %v", first)
	}
	clock.Advance(30 * time.Second)
	second := limiter.RetryAfter("key")
	if second >= first || second < 29*time.Second || second > 31*time.Second {
		t.Fatalf("waiting half the window must halve the reported wait: %v then %v", first, second)
	}
}

func TestConcurrentCallersNeverOverspend(t *testing.T) {
	limiter := New(50)
	var wg sync.WaitGroup
	var mu sync.Mutex
	allowed := 0
	for i := 0; i < 200; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			if limiter.Allow("shared") {
				mu.Lock()
				allowed++
				mu.Unlock()
			}
		}()
	}
	wg.Wait()
	if allowed != 50 {
		t.Fatalf("exactly the budget may pass, got %d", allowed)
	}
}

// TestRefundIDRemovesTheExactAdmission: an exact refund frees only its own slot; an unknown id or key is a no-op.
func TestRefundIDRemovesTheExactAdmission(t *testing.T) {
	clock := newClock()
	limiter := NewWithClock(3, clock.Now)
	_, idOld := limiter.AllowID("k") // t0: the oldest of three
	clock.Advance(10 * time.Second)
	limiter.AllowID("k") // t0+10s
	clock.Advance(10 * time.Second)
	limiter.AllowID("k") // t0+20s, window full
	if ok, _ := limiter.AllowID("k"); ok {
		t.Fatal("the window of three is full")
	}
	limiter.RefundID("k", idOld) // refund the oldest, out of order
	if ok, _ := limiter.AllowID("k"); !ok {
		t.Fatal("the exact refund must free its slot at once")
	}
	// Oldest live admission t0+10s: the wait runs 50s, not the 40s a most-recent refund leaves.
	if wait := limiter.RetryAfter("k"); wait < 49*time.Second || wait > 51*time.Second {
		t.Fatalf("the wait must run to the oldest remaining admission, got %v", wait)
	}
	limiter.RefundID("k", 0) // unknown id: a no-op
	limiter.RefundID("ghost", 1)
	if limiter.Keys() != 1 {
		t.Fatal("an unknown-key refund must not invent a bucket")
	}
	if ok, _ := limiter.AllowID("k"); ok {
		t.Fatal("a no-op refund must not free a slot past the budget")
	}
}

// TestConcurrentOutOfOrderRefundCannotExceedTheBudget: an out-of-order refund keeps the newer admission live, so the window never over-admits.
func TestConcurrentOutOfOrderRefundCannotExceedTheBudget(t *testing.T) {
	clock := newClock()
	limiter := NewWithClock(2, clock.Now)
	_, idOld := limiter.AllowID("key") // t0: the older admission
	clock.Advance(30 * time.Second)
	if ok, _ := limiter.AllowID("key"); !ok { // t0+30s: the newer admission
		t.Fatal("the newer admission must be granted inside the budget")
	}
	done := make(chan struct{})
	go func() { limiter.RefundID("key", idOld); close(done) }() // out of order
	<-done
	clock.Advance(2 * time.Second) // t0+32s: the freed slot admits at once
	if ok, _ := limiter.AllowID("key"); !ok {
		t.Fatal("the refunded slot must admit the next request")
	}
	clock.Advance(29 * time.Second) // t0+61s: the newer admission is still live
	if ok, _ := limiter.AllowID("key"); ok {
		t.Fatal("the window is full and must refuse")
	}
}
