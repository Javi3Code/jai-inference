package main

import (
	"bytes"
	"context"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/Javi3Code/nan-proxy/internal/budget"
	"github.com/Javi3Code/nan-proxy/internal/gates"
	"github.com/Javi3Code/nan-proxy/internal/relay"
)

// reloadFixture builds the same relay the startup path builds, with the gate's
// declared limits and the optional override merged through withLimitsOverride.
func reloadFixture(t *testing.T, gatesPath, limitsPath string, upstream *httptest.Server) (*relay.Server, gates.Limits) {
	t.Helper()
	isolateState(t)
	doc, err := gates.Load(gatesPath)
	if err != nil {
		t.Fatalf("load the gates artifact: %v", err)
	}
	gate, err := doc.Enforcing("nan")
	if err != nil {
		t.Fatalf("resolve the gate: %v", err)
	}
	declared := gate.Limits
	gate, err = withLimitsOverride(gate, limitsPath)
	if err != nil {
		t.Fatalf("resolve the limits in force: %v", err)
	}
	target, err := url.Parse(upstream.URL)
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	guard, err := budget.Open(budgetStatePath(), budget.Limits{ImagesPerMonth: 1000, CreditsPerDay: 1000})
	if err != nil {
		t.Fatalf("open the budget guard: %v", err)
	}
	service, err := relay.New(relay.Config{Gate: gate, Upstream: target, Transport: upstream.Client().Transport, Budget: guard})
	if err != nil {
		t.Fatalf("build relay: %v", err)
	}
	return service, declared
}

func writeLimits(t *testing.T, path, body string) {
	t.Helper()
	if err := os.WriteFile(path, []byte(body), 0o600); err != nil {
		t.Fatalf("write %s: %v", path, err)
	}
}

func artifactFileWithLimits(t *testing.T, path, limits string) {
	t.Helper()
	body := `{"schema":"jai-full-agent.gates/v1","generatedFrom":{"manifest":"platform/agents/ai-suite-orchestrator.json","preset":"local-first"},"gates":[{"id":"nan-limit","kind":"rate-limit","upstream":"nan","enforced":true,"proxy":{"id":"nan-proxy","baseUrl":"http://127.0.0.1:8083/v1"},"limits":` + limits + `,"upstreamBaseUrl":"https://api.nan.builders/v1","provider":{"id":"nan","baseUrl":"http://127.0.0.1:8083/v1","models":["glm5.3"]}}]}`
	if err := os.WriteFile(path, []byte(body), 0o600); err != nil {
		t.Fatalf("write artifact: %v", err)
	}
}

func TestReloadAppliesEditedLimitsAndLogsOneLine(t *testing.T) {
	isolateState(t)
	upstream := instantUpstream(t)
	gatesPath := artifact(t, true)
	limitsPath := filepath.Join(t.TempDir(), "limits.json")
	writeLimits(t, limitsPath, `{"maxConcurrent":5}`)
	service, declared := reloadFixture(t, gatesPath, limitsPath, upstream)

	var out bytes.Buffer
	reloader := &limitsReloader{
		gatesPath: gatesPath, limitsPath: limitsPath, provider: "nan",
		declared: declared, service: service, out: &out,
	}
	writeLimits(t, limitsPath, `{"maxConcurrent":2,"requestsPerMinute":10}`)
	reloader.reload()

	limits := service.Limits()
	if limits.MaxConcurrent == nil || *limits.MaxConcurrent != 2 {
		t.Fatalf("the reloaded maxConcurrent must be 2, got %v", limits.MaxConcurrent)
	}
	if limits.RequestsPerMinute == nil || *limits.RequestsPerMinute != 10 {
		t.Fatalf("the reloaded requestsPerMinute must be 10, got %v", limits.RequestsPerMinute)
	}
	line := out.String()
	if strings.Count(line, "\n") != 1 {
		t.Fatalf("one reload must log exactly one line, got %q", line)
	}
	for _, want := range []string{"limits reload", "maxConcurrent 5 -> 2", "requestsPerMinute 60 -> 10"} {
		if !strings.Contains(line, want) {
			t.Fatalf("the reload line must state %q, got %q", want, line)
		}
	}
}

