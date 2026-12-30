package main

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/Javi3Code/nan-proxy/internal/budget"
	"github.com/Javi3Code/nan-proxy/internal/gates"
	"github.com/Javi3Code/nan-proxy/internal/metricsstate"
	"github.com/Javi3Code/nan-proxy/internal/relay"
)

// writeArtifact writes a gates document shaped exactly like the platform's
// renderer emits, with the limits object the test pins, so the wiring tests
// fail if the contract drifts.
func writeArtifact(t *testing.T, enforced, limits string) string {
	t.Helper()
	body := `{"schema":"jai-full-agent.gates/v1","generatedFrom":{"manifest":"platform/agents/ai-suite-orchestrator.json","preset":"local-first"},"gates":[{"id":"nan-limit","kind":"rate-limit","upstream":"nan","enforced":` + enforced + `,"proxy":{"id":"nan-proxy","baseUrl":"http://127.0.0.1:8083/v1"},"limits":` + limits + `,"upstreamBaseUrl":"https://api.nan.builders/v1","provider":{"id":"nan","baseUrl":"http://127.0.0.1:8083/v1","models":["glm5.3"]}}]}`
	path := filepath.Join(t.TempDir(), "gates.json")
	if err := os.WriteFile(path, []byte(body), 0o600); err != nil {
		t.Fatalf("write artifact: %v", err)
	}
	return path
}

// artifact writes an artifact whose gate states every dimension, the shape the
// rest of the wiring tests assume.
func artifact(t *testing.T, enforced bool) string {
	t.Helper()
	flag := "true"
	if !enforced {
		flag = "false"
	}
	return writeArtifact(t, flag, `{"maxConcurrent":5,"requestsPerMinute":60,"slotTtlSecs":300}`)
}

// artifactWithLimits writes an artifact whose gate states exactly the limits a
// test pins, so the gate's own declaration is the only thing that varies.
func artifactWithLimits(t *testing.T, limits string) string {
	t.Helper()
	return writeArtifact(t, "true", limits)
}

// limitsOverrideFile writes a --limits file with the given object body and
// returns its path. It is the same shape a gate's "limits" field carries, which
// is what lets an operator copy the documented numbers without translation.
func limitsOverrideFile(t *testing.T, body string) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "limits.json")
	if err := os.WriteFile(path, []byte(body), 0o600); err != nil {
		t.Fatalf("write the limits override: %v", err)
	}
	return path
}

// wiringMux builds the mux run() serves over a real relay pointed at an
// httptest stub, with the gate's own limits and no override. It is the
// registration under test, not a reconstruction of it.
func wiringMux(t *testing.T, upstream *httptest.Server) *http.ServeMux {
	t.Helper()
	return meteringMux(t, artifact(t, true), "", upstream)
}

// meteringMux builds the mux run() serves for a given artifact and an optional
// --limits override, through the same limit-resolution path run() uses, so a
// test observes the limits actually in force instead of rebuilding the merge.
func meteringMux(t *testing.T, artifactPath, limitsPath string, upstream *httptest.Server) *http.ServeMux {
	t.Helper()
	return meteringMuxWith(t, artifactPath, limitsPath, upstream, nil)
}

// meteringService builds the relay run() would serve for the fixture — the
// same limit-resolution path run() uses — and returns it with the resolved
// gate, so a test can seed its counters or drive the metrics-state startup
// before serving. meteringMuxWith wraps it into the mux under test.
func meteringService(t *testing.T, artifactPath, limitsPath string, upstream *httptest.Server) (*relay.Server, gates.Gate) {
	t.Helper()
	isolateState(t)
	doc, err := gates.Load(artifactPath)
	if err != nil {
		t.Fatalf("load the gates artifact: %v", err)
	}
	gate, err := doc.Enforcing("nan")
	if err != nil {
		t.Fatalf("resolve the gate: %v", err)
	}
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
	return service, gate
}

// meteringMuxWith is meteringMux with the loop-guard state run() would resolve
// from the environment handed in: the same registration under test, with the
// guard the production config loader built (nil = disabled, the default).
func meteringMuxWith(t *testing.T, artifactPath, limitsPath string, upstream *httptest.Server, loopGuard *loopGuardState) *http.ServeMux {
	t.Helper()
	service, gate := meteringService(t, artifactPath, limitsPath, upstream)
	// The same budget numbers the guard was opened with: the operator context
	// reports what run() would report for this fixture.
	return serveMux(service, operatorContext{gate: gate, budget: budget.Limits{ImagesPerMonth: 1000, CreditsPerDay: 1000}, loopGuard: loopGuard})
}

// TestEveryDeclaredRouteReachesTheRelay dispatches every path the relay
// declares through the mux run() serves: a path added to relay.Paths must be
// reachable, never silently answered by the mux's own plain-text 404. The
// list iterated is the relay's declaration itself, so a future route cannot
// be added to Paths and left unreachable.
func TestEveryDeclaredRouteReachesTheRelay(t *testing.T) {
	var seen []string
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		seen = append(seen, r.URL.Path)
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	defer upstream.Close()

	mux := wiringMux(t, upstream)
	for _, path := range relay.Paths {
		recorder := httptest.NewRecorder()
		mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, path, strings.NewReader(`{"model":"glm5.3"}`)))
		if recorder.Code != http.StatusOK {
			t.Fatalf("%s must reach the relay and be forwarded, got status %d and body %q", path, recorder.Code, recorder.Body.String())
		}
	}
	if len(seen) != len(relay.Paths) {
		t.Fatalf("the upstream must receive one attempt per declared route: got %d of %d (%v)", len(seen), len(relay.Paths), seen)
	}
}

// TestV2RerankWiringForwardsToTheBaseRelativeRerankPath is the regression
// test for the /v2/rerank defect: the alias is declared in relay.Paths but the
// mux only registered /v1/, so the request never reached the relay at all.
// The assertion is on the upstream path, not the status alone: the alias must
// arrive as the base-relative /v1/rerank, never as the doubled /v1/v2/rerank.
func TestV2RerankWiringForwardsToTheBaseRelativeRerankPath(t *testing.T) {
	var seen string
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		seen = r.URL.Path
		_, _ = w.Write([]byte(`{"results":[{"index":1,"relevance_score":0.91}]}`))
	}))
	defer upstream.Close()

	mux := wiringMux(t, upstream)
	recorder := httptest.NewRecorder()
	mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v2/rerank", strings.NewReader(`{"model":"glm5.3","query":"q","documents":["d"]}`)))

	if recorder.Code != http.StatusOK {
		t.Fatalf("/v2/rerank must reach the relay and pass the answer through, got status %d and body %q", recorder.Code, recorder.Body.String())
	}
	if seen != "/v1/rerank" {
		t.Fatalf("the upstream must receive the base-relative /v1/rerank, got %q", seen)
	}
	if seen == "/v1/v2/rerank" {
		t.Fatal("/v1/v2/rerank is a doubled prefix no provider serves")
	}
}

// TestUnknownVersionedPathGetsTheRelayErrorEnvelope pins the error shape at
// the mux boundary: an unknown path under a declared version prefix must get
// the relay's OpenAI-shaped 404 with unknown_path, never the mux's plain-text
// "404 page not found". The /v1 case is the control that isolates the defect:
// it always reached the relay; /v2 did not.
func TestUnknownVersionedPathGetsTheRelayErrorEnvelope(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		t.Fatalf("an unknown path must never reach the upstream, got %s", r.URL.Path)
	}))
	defer upstream.Close()

	mux := wiringMux(t, upstream)
	for _, path := range []string{"/v1/definitely-not-proxied", "/v2/definitely-not-proxied"} {
		recorder := httptest.NewRecorder()
		mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, path, strings.NewReader(`{}`)))
		if recorder.Code != http.StatusNotFound {
			t.Fatalf("%s must be a 404, got %d", path, recorder.Code)
		}
		if contentType := recorder.Header().Get("Content-Type"); !strings.HasPrefix(contentType, "application/json") {
			t.Fatalf("%s must be answered in the OpenAI error shape, got content type %q", path, contentType)
		}
		var envelope struct {
			Error struct {
				Code string `json:"code"`
			} `json:"error"`
		}
		if err := json.Unmarshal(recorder.Body.Bytes(), &envelope); err != nil {
			t.Fatalf("%s must carry the relay's JSON error envelope, got plain text %q", path, recorder.Body.String())
		}
		if envelope.Error.Code != "unknown_path" {
			t.Fatalf("%s must name the refusal unknown_path, got %q", path, envelope.Error.Code)
		}
	}
}

// TestOperatorEndpointsStayWired keeps /healthz and /metrics reachable next
// to the relay's routes: they are the operator's window into the process and
// must survive any change to the route registration.
func TestOperatorEndpointsStayWired(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(`{}`))
	}))
	defer upstream.Close()

	mux := wiringMux(t, upstream)

	recorder := httptest.NewRecorder()
	mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/healthz", nil))
	if recorder.Code != http.StatusOK || strings.TrimSpace(recorder.Body.String()) != `{"ok":true}` {
		t.Fatalf("/healthz must answer the ok envelope, got %d %q", recorder.Code, recorder.Body.String())
	}

	recorder = httptest.NewRecorder()
	mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/metrics", nil))
	if recorder.Code != http.StatusOK || !strings.Contains(recorder.Body.String(), "nan_proxy_requests_total") {
		t.Fatalf("/metrics must expose the request counter, got %d %q", recorder.Code, recorder.Body.String())
	}
}

// TestMetricsSplitUpstreamFailureContract pins the /metrics surface of the
// upstream failure counters: an answered error response and a transport
// failure are distinct facts, exposed under distinct names, and the old
// ambiguous name nan_proxy_upstream_failures_total is gone for good. The
// observed defect this replaces: the single counter only ever moved on
// transport errors, so a dashboard built on it silently under-reported
// upstream distress through 429s and 5xx answers.
func TestMetricsSplitUpstreamFailureContract(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusInternalServerError)
		_, _ = w.Write([]byte(`{"error":{"message":"upstream","type":"server_error","code":"internal_error"}}`))
	}))
	defer upstream.Close()

	mux := wiringMux(t, upstream)
	recorder := httptest.NewRecorder()
	mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`)))
	if recorder.Code != http.StatusInternalServerError {
		t.Fatalf("the 500 must pass through, got %d", recorder.Code)
	}

	recorder = httptest.NewRecorder()
	mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/metrics", nil))
	body := recorder.Body.String()
	for _, want := range []string{
		"nan_proxy_upstream_error_responses_total 1\n",
		"nan_proxy_upstream_transport_failures_total 0\n",
	} {
		if !strings.Contains(body, want) {
			t.Fatalf("/metrics must expose %q, got:\n%s", want, body)
		}
	}
	if strings.Contains(body, "nan_proxy_upstream_failures_total") {
		t.Fatal("the ambiguous name must not be exposed any more")
	}
}

// TestMetricsExposeTelemetryFailureCounters pins the /metrics lines of the
// telemetry-failure counters (ODD nan-failure-observability T3): a usage record
// the log could not append and a rotation the logger could not complete are
// exposed under their own names — never swallowed — at zero on a healthy
// process.
func TestMetricsExposeTelemetryFailureCounters(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(`{}`))
	}))
	defer upstream.Close()

	mux := wiringMux(t, upstream)
	recorder := httptest.NewRecorder()
	mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/metrics", nil))
	body := recorder.Body.String()
	if got := metricValue(t, body, "nan_proxy_usage_write_failures_total"); got != "0" {
		t.Fatalf("nan_proxy_usage_write_failures_total = %q, want 0 on a healthy process", got)
	}
	if got := metricValue(t, body, "nan_proxy_usage_rotation_failures_total"); got != "0" {
		t.Fatalf("nan_proxy_usage_rotation_failures_total = %q, want 0 on a healthy process", got)
	}
}

// metricValue reads one metric line from a Prometheus body and returns its
// value as a string. The match is line-anchored on the name, so a common name
// never matches a longer nan_proxy_* name that ends with it.
func metricValue(t *testing.T, body, name string) string {
	t.Helper()
	for _, line := range strings.Split(body, "\n") {
		if rest, ok := strings.CutPrefix(line, name+" "); ok {
			return rest
		}
	}
	t.Fatalf("/metrics must expose %q, got:\n%s", name, body)
	return ""
}

// TestMetricsCountersSeedAndAccumulateAcrossRestarts is the cumulative rule
// (T3): a snapshot from a previous run seeds the relay's counters, so a new
// request continues from the seeded value instead of restarting at zero, and
// the snapshot's counters_since keeps the window it started.
func TestMetricsCountersSeedAndAccumulateAcrossRestarts(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(`{}`))
	}))
	defer upstream.Close()

	service, gate := meteringService(t, artifact(t, true), "", upstream)

	// A snapshot from a previous run: ten requests, window started an hour ago.
	since := time.Now().Add(-time.Hour)
	statePath := filepath.Join(t.TempDir(), "metrics.json")
	store, err := metricsstate.Open(statePath)
	if err != nil {
		t.Fatalf("open the snapshot writer: %v", err)
	}
	if _, err := store.SaveIfChanged(map[string]int64{"nan_proxy_requests_total": 10}, since); err != nil {
		t.Fatalf("write the snapshot: %v", err)
	}
	t.Setenv("NAN_PROXY_METRICS_STATE", statePath)

	opened, windowStart, err := metricsStateStartup(service, func(string, ...any) {})
	if err != nil {
		t.Fatalf("metrics-state startup must not fail on a valid snapshot: %v", err)
	}
	if opened == nil {
		t.Fatal("a valid state path must enable persistence")
	}
	if !windowStart.Equal(since) {
		t.Fatalf("the window start must be the snapshot's counters_since %v, got %v", since, windowStart)
	}

	mux := serveMux(service, operatorContext{gate: gate, budget: budget.Limits{ImagesPerMonth: 1000, CreditsPerDay: 1000}, countersSince: windowStart})
	recorder := httptest.NewRecorder()
	mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`)))
	if recorder.Code != http.StatusOK {
		t.Fatalf("the request must pass through, got %d", recorder.Code)
	}

	recorder = httptest.NewRecorder()
	mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/metrics", nil))
	body := recorder.Body.String()
	if got := metricValue(t, body, "nan_proxy_requests_total"); got != "11" {
		t.Fatalf("the seeded counter must keep accumulating: want 10 seeded + 1 request = 11, got %q", got)
	}
	gauge := metricValue(t, body, "nan_proxy_counters_since_seconds")
	seconds, err := strconv.ParseInt(gauge, 10, 64)
	if err != nil || seconds < 3600 {
		t.Fatalf("nan_proxy_counters_since_seconds = %q, want the snapshot's hour-old window in whole seconds", gauge)
	}
}

// TestMetricsExposeTheCountersWindowAndStateWriteFailures pins the two new
// /metrics lines (T3): the state file's own write-failure counter and the
// window gauge. Both are additive — every existing name keeps its own line —
// and on a process that never failed a save the counter reads zero.
func TestMetricsExposeTheCountersWindowAndStateWriteFailures(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(`{}`))
	}))
	defer upstream.Close()

	mux := wiringMux(t, upstream)
	recorder := httptest.NewRecorder()
	mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/metrics", nil))
	body := recorder.Body.String()
	if got := metricValue(t, body, "nan_proxy_metrics_state_write_failures_total"); got != "0" {
		t.Fatalf("nan_proxy_metrics_state_write_failures_total = %q, want 0 on a process that never failed a save", got)
	}
	gauge := metricValue(t, body, "nan_proxy_counters_since_seconds")
	seconds, err := strconv.ParseInt(gauge, 10, 64)
	if err != nil || seconds < 0 {
		t.Fatalf("nan_proxy_counters_since_seconds = %q, want a non-negative whole number of seconds", gauge)
	}
}

