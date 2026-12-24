package relay

import (
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/Javi3Code/nan-proxy/internal/gates"
	"github.com/Javi3Code/nan-proxy/internal/telemetry"
)

// intPtr states a limits number for a test gate.
func intPtr(value int) *int { return &value }

// errorField reads one field of the OpenAI error envelope a recorder wrote.
func errorField(t *testing.T, body []byte, field string) string {
	t.Helper()
	var payload struct {
		Error struct {
			Message string `json:"message"`
			Type    string `json:"type"`
			Code    string `json:"code"`
		} `json:"error"`
	}
	if err := json.Unmarshal(body, &payload); err != nil {
		t.Fatalf("the error body is not JSON: %v (%s)", err, body)
	}
	switch field {
	case "message":
		return payload.Error.Message
	case "type":
		return payload.Error.Type
	case "code":
		return payload.Error.Code
	}
	t.Fatalf("unknown error field %q", field)
	return ""
}

// ---------------------------------------------------------------------------
// S6: transient upstream failures are intercepted before any client byte, and
// an exhausted retry budget is answered with the relay's own classified error,
// never the raw upstream body.

// TestRetryExhaustionAnswersTheRelayClassifiedError: with the retry path in
// force and the upstream answering 503 on every attempt, the relay must not
// forward the upstream status: it retries the bounded budget, then answers
// with its own OpenAI-shaped error naming the cause and the attempt count.
func TestRetryExhaustionAnswersTheRelayClassifiedError(t *testing.T) {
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
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
	request.Header.Set("Idempotency-Key", testIdempotencyKey)
	server.ServeHTTP(recorder, request)

	if got := calls.Load(); got != 3 {
		t.Fatalf("the upstream was contacted %d times, want exactly 3: two retries per client request", got)
	}
	if recorder.Code != http.StatusBadGateway {
		t.Fatalf("an exhausted 5xx must be answered with the relay's own 502, got %d: %s", recorder.Code, recorder.Body.String())
	}
	body := recorder.Body.String()
	if strings.Contains(body, "internal_error") {
		t.Fatalf("the raw upstream error body must never reach the client, got %q", body)
	}
	if got := errorField(t, recorder.Body.Bytes(), "code"); got != "upstream_error" {
		t.Fatalf("the exhaustion error must name the upstream failure, got code %q", got)
	}
	if got := errorField(t, recorder.Body.Bytes(), "type"); got != "server_error" {
		t.Fatalf("a 502 exhaustion answer must be a server_error, got %q", got)
	}
	message := errorField(t, recorder.Body.Bytes(), "message")
	if !strings.Contains(message, "503") || !strings.Contains(message, "3 attempts") {
		t.Fatalf("the exhaustion message must name the cause and the attempt count, got %q", message)
	}
	if got := server.Metrics.UpstreamErrorResponses.Load(); got != 3 {
		t.Fatalf("error responses counted = %d, want 3 (one per attempt)", got)
	}
	if got := server.Metrics.UpstreamRetries.Load(); got != 2 {
		t.Fatalf("retries counted = %d, want 2", got)
	}
	if got := server.Metrics.RetryExhausted.Load(); got != 1 {
		t.Fatalf("exhausted counted = %d, want 1", got)
	}
}

// TestRetryExhaustionOn429AnswersTheRateLimitShape: an exhausted rate limit is
// answered with the relay's own 429 rate-limit shape, still never the raw
// upstream body.
func TestRetryExhaustionOn429AnswersTheRateLimitShape(t *testing.T) {
	var calls atomic.Int64
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		w.Header().Set("Retry-After", "0")
		w.WriteHeader(http.StatusTooManyRequests)
		_, _ = w.Write([]byte(`{"error":{"message":"slow down","type":"rate_limit_error","code":"rate_limit_exceeded"}}`))
	}))
	defer upstream.Close()

	server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Retry = Retry{MaxRetries: 1}
	})
	recorder := httptest.NewRecorder()
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
	request.Header.Set("Idempotency-Key", testIdempotencyKey)
	server.ServeHTTP(recorder, request)

	if got := calls.Load(); got != 2 {
		t.Fatalf("the upstream was contacted %d times, want exactly 2", got)
	}
	if recorder.Code != http.StatusTooManyRequests {
		t.Fatalf("an exhausted 429 must be answered with the relay's own 429, got %d: %s", recorder.Code, recorder.Body.String())
	}
	body := recorder.Body.String()
	if strings.Contains(body, "rate_limit_exceeded") {
		t.Fatalf("the raw upstream error body must never reach the client, got %q", body)
	}
	if got := errorField(t, recorder.Body.Bytes(), "code"); got != "upstream_rate_limit" {
		t.Fatalf("the exhaustion error must name the upstream rate limit, got code %q", got)
	}
	if got := errorField(t, recorder.Body.Bytes(), "type"); got != "rate_limit_error" {
		t.Fatalf("a 429 exhaustion answer must be a rate_limit_error, got %q", got)
	}
	message := errorField(t, recorder.Body.Bytes(), "message")
	if !strings.Contains(message, "429") || !strings.Contains(message, "2 attempts") {
		t.Fatalf("the exhaustion message must name the cause and the attempt count, got %q", message)
	}
	if got := server.Metrics.UpstreamRetries.Load(); got != 1 {
		t.Fatalf("retries counted = %d, want 1", got)
	}
	if got := server.Metrics.RetryExhausted.Load(); got != 1 {
		t.Fatalf("exhausted counted = %d, want 1", got)
	}
}

