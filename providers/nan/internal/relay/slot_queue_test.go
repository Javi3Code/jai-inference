package relay

import (
	"context"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/Javi3Code/nan-proxy/internal/gates"
)

// The bounded slot wait (odd/tasks/nan-relay-slot-queue.md, S3-S8): a request
// that finds its per-model or global bound full waits for a slot — bounded by
// queueWaitMs and capped by maxQueued — instead of being answered 429 at once,
// and every counter leaves correct on admission or refusal: globalHeld,
// modelHeld, the queue length, the caller's rate budget and the slot TTL.
//
// Observations are events (an upstream arrival, a queue state, a recorder),
// never durations: the only real timers are the short queue windows the tests
// state themselves, and every wait is bounded by a test deadline so a
// regression fails instead of hanging.

// slotBarrier is a test upstream that holds every request it receives until the
// test releases it — individually or all at once — and records the arrival
// order. Holding every arrival lets a test occupy a bound, watch a waiter
// queue, then free exactly one holder without releasing the rest.
type slotBarrier struct {
	server *httptest.Server

	mu         sync.Mutex
	order      []string
	held       []chan struct{}
	releaseAll chan struct{}
	allOpen    bool
}

func newSlotBarrier(t *testing.T) *slotBarrier {
	t.Helper()
	barrier := &slotBarrier{releaseAll: make(chan struct{})}
	barrier.server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(io.LimitReader(r.Body, 4096))
		release := make(chan struct{})
		barrier.mu.Lock()
		barrier.order = append(barrier.order, string(body))
		barrier.held = append(barrier.held, release)
		releaseAll := barrier.releaseAll
		barrier.mu.Unlock()
		// A closed releaseAll passes every arrival straight through; an
		// individual release channel passes its own request.
		select {
		case <-release:
		case <-releaseAll:
		}
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	t.Cleanup(func() {
		barrier.unblock()
		barrier.server.Close()
	})
	return barrier
}

// unblock releases every held request exactly once; a cleanup and an explicit
// release never race.
func (b *slotBarrier) unblock() {
	b.mu.Lock()
	defer b.mu.Unlock()
	if !b.allOpen {
		close(b.releaseAll)
		b.allOpen = true
	}
}

// releaseNth releases the n-th arrival (0-based), leaving every other held
// request held.
func (b *slotBarrier) releaseNth(n int) {
	b.mu.Lock()
	defer b.mu.Unlock()
	if n >= 0 && n < len(b.held) {
		select {
		case <-b.held[n]:
		default:
			close(b.held[n])
		}
	}
}

// count reports how many requests have reached the upstream.
func (b *slotBarrier) count() int {
	b.mu.Lock()
	defer b.mu.Unlock()
	return len(b.order)
}

// orderCopy returns a copy of the arrival order.
func (b *slotBarrier) orderCopy() []string {
	b.mu.Lock()
	defer b.mu.Unlock()
	return append([]string(nil), b.order...)
}

// startRequest fires one request at the relay in its own goroutine and reports
// the buffered recorder channel and a done channel that closes when ServeHTTP
// returns.
func startRequest(server *Server, ctx context.Context, body string) (<-chan *httptest.ResponseRecorder, <-chan struct{}) {
	recorders := make(chan *httptest.ResponseRecorder, 1)
	done := make(chan struct{})
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(body)).WithContext(ctx)
	go func() {
		defer close(done)
		recorder := httptest.NewRecorder()
		server.ServeHTTP(recorder, request)
		recorders <- recorder
	}()
	return recorders, done
}

// waitUntil polls a state predicate until it holds or the deadline passes. The
// deadline is a test bound, never the behaviour under test: the predicate is
// the observation, and a failing predicate fails the test instead of hanging.
func waitUntil(t *testing.T, what string, deadline time.Duration, predicate func() bool) {
	t.Helper()
	timer := time.NewTimer(deadline)
	defer timer.Stop()
	ticker := time.NewTicker(2 * time.Millisecond)
	defer ticker.Stop()
	for {
		if predicate() {
			return
		}
		select {
		case <-timer.C:
			t.Fatalf("timed out after %s waiting for %s", deadline, what)
		case <-ticker.C:
		}
	}
}

