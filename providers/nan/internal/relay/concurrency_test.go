package relay

import (
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/Javi3Code/nan-proxy/internal/gates"
)

// The invariant these tests pin: maxConcurrent is a hard bound on what the relay
// forwards upstream, and the uniform per-model cap (maxConcurrentPerModel, one
// positive integer) is a CAP on every model name a request names, never a
// reservation and never extra capacity on top of the whole: a request naming a
// model holds one token of that model's dynamically created bucket AND one
// global queue token, so a burst of one model can never occupy global capacity
// another model needs. The global queue stays the hard total: in flight never
// exceeds maxConcurrent. A request naming no model is bounded by the global cap
// only.
//
// Every observation here is an event, never a duration: a request that reached
// the test upstream is a request the relay is forwarding, so counting arrivals
// counts in-flight requests without a clock.
//
// The refusal tests here state queueWaitMs 0, which keeps the instant refusal
// they pin (S4 of the slot-queue feature: 0 preserves today's refusal at once);
// the bounded wait that is the new default is covered in slot_queue_test.go.

// concurrencyBarrier is a test upstream that holds the first `holds` requests it
// receives until the test releases them, and records how many requests it is
// holding at once. Later arrivals pass straight through, so a test can prove
// capacity came back without rebuilding the server.
type concurrencyBarrier struct {
	server *httptest.Server

	mu       sync.Mutex
	arrived  int64
	changed  chan struct{} // closed on every arrival, then replaced
	inFlight int64
	peak     int64
	holds    int64
	held     int64
	release  chan struct{}
	open     bool
}

func newConcurrencyBarrier(t *testing.T, holds int) *concurrencyBarrier {
	t.Helper()
	barrier := &concurrencyBarrier{
		changed: make(chan struct{}),
		holds:   int64(holds),
		release: make(chan struct{}),
	}
	barrier.server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		barrier.mu.Lock()
		barrier.arrived++
		close(barrier.changed)
		barrier.changed = make(chan struct{})
		barrier.inFlight++
		if barrier.inFlight > barrier.peak {
			barrier.peak = barrier.inFlight
		}
		barrier.held++
		hold := barrier.held <= barrier.holds
		release := barrier.release
		barrier.mu.Unlock()

		if hold {
			<-release
		}

		barrier.mu.Lock()
		barrier.inFlight--
		barrier.mu.Unlock()
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	t.Cleanup(func() {
		barrier.unblock()
		barrier.server.Close()
	})
	return barrier
}

// unblock releases every request the upstream is holding. It is idempotent, so a
// test cleanup and an explicit release never race.
func (b *concurrencyBarrier) unblock() {
	b.mu.Lock()
	defer b.mu.Unlock()
	if !b.open {
		close(b.release)
		b.open = true
	}
}

// snapshot reports how many requests have reached the upstream, and a channel
// that is closed on the next arrival.
func (b *concurrencyBarrier) snapshot() (int64, <-chan struct{}) {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.arrived, b.changed
}

// heldPeak is the most requests the upstream ever held at once, which is the most
// the relay was forwarding at once.
func (b *concurrencyBarrier) heldPeak() int64 {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.peak
}

// forward starts one request and reports whether it reached the upstream before
// it answered. A request the relay refuses answers without one, so the race
// between the two events decides, and neither branch waits on a clock.
func (b *concurrencyBarrier) forward(server *Server, body string) (recorder *httptest.ResponseRecorder, forwarded bool) {
	baseline, _ := b.snapshot()
	outcome := make(chan *httptest.ResponseRecorder, 1)
	go func() { outcome <- probe(server, body) }()
	for {
		arrived, changed := b.snapshot()
		if arrived > baseline {
			// The relay forwarded it. The caller reports that as the failure it
			// is, so the held request is released instead of hanging the test.
			b.unblock()
			return <-outcome, true
		}
		select {
		case recorder := <-outcome:
			return recorder, false
		case <-changed:
		}
	}
}

// hold sends one request and returns once it has reached the upstream, which is
// the proof that the tokens it needs are held. Cleanup releases it.
func hold(t *testing.T, server *Server, barrier *concurrencyBarrier, body string) <-chan struct{} {
	t.Helper()
	baseline, _ := barrier.snapshot()
	finished := make(chan struct{})
	go func() {
		defer close(finished)
		server.ServeHTTP(httptest.NewRecorder(), httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(body)))
	}()
	for {
		arrived, changed := barrier.snapshot()
		if arrived > baseline {
			break
		}
		select {
		case <-finished:
			t.Fatalf("the relay refused %s instead of forwarding it", body)
		case <-changed:
		}
	}
	t.Cleanup(func() {
		barrier.unblock()
		<-finished
	})
	return finished
}