// TestRetryNeverRetries501And505: 501 and 505 name a permanent defect — the
// server does not implement the request, or does not speak its HTTP version —
// so they are not retryable and keep propagating verbatim like a client error.
func TestRetryNeverRetries501And505(t *testing.T) {
	cases := []struct {
		name   string
		status int
	}{
		{"501 not implemented", http.StatusNotImplemented},
		{"505 http version not supported", http.StatusHTTPVersionNotSupported},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var calls atomic.Int64
			body := `{"error":{"message":"no","type":"server_error","code":"not_implemented"}}`
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				calls.Add(1)
				w.WriteHeader(tc.status)
				_, _ = w.Write([]byte(body))
			}))
			defer upstream.Close()

			server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
				cfg.Retry = Retry{MaxRetries: 1}
			})
			recorder := httptest.NewRecorder()
			request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`))
			request.Header.Set("Idempotency-Key", testIdempotencyKey)
			server.ServeHTTP(recorder, request)

			if recorder.Code != tc.status {
				t.Fatalf("status must pass through, got %d", recorder.Code)
			}
			if recorder.Body.String() != body {
				t.Fatalf("the upstream envelope must not be rewritten, got %q", recorder.Body.String())
			}
			if got := calls.Load(); got != 1 {
				t.Fatalf("a %d must never be retried, the upstream was contacted %d times", tc.status, got)
			}
		})
	}
}

// TestRetryReleasesTheSlotBeforeWaitingAndReAcquiresIt: a retry must not hold
// the concurrency slot across its wait — the attempt releases it, and the next
// attempt re-acquires it under the gates. With maxConcurrent 1, the slot count
// must drop to 0 while the first attempt waits, proving the release.
func TestRetryReleasesTheSlotBeforeWaitingAndReAcquiresIt(t *testing.T) {
	var calls atomic.Int64
	firstDone := make(chan struct{})
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if calls.Add(1) == 1 {
			w.Header().Set("Retry-After", "1")
			w.WriteHeader(http.StatusServiceUnavailable)
			close(firstDone)
			return
		}
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	defer upstream.Close()

	server := serverWith(t, upstream, enforcing(gates.Limits{MaxConcurrent: intPtr(1), QueueWaitMs: intPtr(0)}), func(cfg *Config) {
		cfg.Retry = Retry{MaxRetries: 1}
	})
	result := make(chan *httptest.ResponseRecorder, 1)
	go func() {
		recorder := httptest.NewRecorder()
		request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
		request.Header.Set("Idempotency-Key", testIdempotencyKey)
		server.ServeHTTP(recorder, request)
		result <- recorder
	}()

	<-firstDone
	// The attempt's slot must be released before the wait: the global in-flight
	// count drops to 0 while the upstream's Retry-After window is still ahead.
	deadline := time.Now().Add(5 * time.Second)
	for server.globalInFlight() != 0 {
		if time.Now().After(deadline) {
			t.Fatalf("the retry must release its slot before waiting, but a slot is still held")
		}
		time.Sleep(5 * time.Millisecond)
	}

	recorder := <-result
	if recorder.Code != http.StatusOK {
		t.Fatalf("the re-acquired attempt must succeed, got %d: %s", recorder.Code, recorder.Body.String())
	}
	if got := calls.Load(); got != 2 {
		t.Fatalf("the upstream was contacted %d times, want exactly 2", got)
	}
	if got := server.globalInFlight(); got != 0 {
		t.Fatalf("the slot must be returned after the request, %d still held", got)
	}
}

// TestRetryReAcquiresUnderTheGatesAndRefusesWhenTheBoundIsFull: the retry
// re-enters the admission path instead of bypassing it — when the bound is
// full at re-acquire time (another request holds it and queueWaitMs is 0),
// the retry does not sneak past the gate: the request ends with the relay's
// own classified error naming that the retry could not be re-admitted.
func TestRetryReAcquiresUnderTheGatesAndRefusesWhenTheBoundIsFull(t *testing.T) {
	var calls atomic.Int64
	firstDone := make(chan struct{})
	held := make(chan struct{})
	releaseB := make(chan struct{})
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		// The blocking request carries a marker: it holds the slot until the
		// test releases it, so the first request's retry finds the bound full.
		if r.Header.Get("X-Test-Block") == "1" {
			close(held)
			<-releaseB
			_, _ = w.Write([]byte(`{"ok":true}`))
			return
		}
		if calls.Add(1) == 1 {
			w.Header().Set("Retry-After", "1")
			w.WriteHeader(http.StatusServiceUnavailable)
			close(firstDone)
			return
		}
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	defer upstream.Close()
	defer close(releaseB)

	server := serverWith(t, upstream, enforcing(gates.Limits{MaxConcurrent: intPtr(1), QueueWaitMs: intPtr(0)}), func(cfg *Config) {
		cfg.Retry = Retry{MaxRetries: 1}
	})
	result := make(chan *httptest.ResponseRecorder, 1)
	go func() {
		recorder := httptest.NewRecorder()
		request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
		request.Header.Set("Idempotency-Key", testIdempotencyKey)
		server.ServeHTTP(recorder, request)
		result <- recorder
	}()

	<-firstDone
	deadline := time.Now().Add(5 * time.Second)
	for server.globalInFlight() != 0 {
		if time.Now().After(deadline) {
			t.Fatalf("the retry must release its slot before waiting, but a slot is still held")
		}
		time.Sleep(5 * time.Millisecond)
	}

	// The bound is now free, so the blocking request is admitted and holds it
	// through the first request's retry window.
	go func() {
		recorder := httptest.NewRecorder()
		request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
		request.Header.Set("X-Test-Block", "1")
		server.ServeHTTP(recorder, request)
	}()
	<-held

	recorder := <-result
	if recorder.Code != http.StatusBadGateway {
		t.Fatalf("the refused retry must be answered with the relay's own 502, got %d: %s", recorder.Code, recorder.Body.String())
	}
	if got := errorField(t, recorder.Body.Bytes(), "code"); got != "upstream_error" {
		t.Fatalf("the refused retry must name the upstream failure, got code %q", got)
	}
	message := errorField(t, recorder.Body.Bytes(), "message")
	if !strings.Contains(message, "503") || !strings.Contains(message, "1 attempt") || !strings.Contains(message, "could not be re-acquired") {
		t.Fatalf("the refused retry must name the cause, the attempt count and the admission failure, got %q", message)
	}
	if got := calls.Load(); got != 1 {
		t.Fatalf("the retry must not bypass the full bound, the upstream was contacted %d times", got)
	}
	if got := server.Metrics.RetryExhausted.Load(); got != 1 {
		t.Fatalf("exhausted counted = %d, want 1", got)
	}
	if got := server.globalInFlight(); got != 1 {
		t.Fatalf("the blocking request must still hold the slot, %d held", got)
	}
	// B is released by the deferred close(releaseB); its completion is not
	// part of this test's contract, so the test does not wait for it here.
}

// TestRetryExhaustionRecordsTheAttemptCount: the usage record carries the
// retries fired for the request and marks the upstream failure, so a log
// consumer can tell an exhausted request from a retried-and-succeeded one.
func TestRetryExhaustionRecordsTheAttemptCount(t *testing.T) {
	var calls atomic.Int64
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		w.Header().Set("Retry-After", "0")
		w.WriteHeader(http.StatusServiceUnavailable)
		_, _ = w.Write([]byte(`{"error":{"message":"upstream","type":"server_error","code":"internal_error"}}`))
	}))
	defer upstream.Close()

	path := t.TempDir() + "/usage.jsonl"
	logger, err := telemetry.Open(path, telemetry.DefaultMaxBytes)
	if err != nil {
		t.Fatalf("open failed: %v", err)
	}
	t.Cleanup(func() { _ = logger.Close() })

	target, err := url.Parse(upstream.URL)
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	server, err := New(Config{
		Gate:      enforcing(gates.Limits{}),
		Upstream:  target,
		Transport: upstream.Client().Transport,
		Usage:     logger,
		Budget:    testGuard(t),
		Retry:     Retry{MaxRetries: 2},
	})
	if err != nil {
		t.Fatalf("relay refused a valid configuration: %v", err)
	}
	recorder := httptest.NewRecorder()
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
	request.Header.Set("Idempotency-Key", testIdempotencyKey)
	server.ServeHTTP(recorder, request)

	if recorder.Code != http.StatusBadGateway {
		t.Fatalf("status = %d, want 502", recorder.Code)
	}
	records := readLog(t, path)
	if len(records) != 1 {
		t.Fatalf("got %d records, want exactly 1", len(records))
	}
	record := records[0]
	if got := answeredStatus(t, record); got != http.StatusBadGateway {
		t.Fatalf("record status = %d, want 502", got)
	}
	if !record.UpstreamError {
		t.Fatal("an exhausted request must mark the upstream failure")
	}
	if record.Retries != 2 {
		t.Fatalf("record retries = %d, want 2", record.Retries)
	}
}

// TestUnbufferableRetryableAnswerEndsClassifiedInOneAttempt pins the >1 MiB
// unbufferable retryable-answer path (S11 iv): a request body beyond
// maxRetryBodyBytes cannot be re-wrapped for a second attempt, so the retry
// budget never opens for it — the body is still forwarded byte for byte, but a
// retryable answer to it ends with the relay's own classified error, named as
// a single attempt, and the raw upstream body never reaches the client.
func TestUnbufferableRetryableAnswerEndsClassifiedInOneAttempt(t *testing.T) {
	var calls atomic.Int64
	var received atomic.Int64
	const rawMarker = "raw-upstream-body-must-not-reach-the-client"
	// A request body past the retry bound: the model stays readable in the
	// bounded peek, and the padding pushes the whole body beyond 1 MiB.
	payload := `{"model":"glm5.3","pad":"` + strings.Repeat("x", maxRetryBodyBytes) + `"}`
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		body, _ := io.ReadAll(r.Body)
		received.Store(int64(len(body)))
		w.Header().Set("Retry-After", "0")
		w.WriteHeader(http.StatusServiceUnavailable)
		_, _ = w.Write([]byte(`{"error":{"message":"` + rawMarker + `","type":"server_error","code":"internal_error"}}`))
	}))
	defer upstream.Close()

	server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Retry = Retry{MaxRetries: 2}
	})
	recorder := httptest.NewRecorder()
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(payload))
	request.Header.Set("Idempotency-Key", testIdempotencyKey)
	server.ServeHTTP(recorder, request)

	if got := calls.Load(); got != 1 {
		t.Fatalf("the upstream was contacted %d times, want exactly 1: an unbufferable body is never retried", got)
	}
	if got := received.Load(); got != int64(len(payload)) {
		t.Fatalf("the upstream received %d bytes of a %d-byte body: the unbufferable body must still be forwarded byte for byte",
			got, len(payload))
	}
	if recorder.Code != http.StatusBadGateway {
		t.Fatalf("a retryable answer to an unbufferable body must be answered with the relay's own 502, got %d: %s",
			recorder.Code, recorder.Body.String())
	}
	body := recorder.Body.String()
	if strings.Contains(body, rawMarker) {
		t.Fatalf("the raw upstream error body must never reach the client, got %q", body)
	}
	if got := errorField(t, recorder.Body.Bytes(), "code"); got != "upstream_error" {
		t.Fatalf("the answer must name the upstream failure, got code %q", got)
	}
	if got := errorField(t, recorder.Body.Bytes(), "type"); got != "server_error" {
		t.Fatalf("a 502 answer must be a server_error, got %q", got)
	}
	message := errorField(t, recorder.Body.Bytes(), "message")
	if !strings.Contains(message, "503") || !strings.Contains(message, "1 attempt") {
		t.Fatalf("the message must name the cause and the single attempt, got %q", message)
	}
	if got := server.Metrics.UpstreamErrorResponses.Load(); got != 1 {
		t.Fatalf("error responses counted = %d, want 1 (one attempt)", got)
	}
	if got := server.Metrics.UpstreamRetries.Load(); got != 0 {
		t.Fatalf("retries counted = %d, want 0: an unbufferable body is never retried", got)
	}
	if got := server.Metrics.RetryExhausted.Load(); got != 1 {
		t.Fatalf("exhausted counted = %d, want 1", got)
	}
}
