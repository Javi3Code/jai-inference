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
// forwards upstream, and the per-model map is a CAP on the models it names, not
// a reservation. A request for a named model holds one token of its own pool AND
// one global queue token; a request for any other model — an unlisted one —
// holds the global queue token AND spends the bounded unlisted share
// (maxConcurrentUnlisted, default min(maxConcurrent, 2)), so a burst of
// unlisted traffic can never occupy global capacity a named model needs. The
// global queue stays the hard total: in flight never exceeds maxConcurrent.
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

// livePerModel is the per-model map in force on the running relay: the values sum
// to exactly maxConcurrent 7, which caps the three named models; every unlisted
// model falls to its bounded unlisted share, not the whole global pool.
func livePerModel() map[string]int {
	return map[string]int{"glm5.3-flash": 3, "mimo-v2.6-flash": 2, "deepseek-v4-flash": 2}
}

// TestUnlistedModelAdmitsExactlyItsShareAndRefusesTheRest is S7's first case
// under the strict policy (S2a): 8 concurrent requests to an unlisted model
// admit exactly the stated default share (2) and refuse the rest — an unlisted
// burst never fills the whole global pool. The global tokens the share left are
// still there for named traffic, proven below.
func TestUnlistedModelAdmitsExactlyItsShareAndRefusesTheRest(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 8)
	seven := 7
	server := serverWith(t, barrier.server, enforcing(gates.Limits{MaxConcurrent: &seven, QueueWaitMs: ptr(0)}), nil)

	bodies := make([]string, 8)
	for i := range bodies {
		bodies[i] = `{"model":"unlisted-model"}`
	}
	admitted, refused := runConcurrent(t, server, barrier, bodies)

	if admitted != 2 {
		t.Fatalf("eight concurrent requests against the unlisted share 2 must forward exactly 2, got %d", admitted)
	}
	if len(refused) != 6 {
		t.Fatalf("the six requests above the unlisted share must be refused, got %v", refused)
	}
	for _, code := range refused {
		if code != http.StatusTooManyRequests {
			t.Fatalf("a refused request answers 429, got %d", code)
		}
	}
	if peak := barrier.heldPeak(); peak != 2 {
		t.Fatalf("the relay forwarded %d requests upstream at once, want the share 2", peak)
	}
	if busy := server.Metrics.RejectedBusy.Load(); busy != 6 {
		t.Fatalf("the refusals must be counted once each as concurrency refusals, got %d", busy)
	}
}

// TestUnlistedModelRunsWhilePerModelMapSumsToMaxConcurrent is S13 and S15: the
// exact case the user hit in production. With maxConcurrent 7 and a map summing
// to 7 (3+2+2), a model absent from the map is limited by the global queue only
// and runs whenever a global token is free — it is never refused for lack of a
// reserved share, because there is no reserved share.
func TestUnlistedModelRunsWhilePerModelMapSumsToMaxConcurrent(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 0)
	seven := 7
	gate := enforcing(gates.Limits{MaxConcurrent: &seven, MaxConcurrentPerModel: livePerModel()})
	logger, path := logIn(t)
	server := serverWith(t, barrier.server, gate, func(cfg *Config) { cfg.Usage = logger })

	expectAdmitted(t, server, `{"model":"gemma4"}`)
	expectAdmitted(t, server, `{"model":"qwen4"}`)

	if busy := server.Metrics.RejectedBusy.Load(); busy != 0 {
		t.Fatalf("an unlisted model must not be refused while the global queue is empty, %d refusals", busy)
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

// TestUnlistedTrafficSharesTheGlobalQueueWithNamedModels is S13 and S14: with
// the live map summing to maxConcurrent, unlisted traffic spends the same global
// queue as the named pools, and the queue stays the single hard bound: six named
// requests plus one unlisted fill the 7 tokens, and the next unlisted request is
// refused by the global bound.
func TestUnlistedTrafficSharesTheGlobalQueueWithNamedModels(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 8)
	seven := 7
	gate := enforcing(gates.Limits{MaxConcurrent: &seven, MaxConcurrentPerModel: livePerModel(), QueueWaitMs: ptr(0)})
	server := serverWith(t, barrier.server, gate, nil)

	for i := 0; i < 3; i++ {
		hold(t, server, barrier, `{"model":"glm5.3-flash"}`)
	}
	for i := 0; i < 2; i++ {
		hold(t, server, barrier, `{"model":"mimo-v2.6-flash"}`)
	}
	hold(t, server, barrier, `{"model":"deepseek-v4-flash"}`)
	hold(t, server, barrier, `{"model":"gemma4"}`) // the seventh global token

	refused := expectRefused(t, server, barrier, `{"model":"qwen4"}`)
	if refused.Code != http.StatusTooManyRequests {
		t.Fatalf("the global queue is full, the next unlisted request must be refused with 429, got %d", refused.Code)
	}
	if !strings.Contains(refused.Body.String(), "up to 7 requests may run at once") {
		t.Fatalf("the refusal must name the global bound, got %s", refused.Body.String())
	}
	for _, wording := range []string{"unreserved", "reserved", "share"} {
		if strings.Contains(refused.Body.String(), wording) {
			t.Fatalf("a refusal must not mention a %q that does not exist, got %s", wording, refused.Body.String())
		}
	}
	if peak := barrier.heldPeak(); peak != 7 {
		t.Fatalf("the relay forwarded %d requests upstream at once, want 7", peak)
	}
}