// expectRefused sends one request the relay must refuse and returns its
// recorder. A request forwarded instead would hold an upstream request until
// cleanup, so it is released here and reported as the failure it is.
func expectRefused(t *testing.T, server *Server, barrier *concurrencyBarrier, body string) *httptest.ResponseRecorder {
	t.Helper()
	recorder, forwarded := barrier.forward(server, body)
	if forwarded {
		t.Fatalf("the relay forwarded %s while every bound it may use was spent", body)
	}
	return recorder
}

// expectAdmitted sends one request the relay must forward and returns its
// recorder. The barrier must be unblocked already: the point is the answer, not
// the in-flight accounting.
func expectAdmitted(t *testing.T, server *Server, body string) *httptest.ResponseRecorder {
	t.Helper()
	recorder := probe(server, body)
	if recorder.Code != http.StatusOK {
		t.Fatalf("the relay must forward %s, got %d: %s", body, recorder.Code, recorder.Body.String())
	}
	return recorder
}

// probe sends one request to completion and returns its recorder.
func probe(server *Server, body string) *httptest.ResponseRecorder {
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(body)))
	return recorder
}

// runConcurrent fires every body at once and reports how many the relay admitted
// (observed at the upstream) and the statuses it refused with. Each request
// produces exactly one observation — an admitted one announces its arrival and
// only returns after the barrier is released, a refused one returns its status —
// so the counts are exact and nothing waits on a clock.
func runConcurrent(t *testing.T, server *Server, barrier *concurrencyBarrier, bodies []string) (int, []int) {
	t.Helper()
	baseline, _ := barrier.snapshot()
	start := make(chan struct{})
	refused := make(chan int, len(bodies))
	var wg sync.WaitGroup
	for _, body := range bodies {
		wg.Add(1)
		go func() {
			defer wg.Done()
			<-start
			recorder := probe(server, body)
			if recorder.Code != http.StatusOK {
				refused <- recorder.Code
			}
		}()
	}
	finished := make(chan struct{})
	go func() { wg.Wait(); close(finished) }()
	close(start)

	statuses := []int{}
	for {
		arrived, changed := barrier.snapshot()
		admitted := int(arrived - baseline)
		if admitted+len(statuses) >= len(bodies) {
			break
		}
		select {
		case code := <-refused:
			statuses = append(statuses, code)
		case <-changed:
		}
	}
	barrier.unblock()
	<-finished
	arrived, _ := barrier.snapshot()
	return int(arrived - baseline), statuses
}

// TestUniformCapBoundsEachNamedModelAndRefusesTheRest is S2's core case: with
// the uniform per-model cap 2 and maxConcurrent 7, eight concurrent requests
// naming one model admit exactly the cap (2) and refuse the rest — a burst of
// one model never fills the whole global pool, and the refusal names the
// model's own bucket, not the global bound.
func TestUniformCapBoundsEachNamedModelAndRefusesTheRest(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 8)
	seven := 7
	two := 2
	server := serverWith(t, barrier.server, enforcing(gates.Limits{MaxConcurrent: &seven, MaxConcurrentPerModel: &two, QueueWaitMs: ptr(0)}), nil)

	bodies := make([]string, 8)
	for i := range bodies {
		bodies[i] = `{"model":"unlisted-model"}`
	}
	admitted, refused := runConcurrent(t, server, barrier, bodies)

	if admitted != 2 {
		t.Fatalf("eight concurrent requests against the uniform cap 2 must forward exactly 2, got %d", admitted)
	}
	if len(refused) != 6 {
		t.Fatalf("the six requests above the cap must be refused, got %v", refused)
	}
	for _, code := range refused {
		if code != http.StatusTooManyRequests {
			t.Fatalf("a refused request answers 429, got %d", code)
		}
	}
	if peak := barrier.heldPeak(); peak != 2 {
		t.Fatalf("the relay forwarded %d requests upstream at once, want the cap 2", peak)
	}
	if busy := server.Metrics.RejectedBusy.Load(); busy != 6 {
		t.Fatalf("the refusals must be counted once each as concurrency refusals, got %d", busy)
	}
}

