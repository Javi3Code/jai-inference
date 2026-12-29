package relay

import (
	"bytes"
	"crypto/tls"
	"crypto/x509"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/Javi3Code/nan-proxy/internal/budget"
	"github.com/Javi3Code/nan-proxy/internal/gates"
	"github.com/Javi3Code/nan-proxy/internal/telemetry"
)

func ptr(value int) *int { return &value }

// answeredStatus returns the status the record carries, failing the test when
// the record carries none: every record these tests pin answered a status, so
// an absent status must never read as a match.
func answeredStatus(t *testing.T, record telemetry.Record) int {
	t.Helper()
	if record.Status == nil {
		t.Fatalf("the record carries no status, want an answered one: %+v", record)
	}
	return *record.Status
}

// testGuard builds a budget guard inside the test's own temp dir with limits
// wide enough that a test about something else never meets them.
//
// It is never the real state file: a test that debited the operator's month
// would be a bug with a month-long half-life.
func testGuard(t *testing.T) *budget.Guard {
	t.Helper()
	guard, _ := guarding(t, budget.Limits{ImagesPerMonth: 1000, CreditsPerDay: 1000})
	return guard
}

// guarding builds a guard with the limits a test needs and returns its state
// file, which is where the counters can be observed.
func guarding(t *testing.T, limits budget.Limits) (*budget.Guard, string) {
	t.Helper()
	path := filepath.Join(t.TempDir(), "budget.json")
	guard, err := budget.Open(path, limits)
	if err != nil {
		t.Fatalf("open the budget guard: %v", err)
	}
	return guard, path
}

// budgetState reads the budget counters the guard persisted.
func budgetState(t *testing.T, path string) budget.State {
	t.Helper()
	var state budget.State
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("budget state is unreadable: %v", err)
	}
	if err := json.Unmarshal(raw, &state); err != nil {
		t.Fatalf("budget state is not JSON: %v", err)
	}
	return state
}

// enforcing builds a gate with the limits a test needs.
func enforcing(limits gates.Limits) gates.Gate {
	gate := gates.Gate{ID: "nan-limit", Kind: "rate-limit", Upstream: "nan", UpstreamBaseURL: "https://api.nan.builders/v1", Limits: limits}
	gate.Proxy.ID = "nan-proxy"
	gate.Proxy.BaseURL = "http://127.0.0.1:8083/v1"
	gate.Provider.ID = "nan"
	gate.Provider.BaseURL = "https://api.nan.builders/v1"
	return gate
}

func mustServer(t *testing.T, upstream *httptest.Server, gate gates.Gate) *Server {
	t.Helper()
	target, err := url.Parse(upstream.URL)
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	server, err := New(Config{Gate: gate, Upstream: target, Transport: upstream.Client().Transport, Budget: testGuard(t)})
	if err != nil {
		t.Fatalf("relay refused a valid configuration: %v", err)
	}
	return server
}

func TestPassThroughKeepsBodyHeadersAndStatus(t *testing.T) {
	var seenBody []byte
	var seenHeaders http.Header
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		seenBody, _ = io.ReadAll(r.Body)
		seenHeaders = r.Header.Clone()
		w.Header().Set("X-Provider", "nan")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	defer upstream.Close()

	server := mustServer(t, upstream, enforcing(gates.Limits{}))
	body := []byte(`{"model":"glm5.3","messages":[{"role":"user","content":"hola"}]}`)
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", bytes.NewReader(body))
	request.Header.Set("Authorization", "Bearer TEST-KEY")
	request.Header.Set("Content-Type", "application/json")
	recorder := httptest.NewRecorder()

	server.ServeHTTP(recorder, request)

	if recorder.Code != http.StatusOK {
		t.Fatalf("status must pass through, got %d", recorder.Code)
	}
	if !bytes.Equal(seenBody, body) {
		t.Fatalf("the body must reach the upstream byte for byte:\n got %s\nwant %s", seenBody, body)
	}
	if got := seenHeaders.Get("Authorization"); got != "Bearer TEST-KEY" {
		t.Fatalf("the caller's own credential must travel, got %q", got)
	}
	if got := seenHeaders.Get("X-Proxy"); got != "" {
		t.Fatalf("the relay must add nothing identifying itself, found %q", got)
	}
	if recorder.Header().Get("X-Provider") != "nan" {
		t.Fatal("provider response headers must come back to the caller")
	}
	if recorder.Body.String() != `{"ok":true}` {
		t.Fatalf("response body must pass through, got %q", recorder.Body.String())
	}
}

func TestUpstreamReceivesTheCallersPathWithoutADoubledPrefix(t *testing.T) {
	// The provider's base URL already ends in /v1, and the relay re-serves the
	// same surface: the request must arrive once, not twice.
	var seen []string
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		seen = append(seen, r.URL.Path)
		_, _ = w.Write([]byte(`{}`))
	}))
	defer upstream.Close()

	gate := enforcing(gates.Limits{})
	base, _ := url.Parse(upstream.URL + "/v1")
	server, err := New(Config{Gate: gate, Upstream: base, Transport: upstream.Client().Transport, Budget: testGuard(t)})
	if err != nil {
		t.Fatalf("build relay: %v", err)
	}

	for _, path := range Paths {
		server.ServeHTTP(httptest.NewRecorder(), httptest.NewRequest(http.MethodPost, path, strings.NewReader("{}")))
	}
	// The allowlist is explicit and ordered: adding a proxied route is a
	// decision, and this literal is where the decision is recorded.
	// GET /v1/models/{id} is deliberately absent: the API does not serve it.
	// /v2/rerank is served as the alias of /v1/rerank and reaches the upstream
	// as the base-relative /v1/rerank, never as /v1/v2/rerank. /v1/decisions
	// is the decisions surface (ODD local-inference-decisions T2, S4),
	// forwarded exactly as the caller sent it.
	want := []string{"/v1/models", "/v1/chat/completions", "/v1/embeddings", "/v1/responses", "/v1/usage", "/v1/rerank", "/v1/rerank", "/v1/decisions", "/v1/images/generations", "/v1/images/edits"}
	if len(seen) != len(want) {
		t.Fatalf("the relay serves %d routes, want %d: %v", len(seen), len(want), seen)
	}
	for i, path := range want {
		if i >= len(seen) || seen[i] != path {
			t.Fatalf("the upstream must receive %q, got %q (all: %v)", path, seen, seen)
		}
	}
}

// TestUpstreamPathResolvesTheRerankAlias pins the path composition directly:
// only the /v2/rerank alias is rewritten, every other served path is
// forwarded exactly, and the /v1-based upstream never composes to the
// nonexistent /v1/v2/rerank.
func TestUpstreamPathResolvesTheRerankAlias(t *testing.T) {
	cases := []struct{ served, want string }{
		{"/v2/rerank", "/v1/rerank"},
		{"/v1/rerank", "/v1/rerank"},
		{"/v1/chat/completions", "/v1/chat/completions"},
		{"/v1/images/edits", "/v1/images/edits"},
	}
	for _, tc := range cases {
		if got := upstreamPath(tc.served); got != tc.want {
			t.Fatalf("upstreamPath(%q) = %q, want %q", tc.served, got, tc.want)
		}
		if got := joinPath("/v1", upstreamPath(tc.served)); strings.HasPrefix(got, "/v1/v2/") {
			t.Fatalf("upstreamPath(%q) composes to the doubled prefix %q", tc.served, got)
		}
	}
}

