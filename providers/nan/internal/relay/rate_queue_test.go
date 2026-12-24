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
// rate admission while it waits, is admitted when a window slot frees and a slot is
// available, and keeps the existing 429 rate_limit_exceeded + honest Retry-After
// shape on queue-full, wait expiry or instant refusal (queueWaitMs or
// maxQueued stated 0). Counters stay honest: Queued counts waiters,
// RejectedRate only real refusals, and queue_wait_ms records the wait.
//
// These tests use a 60-admission rolling window drained on setup: the caller
// holds all 60 admissions, and a slot frees when the oldest admission leaves
// the 60 s window — up to a minute away — or when one is refunded. Tests free
// a slot by refunding an admission and waking the queue through a reload of
// the same limits (an unchanged rate keeps the limiter and runs the wake), so
// nothing here sleeps a full minute.

const rateQueueRPM = 60

// rateTestCaller is the metering key of the headerless test request.
func rateTestCaller() string {
	return meteringKey(httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`)))
}

func rateQueueUpstream(t *testing.T) *httptest.Server {
	t.Helper()
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(`{}`))
	}))
	t.Cleanup(upstream.Close)
	return upstream
}

// drainRateBucket empties the headerless test caller's window so the next
// request finds the rate bound full: every admission spent.
func drainRateBucket(s *Server) {
	limiter := s.perCaller.Load()
	for limiter.Allow(rateTestCaller()) {
	}
}

// freeRateSlot stands in for the oldest admission leaving the 60 s window: it
// refunds one admission for the headerless test caller and wakes the queue by
// reloading the same limits, which keeps the limiter and runs the wake.
func freeRateSlot(t *testing.T, s *Server, limits gates.Limits) {
	t.Helper()
	s.perCaller.Load().Refund(rateTestCaller())
	if err := s.ApplyLimits(limits); err != nil {
		t.Fatalf("reloading the same limits must wake the queue: %v", err)
	}
}

func TestRateLimitedRequestParksInQueueAndIsAdmitted(t *testing.T) {
	upstream := rateQueueUpstream(t)
	waitMs := 3000
	limits := gates.Limits{
		RequestsPerMinute: ptr(rateQueueRPM),
		QueueWaitMs:       &waitMs,
		MaxQueued:         ptr(2),
	}
	server := serverWith(t, upstream, enforcing(limits), nil)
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

	freeRateSlot(t, server, limits)
	select {
	case <-waiterDone:
	case <-time.After(3 * time.Second):
		t.Fatal("the rate waiter must be admitted once a window slot frees")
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
	waitMs := 40 // shorter than any wait the window can report
	limits := gates.Limits{
		RequestsPerMinute: ptr(rateQueueRPM),
		QueueWaitMs:       &waitMs,
		MaxQueued:         ptr(2),
	}
	server := serverWith(t, upstream, enforcing(limits), func(cfg *Config) { cfg.Usage = logger })
	drainRateBucket(server)

	refused := probe(server, `{"model":"glm5.3"}`)
	if refused.Code != http.StatusTooManyRequests {
		t.Fatalf("a rate wait that expires must be refused, got %d", refused.Code)
	}
	assertErrorShape(t, refused, http.StatusTooManyRequests, "rate_limit_exceeded", "rate_limit_error", "per-minute budget for this caller is spent")
	wait := refused.Header().Get("Retry-After")
	seconds, err := strconv.Atoi(wait)
	if err != nil || seconds < 59 || seconds > 60 {
		t.Fatalf("the expiry refusal must carry the honest wait until the oldest admission leaves the window, got %q", wait)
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
	// The refused waiter never spent a window admission: once one slot is
	// freed, the next request is admitted and the one after it is refused
	// again — the window holds exactly the drained admissions.
	server.perCaller.Load().Refund(rateTestCaller())
	if code := probe(server, `{"model":"glm5.3"}`).Code; code != http.StatusOK {
		t.Fatalf("the freed slot must admit one request, got %d", code)
	}
	if code := probe(server, `{"model":"glm5.3"}`).Code; code != http.StatusTooManyRequests {
		t.Fatalf("a second request in the same window must still be rate-limited, got %d", code)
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
	limits := gates.Limits{
		RequestsPerMinute: ptr(rateQueueRPM),
		QueueWaitMs:       &waitMs,
		MaxQueued:         ptr(1),
	}
	server := serverWith(t, upstream, enforcing(limits), nil)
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

	freeRateSlot(t, server, limits)
	select {
	case <-waiterDone:
	case <-time.After(3 * time.Second):
		t.Fatal("the parked waiter must be admitted once a window slot frees")
	}
	if got := receiveRecorder(t, waiterCh, "the parked waiter").Code; got != http.StatusOK {
		t.Fatalf("the parked waiter must succeed, got %d", got)
	}
}

func TestRateWaiterCancellationLeavesNoTokenSpent(t *testing.T) {
	upstream := rateQueueUpstream(t)
	waitMs := 200 // long enough to cancel, short enough that the later probes run well inside the window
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

	// The cancelled waiter left the queue without spending a window
	// admission: once one slot is freed, exactly one further request is
	// admitted and the next is refused — had the departure left a spent
	// admission behind, two would pass.
	server.perCaller.Load().Refund(rateTestCaller())
	if code := probe(server, `{}`).Code; code != http.StatusOK {
		t.Fatalf("the freed slot must admit one request, got %d", code)
	}
	if code := probe(server, `{}`).Code; code != http.StatusTooManyRequests {
		t.Fatalf("a cancelled waiter must not have spent an admission: got %d on the next request", code)
	}
}

// A retry re-acquires only the concurrency slot: its rate admission was spent on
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
				t.Fatalf("retry %d must be admitted after the slot frees without a synthetic rate window, got %d", i+1, code)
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
	limits := gates.Limits{
		MaxConcurrent:     &one,
		RequestsPerMinute: ptr(rateQueueRPM),
		QueueWaitMs:       &waitMs,
		MaxQueued:         ptr(2),
	}
	server := serverWith(t, barrier.server, enforcing(limits), nil)
	// Drain only the headerless caller's window; the slot holder uses its own
	// credential and so has an untouched rate budget.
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
	// Nothing frees inside the window this quickly, and the global slot stays
	// held.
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
	// The concurrency slot is free, but the window still holds every drained
	// admission: the waiter stays queued until a window slot frees too.
	select {
	case <-waiterDone:
		t.Fatal("the rate waiter must not be admitted while the window is still full")
	default:
	}
	freeRateSlot(t, server, limits)
	select {
	case <-waiterDone:
	case <-time.After(3 * time.Second):
		t.Fatal("the rate waiter must be admitted once the slot and the window free")
	}
	if got := receiveRecorder(t, waiterCh, "the rate waiter").Code; got != http.StatusOK {
		t.Fatalf("the rate waiter must succeed after the slot frees, got %d", got)
	}
	<-holdDone
}