// TestIndependentModelBucketsEachRunUnderTheirOwnCap is S2's dynamic-bucket
// case: two arbitrary model names each get the uniform cap in an independent
// bucket — four requests across the two buckets (two each, under the cap) are
// all admitted while the global queue has room, and no refusal is recorded.
func TestIndependentModelBucketsEachRunUnderTheirOwnCap(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 0)
	seven := 7
	two := 2
	gate := enforcing(gates.Limits{MaxConcurrent: &seven, MaxConcurrentPerModel: &two})
	logger, path := logIn(t)
	server := serverWith(t, barrier.server, gate, func(cfg *Config) { cfg.Usage = logger })

	expectAdmitted(t, server, `{"model":"alpha-model"}`)
	expectAdmitted(t, server, `{"model":"alpha-model"}`)
	expectAdmitted(t, server, `{"model":"beta-model"}`)
	expectAdmitted(t, server, `{"model":"beta-model"}`)

	if busy := server.Metrics.RejectedBusy.Load(); busy != 0 {
		t.Fatalf("two buckets under the uniform cap must not be refused while the global queue is empty, %d refusals", busy)
	}
	for _, record := range readLog(t, path) {
		if strings.HasPrefix(record.Rejected, "concurrency") {
			t.Fatalf("nothing was refused, so no concurrency refusal may be recorded: %+v", record)
		}
	}
	if held := server.globalInFlight(); held != 0 {
		t.Fatalf("%d global tokens are still held by finished requests, want 0", held)
	}
}

// TestGlobalQueueStaysTheHardBoundAcrossModelBuckets is S13 and S14: every
// model bucket spends the same global queue, and the queue stays the single
// hard bound: six requests across three buckets plus one more fill the 7
// global tokens, and the next request — any model, every bucket under its cap —
// is refused by the global bound.
func TestGlobalQueueStaysTheHardBoundAcrossModelBuckets(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 8)
	seven := 7
	two := 2
	gate := enforcing(gates.Limits{MaxConcurrent: &seven, MaxConcurrentPerModel: &two, QueueWaitMs: ptr(0)})
	server := serverWith(t, barrier.server, gate, nil)

	for i := 0; i < 2; i++ {
		hold(t, server, barrier, `{"model":"alpha-model"}`)
	}
	for i := 0; i < 2; i++ {
		hold(t, server, barrier, `{"model":"beta-model"}`)
	}
	for i := 0; i < 2; i++ {
		hold(t, server, barrier, `{"model":"gamma-model"}`)
	}
	hold(t, server, barrier, `{"model":"delta-model"}`) // the seventh global token

	refused := expectRefused(t, server, barrier, `{"model":"epsilon-model"}`)
	if refused.Code != http.StatusTooManyRequests {
		t.Fatalf("the global queue is full, the next request must be refused with 429, got %d", refused.Code)
	}
	if !strings.Contains(refused.Body.String(), "up to 7 requests may run at once") {
		t.Fatalf("the refusal must name the global bound, got %s", refused.Body.String())
	}
	if peak := barrier.heldPeak(); peak != 7 {
		t.Fatalf("the relay forwarded %d requests upstream at once, want 7", peak)
	}
}

// TestGlobalBoundHoldsUnderMixedTraffic is S14: traffic across model buckets
// never forwards more than maxConcurrent requests at once. Two requests hold
// the glm5.3 bucket as well as global tokens; the remaining three of the five
// global tokens go to whichever other traffic arrives, so 7 requests admit
// exactly 5 and refuse 2.
func TestGlobalBoundHoldsUnderMixedTraffic(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 7)
	five := 5
	two := 2
	gate := enforcing(gates.Limits{MaxConcurrent: &five, MaxConcurrentPerModel: &two, QueueWaitMs: ptr(0)})
	server := serverWith(t, barrier.server, gate, nil)

	bodies := []string{
		`{"model":"glm5.3-flash"}`,
		`{"model":"glm5.3-flash"}`,
		`{"model":"mimo-v2.6-flash"}`,
		`{"model":"unlisted-a"}`,
		`{"model":"unlisted-b"}`,
		`{"model":"unlisted-c"}`,
		`{"model":"unlisted-d"}`,
	}
	admitted, refused := runConcurrent(t, server, barrier, bodies)

	if admitted != 5 {
		t.Fatalf("the global queue is the hard bound: at most 5 of the 7 requests may run at once, got %d", admitted)
	}
	if len(refused) != 2 {
		t.Fatalf("the two requests above the global bound must be refused, got %v", refused)
	}
	for _, code := range refused {
		if code != http.StatusTooManyRequests {
			t.Fatalf("a refused request answers 429, got %d", code)
		}
	}
	if peak := barrier.heldPeak(); peak > 5 {
		t.Fatalf("the relay forwarded %d requests upstream at once, above maxConcurrent 5", peak)
	}
}