// TestRoutePrefixesAreDerivedFromPaths pins that the mux prefixes are derived
// from Paths and nothing else: every declared path falls under one of the
// returned prefixes, and today's declaration yields exactly /v1/ and /v2/.
// A future /vN route added to Paths brings its prefix with it, so the
// declaration stays the single source of truth for routing.
func TestRoutePrefixesAreDerivedFromPaths(t *testing.T) {
	prefixes := RoutePrefixes()
	for _, path := range Paths {
		matched := false
		for _, prefix := range prefixes {
			if strings.HasPrefix(path, prefix) {
				matched = true
				break
			}
		}
		if !matched {
			t.Fatalf("declared path %q falls under no returned prefix %v", path, prefixes)
		}
	}
	want := []string{"/v1/", "/v2/"}
	if len(prefixes) != len(want) {
		t.Fatalf("RoutePrefixes() = %v, want %v", prefixes, want)
	}
	for i := range want {
		if prefixes[i] != want[i] {
			t.Fatalf("RoutePrefixes() = %v, want %v", prefixes, want)
		}
	}
}

func TestJoinPath(t *testing.T) {
	cases := []struct{ base, request, want string }{
		{"", "/v1/models", "/v1/models"},
		{"/", "/v1/models", "/v1/models"},
		{"/v1", "/v1/models", "/v1/models"},
		{"/v1/", "/v1/chat/completions", "/v1/chat/completions"},
		{"/gateway", "/v1/models", "/gateway/v1/models"},
	}
	for _, tc := range cases {
		if got := joinPath(tc.base, tc.request); got != tc.want {
			t.Fatalf("joinPath(%q, %q) = %q, want %q", tc.base, tc.request, got, tc.want)
		}
	}
}

func TestConcurrencyLimitAnswers429WithRetryAfter(t *testing.T) {
	blocked := make(chan struct{})
	var started sync.WaitGroup
	started.Add(1)
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		started.Done()
		<-blocked
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	defer upstream.Close()
	defer close(blocked)

	server := mustServer(t, upstream, enforcing(gates.Limits{MaxConcurrent: ptr(1), QueueWaitMs: ptr(0)}))

	go server.ServeHTTP(httptest.NewRecorder(), httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader("{}")))
	started.Wait()

	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader("{}")))

	if recorder.Code != http.StatusTooManyRequests {
		t.Fatalf("the second request must be refused while the first holds the slot, got %d", recorder.Code)
	}
	// S6 of the slot-queue feature: a concurrency refusal says when to come
	// back — whole seconds, at least 1 — even under instant refusal.
	wait := recorder.Header().Get("Retry-After")
	if wait == "" {
		t.Fatal("a concurrency refusal must carry Retry-After")
	}
	if seconds, err := strconv.Atoi(wait); err != nil || seconds < 1 {
		t.Fatalf("Retry-After must be an integer number of seconds >= 1, got %q", wait)
	}
	var payload struct {
		Error struct {
			Code string `json:"code"`
		} `json:"error"`
	}
	if err := json.Unmarshal(recorder.Body.Bytes(), &payload); err != nil {
		t.Fatalf("the refusal must be JSON an OpenAI client parses: %v", err)
	}
	if payload.Error.Code != "concurrency_limit" {
		t.Fatalf("the code must name the limit that refused, got %q", payload.Error.Code)
	}
}

func TestPerMinuteLimitAnswers429WithHonestRetryAfter(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(`{}`))
	}))
	defer upstream.Close()

	server := mustServer(t, upstream, enforcing(gates.Limits{RequestsPerMinute: ptr(1), QueueWaitMs: ptr(0)}))
	call := func() *httptest.ResponseRecorder {
		recorder := httptest.NewRecorder()
		server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader("{}")))
		return recorder
	}

	if code := call().Code; code != http.StatusOK {
		t.Fatalf("the first request is inside the budget, got %d", code)
	}
	refused := call()
	if refused.Code != http.StatusTooManyRequests {
		t.Fatalf("the second request exceeds a one-per-minute budget, got %d", refused.Code)
	}
	wait := refused.Header().Get("Retry-After")
	if wait == "" {
		t.Fatal("a rate refusal must say when to come back")
	}
	if wait != "60" && wait != "59" {
		// The window frees a slot when the oldest admission leaves it, so the
		// honest wait is the remaining window time — never more than a minute.
		t.Fatalf("Retry-After must stay inside the window, got %q", wait)
	}
}

func TestStreamingArrivesIncrementally(t *testing.T) {
	clientSawFirst := make(chan struct{})
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte("data: first\n\n"))
		w.(http.Flusher).Flush()
		// The second chunk is only written once the caller has the first one:
		// a relay that buffers the body deadlocks here and times out.
		select {
		case <-clientSawFirst:
		case <-time.After(3 * time.Second):
			return
		}
		_, _ = w.Write([]byte("data: second\n\n"))
		w.(http.Flusher).Flush()
	}))
	defer upstream.Close()

	server := mustServer(t, upstream, enforcing(gates.Limits{}))
	proxy := httptest.NewServer(http.HandlerFunc(server.ServeHTTP))
	defer proxy.Close()

	response, err := proxy.Client().Post(proxy.URL+"/v1/chat/completions", "application/json", strings.NewReader("{}"))
	if err != nil {
		t.Fatalf("call the relay: %v", err)
	}
	defer response.Body.Close()

	buffer := make([]byte, len("data: first\n\n"))
	if _, err := io.ReadFull(response.Body, buffer); err != nil {
		t.Fatalf("read the first chunk: %v", err)
	}
	if string(buffer) != "data: first\n\n" {
		t.Fatalf("the first chunk must arrive as sent, got %q", buffer)
	}
	close(clientSawFirst)

	rest, err := io.ReadAll(response.Body)
	if err != nil {
		t.Fatalf("read the second chunk: %v", err)
	}
	if !strings.Contains(string(rest), "data: second") {
		t.Fatalf("the stream must continue, got %q", rest)
	}
}

func TestUnknownPathIsNotATunnel(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		t.Fatalf("an unknown path must never reach the upstream, got %s", r.URL.Path)
	}))
	defer upstream.Close()

	server := mustServer(t, upstream, enforcing(gates.Limits{}))
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, "/v1/admin/keys", nil))
	if recorder.Code != http.StatusNotFound {
		t.Fatalf("only the OpenAI surface is proxied, got %d", recorder.Code)
	}
}

func TestUpstreamFailureIsABadGateway(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {}))
	target, _ := url.Parse(upstream.URL)
	upstream.Close() // nothing is listening now

	server, err := New(Config{Gate: enforcing(gates.Limits{}), Upstream: target, Budget: testGuard(t)})
	if err != nil {
		t.Fatalf("build relay: %v", err)
	}
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader("{}")))
	if recorder.Code != http.StatusBadGateway {
		t.Fatalf("a dead upstream must surface as 502, got %d", recorder.Code)
	}
	if got := server.Metrics.UpstreamTransportFailures.Load(); got != 1 {
		t.Fatalf("the failure must be counted, got %d", got)
	}
	if got := server.Metrics.UpstreamErrorResponses.Load(); got != 0 {
		t.Fatalf("a transport failure produced no upstream response, error responses counted = %d, want 0", got)
	}
}