// holdSlot sends one request and waits until it has reached the upstream, so
// the bound it needs is provably held. Cleanup releases it.
func holdSlot(t *testing.T, server *Server, barrier *slotBarrier, body string) <-chan struct{} {
	t.Helper()
	baseline := barrier.count()
	recorders, done := startRequest(server, context.Background(), body)
	waitUntil(t, "the request to reach the upstream", 5*time.Second, func() bool { return barrier.count() > baseline })
	t.Cleanup(func() {
		barrier.unblock()
		select {
		case <-done:
		case <-time.After(5 * time.Second):
			t.Error("the held request never finished")
		}
	})
	_ = recorders
	return done
}

// assertConcurrencyRefusal pins S6's refusal contract: the same status and
// body shape as always, plus a Retry-After header of whole seconds, at least 1.
func assertConcurrencyRefusal(t *testing.T, recorder *httptest.ResponseRecorder, wantMessage string) {
	t.Helper()
	if recorder.Code != http.StatusTooManyRequests {
		t.Fatalf("a concurrency refusal answers 429, got %d: %s", recorder.Code, recorder.Body.String())
	}
	if !strings.Contains(recorder.Body.String(), "concurrency_limit") {
		t.Fatalf("the refusal must keep the concurrency_limit code, got %s", recorder.Body.String())
	}
	if wantMessage != "" && !strings.Contains(recorder.Body.String(), wantMessage) {
		t.Fatalf("the refusal must keep the bound's message (%q), got %s", wantMessage, recorder.Body.String())
	}
	header := recorder.Header().Get("Retry-After")
	if header == "" {
		t.Fatal("a concurrency refusal must carry Retry-After")
	}
	seconds, err := strconv.Atoi(header)
	if err != nil {
		t.Fatalf("Retry-After must be an integer number of seconds, got %q", header)
	}
	if seconds < 1 {
		t.Fatalf("Retry-After must be at least 1 second, got %q", header)
	}
}

// receiveRecorder reads a recorder channel with a bound, so a request that
// never answers fails the test instead of hanging it.
func receiveRecorder(t *testing.T, recorders <-chan *httptest.ResponseRecorder, what string) *httptest.ResponseRecorder {
	t.Helper()
	select {
	case recorder := <-recorders:
		return recorder
	case <-time.After(5 * time.Second):
		t.Fatalf("timed out waiting for %s", what)
		return nil
	}
}

// S8 case 1: a third request for a model capped at 2, with two held, waits and
// is admitted after a release. The queueWaitMs is left unstated, so the stated
// default is what a production gate sees.
func TestQueuedRequestWaitsAndIsAdmittedAfterRelease(t *testing.T) {
	barrier := newSlotBarrier(t)
	two := 2
	seven := 7
	gate := enforcing(gates.Limits{
		MaxConcurrent:         &seven,
		MaxConcurrentPerModel: map[string]int{"deepseek-v4-flash": two},
	})
	server := serverWith(t, barrier.server, gate, nil)

	holdSlot(t, server, barrier, `{"model":"deepseek-v4-flash"}`)
	holdSlot(t, server, barrier, `{"model":"deepseek-v4-flash"}`)

	waiterCh, waiterDone := startRequest(server, context.Background(), `{"model":"deepseek-v4-flash"}`)
	waitUntil(t, "the third request to queue for its model's cap", 3*time.Second, func() bool {
		return server.queuedWaiters() == 1
	})

	// It waits: while the bound is full nothing is answered at once.
	select {
	case <-waiterDone:
		t.Fatal("the third request must wait for the release, not be answered at once")
	case <-time.After(20 * time.Millisecond):
	}
	if got := server.Metrics.Queued.Load(); got != 1 {
		t.Fatalf("the request that had to wait must be counted once, got %d", got)
	}

	barrier.unblock()
	recorder := receiveRecorder(t, waiterCh, "the queued request to be admitted after the release")
	if recorder.Code != http.StatusOK {
		t.Fatalf("the queued request must be admitted once a token frees, got %d: %s", recorder.Code, recorder.Body.String())
	}
	<-waiterDone

	if got := server.queuedWaiters(); got != 0 {
		t.Fatalf("%d requests are still queued after the admission, want 0", got)
	}
	if got := server.Metrics.RejectedBusy.Load(); got != 0 {
		t.Fatalf("an admitted waiter is not a refusal, %d refusals counted", got)
	}
	order := barrier.orderCopy()
	if len(order) != 3 {
		t.Fatalf("the upstream must receive exactly the two holders and the admitted waiter, got %d arrivals: %v", len(order), order)
	}
	for i, body := range order {
		if !strings.Contains(body, "deepseek-v4-flash") {
			t.Fatalf("arrival %d is %q, want the deepseek request", i, body)
		}
	}
	waitUntil(t, "every token to return", 5*time.Second, func() bool {
		return server.globalInFlight() == 0 && server.modelInFlight("deepseek-v4-flash") == 0
	})
}

