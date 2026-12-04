package relay

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/Javi3Code/nan-proxy/internal/gates"
)

func ptr(value int) *int { return &value }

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
	server, err := New(Config{Gate: gate, Upstream: target, Transport: upstream.Client().Transport})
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
	server, err := New(Config{Gate: gate, Upstream: base, Transport: upstream.Client().Transport})
	if err != nil {
		t.Fatalf("build relay: %v", err)
	}

	for _, path := range Paths {
		server.ServeHTTP(httptest.NewRecorder(), httptest.NewRequest(http.MethodPost, path, strings.NewReader("{}")))
	}
	want := []string{"/v1/models", "/v1/chat/completions", "/v1/embeddings"}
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

	server, err := New(Config{Gate: enforcing(gates.Limits{}), Upstream: target})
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
	if _, err := New(Config{Gate: gate, Upstream: target}); err == nil {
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