// TestGlobalBoundHoldsUnderMixedTraffic is S14: named and unlisted traffic
// together never forward more than maxConcurrent requests at once. Three named
// requests hold their pools as well as global tokens; the remaining two of the
// five global tokens go to whichever other traffic arrives, so 7 requests admit
// exactly 5 and refuse 2.
func TestGlobalBoundHoldsUnderMixedTraffic(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 7)
	five := 5
	gate := enforcing(gates.Limits{MaxConcurrent: &five, MaxConcurrentPerModel: map[string]int{"glm5.3-flash": 2, "mimo-v2.6-flash": 1}, QueueWaitMs: ptr(0)})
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

// TestUnlistedBurstIsBoundedByItsShareNotTheGlobalGate is S13 under the strict
// policy (S2a): an unlisted burst is capped by the unlisted share, not by
// maxConcurrent alone. With maxConcurrent 4 and a named model capped at 3,
// five concurrent unlisted requests admit 2 (the stated default share) and
// refuse 3: the map reserves nothing away from them, but neither does the
// global pool fall to them.
func TestUnlistedBurstIsBoundedByItsShareNotTheGlobalGate(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 5)
	four := 4
	gate := enforcing(gates.Limits{MaxConcurrent: &four, MaxConcurrentPerModel: map[string]int{"glm5.3-flash": 3}, QueueWaitMs: ptr(0)})
	server := serverWith(t, barrier.server, gate, nil)

	bodies := make([]string, 5)
	for i := range bodies {
		bodies[i] = `{"model":"gemma4"}`
	}
	admitted, refused := runConcurrent(t, server, barrier, bodies)

	if admitted != 2 {
		t.Fatalf("unlisted traffic is bounded by the unlisted share 2, forwarded %d at once", admitted)
	}
	if len(refused) != 3 || refused[0] != http.StatusTooManyRequests {
		t.Fatalf("the three requests above the share must be refused with 429, got %v", refused)
	}
	if peak := barrier.heldPeak(); peak != 2 {
		t.Fatalf("the relay forwarded %d unlisted requests upstream at once, want 2", peak)
	}
}

// TestPerModelCapRefusesWhileGlobalTokensRemain is S13-S15's named-model case: a
// named model's own cap still holds and refuses for itself, saying that model's
// pool, while the global pool has room for other models and unlisted traffic.
func TestPerModelCapRefusesWhileGlobalTokensRemain(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 5)
	seven := 7
	gate := enforcing(gates.Limits{MaxConcurrent: &seven, MaxConcurrentPerModel: map[string]int{"glm5.3-flash": 3}, QueueWaitMs: ptr(0)})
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
	for _, wording := range []string{"unreserved", "reserved", "share"} {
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
			if record.Status != http.StatusTooManyRequests {
				t.Fatalf("the named-model refusal carries status %d, want 429", record.Status)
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

// TestNamedModelRefusedByGlobalBoundSaysTheGlobalBound is S16: a burst of
// unlisted traffic can occupy global capacity a named model needs, and when it
// does the refusal says the global bound refused it, not the model's own pool —
// in the body and in telemetry. The model token taken before the queue refusal
// is handed back, so nothing leaks.
func TestNamedModelRefusedByGlobalBoundSaysTheGlobalBound(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 4)
	three := 3
	gate := enforcing(gates.Limits{MaxConcurrent: &three, MaxConcurrentPerModel: map[string]int{"glm5.3-flash": 3}, QueueWaitMs: ptr(0)})
	logger, path := logIn(t)
	server := serverWith(t, barrier.server, gate, func(cfg *Config) { cfg.Usage = logger })

	// Unlisted traffic fills the whole global queue; the named pool is untouched.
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
	for _, wording := range []string{"glm5.3-flash", "pool", "share"} {
		if strings.Contains(refusal.Body.String(), wording) {
			t.Fatalf("a global-bound refusal must not blame the model's pool (%q), got %s", wording, refusal.Body.String())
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
			if record.Status != http.StatusTooManyRequests {
				t.Fatalf("the global refusal carries status %d, want 429", record.Status)
			}
		}
	}
	if !globalLogged {
		t.Fatal("a global-bound refusal of a named model must be recorded as concurrency")
	}
}

// TestModelPoolRefusalSpendsNoGlobalToken is the R3 ordering rule: a request
// refused by its own pool must spend no global token, so the global capacity
// stays exactly where it was for everyone else.
func TestModelPoolRefusalSpendsNoGlobalToken(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 4)
	four := 4
	gate := enforcing(gates.Limits{MaxConcurrent: &four, MaxConcurrentPerModel: map[string]int{"glm5.3-flash": 1}, QueueWaitMs: ptr(0)})
	server := serverWith(t, barrier.server, gate, nil)

	hold(t, server, barrier, `{"model":"glm5.3-flash"}`) // model 1/1, global 1/4

	// Refused by its own pool; this must cost no global token.
	capped := expectRefused(t, server, barrier, `{"model":"glm5.3-flash"}`)
	if capped.Code != http.StatusTooManyRequests {
		t.Fatalf("the model's own pool is spent, got %d", capped.Code)
	}
	if held := server.globalInFlight(); held != 1 {
		t.Fatalf("the model-pool refusal spent a global token: %d are held, want 1", held)
	}

	// All three remaining global tokens are still there for unlisted models.
	hold(t, server, barrier, `{"model":"unlisted-a"}`)
	hold(t, server, barrier, `{"model":"unlisted-b"}`)
	hold(t, server, barrier, `{"model":"unlisted-c"}`)

	spent := expectRefused(t, server, barrier, `{"model":"unlisted-d"}`)
	if spent.Code != http.StatusTooManyRequests {
		t.Fatalf("the fourth unlisted request exceeds the global bound, got %d", spent.Code)
	}
	if !strings.Contains(spent.Body.String(), "up to 4 requests may run at once") {
		t.Fatalf("the fourth unlisted request must be refused by the global bound, got %s", spent.Body.String())
	}
	if peak := barrier.heldPeak(); peak != 4 {
		t.Fatalf("the relay forwarded %d requests upstream at once, want 4", peak)
	}
}