func TestReloadRefusesInvalidLimitsAndKeepsPreviousInForce(t *testing.T) {
	cases := []struct {
		name string
		body string
		want []string
	}{
		{"non-positive limit", `{"maxConcurrent":0}`, []string{"maxConcurrent", "0"}},
		{"per-model cap above maxConcurrent", `{"maxConcurrent":2,"maxConcurrentPerModel":3}`, []string{"maxConcurrentPerModel", "above maxConcurrent 2"}},
		{"the old map form", `{"maxConcurrentPerModel":{"glm5.3":2}}`, []string{"maxConcurrentPerModel", "as an object"}},
		{"the removed key", `{"maxConcurrentUnlisted":2}`, []string{"maxConcurrentUnlisted", "removed"}},
		{"unknown field", `{"maxConcurrency":9}`, []string{"maxConcurrency"}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			isolateState(t)
			upstream := instantUpstream(t)
			gatesPath := artifact(t, true)
			limitsPath := filepath.Join(t.TempDir(), "limits.json")
			writeLimits(t, limitsPath, `{"maxConcurrent":5}`)
			service, declared := reloadFixture(t, gatesPath, limitsPath, upstream)

			var out bytes.Buffer
			reloader := &limitsReloader{
				gatesPath: gatesPath, limitsPath: limitsPath, provider: "nan",
				declared: declared, service: service, out: &out,
			}
			writeLimits(t, limitsPath, tc.body)
			reloader.reload()

			limits := service.Limits()
			if limits.MaxConcurrent == nil || *limits.MaxConcurrent != 5 {
				t.Fatalf("a refused reload must keep maxConcurrent 5 in force, got %v", limits.MaxConcurrent)
			}
			if limits.RequestsPerMinute == nil || *limits.RequestsPerMinute != 60 {
				t.Fatalf("a refused reload must keep requestsPerMinute 60 in force, got %v", limits.RequestsPerMinute)
			}
			line := out.String()
			if strings.Count(line, "\n") != 1 {
				t.Fatalf("one refused reload must log exactly one line, got %q", line)
			}
			if !strings.Contains(line, "refused") {
				t.Fatalf("the refusal must be logged as a refusal, got %q", line)
			}
			for _, want := range tc.want {
				if !strings.Contains(line, want) {
					t.Fatalf("the refusal must name the offending value %q, got %q", want, line)
				}
			}
		})
	}
}

// TestReloadRefusesEmptyLimitsAndKeepsPreviousInForce pins the reload half of
// the startup guard (T6): emptying a gate's limits in the artifact and sending
// SIGHUP must not apply empty limits at the relay level — slotsMax 0 would
// admit every request. The same named rule gates.UnmeteredRefusal runs before
// the swap, so the reload is refused by name and the limits in force stay
// untouched, exactly like every other refused reload.
func TestReloadRefusesEmptyLimitsAndKeepsPreviousInForce(t *testing.T) {
	isolateState(t)
	upstream := instantUpstream(t)
	gatesPath := filepath.Join(t.TempDir(), "gates.json")
	artifactFileWithLimits(t, gatesPath, `{"maxConcurrent":5,"requestsPerMinute":60}`)
	service, declared := reloadFixture(t, gatesPath, "", upstream)

	var out bytes.Buffer
	reloader := &limitsReloader{
		gatesPath: gatesPath, limitsPath: "", provider: "nan",
		declared: declared, service: service, out: &out,
	}
	// Empty the gate's limits in the artifact: the exact edit a SIGHUP would
	// pick up. The guard must refuse the reload, never apply the empty limits.
	artifactFileWithLimits(t, gatesPath, `{}`)
	reloader.reload()

	limits := service.Limits()
	if limits.MaxConcurrent == nil || *limits.MaxConcurrent != 5 {
		t.Fatalf("a refused reload must keep maxConcurrent 5 in force, got %v", limits.MaxConcurrent)
	}
	if limits.RequestsPerMinute == nil || *limits.RequestsPerMinute != 60 {
		t.Fatalf("a refused reload must keep requestsPerMinute 60 in force, got %v", limits.RequestsPerMinute)
	}
	line := out.String()
	if strings.Count(line, "\n") != 1 {
		t.Fatalf("one refused reload must log exactly one line, got %q", line)
	}
	if !strings.Contains(line, "refused") {
		t.Fatalf("the refusal must be logged as a refusal, got %q", line)
	}
	for _, want := range []string{"nan-limit", "empty limits", "unlimited concurrency"} {
		if !strings.Contains(line, want) {
			t.Fatalf("the refusal must name the defect %q, got %q", want, line)
		}
	}
}

