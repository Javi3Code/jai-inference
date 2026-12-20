package relay

import (
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/Javi3Code/nan-proxy/internal/gates"
)

// The idempotency gate (ODD jai-inference-audit-2026-12-20 S3): the retry
// path opens only for a request that carries a syntactically valid
// Idempotency-Key header. These tests pin the gate through the public
// interface — the relay's own ServeHTTP — for both proxies' shared rule:
// present, non-empty, at most 255 bytes, every byte visible ASCII
// (0x21..0x7E). A missing or invalid key means a single attempt even on a
// normally retryable failure, answered with the relay's own classified
// error, never the raw upstream body.

// testIdempotencyKey is the syntactically valid key the gate-open tests
// carry: 24 bytes, every one visible ASCII.
const testIdempotencyKey = "test-idempotency-key-001"

// chatRequestWithKey builds a chat-completions request carrying the given
// Idempotency-Key value; an empty key sends no header at all.
func chatRequestWithKey(key string) *http.Request {
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
	if key != "" {
		request.Header.Set("Idempotency-Key", key)
	}
	return request
}

// TestValidIdempotencyKeyRule pins the deterministic validity rule the gate
// applies, including the shapes a real server's parser cannot deliver (CR/LF,
// NUL, control characters, DEL) and the exact bounds: 1..255 bytes, every
// byte visible ASCII (0x21..0x7E).
func TestValidIdempotencyKeyRule(t *testing.T) {
	valid := []struct {
		name  string
		value string
	}{
		{"one byte", "a"},
		{"the lower bound of visible ASCII", "!"},
		{"the upper bound of visible ASCII", "~"},
		{"255 bytes, at the bound", strings.Repeat("k", 255)},
		{"digits, dashes and dots", "abc-123.456_XYZ"},
	}
	for _, tc := range valid {
		if !validIdempotencyKey(tc.value) {
			t.Fatalf("%q must be valid", tc.name)
		}
	}
	invalid := []struct {
		name  string
		value string
	}{
		{"empty", ""},
		{"256 bytes, one past the bound", strings.Repeat("k", 256)},
		{"space", "test key"},
		{"tab", "test\tkey"},
		{"carriage return", "test\rkey"},
		{"line feed", "test\nkey"},
		{"CRLF injection attempt", "test\r\nX-Injected: 1"},
		{"NUL", "test\x00key"},
		{"control character", "test\x01key"},
		{"DEL", "test\x7fkey"},
		{"non-ASCII", "ключ-001"},
		{"UTF-8 multibyte", "héllo"},
	}
	for _, tc := range invalid {
		if validIdempotencyKey(tc.value) {
			t.Fatalf("%q must be invalid", tc.name)
		}
	}
}

// TestRetryWithoutIdempotencyKeyStaysSingleAttempt: the gate's core case —
// a retryable 5XX with NO Idempotency-Key is a single attempt. The upstream
// is contacted exactly once, the relay answers its own classified error
// naming the gate (never the raw upstream body), and no retry decision
// fires: the budget was never opened, so nothing was spent on it.
func TestRetryWithoutIdempotencyKeyStaysSingleAttempt(t *testing.T) {
	const rawMarker = "raw-upstream-body-must-not-reach-the-client"
	var calls atomic.Int64
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		w.Header().Set("Retry-After", "0")
		w.WriteHeader(http.StatusServiceUnavailable)
		_, _ = w.Write([]byte(`{"error":{"message":"` + rawMarker + `","type":"server_error","code":"internal_error"}}`))
	}))
	defer upstream.Close()

	server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Retry = Retry{MaxRetries: 2}
	})
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, chatRequestWithKey(""))

	if got := calls.Load(); got != 1 {
		t.Fatalf("the upstream was contacted %d times, want exactly 1: no Idempotency-Key means a single attempt", got)
	}
	if recorder.Code != http.StatusBadGateway {
		t.Fatalf("a gate-closed 5xx must be answered with the relay's own 502, got %d: %s", recorder.Code, recorder.Body.String())
	}
	body := recorder.Body.String()
	if strings.Contains(body, rawMarker) {
		t.Fatalf("the raw upstream error body must never reach the client, got %q", body)
	}
	if got := errorField(t, recorder.Body.Bytes(), "code"); got != "upstream_error" {
		t.Fatalf("the gate-closed answer must name the upstream failure, got code %q", got)
	}
	if got := errorField(t, recorder.Body.Bytes(), "type"); got != "server_error" {
		t.Fatalf("a 502 answer must be a server_error, got %q", got)
	}
	message := errorField(t, recorder.Body.Bytes(), "message")
	if !strings.Contains(message, "503") || !strings.Contains(message, "1 attempt") {
		t.Fatalf("the message must name the cause and the single attempt, got %q", message)
	}
	if !strings.Contains(message, "Idempotency-Key") {
		t.Fatalf("the message must name the gate that kept the request single-attempt, got %q", message)
	}
	if got := server.Metrics.UpstreamRetries.Load(); got != 0 {
		t.Fatalf("retries counted = %d, want 0: the gate never opened the retry path", got)
	}
	if got := server.Metrics.RetryExhausted.Load(); got != 1 {
		t.Fatalf("exhausted counted = %d, want 1: the request ends with the relay's own classified error", got)
	}
	if got := server.Metrics.UpstreamErrorResponses.Load(); got != 1 {
		t.Fatalf("error responses counted = %d, want 1 (one attempt)", got)
	}
}

