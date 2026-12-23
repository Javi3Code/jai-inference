package relay

import (
	"context"
	"net/http"
	"net/http/httptest"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/Javi3Code/nan-proxy/internal/gates"
)

// The rate queue (odd/tasks/omlx-per-model-limits.md, T4 / S7(a),(c)): a
// rate-limited request parks in the same bounded admission queue that already
// holds concurrency waiters, bounded by queueWaitMs and maxQueued. It spends no
// rate token while it waits, is admitted when a token frees and a slot is
// available, and keeps the existing 429 rate_limit_exceeded + honest Retry-After
// shape on queue-full, wait expiry or instant refusal (queueWaitMs or
// maxQueued stated 0). Counters stay honest: Queued counts waiters,
// RejectedRate only real refusals, and queue_wait_ms records the wait.
//
// These tests use a 60-token bucket drained on setup: the caller is at zero
// tokens and refills at one token per second, so a refill wake is short enough
// to observe without sleeping a full minute or faking the relay's clock.

const rateQueueRPM = 60

func rateQueueUpstream(t *testing.T) *httptest.Server {
	t.Helper()
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(`{}`))
	}))
	t.Cleanup(upstream.Close)
	return upstream
}

// drainRateBucket empties the headerless test caller's bucket so the next
// request finds the rate bound full at zero tokens.
func drainRateBucket(s *Server) {
	caller := meteringKey(httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`)))
	limiter := s.perCaller.Load()
	for limiter.Allow(caller) {
	}
}

func TestRateLimitedRequestParksInQueueAndIsAdmitted(t *testing.T) {
	upstream := rateQueueUpstream(t)
	waitMs := 3000
	server := serverWith(t, upstream, enforcing(gates.Limits{
		RequestsPerMinute: ptr(rateQueueRPM),
		QueueWaitMs:       &waitMs,
		MaxQueued:         ptr(2),
	}), nil)
	drainRateBucket(server)

	waiterCh, waiterDone := startRequest(server, context.Background(), `{"model":"glm5.3"}`)
	waitUntil(t, "the rate-limited request to queue", 3*time.Second, func() bool {
		return server.queuedWaiters() == 1
	})
	if got := server.Metrics.RejectedRate.Load(); got != 0 {
		t.Fatalf("a queued rate-limited request must not count as a refusal: got %d", got)
	}
	if got := server.Metrics.Queued.Load(); got != 1 {
		t.Fatalf("the queue counter must include rate waiters: got %d, want 1", got)
	}
	if got := server.globalInFlight(); got != 0 {
		t.Fatalf("a waiting request must hold no slot: got %d", got)
	}

	select {
	case <-waiterDone:
	case <-time.After(3 * time.Second):
		t.Fatal("the rate waiter must be admitted once a token refills")
	}
	recorder := receiveRecorder(t, waiterCh, "the admitted rate waiter")
	if recorder.Code != http.StatusOK {
		t.Fatalf("the waiter must be forwarded once a token frees, got %d: %s", recorder.Code, recorder.Body.String())
	}
	if got := server.Metrics.RejectedRate.Load(); got != 0 {
		t.Fatalf("an admitted rate waiter must never count as a refusal: got %d", got)
	}
	if got := server.queuedWaiters(); got != 0 {
		t.Fatalf("the queue must be empty after admission: got %d", got)
	}
	if got := server.globalInFlight(); got != 0 {
		t.Fatalf("the admitted request released its slot: got %d", got)
	}
}

func TestRateWaitExpiryKeepsHonestRetryAfterAndSpendsNoToken(t *testing.T) {
	upstream := rateQueueUpstream(t)
	logger, path := logIn(t)
	waitMs := 40 // shorter than the one-second token refill
	server := serverWith(t, upstream, enforcing(gates.Limits{
		RequestsPerMinute: ptr(rateQueueRPM),
		QueueWaitMs:       &waitMs,
		MaxQueued:         ptr(2),
	}), func(cfg *Config) { cfg.Usage = logger })
	drainRateBucket(server)

	refused := probe(server, `{"model":"glm5.3"}`)
	if refused.Code != http.StatusTooManyRequests {
		t.Fatalf("a rate wait that expires must be refused, got %d", refused.Code)
	}
	assertErrorShape(t, refused, http.StatusTooManyRequests, "rate_limit_exceeded", "rate_limit_error", "per-minute budget for this caller is spent")
	wait := refused.Header().Get("Retry-After")
	seconds, err := strconv.Atoi(wait)
	if err != nil || seconds < 1 || seconds > 1 {
		t.Fatalf("the expiry refusal must carry an honest Retry-After, got %q", wait)
	}
	if got := server.Metrics.RejectedRate.Load(); got != 1 {
		t.Fatalf("only the expired wait counts as a rate refusal: got %d", got)
	}
	if got := server.Metrics.Queued.Load(); got != 1 {
		t.Fatalf("the expired wait counted in Queued: got %d", got)
	}
	record := lastRawRecord(t, path)
	if record["rejected"] != "rate_limit" {
		t.Fatalf("the usage record must name the rate refusal, got %v", record["rejected"])
	}
	waited, ok := record["queue_wait_ms"].(float64)
	if !ok || waited < 1 {
		t.Fatalf("the usage record must carry the time spent waiting, got %v", record["queue_wait_ms"])
	}
	// The refused waiter never spent a bucket token: after one refill, the
	// next request is admitted and the one after it is refused again.
	time.Sleep(1100 * time.Millisecond)
	if code := probe(server, `{"model":"glm5.3"}`).Code; code != http.StatusOK {
		t.Fatalf("the refill after expiry must admit one request, got %d", code)
	}
	if code := probe(server, `{"model":"glm5.3"}`).Code; code != http.StatusTooManyRequests {
		t.Fatalf("a second request in the same refill window must still be rate-limited, got %d", code)
	}
}

func TestInstantRateRefusalWhenQueueDisabled(t *testing.T) {
	upstream := rateQueueUpstream(t)
	server := serverWith(t, upstream, enforcing(gates.Limits{
		RequestsPerMinute: ptr(rateQueueRPM),
		QueueWaitMs:       ptr(0),
	}), nil)
	drainRateBucket(server)

	refused := probe(server, `{}`)
	if refused.Code != http.StatusTooManyRequests {
		t.Fatalf("with queueWaitMs 0 the rate hit must refuse at once, got %d", refused.Code)
	}
	assertErrorShape(t, refused, http.StatusTooManyRequests, "rate_limit_exceeded", "rate_limit_error", "per-minute budget for this caller is spent")
	if refused.Header().Get("Retry-After") == "" {
		t.Fatal("an instant rate refusal must carry Retry-After")
	}
	if got := server.Metrics.Queued.Load(); got != 0 {
		t.Fatalf("no request queued with queueWaitMs 0: got %d", got)
	}
	if got := server.Metrics.RejectedRate.Load(); got != 1 {
		t.Fatalf("the instant refusal counted once: got %d", got)
	}
}

func TestRateQueueFullRefusesAtOnce(t *testing.T) {
	upstream := rateQueueUpstream(t)
	waitMs := 3000
	server := serverWith(t, upstream, enforcing(gates.Limits{
		RequestsPerMinute: ptr(rateQueueRPM),
		QueueWaitMs:       &waitMs,
		MaxQueued:         ptr(1),
	}), nil)
	drainRateBucket(server)

	waiterCh, waiterDone := startRequest(server, context.Background(), `{}`)
	waitUntil(t, "the rate queue to hold one waiter", 3*time.Second, func() bool {
		return server.queuedWaiters() == 1
	})

	overflow := probe(server, `{}`)
	if overflow.Code != http.StatusTooManyRequests {
		t.Fatalf("an overflow beyond maxQueued must refuse at once, got %d", overflow.Code)
	}
	assertErrorShape(t, overflow, http.StatusTooManyRequests, "rate_limit_exceeded", "rate_limit_error", "per-minute budget for this caller is spent")
	if overflow.Header().Get("Retry-After") == "" {
		t.Fatal("a queue-full rate refusal must carry Retry-After")
	}
	if got := server.Metrics.RejectedRate.Load(); got != 1 {
		t.Fatalf("only the overflow counts as a rate refusal: got %d", got)
	}
	if got := server.Metrics.Queued.Load(); got != 1 {
		t.Fatalf("only the parked waiter counts as queued: got %d", got)
	}

	select {
	case <-waiterDone:
	case <-time.After(3 * time.Second):
		t.Fatal("the parked waiter must be admitted on refill")
	}
	if got := receiveRecorder(t, waiterCh, "the parked waiter").Code; got != http.StatusOK {
		t.Fatalf("the parked waiter must succeed, got %d", got)
	}
}

func TestRateWaiterCancellationLeavesNoTokenSpent(t *testing.T) {
	upstream := rateQueueUpstream(t)
	waitMs := 200 // long enough to cancel, short enough that a later probe expires before the next refill
	server := serverWith(t, upstream, enforcing(gates.Limits{
		RequestsPerMinute: ptr(rateQueueRPM),
		QueueWaitMs:       &waitMs,
		MaxQueued:         ptr(2),
	}), nil)
	drainRateBucket(server)

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	waiterCh, waiterDone := startRequest(server, ctx, `{}`)
	waitUntil(t, "the rate waiter to queue", 3*time.Second, func() bool {
		return server.queuedWaiters() == 1
	})
	cancel()
	select {
	case <-waiterDone:
	case <-time.After(3 * time.Second):
		t.Fatal("a cancelled rate waiter must leave the queue promptly")
	}
	receiveRecorder(t, waiterCh, "the cancelled rate waiter")
	if got := server.queuedWaiters(); got != 0 {
		t.Fatalf("the cancelled waiter left the queue: got %d", got)
	}
	if got := server.Metrics.RejectedRate.Load(); got != 0 {
		t.Fatalf("a departure is not a refusal: got %d", got)
	}

	time.Sleep(1100 * time.Millisecond)
	if code := probe(server, `{}`).Code; code != http.StatusOK {
		t.Fatalf("the refill must admit one request, got %d", code)
	}
	if code := probe(server, `{}`).Code; code != http.StatusTooManyRequests {
		t.Fatalf("a cancelled waiter must not have spent a token: got %d on the next request", code)
	}
}

// A retry re-acquires only the concurrency slot: its rate token was spent on
// the initial admission. With two retries queued behind a held slot and a low
// requestsPerMinute, waking them must not meter a synthetic empty caller key
// (which would block the second retry for a full minute).
func TestRetryReacquisitionNeverMetersEmptyCallerKey(t *testing.T) {
	const testIdempotencyKey = "retry-rate-queue-key"
	var attempted sync.Map
	holderRelease := make(chan struct{})
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") == "Bearer HOLDER" {
			select {
			case <-holderRelease:
			}
			_, _ = w.Write([]byte(`{}`))
			return
		}
		key := r.Header.Get("Authorization")
		if _, seen := attempted.LoadOrStore(key, true); !seen {
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusTooManyRequests)
			_, _ = w.Write([]byte(`{"error":{"message":"slow down","type":"rate_limit_error","code":"rate_limit_exceeded"}}`))
			return
		}
		_, _ = w.Write([]byte(`{}`))
	}))
	defer upstream.Close()

	one := 1
	waitMs := 2000
	server := serverWith(t, upstream, enforcing(gates.Limits{
		MaxConcurrent:     &one,
		RequestsPerMinute: &one,
		QueueWaitMs:       &waitMs,
		MaxQueued:         ptr(4),
	}), func(cfg *Config) { cfg.Retry = Retry{MaxRetries: 1} })

	holderDone := make(chan struct{})
	go func() {
		defer close(holderDone)
		req := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`))
		req.Header.Set("Authorization", "Bearer HOLDER")
		server.ServeHTTP(httptest.NewRecorder(), req)
	}()
	waitUntil(t, "the holder to take the concurrency slot", 3*time.Second, func() bool {
		return server.globalInFlight() == 1
	})

	results := make(chan int, 2)
	for _, auth := range []string{"Bearer RETRY-A", "Bearer RETRY-B"} {
		go func(auth string) {
			req := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
			req.Header.Set("Authorization", auth)
			req.Header.Set("Idempotency-Key", testIdempotencyKey)
			recorder := httptest.NewRecorder()
			server.ServeHTTP(recorder, req)
			results <- recorder.Code
		}(auth)
	}
	waitUntil(t, "both retries to queue for the concurrency slot", 3*time.Second, func() bool {
		return server.queuedWaiters() == 2
	})
	close(holderRelease)
	for i := 0; i < 2; i++ {
		select {
		case code := <-results:
			if code != http.StatusOK {
				t.Fatalf("retry %d must be admitted after the slot frees without a synthetic rate bucket, got %d", i+1, code)
			}
		case <-time.After(3 * time.Second):
			t.Fatal("queued retries must finish once the slot frees")
		}
	}
	<-holderDone
}