// S8 case 2: a wait that expires answers 429 concurrency_limit with
// Retry-After, consumes no slot and no rate token. The rate bucket is the
// proof: with two tokens, the holder spends one, the expired waiter spends and
// refunds the other, so the next request is admitted only if the refund held.
func TestExpiredWaitAnswers429WithRetryAfterAndSpendsNothing(t *testing.T) {
	barrier := newSlotBarrier(t)
	one := 1
	two := 2
	waitMs := 300
	gate := enforcing(gates.Limits{
		MaxConcurrent:     &one,
		RequestsPerMinute: &two,
		QueueWaitMs:       &waitMs,
	})
	server := serverWith(t, barrier.server, gate, nil)

	heldDone := holdSlot(t, server, barrier, `{"model":"gemma4"}`)

	waiterCh, waiterDone := startRequest(server, context.Background(), `{"model":"gemma4"}`)
	waitUntil(t, "the request to queue", 3*time.Second, func() bool {
		return server.queuedWaiters() == 1
	})

	select {
	case <-waiterDone:
	case <-time.After(5 * time.Second):
		t.Fatal("the stated wait window must expire")
	}
	recorder := receiveRecorder(t, waiterCh, "the expired wait to be answered")
	assertConcurrencyRefusal(t, recorder, "up to 1 requests may run at once")

	if got := server.Metrics.RejectedBusy.Load(); got != 1 {
		t.Fatalf("the timeout is a concurrency refusal, counted %d, want 1", got)
	}
	if got := server.Metrics.Queued.Load(); got != 1 {
		t.Fatalf("the request that had to wait must be counted once, got %d", got)
	}
	// No slot spent: the holder still holds the only token.
	if got := server.globalInFlight(); got != 1 {
		t.Fatalf("the expired waiter spent a slot: %d held, want 1", got)
	}
	if got := server.queuedWaiters(); got != 0 {
		t.Fatalf("the expired waiter must leave the queue, %d still queued", got)
	}

	// No rate token spent: the holder used one of the two, the expired waiter
	// spent and refunded the other, so this request is admitted.
	barrier.unblock()
	<-heldDone
	expectAdmitted(t, server, `{"model":"gemma4"}`)
	if got := server.globalInFlight(); got != 0 {
		t.Fatalf("%d global tokens are still held after everything finished, want 0", got)
	}
}