// TestReleasedCapacityIsReusable is S7's reuse case: finishing a request returns
// every token it held — the model pool and the global queue for a named model,
// the global queue alone for an unlisted one.
func TestReleasedCapacityIsReusable(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 2)
	two := 2
	gate := enforcing(gates.Limits{MaxConcurrent: &two, MaxConcurrentPerModel: map[string]int{"glm5.3-flash": 1}})
	server := serverWith(t, barrier.server, gate, nil)

	named := hold(t, server, barrier, `{"model":"glm5.3-flash"}`) // model token + global token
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

// TestTtlExpiryReturnsCapacityForNamedAndUnlistedRequests is S4 and S7's TTL
// case: an expired lease returns every token of a hung request — the global
// token and the model token for a named one, the global token for an unlisted
// one — and the hung request's own release later returns nothing more.
func TestTtlExpiryReturnsCapacityForNamedAndUnlistedRequests(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 2)
	two := 2
	gate := enforcing(gates.Limits{MaxConcurrent: &two, MaxConcurrentPerModel: map[string]int{"glm5.3-flash": 1}, SlotTTLSecs: ptr(1)})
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
		t.Fatalf("%d model tokens are held by the named hung request, want 1", held)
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
		t.Fatalf("%d model tokens are held after the lease expired, want 0", held)
	}

	// The capacity is genuinely usable: the named model runs again and so does
	// an unlisted one.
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
		t.Fatalf("%d model tokens leaked or over-returned after the hung requests finished, want 0", held)
	}
	if busy := server.Metrics.RejectedBusy.Load(); busy != 0 {
		t.Fatalf("no request must be refused once the leases expired, %d were", busy)
	}
}

// TestModelPoolRefusalReturnsNoTokenOnQueueRefusal is the ordering rule's other
// half: a named request refused by the shared queue must hand back the model
// token it already holds, so the refusal leaks nothing. The global queue is the
// hard bound, so a spent queue can refuse a named model whose own pool has room.
func TestModelPoolRefusalReturnsNoTokenOnQueueRefusal(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 0)
	two := 2
	gate := enforcing(gates.Limits{MaxConcurrent: &two, MaxConcurrentPerModel: map[string]int{"glm5.3-flash": 1}})
	server := serverWith(t, barrier.server, gate, nil)

	// Fill the physical queue to its bound, as two in-flight requests would,
	// leaving every per-model pool untouched.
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
		t.Fatalf("the refused request kept %d model tokens, want 0", held)
	}

	// An unlisted request is refused by the same full queue, with the same reason.
	if _, unlistedBound, ok := server.acquireSlot("gemma4"); ok || unlistedBound.reason != "concurrency" {
		t.Fatalf("an unlisted request must be refused by the full queue, got ok=%v bound=%+v", ok, unlistedBound)
	}
	releaseOne()
	release, unlistedBound, ok := server.acquireSlot("gemma4")
	if !ok {
		t.Fatalf("an unlisted request must be admitted once a global token is free: %+v", unlistedBound)
	}
	release()
	releaseTwo()
	if held := server.modelInFlight("glm5.3-flash"); held != 0 {
		t.Fatalf("the model pool holds %d tokens, want 0", held)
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
