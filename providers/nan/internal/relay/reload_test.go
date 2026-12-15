package relay

import (
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"

	"github.com/Javi3Code/nan-proxy/internal/gates"
)

// The reload tests drive ApplyLimits directly: no signals, no sleeps, and the
// observations are admitted/refused requests and in-flight token counts.

func TestReloadAppliesValidLimits(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 2)
	five := 5
	sixty := 60
	two := 2
	zero := 0
	gate := enforcing(gates.Limits{MaxConcurrent: &five, RequestsPerMinute: &sixty, QueueWaitMs: &zero})
	server := serverWith(t, barrier.server, gate, nil)

	if err := server.ApplyLimits(gates.Limits{MaxConcurrent: &two, RequestsPerMinute: &sixty, QueueWaitMs: &zero}); err != nil {
		t.Fatalf("a valid reload must apply: %v", err)
	}
	limits := server.Limits()
	if limits.MaxConcurrent == nil || *limits.MaxConcurrent != 2 {
		t.Fatalf("the reloaded maxConcurrent must be 2, got %v", limits.MaxConcurrent)
	}

	hold(t, server, barrier, `{"model":"unlisted-a"}`)
	hold(t, server, barrier, `{"model":"unlisted-b"}`)
	refused := expectRefused(t, server, barrier, `{"model":"unlisted-c"}`)
	if refused.Code != http.StatusTooManyRequests {
		t.Fatalf("the reloaded bound of 2 must refuse a third request, got %d", refused.Code)
	}
	if !strings.Contains(refused.Body.String(), "up to 2 requests may run at once") {
		t.Fatalf("the refusal must name the reloaded bound, got %s", refused.Body.String())
	}
}

func instantUpstream(t *testing.T) *httptest.Server {
	t.Helper()
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	t.Cleanup(server.Close)
	return server
}

func TestReloadAppliesRateLimitChange(t *testing.T) {
	upstream := instantUpstream(t)
	sixty := 60
	one := 1
	server := serverWith(t, upstream, enforcing(gates.Limits{RequestsPerMinute: &sixty}), nil)

	if err := server.ApplyLimits(gates.Limits{RequestsPerMinute: &one}); err != nil {
		t.Fatalf("a valid reload must apply: %v", err)
	}
	first := probe(server, `{"model":"glm5.3"}`)
	if first.Code != http.StatusOK {
		t.Fatalf("the first request is inside the reloaded budget, got %d", first.Code)
	}
	second := probe(server, `{"model":"glm5.3"}`)
	if second.Code != http.StatusTooManyRequests {
		t.Fatalf("the reloaded requestsPerMinute 1 must refuse the second call, got %d", second.Code)
	}
}

func TestInvalidReloadIsRefusedAndKeepsLimitsInForce(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 1)
	one := 1
	zero := 0
	two := 2
	gate := enforcing(gates.Limits{MaxConcurrent: &one, QueueWaitMs: &zero})
	server := serverWith(t, barrier.server, gate, nil)

	if err := server.ApplyLimits(gates.Limits{MaxConcurrent: &zero}); err == nil {
		t.Fatal("a non-positive maxConcurrent must be refused")
	}
	if err := server.ApplyLimits(gates.Limits{MaxConcurrent: &two, MaxConcurrentPerModel: map[string]int{"a": 2, "b": 1}}); err == nil || !strings.Contains(err.Error(), "sums to 3") {
		t.Fatalf("a per-model map above maxConcurrent must be refused by its sum, got %v", err)
	}
	if got := server.Limits().MaxConcurrent; got == nil || *got != 1 {
		t.Fatalf("a refused reload must keep maxConcurrent 1 in force, got %v", got)
	}
	if got := server.globalInFlight(); got != 0 {
		t.Fatalf("a refused reload must not touch held tokens, got %d", got)
	}

	hold(t, server, barrier, `{"model":"gemma4"}`)
	refused := expectRefused(t, server, barrier, `{"model":"gemma4"}`)
	if !strings.Contains(refused.Body.String(), "up to 1 requests may run at once") {
		t.Fatalf("the previous bound of 1 must stay in force, got %s", refused.Body.String())
	}
}

