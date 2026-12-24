package relay

import (
	"context"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/Javi3Code/nan-proxy/internal/gates"
	"github.com/Javi3Code/nan-proxy/internal/telemetry"
)

// S1 (odd/tasks/audit-consolidation-2.md): the many-concurrent-requests
// stress test. Admission is hammered with concurrent waves across several
// models whose outcomes cover every class the relay can produce — admitted,
// per-model refusal, global refusal, queue-full refusal, wait expiry and
// client cancellation — and after every wave the test asserts that no
// admission token or bucket count leaked, that no stated cap was exceeded
// while requests were in flight, and that every counter returns to zero when
// the relay is idle.
//
// Determinism: every observation is an event (an upstream arrival, a queue
// state, a recorder, a usage record), never a sleep. Waves fire in an
// event-ordered sequence: the single waiter joins the queue and the queue
// state is observed, the per-model shed against the full queue is collected,
// the last free global token is claimed and awaited as an upstream arrival,
// the rest shed against the full queue and are collected one by one, and the
// waiter's declared wait expiry is the final event collected before any
// release — so no arrival can land after the expiry and reopen the queue
// into a second expiry, and no release can land before the admitted request
// has reached the upstream. The cancellation is pre-armed so its select has
// exactly one ready case. The only real timers are the short queue wait the
// limits state themselves, and every wait is bounded by a test deadline so a
// regression fails instead of hanging.

const (
	stressMaxConcurrent = 2
	stressPerModelCap   = 1
	stressMaxQueued     = 1
	// stressQueueWaitMs is the wait window a bound-full request endures before
	// its expiry refusal: short enough to keep the suite fast. It is the
	// limits' declared wait and the wave's expiry is awaited as its own event,
	// never a margin the outcome counts rest on.
	stressQueueWaitMs = 500
)

// stressUpstream is a test upstream that holds every request of the current
// generation until the test releases it, and records the in-flight peaks
// globally and per normalized model name — the event-based proof of how many
// requests the relay was actually forwarding at once. Each per-model count
// is decremented when its request leaves, exactly like the global in-flight
// count, so every peak measures concurrent forwarding and never cumulative
// arrivals. Releasing installs a fresh generation, so a later phase's
// requests are held again: a wave's holders are released without letting the
// next phase's setup slip through.
type stressUpstream struct {
	server *httptest.Server

	mu           sync.Mutex
	arrivals     int
	inFlight     int
	globalPeak   int
	perModel     map[string]int
	perModelPeak map[string]int
	release      chan struct{}
}

func newStressUpstream(t *testing.T) *stressUpstream {
	t.Helper()
	upstream := &stressUpstream{
		perModel:     make(map[string]int),
		perModelPeak: make(map[string]int),
		release:      make(chan struct{}),
	}
	upstream.server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(io.LimitReader(r.Body, 4096))
		model := gates.NormalizeModelName(telemetry.ModelFromPrefix(body))

		upstream.mu.Lock()
		upstream.arrivals++
		upstream.inFlight++
		if upstream.inFlight > upstream.globalPeak {
			upstream.globalPeak = upstream.inFlight
		}
		if model != "" {
			upstream.perModel[model]++
			if upstream.perModel[model] > upstream.perModelPeak[model] {
				upstream.perModelPeak[model] = upstream.perModel[model]
			}
		}
		release := upstream.release
		upstream.mu.Unlock()

		<-release

		upstream.mu.Lock()
		upstream.inFlight--
		if model != "" {
			upstream.perModel[model]--
		}
		upstream.mu.Unlock()
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	t.Cleanup(func() {
		upstream.releaseHeld()
		upstream.server.Close()
	})
	return upstream
}

// releaseHeld releases every request of the current generation and installs a
// fresh one for the next phase. It is idempotent per generation, so a test
// cleanup and an explicit release never race.
func (u *stressUpstream) releaseHeld() {
	u.mu.Lock()
	defer u.mu.Unlock()
	select {
	case <-u.release:
	default:
		close(u.release)
	}
	u.release = make(chan struct{})
}

// count reports how many requests have reached the upstream.
func (u *stressUpstream) count() int {
	u.mu.Lock()
	defer u.mu.Unlock()
	return u.arrivals
}