func TestNewRefusesANonEnforcingGate(t *testing.T) {
	no := false
	gate := enforcing(gates.Limits{})
	gate.Enforced = &no
	target, _ := url.Parse("http://127.0.0.1:1/v1")
	if _, err := New(Config{Gate: gate, Upstream: target, Budget: testGuard(t)}); err == nil {
		t.Fatal("a declared-but-not-enforcing gate must never be served")
	} else if !strings.Contains(err.Error(), "declared but not enforcing") {
		t.Fatalf("the refusal must explain itself, got %q", err)
	}
}

// TestSlotTtlReleasesAHungUpstream lives in hardening_test.go as a
// deterministic clock/trigger version: the TTL path is driven through the
// relay's injected afterTTL hook instead of a real sleep.

// imageGenerationBody is a generations request as the provider documents it.
const imageGenerationBody = `{"model":"flux-1","prompt":"a cat wearing a hat","size":"512x512"}`

// editBoundary is a boundary no re-encoding would ever choose: seeing it come
// out the other side unchanged is the proof the stream was not rebuilt.
const editBoundary = "----nanProxyBoundary4xk2"

// imageEditBody is a hand-written multipart body, binary payload and all: a
// relay that parsed and re-serialized it would change the boundary, the part
// headers or the payload, and this byte comparison is what notices.
func imageEditBody() []byte {
	return []byte(strings.Join([]string{
		"--" + editBoundary + "\r\n",
		"Content-Disposition: form-data; name=\"model\"\r\n\r\n",
		"flux-1\r\n",
		"--" + editBoundary + "\r\n",
		"Content-Disposition: form-data; name=\"n\"\r\n\r\n",
		"2\r\n",
		"--" + editBoundary + "\r\n",
		"Content-Disposition: form-data; name=\"prompt\"\r\n\r\n",
		"make it blue\r\n",
		"--" + editBoundary + "\r\n",
		"Content-Disposition: form-data; name=\"image\"; filename=\"cat.png\"\r\n",
		"Content-Type: image/png\r\n\r\n",
		"\x89PNG\r\n\x1a\n\x00\x01\r\nbinary-payload\r\n",
		"\r\n--" + editBoundary + "--\r\n",
	}, ""))
}

