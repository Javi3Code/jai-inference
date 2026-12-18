package relay

import (
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"testing"
	"time"

	"github.com/Javi3Code/nan-proxy/internal/gates"
)

// TestUnsetResponseHeaderTimeoutTakesTheStatedDefault pins the S7 default: a
// relay built without a response-header timeout bounds its own default
// transport with a finite, positive stated default instead of serving
// unbounded — that is what releases the slot of an upstream that accepts and
// never answers — and an explicit value still wins, which is the path the
// NAN_PROXY_RESPONSE_HEADER_TIMEOUT override travels.
func TestUnsetResponseHeaderTimeoutTakesTheStatedDefault(t *testing.T) {
	if DefaultResponseHeaderTimeout <= 0 {
		t.Fatalf("the stated default must be finite and positive, got %s", DefaultResponseHeaderTimeout)
	}
	target, err := url.Parse("http://127.0.0.1:1/v1")
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	server, err := New(Config{Gate: enforcing(gates.Limits{}), Upstream: target, Budget: testGuard(t)})
	if err != nil {
		t.Fatalf("build relay: %v", err)
	}
	transport, ok := server.client.Transport.(*http.Transport)
	if !ok {
		t.Fatal("the default transport must be the relay's own")
	}
	if transport.ResponseHeaderTimeout != DefaultResponseHeaderTimeout {
		t.Fatalf("an unset response-header timeout must take the stated default %s, got %s", DefaultResponseHeaderTimeout, transport.ResponseHeaderTimeout)
	}

	explicit, err := New(Config{Gate: enforcing(gates.Limits{}), Upstream: target, Budget: testGuard(t), ResponseHeaderTimeout: 5 * time.Second})
	if err != nil {
		t.Fatalf("build relay: %v", err)
	}
	if got := explicit.client.Transport.(*http.Transport).ResponseHeaderTimeout; got != 5*time.Second {
		t.Fatalf("an explicit response-header timeout must win over the default, got %s", got)
	}
}

// TestHungUpstreamReleasesTheSlot is the S7 behaviour test: an upstream that
// accepts the request and never sends headers must not hold its slot. The
// bounded header wait errors the client — a 502 in the OpenAI shape naming the
// failed upstream — and the slot comes back: with maxConcurrent 1 and instant
// refusal, a slot still held would refuse the next request at once, so the
// second request's status tells exactly whether the slot returned.
func TestHungUpstreamReleasesTheSlot(t *testing.T) {
	// An upstream that never answers: the handler blocks until the test ends
	// or the client connection is gone, so the hang is real, not simulated.
	release := make(chan struct{})
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		select {
		case <-release:
		case <-r.Context().Done():
		}
	}))
	defer upstream.Close()
	defer close(release)

	target, err := url.Parse(upstream.URL + "/v1")
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	one := 1
	server, err := New(Config{
		Gate:                  enforcing(gates.Limits{MaxConcurrent: ptr(one), QueueWaitMs: ptr(0)}),
		Upstream:              target,
		Budget:                testGuard(t),
		ResponseHeaderTimeout: 100 * time.Millisecond,
	})
	if err != nil {
		t.Fatalf("build relay: %v", err)
	}

	first := httptest.NewRecorder()
	server.ServeHTTP(first, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`)))
	if first.Code != http.StatusBadGateway {
		t.Fatalf("a header-less upstream must error the client with a 502, got %d", first.Code)
	}
	if !strings.Contains(first.Body.String(), "upstream_unavailable") {
		t.Fatalf("the error must name the failed upstream, got %q", first.Body.String())
	}
	if server.globalInFlight() != 0 {
		t.Fatalf("the hung attempt must release its slot, %d still held", server.globalInFlight())
	}
	if got := server.Metrics.UpstreamTransportFailures.Load(); got != 1 {
		t.Fatalf("the header-less attempt must count as a transport failure, got %d", got)
	}

	second := httptest.NewRecorder()
	server.ServeHTTP(second, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`)))
	if second.Code != http.StatusBadGateway {
		t.Fatalf("the released slot must admit the next request (a refusal would be 429), got %d", second.Code)
	}
	if got := server.Metrics.RejectedBusy.Load(); got != 0 {
		t.Fatalf("a hung upstream must not cause any concurrency refusal, got %d", got)
	}
	if got := server.Metrics.UpstreamTransportFailures.Load(); got != 2 {
		t.Fatalf("both attempts must count as transport failures, got %d", got)
	}
}

// TestStreamingAnswerIsNotCutOffByTheHeaderWait pins the S7 guarantee that a
// long streaming answer stays supported: the bounded wait covers the response
// headers only, so a stream that starts its headers promptly keeps arriving
// chunk after chunk however long it runs — each chunk below lands well after
// the header wait would have fired.
func TestStreamingAnswerIsNotCutOffByTheHeaderWait(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		flusher, _ := w.(http.Flusher)
		w.Header().Set("Content-Type", "text/event-stream")
		w.WriteHeader(http.StatusOK)
		if flusher != nil {
			flusher.Flush()
		}
		for range 3 {
			time.Sleep(60 * time.Millisecond)
			_, _ = io.WriteString(w, "chunk")
			if flusher != nil {
				flusher.Flush()
			}
		}
	}))
	defer upstream.Close()

	target, err := url.Parse(upstream.URL + "/v1")
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	server, err := New(Config{
		Gate:                  enforcing(gates.Limits{}),
		Upstream:              target,
		Budget:                testGuard(t),
		ResponseHeaderTimeout: 20 * time.Millisecond,
	})
	if err != nil {
		t.Fatalf("build relay: %v", err)
	}

	response := httptest.NewRecorder()
	server.ServeHTTP(response, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3","stream":true}`)))
	if response.Code != http.StatusOK {
		t.Fatalf("a prompt-headed stream must not be cut off, got status %d", response.Code)
	}
	if got := response.Body.String(); got != "chunkchunkchunk" {
		t.Fatalf("the whole stream must arrive, got %q", got)
	}
}