// TestMetricsPersistenceDisabledKeepsTheCountersPerProcess is the off rule
// (T3): with persistence disabled — NAN_PROXY_METRICS_STATE unset, the default
// — the counters stay per-process and /metrics is unchanged except the two
// additive lines. The variable is forced unset so an ambient value never
// decides this test's outcome.
func TestMetricsPersistenceDisabledKeepsTheCountersPerProcess(t *testing.T) {
	if prior, ok := os.LookupEnv("NAN_PROXY_METRICS_STATE"); ok {
		t.Cleanup(func() { _ = os.Setenv("NAN_PROXY_METRICS_STATE", prior) })
	}
	if err := os.Unsetenv("NAN_PROXY_METRICS_STATE"); err != nil {
		t.Fatalf("unset NAN_PROXY_METRICS_STATE: %v", err)
	}

	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(`{}`))
	}))
	defer upstream.Close()

	service, gate := meteringService(t, artifact(t, true), "", upstream)
	store, windowStart, err := metricsStateStartup(service, func(string, ...any) {})
	if err != nil {
		t.Fatalf("metrics-state startup must not fail when the env is unset: %v", err)
	}
	if store != nil {
		t.Fatal("an unset NAN_PROXY_METRICS_STATE must keep persistence disabled")
	}

	mux := serveMux(service, operatorContext{gate: gate, budget: budget.Limits{ImagesPerMonth: 1000, CreditsPerDay: 1000}, countersSince: windowStart})
	recorder := httptest.NewRecorder()
	mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`)))
	if recorder.Code != http.StatusOK {
		t.Fatalf("the request must pass through, got %d", recorder.Code)
	}

	recorder = httptest.NewRecorder()
	mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/metrics", nil))
	body := recorder.Body.String()
	if got := metricValue(t, body, "nan_proxy_requests_total"); got != "1" {
		t.Fatalf("nan_proxy_requests_total = %q, want the per-process 1 (persistence disabled seeds nothing)", got)
	}
	if got := metricValue(t, body, "requests_total"); got != "1" {
		t.Fatalf("requests_total = %q, want the common name still mapped", got)
	}
	if got := metricValue(t, body, "nan_proxy_metrics_state_write_failures_total"); got != "0" {
		t.Fatalf("nan_proxy_metrics_state_write_failures_total = %q, want 0", got)
	}
	metricValue(t, body, "nan_proxy_counters_since_seconds")
}

// TestMetricsStateSaveFailureWarnsOnceAndMovesTheCounter is the save-failure
// rule (T3): a save the store cannot complete warns exactly one line naming
// the path and the cause and moves nan_proxy_metrics_state_write_failures_total
// — never silently, and never blocking a request (the pump calls it on its own
// goroutine).
func TestMetricsStateSaveFailureWarnsOnceAndMovesTheCounter(t *testing.T) {
	statePath := filepath.Join(t.TempDir(), "metrics.json")
	store, err := metricsstate.Open(statePath)
	if err != nil {
		t.Fatalf("open the store: %v", err)
	}
	// Replace the destination with a non-empty directory after the store
	// opened: the atomic rename can never land on a directory, so the save must
	// fail and report the cause.
	if err := os.Mkdir(statePath, 0o700); err != nil {
		t.Fatalf("make the destination a directory: %v", err)
	}
	if err := os.WriteFile(filepath.Join(statePath, "blocker"), []byte("x"), 0o600); err != nil {
		t.Fatalf("block the destination: %v", err)
	}

	var failures atomic.Int64
	var lines []string
	warn := func(format string, args ...any) {
		lines = append(lines, fmt.Sprintf(format, args...))
	}
	metricsStateSaveOnce(map[string]int64{"nan_proxy_requests_total": 1}, time.Now(), store, warn, &failures)

	if got := failures.Load(); got != 1 {
		t.Fatalf("one failed save must move the counter exactly once, got %d", got)
	}
	if len(lines) != 1 {
		t.Fatalf("one failed save must warn exactly one line, got %d: %v", len(lines), lines)
	}
	if !strings.Contains(lines[0], statePath) {
		t.Fatalf("the warning must name the path %q, got %q", statePath, lines[0])
	}
}

// TestMetricsStateSetButEmptyStopsTheProcess is the env rule (T3): a value
// that is set but empty or whitespace stops the process naming the variable —
// persistence needs an explicit file path, and a blank one is a typo, never
// "off".
func TestMetricsStateSetButEmptyStopsTheProcess(t *testing.T) {
	for _, value := range []string{"", "   ", "\t\n"} {
		t.Run(fmt.Sprintf("value=%q", value), func(t *testing.T) {
			isolateState(t)
			t.Setenv("NAN_PROXY_USAGE_LOG", "off")
			t.Setenv("NAN_PROXY_METRICS_STATE", value)
			var out bytes.Buffer
			err := run([]string{"--gates", artifact(t, true), "--listen", "127.0.0.1:99999"}, &out)
			if err == nil || !strings.Contains(err.Error(), "NAN_PROXY_METRICS_STATE") {
				t.Fatalf("NAN_PROXY_METRICS_STATE=%q must stop the process naming the variable, got %v", value, err)
			}
		})
	}
}

// TestMetricsStateStartupDegradesAndTolerates covers the two startup rules the
// relay's own counters cannot show: a state path that cannot be opened degrades
// to per-process counters with one warning, and a damaged snapshot starts the
// counters at zero with one warning — neither ever stops the process.
func TestMetricsStateStartupDegradesAndTolerates(t *testing.T) {
	t.Run("an unusable path degrades to per-process counters", func(t *testing.T) {
		blocker := filepath.Join(t.TempDir(), "blocker")
		if err := os.WriteFile(blocker, []byte("x"), 0o600); err != nil {
			t.Fatalf("write the blocker: %v", err)
		}
		statePath := filepath.Join(blocker, "metrics.json")
		t.Setenv("NAN_PROXY_METRICS_STATE", statePath)
		upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			_, _ = w.Write([]byte(`{}`))
		}))
		defer upstream.Close()
		service, _ := meteringService(t, artifact(t, true), "", upstream)
		var lines []string
		warn := func(format string, args ...any) {
			lines = append(lines, fmt.Sprintf(format, args...))
		}
		store, _, err := metricsStateStartup(service, warn)
		if err != nil {
			t.Fatalf("an unusable path must degrade, not fail startup: %v", err)
		}
		if store != nil {
			t.Fatal("an unusable path must keep per-process counters")
		}
		if len(lines) != 1 {
			t.Fatalf("exactly one warning must be reported, got %d: %v", len(lines), lines)
		}
		if !strings.Contains(lines[0], statePath) || !strings.Contains(lines[0], "not usable") {
			t.Fatalf("the warning must name the path and say it is not usable, got %q", lines[0])
		}
	})

	t.Run("a path that is an existing directory degrades to per-process counters", func(t *testing.T) {
		statePath := filepath.Join(t.TempDir(), "metrics.json")
		if err := os.Mkdir(statePath, 0o700); err != nil {
			t.Fatalf("make the state path a directory: %v", err)
		}
		t.Setenv("NAN_PROXY_METRICS_STATE", statePath)
		upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			_, _ = w.Write([]byte(`{}`))
		}))
		defer upstream.Close()
		service, _ := meteringService(t, artifact(t, true), "", upstream)
		var lines []string
		warn := func(format string, args ...any) {
			lines = append(lines, fmt.Sprintf(format, args...))
		}
		store, _, err := metricsStateStartup(service, warn)
		if err != nil {
			t.Fatalf("a directory state path must degrade, not fail startup: %v", err)
		}
		if store != nil {
			t.Fatal("a directory state path must keep per-process counters")
		}
		if len(lines) != 1 {
			t.Fatalf("exactly one warning must be reported, got %d: %v", len(lines), lines)
		}
		if !strings.Contains(lines[0], statePath) || !strings.Contains(lines[0], "not usable") {
			t.Fatalf("the warning must name the path and say it is not usable, got %q", lines[0])
		}
	})

	t.Run("a damaged snapshot starts at zero without blocking", func(t *testing.T) {
		statePath := filepath.Join(t.TempDir(), "metrics.json")
		// Truncated mid-object: the counters inside can never be parsed, so a
		// relay that trusted them would seed from a file it cannot read.
		if err := os.WriteFile(statePath, []byte(`{"schema":"nan-proxy.metrics/v1","counters":{"nan_proxy_requests_total":99}`), 0o600); err != nil {
			t.Fatalf("write the damaged snapshot: %v", err)
		}
		t.Setenv("NAN_PROXY_METRICS_STATE", statePath)
		upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			_, _ = w.Write([]byte(`{}`))
		}))
		defer upstream.Close()
		service, _ := meteringService(t, artifact(t, true), "", upstream)
		var lines []string
		warn := func(format string, args ...any) {
			lines = append(lines, fmt.Sprintf(format, args...))
		}
		store, _, err := metricsStateStartup(service, warn)
		if err != nil {
			t.Fatalf("a damaged snapshot must not stop startup: %v", err)
		}
		if store == nil {
			t.Fatal("a writable path must still enable persistence even when the snapshot is damaged")
		}
		if got := service.Metrics.Requests.Load(); got != 0 {
			t.Fatalf("a damaged snapshot must not seed the counters, got requests=%d", got)
		}
		if len(lines) != 1 {
			t.Fatalf("exactly one warning must be reported, got %d: %v", len(lines), lines)
		}
		if !strings.Contains(lines[0], statePath) {
			t.Fatalf("the warning must name the path %q, got %q", statePath, lines[0])
		}
	})
}

// TestMetricsExposeTheCommonMetricNames pins the unified-telemetry contract
// (ODD gateway-production-readiness T5, S7): /metrics exposes the common
// metric names next to the nan_proxy_* counters, mapped from the same data.
// Additive: every existing name keeps its own line.
func TestMetricsExposeTheCommonMetricNames(t *testing.T) {
	t.Run("served and upstream-failed requests", func(t *testing.T) {
		upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			w.WriteHeader(http.StatusInternalServerError)
			_, _ = w.Write([]byte(`{"error":{"message":"upstream"}}`))
		}))
		defer upstream.Close()

		mux := wiringMux(t, upstream)
		for i := 0; i < 2; i++ {
			recorder := httptest.NewRecorder()
			mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`)))
			if recorder.Code != http.StatusInternalServerError {
				t.Fatalf("the 500 must pass through, got %d", recorder.Code)
			}
		}

		recorder := httptest.NewRecorder()
		mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/metrics", nil))
		body := recorder.Body.String()
		if got := metricValue(t, body, "requests_total"); got != "2" {
			t.Fatalf("requests_total must be 2, got %q", got)
		}
		if got := metricValue(t, body, "requests_failed_total"); got != "2" {
			t.Fatalf("requests_failed_total must be 2, got %q", got)
		}
		if got := metricValue(t, body, "requests_rejected_total"); got != "0" {
			t.Fatalf("requests_rejected_total must be 0, got %q", got)
		}
		// Additive: the existing counter keeps its own line.
		if got := metricValue(t, body, "nan_proxy_requests_total"); got != "2" {
			t.Fatalf("nan_proxy_requests_total must still be exposed, got %q", got)
		}
	})

	t.Run("a rate refusal counts as rejected and failed", func(t *testing.T) {
		upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			_, _ = w.Write([]byte(`{}`))
		}))
		defer upstream.Close()

		// One request per minute: the second is refused by the rate budget.
		mux := meteringMux(t, artifactWithLimits(t, `{"maxConcurrent":5,"requestsPerMinute":1,"slotTtlSecs":300,"queueWaitMs":0}`), "", upstream)
		for i := 0; i < 2; i++ {
			recorder := httptest.NewRecorder()
			mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`)))
		}

		recorder := httptest.NewRecorder()
		mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/metrics", nil))
		body := recorder.Body.String()
		if got := metricValue(t, body, "requests_total"); got != "2" {
			t.Fatalf("requests_total must be 2, got %q", got)
		}
		if got := metricValue(t, body, "requests_rejected_total"); got != "1" {
			t.Fatalf("requests_rejected_total must be 1, got %q", got)
		}
		if got := metricValue(t, body, "requests_failed_total"); got != "1" {
			t.Fatalf("requests_failed_total must be 1, got %q", got)
		}
	})
}

// TestNonLoopbackListenNeedsExplicitOptIn pins the edge guard: a --listen
// address that is not loopback is refused at startup unless the operator
// opted in with NAN_PROXY_ALLOW_NON_LOOPBACK_LISTEN, mirroring omlx's
// OMLX_ALLOW_INSECURE_BASE_URL. The address is TEST-NET-1 with an invalid
// port, so the only refusal the guard can produce is the guard itself: the
// process never reaches a bind that could succeed or hang.
func TestNonLoopbackListenNeedsExplicitOptIn(t *testing.T) {
	const nonLoopback = "192.0.2.1:99999"

	t.Run("refused without the opt-in", func(t *testing.T) {
		isolateState(t)
		var out bytes.Buffer
		err := run([]string{"--gates", artifact(t, true), "--listen", nonLoopback}, &out)
		if err == nil || !strings.Contains(err.Error(), "NAN_PROXY_ALLOW_NON_LOOPBACK_LISTEN") {
			t.Fatalf("a non-loopback listen must be refused by naming the opt-in, got %v", err)
		}
	})

	t.Run("an explicit negative keeps the refusal", func(t *testing.T) {
		isolateState(t)
		t.Setenv("NAN_PROXY_ALLOW_NON_LOOPBACK_LISTEN", "0")
		var out bytes.Buffer
		err := run([]string{"--gates", artifact(t, true), "--listen", nonLoopback}, &out)
		if err == nil || !strings.Contains(err.Error(), "NAN_PROXY_ALLOW_NON_LOOPBACK_LISTEN") {
			t.Fatalf("NAN_PROXY_ALLOW_NON_LOOPBACK_LISTEN=0 must not opt in, got %v", err)
		}
	})

	t.Run("an unreadable opt-in value is refused", func(t *testing.T) {
		isolateState(t)
		t.Setenv("NAN_PROXY_ALLOW_NON_LOOPBACK_LISTEN", "maybe")
		var out bytes.Buffer
		err := run([]string{"--gates", artifact(t, true), "--listen", nonLoopback}, &out)
		if err == nil || !strings.Contains(err.Error(), "NAN_PROXY_ALLOW_NON_LOOPBACK_LISTEN") {
			t.Fatalf("a typo in the opt-in must stop the process by name, got %v", err)
		}
	})

	t.Run("accepted with the opt-in", func(t *testing.T) {
		isolateState(t)
		t.Setenv("NAN_PROXY_ALLOW_NON_LOOPBACK_LISTEN", "1")
		var out bytes.Buffer
		err := run([]string{"--gates", artifact(t, true), "--listen", nonLoopback}, &out)
		// The guard passed: the only refusal left is the bind itself, on an
		// address this host does not own.
		if err == nil || !strings.Contains(err.Error(), "listen on "+nonLoopback) {
			t.Fatalf("with the opt-in the guard must pass and leave the bind error, got %v", err)
		}
	})

	t.Run("loopback needs no opt-in", func(t *testing.T) {
		isolateState(t)
		var out bytes.Buffer
		err := run([]string{"--gates", artifact(t, true), "--listen", "127.0.0.1:99999"}, &out)
		if err == nil || strings.Contains(err.Error(), "NAN_PROXY_ALLOW_NON_LOOPBACK_LISTEN") {
			t.Fatalf("a loopback listen must never be refused by the guard, got %v", err)
		}
	})
}

// TestAdminEndpointsRefuseNonLoopbackClients pins the admin boundary through
// the composition run() serves: the operator endpoints answer a loopback
// client and refuse a non-loopback one with 403, so an operator who opted
// into a non-loopback listen still keeps /healthz and /metrics local. The
// opt-in is a startup decision; this is the per-request refusal that keeps
// the admin surface local regardless of it.
func TestAdminEndpointsRefuseNonLoopbackClients(t *testing.T) {
	handler := adminGuard(wiringMux(t, instantUpstream(t)))
	for _, path := range []string{"/healthz", "/metrics"} {
		recorder := httptest.NewRecorder()
		// httptest.NewRequest's default remote (192.0.2.1:1234) is exactly
		// the non-loopback client this must refuse.
		handler.ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, path, nil))
		if recorder.Code != http.StatusForbidden {
			t.Fatalf("%s must refuse a non-loopback client with 403, got %d and %q", path, recorder.Code, recorder.Body.String())
		}
	}
}

// TestAdminEndpointsAnswerLoopbackClients is the control for the guard: a
// loopback client still reads both operator endpoints through the guarded
// composition, unchanged.
func TestAdminEndpointsAnswerLoopbackClients(t *testing.T) {
	handler := adminGuard(wiringMux(t, instantUpstream(t)))

	recorder := httptest.NewRecorder()
	request := httptest.NewRequest(http.MethodGet, "/healthz", nil)
	request.RemoteAddr = "127.0.0.1:54321"
	handler.ServeHTTP(recorder, request)
	if recorder.Code != http.StatusOK || strings.TrimSpace(recorder.Body.String()) != `{"ok":true}` {
		t.Fatalf("/healthz must answer a loopback client with the ok envelope, got %d %q", recorder.Code, recorder.Body.String())
	}

	recorder = httptest.NewRecorder()
	request = httptest.NewRequest(http.MethodGet, "/metrics", nil)
	request.RemoteAddr = "[::1]:54321"
	handler.ServeHTTP(recorder, request)
	if recorder.Code != http.StatusOK || !strings.Contains(recorder.Body.String(), "nan_proxy_requests_total") {
		t.Fatalf("/metrics must answer a loopback client with the counters, got %d %q", recorder.Code, recorder.Body.String())
	}
}

// TestNonLoopbackOptInValueMatrix pins the opt-in value matrix: only 1,
// true, yes and on (any case, surrounding whitespace ignored) opt in; 0,
// false, no and off explicitly keep the refusal; empty is the default off;
// any other value is a typo and stops the process, never a silent enable.
func TestNonLoopbackOptInValueMatrix(t *testing.T) {
	cases := []struct {
		value string
		want  bool
		err   bool
	}{
		{"", false, false}, {"1", true, false}, {"true", true, false},
		{"yes", true, false}, {"on", true, false}, {"TRUE", true, false},
		{" On ", true, false},
		{"0", false, false}, {"false", false, false}, {"no", false, false},
		{"off", false, false}, {"OFF", false, false},
		{"maybe", false, true}, {"2", false, true}, {"1,2", false, true},
	}
	for _, tc := range cases {
		t.Run("value="+tc.value, func(t *testing.T) {
			t.Setenv(allowNonLoopbackEnv, tc.value)
			got, err := nonLoopbackOptIn()
			if (err != nil) != tc.err {
				t.Fatalf("value %q: err=%v, want err=%v", tc.value, err, tc.err)
			}
			if got != tc.want {
				t.Fatalf("value %q: got %v, want %v", tc.value, got, tc.want)
			}
		})
	}
}

// TestIsLoopbackHostBranches pins every branch of the listen guard's
// loopback definition: "localhost" in any case, any 127.0.0.0/8 address and
// ::1 (brackets included or not) are loopback; a wildcard, a routable
// address, a 127-adjacent non-loopback address, an empty host and a
// trailing-dot "localhost." are not.
func TestIsLoopbackHostBranches(t *testing.T) {
	yes := []string{"localhost", "LOCALHOST", "LocalHost", "127.0.0.1", "127.9.8.7", "127.255.255.254", "::1", "[::1]"}
	no := []string{"0.0.0.0", "192.0.2.1", "128.0.0.1", "10.0.0.1", "", "localhost."}
	for _, host := range yes {
		if !isLoopbackHost(host) {
			t.Errorf("isLoopbackHost(%q) = false, want true", host)
		}
	}
	for _, host := range no {
		if isLoopbackHost(host) {
			t.Errorf("isLoopbackHost(%q) = true, want false", host)
		}
	}
}

// TestAdminGuardBoundaries pins the guard through the composition run()
// serves: both operator endpoints answer a loopback client (IPv4 and IPv6
// forms) with 200, refuse a non-loopback client, a malformed RemoteAddr and
// an empty one with 403 carrying the refusal text, and a relay route is not
// admin-guarded at all.
func TestAdminGuardBoundaries(t *testing.T) {
	handler := adminGuard(wiringMux(t, instantUpstream(t)))
	for _, path := range []string{"/healthz", "/metrics"} {
		for _, remote := range []string{"127.0.0.1:1", "127.9.8.7:2", "[::1]:3"} {
			recorder := httptest.NewRecorder()
			request := httptest.NewRequest(http.MethodGet, path, nil)
			request.RemoteAddr = remote
			handler.ServeHTTP(recorder, request)
			if recorder.Code != http.StatusOK {
				t.Errorf("%s from %s: got %d, want 200", path, remote, recorder.Code)
			}
		}
		for _, remote := range []string{"192.0.2.1:1", "10.0.0.5:2", "garbage", ""} {
			recorder := httptest.NewRecorder()
			request := httptest.NewRequest(http.MethodGet, path, nil)
			request.RemoteAddr = remote
			handler.ServeHTTP(recorder, request)
			if recorder.Code != http.StatusForbidden {
				t.Errorf("%s from %s: got %d, want 403", path, remote, recorder.Code)
			}
			if !strings.Contains(recorder.Body.String(), "loopback-only") {
				t.Errorf("%s from %s: body %q lacks the refusal text", path, remote, recorder.Body.String())
			}
		}
	}
	recorder := httptest.NewRecorder()
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
	request.RemoteAddr = "192.0.2.1:1"
	handler.ServeHTTP(recorder, request)
	if recorder.Code == http.StatusForbidden {
		t.Error("a relay route must not be admin-guarded")
	}
}

// TestGuardOrdering pins the startup refusal order: the --gates refusal
// precedes the listen guard, a declared-but-not-enforcing gate still stops
// the process whatever the listen address, an opted-in non-loopback listen
// passes the guard and leaves only the bind error, and a malformed --listen
// is refused as a host:port address before any bind.
func TestGuardOrdering(t *testing.T) {
	t.Run("no gates beats the listen guard", func(t *testing.T) {
		isolateState(t)
		var out bytes.Buffer
		err := run([]string{"--listen", "192.0.2.1:99999"}, &out)
		if err == nil || !strings.Contains(err.Error(), "--gates is required") {
			t.Fatalf("got %v, want the --gates refusal first", err)
		}
	})
	t.Run("non-enforcing gate still stops the process", func(t *testing.T) {
		isolateState(t)
		var out bytes.Buffer
		err := run([]string{"--gates", artifact(t, false), "--listen", "127.0.0.1:0"}, &out)
		if err == nil || !strings.Contains(err.Error(), "declared but not enforcing") {
			t.Fatalf("got %v, want the enforcing refusal", err)
		}
		err = run([]string{"--gates", artifact(t, false), "--listen", "192.0.2.1:99999"}, &out)
		if err == nil {
			t.Fatal("both refusals wrong: the process must stop")
		}
	})
	t.Run("opt-in yes passes the guard end to end", func(t *testing.T) {
		isolateState(t)
		t.Setenv(allowNonLoopbackEnv, "yes")
		var out bytes.Buffer
		err := run([]string{"--gates", artifact(t, true), "--listen", "192.0.2.1:99999"}, &out)
		if err == nil || !strings.Contains(err.Error(), "listen on 192.0.2.1:99999") {
			t.Fatalf("got %v, want the guard passed and the bind error left", err)
		}
	})
	t.Run("malformed listen is refused as host:port", func(t *testing.T) {
		isolateState(t)
		var out bytes.Buffer
		err := run([]string{"--gates", artifact(t, true), "--listen", "notahostport"}, &out)
		if err == nil || !strings.Contains(err.Error(), "host:port") {
			t.Fatalf("got %v, want a host:port refusal", err)
		}
	})
}

// TestAdminRoutesAreRegisteredAndGuarded pins the single source of truth for
// the operator surface: every route in adminRoutes must be registered by
// serveMux (a loopback client gets its real answer, never a 404) and must be
// guarded by adminGuard (a non-loopback client gets 403). Both sides derive
// from the one table, so a route added to it is registered and guarded
// together; this test fails the moment either side stops deriving from it — a
// table route serveMux forgets to register answers 404 to a loopback client,
// and a table route the guard forgets answers 200 to a non-loopback one.
func TestAdminRoutesAreRegisteredAndGuarded(t *testing.T) {
	handler := adminGuard(wiringMux(t, instantUpstream(t)))
	for _, route := range adminRoutes {
		recorder := httptest.NewRecorder()
		request := httptest.NewRequest(http.MethodGet, route.path, nil)
		request.RemoteAddr = "127.0.0.1:1"
		handler.ServeHTTP(recorder, request)
		if recorder.Code == http.StatusNotFound {
			t.Errorf("%s is in adminRoutes but serveMux does not register it: a loopback client got 404", route.path)
		}
		if recorder.Code == http.StatusForbidden {
			t.Errorf("%s is in adminRoutes but a loopback client is refused: got 403", route.path)
		}

		recorder = httptest.NewRecorder()
		request = httptest.NewRequest(http.MethodGet, route.path, nil)
		request.RemoteAddr = "192.0.2.1:1"
		handler.ServeHTTP(recorder, request)
		if recorder.Code != http.StatusForbidden {
			t.Errorf("%s is in adminRoutes but a non-loopback client is not guarded: got %d", route.path, recorder.Code)
		}
	}
}

// TestMetricsExposeTheStreamInterruptedCounter pins the /metrics surface of
// the third upstream-failure fact: a stream that dies after the status
// headers were sent moves nan_proxy_stream_interrupted_total, and neither of
// the two answer-based counters. The upstream aborts a real connection
// mid-stream — the same wire shape a dead provider leaves — so the counter
// is exercised end to end through the mux run() serves, not only through a
// fake transport.
func TestMetricsExposeTheStreamInterruptedCounter(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte("data: first\n\n"))
		if flusher, ok := w.(http.Flusher); ok {
			flusher.Flush()
		}
		conn, _, err := w.(http.Hijacker).Hijack()
		if err != nil {
			t.Errorf("hijack the upstream connection: %v", err)
			return
		}
		_ = conn.Close()
	}))
	defer upstream.Close()

	mux := wiringMux(t, upstream)
	recorder := httptest.NewRecorder()
	mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3","stream":true}`)))
	if recorder.Body.String() != "data: first\n\n" {
		t.Fatalf("the caller must see exactly the truncated stream, got %q", recorder.Body.String())
	}

	recorder = httptest.NewRecorder()
	mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/metrics", nil))
	body := recorder.Body.String()
	for _, want := range []string{
		"nan_proxy_stream_interrupted_total 1\n",
		"nan_proxy_stream_client_left_total 0\n",
		"nan_proxy_upstream_transport_failures_total 0\n",
		"nan_proxy_upstream_error_responses_total 0\n",
	} {
		if !strings.Contains(body, want) {
			t.Fatalf("/metrics must expose %q, got:\n%s", want, body)
		}
	}
}