// TestImageGenerationIsForwardedByteForByteWithTheCallersCredential is S1 for
// generators plus S2: the JSON arrives unchanged, the caller's own Authorization
// travels, and the relay adds nothing of its own.
func TestImageGenerationIsForwardedByteForByteWithTheCallersCredential(t *testing.T) {
	var seenBody []byte
	var seenHeaders http.Header
	var seenPath string
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		seenPath = r.URL.Path
		seenBody, _ = io.ReadAll(r.Body)
		seenHeaders = r.Header.Clone()
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"created":1,"data":[{"url":"https://example.invalid/a.png"}]}`))
	}))
	defer upstream.Close()

	server := mustServer(t, upstream, enforcing(gates.Limits{}))
	body := []byte(imageGenerationBody)
	request := httptest.NewRequest(http.MethodPost, "/v1/images/generations", bytes.NewReader(body))
	request.Header.Set("Authorization", "Bearer TEST-KEY")
	request.Header.Set("Content-Type", "application/json")
	recorder := httptest.NewRecorder()

	server.ServeHTTP(recorder, request)

	if recorder.Code != http.StatusOK {
		t.Fatalf("status must pass through, got %d", recorder.Code)
	}
	if seenPath != "/v1/images/generations" {
		t.Fatalf("the upstream received %q, want /v1/images/generations", seenPath)
	}
	if !bytes.Equal(seenBody, body) {
		t.Fatalf("the JSON body must reach the upstream byte for byte:\n got %s\nwant %s", seenBody, body)
	}
	if got := seenHeaders.Get("Authorization"); got != "Bearer TEST-KEY" {
		t.Fatalf("the caller's own credential must travel, got %q", got)
	}
	if got := seenHeaders.Get("Content-Type"); got != "application/json" {
		t.Fatalf("the caller's content type must travel, got %q", got)
	}
	if got := seenHeaders.Get("X-Proxy"); got != "" {
		t.Fatalf("the relay must add nothing identifying itself, found %q", got)
	}
	if !strings.Contains(recorder.Body.String(), "data") {
		t.Fatalf("the provider's answer must come back, got %q", recorder.Body.String())
	}
}

// TestImageEditMultipartIsForwardedUnreencoded is S1 for edits: the stream is
// handed on as it arrived, and the declared count is what the budget debits.
func TestImageEditMultipartIsForwardedUnreencoded(t *testing.T) {
	var seenBody []byte
	var seenContentType string
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		seenBody, _ = io.ReadAll(r.Body)
		seenContentType = r.Header.Get("Content-Type")
		_, _ = w.Write([]byte(`{"created":1,"data":[{"b64_json":"QUJD"},{"b64_json":"REVG"}]}`))
	}))
	defer upstream.Close()

	logPath := filepath.Join(t.TempDir(), "usage.jsonl")
	logger, err := telemetry.Open(logPath, telemetry.DefaultMaxBytes)
	if err != nil {
		t.Fatalf("open the usage log: %v", err)
	}
	defer logger.Close()

	guard, statePath := guarding(t, budget.Limits{ImagesPerMonth: 10, CreditsPerDay: 10})
	target, err := url.Parse(upstream.URL)
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	server, err := New(Config{Gate: enforcing(gates.Limits{}), Upstream: target, Transport: upstream.Client().Transport, Usage: logger, Budget: guard})
	if err != nil {
		t.Fatalf("relay refused a valid configuration: %v", err)
	}

	body := imageEditBody()
	request := httptest.NewRequest(http.MethodPost, "/v1/images/edits", bytes.NewReader(body))
	request.Header.Set("Authorization", "Bearer TEST-KEY")
	request.Header.Set("Content-Type", "multipart/form-data; boundary="+editBoundary)
	recorder := httptest.NewRecorder()

	server.ServeHTTP(recorder, request)

	if recorder.Code != http.StatusOK {
		t.Fatalf("status must pass through, got %d", recorder.Code)
	}
	if !bytes.Equal(seenBody, body) {
		t.Fatalf("the multipart stream must not be re-encoded:\n got %q\nwant %q", seenBody, body)
	}
	if want := "multipart/form-data; boundary=" + editBoundary; seenContentType != want {
		t.Fatalf("content type = %q, want %q", seenContentType, want)
	}
	if got := budgetState(t, statePath).Images; got != 2 {
		t.Fatalf("the form declared two edits, the budget debited %d", got)
	}

	records := readLog(t, logPath)
	if len(records) != 1 {
		t.Fatalf("got %d records, want exactly 1", len(records))
	}
	if records[0].Path != "/v1/images/edits" || answeredStatus(t, records[0]) != http.StatusOK {
		t.Fatalf("record lost its path or status: %+v", records[0])
	}
	if records[0].Model != "flux-1" {
		t.Fatalf("the model must be derived from the form field, got %q", records[0].Model)
	}
	if records[0].Images != 2 {
		t.Fatalf("the response carried two images, recorded %d", records[0].Images)
	}
	raw, err := os.ReadFile(logPath)
	if err != nil {
		t.Fatalf("read the usage log: %v", err)
	}
	if strings.Contains(string(raw), "TEST-KEY") {
		t.Fatal("the caller's credential was written to the usage log")
	}
}

// TestImageBudgetRefusalNeverReachesTheUpstreamAndSpendsNothing is the whole
// point of the guard: the refusal happens before the provider is called, the
// month's count does not move, and the refusal is recorded like every other one.
func TestImageBudgetRefusalNeverReachesTheUpstreamAndSpendsNothing(t *testing.T) {
	var calls atomic.Int64
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		_, _ = w.Write([]byte(`{"data":[{"url":"https://example.invalid/a.png"}]}`))
	}))
	defer upstream.Close()

	logPath := filepath.Join(t.TempDir(), "usage.jsonl")
	logger, err := telemetry.Open(logPath, telemetry.DefaultMaxBytes)
	if err != nil {
		t.Fatalf("open the usage log: %v", err)
	}
	defer logger.Close()

	guard, statePath := guarding(t, budget.Limits{ImagesPerMonth: 1, CreditsPerDay: 10})
	target, err := url.Parse(upstream.URL)
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	server, err := New(Config{Gate: enforcing(gates.Limits{}), Upstream: target, Transport: upstream.Client().Transport, Usage: logger, Budget: guard})
	if err != nil {
		t.Fatalf("relay refused a valid configuration: %v", err)
	}

	call := func() *httptest.ResponseRecorder {
		request := httptest.NewRequest(http.MethodPost, "/v1/images/generations", strings.NewReader(imageGenerationBody))
		request.Header.Set("Authorization", "Bearer TEST-KEY")
		recorder := httptest.NewRecorder()
		server.ServeHTTP(recorder, request)
		return recorder
	}

	if code := call().Code; code != http.StatusOK {
		t.Fatalf("the first image is inside a one-image month, got %d", code)
	}
	refused := call()
	if refused.Code != http.StatusTooManyRequests {
		t.Fatalf("an exhausted budget must be refused with 429, got %d", refused.Code)
	}
	var payload struct {
		Error struct {
			Code    string `json:"code"`
			Message string `json:"message"`
		} `json:"error"`
	}
	if err := json.Unmarshal(refused.Body.Bytes(), &payload); err != nil {
		t.Fatalf("the refusal must be JSON an OpenAI client parses: %v", err)
	}
	if payload.Error.Code != "image_budget_exhausted" {
		t.Fatalf("the code must name the limit that refused, got %q", payload.Error.Code)
	}
	for _, want := range []string{"images per calendar month", "1"} {
		if !strings.Contains(payload.Error.Message, want) {
			t.Fatalf("the message must name the limit reached (%q), got %q", want, payload.Error.Message)
		}
	}
	if got := calls.Load(); got != 1 {
		t.Fatalf("the upstream was contacted %d times, want 1: a refusal must not spend a request", got)
	}
	if got := budgetState(t, statePath).Images; got != 1 {
		t.Fatalf("the refusal consumed budget: images = %d, want 1", got)
	}
	if got := server.Metrics.RejectedBudget.Load(); got != 1 {
		t.Fatalf("budget refusals counted = %d, want 1", got)
	}

	records := readLog(t, logPath)
	if len(records) != 2 {
		t.Fatalf("got %d records, want the served request and the refusal: %+v", len(records), records)
	}
	refusal := records[1]
	if refusal.Rejected != "image_budget" || answeredStatus(t, refusal) != http.StatusTooManyRequests {
		t.Fatalf("the refusal was not recorded as a budget refusal: %+v", refusal)
	}
	if refusal.Path != "/v1/images/generations" {
		t.Fatalf("the refusal lost its path: %+v", refusal)
	}
	raw, err := os.ReadFile(logPath)
	if err != nil {
		t.Fatalf("read the usage log: %v", err)
	}
	if strings.Contains(string(raw), "TEST-KEY") {
		t.Fatal("the caller's credential was written to the usage log")
	}
}

// TestDailyCreditRefusalNamesTheDailyLimit covers the second limit: a day, not
// a month, and its refusal names credits rather than images.
func TestDailyCreditRefusalNamesTheDailyLimit(t *testing.T) {
	var calls atomic.Int64
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		_, _ = w.Write([]byte(`{"data":[{"url":"https://example.invalid/a.png"}]}`))
	}))
	defer upstream.Close()

	guard, statePath := guarding(t, budget.Limits{ImagesPerMonth: 100, CreditsPerDay: 1})
	target, err := url.Parse(upstream.URL)
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	server, err := New(Config{Gate: enforcing(gates.Limits{}), Upstream: target, Transport: upstream.Client().Transport, Budget: guard})
	if err != nil {
		t.Fatalf("relay refused a valid configuration: %v", err)
	}

	call := func() *httptest.ResponseRecorder {
		recorder := httptest.NewRecorder()
		server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/images/generations", strings.NewReader(imageGenerationBody)))
		return recorder
	}

	if code := call().Code; code != http.StatusOK {
		t.Fatalf("one credit fits a one-credit day, got %d", code)
	}
	refused := call()
	if refused.Code != http.StatusTooManyRequests {
		t.Fatalf("an exhausted daily credit budget must be refused with 429, got %d", refused.Code)
	}
	var payload struct {
		Error struct {
			Code    string `json:"code"`
			Message string `json:"message"`
		} `json:"error"`
	}
	if err := json.Unmarshal(refused.Body.Bytes(), &payload); err != nil {
		t.Fatalf("the refusal must be JSON: %v", err)
	}
	if payload.Error.Code != "credit_budget_exhausted" {
		t.Fatalf("the code must name the credit limit, got %q", payload.Error.Code)
	}
	if !strings.Contains(payload.Error.Message, "credits per day") {
		t.Fatalf("the message must name the daily credit limit, got %q", payload.Error.Message)
	}
	if got := calls.Load(); got != 1 {
		t.Fatalf("the upstream was contacted %d times, want 1", got)
	}
	state := budgetState(t, statePath)
	if state.Credits != 1 || state.Images != 1 {
		t.Fatalf("the refusal consumed budget: %+v", state)
	}
}

// TestImageRoutesAreNeverServedWithoutABudgetGuard is the invariant that makes
// the rest trustworthy: there is no configuration in which the relay forwards an
// image call with no budget in place.
func TestImageRoutesAreNeverServedWithoutABudgetGuard(t *testing.T) {
	target, err := url.Parse("http://127.0.0.1:1/v1")
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	if _, err := New(Config{Gate: enforcing(gates.Limits{}), Upstream: target}); err == nil {
		t.Fatal("a relay with no budget guard must refuse to be built")
	} else if !strings.Contains(err.Error(), "budget") {
		t.Fatalf("the refusal must name the missing guard, got %q", err)
	}
}

// TestNonImageRequestsDoNotSpendTheImageBudget keeps the guard scoped to the
// routes that spend: chat traffic must not consume images nor touch the file.
func TestNonImageRequestsDoNotSpendTheImageBudget(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	defer upstream.Close()

	guard, statePath := guarding(t, budget.Limits{ImagesPerMonth: 1, CreditsPerDay: 1})
	target, err := url.Parse(upstream.URL)
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	server, err := New(Config{Gate: enforcing(gates.Limits{}), Upstream: target, Transport: upstream.Client().Transport, Budget: guard})
	if err != nil {
		t.Fatalf("relay refused a valid configuration: %v", err)
	}

	chat := httptest.NewRecorder()
	server.ServeHTTP(chat, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`)))
	if chat.Code != http.StatusOK {
		t.Fatalf("the chat request must be served, got %d", chat.Code)
	}
	if _, err := os.Stat(statePath); !os.IsNotExist(err) {
		t.Fatalf("a chat request wrote the image budget state (stat error: %v)", err)
	}

	image := httptest.NewRecorder()
	server.ServeHTTP(image, httptest.NewRequest(http.MethodPost, "/v1/images/generations", strings.NewReader(imageGenerationBody)))
	if image.Code != http.StatusOK {
		t.Fatalf("the chat request spent the image budget: got %d", image.Code)
	}
	if got := budgetState(t, statePath).Images; got != 1 {
		t.Fatalf("spent images = %d, want 1", got)
	}
}

