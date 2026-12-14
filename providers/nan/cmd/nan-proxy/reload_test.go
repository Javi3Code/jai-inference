package main

import (
	"bytes"
	"context"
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
		{"per-model sum above maxConcurrent", `{"maxConcurrent":2,"maxConcurrentPerModel":{"a":2,"b":1}}`, []string{"sums to 3", "maxConcurrent 2"}},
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
