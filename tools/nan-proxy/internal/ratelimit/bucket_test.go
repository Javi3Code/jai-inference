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

func TestBurstIsThePerMinuteBudget(t *testing.T) {
	clock := newClock()
	limiter := NewWithClock(3, clock.Now)

	for i := 0; i < 3; i++ {
		if !limiter.Allow("1.2.3.4") {
			t.Fatalf("request %d should be allowed inside the budget", i+1)
		}
	}
	if limiter.Allow("1.2.3.4") {
		t.Fatal("the fourth request must be refused: the bucket is empty")
	}
	if wait := limiter.RetryAfter("1.2.3.4"); wait <= 0 {
		t.Fatalf("a refused caller must be told how long to wait, got %v", wait)
	}
}

func TestRefillIsContinuousOverTheWindow(t *testing.T) {
	clock := newClock()
	limiter := NewWithClock(60, clock.Now) // one token per second
	for i := 0; i < 60; i++ {
		limiter.Allow("key")
	}
	if limiter.Allow("key") {
		t.Fatal("the budget is spent")
	}

	clock.Advance(500 * time.Millisecond)
	if limiter.Allow("key") {
		t.Fatal("half a token is not a token")
	}
	clock.Advance(500 * time.Millisecond)
	if !limiter.Allow("key") {
		t.Fatal("one second refills exactly one token")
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
		t.Fatalf("the active key keeps its bucket, got wait %v", wait)
	}
}

func TestRetryAfterShrinksAsTokensReturn(t *testing.T) {
	clock := newClock()
	limiter := NewWithClock(60, clock.Now) // one token per second
	for i := 0; i < 60; i++ {
		limiter.Allow("key")
	}
	first := limiter.RetryAfter("key")
	clock.Advance(first / 2)
	second := limiter.RetryAfter("key")
	if second >= first {
		t.Fatalf("waiting half the time must halve the reported wait: %v then %v", first, second)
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