// S8 case 3: a full queue sheds the next request at once. maxQueued 1 with one
// waiter in the queue: the arrival that finds the queue full is refused without
// waiting, while the waiter already queued keeps its place.
func TestFullQueueShedsTheNextRequestAtOnce(t *testing.T) {
	barrier := newSlotBarrier(t)
	one := 1
	oneQueued := 1
	gate := enforcing(gates.Limits{
		MaxConcurrent: &one,
		MaxQueued:     &oneQueued,
		// queueWaitMs unstated: the default window is what the waiter waits.
	})
	server := serverWith(t, barrier.server, gate, nil)

	heldDone := holdSlot(t, server, barrier, `{"model":"gemma4"}`)

	waiterCh, _ := startRequest(server, context.Background(), `{"model":"gemma4"}`)
	waitUntil(t, "the first request to queue", 3*time.Second, func() bool {
		return server.queuedWaiters() == 1
	})

	// The queue holds its one waiter, so the next request sheds at once — while
	// the bound is still full, which is what proves it was shed and not waited.
	shedCh, shedDone := startRequest(server, context.Background(), `{"model":"gemma4"}`)
	select {
	case <-shedDone:
	case <-time.After(5 * time.Second):
		t.Fatal("a full queue must shed the next request at once, not queue it")
	}
	shed := receiveRecorder(t, shedCh, "the shed request to be answered")
	assertConcurrencyRefusal(t, shed, "up to 1 requests may run at once")

	if got := server.queuedWaiters(); got != 1 {
		t.Fatalf("the shed request must not join the queue, %d waiters, want 1", got)
	}
	if got := server.Metrics.Queued.Load(); got != 1 {
		t.Fatalf("only the waiter that queued counts as queued, got %d", got)
	}
	if got := server.Metrics.RejectedBusy.Load(); got != 1 {
		t.Fatalf("the shed refusal counts once, got %d", got)
	}
	if got := server.globalInFlight(); got != 1 {
		t.Fatalf("the shed request spent a slot: %d held, want 1", got)
	}

	// The waiter keeps its place and is admitted once the release frees the bound.
	barrier.unblock()
	<-heldDone
	recorder := receiveRecorder(t, waiterCh, "the queued waiter to be admitted after the release")
	if recorder.Code != http.StatusOK {
		t.Fatalf("the waiter must still be admitted after the shed, got %d: %s", recorder.Code, recorder.Body.String())
	}
}

// S8 case 4: queueWaitMs 0 keeps today's instant refusal — the bound full, the
// next request answered at once, nothing queued.
func TestQueueWaitMsZeroKeepsInstantRefusal(t *testing.T) {
	barrier := newSlotBarrier(t)
	one := 1
	zero := 0
	gate := enforcing(gates.Limits{
		MaxConcurrent: &one,
		QueueWaitMs:   &zero,
	})
	server := serverWith(t, barrier.server, gate, nil)

	heldDone := holdSlot(t, server, barrier, `{"model":"gemma4"}`)

	refusedCh, refusedDone := startRequest(server, context.Background(), `{"model":"gemma4"}`)
	select {
	case <-refusedDone:
	case <-time.After(5 * time.Second):
		t.Fatal("queueWaitMs 0 must refuse at once, not wait")
	}
	recorder := receiveRecorder(t, refusedCh, "the instant refusal to be answered")
	assertConcurrencyRefusal(t, recorder, "up to 1 requests may run at once")

	if got := server.queuedWaiters(); got != 0 {
		t.Fatalf("queueWaitMs 0 must queue nothing, %d waiters", got)
	}
	if got := server.Metrics.Queued.Load(); got != 0 {
		t.Fatalf("queueWaitMs 0 must count no queued request, got %d", got)
	}
	if got := server.Metrics.RejectedBusy.Load(); got != 1 {
		t.Fatalf("the instant refusal counts once, got %d", got)
	}
	barrier.unblock()
	<-heldDone
}