// peakGlobal reports the most requests the upstream ever held at once.
func (u *stressUpstream) peakGlobal() int {
	u.mu.Lock()
	defer u.mu.Unlock()
	return u.globalPeak
}

// peakModel reports the most requests of one normalized model the upstream
// ever held at once.
func (u *stressUpstream) peakModel(model string) int {
	u.mu.Lock()
	defer u.mu.Unlock()
	return u.perModelPeak[model]
}

// stressSampler watches the admission counters continuously and records every
// sample that sees a stated bound exceeded while requests are in flight. The
// check-before-count admission runs under slotsMu, so every lock boundary is
// a consistent state and a sampler that never sees a violation proves the
// bound held at every point between samples.
type stressSampler struct {
	server     *Server
	mu         sync.Mutex
	violations []string
	stop       chan struct{}
	done       chan struct{}
}

func newStressSampler(server *Server) *stressSampler {
	sampler := &stressSampler{server: server, stop: make(chan struct{}), done: make(chan struct{})}
	go func() {
		defer close(sampler.done)
		ticker := time.NewTicker(time.Millisecond)
		defer ticker.Stop()
		for {
			select {
			case <-sampler.stop:
				return
			case <-ticker.C:
				sampler.server.slotsMu.Lock()
				if sampler.server.globalHeld > stressMaxConcurrent {
					sampler.record(fmt.Sprintf("globalHeld %d is above maxConcurrent %d", sampler.server.globalHeld, stressMaxConcurrent))
				}
				for name, count := range sampler.server.modelHeld {
					if count > stressPerModelCap {
						sampler.record(fmt.Sprintf("bucket %s holds %d above the per-model cap %d", name, count, stressPerModelCap))
					}
				}
				sampler.server.slotsMu.Unlock()
			}
		}
	}()
	return sampler
}

func (s *stressSampler) record(problem string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.violations = append(s.violations, problem)
}

// stopAndCheck stops the sampler and fails the test on every violation it saw.
func (s *stressSampler) stopAndCheck(t *testing.T) {
	t.Helper()
	close(s.stop)
	<-s.done
	s.mu.Lock()
	defer s.mu.Unlock()
	for _, problem := range s.violations {
		t.Errorf("a stated bound was exceeded while requests were in flight: %s", problem)
	}
}

// startStressRequest fires one request with a pre-assigned request id, so its
// usage record can be attributed to this test's wave deterministically.
func startStressRequest(server *Server, ctx context.Context, body string, requestID string) (<-chan *httptest.ResponseRecorder, <-chan struct{}) {
	recorders := make(chan *httptest.ResponseRecorder, 1)
	done := make(chan struct{})
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(body)).WithContext(ctx)
	request.Header.Set("X-Request-Id", requestID)
	go func() {
		defer close(done)
		recorder := httptest.NewRecorder()
		server.ServeHTTP(recorder, request)
		recorders <- recorder
	}()
	return recorders, done
}

// holdStress sends one request and waits until it has reached the upstream, so
// the bound it needs is provably held. It reports the done channel; the caller
// releases the generation and waits the request out before the next phase.
func holdStress(t *testing.T, server *Server, upstream *stressUpstream, body string, requestID string) <-chan struct{} {
	t.Helper()
	baseline := upstream.count()
	recorders, done := startStressRequest(server, context.Background(), body, requestID)
	waitUntil(t, "the held request to reach the upstream", 5*time.Second, func() bool {
		return upstream.count() > baseline
	})
	t.Cleanup(func() {
		upstream.releaseHeld()
		select {
		case <-done:
		case <-time.After(5 * time.Second):
			t.Error("the held request never finished")
		}
	})
	_ = recorders
	return done
}

// waveResult is one wave request's answer, keyed by its request id.
type waveResult struct {
	id       string
	recorder *httptest.ResponseRecorder
}