// TestRetryWithValidIdempotencyKeyRetries: the gate-open case — a valid key
// keeps the existing multi-attempt behavior: the retryable 5XX is retried
// inside the budget and the second attempt's answer reaches the client.
func TestRetryWithValidIdempotencyKeyRetries(t *testing.T) {
	var calls atomic.Int64
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if calls.Add(1) == 1 {
			w.Header().Set("Retry-After", "0")
			w.WriteHeader(http.StatusServiceUnavailable)
			_, _ = w.Write([]byte(`{"error":{"message":"upstream","type":"server_error","code":"internal_error"}}`))
			return
		}
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	defer upstream.Close()

	server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Retry = Retry{MaxRetries: 2}
	})
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, chatRequestWithKey(testIdempotencyKey))

	if recorder.Code != http.StatusOK {
		t.Fatalf("the valid key must keep the retry path open, got %d: %s", recorder.Code, recorder.Body.String())
	}
	if recorder.Body.String() != `{"ok":true}` {
		t.Fatalf("the second answer must pass through, got %q", recorder.Body.String())
	}
	if got := calls.Load(); got != 2 {
		t.Fatalf("the upstream was contacted %d times, want exactly 2", got)
	}
	if got := server.Metrics.UpstreamRetries.Load(); got != 1 {
		t.Fatalf("retries counted = %d, want 1", got)
	}
	if got := server.Metrics.RetryExhausted.Load(); got != 0 {
		t.Fatalf("exhausted counted = %d, want 0: the retry succeeded", got)
	}
}

// TestRetryWithInvalidIdempotencyKeyStaysSingleAttempt: every invalid shape
// of the header that a real HTTP server can deliver in a header value —
// over the 255-byte bound, a space, a tab, non-ASCII — is a single attempt,
// exactly like a missing key. CR/LF cannot arrive through a server's own
// parser (it ends the header there), and control characters and DEL are
// refused by Go's own HTTP client before the wire, so those shapes are
// pinned by the validity unit test instead of this behavioral table.
func TestRetryWithInvalidIdempotencyKeyStaysSingleAttempt(t *testing.T) {
	cases := []struct {
		name string
		key  string
	}{
		{"256 bytes, one past the bound", strings.Repeat("k", 256)},
		{"contains a space", "test key with a space"},
		{"contains a tab", "test\tkey"},
		{"contains non-ASCII", "ключ-001"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var calls atomic.Int64
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				calls.Add(1)
				w.Header().Set("Retry-After", "0")
				w.WriteHeader(http.StatusServiceUnavailable)
				_, _ = w.Write([]byte(`{"error":{"message":"upstream","type":"server_error","code":"internal_error"}}`))
			}))
			defer upstream.Close()

			server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
				cfg.Retry = Retry{MaxRetries: 2}
			})
			recorder := httptest.NewRecorder()
			server.ServeHTTP(recorder, chatRequestWithKey(tc.key))

			if got := calls.Load(); got != 1 {
				t.Fatalf("the upstream was contacted %d times, want exactly 1: an invalid key is a single attempt", got)
			}
			if recorder.Code != http.StatusBadGateway {
				t.Fatalf("a gate-closed 5xx must be answered with the relay's own 502, got %d: %s", recorder.Code, recorder.Body.String())
			}
			message := errorField(t, recorder.Body.Bytes(), "message")
			if !strings.Contains(message, "Idempotency-Key") {
				t.Fatalf("the message must name the gate, got %q", message)
			}
			if got := server.Metrics.UpstreamRetries.Load(); got != 0 {
				t.Fatalf("retries counted = %d, want 0", got)
			}
		})
	}
}