// S8 case 5: a waiter blocked only by its own model's cap does not stop a
// waiter for another model whose bounds are satisfiable. Two deepseek requests
// fill the model's cap and two glm requests fill the global queue; freeing one
// glm token admits the glm waiter while the deepseek waiter keeps waiting.
func TestModelBlockedWaiterDoesNotBlockAnotherModel(t *testing.T) {
	barrier := newSlotBarrier(t)
	four := 4
	two := 2
	longWait := 5000
	gate := enforcing(gates.Limits{
		MaxConcurrent:         &four,
		QueueWaitMs:           &longWait,
		MaxConcurrentPerModel: map[string]int{"deepseek-v4-flash": two},
	})
	server := serverWith(t, barrier.server, gate, nil)

	deepseek := `{"model":"deepseek-v4-flash"}`
	glm := `{"model":"glm5.3-flash"}`
	holdSlot(t, server, barrier, deepseek)
	holdSlot(t, server, barrier, deepseek)
	holdSlot(t, server, barrier, glm)
	holdSlot(t, server, barrier, glm) // the global queue is now full

	modelBlockedCh, modelBlockedDone := startRequest(server, context.Background(), deepseek)
	waitUntil(t, "the deepseek waiter to queue", 3*time.Second, func() bool {
		return server.queuedWaiters() == 1
	})
	otherCh, otherDone := startRequest(server, context.Background(), glm)
	waitUntil(t, "the glm waiter to queue", 3*time.Second, func() bool {
		return server.queuedWaiters() == 2
	})

	// Free exactly one global token without touching the deepseek pool: the
	// first glm holder finishes, so the glm waiter's bounds are satisfiable and
	// the deepseek waiter's are not.
	barrier.releaseNth(2)
	waitUntil(t, "the glm waiter to be admitted while the deepseek pool stays full", 5*time.Second, func() bool {
		order := barrier.orderCopy()
		return len(order) == 5 && order[4] == glm
	})

	if got := server.queuedWaiters(); got != 1 {
		t.Fatalf("the deepseek waiter must still wait, %d queued, want 1", got)
	}
	select {
	case <-modelBlockedDone:
		t.Fatal("another model's capacity must not release the model-blocked waiter")
	case <-time.After(20 * time.Millisecond):
	}

	// The deepseek pool frees with the holders: the waiter is then admitted.
	barrier.unblock()
	recorder := receiveRecorder(t, modelBlockedCh, "the deepseek waiter to be admitted after its pool frees")
	if recorder.Code != http.StatusOK {
		t.Fatalf("the deepseek waiter must be admitted once its pool frees, got %d: %s", recorder.Code, recorder.Body.String())
	}
	<-modelBlockedDone
	glmRecorder := receiveRecorder(t, otherCh, "the glm waiter's answer")
	if glmRecorder.Code != http.StatusOK {
		t.Fatalf("the glm waiter must finish with 200, got %d", glmRecorder.Code)
	}
	<-otherDone
	order := barrier.orderCopy()
	if len(order) != 6 {
		t.Fatalf("the upstream must receive exactly six requests, got %d: %v", len(order), order)
	}
	if order[4] != glm || order[5] != deepseek {
		t.Fatalf("the admission order must be the glm waiter then the deepseek waiter, got %v", order)
	}
	waitUntil(t, "every token to return", 5*time.Second, func() bool {
		return server.globalInFlight() == 0 && server.modelInFlight("deepseek-v4-flash") == 0
	})
}

// S8 case 5's ordering rule, seen from the queue side: a client that goes away
// while queued leaves the queue promptly, holds no slot, is never forwarded and
// leaks no count — and its rate token comes back.
func TestCancelledWaiterLeavesTheQueueWithoutLeaking(t *testing.T) {
	barrier := newSlotBarrier(t)
	one := 1
	two := 2
	// The named model's pool mirrors the global bound, so the waiter waits with
	// a model token at stake — the leak check then covers the model count too.
	gate := enforcing(gates.Limits{
		MaxConcurrent:         &one,
		RequestsPerMinute:     &two,
		MaxConcurrentPerModel: map[string]int{"gemma4": 1},
	})
	server := serverWith(t, barrier.server, gate, nil)

	heldDone := holdSlot(t, server, barrier, `{"model":"gemma4"}`)

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	waiterCh, waiterDone := startRequest(server, ctx, `{"model":"gemma4"}`)
	waitUntil(t, "the request to queue", 3*time.Second, func() bool {
		return server.queuedWaiters() == 1
	})

	cancel()
	select {
	case <-waiterDone:
	case <-time.After(5 * time.Second):
		t.Fatal("a cancelled waiter must leave the queue promptly")
	}
	// The cancelled request never answered: its connection is gone, so the
	// relay writes nothing.
	select {
	case <-waiterCh:
		// A recorder landing here is harmless: the point is that ServeHTTP
		// returned and nothing was forwarded.
	default:
	}

	if got := server.queuedWaiters(); got != 0 {
		t.Fatalf("the cancelled waiter must leave the queue, %d still queued", got)
	}
	if got := server.globalInFlight(); got != 1 {
		t.Fatalf("the cancelled waiter leaked a global token: %d held, want the holder's 1", got)
	}
	if got := server.modelInFlight("gemma4"); got != 1 {
		t.Fatalf("the cancelled waiter leaked a model token: %d held, want the holder's 1", got)
	}
	if got := server.Metrics.RejectedBusy.Load(); got != 0 {
		t.Fatalf("a client departure is not a refusal, %d counted", got)
	}
	if got := barrier.count(); got != 1 {
		t.Fatalf("the cancelled waiter must never be forwarded, the upstream saw %d requests", got)
	}

	// The rate token came back: with a two-token bucket the holder spent one
	// and the cancelled waiter spent and refunded the other, so the next
	// request is admitted.
	barrier.unblock()
	<-heldDone
	expectAdmitted(t, server, `{"model":"gemma4"}`)
	waitUntil(t, "every token to return", 5*time.Second, func() bool {
		return server.globalInFlight() == 0 && server.modelInFlight("gemma4") == 0
	})
}