func TestReloadReportsNothingChanged(t *testing.T) {
	isolateState(t)
	upstream := instantUpstream(t)
	gatesPath := artifact(t, true)
	limitsPath := filepath.Join(t.TempDir(), "limits.json")
	writeLimits(t, limitsPath, `{"maxConcurrent":5,"requestsPerMinute":60,"slotTtlSecs":300}`)
	service, declared := reloadFixture(t, gatesPath, limitsPath, upstream)

	var out bytes.Buffer
	reloader := &limitsReloader{
		gatesPath: gatesPath, limitsPath: limitsPath, provider: "nan",
		declared: declared, service: service, out: &out,
	}
	reloader.reload()

	line := out.String()
	if strings.Count(line, "\n") != 1 {
		t.Fatalf("one reload must log exactly one line, got %q", line)
	}
	if !strings.Contains(line, "nothing changed") {
		t.Fatalf("a reload with identical numbers must say nothing changed, got %q", line)
	}
}

func TestReloadWithoutLimitsFileReReadsTheGatesArtifact(t *testing.T) {
	isolateState(t)
	upstream := instantUpstream(t)
	gatesPath := filepath.Join(t.TempDir(), "gates.json")
	artifactFileWithLimits(t, gatesPath, `{"maxConcurrent":5,"requestsPerMinute":60}`)
	service, declared := reloadFixture(t, gatesPath, "", upstream)

	var out bytes.Buffer
	reloader := &limitsReloader{
		gatesPath: gatesPath, limitsPath: "", provider: "nan",
		declared: declared, service: service, out: &out,
	}
	artifactFileWithLimits(t, gatesPath, `{"maxConcurrent":2,"requestsPerMinute":30}`)
	reloader.reload()

	limits := service.Limits()
	if limits.MaxConcurrent == nil || *limits.MaxConcurrent != 2 {
		t.Fatalf("the reloaded gate maxConcurrent must be 2, got %v", limits.MaxConcurrent)
	}
	line := out.String()
	for _, want := range []string{"maxConcurrent 5 -> 2", "requestsPerMinute 60 -> 30"} {
		if !strings.Contains(line, want) {
			t.Fatalf("the reload line must state %q, got %q", want, line)
		}
	}
}

func TestReloadWatcherRunsOnSignalAndStopsWithContext(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	hup := make(chan os.Signal, 1)
	ran := make(chan struct{}, 1)
	done := make(chan struct{})
	go func() {
		watchReloads(ctx, hup, func() { ran <- struct{}{} })
		close(done)
	}()

	hup <- syscall.SIGHUP
	select {
	case <-ran:
	case <-time.After(2 * time.Second):
		t.Fatal("one SIGHUP on the channel must trigger one reload")
	}
	cancel()
	select {
	case <-done:
	case <-time.After(2 * time.Second):
		t.Fatal("the reload watcher must stop when the context is cancelled")
	}
}

// TestStartupLineStatesTheQueueFields pins S7 of the slot-queue feature doc on
// the startup line: queueWaitMs and maxQueued are stated next to the other
// numbers in a deterministic order — after slotTtl and before the per-model
// map — with the stated values when the gate states them and the relay's own
// stated defaults (30000 ms, 32) when it does not.
func TestStartupLineStatesTheQueueFields(t *testing.T) {
	t.Run("stated values", func(t *testing.T) {
		isolateState(t)
		var out bytes.Buffer
		_ = run([]string{"--gates", artifactWithLimits(t, `{"maxConcurrent":5,"requestsPerMinute":60,"slotTtlSecs":300,"queueWaitMs":1500,"maxQueued":5}`), "--listen", "127.0.0.1:99999"}, &out)
		line := out.String()
		for _, want := range []string{"queueWaitMs 1500ms", "maxQueued 5"} {
			if !strings.Contains(line, want) {
				t.Fatalf("the startup line must state %q, got %q", want, line)
			}
		}
		// The order is deterministic: slotTtl, then the queue fields, then the
		// per-model map.
		ttl := strings.Index(line, "slotTtl 300s")
		queue := strings.Index(line, "queueWaitMs 1500ms")
		maxQueued := strings.Index(line, "maxQueued 5")
		if ttl < 0 || queue < 0 || maxQueued < 0 || !(ttl < queue && queue < maxQueued) {
			t.Fatalf("the queue fields must follow slotTtl in a fixed order, got %q", line)
		}
	})
	t.Run("unstated takes the stated defaults", func(t *testing.T) {
		isolateState(t)
		var out bytes.Buffer
		_ = run([]string{"--gates", artifact(t, true), "--listen", "127.0.0.1:99999"}, &out)
		line := out.String()
		for _, want := range []string{"queueWaitMs 30000ms", "maxQueued 32"} {
			if !strings.Contains(line, want) {
				t.Fatalf("the startup line must state %q for unstated queue fields, got %q", want, line)
			}
		}
	})
}