// runWave fires every body in an event-ordered sequence, so the outcome
// counts are forced by the construction and never rest on the queue wait
// dominating a concurrent arrival spread. The body convention follows the
// waves: bodies[0] and bodies[1] name models whose bucket the setup holder
// already spent, bodies[2] names a model the wave can admit, and the rest
// race the full global bound.
//
//  1. the first body joins the queue — the wave's single waiter, since its
//     model's bucket is full — and the test observes the queue state, an
//     event, before firing anything else;
//  2. the second body of the same full model sheds at once against the full
//     queue, and the test collects the refusal, an event;
//  3. the third body claims the last free global token and is held at the
//     upstream barrier: the test waits for its arrival, an event, before
//     firing anything else, so it can never reach the upstream only after a
//     later releaseHeld installs a fresh blocking generation;
//  4. the remaining bodies race the full global bound with the queue full —
//     exactly the state step 1 established and nothing frees in between —
//     and every one sheds at once whatever their order: the test collects
//     each refusal, an event;
//  5. the single waiter's declared wait expires — nothing freed and nothing
//     new arrived while it waited — and the test collects the expiry as the
//     final event before releasing.
//
// The admitted request is held at the upstream barrier until the release, so
// its result is collected last.
func runWave(t *testing.T, server *Server, upstream *stressUpstream, bodies []string, ids []string) ([]waveResult, waveResult) {
	t.Helper()
	if len(bodies) < 4 {
		t.Fatalf("a wave needs at least four bodies — one queue entrant, one per-model shed, one admission, one shed — got %d", len(bodies))
	}
	results := make(chan waveResult, len(bodies))
	fire := func(i int) {
		go func() {
			request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(bodies[i]))
			request.Header.Set("X-Request-Id", ids[i])
			recorder := httptest.NewRecorder()
			server.ServeHTTP(recorder, request)
			results <- waveResult{id: ids[i], recorder: recorder}
		}()
	}
	collect := func(what string) waveResult {
		t.Helper()
		select {
		case result := <-results:
			return result
		case <-time.After(5 * time.Second):
			t.Fatalf("timed out waiting for %s", what)
			return waveResult{}
		}
	}

	// Step 1: the first full-model body joins the queue — the wave's single
	// waiter — and the queue state is observed before anything else fires.
	fire(0)
	waitUntil(t, "the wave's single waiter to join the queue", 5*time.Second, func() bool {
		return server.queuedWaiters() == 1
	})

	// Step 2: the second body of the same full model sheds against the full
	// queue, while the waiter is provably in it.
	fire(1)
	refusals := []waveResult{collect("the per-model shed against the full queue")}

	// Step 3: the last free global token is claimed and held at the upstream
	// barrier — awaited as an arrival event before anything else fires.
	baseline := upstream.count()
	fire(2)
	waitUntil(t, "the wave admission to reach the upstream", 5*time.Second, func() bool {
		return upstream.count() > baseline
	})

	// Step 4: the rest race the full global bound with the queue full: every
	// one sheds at once, whatever their order.
	for i := 3; i < len(bodies); i++ {
		fire(i)
	}
	for i := 3; i < len(bodies); i++ {
		refusals = append(refusals, collect(fmt.Sprintf("a queue-full shed (%d of %d)", i-2, len(bodies)-3)))
	}

	// Step 5: the single waiter's declared wait expires — nothing freed and
	// nothing new arrived while it waited — awaited as the final refusal.
	refusals = append(refusals, collect("the queued waiter's wait expiry"))

	upstream.releaseHeld()
	return refusals, collect("the admitted request to answer")
}

// findStressRecord reports the usage record of one request id, or nil when the
// relay wrote none.
func findStressRecord(t *testing.T, path string, requestID string) *telemetry.Record {
	t.Helper()
	for _, record := range readLog(t, path) {
		if record.RequestID == requestID {
			found := record
			return &found
		}
	}
	return nil
}

// assertStressIdle fails the test unless every admission counter is back to
// zero and the queue is empty: no global token, no bucket count of any name,
// no waiter. A leak of any kind shows up here as a count that never returns.
func assertStressIdle(t *testing.T, server *Server, what string) {
	t.Helper()
	waitUntil(t, "every token and bucket count to return after "+what, 5*time.Second, func() bool {
		server.slotsMu.Lock()
		defer server.slotsMu.Unlock()
		if server.globalHeld != 0 || len(server.waiters) != 0 {
			return false
		}
		for _, count := range server.modelHeld {
			if count != 0 {
				return false
			}
		}
		return len(server.modelHeld) == 0
	})
	server.slotsMu.Lock()
	defer server.slotsMu.Unlock()
	if got := server.globalHeld; got != 0 {
		t.Fatalf("%d global tokens are held after %s, want 0", got, what)
	}
	for name, count := range server.modelHeld {
		t.Fatalf("bucket %s holds %d counts after %s, want the map empty", name, count, what)
	}
	if got := len(server.waiters); got != 0 {
		t.Fatalf("%d requests are still queued after %s, want 0", got, what)
	}
}