// S8 case 7: among satisfiable waiters admission is in arrival order (FIFO).
// One slot of a named model, one holder, two waiters in arrival order: freeing
// the holder admits the first waiter — which then holds the pool the second
// waits on — and the second is admitted only when the first finishes.
func TestSatisfiableWaitersAreAdmittedInArrivalOrder(t *testing.T) {
	barrier := newSlotBarrier(t)
	four := 4
	one := 1
	longWait := 5000
	gate := enforcing(gates.Limits{
		MaxConcurrent:         &four,
		QueueWaitMs:           &longWait,
		MaxConcurrentPerModel: map[string]int{"fifo-model": one},
	})
	server := serverWith(t, barrier.server, gate, nil)

	fifo := `{"model":"fifo-model"}`
	holderDone := holdSlot(t, server, barrier, fifo)

	firstCh, firstDone := startRequest(server, context.Background(), fifo)
	waitUntil(t, "the first waiter to queue", 3*time.Second, func() bool {
		return server.queuedWaiters() == 1
	})
	secondCh, secondDone := startRequest(server, context.Background(), fifo)
	waitUntil(t, "the second waiter to queue", 3*time.Second, func() bool {
		return server.queuedWaiters() == 2
	})

	// The holder finishes: the wake admits the FIFO head, which then holds the
	// model's only slot; the second waiter must keep waiting.
	barrier.releaseNth(0)
	waitUntil(t, "the first waiter to be admitted", 5*time.Second, func() bool {
		return barrier.count() == 2
	})
	if got := server.queuedWaiters(); got != 1 {
		t.Fatalf("the second waiter must still wait for the first, %d queued, want 1", got)
	}
	select {
	case <-secondDone:
		t.Fatal("the second waiter must not overtake the FIFO head")
	case <-time.After(20 * time.Millisecond):
	}

	// The first waiter finishes: its release wakes the second, which reaches the
	// upstream and is held there until the test releases it.
	barrier.releaseNth(1)
	first := receiveRecorder(t, firstCh, "the first waiter to finish")
	if first.Code != http.StatusOK {
		t.Fatalf("the first waiter must finish with 200, got %d", first.Code)
	}
	<-firstDone
	waitUntil(t, "the second waiter to be admitted", 5*time.Second, func() bool {
		return barrier.count() == 3
	})
	barrier.releaseNth(2)
	second := receiveRecorder(t, secondCh, "the second waiter's answer")
	if second.Code != http.StatusOK {
		t.Fatalf("the second waiter must finish with 200, got %d", second.Code)
	}
	<-secondDone
	_ = holderDone

	order := barrier.orderCopy()
	if len(order) != 3 || order[0] != fifo || order[1] != fifo || order[2] != fifo {
		t.Fatalf("the arrival order must be holder, first waiter, second waiter: %v", order)
	}
	waitUntil(t, "every token to return", 5*time.Second, func() bool {
		return server.globalInFlight() == 0 && server.modelInFlight("fifo-model") == 0
	})
}