// TestCapabilitiesEndpointReportsTheGatesOwnNumbers pins the capability
// probe (ODD gateway-production-readiness T7, S9): /capabilities answers a
// loopback client with the gate-derived flags the relay enforces — which
// metering dimensions the artifact states, the numbers in force, the routes
// served and the image budget — so a caller can ask "what can you do?"
// without guessing. The numbers asserted are the fixture's own: the artifact
// states maxConcurrent 5 / requestsPerMinute 60 / slotTtlSecs 300 and the
// metering fixture states a 1000/1000 image budget.
func TestCapabilitiesEndpointReportsTheGatesOwnNumbers(t *testing.T) {
	mux := wiringMux(t, instantUpstream(t))
	recorder := httptest.NewRecorder()
	mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/capabilities", nil))
	if recorder.Code != http.StatusOK {
		t.Fatalf("/capabilities must answer a loopback client with 200, got %d and %q", recorder.Code, recorder.Body.String())
	}
	report := decodeCapabilities(t, recorder.Body.Bytes())
	if report.Gate.ID != "nan-limit" || report.Gate.Kind != "rate-limit" || !report.Gate.Enforced || report.Gate.Upstream != "nan" {
		t.Fatalf("the report must name the gate the relay enforces, got %+v", report.Gate)
	}
	if report.Provider.ID != "nan" || len(report.Provider.Models) != 1 || report.Provider.Models[0] != "glm5.3" {
		t.Fatalf("the report must name the gate's provider models, got %+v", report.Provider)
	}
	for _, path := range relay.Paths {
		if !slices.Contains(report.Routes, path) {
			t.Fatalf("routes must include the served route %s, got %v", path, report.Routes)
		}
	}
	// The limits in force are the artifact's own numbers, and the queue
	// dimensions carry the relay's stated defaults even when unstated.
	for name, want := range map[string]float64{
		"maxConcurrent":     5,
		"requestsPerMinute": 60,
		"slotTtlSecs":       300,
		"queueWaitMs":       30000,
		"maxQueued":         32,
	} {
		if got, ok := report.Limits[name].(float64); !ok || got != want {
			t.Fatalf("limits.%s must be %v, got %v", name, want, report.Limits[name])
		}
	}
	// The capability flags: stated dimensions metered, unstated not.
	for _, name := range []string{"maxConcurrent", "requestsPerMinute", "slotTtlSecs", "queueWaitMs", "maxQueued", "imageBudget"} {
		if !report.Capabilities[name] {
			t.Fatalf("capabilities.%s must be true, got %v", name, report.Capabilities[name])
		}
	}
	if report.Capabilities["maxConcurrentPerModel"] {
		t.Fatal("an unstated per-model map is not metered: capabilities.maxConcurrentPerModel must be false")
	}
	if report.ImageBudget.ImagesPerMonth != 1000 || report.ImageBudget.CreditsPerDay != 1000 {
		t.Fatalf("the report must state the image budget in force, got %+v", report.ImageBudget)
	}
}

// TestCapabilitiesFlagsUnstatedDimensionsFalse is the other side of the same
// contract: an empty limits object meters nothing, so every gate-derived flag
// is false and the unstated numbers are null — never a default substituted
// for a measured number. The queue dimensions stay true with their stated
// defaults: they are the one dimension with a relay-side default.
func TestCapabilitiesFlagsUnstatedDimensionsFalse(t *testing.T) {
	mux := meteringMux(t, artifactWithLimits(t, `{}`), "", instantUpstream(t))
	recorder := httptest.NewRecorder()
	mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/capabilities", nil))
	if recorder.Code != http.StatusOK {
		t.Fatalf("/capabilities must answer, got %d and %q", recorder.Code, recorder.Body.String())
	}
	report := decodeCapabilities(t, recorder.Body.Bytes())
	for _, name := range []string{"maxConcurrent", "requestsPerMinute", "slotTtlSecs", "maxConcurrentPerModel"} {
		if report.Capabilities[name] {
			t.Fatalf("capabilities.%s must be false for an unstated dimension", name)
		}
		if report.Limits[name] != nil {
			t.Fatalf("limits.%s must be null for an unstated dimension, got %v", name, report.Limits[name])
		}
	}
	if !report.Capabilities["queueWaitMs"] || report.Limits["queueWaitMs"] != float64(30000) {
		t.Fatalf("queueWaitMs is always in force at its stated default, got %v", report.Limits["queueWaitMs"])
	}
}

// TestCapabilitiesEndpointIsLoopbackOnly pins the admin boundary for the new
// operator endpoint: it derives from adminRoutes, so adminGuard keeps it
// loopback-only exactly like /healthz and /metrics.
func TestCapabilitiesEndpointIsLoopbackOnly(t *testing.T) {
	handler := adminGuard(wiringMux(t, instantUpstream(t)))
	recorder := httptest.NewRecorder()
	// httptest.NewRequest's default remote (192.0.2.1:1234) is non-loopback.
	handler.ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/capabilities", nil))
	if recorder.Code != http.StatusForbidden {
		t.Fatalf("/capabilities must refuse a non-loopback client with 403, got %d and %q", recorder.Code, recorder.Body.String())
	}
}

// TestCapabilityFlagsNameTheMeteredDimensions pins the gates-package flag
// derivation the endpoint reports: one flag per metering dimension, true when
// the artifact states a number, false when it left the dimension unstated.
// The queue dimensions are always true (relay-side stated defaults); the
// image budget is not a gate dimension and is not in this map.
func TestCapabilityFlagsNameTheMeteredDimensions(t *testing.T) {
	stated := gates.Limits{
		MaxConcurrent:         ptrInt(5),
		RequestsPerMinute:     ptrInt(60),
		SlotTTLSecs:           ptrInt(300),
		MaxConcurrentPerModel: ptrInt(2),
	}
	for name, want := range stated.Capabilities() {
		if !want {
			t.Fatalf("a stated dimension must report its flag true: %s", name)
		}
	}
	for name, want := range (gates.Limits{}).Capabilities() {
		switch name {
		case "queueWaitMs", "maxQueued":
			if !want {
				t.Fatalf("%s is always in force at its stated default", name)
			}
		default:
			if want {
				t.Fatalf("an unstated dimension must report its flag false: %s", name)
			}
		}
	}
	if _, ok := (gates.Limits{}).Capabilities()["imageBudget"]; ok {
		t.Fatal("the image budget is relay-owned, not a gate dimension: Capabilities must not name it")
	}
}

func ptrInt(value int) *int { return &value }

// capabilitiesAnswer is the /capabilities answer shape the tests decode.
type capabilitiesAnswer struct {
	Gate struct {
		ID       string `json:"id"`
		Kind     string `json:"kind"`
		Enforced bool   `json:"enforced"`
		Upstream string `json:"upstream"`
	} `json:"gate"`
	Provider struct {
		ID     string   `json:"id"`
		Models []string `json:"models"`
	} `json:"provider"`
	Routes       []string          `json:"routes"`
	Limits       map[string]any    `json:"limits"`
	Capabilities map[string]bool   `json:"capabilities"`
	ImageBudget  imageBudgetReport `json:"imageBudget"`
}

type imageBudgetReport struct {
	ImagesPerMonth int `json:"imagesPerMonth"`
	CreditsPerDay  int `json:"creditsPerDay"`
}

func decodeCapabilities(t *testing.T, body []byte) capabilitiesAnswer {
	t.Helper()
	var report capabilitiesAnswer
	if err := json.Unmarshal(body, &report); err != nil {
		t.Fatalf("/capabilities must answer the documented JSON object, got %q: %v", body, err)
	}
	return report
}

func TestRefusesToServeWithoutAGatePath(t *testing.T) {
	isolateState(t)
	var out bytes.Buffer
	err := run(nil, &out)
	if err == nil || !strings.Contains(err.Error(), "--gates is required") {
		t.Fatalf("the limits come from the manifest, so a missing path is fatal: %v", err)
	}
}