// TestUniformCapBoundsABurstToOneModel is S13 under the uniform cap: a burst of
// one model is capped by the cap, not by maxConcurrent alone. With
// maxConcurrent 4 and the uniform cap 2, five concurrent requests naming one
// model admit 2 and refuse 3: the cap reserves nothing away from other models,
// but the global pool does not fall to one model's burst either.
func TestUniformCapBoundsABurstToOneModel(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 5)
	four := 4
	two := 2
	gate := enforcing(gates.Limits{MaxConcurrent: &four, MaxConcurrentPerModel: &two, QueueWaitMs: ptr(0)})
	server := serverWith(t, barrier.server, gate, nil)

	bodies := make([]string, 5)
	for i := range bodies {
		bodies[i] = `{"model":"gemma4"}`
	}
	admitted, refused := runConcurrent(t, server, barrier, bodies)

	if admitted != 2 {
		t.Fatalf("traffic for one model is bounded by the uniform cap 2, forwarded %d at once", admitted)
	}
	if len(refused) != 3 || refused[0] != http.StatusTooManyRequests {
		t.Fatalf("the three requests above the cap must be refused with 429, got %v", refused)
	}
	if peak := barrier.heldPeak(); peak != 2 {
		t.Fatalf("the relay forwarded %d requests for one model upstream at once, want 2", peak)
	}
}

// TestPerModelCapRefusesWhileGlobalTokensRemain is S13-S15's named-model case: a
// model's own bucket still holds and refuses for itself, saying that model's
// cap, while the global pool has room for other models and their traffic.
func TestPerModelCapRefusesWhileGlobalTokensRemain(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 5)
	seven := 7
	three := 3
	gate := enforcing(gates.Limits{MaxConcurrent: &seven, MaxConcurrentPerModel: &three, QueueWaitMs: ptr(0)})
	logger, path := logIn(t)
	server := serverWith(t, barrier.server, gate, func(cfg *Config) { cfg.Usage = logger })

	for i := 0; i < 3; i++ {
		hold(t, server, barrier, `{"model":"glm5.3-flash"}`)
	}

	refusal := expectRefused(t, server, barrier, `{"model":"glm5.3-flash"}`)
	if refusal.Code != http.StatusTooManyRequests {
		t.Fatalf("the model's own pool is spent, got %d", refusal.Code)
	}
	if !strings.Contains(refusal.Body.String(), "up to 3 concurrent requests for model glm5.3-flash") {
		t.Fatalf("the refusal must name the model's own bound, got %s", refusal.Body.String())
	}
	for _, wording := range []string{"unreserved", "reserved", "share", "unlisted"} {
		if strings.Contains(refusal.Body.String(), wording) {
			t.Fatalf("a refusal must not mention a %q that does not exist, got %s", wording, refusal.Body.String())
		}
	}

	// The refusal is the model's, not the gate's: another model still runs.
	hold(t, server, barrier, `{"model":"gemma4"}`)

	named := false
	for _, record := range readLog(t, path) {
		if record.Rejected == "concurrency:glm5.3-flash" {
			named = true
			if got := answeredStatus(t, record); got != http.StatusTooManyRequests {
				t.Fatalf("the named-model refusal carries status %d, want 429", got)
			}
		}
		if record.Rejected == "concurrency" {
			t.Fatalf("the model pool refused, so the global bound must not be reported as the one hit: %+v", record)
		}
	}
	if !named {
		t.Fatal("a per-model refusal must stay visible in the usage log as concurrency:<model>")
	}
}

// TestNamedModelRefusedByGlobalBoundSaysTheGlobalBound is S16: a burst of other
// traffic can occupy global capacity a model needs, and when it does the refusal
// says the global bound refused it, not the model's own bucket — in the body and
// in telemetry. The bucket token taken before the queue refusal is handed back,
// so nothing leaks.
func TestNamedModelRefusedByGlobalBoundSaysTheGlobalBound(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 4)
	three := 3
	gate := enforcing(gates.Limits{MaxConcurrent: &three, MaxConcurrentPerModel: &three, QueueWaitMs: ptr(0)})
	logger, path := logIn(t)
	server := serverWith(t, barrier.server, gate, func(cfg *Config) { cfg.Usage = logger })

	// Other traffic fills the whole global queue; the named bucket is untouched.
	hold(t, server, barrier, `{"model":"gemma4"}`)
	hold(t, server, barrier, `{"model":"qwen4"}`)
	hold(t, server, barrier, `{"model":"unlisted-c"}`)

	refusal := expectRefused(t, server, barrier, `{"model":"glm5.3-flash"}`)
	if refusal.Code != http.StatusTooManyRequests {
		t.Fatalf("the global queue is full, the named request must be refused with 429, got %d", refusal.Code)
	}
	if !strings.Contains(refusal.Body.String(), "up to 3 requests may run at once") {
		t.Fatalf("the refusal must name the global bound, got %s", refusal.Body.String())
	}
	for _, wording := range []string{"glm5.3-flash", "pool", "share", "unlisted"} {
		if strings.Contains(refusal.Body.String(), wording) {
			t.Fatalf("a global-bound refusal must not blame the model's bucket (%q), got %s", wording, refusal.Body.String())
		}
	}
	if held := server.modelInFlight("glm5.3-flash"); held != 0 {
		t.Fatalf("the queue refusal kept %d model tokens, want 0", held)
	}
	if held := server.globalInFlight(); held != 3 {
		t.Fatalf("%d global tokens are held, want the 3 in flight", held)
	}

	globalLogged := false
	for _, record := range readLog(t, path) {
		if record.Rejected == "concurrency:glm5.3-flash" {
			t.Fatalf("the global bound refused, so the model pool must not be reported: %+v", record)
		}
		if record.Rejected == "concurrency" {
			globalLogged = true
			if got := answeredStatus(t, record); got != http.StatusTooManyRequests {
				t.Fatalf("the global refusal carries status %d, want 429", got)
			}
		}
	}
	if !globalLogged {
		t.Fatal("a global-bound refusal of a named model must be recorded as concurrency")
	}
}