// TestStressAdmissionUnderConcurrentWaves hammers admission with concurrent
// waves of mixed outcomes across several models and pins the invariants that
// must hold under every interleaving: no admission token or bucket count ever
// leaks, no stated cap is exceeded while requests are in flight, and every
// counter returns to zero when the relay is idle.
func TestStressAdmissionUnderConcurrentWaves(t *testing.T) {
	upstream := newStressUpstream(t)
	two := stressMaxConcurrent
	one := stressPerModelCap
	oneQueued := stressMaxQueued
	waitMs := stressQueueWaitMs
	gate := enforcing(gates.Limits{
		MaxConcurrent:         &two,
		MaxConcurrentPerModel: &one,
		MaxQueued:             &oneQueued,
		QueueWaitMs:           &waitMs,
	})
	logger, logPath := logIn(t)
	server := serverWith(t, upstream.server, gate, func(cfg *Config) { cfg.Usage = logger })
	sampler := newStressSampler(server)

	// --- Wave A: the mixed concurrent wave. One request holds the hot model's
	// bucket and one global token; the event-ordered wave answers exactly one
	// admission, one wait expiry and four queue-full sheds, with at least one
	// per-model and one global instant refusal among the sheds: the two hot
	// requests can never be admitted (their bucket is full), so the one that
	// sheds against the full queue is a per-model refusal, and the sheds left
	// over are all bounded by the full global queue.
	setupA := holdStress(t, server, upstream, `{"model":"hot-model"}`, "stress-wa-setup")
	bodies := []string{
		`{"model":"hot-model"}`,
		`{"model":"hot-model"}`,
		`{"model":"cold-alpha"}`,
		`{"model":"cold-beta"}`,
		`{"model":"nan/"}`,
		`{}`,
	}
	ids := []string{"stress-wa-0", "stress-wa-1", "stress-wa-2", "stress-wa-3", "stress-wa-4", "stress-wa-5"}
	refusalsA, admittedA := runWave(t, server, upstream, bodies, ids)
	<-setupA

	if admittedA.recorder.Code != http.StatusOK {
		t.Fatalf("the wave must admit exactly one request, got %d: %s", admittedA.recorder.Code, admittedA.recorder.Body.String())
	}
	if got := upstream.count(); got != 2 {
		t.Fatalf("the upstream must see the setup holder and the one admitted request, got %d arrivals", got)
	}
	if len(refusalsA) != 5 {
		t.Fatalf("the wave must refuse exactly five requests, got %d", len(refusalsA))
	}
	expired, sheds, perModelInstant, globalInstant := 0, 0, 0, 0
	for _, refusal := range refusalsA {
		if refusal.recorder.Code != http.StatusTooManyRequests {
			t.Fatalf("a wave refusal answers 429, got %d for %s", refusal.recorder.Code, refusal.id)
		}
		record := findStressRecord(t, logPath, refusal.id)
		if record == nil {
			t.Fatalf("the refusal %s must be recorded", refusal.id)
		}
		if got := answeredStatus(t, *record); got != http.StatusTooManyRequests {
			t.Fatalf("the refusal record carries status %d, want 429", got)
		}
		if record.QueueWaitMillis > 0 {
			expired++
			continue
		}
		sheds++
		if record.Rejected == "concurrency" {
			globalInstant++
		} else if strings.HasPrefix(record.Rejected, "concurrency:") && strings.TrimPrefix(record.Rejected, "concurrency:") != "" {
			perModelInstant++
		} else {
			t.Fatalf("a shed refusal must name the bound that refused, got %q for %s", record.Rejected, refusal.id)
		}
	}
	if expired != 1 {
		t.Fatalf("exactly one waiter queues and nothing frees during the wave, so exactly one wait must expire, got %d", expired)
	}
	if sheds != 4 {
		t.Fatalf("the queue holds one waiter, so the other four refusals must be queue-full sheds, got %d", sheds)
	}
	if perModelInstant == 0 {
		t.Fatal("the hot requests can never be admitted, so at least one shed must be a per-model refusal")
	}
	if globalInstant == 0 {
		t.Fatal("the sheds beyond the hot requests are bounded by the full global queue, so at least one must be a global refusal")
	}
	if got := server.Metrics.RejectedBusy.Load(); got != 5 {
		t.Fatalf("wave A's five refusals must each count once, RejectedBusy = %d", got)
	}
	assertStressIdle(t, server, "wave A")

	// --- Wave B: the empty-name class admitted on its own. With every counter
	// whole, a request naming "nan/" — a name that normalizes to empty — is
	// forwarded and bounded by the global queue alone, and its release must
	// leak no bucket count of any name (the R3-002 shape, pinned
	// deterministically here so the wave interleaving can never hide it).
	baselineB := upstream.count()
	canaryRec, canaryDone := startStressRequest(server, context.Background(), `{"model":"nan/"}`, "stress-wb-canary")
	waitUntil(t, "the empty-name request to be forwarded", 5*time.Second, func() bool {
		return upstream.count() > baselineB
	})
	upstream.releaseHeld()
	canary := receiveRecorder(t, canaryRec, "the empty-name request to answer")
	<-canaryDone
	if canary.Code != http.StatusOK {
		t.Fatalf("the empty-name request must be forwarded while the counters are whole, got %d: %s", canary.Code, canary.Body.String())
	}
	assertStressIdle(t, server, "wave B")

	// --- Phase C: a client that leaves while queued. The setup request holds
	// the cancel-target bucket full, and the cancellable request's context is
	// already done when it arrives: it joins the queue and its select has
	// exactly one ready case (ctx.Done), so the cancellation branch runs
	// deterministically — no timer race, no sleep.
	setupC := holdStress(t, server, upstream, `{"model":"cancel-target"}`, "stress-wc-setup")
	cancelCtx, cancel := context.WithCancel(context.Background())
	cancel()
	cancelRec, cancelDone := startStressRequest(server, cancelCtx, `{"model":"cancel-target"}`, "stress-wc-cancel")
	select {
	case <-cancelDone:
	case <-time.After(5 * time.Second):
		t.Fatal("the cancelled request must leave the queue promptly")
	}
	// A recorder landing here is harmless: the point is that ServeHTTP
	// returned, nothing was forwarded and nothing was refused.
	select {
	case <-cancelRec:
	default:
	}
	if got := upstream.count(); got != 4 {
		t.Fatalf("the cancelled request must never be forwarded, the upstream saw %d arrivals, want 4", got)
	}
	if got := server.globalInFlight(); got != 1 {
		t.Fatalf("the cancelled request leaked a global token: %d held, want the setup holder's 1", got)
	}
	if got := server.modelInFlight("cancel-target"); got != 1 {
		t.Fatalf("the cancelled request leaked a bucket token: %d held, want the setup holder's 1", got)
	}
	if got := server.queuedWaiters(); got != 0 {
		t.Fatalf("the cancelled request must leave the queue, %d still queued", got)
	}
	if got := server.Metrics.RejectedBusy.Load(); got != 5 {
		t.Fatalf("a client departure is not a refusal, RejectedBusy = %d, want 5", got)
	}
	if record := findStressRecord(t, logPath, "stress-wc-cancel"); record != nil {
		t.Fatalf("a cancelled request is neither forwarded nor refused and must write no usage record: %+v", record)
	}
	upstream.releaseHeld()
	<-setupC
	assertStressIdle(t, server, "phase C")

	// --- Wave D: the alias wave. Two spellings of one model share a bucket,
	// which the setup holder already spent: the same event-ordered counts as
	// wave A, with the alias class standing in for the hot model.
	setupD := holdStress(t, server, upstream, `{"model":"gemma4-flash"}`, "stress-wd-setup")
	bodiesD := []string{
		`{"model":"Gemma4-Flash"}`,
		`{"model":"gemma4-flash-draft"}`,
		`{"model":"qwen4"}`,
		`{"model":"mimo-v2.6-flash"}`,
		`{"model":"nan/"}`,
		`{}`,
	}
	idsD := []string{"stress-wd-0", "stress-wd-1", "stress-wd-2", "stress-wd-3", "stress-wd-4", "stress-wd-5"}
	refusalsD, admittedD := runWave(t, server, upstream, bodiesD, idsD)
	<-setupD

	if admittedD.recorder.Code != http.StatusOK {
		t.Fatalf("the alias wave must admit exactly one request, got %d: %s", admittedD.recorder.Code, admittedD.recorder.Body.String())
	}
	if got := upstream.count(); got != 6 {
		t.Fatalf("the upstream must see the setup, canary and setup holders plus the two wave admissions, got %d arrivals, want 6", got)
	}
	if len(refusalsD) != 5 {
		t.Fatalf("the alias wave must refuse exactly five requests, got %d", len(refusalsD))
	}
	expiredD, perModelInstantD := 0, 0
	for _, refusal := range refusalsD {
		if refusal.recorder.Code != http.StatusTooManyRequests {
			t.Fatalf("an alias-wave refusal answers 429, got %d for %s", refusal.recorder.Code, refusal.id)
		}
		record := findStressRecord(t, logPath, refusal.id)
		if record == nil {
			t.Fatalf("the refusal %s must be recorded", refusal.id)
		}
		if record.QueueWaitMillis > 0 {
			expiredD++
			continue
		}
		if strings.HasPrefix(record.Rejected, "concurrency:") && strings.TrimPrefix(record.Rejected, "concurrency:") != "" {
			perModelInstantD++
		}
	}
	if expiredD != 1 {
		t.Fatalf("exactly one wait must expire in the alias wave, got %d", expiredD)
	}
	if perModelInstantD == 0 {
		t.Fatal("the alias requests can never be admitted while their shared bucket is full, so at least one shed must be a per-model refusal")
	}
	if got := server.Metrics.RejectedBusy.Load(); got != 10 {
		t.Fatalf("ten refusals across both waves must each count once, RejectedBusy = %d", got)
	}
	assertStressIdle(t, server, "wave D")

	// --- The whole-test invariants: no cap exceeded while in flight, no leak
	// when idle, and the metrics consistent with the observed outcomes.
	sampler.stopAndCheck(t)
	if got := upstream.peakGlobal(); got > stressMaxConcurrent {
		t.Fatalf("the relay forwarded %d requests at once, above maxConcurrent %d", got, stressMaxConcurrent)
	}
	for _, model := range []string{"hot-model", "cold-alpha", "cold-beta", "gemma4-flash", "cancel-target"} {
		if got := upstream.peakModel(model); got > stressPerModelCap {
			t.Fatalf("model %s had %d requests in flight at once, above the per-model cap %d", model, got, stressPerModelCap)
		}
	}
	if got := server.Metrics.Requests.Load(); got != 17 {
		t.Fatalf("the test fired 17 requests, Requests = %d", got)
	}
	if got := server.Metrics.Queued.Load(); got != 3 {
		t.Fatalf("three requests waited in the admission queue (two expiries and one cancellation), Queued = %d", got)
	}
	assertStressIdle(t, server, "the idle relay")
}