// isolateState keeps every test off the operator's real image budget: the state
// file belongs in the test's own temp dir, never in the home directory.
func isolateState(t *testing.T) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "state", "budget.json")
	t.Setenv("NAN_PROXY_BUDGET_STATE", path)
	return path
}

func TestRefusesADeclaredButNotEnforcingGate(t *testing.T) {
	isolateState(t)
	var out bytes.Buffer
	err := run([]string{"--gates", artifact(t, false), "--listen", "127.0.0.1:0"}, &out)
	if err == nil {
		t.Fatal("serving a gate that is not enforcing would apply numbers nobody honours")
	}
	if !strings.Contains(err.Error(), "declared but not enforcing") {
		t.Fatalf("the refusal must name the gap, got %q", err)
	}
}

func TestRefusesAnUnknownProvider(t *testing.T) {
	isolateState(t)
	var out bytes.Buffer
	err := run([]string{"--gates", artifact(t, true), "--provider", "omlx", "--listen", "127.0.0.1:0"}, &out)
	if err == nil || !strings.Contains(err.Error(), "no gate meters upstream omlx") {
		t.Fatalf("an upstream this artifact does not meter must be refused: %v", err)
	}
}

func TestStartupLineStatesWhichLimitsAreInForce(t *testing.T) {
	// A bad listen address keeps run from blocking: it fails after the gate
	// resolves, which is enough to observe the startup line.
	isolateState(t)
	var out bytes.Buffer
	_ = run([]string{"--gates", artifact(t, true), "--listen", "127.0.0.1:99999"}, &out)
	line := out.String()
	for _, want := range []string{"nan-limit", "maxConcurrent 5", "requestsPerMinute 60/min", "slotTtl 300s"} {
		if !strings.Contains(line, want) {
			t.Fatalf("the startup line must state %q so an operator can see what is enforced, got %q", want, line)
		}
	}
}

func TestRefusesToForwardToItself(t *testing.T) {
	// The dangerous configuration is a gate whose forward target is the relay's
	// own listener: the artifact says so, so nothing binds and the test cannot
	// hang on a live server.
	body := `{"schema":"jai-full-agent.gates/v1","generatedFrom":{"manifest":"m","preset":"local-first"},"gates":[{"id":"nan-limit","kind":"rate-limit","upstream":"nan","enforced":true,"upstreamBaseUrl":"http://127.0.0.1:8083/v1","proxy":{"id":"nan-proxy","baseUrl":"http://127.0.0.1:8084/v1"},"limits":{},"provider":{"id":"nan","baseUrl":"http://127.0.0.1:8083/v1","models":["glm5.3"]}}]}`
	path := filepath.Join(t.TempDir(), "gates.json")
	if err := os.WriteFile(path, []byte(body), 0o600); err != nil {
		t.Fatalf("write artifact: %v", err)
	}
	var out bytes.Buffer
	err := run([]string{"--gates", path, "--listen", "127.0.0.1:8083"}, &out)
	if err == nil || !strings.Contains(err.Error(), "own listener") {
		t.Fatalf("a relay pointed at its own listener must refuse to start, got %v", err)
	}
}

// TestRefusesARateLimitGateWithEmptyLimits pins the startup guard (T2): a
// rate-limit gate that states no limits and runs without a --limits override
// would serve unlimited concurrency — slotsMax 0 admits every request — so
// the process refuses with a named, actionable error instead of silently
// serving unmetered traffic.
func TestRefusesARateLimitGateWithEmptyLimits(t *testing.T) {
	isolateState(t)
	var out bytes.Buffer
	// The invalid listen keeps run from blocking; the guard fires before any
	// of that, so the refusal is the guard's, not the listener's.
	err := run([]string{"--gates", artifactWithLimits(t, `{}`), "--listen", "127.0.0.1:99999"}, &out)
	if err == nil {
		t.Fatal("a rate-limit gate with empty limits must refuse startup: it would serve unlimited concurrency")
	}
	for _, want := range []string{"nan-limit", "empty limits", "--limits", "manifest artifact"} {
		if !strings.Contains(err.Error(), want) {
			t.Fatalf("the refusal must name %q so the operator can act on it, got %q", want, err)
		}
	}
}

// TestAcceptsARateLimitGateWithEmptyLimitsWhenOverrideSupplied: an explicit
// --limits override states the numbers, so the guard stays out of the way —
// the override always wins over the empty artifact.
func TestAcceptsARateLimitGateWithEmptyLimitsWhenOverrideSupplied(t *testing.T) {
	isolateState(t)
	var out bytes.Buffer
	// The invalid listen keeps run from blocking: the point is that the guard
	// did not fire and the startup line states the override in force.
	err := run([]string{"--gates", artifactWithLimits(t, `{}`), "--limits", limitsOverrideFile(t, `{"maxConcurrent":7}`), "--listen", "127.0.0.1:99999"}, &out)
	if err == nil || strings.Contains(err.Error(), "empty limits") {
		t.Fatalf("a valid override must win over the empty-limits guard, got %v", err)
	}
	if !strings.Contains(out.String(), "limits override") {
		t.Fatalf("the startup line must state the override in force, got %q", out.String())
	}
}

// TestNonRateGateWithEmptyLimitsStarts: the guard is additive — a gate that
// is not a rate-limit kind states no limits and still starts exactly as
// before.
func TestNonRateGateWithEmptyLimitsStarts(t *testing.T) {
	isolateState(t)
	body := `{"schema":"jai-full-agent.gates/v1","generatedFrom":{"manifest":"m","preset":"local-first"},"gates":[{"id":"nan-audit","kind":"audit","upstream":"nan","enforced":true,"upstreamBaseUrl":"https://api.nan.builders/v1","proxy":{"id":"nan-proxy","baseUrl":"http://127.0.0.1:8083/v1"},"limits":{},"provider":{"id":"nan","baseUrl":"http://127.0.0.1:8083/v1","models":["glm5.3"]}}]}`
	path := filepath.Join(t.TempDir(), "gates.json")
	if err := os.WriteFile(path, []byte(body), 0o600); err != nil {
		t.Fatalf("write artifact: %v", err)
	}
	var out bytes.Buffer
	// The invalid listen keeps run from blocking: the point is that the guard
	// did not fire and the startup line states the gate.
	err := run([]string{"--gates", path, "--listen", "127.0.0.1:99999"}, &out)
	if err == nil || strings.Contains(err.Error(), "empty limits") {
		t.Fatalf("a non-rate-limit gate with empty limits must not meet the guard, got %v", err)
	}
	if !strings.Contains(out.String(), "nan-audit") {
		t.Fatalf("the startup line must state the gate, got %q", out.String())
	}
}

// TestDisabledRateLimitGateWithEmptyLimitsIsRefusedAsNotEnforcing pins
// advisory 1 end to end: a rate-limit gate the operator explicitly disabled
// (enforced: false) with empty limits is refused for being disabled — the
// relay's own named refusal — and never by the empty-limits guard, whose
// remediation would name the wrong defect.
func TestDisabledRateLimitGateWithEmptyLimitsIsRefusedAsNotEnforcing(t *testing.T) {
	isolateState(t)
	var out bytes.Buffer
	err := run([]string{"--gates", writeArtifact(t, "false", `{}`), "--listen", "127.0.0.1:99999"}, &out)
	if err == nil {
		t.Fatal("a gate declared but not enforcing must stop the process")
	}
	if !strings.Contains(err.Error(), "declared but not enforcing") {
		t.Fatalf("the refusal must name the gap, got %q", err)
	}
	if strings.Contains(err.Error(), "empty limits") {
		t.Fatalf("a disabled gate is refused for being disabled, never as empty limits, got %q", err)
	}
}

// TestSetButInvalidMaxConcurrentIsRefusedByNameNeverAsEmptyLimits pins
// advisory 2 end to end: an explicit maxConcurrent: 0 is a set-but-invalid
// limit, refused by name (>= 1), and the empty-limits guard's remediation
// never answers it — an explicit 0 is a statement, not an absence.
func TestSetButInvalidMaxConcurrentIsRefusedByNameNeverAsEmptyLimits(t *testing.T) {
	isolateState(t)
	var out bytes.Buffer
	err := run([]string{"--gates", artifactWithLimits(t, `{"maxConcurrent":0}`), "--listen", "127.0.0.1:99999"}, &out)
	if err == nil {
		t.Fatal("an explicit maxConcurrent: 0 must stop the process")
	}
	for _, want := range []string{"maxConcurrent", ">= 1"} {
		if !strings.Contains(err.Error(), want) {
			t.Fatalf("the refusal must name %q, got %q", want, err)
		}
	}
	if strings.Contains(err.Error(), "empty limits") {
		t.Fatalf("a set-but-invalid number must never be reported as empty limits, got %q", err)
	}
}

// TestUsageLogOffSwitchRecordsNothing pins advisory 3: NAN_PROXY_USAGE_LOG
// carries a documented off switch (off, 0, false, no — case-insensitive). The
// value records nothing and creates no file — before the switch the relay
// opened a file literally named "off" — while startup proceeds exactly as
// with the log unset. The installer default stays on: unset takes its own
// default path.
func TestUsageLogOffSwitchRecordsNothing(t *testing.T) {
	for _, value := range []string{"off", "0", "false", "no", "OFF"} {
		t.Run(value, func(t *testing.T) {
			isolateState(t)
			dir := t.TempDir()
			t.Chdir(dir)
			t.Setenv("NAN_PROXY_USAGE_LOG", value)
			var out bytes.Buffer
			// The invalid listen keeps run from blocking after startup: the
			// point is that the off switch let it proceed, like an unset log.
			err := run([]string{"--gates", artifactWithLimits(t, `{"maxConcurrent":5}`), "--listen", "127.0.0.1:99999"}, &out)
			if err == nil || !strings.Contains(err.Error(), "listen on 127.0.0.1:99999") {
				t.Fatalf("the off switch must let startup proceed past the usage log to the bind, got %v", err)
			}
			entries, readErr := os.ReadDir(dir)
			if readErr != nil {
				t.Fatalf("read the working dir: %v", readErr)
			}
			if len(entries) != 0 {
				t.Fatalf("NAN_PROXY_USAGE_LOG=%s must create no file, found %d in the working dir", value, len(entries))
			}
		})
	}
}

// TestUsageLogPathStillOpensTheFile preserves the on path through run(): a
// value that is not the off switch is the log's path exactly as before — the
// file is created at startup and startup proceeds.
func TestUsageLogPathStillOpensTheFile(t *testing.T) {
	isolateState(t)
	dir := t.TempDir()
	t.Chdir(dir)
	logPath := filepath.Join(dir, "usage.jsonl")
	t.Setenv("NAN_PROXY_USAGE_LOG", logPath)
	var out bytes.Buffer
	err := run([]string{"--gates", artifactWithLimits(t, `{"maxConcurrent":5}`), "--listen", "127.0.0.1:99999"}, &out)
	if err == nil || !strings.Contains(err.Error(), "listen on 127.0.0.1:99999") {
		t.Fatalf("a log path must let startup proceed past the usage log to the bind, got %v", err)
	}
	if _, statErr := os.Stat(logPath); statErr != nil {
		t.Fatalf("the usage log file must be opened at startup: %v", statErr)
	}
}

// TestStartupLineStatesTheImageBudget makes the two limits visible to the
// operator, defaults included: a budget nobody can read off the startup line is
// a budget nobody checks.
func TestStartupLineStatesTheImageBudget(t *testing.T) {
	cases := []struct {
		name    string
		images  string
		credits string
		want    []string
	}{
		{"defaults", "", "", []string{"25 images/month", "10 credits/day"}},
		{"configured", "7", "3", []string{"7 images/month", "3 credits/day"}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			statePath := isolateState(t)
			t.Setenv("NAN_PROXY_IMAGES_PER_MONTH", tc.images)
			t.Setenv("NAN_PROXY_CREDITS_PER_DAY", tc.credits)
			var out bytes.Buffer
			_ = run([]string{"--gates", artifact(t, true), "--listen", "127.0.0.1:99999"}, &out)
			for _, want := range tc.want {
				if !strings.Contains(out.String(), want) {
					t.Fatalf("the startup line must state %q, got %q", want, out.String())
				}
			}
			if !strings.Contains(out.String(), statePath) {
				t.Fatalf("the startup line must name the budget state file %q, got %q", statePath, out.String())
			}
		})
	}
}

// TestRefusesAnUnusableBudgetLimit: a limit is a stated number. A typo must stop
// the process, never fall back to a default the operator did not choose.
func TestRefusesAnUnusableBudgetLimit(t *testing.T) {
	cases := []struct {
		variable string
		value    string
	}{
		{"NAN_PROXY_IMAGES_PER_MONTH", "abc"},
		{"NAN_PROXY_IMAGES_PER_MONTH", "0"},
		{"NAN_PROXY_CREDITS_PER_DAY", "-2"},
	}
	for _, tc := range cases {
		t.Run(tc.variable+"="+tc.value, func(t *testing.T) {
			isolateState(t)
			t.Setenv(tc.variable, tc.value)
			var out bytes.Buffer
			err := run([]string{"--gates", artifact(t, true), "--listen", "127.0.0.1:99999"}, &out)
			if err == nil || !strings.Contains(err.Error(), tc.variable) {
				t.Fatalf("%s=%q must be refused by name, got %v", tc.variable, tc.value, err)
			}
		})
	}
}

// TestRefusesACorruptBudgetState keeps a spent month from being refunded by a
// damaged file: starting from zero would silently unspend it.
func TestRefusesACorruptBudgetState(t *testing.T) {
	statePath := isolateState(t)
	if err := os.MkdirAll(filepath.Dir(statePath), 0o700); err != nil {
		t.Fatalf("create the state dir: %v", err)
	}
	if err := os.WriteFile(statePath, []byte(`{"month":`), 0o600); err != nil {
		t.Fatalf("write a corrupt state file: %v", err)
	}
	var out bytes.Buffer
	err := run([]string{"--gates", artifact(t, true), "--listen", "127.0.0.1:99999"}, &out)
	if err == nil || !strings.Contains(err.Error(), statePath) {
		t.Fatalf("a corrupt budget state must be refused by name, got %v", err)
	}
}

// chatBody is one chat request that names a model, which is what per-model
// slot selection reads from a bounded peek of the body.
const chatBody = `{"model":"glm5.3","messages":[{"role":"user","content":"ping"}]}`

// send serves one chat request through mux and returns the recorded answer, so
// a test asserts on the status and the error shape the caller receives.
func send(mux *http.ServeMux) *httptest.ResponseRecorder {
	recorder := httptest.NewRecorder()
	mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(chatBody)))
	return recorder
}

// sendWithin serves one request with a bounded wait. The requests it is used on
// must be refused without the upstream ever being touched, so a regression that
// forwards them instead of refusing fails here instead of blocking on the held
// upstream until Go's own test timeout.
func sendWithin(t *testing.T, mux *http.ServeMux) *httptest.ResponseRecorder {
	t.Helper()
	done := make(chan *httptest.ResponseRecorder, 1)
	go func() { done <- send(mux) }()
	select {
	case recorder := <-done:
		return recorder
	case <-time.After(5 * time.Second):
		t.Fatal("the request must be refused, not forwarded: it is still waiting on the held upstream")
		return nil
	}
}

// openAIError decodes the relay's error envelope, which is the shape a
// consumer branches on.
func openAIError(t *testing.T, body []byte) (code, message string) {
	t.Helper()
	var envelope struct {
		Error struct {
			Message string `json:"message"`
			Code    string `json:"code"`
		} `json:"error"`
	}
	if err := json.Unmarshal(body, &envelope); err != nil {
		t.Fatalf("the refusal must be an OpenAI-shaped JSON error, got %q: %v", body, err)
	}
	return envelope.Error.Code, envelope.Error.Message
}

// instantUpstream answers every request immediately, so a test about metering
// never depends on upstream timing.
func instantUpstream(t *testing.T) *httptest.Server {
	t.Helper()
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	t.Cleanup(server.Close)
	return server
}

// blockingUpstream holds every request open until the test releases it, so a
// test can occupy concurrency slots without sleeping on a clock.
type blockingUpstream struct {
	server  *httptest.Server
	arrived chan string
	release chan struct{}
	once    sync.Once
}

func newBlockingUpstream(t *testing.T) *blockingUpstream {
	t.Helper()
	upstream := &blockingUpstream{arrived: make(chan string, 16), release: make(chan struct{})}
	upstream.server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(io.LimitReader(r.Body, 4096))
		upstream.arrived <- string(body)
		<-upstream.release
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	t.Cleanup(func() {
		upstream.unblock()
		upstream.server.Close()
	})
	return upstream
}

// unblock releases every held request exactly once.
func (b *blockingUpstream) unblock() { b.once.Do(func() { close(b.release) }) }