// TestReloadLineStatesQueueFieldChanges pins the reload half of S7: a changed
// queueWaitMs or maxQueued is stated as a change, and an invalid value is
// refused leaving the current numbers in force.
func TestReloadLineStatesQueueFieldChanges(t *testing.T) {
	isolateState(t)
	upstream := instantUpstream(t)
	gatesPath := artifactWithLimits(t, `{"maxConcurrent":5,"requestsPerMinute":60,"queueWaitMs":1500,"maxQueued":5}`)
	limitsPath := filepath.Join(t.TempDir(), "limits.json")
	writeLimits(t, limitsPath, `{"queueWaitMs":1500,"maxQueued":5}`)
	service, declared := reloadFixture(t, gatesPath, limitsPath, upstream)

	var out bytes.Buffer
	reloader := &limitsReloader{
		gatesPath: gatesPath, limitsPath: limitsPath, provider: "nan",
		declared: declared, service: service, out: &out,
	}

	writeLimits(t, limitsPath, `{"queueWaitMs":2000,"maxQueued":7}`)
	reloader.reload()
	line := out.String()
	if strings.Count(line, "\n") != 1 {
		t.Fatalf("one reload must log exactly one line, got %q", line)
	}
	for _, want := range []string{"queueWaitMs 1500 -> 2000", "maxQueued 5 -> 7"} {
		if !strings.Contains(line, want) {
			t.Fatalf("the reload line must state %q, got %q", want, line)
		}
	}
	if !strings.Contains(line, "queueWaitMs 2000ms") || !strings.Contains(line, "maxQueued 7") {
		t.Fatalf("the reload line must state the numbers in force, got %q", line)
	}

	// An invalid value is refused, keeping the numbers in force.
	writeLimits(t, limitsPath, `{"queueWaitMs":-1}`)
	var refused bytes.Buffer
	reloader.out = &refused
	reloader.reload()
	line = refused.String()
	if strings.Count(line, "\n") != 1 {
		t.Fatalf("one refused reload must log exactly one line, got %q", line)
	}
	if !strings.Contains(line, "refused") || !strings.Contains(line, "queueWaitMs") {
		t.Fatalf("the refusal must be logged as a refusal naming queueWaitMs, got %q", line)
	}
	limits := service.Limits()
	if limits.QueueWaitMs == nil || *limits.QueueWaitMs != 2000 {
		t.Fatalf("a refused reload must keep queueWaitMs 2000 in force, got %v", limits.QueueWaitMs)
	}
	if limits.MaxQueued == nil || *limits.MaxQueued != 7 {
		t.Fatalf("a refused reload must keep maxQueued 7 in force, got %v", limits.MaxQueued)
	}
}

// TestStartupLineStatesThePerModelCap pins S2's startup-line form: the uniform
// per-model cap is stated as `maxConcurrentPerModel <n>` next to the other
// numbers when the limits state one, and the line states nothing about the
// dimension when it is unstated — no per-model cap is in force.
func TestStartupLineStatesThePerModelCap(t *testing.T) {
	t.Run("stated", func(t *testing.T) {
		isolateState(t)
		var out bytes.Buffer
		_ = run([]string{"--gates", artifactWithLimits(t, `{"maxConcurrent":10,"maxConcurrentPerModel":4}`), "--listen", "127.0.0.1:99999"}, &out)
		line := out.String()
		if !strings.Contains(line, "maxConcurrentPerModel 4") {
			t.Fatalf("the startup line must state the per-model cap, got %q", line)
		}
		if strings.Contains(line, "maxConcurrentUnlisted") {
			t.Fatalf("the startup line must not state the removed key, got %q", line)
		}
	})
	t.Run("unstated states nothing about the dimension", func(t *testing.T) {
		isolateState(t)
		var out bytes.Buffer
		_ = run([]string{"--gates", artifact(t, true), "--listen", "127.0.0.1:99999"}, &out)
		line := out.String()
		if strings.Contains(line, "maxConcurrentPerModel") {
			t.Fatalf("an unstated per-model cap must not appear on the startup line, got %q", line)
		}
		if strings.Contains(line, "maxConcurrentUnlisted") {
			t.Fatalf("the removed key must not appear on the startup line, got %q", line)
		}
	})
}