// TestImageCountIsDerivedFromTheBodyWhenItDeclaresOne pins what the guard debits:
// the count the body declares in the shape its media type allows, and one
// otherwise.
func TestImageCountIsDerivedFromTheBodyWhenItDeclaresOne(t *testing.T) {
	const jsonType = "application/json"
	const formType = "multipart/form-data; boundary=" + editBoundary
	cases := []struct {
		name      string
		mediaType string
		body      string
		want      int
	}{
		{"generation with a count", jsonType, `{"model":"flux-1","prompt":"a cat","n":3}`, 3},
		{"generation with a charset parameter", "application/json; charset=utf-8", `{"model":"flux-1","n":2}`, 2},
		{"generation without a count", jsonType, imageGenerationBody, 1},
		{"generation asking for nothing", jsonType, `{"model":"flux-1","prompt":"a cat","n":0}`, 1},
		{"edit with a count", formType, string(imageEditBody()), 2},
		{"edit without a count", formType, "--b\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\na cat\r\n--b--\r\n", 1},
		{"edit whose prompt looks like a count", formType, "--b\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\na cat \"n\":3 times\r\n--b--\r\n", 1},
		{"json-shaped body without a json media type", "text/plain", `{"n":3}`, 1},
		{"a body that declares nothing", "not/a-type", "not a form and not json", 1},
	}
	for _, tc := range cases {
		if got := imageCount(tc.mediaType, []byte(tc.body)); got != tc.want {
			t.Fatalf("%s: imageCount = %d, want %d", tc.name, got, tc.want)
		}
	}
}

// rerankBody is a rerank request as the provider documents it: the same
// byte-for-byte contract as every other route.
const rerankBody = `{"model":"rerank-1","query":"cuánto cuesta","documents":["precio","sin precio"],"top_n":2}`

