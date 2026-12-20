package main

import (
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/Javi3Code/nan-proxy/internal/budget"
	"github.com/Javi3Code/nan-proxy/internal/gates"
	"github.com/Javi3Code/nan-proxy/internal/relay"
)

// retryMux builds the mux run() serves over a real relay pointed at an httptest
// stub, with the retry path in force — the same registration path
// meteringMuxWith uses, plus the retry configuration a resilience test needs.
func retryMux(t *testing.T, upstream *httptest.Server, retries int) *http.ServeMux {
	t.Helper()
	isolateState(t)
	doc, err := gates.Load(artifact(t, true))
	if err != nil {
		t.Fatalf("load the gates artifact: %v", err)
	}
	gate, err := doc.Enforcing("nan")
	if err != nil {
		t.Fatalf("resolve the gate: %v", err)
	}
	target, err := url.Parse(upstream.URL)
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	guard, err := budget.Open(budgetStatePath(), budget.Limits{ImagesPerMonth: 1000, CreditsPerDay: 1000})
	if err != nil {
		t.Fatalf("open the budget guard: %v", err)
	}
	service, err := relay.New(relay.Config{
		Gate:      gate,
		Upstream:  target,
		Transport: upstream.Client().Transport,
		Budget:    guard,
		Retry:     relay.Retry{MaxRetries: retries},
	})
	if err != nil {
		t.Fatalf("build relay: %v", err)
	}
	return serveMux(service, operatorContext{gate: gate, budget: budget.Limits{ImagesPerMonth: 1000, CreditsPerDay: 1000}})
}

// TestMetricsExposeTheRetryCounters: the retry telemetry is additive on the
// operator surface — the two new counters appear next to every existing name,
// and an exhausted request moves both.
func TestMetricsExposeTheRetryCounters(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Retry-After", "0")
		w.WriteHeader(http.StatusServiceUnavailable)
		_, _ = w.Write([]byte(`{"error":{"message":"upstream","type":"server_error","code":"internal_error"}}`))
	}))
	defer upstream.Close()

	mux := retryMux(t, upstream, 1)
	recorder := httptest.NewRecorder()
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
	request.Header.Set("Idempotency-Key", "test-idempotency-key-001")
	mux.ServeHTTP(recorder, request)
	if recorder.Code != http.StatusBadGateway {
		t.Fatalf("the exhausted request must be answered with the relay's own 502, got %d", recorder.Code)
	}

	recorder = httptest.NewRecorder()
	mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/metrics", nil))
	body := recorder.Body.String()
	for _, want := range []string{
		"nan_proxy_upstream_retries_total 1\n",
		"nan_proxy_retry_exhausted_total 1\n",
	} {
		if !strings.Contains(body, want) {
			t.Fatalf("/metrics must expose %q, got:\n%s", want, body)
		}
	}
	// Additive: the pre-existing upstream counters keep their own lines.
	if !strings.Contains(body, "nan_proxy_upstream_error_responses_total 2\n") {
		t.Fatalf("the error-response counter must keep counting every attempt, got:\n%s", body)
	}
}

// TestRetriesDefaultToDisabledSingleAttempt pins the NAN_PROXY_RETRIES default
// (audit-consolidation-4 D2): with the variable unset, the budget run() resolves
// is 0 and a retryable failure carrying a valid Idempotency-Key is answered in a
// single attempt — the upstream is contacted exactly once and its own error
// passes through untouched (status and body), never the relay's classified
// retry error. Flipping the stated default breaks this test. The env→config
// wiring itself — run() resolving NAN_PROXY_RETRIES into the relay config — is
// observed by the hardening startup-line test,
// TestRetriesAndTimeoutsAreWiredFromTheEnvironment (hardening_test.go); this
// test re-derives the budget the same way run() does and pins the default value
// and the single-attempt behaviour it produces.
func TestRetriesDefaultToDisabledSingleAttempt(t *testing.T) {
	// Guarantee the variable is unset before resolving: an ambient value (CI,
	// a developer shell, test leakage) must not decide this test's outcome.
	// The prior value is restored for whatever runs next.
	if prior, ok := os.LookupEnv("NAN_PROXY_RETRIES"); ok {
		t.Cleanup(func() { _ = os.Setenv("NAN_PROXY_RETRIES", prior) })
	}
	if err := os.Unsetenv("NAN_PROXY_RETRIES"); err != nil {
		t.Fatalf("unset NAN_PROXY_RETRIES: %v", err)
	}

	// Resolve the budget exactly the way run() does: unset takes the stated
	// default.
	retries, err := nonNegativeEnv("NAN_PROXY_RETRIES", defaultRetryBudget)
	if err != nil {
		t.Fatalf("resolve the retry budget: %v", err)
	}
	if retries != 0 {
		t.Fatalf("the stated default must be 0 (retries disabled by default), got %d", retries)
	}

	const upstreamBody = `{"error":{"message":"upstream","type":"server_error","code":"internal_error"}}`
	var hits int32
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		atomic.AddInt32(&hits, 1)
		w.WriteHeader(http.StatusServiceUnavailable)
		_, _ = w.Write([]byte(upstreamBody))
	}))
	defer upstream.Close()

	mux := retryMux(t, upstream, retries)
	recorder := httptest.NewRecorder()
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
	request.Header.Set("Idempotency-Key", "test-idempotency-key-001")
	mux.ServeHTTP(recorder, request)

	if got := atomic.LoadInt32(&hits); got != 1 {
		t.Fatalf("the upstream must be contacted exactly once with the default budget, got %d", got)
	}
	// The retry path is disabled: the upstream's own error passes through
	// untouched — status and body byte for byte — instead of the relay's
	// classified retry error.
	if recorder.Code != http.StatusServiceUnavailable {
		t.Fatalf("a disabled retry path must pass the upstream error through, got %d", recorder.Code)
	}
	if got := recorder.Body.String(); got != upstreamBody {
		t.Fatalf("the upstream's own body must pass through untouched, got %q", got)
	}
}