// waitArrival waits until the upstream received one request: the request holds
// its slot from then until the test releases it.
func (b *blockingUpstream) waitArrival(t *testing.T) string {
	t.Helper()
	select {
	case body := <-b.arrived:
		return body
	case <-time.After(5 * time.Second):
		t.Fatal("the upstream must receive the request the relay admitted")
		return ""
	}
}

// TestNoOverrideKeepsTheGatesOwnLimits is the control for the optional local
// override: with no --limits file the gate's own declaration is the only thing
// that meters, including the empty declaration that meters nothing today, and
// the startup report gains no line at all.
func TestNoOverrideKeepsTheGatesOwnLimits(t *testing.T) {
	t.Run("an empty gate refuses nothing", func(t *testing.T) {
		mux := meteringMux(t, artifactWithLimits(t, `{}`), "", instantUpstream(t))
		for i := 0; i < 4; i++ {
			if recorder := send(mux); recorder.Code != http.StatusOK {
				t.Fatalf("request %d must pass: an empty limits object meters nothing, got %d and %q", i+1, recorder.Code, recorder.Body.String())
			}
		}
	})

	t.Run("the gates own numbers decide", func(t *testing.T) {
		mux := meteringMux(t, artifactWithLimits(t, `{"requestsPerMinute":1,"queueWaitMs":0}`), "", instantUpstream(t))
		if recorder := send(mux); recorder.Code != http.StatusOK {
			t.Fatalf("the first request is inside the gate's budget, got %d", recorder.Code)
		}
		refused := send(mux)
		if refused.Code != http.StatusTooManyRequests {
			t.Fatalf("the gate's own requestsPerMinute 1 must be the wall, got %d and %q", refused.Code, refused.Body.String())
		}
		if code, _ := openAIError(t, refused.Body.Bytes()); code != "rate_limit_exceeded" {
			t.Fatalf("the refusal must name the rate limit, got %q", code)
		}
	})

	t.Run("the startup report is unchanged", func(t *testing.T) {
		isolateState(t)
		var out bytes.Buffer
		_ = run([]string{"--gates", artifact(t, true), "--listen", "127.0.0.1:99999"}, &out)
		report := out.String()
		if lines := strings.Split(strings.TrimSpace(report), "\n"); len(lines) != 4 {
			t.Fatalf("no override means no extra startup line, got %d lines:\n%s", len(lines), report)
		}
		if strings.Contains(report, "override") {
			t.Fatalf("the startup report must not mention an override that was not supplied: %q", report)
		}
		for _, want := range []string{"nan-limit", "maxConcurrent 5", "requestsPerMinute 60/min", "slotTtl 300s"} {
			if !strings.Contains(report, want) {
				t.Fatalf("the startup report must still state %q, got %q", want, report)
			}
		}
	})
}

// TestValidOverrideMetersAtTheStatedConcurrency: the artifact renders an empty
// limits object, the override states one slot, and the limiter must actually
// refuse the second concurrent request instead of serving unmetered traffic.
func TestValidOverrideMetersAtTheStatedConcurrency(t *testing.T) {
	upstream := newBlockingUpstream(t)
	mux := meteringMux(t, artifactWithLimits(t, `{}`), limitsOverrideFile(t, `{"maxConcurrent":1,"queueWaitMs":0}`), upstream.server)

	held := make(chan *httptest.ResponseRecorder, 1)
	go func() { held <- send(mux) }()
	upstream.waitArrival(t)

	refused := sendWithin(t, mux)
	if refused.Code != http.StatusTooManyRequests {
		t.Fatalf("the second concurrent request must be refused under maxConcurrent 1, got %d and %q", refused.Code, refused.Body.String())
	}
	code, message := openAIError(t, refused.Body.Bytes())
	if code != "concurrency_limit" {
		t.Fatalf("the refusal must name the concurrency limit, got %q", code)
	}
	if !strings.Contains(message, "up to 1 requests may run at once") {
		t.Fatalf("the refusal must state the number in force, got %q", message)
	}

	upstream.unblock()
	if recorder := <-held; recorder.Code != http.StatusOK {
		t.Fatalf("the request holding the only slot must finish, got %d", recorder.Code)
	}
}

// TestValidOverrideMetersAtTheStatedRPM: the override states the per-minute
// budget the documented numbers give, and the bucket must refuse the third
// request while telling the caller when to retry.
func TestValidOverrideMetersAtTheStatedRPM(t *testing.T) {
	mux := meteringMux(t, artifactWithLimits(t, `{}`), limitsOverrideFile(t, `{"requestsPerMinute":2,"queueWaitMs":0}`), instantUpstream(t))

	for i := 0; i < 2; i++ {
		if recorder := send(mux); recorder.Code != http.StatusOK {
			t.Fatalf("request %d is inside requestsPerMinute 2, got %d and %q", i+1, recorder.Code, recorder.Body.String())
		}
	}
	refused := send(mux)
	if refused.Code != http.StatusTooManyRequests {
		t.Fatalf("the third request must be refused under requestsPerMinute 2, got %d and %q", refused.Code, refused.Body.String())
	}
	if code, _ := openAIError(t, refused.Body.Bytes()); code != "rate_limit_exceeded" {
		t.Fatalf("the refusal must name the rate limit, got %q", code)
	}
	if header := refused.Header().Get("Retry-After"); header == "" {
		t.Fatal("a rate refusal from a live bucket must say when a retry can succeed")
	}
}

// TestInvalidOverrideStopsStartup: a limit file that states nonsense must stop
// the process. Silently ignoring it would leave the relay unmetered while the
// operator believes a number is in force.
func TestInvalidOverrideStopsStartup(t *testing.T) {
	cases := []struct {
		name       string
		gateLimits string
		override   string
		want       string
	}{
		{
			"a zero limit",
			`{}`,
			`{"maxConcurrent":0}`,
			"limit maxConcurrent must be >= 1, got 0",
		},
		{
			"a misspelt limit",
			`{}`,
			`{"maxConcurrency":7}`,
			`unknown field "maxConcurrency"`,
		},
		{
			"a per-model cap above the gates whole",
			`{"maxConcurrent":2,"maxConcurrentPerModel":2}`,
			`{"maxConcurrentPerModel":5}`,
			"above maxConcurrent 2",
		},
		{
			"an array instead of a limits object",
			`{}`,
			`[]`,
			"must be a JSON object",
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			isolateState(t)
			path := limitsOverrideFile(t, tc.override)
			var out bytes.Buffer
			err := run([]string{"--gates", artifactWithLimits(t, tc.gateLimits), "--limits", path, "--listen", "127.0.0.1:99999"}, &out)
			if err == nil {
				t.Fatal("an unusable limit must stop the process, never leave the dimension unmetered")
			}
			if !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("the refusal must state the rule (%q), got %v", tc.want, err)
			}
			if !strings.Contains(err.Error(), path) {
				t.Fatalf("the refusal must name the override file %q, got %v", path, err)
			}
		})
	}

	t.Run("a missing file", func(t *testing.T) {
		isolateState(t)
		absent := filepath.Join(t.TempDir(), "absent.json")
		var out bytes.Buffer
		err := run([]string{"--gates", artifactWithLimits(t, `{}`), "--limits", absent, "--listen", "127.0.0.1:99999"}, &out)
		if err == nil || !strings.Contains(err.Error(), absent) {
			t.Fatalf("a limits file that is not there must be refused by name, got %v", err)
		}
	})
}

// TestOverrideKeepsTheGatesModelSpecificCap: an override states the RPM and
// says nothing about the per-model cap, so the gate's two-slot cap must still
// be the wall. Losing it would silently widen a limit the manifest stated.
func TestOverrideKeepsTheGatesModelSpecificCap(t *testing.T) {
	upstream := newBlockingUpstream(t)
	mux := meteringMux(t,
		artifactWithLimits(t, `{"maxConcurrent":5,"maxConcurrentPerModel":2}`),
		limitsOverrideFile(t, `{"requestsPerMinute":60,"queueWaitMs":0}`),
		upstream.server)

	held := make(chan *httptest.ResponseRecorder, 2)
	for i := 0; i < 2; i++ {
		go func() { held <- send(mux) }()
		upstream.waitArrival(t)
	}

	refused := sendWithin(t, mux)
	if refused.Code != http.StatusTooManyRequests {
		t.Fatalf("the gate's two-slot cap must still refuse the third request, got %d and %q", refused.Code, refused.Body.String())
	}
	code, message := openAIError(t, refused.Body.Bytes())
	if code != "concurrency_limit" {
		t.Fatalf("the refusal must name the concurrency limit, got %q", code)
	}
	if !strings.Contains(message, "up to 2 concurrent requests for model glm5.3") {
		t.Fatalf("the refusal must name the cap in force, got %q", message)
	}

	upstream.unblock()
	for i := 0; i < 2; i++ {
		if recorder := <-held; recorder.Code != http.StatusOK {
			t.Fatalf("admitted request %d must finish, got %d", i+1, recorder.Code)
		}
	}
}

// TestOverrideCanExplicitlyReplaceThePerModelCap: an override that states a new
// maxConcurrentPerModel is a deliberate replacement, so the cap in force becomes
// the override's — the refusal names the override's cap, which is what proves
// the gate's cap was replaced (the gate's cap of 2 would have admitted the
// second request). queueWaitMs 0 keeps the refusal at once — the bounded wait is
// covered by the slot-queue tests, not here.
func TestOverrideCanExplicitlyReplaceThePerModelCap(t *testing.T) {
	upstream := newBlockingUpstream(t)
	mux := meteringMux(t,
		artifactWithLimits(t, `{"maxConcurrent":5,"maxConcurrentPerModel":2}`),
		limitsOverrideFile(t, `{"maxConcurrentPerModel":1,"queueWaitMs":0}`),
		upstream.server)

	// The override's cap of 1: the first request is admitted and held by the
	// upstream.
	held := make(chan *httptest.ResponseRecorder, 1)
	go func() { held <- send(mux) }()
	upstream.waitArrival(t)

	// The second finds the override's cap spent and is refused with the cap's
	// message — never the gate's cap of 2, which the replacement removed.
	refused := sendWithin(t, mux)
	if refused.Code != http.StatusTooManyRequests {
		t.Fatalf("the second request must be refused by the override's cap, got %d and %q", refused.Code, refused.Body.String())
	}
	code, message := openAIError(t, refused.Body.Bytes())
	if code != "concurrency_limit" {
		t.Fatalf("the refusal must name the concurrency limit, got %q", code)
	}
	if !strings.Contains(message, "up to 1 concurrent requests for model glm5.3") {
		t.Fatalf("the refusal must name the override's cap, got %q", message)
	}

	upstream.unblock()
	if recorder := <-held; recorder.Code != http.StatusOK {
		t.Fatalf("the admitted request must finish, got %d and %q", recorder.Code, recorder.Body.String())
	}
}

// ── The loop guard (T3, S2/S3/S4/S6) ───────────────────────────────────────
//
// The nan proxy wires the loop-guard action contract the omlx proxy already
// speaks: Observe changes nothing, Inject rides the additive
// X-Omlx-Loop-Guard: inject header (the body is never rewritten), Stop refuses
// with 409 and the reason and never reaches the upstream. Disabled (the
// default) means byte-identical behaviour: no header, no metrics, no
// evaluation.

// loopGuardMux builds the mux run() serves with the loop-guard state the
// production config loader resolves from the current environment, so the
// tests exercise the real config path and the real serveMux registration.
func loopGuardMux(t *testing.T, upstream *httptest.Server) *http.ServeMux {
	t.Helper()
	guard, err := loopGuardFromEnv()
	if err != nil {
		t.Fatalf("resolve the loop-guard configuration: %v", err)
	}
	return meteringMuxWith(t, artifact(t, true), "", upstream, guard)
}

// countingUpstream answers every request immediately and counts the attempts,
// so a test can prove a refusal never reached the upstream.
func countingUpstream(t *testing.T) (*httptest.Server, *atomic.Int64) {
	t.Helper()
	var calls atomic.Int64
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	t.Cleanup(server.Close)
	return server, &calls
}

// sendSignature serves one chat request carrying the client-declared tool
// signature, the header the loop guard hashes into its signal.
func sendSignature(mux *http.ServeMux, signature string) *httptest.ResponseRecorder {
	recorder := httptest.NewRecorder()
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(chatBody))
	request.Header.Set("X-Omlx-Tool-Signature", signature)
	mux.ServeHTTP(recorder, request)
	return recorder
}

// sendUnsigned serves one chat request carrying no tool-signature header at
// all — the traffic the declared-signature policy must leave unknown.
func sendUnsigned(mux *http.ServeMux) *httptest.ResponseRecorder {
	recorder := httptest.NewRecorder()
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(chatBody))
	mux.ServeHTTP(recorder, request)
	return recorder
}

// TestLoopGuardDisabledIsByteIdentical pins the additive default: with no
// NAN_LOOP_GUARD_* set — and with the guard explicitly disabled — the relay
// answers exactly what a relay without the feature answers: the same status,
// the same body, no loop-guard header, and no loop-guard metric lines. The
// plain meteringMux is the control: it never touches the loop-guard code path
// at all.
func TestLoopGuardDisabledIsByteIdentical(t *testing.T) {
	upstream, calls := countingUpstream(t)

	plain := meteringMux(t, artifact(t, true), "", upstream)
	unset := loopGuardMux(t, upstream)
	t.Setenv("NAN_LOOP_GUARD_ENABLED", "0")
	off := loopGuardMux(t, upstream)

	const signature = "bash grep -rn https://"
	for i := 0; i < 3; i++ {
		control := sendSignature(plain, signature)
		without := sendSignature(unset, signature)
		disabled := sendSignature(off, signature)
		for name, recorder := range map[string]*httptest.ResponseRecorder{"unset": without, "disabled": disabled} {
			if recorder.Code != control.Code || recorder.Body.String() != control.Body.String() {
				t.Fatalf("%s: the answer must be byte-identical to the control, got %d %q vs %d %q", name, recorder.Code, recorder.Body.String(), control.Code, control.Body.String())
			}
			if header := recorder.Header().Get("X-Omlx-Loop-Guard"); header != "" {
				t.Fatalf("%s: a disabled guard must never set the loop-guard header, got %q", name, header)
			}
		}
	}
	if calls.Load() != 9 {
		t.Fatalf("every request of every mux must reach the upstream, got %d of 9", calls.Load())
	}

	for name, mux := range map[string]*http.ServeMux{"unset": unset, "disabled": off} {
		recorder := httptest.NewRecorder()
		mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/metrics", nil))
		if strings.Contains(recorder.Body.String(), "nan_proxy_loop_guard_") {
			t.Fatalf("%s: a disabled guard must expose no loop-guard metrics, got:\n%s", name, recorder.Body.String())
		}
	}
}

// TestLoopGuardEnabledInjectsOnRepeatedSignature pins the Inject action: the
// third consecutive identical tool signature rides the additive
// X-Omlx-Loop-Guard: inject header on the proxied answer, the body is never
// rewritten, and a changed signature breaks the run.
func TestLoopGuardEnabledInjectsOnRepeatedSignature(t *testing.T) {
	upstream, calls := countingUpstream(t)
	t.Setenv("NAN_LOOP_GUARD_ENABLED", "1")
	t.Setenv("NAN_LOOP_GUARD_REPEAT_SIGNATURE", "1")
	mux := loopGuardMux(t, upstream)

	const signature = "bash grep -rn https://"
	for i := 1; i <= 2; i++ {
		recorder := sendSignature(mux, signature)
		if recorder.Code != http.StatusOK {
			t.Fatalf("request %d must be proxied, got %d %q", i, recorder.Code, recorder.Body.String())
		}
		if header := recorder.Header().Get("X-Omlx-Loop-Guard"); header != "" {
			t.Fatalf("request %d is below the repeat threshold 3, must carry no loop-guard header, got %q", i, header)
		}
	}

	recorder := sendSignature(mux, signature)
	if recorder.Code != http.StatusOK {
		t.Fatalf("the third identical request must still be proxied, got %d %q", recorder.Code, recorder.Body.String())
	}
	if header := recorder.Header().Get("X-Omlx-Loop-Guard"); header != "inject" {
		t.Fatalf("the third identical request must carry X-Omlx-Loop-Guard: inject, got %q", header)
	}
	if recorder.Body.String() != `{"ok":true}` {
		t.Fatalf("the inject marker must never rewrite the body, got %q", recorder.Body.String())
	}
	if calls.Load() != 3 {
		t.Fatalf("all three requests must reach the upstream, got %d", calls.Load())
	}

	recorder = sendSignature(mux, "bash grep -rn something-else")
	if header := recorder.Header().Get("X-Omlx-Loop-Guard"); header != "" {
		t.Fatalf("a changed signature must break the consecutive run, got header %q", header)
	}
}