// TestReloadLineStatesThePerModelCapChange pins S2's reload-line form: a changed
// maxConcurrentPerModel is stated as a change next to the other numbers, and a
// refused reload keeps the prior cap in force.
func TestReloadLineStatesThePerModelCapChange(t *testing.T) {
	isolateState(t)
	upstream := instantUpstream(t)
	gatesPath := artifactWithLimits(t, `{"maxConcurrent":5,"requestsPerMinute":60}`)
	limitsPath := filepath.Join(t.TempDir(), "limits.json")
	writeLimits(t, limitsPath, `{"maxConcurrentPerModel":2}`)
	service, declared := reloadFixture(t, gatesPath, limitsPath, upstream)

	var out bytes.Buffer
	reloader := &limitsReloader{
		gatesPath: gatesPath, limitsPath: limitsPath, provider: "nan",
		declared: declared, service: service, out: &out,
	}

	writeLimits(t, limitsPath, `{"maxConcurrentPerModel":4}`)
	reloader.reload()
	line := out.String()
	if strings.Count(line, "\n") != 1 {
		t.Fatalf("one reload must log exactly one line, got %q", line)
	}
	for _, want := range []string{"maxConcurrentPerModel 2 -> 4", "maxConcurrentPerModel 4"} {
		if !strings.Contains(line, want) {
			t.Fatalf("the reload line must state %q, got %q", want, line)
		}
	}
	limits := service.Limits()
	if limits.MaxConcurrentPerModel == nil || *limits.MaxConcurrentPerModel != 4 {
		t.Fatalf("the reloaded per-model cap must be 4, got %v", limits.MaxConcurrentPerModel)
	}

	// A cap above maxConcurrent is refused, keeping the prior cap in force.
	writeLimits(t, limitsPath, `{"maxConcurrentPerModel":9}`)
	var refused bytes.Buffer
	reloader.out = &refused
	reloader.reload()
	line = refused.String()
	if strings.Count(line, "\n") != 1 {
		t.Fatalf("one refused reload must log exactly one line, got %q", line)
	}
	if !strings.Contains(line, "refused") || !strings.Contains(line, "maxConcurrentPerModel") {
		t.Fatalf("the refusal must be logged as a refusal naming maxConcurrentPerModel, got %q", line)
	}
	limits = service.Limits()
	if limits.MaxConcurrentPerModel == nil || *limits.MaxConcurrentPerModel != 4 {
		t.Fatalf("a refused reload must keep the per-model cap 4 in force, got %v", limits.MaxConcurrentPerModel)
	}
}

// TestMetricsExposeTheQueuedCounter pins S7's new metric through the mux run()
// serves: a request that had to wait — even one that ends in refusal — moves
// nan_proxy_queued_total, and the concurrency refusal counter still counts it.
func TestMetricsExposeTheQueuedCounter(t *testing.T) {
	upstream := newBlockingUpstream(t)
	mux := meteringMux(t, artifactWithLimits(t, `{}`), limitsOverrideFile(t, `{"maxConcurrent":1,"queueWaitMs":100}`), upstream.server)

	held := make(chan *httptest.ResponseRecorder, 1)
	go func() { held <- send(mux) }()
	upstream.waitArrival(t)

	// The second request waits the stated 100 ms and expires: sendWithin's own
	// bound keeps a regression that queues forever from hanging the test.
	refused := sendWithin(t, mux)
	if refused.Code != http.StatusTooManyRequests {
		t.Fatalf("the expired wait must be refused with 429, got %d and %q", refused.Code, refused.Body.String())
	}
	if code, _ := openAIError(t, refused.Body.Bytes()); code != "concurrency_limit" {
		t.Fatalf("the refusal must keep the concurrency_limit code, got %q", code)
	}
	if refused.Header().Get("Retry-After") == "" {
		t.Fatal("a concurrency refusal must carry Retry-After")
	}

	upstream.unblock()
	if recorder := <-held; recorder.Code != http.StatusOK {
		t.Fatalf("the request holding the only slot must finish, got %d", recorder.Code)
	}

	recorder := httptest.NewRecorder()
	mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/metrics", nil))
	body := recorder.Body.String()
	for _, want := range []string{"nan_proxy_queued_total 1\n", "nan_proxy_rejected_concurrency_total 1\n"} {
		if !strings.Contains(body, want) {
			t.Fatalf("/metrics must expose %q, got:\n%s", want, body)
		}
	}
}