// TestV1RerankIsForwardedByteForByte pins the /v1/rerank route: the JSON
// arrives unchanged, the caller's own credential travels, and the answer comes
// back untouched.
func TestV1RerankIsForwardedByteForByte(t *testing.T) {
	var seenBody []byte
	var seenPath string
	var seenHeaders http.Header
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		seenPath = r.URL.Path
		seenBody, _ = io.ReadAll(r.Body)
		seenHeaders = r.Header.Clone()
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"results":[{"index":0,"relevance_score":0.98}]}`))
	}))
	defer upstream.Close()

	server := mustServer(t, upstream, enforcing(gates.Limits{}))
	request := httptest.NewRequest(http.MethodPost, "/v1/rerank", bytes.NewReader([]byte(rerankBody)))
	request.Header.Set("Authorization", "Bearer TEST-KEY")
	request.Header.Set("Content-Type", "application/json")
	recorder := httptest.NewRecorder()

	server.ServeHTTP(recorder, request)

	if recorder.Code != http.StatusOK {
		t.Fatalf("status must pass through, got %d", recorder.Code)
	}
	if seenPath != "/v1/rerank" {
		t.Fatalf("the upstream received %q, want /v1/rerank", seenPath)
	}
	if !bytes.Equal(seenBody, []byte(rerankBody)) {
		t.Fatalf("the JSON body must reach the upstream byte for byte:\n got %s\nwant %s", seenBody, rerankBody)
	}
	if got := seenHeaders.Get("Authorization"); got != "Bearer TEST-KEY" {
		t.Fatalf("the caller's own credential must travel, got %q", got)
	}
	if got := seenHeaders.Get("X-Proxy"); got != "" {
		t.Fatalf("the relay must add nothing identifying itself, found %q", got)
	}
	if !strings.Contains(recorder.Body.String(), "relevance_score") {
		t.Fatalf("the provider's answer must come back, got %q", recorder.Body.String())
	}
}

// TestV2RerankIsForwardedToTheBaseRelativeRerankPath pins the /v2/rerank route
// and its path composition: the official API serves /v2/rerank as an alias of
// /v1/rerank, and the relay's upstream base already ends in /v1. The upstream
// must therefore receive /v1/rerank — never /v1/v2/rerank, which no provider
// serves — with the body unchanged.
func TestV2RerankIsForwardedToTheBaseRelativeRerankPath(t *testing.T) {
	var seenBody []byte
	var seenPath string
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		seenPath = r.URL.Path
		seenBody, _ = io.ReadAll(r.Body)
		_, _ = w.Write([]byte(`{"results":[{"index":1,"relevance_score":0.91}]}`))
	}))
	defer upstream.Close()

	gate := enforcing(gates.Limits{})
	base, _ := url.Parse(upstream.URL + "/v1")
	server, err := New(Config{Gate: gate, Upstream: base, Transport: upstream.Client().Transport, Budget: testGuard(t)})
	if err != nil {
		t.Fatalf("build relay: %v", err)
	}

	request := httptest.NewRequest(http.MethodPost, "/v2/rerank", bytes.NewReader([]byte(rerankBody)))
	request.Header.Set("Authorization", "Bearer TEST-KEY")
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, request)

	if recorder.Code != http.StatusOK {
		t.Fatalf("status must pass through, got %d", recorder.Code)
	}
	if seenPath != "/v1/rerank" {
		t.Fatalf("the upstream received %q, want the base-relative /v1/rerank alias", seenPath)
	}
	if seenPath == "/v1/v2/rerank" {
		t.Fatal("/v1/v2/rerank is a doubled prefix no provider serves")
	}
	if !bytes.Equal(seenBody, []byte(rerankBody)) {
		t.Fatalf("the JSON body must reach the upstream byte for byte:\n got %s\nwant %s", seenBody, rerankBody)
	}
	if !strings.Contains(recorder.Body.String(), "relevance_score") {
		t.Fatalf("the provider's answer must come back, got %q", recorder.Body.String())
	}

	// The composition itself, pinned so nobody re-introduces /v1/v2/rerank:
	// a /v1-based upstream composes the alias to /v1/rerank, while the raw
	// client path would compose to the doubled prefix the rewrite exists to
	// prevent.
	if got := joinPath("/v1", upstreamPath("/v2/rerank")); got != "/v1/rerank" {
		t.Fatalf("joinPath(%q, upstreamPath(%q)) = %q, want /v1/rerank", "/v1", "/v2/rerank", got)
	}
	if got := joinPath("/v1", "/v2/rerank"); got != "/v1/v2/rerank" {
		t.Fatalf("joinPath(%q, %q) = %q, want /v1/v2/rerank: the rewrite must stay necessary and load-bearing", "/v1", "/v2/rerank", got)
	}
}

// TestRerankRoutesStayBehindTheGate proves the new routes are metered like
// every other one: the per-minute rate limit applies across them, and the
// image budget is not spent by rerank traffic, which is not an image route.
func TestRerankRoutesStayBehindTheGate(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(`{"results":[]}`))
	}))
	defer upstream.Close()

	guard, statePath := guarding(t, budget.Limits{ImagesPerMonth: 10, CreditsPerDay: 10})
	target, err := url.Parse(upstream.URL)
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	server, err := New(Config{Gate: enforcing(gates.Limits{RequestsPerMinute: ptr(1), QueueWaitMs: ptr(0)}), Upstream: target, Transport: upstream.Client().Transport, Budget: guard})
	if err != nil {
		t.Fatalf("build relay: %v", err)
	}

	call := func(path string) *httptest.ResponseRecorder {
		request := httptest.NewRequest(http.MethodPost, path, bytes.NewReader([]byte(rerankBody)))
		request.Header.Set("Authorization", "Bearer TEST-KEY")
		recorder := httptest.NewRecorder()
		server.ServeHTTP(recorder, request)
		return recorder
	}

	if code := call("/v1/rerank").Code; code != http.StatusOK {
		t.Fatalf("the first rerank is inside the per-minute budget, got %d", code)
	}
	refused := call("/v2/rerank")
	if refused.Code != http.StatusTooManyRequests {
		t.Fatalf("the second rerank exceeds a one-per-minute budget, got %d", refused.Code)
	}
	if refused.Header().Get("Retry-After") == "" {
		t.Fatal("a rate refusal must say when to come back")
	}
	if _, err := os.Stat(statePath); !os.IsNotExist(err) {
		t.Fatalf("rerank traffic wrote the image budget state (stat error: %v)", err)
	}
}

// TestRerankLookalikesAreNotProxied keeps the allowlist exact: only the two
// documented rerank paths are served, and near misses stay a 404.
func TestRerankLookalikesAreNotProxied(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		t.Fatalf("an unknown path must never reach the upstream, got %s", r.URL.Path)
	}))
	defer upstream.Close()

	server := mustServer(t, upstream, enforcing(gates.Limits{}))
	for _, path := range []string{"/v1/reranks", "/v1/rerank/", "/v2/reranks", "/v2/rerank/", "/v2/models"} {
		recorder := httptest.NewRecorder()
		server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, path, strings.NewReader("{}")))
		if recorder.Code != http.StatusNotFound {
			t.Fatalf("%q must stay a 404, got %d", path, recorder.Code)
		}
	}
}

// TestTheDefaultTransportNegotiatesHTTP2 pins the protocol of the upstream
// hop. The relay builds its own transport when none is injected, and a
// hand-built transport does not inherit HTTP/2 from http.DefaultTransport:
// without ForceAttemptHTTP2 it downgrades to HTTP/1.1, which the provider's
// models endpoint reproducibly answered with a 400 while the very same request
// over HTTP/2 answered 200. So this asserts the negotiated protocol on a real
// TLS hop, not the value of a struct field.
func TestTheDefaultTransportNegotiatesHTTP2(t *testing.T) {
	var (
		mu     sync.Mutex
		seen   int
		protos []string
	)
	upstream := httptest.NewUnstartedServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		seen++
		protos = append(protos, r.Proto)
		mu.Unlock()
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	upstream.EnableHTTP2 = true
	upstream.StartTLS()
	defer upstream.Close()

	target, err := url.Parse(upstream.URL)
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	// No Transport is injected: the transport under test is the one the relay
	// configures for itself. Only the trust anchor is handed over, so the
	// in-process certificate verifies; verification is never disabled.
	server, err := New(Config{Gate: enforcing(gates.Limits{}), Upstream: target, Budget: testGuard(t)})
	if err != nil {
		t.Fatalf("relay refused a valid configuration: %v", err)
	}
	transport, ok := server.client.Transport.(*http.Transport)
	if !ok {
		t.Fatalf("the relay's default transport must be its own *http.Transport, got %T", server.client.Transport)
	}
	roots := x509.NewCertPool()
	roots.AddCert(upstream.Certificate())
	transport.TLSClientConfig = &tls.Config{RootCAs: roots}

	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
	request.Header.Set("Authorization", "Bearer TEST-KEY")
	request.Header.Set("Content-Type", "application/json")
	recorder := httptest.NewRecorder()

	server.ServeHTTP(recorder, request)

	if recorder.Code != http.StatusOK {
		t.Fatalf("the request must be served, got %d: %s", recorder.Code, recorder.Body.String())
	}
	mu.Lock()
	defer mu.Unlock()
	if seen != 1 {
		t.Fatalf("the request must reach the upstream exactly once, got %d", seen)
	}
	if recorder.Body.String() != `{"ok":true}` {
		t.Fatalf("the upstream body must come back, got %q", recorder.Body.String())
	}
	if protos[0] != "HTTP/2.0" {
		t.Fatalf("the relay's default transport must negotiate HTTP/2 with the upstream, negotiated %q", protos[0])
	}
}

// countingTransport records how many attempts went through it, so the test can
// tell an injected transport that is used from one that is only stored.
type countingTransport struct {
	inner http.RoundTripper
	calls atomic.Int64
}

func (tr *countingTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	tr.calls.Add(1)
	return tr.inner.RoundTrip(req)
}

// TestAnInjectedTransportIsUsedAsGiven preserves the injection path: a caller
// that supplies its own RoundTripper owns the hop, and the relay neither wraps
// it nor replaces it with the transport it builds for itself.
func TestAnInjectedTransportIsUsedAsGiven(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	defer upstream.Close()

	injected := &countingTransport{inner: upstream.Client().Transport}
	server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Transport = injected
	})
	if server.client.Transport != http.RoundTripper(injected) {
		t.Fatalf("an injected transport must be used as given, got %T", server.client.Transport)
	}

	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`)))

	if recorder.Code != http.StatusOK {
		t.Fatalf("the request must be served through the injected transport, got %d: %s", recorder.Code, recorder.Body.String())
	}
	if got := injected.calls.Load(); got != 1 {
		t.Fatalf("the injected transport must carry the attempt, got %d calls", got)
	}
}

// TestAMultipartPromptIsNotReadAsACount is the over-debit the audit found: a
// prompt is the caller's own words, so a literal "n":3 inside it must not be read
// as three images and charged to the month.
func TestAMultipartPromptIsNotReadAsACount(t *testing.T) {
	var seenBody []byte
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		seenBody, _ = io.ReadAll(r.Body)
		_, _ = w.Write([]byte(`{"data":[{"url":"https://example.invalid/a.png"}]}`))
	}))
	defer upstream.Close()

	guard, statePath := guarding(t, budget.Limits{ImagesPerMonth: 10, CreditsPerDay: 10})
	target, err := url.Parse(upstream.URL)
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	server, err := New(Config{Gate: enforcing(gates.Limits{}), Upstream: target, Transport: upstream.Client().Transport, Budget: guard})
	if err != nil {
		t.Fatalf("relay refused a valid configuration: %v", err)
	}

	body := []byte(strings.Join([]string{
		"--" + editBoundary + "\r\n",
		"Content-Disposition: form-data; name=\"prompt\"\r\n\r\n",
		"a cat with \"n\": 3 hats\r\n",
		"--" + editBoundary + "--\r\n",
	}, ""))
	request := httptest.NewRequest(http.MethodPost, "/v1/images/edits", bytes.NewReader(body))
	request.Header.Set("Content-Type", "multipart/form-data; boundary="+editBoundary)
	recorder := httptest.NewRecorder()

	server.ServeHTTP(recorder, request)

	if recorder.Code != http.StatusOK {
		t.Fatalf("the edit must be served, got %d: %s", recorder.Code, recorder.Body.String())
	}
	if !bytes.Equal(seenBody, body) {
		t.Fatalf("the multipart stream must not be re-encoded:\n got %q\nwant %q", seenBody, body)
	}
	if got := budgetState(t, statePath).Images; got != 1 {
		t.Fatalf("a prompt containing \"n\":3 was read as a count: debited %d images, want 1", got)
	}
}