// TestLoopGuardStopRefusesWithoutUpstream pins the Stop action: once the stop
// threshold is reached the relay answers 409 with the reason and the
// X-Omlx-Loop-Guard: stop header, and the upstream is never called for the
// refused request.
func TestLoopGuardStopRefusesWithoutUpstream(t *testing.T) {
	upstream, calls := countingUpstream(t)
	t.Setenv("NAN_LOOP_GUARD_ENABLED", "1")
	t.Setenv("NAN_LOOP_GUARD_REPEAT_SIGNATURE", "1")
	t.Setenv("NAN_LOOP_GUARD_REPEAT_SIGNATURE_THRESHOLD", "2")
	t.Setenv("NAN_LOOP_GUARD_REPEAT_SIGNATURE_STOP_AFTER", "3")
	mux := loopGuardMux(t, upstream)

	const signature = "bash grep -rn https://"
	first := sendSignature(mux, signature)
	if first.Code != http.StatusOK || first.Header().Get("X-Omlx-Loop-Guard") != "" {
		t.Fatalf("the first request must pass unmarked, got %d %q header %q", first.Code, first.Body.String(), first.Header().Get("X-Omlx-Loop-Guard"))
	}
	second := sendSignature(mux, signature)
	if second.Code != http.StatusOK || second.Header().Get("X-Omlx-Loop-Guard") != "inject" {
		t.Fatalf("the second identical request must inject at threshold 2, got %d header %q", second.Code, second.Header().Get("X-Omlx-Loop-Guard"))
	}

	refused := sendSignature(mux, signature)
	if refused.Code != http.StatusConflict {
		t.Fatalf("the stop threshold must refuse with 409, got %d %q", refused.Code, refused.Body.String())
	}
	if header := refused.Header().Get("X-Omlx-Loop-Guard"); header != "stop" {
		t.Fatalf("the refusal must carry X-Omlx-Loop-Guard: stop, got %q", header)
	}
	_, message := openAIError(t, refused.Body.Bytes())
	if message != "3 identical tool signatures in a row (stop threshold 3)" {
		t.Fatalf("the refusal must state the reason, got %q", message)
	}
	if calls.Load() != 2 {
		t.Fatalf("a stop refusal must never reach the upstream, got %d upstream calls", calls.Load())
	}
}

// TestLoopGuardBurnRateInjectsOnTokenBurn pins the burn-rate detector: input
// tokens estimated from the request size (body-size/4, the documented
// heuristic) accumulate over the window without a new signature, and the
// threshold fires the inject marker.
func TestLoopGuardBurnRateInjectsOnTokenBurn(t *testing.T) {
	upstream, _ := countingUpstream(t)
	t.Setenv("NAN_LOOP_GUARD_ENABLED", "1")
	t.Setenv("NAN_LOOP_GUARD_BURN_RATE", "1")
	t.Setenv("NAN_LOOP_GUARD_BURN_RATE_MAX_TOKENS_IN", "1000")
	mux := loopGuardMux(t, upstream)

	// 2048 body bytes estimate 512 tokens: the first signal alone stays below
	// the 1000-token threshold, the second crosses it.
	body := strings.Repeat("x", 2048)
	sendBurn := func() *httptest.ResponseRecorder {
		recorder := httptest.NewRecorder()
		request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(body))
		request.Header.Set("X-Omlx-Tool-Signature", "bash grep -rn https://")
		mux.ServeHTTP(recorder, request)
		return recorder
	}

	if first := sendBurn(); first.Header().Get("X-Omlx-Loop-Guard") != "" {
		t.Fatalf("512 estimated tokens are below the 1000 threshold, must not fire, got header %q", first.Header().Get("X-Omlx-Loop-Guard"))
	}
	second := sendBurn()
	if second.Header().Get("X-Omlx-Loop-Guard") != "inject" {
		t.Fatalf("1024 accumulated tokens must fire the inject marker, got header %q", second.Header().Get("X-Omlx-Loop-Guard"))
	}
}

// TestLoopGuardNoProgressInjectsOnStalledSpan pins the no-progress detector:
// the turn span grows past its limit while the signature stays unchanged, and
// the span limit fires the inject marker.
func TestLoopGuardNoProgressInjectsOnStalledSpan(t *testing.T) {
	upstream, _ := countingUpstream(t)
	t.Setenv("NAN_LOOP_GUARD_ENABLED", "1")
	t.Setenv("NAN_LOOP_GUARD_NO_PROGRESS", "1")
	t.Setenv("NAN_LOOP_GUARD_NO_PROGRESS_MAX_TURN_SPAN", "2")
	mux := loopGuardMux(t, upstream)

	const signature = "bash grep -rn https://"
	for i := 1; i <= 2; i++ {
		recorder := sendSignature(mux, signature)
		if header := recorder.Header().Get("X-Omlx-Loop-Guard"); header != "" {
			t.Fatalf("request %d is inside the turn span 2, must not fire, got header %q", i, header)
		}
	}
	recorder := sendSignature(mux, signature)
	if header := recorder.Header().Get("X-Omlx-Loop-Guard"); header != "inject" {
		t.Fatalf("the turn span 2 must fire the inject marker, got header %q", header)
	}
}

// TestLoopGuardRequireToolSignatureTreatsUnsignedTrafficAsUnknown pins the
// opt-in declared-signature policy (ODD local-inference-decisions T3b, S3):
// with NAN_LOOP_GUARD_REQUIRE_TOOL_SIGNATURE set, an unsigned request stays
// unknown — the request line never stands in as its signature — so ordinary
// unsigned traffic cannot false-repeat into inject/stop, while declared
// signatures keep the full contract. The reproduction the policy exists for:
// repeat threshold 3, stop_after 6, six identical unsigned POSTs to one path.
func TestLoopGuardRequireToolSignatureTreatsUnsignedTrafficAsUnknown(t *testing.T) {
	upstream, calls := countingUpstream(t)
	t.Setenv("NAN_LOOP_GUARD_ENABLED", "1")
	t.Setenv("NAN_LOOP_GUARD_REPEAT_SIGNATURE", "1")
	t.Setenv("NAN_LOOP_GUARD_REPEAT_SIGNATURE_THRESHOLD", "3")
	t.Setenv("NAN_LOOP_GUARD_REPEAT_SIGNATURE_STOP_AFTER", "6")
	t.Setenv("NAN_LOOP_GUARD_REQUIRE_TOOL_SIGNATURE", "1")
	mux := loopGuardMux(t, upstream)

	// Six identical unsigned requests on the same path: every one is unknown,
	// so nothing ever fires and every one reaches the upstream.
	for i := 1; i <= 6; i++ {
		recorder := sendUnsigned(mux)
		if recorder.Code != http.StatusOK {
			t.Fatalf("unsigned request %d must be proxied, got %d %q", i, recorder.Code, recorder.Body.String())
		}
		if header := recorder.Header().Get("X-Omlx-Loop-Guard"); header != "" {
			t.Fatalf("unsigned request %d must never carry a loop-guard header under the declared-signature policy, got %q", i, header)
		}
	}
	if calls.Load() != 6 {
		t.Fatalf("all six unsigned requests must reach the upstream, got %d", calls.Load())
	}

	// Declared signatures keep the full contract: inject from the third
	// identical one, stop at the sixth.
	const signature = "bash grep -rn https://"
	for i := 1; i <= 6; i++ {
		recorder := sendSignature(mux, signature)
		got := recorder.Header().Get("X-Omlx-Loop-Guard")
		switch {
		case i >= 6:
			if recorder.Code != http.StatusConflict || got != "stop" {
				t.Fatalf("the sixth identical declared signature must stop with 409, got %d header %q", recorder.Code, got)
			}
			_, message := openAIError(t, recorder.Body.Bytes())
			if message != "6 identical tool signatures in a row (stop threshold 6)" {
				t.Fatalf("the refusal must state the reason, got %q", message)
			}
		case i >= 3:
			if recorder.Code != http.StatusOK || got != "inject" {
				t.Fatalf("the %dth identical declared signature must inject, got %d header %q", i, recorder.Code, got)
			}
		default:
			if got != "" {
				t.Fatalf("declared request %d is below the threshold, must carry no loop-guard header, got %q", i, got)
			}
		}
	}
	// The stop refusal never reached the upstream: six unsigned + five signed.
	if calls.Load() != 11 {
		t.Fatalf("the stop must refuse before the upstream, got %d upstream calls", calls.Load())
	}
}

// TestLoopGuardUnsignedRequestLineFallbackIsTheDefault pins the legacy
// behavior the opt-in policy must not change: with the knob unset, an
// unsigned request still signs with the request line (METHOD path), so three
// identical unsigned requests on one path inject at threshold 3.
func TestLoopGuardUnsignedRequestLineFallbackIsTheDefault(t *testing.T) {
	upstream, _ := countingUpstream(t)
	t.Setenv("NAN_LOOP_GUARD_ENABLED", "1")
	t.Setenv("NAN_LOOP_GUARD_REPEAT_SIGNATURE", "1")
	t.Setenv("NAN_LOOP_GUARD_REPEAT_SIGNATURE_THRESHOLD", "3")
	mux := loopGuardMux(t, upstream)

	for i := 1; i <= 2; i++ {
		recorder := sendUnsigned(mux)
		if recorder.Code != http.StatusOK || recorder.Header().Get("X-Omlx-Loop-Guard") != "" {
			t.Fatalf("unsigned request %d must pass unmarked, got %d header %q", i, recorder.Code, recorder.Header().Get("X-Omlx-Loop-Guard"))
		}
	}
	recorder := sendUnsigned(mux)
	if recorder.Code != http.StatusOK || recorder.Header().Get("X-Omlx-Loop-Guard") != "inject" {
		t.Fatalf("the third identical unsigned request must inject on the request-line fallback, got %d header %q", recorder.Code, recorder.Header().Get("X-Omlx-Loop-Guard"))
	}
}

// TestLoopGuardRefusesSetButInvalidConfig pins the config discipline: every
// NAN_LOOP_GUARD_* value that is set but invalid stops the process with an
// error naming the variable — never a silent fallback (audit #8 discipline).
func TestLoopGuardRefusesSetButInvalidConfig(t *testing.T) {
	cases := []struct {
		name string
		env  map[string]string
		want string
	}{
		{"enabled typo", map[string]string{"NAN_LOOP_GUARD_ENABLED": "maybe"}, "NAN_LOOP_GUARD_ENABLED"},
		{"selector typo", map[string]string{"NAN_LOOP_GUARD_REPEAT_SIGNATURE": "yes-please"}, "NAN_LOOP_GUARD_REPEAT_SIGNATURE"},
		{"repeat threshold below 2", map[string]string{"NAN_LOOP_GUARD_REPEAT_SIGNATURE": "1", "NAN_LOOP_GUARD_REPEAT_SIGNATURE_THRESHOLD": "1"}, "NAN_LOOP_GUARD_REPEAT_SIGNATURE_THRESHOLD"},
		{"repeat threshold unreadable", map[string]string{"NAN_LOOP_GUARD_REPEAT_SIGNATURE": "1", "NAN_LOOP_GUARD_REPEAT_SIGNATURE_THRESHOLD": "abc"}, "NAN_LOOP_GUARD_REPEAT_SIGNATURE_THRESHOLD"},
		{"repeat stop below threshold", map[string]string{"NAN_LOOP_GUARD_REPEAT_SIGNATURE": "1", "NAN_LOOP_GUARD_REPEAT_SIGNATURE_STOP_AFTER": "2"}, "NAN_LOOP_GUARD_REPEAT_SIGNATURE_STOP_AFTER"},
		{"burn window zero", map[string]string{"NAN_LOOP_GUARD_BURN_RATE": "1", "NAN_LOOP_GUARD_BURN_RATE_WINDOW_SECS": "0"}, "NAN_LOOP_GUARD_BURN_RATE_WINDOW_SECS"},
		{"burn token threshold zero", map[string]string{"NAN_LOOP_GUARD_BURN_RATE": "1", "NAN_LOOP_GUARD_BURN_RATE_MAX_TOKENS_IN": "0"}, "NAN_LOOP_GUARD_BURN_RATE_MAX_TOKENS_IN"},
		{"burn stop below threshold", map[string]string{"NAN_LOOP_GUARD_BURN_RATE": "1", "NAN_LOOP_GUARD_BURN_RATE_STOP_AFTER": "999"}, "NAN_LOOP_GUARD_BURN_RATE_STOP_AFTER"},
		{"no-progress span zero", map[string]string{"NAN_LOOP_GUARD_NO_PROGRESS": "1", "NAN_LOOP_GUARD_NO_PROGRESS_MAX_TURN_SPAN": "0"}, "NAN_LOOP_GUARD_NO_PROGRESS_MAX_TURN_SPAN"},
		{"no-progress stop below span", map[string]string{"NAN_LOOP_GUARD_NO_PROGRESS": "1", "NAN_LOOP_GUARD_NO_PROGRESS_STOP_AFTER": "99"}, "NAN_LOOP_GUARD_NO_PROGRESS_STOP_AFTER"},
		{"parameter without selector", map[string]string{"NAN_LOOP_GUARD_REPEAT_SIGNATURE_THRESHOLD": "5"}, "NAN_LOOP_GUARD_REPEAT_SIGNATURE"},
		{"require signature typo", map[string]string{"NAN_LOOP_GUARD_REQUIRE_TOOL_SIGNATURE": "maybe"}, "NAN_LOOP_GUARD_REQUIRE_TOOL_SIGNATURE"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			isolateState(t)
			for name, value := range tc.env {
				t.Setenv(name, value)
			}
			var out bytes.Buffer
			err := run([]string{"--gates", artifact(t, true), "--listen", "127.0.0.1:99999"}, &out)
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("%v must be refused by naming %s, got %v", tc.env, tc.want, err)
			}
		})
	}
}

// loopGuardFixture is the shared loop-guard contract fixture
// (contracts/loop-guard.json, ODD ontology-hardening T3/S4): the single source
// of truth the Go mirror tripwire and the Rust crate tests both read. Every
// value is the contract as the tree carries it today.
type loopGuardFixture struct {
	RepeatSignatureThreshold int      `json:"repeat_signature_threshold"`
	BurnRateWindowSecs       int      `json:"burn_rate_window_secs"`
	BurnRateMaxTokensIn      int      `json:"burn_rate_max_tokens_in"`
	NoProgressMaxTurnSpan    int      `json:"no_progress_max_turn_span"`
	NoProgressMaxToolSpan    int      `json:"no_progress_max_tool_span"`
	CycleMinRepetitions      int      `json:"cycle_min_repetitions"`
	CycleMaxPeriod           int      `json:"cycle_max_period"`
	ToolSignatureHeader      string   `json:"tool_signature_header"`
	LoopGuardHeader          string   `json:"loop_guard_header"`
	Actions                  []string `json:"actions"`
	BreakPrompt              string   `json:"break_prompt"`
}

// loadLoopGuardFixture reads the shared fixture. The test's cwd is the package
// directory providers/nan/cmd/nan-proxy, so the fixture is four levels up.
func loadLoopGuardFixture(t *testing.T) loopGuardFixture {
	t.Helper()
	path := filepath.Join("..", "..", "..", "..", "contracts", "loop-guard.json")
	body, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read the shared loop-guard fixture %s: %v", path, err)
	}
	var fixture loopGuardFixture
	if err := json.Unmarshal(body, &fixture); err != nil {
		t.Fatalf("parse the shared loop-guard fixture %s: %v", path, err)
	}
	return fixture
}

