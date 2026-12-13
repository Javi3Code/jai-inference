package relay

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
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
	want := []string{"/v1/models", "/v1/chat/completions", "/v1/embeddings", "/v1/images/generations", "/v1/images/edits"}
	if len(seen) != len(want) {
		t.Fatalf("the relay serves %d routes, want %d: %v", len(seen), len(want), seen)
	}
	for i, path := range want {
		if i >= len(seen) || seen[i] != path {
			t.Fatalf("the upstream must receive %q, got %q (all: %v)", path, seen, seen)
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

	server := mustServer(t, upstream, enforcing(gates.Limits{MaxConcurrent: ptr(1)}))

	go server.ServeHTTP(httptest.NewRecorder(), httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader("{}")))
	started.Wait()

	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader("{}")))

	if recorder.Code != http.StatusTooManyRequests {
		t.Fatalf("the second request must be refused while the first holds the slot, got %d", recorder.Code)
	}
	if recorder.Header().Get("Retry-After") != "" {
		t.Fatal("a busy slot is a concurrency wait, not a timed one: Retry-After belongs to the rate limit only")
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

	server := mustServer(t, upstream, enforcing(gates.Limits{RequestsPerMinute: ptr(1)}))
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
	if wait != "60" && wait != "59" && wait != "1" {
		// The bucket refills continuously, so any sane sub-minute value is fine;
		// a value larger than the window would be a lie.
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
	if server.Metrics.UpstreamFails.Load() != 1 {
		t.Fatal("the failure must be counted")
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

func TestSlotTtlReleasesAHungUpstream(t *testing.T) {
	release := make(chan struct{})
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		<-release // never answers while the test holds it
	}))
	defer upstream.Close()
	defer close(release)

	server := mustServer(t, upstream, enforcing(gates.Limits{MaxConcurrent: ptr(1), SlotTTLSecs: ptr(1)}))
	hung := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader("{}"))
	go server.ServeHTTP(httptest.NewRecorder(), hung)

	// Let the slot TTL fire for the request that will never be answered.
	time.Sleep(1200 * time.Millisecond)

	// The next request must be admitted, not refused: a hung upstream may cost
	// one slow answer, never the whole capacity. Its own context expires so the
	// probe cannot block on the upstream the first request is stuck on.
	ctx, cancel := context.WithTimeout(context.Background(), 200*time.Millisecond)
	defer cancel()
	probe := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader("{}")).WithContext(ctx)
	server.ServeHTTP(httptest.NewRecorder(), probe)

	if refused := server.Metrics.RejectedBusy.Load(); refused != 0 {
		t.Fatalf("the slot ttl must hand capacity back, but %d requests were refused", refused)
	}
}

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
	if records[0].Path != "/v1/images/edits" || records[0].Status != http.StatusOK {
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
	if refusal.Rejected != "image_budget" || refusal.Status != http.StatusTooManyRequests {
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