// ---------------------------------------------------------------------------
// The uniform per-model cap (S2): one positive integer applies to every model
// name a request presents, in a bucket created dynamically per normalized model
// name. Aliases that normalize together share one bucket; a request naming no
// model is bounded by the global cap only. The global queue stays the hard total
// and refuses first when it is full.

// TestUniformCapRefusesTheThirdRequestForOneModel pins the cap's core: with
// maxConcurrent 7 and the uniform cap 2, a third request for one model is
// refused by the cap — not the whole global pool — while a second model keeps
// running in its own bucket.
func TestUniformCapRefusesTheThirdRequestForOneModel(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 3)
	seven := 7
	two := 2
	gate := enforcing(gates.Limits{MaxConcurrent: &seven, MaxConcurrentPerModel: &two, QueueWaitMs: ptr(0)})
	server := serverWith(t, barrier.server, gate, nil)

	hold(t, server, barrier, `{"model":"deepseek-v4-pro"}`)
	hold(t, server, barrier, `{"model":"deepseek-v4-pro"}`)

	refused := expectRefused(t, server, barrier, `{"model":"deepseek-v4-pro"}`)
	if refused.Code != http.StatusTooManyRequests {
		t.Fatalf("the third request for one model must be refused, got %d", refused.Code)
	}
	if !strings.Contains(refused.Body.String(), "up to 2 concurrent requests for model deepseek-v4-pro") {
		t.Fatalf("the refusal must name the model's bucket, got %s", refused.Body.String())
	}
	if !strings.Contains(refused.Body.String(), "concurrency_limit") {
		t.Fatalf("the refusal must keep the concurrency_limit code, got %s", refused.Body.String())
	}
	// The model's bucket refused, not the global one: another model still runs.
	hold(t, server, barrier, `{"model":"deepseek-v4-flash"}`)
	barrier.unblock()
}

// TestModelBucketsAreIndependentPerModelName: the cap is per normalized model
// name, not one shared pool — a second model still runs while the first has
// spent its bucket.
func TestModelBucketsAreIndependentPerModelName(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 3)
	four := 4
	two := 2
	gate := enforcing(gates.Limits{MaxConcurrent: &four, MaxConcurrentPerModel: &two, QueueWaitMs: ptr(0)})
	server := serverWith(t, barrier.server, gate, nil)

	hold(t, server, barrier, `{"model":"unlisted-a"}`)
	hold(t, server, barrier, `{"model":"unlisted-a"}`)

	refused := expectRefused(t, server, barrier, `{"model":"unlisted-a"}`)
	if refused.Code != http.StatusTooManyRequests {
		t.Fatalf("the third request for the same model must be refused, got %d", refused.Code)
	}
	if !strings.Contains(refused.Body.String(), "up to 2 concurrent requests for model unlisted-a") {
		t.Fatalf("the refusal must name the model's bucket, got %s", refused.Body.String())
	}

	// A different model has its own bucket and the global queue has room: it is
	// admitted.
	hold(t, server, barrier, `{"model":"unlisted-b"}`)
	barrier.unblock()
}

// TestGlobalBoundRefusesWhileTheModelBucketHasRoom pins the bound order: the
// per-model bucket is checked first, but the global queue is the hard bound and
// refuses first when it is full — a model whose own bucket has room is still
// refused by the global bound, and the refusal says the global bound.
func TestGlobalBoundRefusesWhileTheModelBucketHasRoom(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 2)
	two := 2
	gate := enforcing(gates.Limits{MaxConcurrent: &two, MaxConcurrentPerModel: &two, QueueWaitMs: ptr(0)})
	server := serverWith(t, barrier.server, gate, nil)

	hold(t, server, barrier, `{"model":"unlisted-a"}`)
	hold(t, server, barrier, `{"model":"unlisted-b"}`) // the global queue is now full

	refused := expectRefused(t, server, barrier, `{"model":"unlisted-a"}`)
	if refused.Code != http.StatusTooManyRequests {
		t.Fatalf("the full global queue must refuse, got %d", refused.Code)
	}
	if !strings.Contains(refused.Body.String(), "up to 2 requests may run at once") {
		t.Fatalf("the global bound must refuse first, got %s", refused.Body.String())
	}
	barrier.unblock()
}

// TestStatedPerModelCapIsEnforcedPerModel: a stated cap is the cap in force for
// every model name, bounded by nothing but the global queue.
func TestStatedPerModelCapIsEnforcedPerModel(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 1)
	five := 5
	one := 1
	gate := enforcing(gates.Limits{MaxConcurrent: &five, MaxConcurrentPerModel: &one, QueueWaitMs: ptr(0)})
	server := serverWith(t, barrier.server, gate, nil)

	hold(t, server, barrier, `{"model":"gemma4"}`)

	refused := expectRefused(t, server, barrier, `{"model":"gemma4"}`)
	if refused.Code != http.StatusTooManyRequests {
		t.Fatalf("the second request for one model must be refused under a stated cap of 1, got %d", refused.Code)
	}
	if !strings.Contains(refused.Body.String(), "up to 1 concurrent requests for model gemma4") {
		t.Fatalf("the refusal must state the stated cap, got %s", refused.Body.String())
	}
	barrier.unblock()
}

// TestModelAliasHitsThePerModelCap pins the normalization the dynamic bucket
// is keyed by: a request hits the bucket its normalized name names — case,
// provider prefix, draft and date markers all land on the same bucket — so an
// alias or suffixed request spends the same cap as the name it normalizes to.
func TestModelAliasHitsThePerModelCap(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 1)
	four := 4
	one := 1
	gate := enforcing(gates.Limits{MaxConcurrent: &four, MaxConcurrentPerModel: &one, QueueWaitMs: ptr(0)})
	server := serverWith(t, barrier.server, gate, nil)

	hold(t, server, barrier, `{"model":"deepseek-v4-flash"}`) // the bucket's one token

	for _, alias := range []string{
		"DeepSeek-V4-Flash",          // case-insensitive
		"nan/deepseek-v4-flash",      // provider prefix
		"deepseek-v4-flash-draft",    // draft marker
		"deepseek-v4-flash-20250605", // date marker
	} {
		refused := expectRefused(t, server, barrier, `{"model":"`+alias+`"}`)
		if refused.Code != http.StatusTooManyRequests {
			t.Fatalf("the alias %q must hit the bucket its name normalizes to, got %d", alias, refused.Code)
		}
		if !strings.Contains(refused.Body.String(), "up to 1 concurrent requests for model deepseek-v4-flash") {
			t.Fatalf("the alias %q must be refused by the bucket it normalizes to, got %s", alias, refused.Body.String())
		}
	}
	barrier.unblock()
}