// TestModelBucketRefusalSpendsNoGlobalToken is the R3 ordering rule: a request
// refused by its own bucket must spend no global token, so the global capacity
// stays exactly where it was for everyone else.
func TestModelBucketRefusalSpendsNoGlobalToken(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 4)
	four := 4
	one := 1
	gate := enforcing(gates.Limits{MaxConcurrent: &four, MaxConcurrentPerModel: &one, QueueWaitMs: ptr(0)})
	server := serverWith(t, barrier.server, gate, nil)

	hold(t, server, barrier, `{"model":"glm5.3-flash"}`) // bucket 1/1, global 1/4

	// Refused by its own bucket; this must cost no global token.
	capped := expectRefused(t, server, barrier, `{"model":"glm5.3-flash"}`)
	if capped.Code != http.StatusTooManyRequests {
		t.Fatalf("the model's own bucket is spent, got %d", capped.Code)
	}
	if held := server.globalInFlight(); held != 1 {
		t.Fatalf("the bucket refusal spent a global token: %d are held, want 1", held)
	}

	// All three remaining global tokens are still there for other models.
	hold(t, server, barrier, `{"model":"unlisted-a"}`)
	hold(t, server, barrier, `{"model":"unlisted-b"}`)
	hold(t, server, barrier, `{"model":"unlisted-c"}`)

	spent := expectRefused(t, server, barrier, `{"model":"unlisted-d"}`)
	if spent.Code != http.StatusTooManyRequests {
		t.Fatalf("the fourth request exceeds the global bound, got %d", spent.Code)
	}
	if !strings.Contains(spent.Body.String(), "up to 4 requests may run at once") {
		t.Fatalf("the fourth request must be refused by the global bound, got %s", spent.Body.String())
	}
	if peak := barrier.heldPeak(); peak != 4 {
		t.Fatalf("the relay forwarded %d requests upstream at once, want 4", peak)
	}
}

// TestReleasedCapacityIsReusable is S7's reuse case: finishing a request returns
// every token it held — the model bucket and the global queue for a named model,
// the global queue alone for a request naming no model.
func TestReleasedCapacityIsReusable(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 2)
	two := 2
	one := 1
	gate := enforcing(gates.Limits{MaxConcurrent: &two, MaxConcurrentPerModel: &one})
	server := serverWith(t, barrier.server, gate, nil)

	named := hold(t, server, barrier, `{"model":"glm5.3-flash"}`) // bucket token + global token
	unlisted := hold(t, server, barrier, `{"model":"gemma4"}`)    // the second global token
	barrier.unblock()
	<-named
	<-unlisted

	// Both released both their tokens, in every combination.
	expectAdmitted(t, server, `{"model":"glm5.3-flash"}`)
	expectAdmitted(t, server, `{"model":"gemma4"}`)
	expectAdmitted(t, server, `{"model":"glm5.3-flash"}`)

	if held := server.globalInFlight(); held != 0 {
		t.Fatalf("%d global tokens are still held by finished requests, want 0", held)
	}
	if held := server.modelInFlight("glm5.3-flash"); held != 0 {
		t.Fatalf("%d model tokens are still held by finished requests, want 0", held)
	}
	if busy := server.Metrics.RejectedBusy.Load(); busy != 0 {
		t.Fatalf("no request must be refused while capacity is whole, %d were", busy)
	}
}