func TestReloadRemovingPerModelEntryMakesModelUnlisted(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 4)
	four := 4
	zero := 0
	gate := enforcing(gates.Limits{MaxConcurrent: &four, MaxConcurrentPerModel: map[string]int{"glm5.3-flash": 1}, QueueWaitMs: &zero})
	server := serverWith(t, barrier.server, gate, nil)

	hold(t, server, barrier, `{"model":"glm5.3-flash"}`)
	capped := expectRefused(t, server, barrier, `{"model":"glm5.3-flash"}`)
	if !strings.Contains(capped.Body.String(), "up to 1 concurrent requests for model glm5.3-flash") {
		t.Fatalf("before the reload the model cap must refuse, got %s", capped.Body.String())
	}

	if err := server.ApplyLimits(gates.Limits{MaxConcurrent: &four, MaxConcurrentPerModel: map[string]int{}}); err != nil {
		t.Fatalf("the reload that removes the model entry must apply: %v", err)
	}
	// With the entry gone the model falls to the shared global queue, which has
	// room: the same model is admitted now.
	hold(t, server, barrier, `{"model":"glm5.3-flash"}`)
}

func TestReloadAddingPerModelEntryStartsEnforcing(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 2)
	four := 4
	zero := 0
	gate := enforcing(gates.Limits{MaxConcurrent: &four, QueueWaitMs: &zero})
	server := serverWith(t, barrier.server, gate, nil)

	if err := server.ApplyLimits(gates.Limits{MaxConcurrent: &four, MaxConcurrentPerModel: map[string]int{"glm5.3-flash": 1}, QueueWaitMs: &zero}); err != nil {
		t.Fatalf("the reload that adds a model entry must apply: %v", err)
	}
	hold(t, server, barrier, `{"model":"glm5.3-flash"}`)
	capped := expectRefused(t, server, barrier, `{"model":"glm5.3-flash"}`)
	if capped.Code != http.StatusTooManyRequests {
		t.Fatalf("the added model cap must refuse the second request, got %d", capped.Code)
	}
	if !strings.Contains(capped.Body.String(), "up to 1 concurrent requests for model glm5.3-flash") {
		t.Fatalf("the new model cap must name itself, got %s", capped.Body.String())
	}
	// An unlisted model still runs while the named pool is spent.
	hold(t, server, barrier, `{"model":"gemma4"}`)
}

func TestReloadReducingMaxConcurrentNeverAdmitsAboveNewBound(t *testing.T) {
	five := 5
	two := 2
	server := serverWith(t, nil, enforcing(gates.Limits{MaxConcurrent: &five}), nil)

	var releases []func()
	for i := 0; i < 4; i++ {
		release, bound, ok := server.acquireSlot(fmt.Sprintf("model-%d", i))
		if !ok {
			t.Fatalf("pre-reload request %d must be admitted: %+v", i, bound)
		}
		releases = append(releases, release)
	}
	if err := server.ApplyLimits(gates.Limits{MaxConcurrent: &two}); err != nil {
		t.Fatalf("the reduction must apply: %v", err)
	}
	if _, bound, ok := server.acquireSlot("after-reload"); ok {
		t.Fatal("with 4 requests in flight and the new bound 2, no new request may be admitted")
	} else if !strings.Contains(bound.message, "up to 2 requests may run at once") {
		t.Fatalf("the refusal must name the new bound, got %q", bound.message)
	}

	// Releasing down to exactly the new bound still refuses.
	releases[0]()
	releases[1]()
	if _, bound, ok := server.acquireSlot("at-bound"); ok {
		t.Fatal("at exactly the new bound no request may be admitted")
	} else if !strings.Contains(bound.message, "up to 2 requests may run at once") {
		t.Fatalf("the refusal must name the new bound, got %q", bound.message)
	}

	// One less than the new bound admits exactly one more, then refuses again.
	releases[2]()
	under, bound, ok := server.acquireSlot("under-bound")
	if !ok {
		t.Fatalf("with one request in flight under the new bound 2, one more must be admitted: %+v", bound)
	}
	if _, bound, ok := server.acquireSlot("over-bound"); ok {
		t.Fatal("the new bound of 2 must refuse a third request")
	} else if !strings.Contains(bound.message, "up to 2 requests may run at once") {
		t.Fatalf("the refusal must name the new bound, got %q", bound.message)
	}
	under()
	releases[3]()
	if got := server.globalInFlight(); got != 0 {
		t.Fatalf("%d global tokens leaked after every release, want 0", got)
	}
	// Releases are idempotent across the reload boundary: releasing twice
	// returns nothing more.
	releases[0]()
	if got := server.globalInFlight(); got != 0 {
		t.Fatalf("a repeated release over-returned tokens: %d held, want 0", got)
	}
}