// TestLoopGuardDefaultsMatchOmlx pins the resolved defaults against the shared
// fixture (contracts/loop-guard.json): provider "nan", the Spanish break
// prompt, the four detectors at the fixture's defaults, in the fixed
// evaluation order — cycle last, after no-progress — with no stop threshold
// — plus the wire contract's header names and action spellings. The
// expectations come from the one fixture the Rust crate tests read too, so the
// hand-written Go mirror is checked against a single source of truth instead
// of hard-coded copies.
func TestLoopGuardDefaultsMatchOmlx(t *testing.T) {
	fixture := loadLoopGuardFixture(t)
	isolateState(t)
	t.Setenv("NAN_LOOP_GUARD_ENABLED", "1")
	t.Setenv("NAN_LOOP_GUARD_REPEAT_SIGNATURE", "1")
	t.Setenv("NAN_LOOP_GUARD_BURN_RATE", "1")
	t.Setenv("NAN_LOOP_GUARD_NO_PROGRESS", "1")
	t.Setenv("NAN_LOOP_GUARD_CYCLE", "1")
	guard, err := loopGuardFromEnv()
	if err != nil {
		t.Fatalf("the defaults must resolve: %v", err)
	}
	if guard == nil {
		t.Fatal("an enabled guard must build")
	}
	if guard.provider != "nan" {
		t.Fatalf("the provider key must default to nan, got %q", guard.provider)
	}
	if guard.requireToolSignature {
		t.Fatal("require_tool_signature must default to false: the request line keeps standing in for an unsigned request")
	}
	if guard.injectPrompt != fixture.BreakPrompt {
		t.Fatalf("the break prompt must default to the shared fixture text %q, got %q", fixture.BreakPrompt, guard.injectPrompt)
	}
	if len(guard.detectors) != 4 {
		t.Fatalf("four selected detectors must compose, got %d", len(guard.detectors))
	}
	repeat, ok := guard.detectors[0].(repeatSignatureDetector)
	if !ok || repeat.threshold != uint64(fixture.RepeatSignatureThreshold) || repeat.stopAfter != nil {
		t.Fatalf("repeat-signature must default to threshold %d with no stop, got %+v", fixture.RepeatSignatureThreshold, guard.detectors[0])
	}
	burn, ok := guard.detectors[1].(burnRateDetector)
	if !ok || burn.window != time.Duration(fixture.BurnRateWindowSecs)*time.Second || burn.maxTokensIn != uint64(fixture.BurnRateMaxTokensIn) || burn.stopAfter != nil {
		t.Fatalf("burn-rate must default to a %ds window over %d tokens with no stop, got %+v", fixture.BurnRateWindowSecs, fixture.BurnRateMaxTokensIn, guard.detectors[1])
	}
	noProgress, ok := guard.detectors[2].(noProgressDetector)
	if !ok || noProgress.maxTurnSpan != uint64(fixture.NoProgressMaxTurnSpan) || noProgress.maxToolSpan != uint64(fixture.NoProgressMaxToolSpan) || noProgress.stopAfter != nil {
		t.Fatalf("no-progress must default to spans %d/%d with no stop, got %+v", fixture.NoProgressMaxTurnSpan, fixture.NoProgressMaxToolSpan, guard.detectors[2])
	}
	// The cycle detector (ODD loop-guard-adapter T3) composes last, after
	// no-progress, at the fixture's defaults — min_repetitions 2, max_period
	// 4, no stop.
	cycle, ok := guard.detectors[3].(cycleDetector)
	if !ok || cycle.minRepetitions != uint64(fixture.CycleMinRepetitions) || cycle.maxPeriod != uint64(fixture.CycleMaxPeriod) || cycle.stopAfter != nil {
		t.Fatalf("cycle must default to min_repetitions %d / max_period %d with no stop, evaluated after no-progress, got %+v", fixture.CycleMinRepetitions, fixture.CycleMaxPeriod, guard.detectors[3])
	}
	// The wire contract: the mirror's header constants and action spellings
	// must equal the fixture's.
	if loopGuardHeader != fixture.LoopGuardHeader {
		t.Fatalf("the response header must be the fixture's %q, got %q", fixture.LoopGuardHeader, loopGuardHeader)
	}
	if loopGuardSignatureHeader != fixture.ToolSignatureHeader {
		t.Fatalf("the signature header must be the fixture's %q, got %q", fixture.ToolSignatureHeader, loopGuardSignatureHeader)
	}
	if !slices.Equal(fixture.Actions, []string{loopActionObserve, loopActionInject, loopActionStop}) {
		t.Fatalf("the action values must be the mirror's spellings %v, got %v", []string{loopActionObserve, loopActionInject, loopActionStop}, fixture.Actions)
	}
}

// TestLoopGuardEnabledWithoutDetectorsIsPureTelemetry pins the observe-only
// policy: an enabled guard with no detector block evaluates signals and counts
// them, but nothing fires — the additive default omlx carries too.
func TestLoopGuardEnabledWithoutDetectorsIsPureTelemetry(t *testing.T) {
	upstream, _ := countingUpstream(t)
	t.Setenv("NAN_LOOP_GUARD_ENABLED", "1")
	mux := loopGuardMux(t, upstream)

	const signature = "bash grep -rn https://"
	for i := 0; i < 5; i++ {
		recorder := sendSignature(mux, signature)
		if recorder.Code != http.StatusOK || recorder.Header().Get("X-Omlx-Loop-Guard") != "" {
			t.Fatalf("request %d must pass unmarked with no detector selected, got %d header %q", i+1, recorder.Code, recorder.Header().Get("X-Omlx-Loop-Guard"))
		}
	}

	recorder := httptest.NewRecorder()
	mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/metrics", nil))
	body := recorder.Body.String()
	if got := metricValue(t, body, "nan_proxy_loop_guard_evaluations_total"); got != "5" {
		t.Fatalf("five evaluations must be counted, got %q", got)
	}
	if got := metricValue(t, body, "nan_proxy_loop_guard_actions_total{action=\"observe\"}"); got != "5" {
		t.Fatalf("five observe verdicts must be counted, got %q", got)
	}
}

// TestLoopGuardMetricsPresentOnlyWhenEnabled pins the additive metric family:
// the nan_proxy_loop_guard_* lines appear only when the guard is enabled, and
// every existing metric name keeps its own line.
func TestLoopGuardMetricsPresentOnlyWhenEnabled(t *testing.T) {
	upstream, _ := countingUpstream(t)
	t.Setenv("NAN_LOOP_GUARD_ENABLED", "1")
	t.Setenv("NAN_LOOP_GUARD_REPEAT_SIGNATURE", "1")
	mux := loopGuardMux(t, upstream)

	for i := 0; i < 3; i++ {
		sendSignature(mux, "bash grep -rn https://")
	}

	recorder := httptest.NewRecorder()
	mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/metrics", nil))
	body := recorder.Body.String()
	// Three identical requests at the default threshold 3: two observe verdicts
	// and the third's inject.
	for _, want := range []string{
		"nan_proxy_loop_guard_enabled 1\n",
		"nan_proxy_loop_guard_evaluations_total 3\n",
		"nan_proxy_loop_guard_actions_total{action=\"observe\"} 2\n",
		"nan_proxy_loop_guard_actions_total{action=\"inject\"} 1\n",
		"nan_proxy_loop_guard_actions_total{action=\"stop\"} 0\n",
	} {
		if !strings.Contains(body, want) {
			t.Fatalf("/metrics must expose %q, got:\n%s", want, body)
		}
	}
	if !strings.Contains(body, "nan_proxy_requests_total") || !strings.Contains(body, "requests_total") {
		t.Fatalf("every existing metric name must keep its own line, got:\n%s", body)
	}
}

// TestLoopGuardStartupLineStatesThePolicy makes the enabled guard visible to
// the operator: the startup line names the provider and the detector count,
// the same fact omlx states when its guard enables.
func TestLoopGuardStartupLineStatesThePolicy(t *testing.T) {
	isolateState(t)
	t.Setenv("NAN_LOOP_GUARD_ENABLED", "1")
	t.Setenv("NAN_LOOP_GUARD_REPEAT_SIGNATURE", "1")
	var out bytes.Buffer
	_ = run([]string{"--gates", artifact(t, true), "--listen", "127.0.0.1:99999"}, &out)
	if !strings.Contains(out.String(), "loop guard enabled (provider nan, 1 detector(s))") {
		t.Fatalf("the startup line must state the enabled guard, got %q", out.String())
	}
}

// ---------------------------------------------------------------------------
// The cycle detector (ODD loop-guard-adapter T3, S2/S3/S4/S6): the additive Go
// mirror of the crate's CycleDetector over the NAN_LOOP_GUARD_CYCLE* family,
// evaluated after no-progress in the fixed order.
// ---------------------------------------------------------------------------

// TestLoopGuardCycleInjectsOnAlternatingSignatures pins the cycle detector's
// core case (S2): the A-B-A-B pattern — a 2-step block repeated twice at the
// tail — fires Inject on the 4th request. max_period is 2 here so the
// prerequisite (min_history = max_period * min_repetitions - 1 = 3) lets the
// detector evaluate at the 4th request, exactly like the crate's gated
// cycle(2, 2) test; with the default max_period 4 the same pattern only fires
// once the history can hold the worst-case pattern (pinned by
// TestLoopGuardCycleGatedEvaluationSkipsBeforeMinHistory).
func TestLoopGuardCycleInjectsOnAlternatingSignatures(t *testing.T) {
	upstream, calls := countingUpstream(t)
	t.Setenv("NAN_LOOP_GUARD_ENABLED", "1")
	t.Setenv("NAN_LOOP_GUARD_CYCLE", "1")
	t.Setenv("NAN_LOOP_GUARD_CYCLE_MAX_PERIOD", "2")
	mux := loopGuardMux(t, upstream)

	const (
		sigA = "tool read-file"
		sigB = "tool grep-pattern"
	)
	for i, signature := range []string{sigA, sigB, sigA} {
		recorder := sendSignature(mux, signature)
		if recorder.Code != http.StatusOK {
			t.Fatalf("request %d must be proxied, got %d %q", i+1, recorder.Code, recorder.Body.String())
		}
		if header := recorder.Header().Get("X-Omlx-Loop-Guard"); header != "" {
			t.Fatalf("request %d is below the cycle threshold, must carry no loop-guard header, got %q", i+1, header)
		}
	}
	recorder := sendSignature(mux, sigB)
	if recorder.Code != http.StatusOK {
		t.Fatalf("the 4th request must still be proxied, got %d %q", recorder.Code, recorder.Body.String())
	}
	if header := recorder.Header().Get("X-Omlx-Loop-Guard"); header != "inject" {
		t.Fatalf("the 4th request completes the A-B-A-B cycle and must carry X-Omlx-Loop-Guard: inject, got %q", header)
	}
	if recorder.Body.String() != `{"ok":true}` {
		t.Fatalf("the inject marker must never rewrite the body, got %q", recorder.Body.String())
	}
	if calls.Load() != 4 {
		t.Fatalf("all four requests must reach the upstream, got %d", calls.Load())
	}
}

// TestLoopGuardCycleStopRefusesAtStopAfter pins the Stop verdict (S2): with
// stop_after 3, the third repetition of the 2-step cycle refuses with 409,
// the reason in the OpenAI error shape and the X-Omlx-Loop-Guard: stop header,
// and the upstream is never called for the refused request. The second
// repetition (request 4) injects first — at min_repetitions, below stop_after
// — and request 5, which still sees the trailing block pair ([B, A] matching
// [B, A]), injects again at the same 2 repetitions; request 6 completes the
// third repetition and stops.
func TestLoopGuardCycleStopRefusesAtStopAfter(t *testing.T) {
	upstream, calls := countingUpstream(t)
	t.Setenv("NAN_LOOP_GUARD_ENABLED", "1")
	t.Setenv("NAN_LOOP_GUARD_CYCLE", "1")
	t.Setenv("NAN_LOOP_GUARD_CYCLE_MIN_REPETITIONS", "2")
	t.Setenv("NAN_LOOP_GUARD_CYCLE_MAX_PERIOD", "2")
	t.Setenv("NAN_LOOP_GUARD_CYCLE_STOP_AFTER", "3")
	mux := loopGuardMux(t, upstream)

	const (
		sigA = "tool read-file"
		sigB = "tool grep-pattern"
	)
	for i, signature := range []string{sigA, sigB, sigA} {
		recorder := sendSignature(mux, signature)
		if recorder.Code != http.StatusOK || recorder.Header().Get("X-Omlx-Loop-Guard") != "" {
			t.Fatalf("request %d must pass unmarked, got %d header %q", i+1, recorder.Code, recorder.Header().Get("X-Omlx-Loop-Guard"))
		}
	}
	fourth := sendSignature(mux, sigB)
	if fourth.Code != http.StatusOK || fourth.Header().Get("X-Omlx-Loop-Guard") != "inject" {
		t.Fatalf("the 4th request reaches min_repetitions 2 below stop_after 3, must inject, got %d header %q", fourth.Code, fourth.Header().Get("X-Omlx-Loop-Guard"))
	}
	fifth := sendSignature(mux, sigA)
	if fifth.Code != http.StatusOK || fifth.Header().Get("X-Omlx-Loop-Guard") != "inject" {
		t.Fatalf("the 5th request still sees the trailing 2-block pair — 2 repetitions, below stop_after 3, must inject, got %d header %q", fifth.Code, fifth.Header().Get("X-Omlx-Loop-Guard"))
	}
	refused := sendSignature(mux, sigB)
	if refused.Code != http.StatusConflict {
		t.Fatalf("the stop threshold must refuse with 409, got %d %q", refused.Code, refused.Body.String())
	}
	if header := refused.Header().Get("X-Omlx-Loop-Guard"); header != "stop" {
		t.Fatalf("the refusal must carry X-Omlx-Loop-Guard: stop, got %q", header)
	}
	_, message := openAIError(t, refused.Body.Bytes())
	if message != "3 repetitions of a 2-step tool-signature cycle (stop threshold 3)" {
		t.Fatalf("the refusal must state the reason, got %q", message)
	}
	if calls.Load() != 5 {
		t.Fatalf("a stop refusal must never reach the upstream, got %d upstream calls", calls.Load())
	}
}

// TestLoopGuardCycleInjectsOnPeriodThreeCycle pins the longer cycle (S2): the
// A-B-C-A-B-C pattern fires Inject on the 6th request once max_period 3 lets
// period 3 evaluate (min_history = 3 * 2 - 1 = 5).
func TestLoopGuardCycleInjectsOnPeriodThreeCycle(t *testing.T) {
	upstream, _ := countingUpstream(t)
	t.Setenv("NAN_LOOP_GUARD_ENABLED", "1")
	t.Setenv("NAN_LOOP_GUARD_CYCLE", "1")
	t.Setenv("NAN_LOOP_GUARD_CYCLE_MAX_PERIOD", "3")
	mux := loopGuardMux(t, upstream)

	const (
		sigA = "tool read-file"
		sigB = "tool grep-pattern"
		sigC = "tool write-file"
	)
	for i, signature := range []string{sigA, sigB, sigC, sigA, sigB} {
		recorder := sendSignature(mux, signature)
		if recorder.Code != http.StatusOK || recorder.Header().Get("X-Omlx-Loop-Guard") != "" {
			t.Fatalf("request %d is below the cycle threshold, must pass unmarked, got %d header %q", i+1, recorder.Code, recorder.Header().Get("X-Omlx-Loop-Guard"))
		}
	}
	recorder := sendSignature(mux, sigC)
	if recorder.Code != http.StatusOK || recorder.Header().Get("X-Omlx-Loop-Guard") != "inject" {
		t.Fatalf("the 6th request completes the A-B-C-A-B-C cycle and must inject, got %d header %q", recorder.Code, recorder.Header().Get("X-Omlx-Loop-Guard"))
	}
}

// TestLoopGuardCycleStaysObserveOnRepeatedSignature pins the boundary the
// crate draws (S2): an all-identical block never fires cycle — that is
// repeat-signature's job — so six identical requests stay Observe even with
// the cycle detector selected and evaluated (max_period 2, min_history 3).
func TestLoopGuardCycleStaysObserveOnRepeatedSignature(t *testing.T) {
	upstream, calls := countingUpstream(t)
	t.Setenv("NAN_LOOP_GUARD_ENABLED", "1")
	t.Setenv("NAN_LOOP_GUARD_CYCLE", "1")
	t.Setenv("NAN_LOOP_GUARD_CYCLE_MAX_PERIOD", "2")
	mux := loopGuardMux(t, upstream)

	const signature = "tool read-file"
	for i := 1; i <= 6; i++ {
		recorder := sendSignature(mux, signature)
		if recorder.Code != http.StatusOK {
			t.Fatalf("request %d must be proxied, got %d %q", i, recorder.Code, recorder.Body.String())
		}
		if header := recorder.Header().Get("X-Omlx-Loop-Guard"); header != "" {
			t.Fatalf("request %d: an all-identical block must never fire cycle, got header %q", i, header)
		}
	}
	if calls.Load() != 6 {
		t.Fatalf("all six requests must reach the upstream, got %d", calls.Load())
	}
}