// TestTtlExpiryReturnsCapacityForNamedRequests is S4 and S7's TTL case: an
// expired lease returns every token of a hung request — the global token and the
// bucket token for a named one — and the hung request's own release later
// returns nothing more.
func TestTtlExpiryReturnsCapacityForNamedRequests(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 2)
	two := 2
	one := 1
	gate := enforcing(gates.Limits{MaxConcurrent: &two, MaxConcurrentPerModel: &one, SlotTTLSecs: ptr(1)})
	server := serverWith(t, barrier.server, gate, nil)

	leases := make(chan func(), 4)
	server.afterTTL = func(d time.Duration, release func()) func() {
		if d != time.Second {
			t.Errorf("the slot TTL must be the stated 1s, got %s", d)
		}
		leases <- release
		return func() {}
	}

	named := hold(t, server, barrier, `{"model":"glm5.3-flash"}`)
	namedLease := <-leases
	unlisted := hold(t, server, barrier, `{"model":"gemma4"}`)
	unlistedLease := <-leases

	if held := server.globalInFlight(); held != 2 {
		t.Fatalf("%d global tokens are held by the two hung requests, want 2", held)
	}
	if held := server.modelInFlight("glm5.3-flash"); held != 1 {
		t.Fatalf("%d bucket tokens are held by the named hung request, want 1", held)
	}

	// The TTL is what returns the capacity; a second expiry is idempotent.
	namedLease()
	namedLease()
	unlistedLease()
	unlistedLease()

	if held := server.globalInFlight(); held != 0 {
		t.Fatalf("%d global tokens are held after the leases expired, want 0", held)
	}
	if held := server.modelInFlight("glm5.3-flash"); held != 0 {
		t.Fatalf("%d bucket tokens are held after the lease expired, want 0", held)
	}

	// The capacity is genuinely usable: the named model runs again and so does
	// the other one.
	expectAdmitted(t, server, `{"model":"glm5.3-flash"}`)
	expectAdmitted(t, server, `{"model":"gemma4"}`)

	// The hung requests finally finish and release their own leases: nothing more
	// comes back, so nothing is over-returned.
	barrier.unblock()
	<-named
	<-unlisted
	if held := server.globalInFlight(); held != 0 {
		t.Fatalf("%d global tokens leaked or over-returned after the hung requests finished, want 0", held)
	}
	if held := server.modelInFlight("glm5.3-flash"); held != 0 {
		t.Fatalf("%d bucket tokens leaked or over-returned after the hung requests finished, want 0", held)
	}
	if busy := server.Metrics.RejectedBusy.Load(); busy != 0 {
		t.Fatalf("no request must be refused once the leases expired, %d were", busy)
	}
}

// TestModelBucketRefusalReturnsNoTokenOnQueueRefusal is the ordering rule's other
// half: a named request refused by the shared queue must hand back the bucket
// token it already holds, so the refusal leaks nothing. The global queue is the
// hard bound, so a spent queue can refuse a named model whose own bucket has
// room.
func TestModelBucketRefusalReturnsNoTokenOnQueueRefusal(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 0)
	two := 2
	one := 1
	gate := enforcing(gates.Limits{MaxConcurrent: &two, MaxConcurrentPerModel: &one})
	server := serverWith(t, barrier.server, gate, nil)

	// Fill the physical queue to its bound, as two in-flight requests would,
	// leaving every per-model bucket untouched.
	releaseOne, boundOne, ok := server.acquireSlot("filler-1")
	if !ok {
		t.Fatalf("filling the queue with the first request was refused: %+v", boundOne)
	}
	releaseTwo, boundTwo, ok := server.acquireSlot("filler-2")
	if !ok {
		t.Fatalf("filling the queue with the second request was refused: %+v", boundTwo)
	}

	release, bound, ok := server.acquireSlot("glm5.3-flash")
	if ok {
		t.Fatal("the queue is full, so the named request must be refused")
	}
	if release != nil {
		t.Fatal("a refused request returns no release")
	}
	if bound.reason != "concurrency" {
		t.Fatalf("the queue refusal must be recorded as concurrency, got %q", bound.reason)
	}
	if !strings.Contains(bound.message, "up to 2 requests may run at once") {
		t.Fatalf("the queue refusal must name the whole bound, got %q", bound.message)
	}
	if held := server.modelInFlight("glm5.3-flash"); held != 0 {
		t.Fatalf("the refused request kept %d bucket tokens, want 0", held)
	}

	// A request for another model is refused by the same full queue, with the same reason.
	if _, otherBound, ok := server.acquireSlot("gemma4"); ok || otherBound.reason != "concurrency" {
		t.Fatalf("another model's request must be refused by the full queue, got ok=%v bound=%+v", ok, otherBound)
	}
	releaseOne()
	release, otherBound, ok := server.acquireSlot("gemma4")
	if !ok {
		t.Fatalf("a request for another model must be admitted once a global token is free: %+v", otherBound)
	}
	release()
	releaseTwo()
	if held := server.modelInFlight("glm5.3-flash"); held != 0 {
		t.Fatalf("the bucket holds %d tokens, want 0", held)
	}
}