func TestConcurrentRequestsDuringReloadKeepTheirTokens(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 2)
	three := 3
	two := 2
	zero := 0
	gate := enforcing(gates.Limits{MaxConcurrent: &three, MaxConcurrentPerModel: map[string]int{"glm5.3-flash": 2}, QueueWaitMs: &zero})
	server := serverWith(t, barrier.server, gate, nil)

	heldA := hold(t, server, barrier, `{"model":"glm5.3-flash"}`)
	heldB := hold(t, server, barrier, `{"model":"glm5.3-flash"}`)

	var wg sync.WaitGroup
	start := make(chan struct{})
	problems := make(chan string, 8)
	for i := 0; i < 8; i++ {
		index := i
		wg.Add(1)
		go func() {
			defer wg.Done()
			<-start
			recorder := probe(server, fmt.Sprintf(`{"model":"unlisted-%d"}`, index))
			if recorder.Code != http.StatusOK && recorder.Code != http.StatusTooManyRequests {
				problems <- fmt.Sprintf("unlisted-%d answered %d", index, recorder.Code)
			}
		}()
	}
	reloadErr := make(chan error, 1)
	go func() {
		<-start
		reloadErr <- server.ApplyLimits(gates.Limits{MaxConcurrent: &two, MaxConcurrentPerModel: map[string]int{"glm5.3-flash": 1}, QueueWaitMs: &zero})
	}()
	close(start)
	wg.Wait()
	if err := <-reloadErr; err != nil {
		t.Fatalf("the concurrent reload must apply: %v", err)
	}
	close(problems)
	for problem := range problems {
		t.Error(problem)
	}

	// The reload did not release or drop the two in-flight requests.
	select {
	case <-heldA:
		t.Fatal("the reload released an in-flight request early")
	default:
	}
	select {
	case <-heldB:
		t.Fatal("the reload released an in-flight request early")
	default:
	}
	if got := server.globalInFlight(); got < 2 {
		t.Fatalf("the two pre-reload requests must still hold their global tokens, got %d in flight", got)
	}
	if got := server.modelInFlight("glm5.3-flash"); got != 2 {
		t.Fatalf("the two pre-reload named requests must still hold their model tokens, got %d", got)
	}

	// With the new model cap 1 and two already in flight, a new named request
	// is refused by the model cap.
	refused := expectRefused(t, server, barrier, `{"model":"glm5.3-flash"}`)
	if !strings.Contains(refused.Body.String(), "up to 1 concurrent requests for model glm5.3-flash") {
		t.Fatalf("the new model cap must refuse the new named request, got %s", refused.Body.String())
	}

	barrier.unblock()
	<-heldA
	<-heldB
	if got := server.globalInFlight(); got != 0 {
		t.Fatalf("%d global tokens remain held after the in-flight requests finished, want 0", got)
	}
	if got := server.modelInFlight("glm5.3-flash"); got != 0 {
		t.Fatalf("%d model tokens remain held after the in-flight requests finished, want 0", got)
	}

	first, bound, ok := server.acquireSlot("post-a")
	if !ok {
		t.Fatalf("the new global bound 2 must admit a request once the old ones finished: %+v", bound)
	}
	second, bound, ok := server.acquireSlot("post-b")
	if !ok {
		first()
		t.Fatalf("the new global bound 2 must admit a second request: %+v", bound)
	}
	if _, bound, ok := server.acquireSlot("post-c"); ok {
		t.Fatal("the new global bound 2 must refuse a third request")
	} else if !strings.Contains(bound.message, "up to 2 requests may run at once") {
		t.Fatalf("the refusal must name the new bound, got %q", bound.message)
	}
	first()
	second()
}