// S8 case 8: the global bound waits and refuses exactly like a per-model bound:
// a waiter on the global queue is admitted after a release, and an expired wait
// on the global queue answers the same 429 shape with Retry-After.
func TestGlobalBoundWaitsAndRefusesLikeThePerModelBound(t *testing.T) {
	t.Run("the global bound waits and admits after a release", func(t *testing.T) {
		barrier := newSlotBarrier(t)
		one := 1
		longWait := 5000
		gate := enforcing(gates.Limits{MaxConcurrent: &one, QueueWaitMs: &longWait})
		server := serverWith(t, barrier.server, gate, nil)

		heldDone := holdSlot(t, server, barrier, `{"model":"gemma4"}`)
		waiterCh, waiterDone := startRequest(server, context.Background(), `{"model":"gemma4"}`)
		waitUntil(t, "the request to queue on the global bound", 3*time.Second, func() bool {
			return server.queuedWaiters() == 1
		})

		barrier.unblock()
		<-heldDone
		recorder := receiveRecorder(t, waiterCh, "the global-bound waiter to be admitted")
		if recorder.Code != http.StatusOK {
			t.Fatalf("the global-bound waiter must be admitted after the release, got %d: %s", recorder.Code, recorder.Body.String())
		}
		<-waiterDone
		if got := server.queuedWaiters(); got != 0 {
			t.Fatalf("%d waiters remain after the admission, want 0", got)
		}
	})

	t.Run("the global bound refuses an expired wait like a per-model bound", func(t *testing.T) {
		barrier := newSlotBarrier(t)
		one := 1
		waitMs := 200
		gate := enforcing(gates.Limits{MaxConcurrent: &one, QueueWaitMs: &waitMs})
		server := serverWith(t, barrier.server, gate, nil)

		heldDone := holdSlot(t, server, barrier, `{"model":"gemma4"}`)
		waiterCh, waiterDone := startRequest(server, context.Background(), `{"model":"gemma4"}`)
		waitUntil(t, "the request to queue on the global bound", 3*time.Second, func() bool {
			return server.queuedWaiters() == 1
		})

		select {
		case <-waiterDone:
		case <-time.After(5 * time.Second):
			t.Fatal("the stated wait window must expire")
		}
		recorder := receiveRecorder(t, waiterCh, "the expired global wait to be answered")
		// The same status, code and message shape the per-model bound has,
		// with the global bound's own number.
		assertConcurrencyRefusal(t, recorder, "up to 1 requests may run at once")
		barrier.unblock()
		<-heldDone
	})
}