// TestIdempotencyKeyTravelsUpstreamByteForByte: the gate reads the header;
// the wire keeps it. A valid key reaches the upstream unchanged on every
// attempt — the flaky upstream sees the exact value on the failed attempt
// and on the retry, never a renamed, rewritten or consumed one (ADR 0003:
// caller parameters are preserved).
func TestIdempotencyKeyTravelsUpstreamByteForByte(t *testing.T) {
	var calls atomic.Int64
	var seen []string
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		seen = append(seen, r.Header.Get("Idempotency-Key"))
		if calls.Add(1) == 1 {
			w.Header().Set("Retry-After", "0")
			w.WriteHeader(http.StatusServiceUnavailable)
			return
		}
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	defer upstream.Close()

	server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Retry = Retry{MaxRetries: 1}
	})
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, chatRequestWithKey(testIdempotencyKey))

	if recorder.Code != http.StatusOK {
		t.Fatalf("the retry must succeed, got %d: %s", recorder.Code, recorder.Body.String())
	}
	if len(seen) != 2 {
		t.Fatalf("the upstream saw %d requests, want 2: %q", len(seen), seen)
	}
	for i, value := range seen {
		if value != testIdempotencyKey {
			t.Fatalf("attempt %d reached the upstream with Idempotency-Key %q, want %q byte for byte", i+1, value, testIdempotencyKey)
		}
	}
}

// TestRetryGateOn429StaysSingleAttempt: the gate covers the whole retry set
// — a 429 with no valid key is a single attempt, answered with the relay's
// own rate-limit shape, never the raw upstream body.
func TestRetryGateOn429StaysSingleAttempt(t *testing.T) {
	const rawMarker = "raw-429-body-must-not-reach-the-client"
	var calls atomic.Int64
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		w.Header().Set("Retry-After", "0")
		w.WriteHeader(http.StatusTooManyRequests)
		_, _ = w.Write([]byte(`{"error":{"message":"` + rawMarker + `","type":"rate_limit_error","code":"rate_limit_exceeded"}}`))
	}))
	defer upstream.Close()

	server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Retry = Retry{MaxRetries: 1}
	})
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, chatRequestWithKey(""))

	if got := calls.Load(); got != 1 {
		t.Fatalf("the upstream was contacted %d times, want exactly 1", got)
	}
	if recorder.Code != http.StatusTooManyRequests {
		t.Fatalf("a gate-closed 429 must be answered with the relay's own 429, got %d: %s", recorder.Code, recorder.Body.String())
	}
	body := recorder.Body.String()
	if strings.Contains(body, rawMarker) {
		t.Fatalf("the raw upstream error body must never reach the client, got %q", body)
	}
	if got := errorField(t, recorder.Body.Bytes(), "code"); got != "upstream_rate_limit" {
		t.Fatalf("the gate-closed 429 must keep the rate-limit code, got %q", got)
	}
	message := errorField(t, recorder.Body.Bytes(), "message")
	if !strings.Contains(message, "429") || !strings.Contains(message, "1 attempt") || !strings.Contains(message, "Idempotency-Key") {
		t.Fatalf("the message must name the cause, the single attempt and the gate, got %q", message)
	}
	if got := server.Metrics.UpstreamRetries.Load(); got != 0 {
		t.Fatalf("retries counted = %d, want 0", got)
	}
	if got := server.Metrics.RetryExhausted.Load(); got != 1 {
		t.Fatalf("exhausted counted = %d, want 1", got)
	}
}

// TestRetryGateTransportFailureStaysSingleAttempt: the gate covers transport
// failures too — a dead upstream with no valid key is one attempt, answered
// with the relay's own classified transport error, and no retry decision
// fires.
func TestRetryGateTransportFailureStaysSingleAttempt(t *testing.T) {
	transport := &flakyTransport{failForever: true}
	server := serverWith(t, nil, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Transport = transport
		cfg.Retry = Retry{MaxRetries: 2}
	})
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, chatRequestWithKey(""))

	if got := transport.calls.Load(); got != 1 {
		t.Fatalf("the upstream was contacted %d times, want exactly 1: no Idempotency-Key means a single attempt", got)
	}
	if recorder.Code != http.StatusBadGateway {
		t.Fatalf("a gate-closed transport failure must be answered with the relay's own 502, got %d", recorder.Code)
	}
	if got := errorField(t, recorder.Body.Bytes(), "code"); got != "upstream_unavailable" {
		t.Fatalf("the transport failure must keep the upstream_unavailable code, got %q", got)
	}
	if got := server.Metrics.UpstreamRetries.Load(); got != 0 {
		t.Fatalf("retries counted = %d, want 0: the gate never opened the retry path", got)
	}
	if got := server.Metrics.RetryExhausted.Load(); got != 1 {
		t.Fatalf("exhausted counted = %d, want 1", got)
	}
}