// TestPeakModelHelperReportsConcurrentPeak pins the per-model peak helper's
// contract: the peak is the most concurrent in-flight requests of one model,
// never its cumulative arrivals. Two sequential same-model requests never
// overlap, so the honest peak is 1 — the cumulative-arrival shape would
// report 2 here.
func TestPeakModelHelperReportsConcurrentPeak(t *testing.T) {
	upstream := newStressUpstream(t)
	for i := 0; i < 2; i++ {
		baseline := upstream.count()
		done := make(chan struct{})
		go func() {
			defer close(done)
			request, err := http.NewRequest(http.MethodPost, upstream.server.URL, strings.NewReader(`{"model":"dup-model"}`))
			if err != nil {
				t.Error(err)
				return
			}
			response, err := http.DefaultClient.Do(request)
			if err != nil {
				t.Error(err)
				return
			}
			_, _ = io.Copy(io.Discard, response.Body)
			_ = response.Body.Close()
		}()
		waitUntil(t, "the duplicate-model request to reach the upstream", 5*time.Second, func() bool {
			return upstream.count() > baseline
		})
		upstream.releaseHeld()
		<-done
	}
	if got := upstream.peakModel("dup-model"); got != 1 {
		t.Fatalf("two sequential same-model requests never overlap, so the per-model peak must be 1, got %d", got)
	}
}