func TestRateWaiterStillWaitsForConcurrencySlot(t *testing.T) {
	barrier := newSlotBarrier(t)
	one := 1
	waitMs := 3000
	server := serverWith(t, barrier.server, enforcing(gates.Limits{
		MaxConcurrent:     &one,
		RequestsPerMinute: ptr(rateQueueRPM),
		QueueWaitMs:       &waitMs,
		MaxQueued:         ptr(2),
	}), nil)
	// Drain only the headerless caller's bucket; the slot holder uses its own
	// credential and so has an untouched rate bucket.
	drainRateBucket(server)

	holdDone := make(chan struct{})
	go func() {
		defer close(holdDone)
		request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`))
		request.Header.Set("Authorization", "Bearer HOLDER")
		server.ServeHTTP(httptest.NewRecorder(), request)
	}()
	waitUntil(t, "the slot holder to start", 3*time.Second, func() bool {
		return server.globalInFlight() == 1
	})

	waiterCh, waiterDone := startRequest(server, context.Background(), `{}`)
	waitUntil(t, "the rate waiter to queue", 3*time.Second, func() bool {
		return server.queuedWaiters() == 1
	})
	// The token refills in ~1 s, but the global slot stays held.
	time.Sleep(1200 * time.Millisecond)
	select {
	case <-waiterDone:
		t.Fatal("the rate waiter must not be admitted while the concurrency slot is held")
	default:
	}
	if got := server.globalInFlight(); got != 1 {
		t.Fatalf("the slot must still be held: got %d", got)
	}

	barrier.unblock()
	select {
	case <-waiterDone:
	case <-time.After(3 * time.Second):
		t.Fatal("the rate waiter must be admitted once the slot frees")
	}
	if got := receiveRecorder(t, waiterCh, "the rate waiter").Code; got != http.StatusOK {
		t.Fatalf("the rate waiter must succeed after the slot frees, got %d", got)
	}
	<-holdDone
}