// TestConcurrencyRefusalRefusesAtOnceAndSpendsNoRateBudget is S5: admission is a
// non-blocking attempt (the refusal returns while another request is still in
// flight, it never queues behind it), and the refusal refunds the caller's rate
// token.
func TestConcurrencyRefusalRefusesAtOnceAndSpendsNoRateBudget(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 1)
	one := 1
	minute := 2
	gate := enforcing(gates.Limits{MaxConcurrent: &one, RequestsPerMinute: &minute, QueueWaitMs: ptr(0)})
	logger, path := logIn(t)
	server := serverWith(t, barrier.server, gate, func(cfg *Config) { cfg.Usage = logger })

	held := hold(t, server, barrier, `{"model":"gemma4"}`)

	// The refusal comes back without the held request finishing: the pool is
	// never awaited.
	refusal := expectRefused(t, server, barrier, `{"model":"gemma4"}`)
	if refusal.Code != http.StatusTooManyRequests {
		t.Fatalf("a full pool refuses, got %d", refusal.Code)
	}
	if !strings.Contains(refusal.Body.String(), "up to 1 requests may run at once") {
		t.Fatalf("the refusal must name the global bound, got %s", refusal.Body.String())
	}

	barrier.unblock()
	<-held

	// The refused request spent no rate budget: with a two-per-minute bucket one
	// token went to the held request and one was refunded, so this one is admitted.
	expectAdmitted(t, server, `{"model":"gemma4"}`)

	for _, record := range readLog(t, path) {
		if record.Rejected == "rate_limit" {
			t.Fatalf("a concurrency refusal must not be reported as a rate refusal: %+v", record)
		}
	}
}

// TestNoModelRequestIsGlobalOnly pins S2's no-model case: a request that names
// no model is bounded by the global cap alone. With a per-model cap in force, a
// model's bucket can be full and still refuse a named request, while requests
// naming no model never meet the per-model bound — they pass the global queue
// only, and the global queue is the bound that refuses them when it is full.
func TestNoModelRequestIsGlobalOnly(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 4)
	three := 3
	one := 1
	gate := enforcing(gates.Limits{MaxConcurrent: &three, MaxConcurrentPerModel: &one, QueueWaitMs: ptr(0)})
	server := serverWith(t, barrier.server, gate, nil)

	// The model's bucket holds its one token; a second named request is refused
	// by the model's own bound.
	hold(t, server, barrier, `{"model":"glm5.3-flash"}`)
	modelRefused := expectRefused(t, server, barrier, `{"model":"glm5.3-flash"}`)
	if modelRefused.Code != http.StatusTooManyRequests {
		t.Fatalf("the model's bucket is full, the second named request must be refused, got %d", modelRefused.Code)
	}
	if !strings.Contains(modelRefused.Body.String(), "up to 1 concurrent requests for model glm5.3-flash") {
		t.Fatalf("the refusal must name the model's bucket, got %s", modelRefused.Body.String())
	}

	// Requests naming no model are global-only: two more fill the global queue
	// to its bound of 3, and the fourth is refused by the global bound.
	hold(t, server, barrier, `{}`)
	hold(t, server, barrier, `{}`)
	globalRefused := expectRefused(t, server, barrier, `{}`)
	if globalRefused.Code != http.StatusTooManyRequests {
		t.Fatalf("the global queue is full, the no-model request must be refused, got %d", globalRefused.Code)
	}
	if !strings.Contains(globalRefused.Body.String(), "up to 3 requests may run at once") {
		t.Fatalf("the no-model refusal must name the global bound, got %s", globalRefused.Body.String())
	}
	if strings.Contains(globalRefused.Body.String(), "concurrent requests for model") {
		t.Fatalf("a no-model request must never be refused by a model's bucket, got %s", globalRefused.Body.String())
	}
	barrier.unblock()
}