// TestSuffixedNameSharesTheBucketOfTheNameItNormalizesTo is S2's alias case from
// the bucket side: a suffixed name does not get a bucket of its own — it shares
// the bucket of the name it normalizes to, so the second suffixed request is
// refused by the cap the first already spent.
func TestSuffixedNameSharesTheBucketOfTheNameItNormalizesTo(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 1)
	four := 4
	one := 1
	gate := enforcing(gates.Limits{MaxConcurrent: &four, MaxConcurrentPerModel: &one, QueueWaitMs: ptr(0)})
	server := serverWith(t, barrier.server, gate, nil)

	hold(t, server, barrier, `{"model":"deepseek-v4-flash"}`)

	refused := expectRefused(t, server, barrier, `{"model":"deepseek-v4-flash-draft"}`)
	if refused.Code != http.StatusTooManyRequests {
		t.Fatalf("the suffixed name must share the bucket, got %d", refused.Code)
	}
	if !strings.Contains(refused.Body.String(), "up to 1 concurrent requests for model deepseek-v4-flash") {
		t.Fatalf("the refusal must name the shared bucket's normalized name, got %s", refused.Body.String())
	}
	barrier.unblock()
}

// TestEmptyLimitsServeUnlimitedConcurrency pins the hazard the startup guard
// (T2) refuses: a relay built with a rate-limit gate that states no limits
// admits every concurrent request — slotsMax 0 is no bound at all, and no
// per-model cap is in force. The relay itself stays additive; the guard lives
// at startup, where the operator can see it and name the fix.
func TestEmptyLimitsServeUnlimitedConcurrency(t *testing.T) {
	barrier := newConcurrencyBarrier(t, 3)
	server := serverWith(t, barrier.server, enforcing(gates.Limits{}), nil)

	hold(t, server, barrier, `{"model":"glm5.3"}`)
	hold(t, server, barrier, `{"model":"deepseek-v4-pro"}`)
	hold(t, server, barrier, `{"model":"some-other-unlisted-model"}`)

	barrier.unblock()
	if peak := barrier.heldPeak(); peak != 3 {
		t.Fatalf("empty limits must admit every request at once, peak in flight %d", peak)
	}
}

// TestDecisionsRequestIsForwardedAndItsUsageCaptured pins the decisions
// surface end to end (ODD local-inference-decisions T2, S4): POST
// /v1/decisions is served, forwarded byte for byte with the caller's own
// headers, the answer passes through untouched, and the usage record carries
// the decisions counts — input_tokens as prompt_tokens, output_tokens 0
// recorded as 0 (never absent), and input_tokens_details.cached_tokens as
// cached_tokens. The model the caller names travels as-is (ADR 0003): the
// relay never rewrites it.
func TestDecisionsRequestIsForwardedAndItsUsageCaptured(t *testing.T) {
	var seenBody []byte
	var seenPath string
	var seenAuth string
	answer := `{"answers":[{"choice":"yes","score":0.97}],"usage":{"input_tokens":120,"output_tokens":0,"input_tokens_details":{"cached_tokens":64}}}`
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		seenPath = r.URL.Path
		seenBody, _ = io.ReadAll(r.Body)
		seenAuth = r.Header.Get("Authorization")
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusOK)
		_, _ = io.WriteString(w, answer)
	}))
	defer upstream.Close()

	path := filepath.Join(t.TempDir(), "usage.jsonl")
	logger, err := telemetry.Open(path, telemetry.DefaultMaxBytes)
	if err != nil {
		t.Fatalf("open failed: %v", err)
	}
	defer logger.Close()

	target, err := url.Parse(upstream.URL)
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	server, err := New(Config{Gate: enforcing(gates.Limits{}), Upstream: target, Transport: upstream.Client().Transport, Usage: logger, Budget: testGuard(t)})
	if err != nil {
		t.Fatalf("relay refused a valid configuration: %v", err)
	}

	body := []byte(`{"model":"qwen4-35b-a3b-decide","input":"Is this a legal question?","questions":[{"type":"predicate","instructions":"Answer yes or no."}]}`)
	request := httptest.NewRequest(http.MethodPost, "/v1/decisions", bytes.NewReader(body))
	request.Header.Set("Authorization", "Bearer TEST-KEY")
	request.Header.Set("Content-Type", "application/json")
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, request)

	if recorder.Code != http.StatusOK {
		t.Fatalf("/v1/decisions must be served, got status %d and body %q", recorder.Code, recorder.Body.String())
	}
	if seenPath != "/v1/decisions" {
		t.Fatalf("the upstream must receive /v1/decisions, got %q", seenPath)
	}
	if !bytes.Equal(seenBody, body) {
		t.Fatalf("the body must reach the upstream byte for byte:\n got %s\nwant %s", seenBody, body)
	}
	if seenAuth != "Bearer TEST-KEY" {
		t.Fatalf("the caller's own credential must travel, got %q", seenAuth)
	}
	if recorder.Body.String() != answer {
		t.Fatalf("the answer must pass through untouched, got %q", recorder.Body.String())
	}

	records := readLog(t, path)
	if len(records) != 1 {
		t.Fatalf("want exactly one usage record, got %d", len(records))
	}
	record := records[0]
	if record.Model != "qwen4-35b-a3b-decide" {
		t.Fatalf("the record must carry the model the caller named, got %q", record.Model)
	}
	if record.PromptTokens == nil || *record.PromptTokens != 120 {
		t.Fatalf("prompt tokens = %v, want 120 (the decisions input_tokens count)", record.PromptTokens)
	}
	if record.CompletionTokens == nil || *record.CompletionTokens != 0 {
		t.Fatalf("completion tokens = %v, want 0 recorded, never absent (the decisions output_tokens contract)", record.CompletionTokens)
	}
	if record.CachedTokens == nil || *record.CachedTokens != 64 {
		t.Fatalf("cached tokens = %v, want 64 (input_tokens_details.cached_tokens)", record.CachedTokens)
	}
	if !record.UsageSeen {
		t.Fatal("usage_seen must be true when the answer carried a usage object")
	}
	if status := answeredStatus(t, record); status != http.StatusOK {
		t.Fatalf("status = %d, want 200", status)
	}

	// The zero is pinned through the persisted record itself, not only through
	// the decoded struct: the raw JSONL line must carry "completion_tokens":0
	// — present, never omitted — because the decisions API states output_tokens
	// 0 as a fact.
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("usage log is unreadable: %v", err)
	}
	if !strings.Contains(string(raw), `"completion_tokens":0`) {
		t.Fatalf("the persisted record must carry the zero completion count, got %s", strings.TrimSpace(string(raw)))
	}
}

// TestDecisionsRouteKeepsTheExistingMethodContract pins that the relay adds no
// method policy to the decisions route, exactly as it adds none to any other:
// the route allowlist is method-agnostic and the caller's method travels as-is
// (the same contract every served route carries — GET /v1/models is served the
// same way). POST-only is the upstream's own contract to answer: a non-POST
// answer is the upstream's, and the relay forwards it like every other
// upstream answer.
func TestDecisionsRouteKeepsTheExistingMethodContract(t *testing.T) {
	var seenMethod string
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		seenMethod = r.Method
		w.WriteHeader(http.StatusOK)
		_, _ = io.WriteString(w, `{"answers":[]}`)
	}))
	defer upstream.Close()

	server := mustServer(t, upstream, enforcing(gates.Limits{}))
	request := httptest.NewRequest(http.MethodGet, "/v1/decisions", nil)
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, request)

	if recorder.Code != http.StatusOK {
		t.Fatalf("the route must be served like every other, got status %d", recorder.Code)
	}
	if seenMethod != http.MethodGet {
		t.Fatalf("the caller's method must travel as-is, got %q", seenMethod)
	}
}