// TestLoopGuardCycleUnknownSignatureBreaksTheWindow pins the unknown handling
// (S2): a nil signature inside the inspected trailing window disqualifies the
// period — unknown is never a confirmed repeat — and a nil deeper in the run
// breaks the consecutive blocks below min_repetitions. The declared-signature
// policy keeps the unsigned request unknown (nil) instead of signing with the
// request line.
func TestLoopGuardCycleUnknownSignatureBreaksTheWindow(t *testing.T) {
	upstream, calls := countingUpstream(t)
	t.Setenv("NAN_LOOP_GUARD_ENABLED", "1")
	t.Setenv("NAN_LOOP_GUARD_CYCLE", "1")
	t.Setenv("NAN_LOOP_GUARD_CYCLE_MAX_PERIOD", "2")
	t.Setenv("NAN_LOOP_GUARD_REQUIRE_TOOL_SIGNATURE", "1")
	mux := loopGuardMux(t, upstream)

	const (
		sigA = "tool read-file"
		sigB = "tool grep-pattern"
	)
	// A nil inside the inspected window: A-B-A-<unknown>-B stays Observe.
	for i, signature := range []string{sigA, sigB, sigA} {
		recorder := sendSignature(mux, signature)
		if recorder.Code != http.StatusOK || recorder.Header().Get("X-Omlx-Loop-Guard") != "" {
			t.Fatalf("request %d must pass unmarked, got %d header %q", i+1, recorder.Code, recorder.Header().Get("X-Omlx-Loop-Guard"))
		}
	}
	unknown := sendUnsigned(mux)
	if unknown.Code != http.StatusOK || unknown.Header().Get("X-Omlx-Loop-Guard") != "" {
		t.Fatalf("the unknown request must pass unmarked, got %d header %q", unknown.Code, unknown.Header().Get("X-Omlx-Loop-Guard"))
	}
	recorder := sendSignature(mux, sigB)
	if recorder.Code != http.StatusOK || recorder.Header().Get("X-Omlx-Loop-Guard") != "" {
		t.Fatalf("the nil inside the inspected window must break detection, got %d header %q", recorder.Code, recorder.Header().Get("X-Omlx-Loop-Guard"))
	}

	// A nil deeper in the run breaks the consecutive blocks: the crate's
	// second case over A-B-A-B-<unknown>-A. max_period 3 here puts the
	// prerequisite at 5 history entries: requests 1-5 stay below the gate, and
	// from request 6 the unknown at request 5 disqualifies the window and
	// breaks the walk, so the requests that follow stay Observe.
	t.Setenv("NAN_LOOP_GUARD_CYCLE_MAX_PERIOD", "3")
	mux2 := loopGuardMux(t, upstream)
	for i, signature := range []string{sigA, sigB, sigA, sigB} {
		recorder := sendSignature(mux2, signature)
		if recorder.Code != http.StatusOK || recorder.Header().Get("X-Omlx-Loop-Guard") != "" {
			t.Fatalf("request %d must pass unmarked, got %d header %q", i+1, recorder.Code, recorder.Header().Get("X-Omlx-Loop-Guard"))
		}
	}
	unknown2 := sendUnsigned(mux2)
	if unknown2.Code != http.StatusOK || unknown2.Header().Get("X-Omlx-Loop-Guard") != "" {
		t.Fatalf("the unknown request must pass unmarked, got %d header %q", unknown2.Code, unknown2.Header().Get("X-Omlx-Loop-Guard"))
	}
	for _, signature := range []string{sigA, sigB} {
		recorder := sendSignature(mux2, signature)
		if recorder.Code != http.StatusOK {
			t.Fatalf("the request after the unknown must be proxied, got %d", recorder.Code)
		}
		if header := recorder.Header().Get("X-Omlx-Loop-Guard"); header != "" {
			t.Fatalf("a nil breaking the consecutive blocks must stay observe, got header %q", header)
		}
	}
	if calls.Load() != 12 {
		t.Fatalf("every request must reach the upstream, got %d of 12", calls.Load())
	}
}

// TestLoopGuardCycleStaysObserveOnVariedProductiveSequence pins the
// false-positive boundary (S10): a productive sequence with similar-but-
// varying signatures (the crate's fixture pattern — values repeat at distance,
// but no trailing block repeats) yields no cycle detection, and every request
// reaches the upstream.
func TestLoopGuardCycleStaysObserveOnVariedProductiveSequence(t *testing.T) {
	upstream, calls := countingUpstream(t)
	t.Setenv("NAN_LOOP_GUARD_ENABLED", "1")
	t.Setenv("NAN_LOOP_GUARD_CYCLE", "1")
	mux := loopGuardMux(t, upstream)

	// The crate's varied-sequence pattern: the 1st and 5th signature, the 2nd
	// and 7th match, but no trailing block of any period repeats.
	signatures := []string{
		"task evaluate-hypothesis", "task reconsider-validity", "task examine-correctness",
		"task verify-evidence", "task evaluate-hypothesis", "task weigh-new-angle",
		"task reconsider-validity", "task trace-path", "task branch-explore", "task conclude",
	}
	for i, signature := range signatures {
		recorder := sendSignature(mux, signature)
		if recorder.Code != http.StatusOK {
			t.Fatalf("request %d must be proxied, got %d %q", i+1, recorder.Code, recorder.Body.String())
		}
		if header := recorder.Header().Get("X-Omlx-Loop-Guard"); header != "" {
			t.Fatalf("a varied productive sequence must yield no cycle detection, request %d got header %q", i+1, header)
		}
	}
	if calls.Load() != 10 {
		t.Fatalf("all ten requests must reach the upstream, got %d", calls.Load())
	}
}

// TestLoopGuardCycleGatedEvaluationSkipsBeforeMinHistory pins the prerequisite
// gating (S4): with the defaults (min_repetitions 2, max_period 4) the cycle
// detector's prerequisite is max_period * min_repetitions - 1 = 7 history
// entries, so the A-B-A-B pattern that would fire at the 4th request is gated
// out — the detector is not called — until the 8th request, where the same
// pattern (4 repetitions) fires. The existing detectors carry no prerequisite
// and evaluate exactly as before.
func TestLoopGuardCycleGatedEvaluationSkipsBeforeMinHistory(t *testing.T) {
	upstream, calls := countingUpstream(t)
	t.Setenv("NAN_LOOP_GUARD_ENABLED", "1")
	t.Setenv("NAN_LOOP_GUARD_CYCLE", "1")
	mux := loopGuardMux(t, upstream)

	const (
		sigA = "tool read-file"
		sigB = "tool grep-pattern"
	)
	sequence := []string{sigA, sigB, sigA, sigB, sigA, sigB, sigA, sigB}
	for i, signature := range sequence {
		recorder := sendSignature(mux, signature)
		if recorder.Code != http.StatusOK {
			t.Fatalf("request %d must be proxied, got %d %q", i+1, recorder.Code, recorder.Body.String())
		}
		header := recorder.Header().Get("X-Omlx-Loop-Guard")
		if i == 7 {
			if header != "inject" {
				t.Fatalf("the 8th request meets min_history 7 and must inject, got header %q", header)
			}
			continue
		}
		if header != "" {
			t.Fatalf("request %d is below min_history 7 (gated) or below the threshold, must carry no loop-guard header, got %q", i+1, header)
		}
	}
	if calls.Load() != 8 {
		t.Fatalf("all eight requests must reach the upstream, got %d", calls.Load())
	}
}

// TestLoopGuardCycleDetectionsMetric pins the additive per-detector counter
// (S6): nan_proxy_loop_guard_detections_total{detector=...} counts the
// non-Observe verdicts per detector over the fixed label set — every value
// present, 0 when its detector never fired — while the existing loop-guard
// series keep their own names and values.
func TestLoopGuardCycleDetectionsMetric(t *testing.T) {
	upstream, _ := countingUpstream(t)
	t.Setenv("NAN_LOOP_GUARD_ENABLED", "1")
	t.Setenv("NAN_LOOP_GUARD_CYCLE", "1")
	t.Setenv("NAN_LOOP_GUARD_CYCLE_MAX_PERIOD", "2")
	mux := loopGuardMux(t, upstream)

	const (
		sigA = "tool read-file"
		sigB = "tool grep-pattern"
	)
	for _, signature := range []string{sigA, sigB, sigA, sigB} {
		sendSignature(mux, signature)
	}

	recorder := httptest.NewRecorder()
	mux.ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/metrics", nil))
	body := recorder.Body.String()
	for _, want := range []struct{ name, value string }{
		{`nan_proxy_loop_guard_detections_total{detector="cycle"}`, "1"},
		{`nan_proxy_loop_guard_detections_total{detector="repeat-signature"}`, "0"},
		{`nan_proxy_loop_guard_detections_total{detector="burn-rate"}`, "0"},
		{`nan_proxy_loop_guard_detections_total{detector="no-progress"}`, "0"},
		// The existing series keep their own names and values.
		{"nan_proxy_loop_guard_enabled", "1"},
		{"nan_proxy_loop_guard_evaluations_total", "4"},
		{`nan_proxy_loop_guard_actions_total{action="observe"}`, "3"},
		{`nan_proxy_loop_guard_actions_total{action="inject"}`, "1"},
		{`nan_proxy_loop_guard_actions_total{action="stop"}`, "0"},
	} {
		if got := metricValue(t, body, want.name); got != want.value {
			t.Fatalf("%s must be %q, got %q", want.name, want.value, got)
		}
	}
}

// TestLoopGuardCycleEnvValidation pins the cycle env family's contract (S3):
// the selector resolves the detector at the crate's defaults, a cycle
// parameter set while NAN_LOOP_GUARD_CYCLE is not enabled is refused like the
// existing orphan-parameter refusal, and every set-but-invalid value stops the
// process naming the variable.
func TestLoopGuardCycleEnvValidation(t *testing.T) {
	t.Run("defaults", func(t *testing.T) {
		isolateState(t)
		t.Setenv("NAN_LOOP_GUARD_ENABLED", "1")
		t.Setenv("NAN_LOOP_GUARD_CYCLE", "1")
		guard, err := loopGuardFromEnv()
		if err != nil {
			t.Fatalf("the cycle defaults must resolve: %v", err)
		}
		if guard == nil || len(guard.detectors) != 1 {
			t.Fatalf("the cycle selector must compose exactly one detector, got %+v", guard)
		}
		if guard.detectors[0].name() != "cycle" {
			t.Fatalf("the selected detector must be cycle, got %q", guard.detectors[0].name())
		}
	})

	cases := []struct {
		name string
		env  map[string]string
		want string
	}{
		{"selector typo", map[string]string{"NAN_LOOP_GUARD_CYCLE": "maybe"}, "NAN_LOOP_GUARD_CYCLE="},
		{"min repetitions without selector", map[string]string{"NAN_LOOP_GUARD_CYCLE_MIN_REPETITIONS": "5"}, "does not select its detector"},
		{"max period without selector", map[string]string{"NAN_LOOP_GUARD_CYCLE_MAX_PERIOD": "5"}, "does not select its detector"},
		{"stop after without selector", map[string]string{"NAN_LOOP_GUARD_CYCLE_STOP_AFTER": "5"}, "does not select its detector"},
		{"min repetitions below 2", map[string]string{"NAN_LOOP_GUARD_CYCLE": "1", "NAN_LOOP_GUARD_CYCLE_MIN_REPETITIONS": "1"}, "NAN_LOOP_GUARD_CYCLE_MIN_REPETITIONS=1"},
		{"max period below 2", map[string]string{"NAN_LOOP_GUARD_CYCLE": "1", "NAN_LOOP_GUARD_CYCLE_MAX_PERIOD": "1"}, "NAN_LOOP_GUARD_CYCLE_MAX_PERIOD=1"},
		{"stop after below min repetitions", map[string]string{"NAN_LOOP_GUARD_CYCLE": "1", "NAN_LOOP_GUARD_CYCLE_MIN_REPETITIONS": "3", "NAN_LOOP_GUARD_CYCLE_STOP_AFTER": "2"}, "NAN_LOOP_GUARD_CYCLE_STOP_AFTER=2"},
		{"min repetitions unreadable", map[string]string{"NAN_LOOP_GUARD_CYCLE": "1", "NAN_LOOP_GUARD_CYCLE_MIN_REPETITIONS": "abc"}, `NAN_LOOP_GUARD_CYCLE_MIN_REPETITIONS="abc"`},
		{"max period unreadable", map[string]string{"NAN_LOOP_GUARD_CYCLE": "1", "NAN_LOOP_GUARD_CYCLE_MAX_PERIOD": "xyz"}, `NAN_LOOP_GUARD_CYCLE_MAX_PERIOD="xyz"`},
		{"stop after unreadable", map[string]string{"NAN_LOOP_GUARD_CYCLE": "1", "NAN_LOOP_GUARD_CYCLE_STOP_AFTER": "two"}, `NAN_LOOP_GUARD_CYCLE_STOP_AFTER="two"`},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			isolateState(t)
			for name, value := range tc.env {
				t.Setenv(name, value)
			}
			var out bytes.Buffer
			err := run([]string{"--gates", artifact(t, true), "--listen", "127.0.0.1:99999"}, &out)
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("%v must be refused by naming %s, got %v", tc.env, tc.want, err)
			}
		})
	}
}

// TestLoopGuardCycleBoundRefusals pins the T5 bounds (advisories R2-001/
// R4-1/R4-2, S3/S8): max_period above the crate's bound (32) is refused
// naming the variable and the bound; the cycle prerequisite
// max_period × min_repetitions − 1 must fit the 64-entry history bound
// (product at most 65), else refused naming both variables; the product at
// the bound (16 × 4 = 64, prerequisite 63), the prerequisite exactly at the
// bound (13 × 5 = 65, min_history 64) and the defaults (2 × 4) resolve; a
// huge min_repetitions is refused without overflowing the arithmetic (the
// refusal compares against the bound's quotient, never the product itself).
func TestLoopGuardCycleBoundRefusals(t *testing.T) {
	cases := []struct {
		name string
		env  map[string]string
		want []string
	}{
		{
			"max period above the bound",
			map[string]string{"NAN_LOOP_GUARD_CYCLE": "1", "NAN_LOOP_GUARD_CYCLE_MAX_PERIOD": "33"},
			[]string{"NAN_LOOP_GUARD_CYCLE_MAX_PERIOD=33", "32"},
		},
		{
			"product above the history bound",
			map[string]string{"NAN_LOOP_GUARD_CYCLE": "1", "NAN_LOOP_GUARD_CYCLE_MIN_REPETITIONS": "3", "NAN_LOOP_GUARD_CYCLE_MAX_PERIOD": "32"},
			[]string{"NAN_LOOP_GUARD_CYCLE_MIN_REPETITIONS=3", "NAN_LOOP_GUARD_CYCLE_MAX_PERIOD=32", "64"},
		},
		{
			"one product past the prerequisite bound",
			map[string]string{"NAN_LOOP_GUARD_CYCLE": "1", "NAN_LOOP_GUARD_CYCLE_MIN_REPETITIONS": "3", "NAN_LOOP_GUARD_CYCLE_MAX_PERIOD": "22"},
			[]string{"NAN_LOOP_GUARD_CYCLE_MIN_REPETITIONS=3", "NAN_LOOP_GUARD_CYCLE_MAX_PERIOD=22", "64"},
		},
		{
			"huge min repetitions",
			map[string]string{"NAN_LOOP_GUARD_CYCLE": "1", "NAN_LOOP_GUARD_CYCLE_MIN_REPETITIONS": "18446744073709551615"},
			[]string{"NAN_LOOP_GUARD_CYCLE_MIN_REPETITIONS=18446744073709551615", "64"},
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			isolateState(t)
			for name, value := range tc.env {
				t.Setenv(name, value)
			}
			var out bytes.Buffer
			err := run([]string{"--gates", artifact(t, true), "--listen", "127.0.0.1:99999"}, &out)
			if err == nil {
				t.Fatalf("%v must be refused, got no error", tc.env)
			}
			for _, want := range tc.want {
				if !strings.Contains(err.Error(), want) {
					t.Fatalf("%v must be refused naming %q, got %v", tc.env, want, err)
				}
			}
		})
	}

	// The bound's edges and the defaults resolve: the product at the bound
	// (16 × 4 = 64, prerequisite 63) fits the history, the prerequisite
	// exactly at the bound (13 × 5 = 65, min_history 64) fits in either
	// factor order, and the crate's defaults (2 × 4) keep composing the
	// cycle detector.
	accepted := []struct {
		name string
		env  map[string]string
	}{
		{
			"product exactly at the bound",
			map[string]string{"NAN_LOOP_GUARD_ENABLED": "1", "NAN_LOOP_GUARD_CYCLE": "1", "NAN_LOOP_GUARD_CYCLE_MIN_REPETITIONS": "4", "NAN_LOOP_GUARD_CYCLE_MAX_PERIOD": "16"},
		},
		{
			"prerequisite exactly at the bound",
			map[string]string{"NAN_LOOP_GUARD_ENABLED": "1", "NAN_LOOP_GUARD_CYCLE": "1", "NAN_LOOP_GUARD_CYCLE_MIN_REPETITIONS": "5", "NAN_LOOP_GUARD_CYCLE_MAX_PERIOD": "13"},
		},
		{
			"prerequisite exactly at the bound, factors swapped",
			map[string]string{"NAN_LOOP_GUARD_ENABLED": "1", "NAN_LOOP_GUARD_CYCLE": "1", "NAN_LOOP_GUARD_CYCLE_MIN_REPETITIONS": "13", "NAN_LOOP_GUARD_CYCLE_MAX_PERIOD": "5"},
		},
		{
			"defaults",
			map[string]string{"NAN_LOOP_GUARD_ENABLED": "1", "NAN_LOOP_GUARD_CYCLE": "1"},
		},
	}
	for _, tc := range accepted {
		t.Run("accepts "+tc.name, func(t *testing.T) {
			isolateState(t)
			for name, value := range tc.env {
				t.Setenv(name, value)
			}
			guard, err := loopGuardFromEnv()
			if err != nil {
				t.Fatalf("%v must resolve: %v", tc.env, err)
			}
			if guard == nil || len(guard.detectors) != 1 || guard.detectors[0].name() != "cycle" {
				t.Fatalf("%v must compose exactly one cycle detector, got %+v", tc.env, guard)
			}
		})
	}
}