// S8 case 9: a reload applies new queueWaitMs/maxQueued — a raised bound wakes
// the waiters already queued — and an invalid value is refused leaving the
// current numbers in force.
func TestReloadAppliesQueueFieldsAndRefusesInvalid(t *testing.T) {
	barrier := newSlotBarrier(t)
	one := 1
	oneQueued := 1
	longWait := 5000
	gate := enforcing(gates.Limits{
		MaxConcurrent: &one,
		QueueWaitMs:   &longWait,
		MaxQueued:     &oneQueued,
	})
	server := serverWith(t, barrier.server, gate, nil)

	heldDone := holdSlot(t, server, barrier, `{"model":"gemma4"}`)
	waiterCh, _ := startRequest(server, context.Background(), `{"model":"gemma4"}`)
	waitUntil(t, "the request to queue", 3*time.Second, func() bool {
		return server.queuedWaiters() == 1
	})

	// A valid reload restates the queue fields and raises the bound: the wake
	// admits the waiter without any release.
	two := 2
	shortWait := 100
	twoQueued := 2
	if err := server.ApplyLimits(gates.Limits{
		MaxConcurrent: &two,
		QueueWaitMs:   &shortWait,
		MaxQueued:     &twoQueued,
	}); err != nil {
		t.Fatalf("a valid reload must apply: %v", err)
	}
	limits := server.Limits()
	if limits.QueueWaitMs == nil || *limits.QueueWaitMs != shortWait {
		t.Fatalf("the reloaded queueWaitMs must be %d, got %v", shortWait, limits.QueueWaitMs)
	}
	if limits.MaxQueued == nil || *limits.MaxQueued != twoQueued {
		t.Fatalf("the reloaded maxQueued must be %d, got %v", twoQueued, limits.MaxQueued)
	}
	// The wake admitted the waiter without any release: it reached the upstream,
	// which holds it until the barrier is unblocked.
	waitUntil(t, "the woken waiter to reach the upstream", 5*time.Second, func() bool {
		return barrier.count() == 2
	})
	barrier.unblock()
	recorder := receiveRecorder(t, waiterCh, "the woken waiter to be answered")
	if recorder.Code != http.StatusOK {
		t.Fatalf("the woken waiter must be forwarded, got %d: %s", recorder.Code, recorder.Body.String())
	}

	// Invalid values are refused, leaving every number in force unchanged.
	if err := server.ApplyLimits(gates.Limits{MaxConcurrent: &two, QueueWaitMs: ptr(-1)}); err == nil || !strings.Contains(err.Error(), "must be >= 0") {
		t.Fatalf("a negative queueWaitMs must be refused by the >= 0 rule, got %v", err)
	}
	if err := server.ApplyLimits(gates.Limits{MaxQueued: ptr(-2)}); err == nil || !strings.Contains(err.Error(), "must be >= 0") {
		t.Fatalf("a negative maxQueued must be refused by the >= 0 rule, got %v", err)
	}
	limits = server.Limits()
	if limits.QueueWaitMs == nil || *limits.QueueWaitMs != shortWait {
		t.Fatalf("a refused reload must keep queueWaitMs %d in force, got %v", shortWait, limits.QueueWaitMs)
	}
	if limits.MaxQueued == nil || *limits.MaxQueued != twoQueued {
		t.Fatalf("a refused reload must keep maxQueued %d in force, got %v", twoQueued, limits.MaxQueued)
	}
	if limits.MaxConcurrent == nil || *limits.MaxConcurrent != two {
		t.Fatalf("a refused reload must keep maxConcurrent %d in force, got %v", two, limits.MaxConcurrent)
	}
	barrier.unblock()
	<-heldDone
}

// S4's startup validation: a negative queueWaitMs or maxQueued is an invalid
// config the relay refuses to be built with, while 0 is a meaningful statement
// (instant refusal, no queueing) and is accepted.
func TestNewRefusesNegativeQueueFields(t *testing.T) {
	upstream, err := url.Parse("http://127.0.0.1:1/v1")
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}

	cases := []struct {
		name   string
		limits gates.Limits
		want   string
	}{
		{"a negative queueWaitMs", gates.Limits{MaxConcurrent: ptr(2), QueueWaitMs: ptr(-1)}, "queueWaitMs must be >= 0"},
		{"a negative maxQueued", gates.Limits{MaxConcurrent: ptr(2), MaxQueued: ptr(-1)}, "maxQueued must be >= 0"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if _, err := New(Config{Gate: enforcing(tc.limits), Upstream: upstream, Budget: testGuard(t)}); err == nil {
				t.Fatal("a negative queue field must be refused as a configuration defect")
			} else if !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("the refusal must state the rule (%q), got %q", tc.want, err)
			}
		})
	}

	t.Run("zero is a meaningful statement and is accepted", func(t *testing.T) {
		server := serverWith(t, nil, enforcing(gates.Limits{MaxConcurrent: ptr(2), QueueWaitMs: ptr(0), MaxQueued: ptr(0)}), nil)
		limits := server.Limits()
		if limits.QueueWaitMs == nil || *limits.QueueWaitMs != 0 || limits.MaxQueued == nil || *limits.MaxQueued != 0 {
			t.Fatalf("stated zeros must survive as stated, got %v / %v", limits.QueueWaitMs, limits.MaxQueued)
		}
	})
}