// TestUnstatedPerModelCapLeavesEveryModelGlobalOnly pins S2's unstated case:
// with no maxConcurrentPerModel stated there is no per-model cap at all, so
// every model — however hot — is bounded by the global queue alone.
func TestUnstatedPerModelCapLeavesEveryModelGlobalOnly(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 3)
	two := 2
	gate := enforcing(gates.Limits{MaxConcurrent: &two, QueueWaitMs: ptr(0)})
	server := serverWith(t, barrier.server, gate, nil)

	// The same model three times: the first two are admitted (the global queue
	// has room and there is no per-model bound), the third is refused by the
	// global bound, never by a per-model bound.
	hold(t, server, barrier, `{"model":"hot-model"}`)
	hold(t, server, barrier, `{"model":"hot-model"}`)
	refused := expectRefused(t, server, barrier, `{"model":"hot-model"}`)
	if refused.Code != http.StatusTooManyRequests {
		t.Fatalf("the global queue is full, the third request must be refused, got %d", refused.Code)
	}
	if !strings.Contains(refused.Body.String(), "up to 2 requests may run at once") {
		t.Fatalf("the refusal must name the global bound, got %s", refused.Body.String())
	}
	if strings.Contains(refused.Body.String(), "concurrent requests for model") {
		t.Fatalf("an unstated per-model cap must not invent a per-model bound, got %s", refused.Body.String())
	}
	barrier.unblock()
}

// TestPerModelRefusalReasonNamesTheNormalizedModel pins S2's refusal shape: the
// usage-log reason is concurrency:<normalized model> — the model the request
// named, normalized — and the message names the uniform cap and that model. An
// alias and a suffixed name naming the same bucket refuse with the normalized
// name, never the spelling the request carried.
func TestPerModelRefusalReasonNamesTheNormalizedModel(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 1)
	three := 3
	one := 1
	gate := enforcing(gates.Limits{MaxConcurrent: &three, MaxConcurrentPerModel: &one, QueueWaitMs: ptr(0)})
	logger, path := logIn(t)
	server := serverWith(t, barrier.server, gate, func(cfg *Config) { cfg.Usage = logger })

	hold(t, server, barrier, `{"model":"DeepSeek-V4-Flash"}`)

	refused := expectRefused(t, server, barrier, `{"model":"deepseek-v4-flash-draft"}`)
	if refused.Code != http.StatusTooManyRequests {
		t.Fatalf("the bucket is full, the alias request must be refused, got %d", refused.Code)
	}
	if !strings.Contains(refused.Body.String(), "up to 1 concurrent requests for model deepseek-v4-flash") {
		t.Fatalf("the message must name the uniform cap and the normalized model, got %s", refused.Body.String())
	}
	if strings.Contains(refused.Body.String(), "DeepSeek-V4-Flash") || strings.Contains(refused.Body.String(), "-draft") {
		t.Fatalf("the refusal must name the normalized model, never the request's spelling, got %s", refused.Body.String())
	}

	found := false
	for _, record := range readLog(t, path) {
		if record.Rejected == "concurrency:deepseek-v4-flash" {
			found = true
			if got := answeredStatus(t, record); got != http.StatusTooManyRequests {
				t.Fatalf("the per-model refusal carries status %d, want 429", got)
			}
		}
	}
	if !found {
		t.Fatal("the refusal must be recorded as concurrency:<normalized model>")
	}
	barrier.unblock()
}

// TestEmptyNormalizedNameIsNeverCountedInABucket is R3-002's case: a request
// whose model name normalizes to empty is never counted in any bucket and
// never leaks — it is bounded by the global queue alone, exactly like a
// request naming no model. The release returned the global token and leaked
// no bucket count, so later requests of that class are never refused by a
// phantom empty-name bucket that earlier finished requests left behind.
func TestEmptyNormalizedNameIsNeverCountedInABucket(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 4)
	four := 4
	one := 1
	zero := 0
	gate := enforcing(gates.Limits{MaxConcurrent: &four, MaxConcurrentPerModel: &one, QueueWaitMs: &zero})
	server := serverWith(t, barrier.server, gate, nil)

	// "nan/" is the provider prefix with nothing behind it: it normalizes to
	// empty. While it runs the request holds its global token alone — no
	// bucket of any name holds it.
	held := hold(t, server, barrier, `{"model":"nan/"}`)
	if got := server.modelInFlight("nan/"); got != 0 {
		t.Fatalf("a request whose normalized name is empty must not be counted in a bucket, got %d", got)
	}
	if got := server.globalInFlight(); got != 1 {
		t.Fatalf("the request must hold its global token alone, got %d", got)
	}
	barrier.unblock()
	<-held

	// The release returned the global token and leaked no bucket count: the
	// same class is admitted again, bounded by the global queue alone, and so
	// is the bare-marker class ("-draft" also normalizes to empty).
	expectAdmitted(t, server, `{"model":"nan/"}`)
	expectAdmitted(t, server, `{"model":"-draft"}`)

	if got := server.modelInFlight("nan/"); got != 0 {
		t.Fatalf("the empty-name bucket leaked %d counts, want 0", got)
	}
	if got := server.globalInFlight(); got != 0 {
		t.Fatalf("%d global tokens are still held by finished requests, want 0", got)
	}
}
