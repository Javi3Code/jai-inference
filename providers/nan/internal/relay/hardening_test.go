package relay

import (
	"bufio"
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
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

// serverWith builds a relay with a configuration adjustment hook, so a test
// about one dimension never meets another's setup. A nil upstream means the
// test supplies its own Transport and the upstream URL is a placeholder.
func serverWith(t *testing.T, upstream *httptest.Server, gate gates.Gate, adjust func(*Config)) *Server {
	t.Helper()
	target, err := url.Parse("http://127.0.0.1:1/v1")
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	cfg := Config{Gate: gate, Upstream: target, Budget: testGuard(t)}
	if upstream != nil {
		target, err := url.Parse(upstream.URL)
		if err != nil {
			t.Fatalf("bad upstream url: %v", err)
		}
		cfg.Upstream = target
		cfg.Transport = upstream.Client().Transport
	}
	if adjust != nil {
		adjust(&cfg)
	}
	server, err := New(cfg)
	if err != nil {
		t.Fatalf("relay refused a valid configuration: %v", err)
	}
	return server
}

func logIn(t *testing.T) (*telemetry.Logger, string) {
	t.Helper()
	path := filepath.Join(t.TempDir(), "usage.jsonl")
	logger, err := telemetry.Open(path, telemetry.DefaultMaxBytes)
	if err != nil {
		t.Fatalf("open the usage log: %v", err)
	}
	t.Cleanup(func() { logger.Close() })
	return logger, path
}

// ---------------------------------------------------------------------------
// P1-1: the rate-limit key is a fingerprint of the credential, not the address.

func TestRateLimitIsKeyedOnTheCredentialFingerprint(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(`{}`))
	}))
	defer upstream.Close()

	logger, path := logIn(t)
	one := 1
	server := serverWith(t, upstream, enforcing(gates.Limits{RequestsPerMinute: &one, QueueWaitMs: ptr(0)}), func(cfg *Config) {
		cfg.Usage = logger
	})

	call := func(auth string) *httptest.ResponseRecorder {
		request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`))
		if auth != "" {
			request.Header.Set("Authorization", auth)
		}
		recorder := httptest.NewRecorder()
		server.ServeHTTP(recorder, request)
		return recorder
	}

	if code := call("Bearer ALPHA").Code; code != http.StatusOK {
		t.Fatalf("the first call with credential ALPHA is inside the budget, got %d", code)
	}
	if code := call("Bearer ALPHA").Code; code != http.StatusTooManyRequests {
		t.Fatal("a second call with the same credential must be refused: the API meters per key")
	}
	if code := call("Bearer BETA").Code; code != http.StatusOK {
		t.Fatal("a different credential has its own bucket: ALPHA's spend must not meter BETA")
	}

	records := readLog(t, path)
	if len(records) != 3 {
		t.Fatalf("got %d records, want 3", len(records))
	}
	wantAlpha := "cred:" + fingerprint("Bearer ALPHA")
	if records[0].Caller != wantAlpha || records[1].Caller != wantAlpha {
		t.Fatalf("the metering key must be the credential fingerprint %q, got %q and %q", wantAlpha, records[0].Caller, records[1].Caller)
	}
	if records[2].Caller == records[0].Caller {
		t.Fatalf("two credentials must not share a bucket: both keyed %q", records[2].Caller)
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read the usage log: %v", err)
	}
	for _, secret := range []string{"ALPHA", "Bearer ALPHA"} {
		if strings.Contains(string(raw), secret) {
			t.Fatalf("the credential %q was written to the usage log", secret)
		}
	}
}

func fingerprint(auth string) string {
	sum := sha256.Sum256([]byte(auth))
	return hex.EncodeToString(sum[:8])
}

func TestRateLimitFallsBackToTheCallerAddressWithoutACredential(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(`{}`))
	}))
	defer upstream.Close()

	logger, path := logIn(t)
	one := 1
	server := serverWith(t, upstream, enforcing(gates.Limits{RequestsPerMinute: &one, QueueWaitMs: ptr(0)}), func(cfg *Config) {
		cfg.Usage = logger
	})

	call := func() *httptest.ResponseRecorder {
		recorder := httptest.NewRecorder()
		server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`)))
		return recorder
	}
	if code := call().Code; code != http.StatusOK {
		t.Fatalf("the first request is inside the budget, got %d", code)
	}
	if code := call().Code; code != http.StatusTooManyRequests {
		t.Fatal("without a credential the address is the only identity: the second request must be refused")
	}

	records := readLog(t, path)
	if !strings.HasPrefix(records[0].Caller, "ip:") {
		t.Fatalf("a request without a credential must fall back to the address key, got %q", records[0].Caller)
	}
}

// ---------------------------------------------------------------------------
// R12 (phase 3, S5): the per-caller budget key is derived only from the
// Authorization credential. Client-supplied forwarding and correlation
// headers never take part in the derivation: two different credentials get
// independent budgets, and the same credential keeps one budget no matter
// which forwarding headers accompany it.

func TestForwardingHeadersNeverChangeThePerCallerBudget(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(`{}`))
	}))
	defer upstream.Close()

	logger, path := logIn(t)
	one := 1
	server := serverWith(t, upstream, enforcing(gates.Limits{RequestsPerMinute: &one, QueueWaitMs: ptr(0)}), func(cfg *Config) {
		cfg.Usage = logger
	})

	call := func(auth, xff, forwarded, requestID string) *httptest.ResponseRecorder {
		request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`))
		request.Header.Set("Authorization", auth)
		request.Header.Set("X-Forwarded-For", xff)
		request.Header.Set("Forwarded", forwarded)
		request.Header.Set("X-Request-Id", requestID)
		recorder := httptest.NewRecorder()
		server.ServeHTTP(recorder, request)
		return recorder
	}

	// ALPHA spends its single-request budget on the first call.
	if code := call("Bearer ALPHA", "203.0.113.10", "for=203.0.113.11;by=203.0.113.12", "req-aaa").Code; code != http.StatusOK {
		t.Fatalf("the first call with credential ALPHA is inside the budget, got %d", code)
	}
	// The same credential with entirely different forwarding headers must
	// still meet ALPHA's spent budget: the headers take no part in the key.
	if code := call("Bearer ALPHA", "198.51.100.7", "for=198.51.100.8", "req-bbb").Code; code != http.StatusTooManyRequests {
		t.Fatal("a second call with the same credential must share its budget even under different forwarding headers")
	}
	// A different credential has its own budget, again under different headers.
	if code := call("Bearer BETA", "192.0.2.44", "for=192.0.2.45", "req-ccc").Code; code != http.StatusOK {
		t.Fatal("a different credential has its own bucket: ALPHA's spend must not meter BETA")
	}

	records := readLog(t, path)
	if len(records) != 3 {
		t.Fatalf("got %d records, want 3", len(records))
	}
	wantAlpha := "cred:" + fingerprint("Bearer ALPHA")
	wantBeta := "cred:" + fingerprint("Bearer BETA")
	if records[0].Caller != wantAlpha || records[1].Caller != wantAlpha {
		t.Fatalf("the same credential must keep one key across forwarding headers, got %q and %q", records[0].Caller, records[1].Caller)
	}
	if records[2].Caller != wantBeta {
		t.Fatalf("a different credential must get its own key, got %q, want %q", records[2].Caller, wantBeta)
	}
	// S7 (odd/tasks/proxy-scope-observability-bench.md): the correlation
	// header value is recorded — but only as request_id, never as part of the
	// metering key or any other field. The derivation still reads the
	// Authorization header and nothing else.
	if records[0].RequestID != "req-aaa" || records[1].RequestID != "req-bbb" || records[2].RequestID != "req-ccc" {
		t.Fatalf("the correlation value must be recorded as request_id, got %q, %q and %q", records[0].RequestID, records[1].RequestID, records[2].RequestID)
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read the usage log: %v", err)
	}
	for _, leaked := range []string{"203.0.113.10", "203.0.113.11", "203.0.113.12", "198.51.100.7", "198.51.100.8", "192.0.2.44", "192.0.2.45"} {
		if strings.Contains(string(raw), leaked) {
			t.Fatalf("the forwarding value %q reached the usage log: the bucket key must come only from the credential", leaked)
		}
	}
	// Each correlation value appears in the log exactly once — its record's
	// request_id field — and nowhere else.
	for _, requestID := range []string{"req-aaa", "req-bbb", "req-ccc"} {
		if got := strings.Count(string(raw), requestID); got != 1 {
			t.Fatalf("the correlation value %q appears %d times in the log, want exactly 1 (the request_id field)", requestID, got)
		}
	}
}

// ---------------------------------------------------------------------------
// P3-8: a refused request does not spend the caller's rate budget.

// TestACancelledClientFreesItsSlot drives the cancellation path with a context
// cancel and channels: no sleep, and the slot is observed released by the
// next request being admitted.
//
// The hung handler is released by a channel the test controls, not by the
// upstream request context: cancelling a client-side request does not make
// the server's handler observe anything, so waiting on r.Context() there
// would hang the harness, not the relay.
func TestACancelledClientFreesItsSlot(t *testing.T) {
	started := make(chan struct{}, 1)
	hold := make(chan struct{})
	var calls atomic.Int64
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if calls.Add(1) == 1 {
			started <- struct{}{}
			<-hold
			return
		}
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	defer upstream.Close()
	defer close(hold)

	one := 1
	server := serverWith(t, upstream, enforcing(gates.Limits{MaxConcurrent: &one}), nil)

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	firstDone := make(chan struct{})
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`)).WithContext(ctx)
	go func() {
		server.ServeHTTP(httptest.NewRecorder(), request)
		close(firstDone)
	}()
	<-started

	cancel()
	<-firstDone // ServeHTTP returned: the deferred release ran before it did

	probe := httptest.NewRecorder()
	server.ServeHTTP(probe, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`)))
	if probe.Code != http.StatusOK {
		t.Fatalf("a cancelled client must free its slot, the probe got %d", probe.Code)
	}
	if refused := server.Metrics.RejectedBusy.Load(); refused != 0 {
		t.Fatalf("no request must be refused after the cancellation, %d were", refused)
	}
}

func TestARefusedRequestDoesNotConsumeARateToken(t *testing.T) {
	blocked := make(chan struct{})
	started := make(chan struct{}, 1)
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		started <- struct{}{}
		<-blocked
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	defer upstream.Close()

	// closeUp is idempotent: the happy path closes it mid-test, and a failure
	// before that still must not hang the deferred upstream close.
	var closeOnce sync.Once
	closeUp := func() { closeOnce.Do(func() { close(blocked) }) }
	defer closeUp()

	two := 2
	one := 1
	server := serverWith(t, upstream, enforcing(gates.Limits{RequestsPerMinute: &two, MaxConcurrent: &one, QueueWaitMs: ptr(0)}), nil)

	firstDone := make(chan struct{})
	go func() {
		server.ServeHTTP(httptest.NewRecorder(), httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`)))
		close(firstDone)
	}()
	<-started

	refused := httptest.NewRecorder()
	server.ServeHTTP(refused, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`)))
	if refused.Code != http.StatusTooManyRequests {
		t.Fatalf("the second request must be refused while the slot is held, got %d", refused.Code)
	}
	if !strings.Contains(refused.Body.String(), "concurrency_limit") {
		t.Fatalf("the refusal must name the concurrency limit, got %q", refused.Body.String())
	}

	closeUp()
	<-firstDone

	after := httptest.NewRecorder()
	server.ServeHTTP(after, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`)))
	if after.Code != http.StatusOK {
		t.Fatalf("the refused request must not have spent the rate budget: got %d, want 200", after.Code)
	}
}

// ---------------------------------------------------------------------------
// P1-3: the bounded retry path, disabled by default, with one budget per request.

func TestRetryOn429WithRetryAfterRetriesOnceThenSucceeds(t *testing.T) {
	var calls atomic.Int64
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if calls.Add(1) == 1 {
			w.Header().Set("Retry-After", "0")
			w.WriteHeader(http.StatusTooManyRequests)
			_, _ = w.Write([]byte(`{"error":{"message":"slow down","type":"rate_limit_error","code":"rate_limit_exceeded"}}`))
			return
		}
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	defer upstream.Close()

	server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Retry = Retry{MaxRetries: 1}
	})
	recorder := httptest.NewRecorder()
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
	request.Header.Set("Idempotency-Key", testIdempotencyKey)
	server.ServeHTTP(recorder, request)

	if recorder.Code != http.StatusOK {
		t.Fatalf("the retry must succeed, got %d: %s", recorder.Code, recorder.Body.String())
	}
	if recorder.Body.String() != `{"ok":true}` {
		t.Fatalf("the second answer must pass through, got %q", recorder.Body.String())
	}
	if got := calls.Load(); got != 2 {
		t.Fatalf("the upstream was contacted %d times, want exactly 2: one retry budget per client request", got)
	}
}

func TestRetryOn5xxRetriesOnceThenSucceeds(t *testing.T) {
	var calls atomic.Int64
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if calls.Add(1) == 1 {
			w.WriteHeader(http.StatusServiceUnavailable)
			_, _ = w.Write([]byte(`{"error":{"message":"upstream","type":"server_error","code":"internal_error"}}`))
			return
		}
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	defer upstream.Close()

	server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Retry = Retry{MaxRetries: 1}
	})
	recorder := httptest.NewRecorder()
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
	request.Header.Set("Idempotency-Key", testIdempotencyKey)
	server.ServeHTTP(recorder, request)

	if recorder.Code != http.StatusOK {
		t.Fatalf("a 5xx must be retried, got %d: %s", recorder.Code, recorder.Body.String())
	}
	if got := calls.Load(); got != 2 {
		t.Fatalf("the upstream was contacted %d times, want exactly 2", got)
	}
}

func TestRetryNeverRetriesClientStatuses(t *testing.T) {
	cases := []struct {
		name   string
		status int
		code   string
	}{
		{"400 bad request", http.StatusBadRequest, "invalid_request"},
		{"402 insufficient balance", http.StatusPaymentRequired, "insufficient_balance"},
		{"404 model not found", http.StatusNotFound, "model_not_found"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var calls atomic.Int64
			body := `{"error":{"message":"no","type":"invalid_request_error","code":"` + tc.code + `"}}`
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
				t.Fatalf("the upstream error must not be rewritten, got %q", recorder.Body.String())
			}
			if got := calls.Load(); got != 1 {
				t.Fatalf("a %d must never be retried, the upstream was contacted %d times", tc.status, got)
			}
		})
	}
}

func TestRetryDebitsTheBudgetGuardExactlyOnce(t *testing.T) {
	var calls atomic.Int64
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if calls.Add(1) == 1 {
			w.Header().Set("Retry-After", "0")
			w.WriteHeader(http.StatusTooManyRequests)
			_, _ = w.Write([]byte(`{"error":{"message":"slow down","type":"rate_limit_error","code":"rate_limit_exceeded"}}`))
			return
		}
		_, _ = w.Write([]byte(`{"created":1,"data":[{"url":"https://example.invalid/a.png"}]}`))
	}))
	defer upstream.Close()

	guard, statePath := guarding(t, budget.Limits{ImagesPerMonth: 10, CreditsPerDay: 10})
	server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Budget = guard
		cfg.Retry = Retry{MaxRetries: 1}
	})
	recorder := httptest.NewRecorder()
	recorder.Body.Reset()
	request := httptest.NewRequest(http.MethodPost, "/v1/images/generations", strings.NewReader(imageGenerationBody))
	request.Header.Set("Idempotency-Key", testIdempotencyKey)
	server.ServeHTTP(recorder, request)

	if recorder.Code != http.StatusOK {
		t.Fatalf("the retry must succeed, got %d: %s", recorder.Code, recorder.Body.String())
	}
	if got := calls.Load(); got != 2 {
		t.Fatalf("the upstream was contacted %d times, want 2", got)
	}
	if got := budgetState(t, statePath).Images; got != 1 {
		t.Fatalf("a retry must never double-debit the budget: images = %d, want 1", got)
	}
}

func TestRetryDelayHonoursRetryAfterAndCapsIt(t *testing.T) {
	cap := 30 * time.Second
	response := func(header string) *http.Response {
		r := &http.Response{Header: http.Header{}}
		if header != "" {
			r.Header.Set("Retry-After", header)
		}
		return r
	}
	if got := retryDelay(response("0"), 1, cap); got != 0 {
		t.Fatalf("Retry-After: 0 must retry immediately, got %s", got)
	}
	if got := retryDelay(response("5"), 1, cap); got != 5*time.Second {
		t.Fatalf("Retry-After: 5 must be honoured, got %s", got)
	}
	if got := retryDelay(response("3600"), 1, cap); got != cap {
		t.Fatalf("a huge Retry-After must be capped at %s, got %s", cap, got)
	}
	if got := retryDelay(response("Wed, 21 Oct 2015 07:28:00 GMT"), 1, cap); got != 0 {
		t.Fatalf("a past HTTP-date must clamp to zero, got %s", got)
	}
	// No header: capped exponential backoff with jitter, bounded by the cap.
	for attempt := 1; attempt <= 6; attempt++ {
		if got := retryDelay(response(""), attempt, cap); got < 0 || got > retryBackoffMax {
			t.Fatalf("attempt %d: backoff %s must stay within [0, %s]", attempt, got, retryBackoffMax)
		}
	}
}

func TestRetryAfterHeaderIsOmittedUnlessTheWaitExceedsZero(t *testing.T) {
	cases := []struct {
		wait time.Duration
		want string
	}{
		{0, ""},
		{-5 * time.Millisecond, ""},
		{20 * time.Millisecond, "1"},
		{60 * time.Second, "60"},
		{61200 * time.Millisecond, "62"},
	}
	for _, tc := range cases {
		if got := retryAfterHeader(tc.wait); got != tc.want {
			t.Fatalf("retryAfterHeader(%s) = %q, want %q", tc.wait, got, tc.want)
		}
	}
}

// ---------------------------------------------------------------------------
// P2-4: the error envelope type follows the status; the code does not move.

func TestRelayGeneratedErrorsCarryTheTypeForTheirStatus(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(`{}`))
	}))
	defer upstream.Close()

	typeOf := func(recorder *httptest.ResponseRecorder) string {
		var payload struct {
			Error struct {
				Type string `json:"type"`
				Code string `json:"code"`
			} `json:"error"`
		}
		if err := json.Unmarshal(recorder.Body.Bytes(), &payload); err != nil {
			t.Fatalf("the error must be JSON an OpenAI client parses: %v", err)
		}
		return payload.Error.Type
	}

	server := serverWith(t, upstream, enforcing(gates.Limits{RequestsPerMinute: ptr(1), QueueWaitMs: ptr(0)}), nil)

	// 404: an unknown path is a client-side error, not a rate limit.
	unknown := httptest.NewRecorder()
	server.ServeHTTP(unknown, httptest.NewRequest(http.MethodGet, "/v1/admin/keys", nil))
	if unknown.Code != http.StatusNotFound {
		t.Fatalf("status = %d", unknown.Code)
	}
	if got := typeOf(unknown); got != "invalid_request_error" {
		t.Fatalf("a 404 must be invalid_request_error, got %q", got)
	}

	// 429: the rate refusal keeps rate_limit_error and its code.
	rate := httptest.NewRecorder()
	server.ServeHTTP(rate, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`)))
	rate2 := httptest.NewRecorder()
	server.ServeHTTP(rate2, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`)))
	if rate2.Code != http.StatusTooManyRequests {
		t.Fatalf("status = %d", rate2.Code)
	}
	if got := typeOf(rate2); got != "rate_limit_error" {
		t.Fatalf("a 429 must be rate_limit_error, got %q", got)
	}
	var payload struct {
		Error struct {
			Code string `json:"code"`
		} `json:"error"`
	}
	if err := json.Unmarshal(rate2.Body.Bytes(), &payload); err != nil {
		t.Fatalf("parse: %v", err)
	}
	if payload.Error.Code != "rate_limit_exceeded" {
		t.Fatalf("the code must stay rate_limit_exceeded, got %q", payload.Error.Code)
	}
}

func TestRelayGeneratedServerErrorsAreServerErrors(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {}))
	deadURL := upstream.URL
	upstream.Close()

	target, _ := url.Parse(deadURL)
	server, err := New(Config{Gate: enforcing(gates.Limits{}), Upstream: target, Budget: testGuard(t)})
	if err != nil {
		t.Fatalf("build relay: %v", err)
	}
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`)))
	if recorder.Code != http.StatusBadGateway {
		t.Fatalf("status = %d", recorder.Code)
	}
	var payload struct {
		Error struct {
			Type string `json:"type"`
			Code string `json:"code"`
		} `json:"error"`
	}
	if err := json.Unmarshal(recorder.Body.Bytes(), &payload); err != nil {
		t.Fatalf("parse: %v", err)
	}
	if payload.Error.Type != "server_error" {
		t.Fatalf("a 502 must be server_error, got %q", payload.Error.Type)
	}
	if payload.Error.Code != "upstream_unavailable" {
		t.Fatalf("the code must stay upstream_unavailable, got %q", payload.Error.Code)
	}
}

// ---------------------------------------------------------------------------
// P2-5: the new routes pass bytes through and stay gated.

func TestResponsesAndUsageRoutesPassThroughAndStayGated(t *testing.T) {
	var seenBody []byte
	var seenPath string
	blocked := make(chan struct{})
	held := make(chan struct{}, 1)
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		seenPath = r.URL.Path
		seenBody, _ = io.ReadAll(r.Body)
		if seenPath == "/v1/chat/completions" {
			held <- struct{}{}
			<-blocked
		}
		w.WriteHeader(http.StatusCreated)
		_, _ = w.Write([]byte(`{"passthrough":true}`))
	}))
	defer upstream.Close()
	defer close(blocked)

	one := 1
	server := serverWith(t, upstream, enforcing(gates.Limits{MaxConcurrent: &one, QueueWaitMs: ptr(0)}), nil)

	for _, path := range []string{"/v1/responses", "/v1/usage", "/v1/decisions"} {
		body := []byte(`{"model":"glm5.3","reasoning":{"effort":"high"}}`)
		request := httptest.NewRequest(http.MethodPost, path, bytes.NewReader(body))
		recorder := httptest.NewRecorder()
		server.ServeHTTP(recorder, request)
		if recorder.Code != http.StatusCreated {
			t.Fatalf("%s: status must pass through, got %d", path, recorder.Code)
		}
		if seenPath != path {
			t.Fatalf("%s: the upstream received %q", path, seenPath)
		}
		if !bytes.Equal(seenBody, body) {
			t.Fatalf("%s: the body must pass through byte for byte, got %q", path, seenBody)
		}
		if recorder.Body.String() != `{"passthrough":true}` {
			t.Fatalf("%s: the answer must pass through, got %q", path, recorder.Body.String())
		}
	}

	// The routes are metered like every other one: a held slot refuses them.
	go server.ServeHTTP(httptest.NewRecorder(), httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`)))
	<-held
	gated := httptest.NewRecorder()
	server.ServeHTTP(gated, httptest.NewRequest(http.MethodPost, "/v1/responses", strings.NewReader(`{}`)))
	if gated.Code != http.StatusTooManyRequests {
		t.Fatalf("/v1/responses must be gated, got %d", gated.Code)
	}
	if !strings.Contains(gated.Body.String(), "concurrency_limit") {
		t.Fatalf("the refusal must name the concurrency limit, got %q", gated.Body.String())
	}
}

// ---------------------------------------------------------------------------
// P1-2: the uniform per-model cap subdivides the global gate.

func TestPerModelConcurrencyIsolatesModels(t *testing.T) {
	started := make(chan struct{}, 1)
	hold := make(chan struct{})
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		if strings.Contains(string(body), "glm5.3") {
			started <- struct{}{}
			<-hold
		}
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	defer upstream.Close()
	var holdOnce sync.Once
	closeHold := func() { holdOnce.Do(func() { close(hold) }) }
	defer closeHold()

	logger, path := logIn(t)
	four := 4
	one := 1
	gate := enforcing(gates.Limits{MaxConcurrent: &four, MaxConcurrentPerModel: &one, QueueWaitMs: ptr(0)})
	server := serverWith(t, upstream, gate, func(cfg *Config) {
		cfg.Usage = logger
	})

	call := func(model string) *httptest.ResponseRecorder {
		body := `{}`
		if model != "" {
			body = `{"model":"` + model + `"}`
		}
		recorder := httptest.NewRecorder()
		server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(body)))
		return recorder
	}

	firstDone := make(chan struct{})
	go func() {
		server.ServeHTTP(httptest.NewRecorder(), httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`)))
		close(firstDone)
	}()
	<-started

	sameModel := call("glm5.3")
	if sameModel.Code != http.StatusTooManyRequests {
		t.Fatalf("the model's own bucket is spent, the second glm5.3 must be refused, got %d", sameModel.Code)
	}
	if other := call("glm5.4"); other.Code != http.StatusOK {
		t.Fatalf("another model has its own bucket: got %d", other.Code)
	}
	if global := call(""); global.Code != http.StatusOK {
		t.Fatalf("a request naming no model uses the global pool: got %d", global.Code)
	}

	records := readLog(t, path)
	var modelRefusal *telemetry.Record
	for i := range records {
		if records[i].Rejected == "concurrency:glm5.3" {
			modelRefusal = &records[i]
		}
	}
	if modelRefusal == nil {
		t.Fatalf("per-model saturation must be reported in telemetry, records: %+v", records)
	}
	if got := answeredStatus(t, *modelRefusal); got != http.StatusTooManyRequests {
		t.Fatalf("the per-model refusal carries status %d, want 429", got)
	}

	closeHold()
	<-firstDone
}

func TestPerModelCapMustSubdivideTheGlobalGate(t *testing.T) {
	target, _ := url.Parse("http://127.0.0.1:1/v1")
	cases := []struct {
		name   string
		limits gates.Limits
		want   string
	}{
		{"above the global gate", gates.Limits{MaxConcurrent: ptr(2), MaxConcurrentPerModel: ptr(3)}, "above the gate's maxConcurrent 2"},
		{"no global gate stated", gates.Limits{MaxConcurrentPerModel: ptr(1)}, "requires the gate to state maxConcurrent"},
		{"a zero cap", gates.Limits{MaxConcurrent: ptr(4), MaxConcurrentPerModel: ptr(0)}, "must be >= 1"},
		{"a negative cap", gates.Limits{MaxConcurrent: ptr(4), MaxConcurrentPerModel: ptr(-1)}, "must be >= 1"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if _, err := New(Config{Gate: enforcing(tc.limits), Upstream: target, Budget: testGuard(t)}); err == nil {
				t.Fatal("the per-model cap must be refused as a configuration defect")
			} else if !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("the refusal must name the defect (%q), got %q", tc.want, err)
			}
		})
	}
}

// ---------------------------------------------------------------------------
// P3-10: hop-by-hop headers are stripped on the way back.

func TestHopByHopHeadersAreStripped(t *testing.T) {
	src := http.Header{}
	src.Set("X-Provider", "nan")
	src.Set("Keep-Alive", "timeout=5")
	src.Set("Proxy-Authorization", "Bearer hop")
	src.Set("Proxy-Authenticate", "Basic")
	src.Set("TE", "trailers")
	src.Set("Trailer", "Expires")
	src.Set("Upgrade", "http/2")
	src.Set("Connection", "X-Custom-Hop, Keep-Alive")
	src.Set("X-Custom-Hop", "yes")

	dst := http.Header{}
	copyResponseHeaders(dst, src)

	if dst.Get("X-Provider") != "nan" {
		t.Fatal("ordinary headers must come back to the caller")
	}
	for _, name := range []string{"Keep-Alive", "Proxy-Authorization", "Proxy-Authenticate", "TE", "Trailer", "Upgrade", "Connection", "X-Custom-Hop"} {
		if got := dst.Get(name); got != "" {
			t.Fatalf("hop-by-hop header %s must be stripped, got %q", name, got)
		}
	}
}

func TestHopByHopHeadersNeverReachTheCallerThroughTheRelay(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("X-Provider", "nan")
		w.Header().Set("Keep-Alive", "timeout=5")
		w.Header().Set("Connection", "X-Custom-Hop")
		w.Header().Set("X-Custom-Hop", "yes")
		_, _ = w.Write([]byte(`{}`))
	}))
	defer upstream.Close()

	server := serverWith(t, upstream, enforcing(gates.Limits{}), nil)
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`)))

	if recorder.Header().Get("X-Provider") != "nan" {
		t.Fatal("ordinary headers must come back")
	}
	for _, name := range []string{"Keep-Alive", "Connection", "X-Custom-Hop"} {
		if got := recorder.Header().Get(name); got != "" {
			t.Fatalf("%s must not reach the caller, got %q", name, got)
		}
	}
}

// ---------------------------------------------------------------------------
// P2-6: bounded timeouts, and a bounded drain on an early client exit.

type deadlineCapturingTransport struct {
	deadline chan time.Time
}

func (tr *deadlineCapturingTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	deadline, _ := req.Context().Deadline()
	tr.deadline <- deadline
	return &http.Response{
		StatusCode: http.StatusOK,
		Header:     http.Header{},
		Body:       io.NopCloser(strings.NewReader(`{}`)),
		Request:    req,
	}, nil
}

func TestRequestTimeoutAppliesADeadlineOnlyWhenConfigured(t *testing.T) {
	for _, tc := range []struct {
		name         string
		configured   time.Duration
		wantDeadline bool
	}{
		{"configured", 30 * time.Second, true},
		{"unset keeps today's behaviour", 0, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			tr := &deadlineCapturingTransport{deadline: make(chan time.Time, 1)}
			server := serverWith(t, nil, enforcing(gates.Limits{}), func(cfg *Config) {
				cfg.Transport = tr
				cfg.RequestTimeout = tc.configured
			})
			server.ServeHTTP(httptest.NewRecorder(), httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`)))
			deadline := <-tr.deadline
			if tc.wantDeadline {
				if deadline.IsZero() {
					t.Fatal("a configured request timeout must put a deadline on the upstream request")
				}
				if until := time.Until(deadline); until <= 0 || until > 31*time.Second {
					t.Fatalf("the deadline must be roughly the configured timeout, got %s away", until)
				}
			} else if !deadline.IsZero() {
				t.Fatalf("an unset timeout must keep the request undeadlined, got %s", deadline)
			}
		})
	}
}

func TestResponseHeaderTimeoutReachesTheDefaultTransport(t *testing.T) {
	target, _ := url.Parse("http://127.0.0.1:1/v1")
	server, err := New(Config{Gate: enforcing(gates.Limits{}), Upstream: target, Budget: testGuard(t), ResponseHeaderTimeout: 5 * time.Second})
	if err != nil {
		t.Fatalf("build relay: %v", err)
	}
	transport, ok := server.client.Transport.(*http.Transport)
	if !ok {
		t.Fatal("the default transport must be the relay's own")
	}
	if transport.ResponseHeaderTimeout != 5*time.Second {
		t.Fatalf("the configured response-header timeout must bound the default transport, got %s", transport.ResponseHeaderTimeout)
	}
}

type countingBody struct {
	remaining int
	read      int64
}

func (b *countingBody) Read(p []byte) (int, error) {
	if b.remaining <= 0 {
		return 0, io.EOF
	}
	n := min(len(p), b.remaining)
	b.read += int64(n)
	b.remaining -= n
	copy(p, make([]byte, n))
	return n, nil
}

type failingWriter struct{}

func (failingWriter) Header() http.Header       { return http.Header{} }
func (failingWriter) WriteHeader(int)           {}
func (failingWriter) Write([]byte) (int, error) { return 0, errors.New("client went away") }

type staticBodyTransport struct{ body *countingBody }

func (tr staticBodyTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	return &http.Response{
		StatusCode: http.StatusOK,
		Header:     http.Header{},
		Body:       io.NopCloser(tr.body),
		Request:    req,
	}, nil
}

func TestAnEarlyClientExitDrainsABoundedAmount(t *testing.T) {
	body := &countingBody{remaining: 64 * 1024}
	server := serverWith(t, nil, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Transport = staticBodyTransport{body: body}
	})
	server.ServeHTTP(failingWriter{}, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`)))

	// The stream buffer reads one 8 KiB chunk before the write fails, and the
	// drain reads at most maxDrainBytes more: the connection is reusable
	// without holding the whole answer.
	if body.read > int64(8*1024)+maxDrainBytes {
		t.Fatalf("an early exit drained %d bytes, want at most %d", body.read, int64(8*1024)+maxDrainBytes)
	}
	if body.read == 0 {
		t.Fatal("the stream must have read at least the first chunk")
	}
}

// ---------------------------------------------------------------------------
// P2-7: a mid-stream failure is visible, once, without headers or keys.

type interruptingBody struct {
	data []byte
	err  error
}

func (b *interruptingBody) Read(p []byte) (int, error) {
	if len(b.data) > 0 {
		n := copy(p, b.data)
		b.data = b.data[n:]
		return n, nil
	}
	return 0, b.err
}

type interruptingTransport struct{}

func (interruptingTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	return &http.Response{
		StatusCode: http.StatusOK,
		Header:     http.Header{},
		Body:       io.NopCloser(&interruptingBody{data: []byte("data: first\n\n"), err: errors.New("connection reset by peer")}),
		Request:    req,
	}, nil
}

func TestMidStreamFailureIsVisibleWithoutInventingAnErrorFrame(t *testing.T) {
	logger, path := logIn(t)
	var warnLines []string
	var warnMu sync.Mutex
	server := serverWith(t, nil, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Transport = interruptingTransport{}
		cfg.Usage = logger
		cfg.Warn = func(format string, args ...any) {
			warnMu.Lock()
			defer warnMu.Unlock()
			warnLines = append(warnLines, format)
		}
	})

	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`)))

	if recorder.Body.String() != "data: first\n\n" {
		t.Fatalf("the caller must still get the truncated stream, got %q", recorder.Body.String())
	}
	if got := server.Metrics.StreamInterrupted.Load(); got != 1 {
		t.Fatalf("stream interrupts counted = %d, want 1", got)
	}
	warnMu.Lock()
	lines := len(warnLines)
	warnMu.Unlock()
	if lines != 1 {
		t.Fatalf("the failure must be logged exactly once, got %d lines", lines)
	}

	records := readLog(t, path)
	if len(records) != 1 {
		t.Fatalf("got %d records, want 1", len(records))
	}
	if !records[0].StreamInterrupted || !records[0].UpstreamError {
		t.Fatalf("the record must mark the interruption, got %+v", records[0])
	}
	if got := answeredStatus(t, records[0]); got != http.StatusOK {
		t.Fatalf("the headers were already sent as 200, got %d", got)
	}
}

// ---------------------------------------------------------------------------
// The interrupted-stream counter through a real socket: the unit test above
// drives a fake transport, so the code path that counts an interrupted stream
// was never exercised end to end. These two tests abort or disconnect a real
// HTTP connection mid-stream, the way a dead upstream or a departing client
// does, and pin what the counter does in each case.

// abortingUpstream answers with SSE headers and one chunk, then hijacks the
// raw connection and closes it: the peer sees a stream that dies mid-flight,
// with no terminating event and no [DONE], which is what a dead provider
// looks like on the wire.
func abortingUpstream(t *testing.T) *httptest.Server {
	t.Helper()
	return httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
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
}

func TestUpstreamAbortMidStreamIsCountedOnceThroughARealSocket(t *testing.T) {
	logger, path := logIn(t)
	var warnLines []string
	var warnMu sync.Mutex
	upstream := abortingUpstream(t)
	defer upstream.Close()

	server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Usage = logger
		cfg.Warn = func(format string, args ...any) {
			warnMu.Lock()
			defer warnMu.Unlock()
			warnLines = append(warnLines, format)
		}
	})

	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3","stream":true}`)))

	if recorder.Body.String() != "data: first\n\n" {
		t.Fatalf("the caller must see exactly the truncated stream, got %q", recorder.Body.String())
	}
	if got := server.Metrics.StreamInterrupted.Load(); got != 1 {
		t.Fatalf("stream interrupts counted = %d, want exactly 1", got)
	}
	// The interruption is its own fact: the upstream answered (so it is not a
	// transport failure) and the answered status was 200 (so it is not an
	// error response). The failure is visible in this counter, the warn line
	// and the usage record — never reported as a success.
	if got := server.Metrics.UpstreamTransportFailures.Load(); got != 0 {
		t.Fatalf("transport failures = %d, want 0: the upstream did answer", got)
	}
	if got := server.Metrics.UpstreamErrorResponses.Load(); got != 0 {
		t.Fatalf("error responses = %d, want 0: the answered status was 200", got)
	}
	warnMu.Lock()
	lines := len(warnLines)
	warnMu.Unlock()
	if lines != 1 {
		t.Fatalf("the failure must be logged exactly once, got %d lines", lines)
	}
	records := readLog(t, path)
	if len(records) != 1 || !records[0].StreamInterrupted || !records[0].UpstreamError {
		t.Fatalf("the record must mark the interruption exactly once, got %+v", records)
	}
	if got := answeredStatus(t, records[0]); got != http.StatusOK {
		t.Fatalf("the headers were already sent as 200, got %d", got)
	}
}

// TestClientDisconnectWhileUpstreamIdleIsClassifiedAsAClientLeftNotAnInterruption
// pins the contract of the read boundary: a client that leaves while the
// relay waits on an idle upstream read cancels the request context, and the
// body read then fails for a reason other than EOF — but the failure is the
// cancellation becoming visible, not an upstream fault. Only a read failure
// with a live request context counts as nan_proxy_stream_interrupted_total;
// a departure at either boundary is a client left. The departure happened
// before any terminal completion signal, so it moves
// nan_proxy_stream_client_left_total and logs its own departure line — never
// an interruption line. This test is a pin, not an endorsement: it fails if
// the read-failure classifier regresses and a departing client is counted as
// an interruption again.
func TestClientDisconnectWhileUpstreamIdleIsClassifiedAsAClientLeftNotAnInterruption(t *testing.T) {
	logger, path := logIn(t)
	warns := &warnCollector{}

	released := make(chan struct{})
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte("data: first\n\n"))
		if flusher, ok := w.(http.Flusher); ok {
			flusher.Flush()
		}
		// Hold the stream open until the relay cancels the request (the
		// client left) or the test releases it, so Close never hangs.
		select {
		case <-r.Context().Done():
		case <-released:
		}
	}))
	defer close(released)
	defer upstream.Close()

	server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Usage = logger
		cfg.Warn = warns.warn
	})

	// A real listener, because a disconnect only exists on a real connection.
	done := make(chan struct{})
	relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		server.ServeHTTP(w, r)
		close(done)
	}))
	defer relaySrv.Close()

	reqCtx, cancel := context.WithCancel(context.Background())
	defer cancel()
	request, err := http.NewRequestWithContext(reqCtx, http.MethodPost, relaySrv.URL+"/v1/chat/completions", strings.NewReader(`{"model":"glm5.3","stream":true}`))
	if err != nil {
		t.Fatalf("build the client request: %v", err)
	}
	resp, err := http.DefaultClient.Do(request)
	if err != nil {
		t.Fatalf("the relay must answer the streaming request: %v", err)
	}
	defer resp.Body.Close()

	line, err := bufio.NewReader(resp.Body).ReadBytes('\n')
	if err != nil || string(line) != "data: first\n" {
		t.Fatalf("the client must receive the first chunk before leaving, got %q (err %v)", line, err)
	}
	// The client leaves while the relay waits on the idle upstream read.
	cancel()

	select {
	case <-done:
	case <-time.After(15 * time.Second):
		t.Fatal("the relay never finished the request after the client left")
	}

	if got := server.Metrics.StreamInterrupted.Load(); got != 0 {
		t.Fatalf("a departing client counted as an upstream interruption: %d, want 0 — only a read failure with a live request context is an interruption", got)
	}
	if got := server.Metrics.StreamClientLeft.Load(); got != 1 {
		t.Fatalf("client departures counted = %d, want exactly 1: the departure is its own observable, never dropped and never counted as an interruption", got)
	}
	if got := server.Metrics.UpstreamTransportFailures.Load(); got != 0 {
		t.Fatalf("transport failures = %d, want 0: the upstream answered", got)
	}
	if got := server.Metrics.UpstreamErrorResponses.Load(); got != 0 {
		t.Fatalf("error responses = %d, want 0: the answered status was 200", got)
	}
	lines := warns.collected()
	if len(lines) != 1 {
		t.Fatalf("a departure before the terminal completion signal must log exactly one line, got %d: %v", len(lines), lines)
	}
	if !strings.Contains(lines[0], "client departure") || strings.Contains(lines[0], "interrupted") {
		t.Fatalf("the logged line must be the departure, never an interruption: %q", lines[0])
	}
	records := readLog(t, path)
	if len(records) != 1 || records[0].StreamInterrupted || records[0].UpstreamError {
		t.Fatalf("a departing client must not mark the record as an upstream failure, got %+v", records)
	}
}

// ---------------------------------------------------------------------------
// The JSON peek: "n" inside a string value must not over-debit.

func TestAJsonCountInsideAStringValueIsNotDebited(t *testing.T) {
	const jsonType = "application/json"
	cases := []struct {
		name string
		body string
		want int
	}{
		{"escaped n inside the prompt before the real field", `{"model":"flux-1","prompt":"say \"n\":9 first","n":2}`, 2},
		{"escaped n with spaces inside the prompt", `{"prompt":"use \"n\" : 9 later","n":3}`, 3},
		{"escaped n inside the prompt and no real field", `{"prompt":"say \"n\":9 first","model":"flux-1"}`, 1},
		// A lenient body carrying the quotes unescaped: the string-aware scan
		// still reads the real field, not the prompt's words.
		{"literal quotes inside the prompt", `{"prompt":"literal "n":9 broken","n":4}`, 4},
	}
	for _, tc := range cases {
		if got := imageCount(jsonType, []byte(tc.body)); got != tc.want {
			t.Fatalf("%s: imageCount = %d, want %d", tc.name, got, tc.want)
		}
	}
}

// ---------------------------------------------------------------------------
// The slot TTL, driven deterministically instead of by a real sleep.

// TestSlotTtlReleasesAHungUpstream is the S3 case, driven through the relay's
// injected afterTTL hook: when a lease is TTL-reclaimed while its upstream
// request is still in flight, the reclaim must BOTH hand the capacity back AND
// cancel the in-flight request. The upstream handler observes the cancellation
// on its own request context — the reclaim propagates to the upstream, not just
// to the counters.
func TestSlotTtlReleasesAHungUpstream(t *testing.T) {
	started := make(chan struct{}, 1)
	hold := make(chan struct{})
	cancelled := make(chan struct{}, 1)
	var calls atomic.Int64
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if calls.Add(1) == 1 {
			// Read the request body first: that is what arms the server's
			// connection-close detection, so the relay's cancellation becomes
			// visible on r.Context() — exactly what a real upstream handler
			// does with the request it is about to process.
			_, _ = io.ReadAll(r.Body)
			started <- struct{}{}
			select {
			case <-hold:
				return
			case <-r.Context().Done():
				// The relay cancelled the in-flight request: the TTL reclaim
				// reached the upstream, it did not only free the counters.
				select {
				case cancelled <- struct{}{}:
				default:
				}
				return
			}
		}
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	defer upstream.Close()
	var holdOnce sync.Once
	closeHold := func() { holdOnce.Do(func() { close(hold) }) }
	defer closeHold()

	server := serverWith(t, upstream, enforcing(gates.Limits{MaxConcurrent: ptr(1), SlotTTLSecs: ptr(1)}), nil)

	var gotTTL time.Duration
	var releaseSlot func()
	ttlArmed := make(chan struct{}, 1)
	server.afterTTL = func(d time.Duration, release func()) func() {
		gotTTL = d
		releaseSlot = release
		ttlArmed <- struct{}{}
		return func() {}
	}

	firstDone := make(chan struct{})
	go func() {
		server.ServeHTTP(httptest.NewRecorder(), httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`)))
		close(firstDone)
	}()
	<-started
	<-ttlArmed

	if gotTTL != time.Second {
		t.Fatalf("the slot TTL must be the stated 1s, got %s", gotTTL)
	}
	// Fire the TTL by hand: the hung request's lease expires.
	releaseSlot()

	// The reclaim must cancel the in-flight upstream request: the upstream
	// handler observes the cancellation on its own request context.
	select {
	case <-cancelled:
	case <-time.After(10 * time.Second):
		t.Fatal("the TTL reclaim must cancel the in-flight upstream request, but the upstream handler never observed a cancellation")
	}

	// And the capacity is genuinely back: a new request is admitted.
	probe := httptest.NewRecorder()
	server.ServeHTTP(probe, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`)))
	if probe.Code != http.StatusOK {
		t.Fatalf("the slot ttl must hand capacity back, the probe got %d", probe.Code)
	}
	if refused := server.Metrics.RejectedBusy.Load(); refused != 0 {
		t.Fatalf("no request must be refused once the lease expired, %d were", refused)
	}

	closeHold()
	<-firstDone
}

// TestReclaimedGenerationDoesNotCancelASubsequentLease is the generation
// isolation half of S3: a lease reclaimed by the TTL must never cancel a later
// lease that reused the slot. The first request is reclaimed mid-flight; the
// second reuses the slot and runs to a real answer even though the reclaimed
// generation's release fires again; a third request proves every admission
// carries its own working abort, so the aborts are per generation and not a
// single shared handle a stale reclaim could reach.
func TestReclaimedGenerationDoesNotCancelASubsequentLease(t *testing.T) {
	startedA := make(chan struct{}, 1)
	startedB := make(chan struct{}, 1)
	startedC := make(chan struct{}, 1)
	holdA := make(chan struct{})
	holdB := make(chan struct{})
	holdC := make(chan struct{})
	cancelledA := make(chan struct{}, 1)
	cancelledC := make(chan struct{}, 1)
	var calls atomic.Int64
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		signal := func(ch chan struct{}) {
			select {
			case ch <- struct{}{}:
			default:
			}
		}
		// Reading the request body arms the server's connection-close
		// detection, so a cancellation by the relay is visible on r.Context()
		// — what every real upstream handler does with its request.
		_, _ = io.ReadAll(r.Body)
		switch calls.Add(1) {
		case 1:
			signal(startedA)
			select {
			case <-holdA:
			case <-r.Context().Done():
				signal(cancelledA)
			}
		case 2:
			signal(startedB)
			select {
			case <-holdB:
				_, _ = w.Write([]byte(`{"ok":true}`))
			case <-r.Context().Done():
				// B must never be cancelled by the reclaimed generation; if it
				// is, the body check below fails because nothing is written.
				return
			}
		default:
			signal(startedC)
			select {
			case <-holdC:
			case <-r.Context().Done():
				signal(cancelledC)
			}
		}
	}))
	defer upstream.Close()
	// Each hold channel is closed at most once, whether the test releases it
	// mid-run or the deferred cleanup does, so an explicit release and the
	// cleanup never double-close.
	var onceA, onceB, onceC sync.Once
	closeA := func() { onceA.Do(func() { close(holdA) }) }
	closeB := func() { onceB.Do(func() { close(holdB) }) }
	closeC := func() { onceC.Do(func() { close(holdC) }) }
	defer func() { closeA(); closeB(); closeC() }()

	server := serverWith(t, upstream, enforcing(gates.Limits{MaxConcurrent: ptr(1), SlotTTLSecs: ptr(1)}), nil)

	leases := make(chan func(), 4)
	server.afterTTL = func(d time.Duration, release func()) func() {
		leases <- release
		return func() {}
	}

	// A holds the only slot and hangs; its lease is then reclaimed.
	aDone := make(chan struct{})
	go func() {
		server.ServeHTTP(httptest.NewRecorder(), httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`)))
		close(aDone)
	}()
	<-startedA
	leaseA := <-leases
	leaseA()
	select {
	case <-cancelledA:
	case <-time.After(10 * time.Second):
		t.Fatal("the TTL reclaim must cancel the in-flight upstream request")
	}
	<-aDone
	if held := server.globalInFlight(); held != 0 {
		t.Fatalf("the reclaimed lease must return its token, %d still held", held)
	}

	// B reuses the reclaimed slot and hangs. Firing the reclaimed generation's
	// release again must not reach B: B holds a different generation.
	bRecorder := httptest.NewRecorder()
	bDone := make(chan struct{})
	go func() {
		server.ServeHTTP(bRecorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`)))
		close(bDone)
	}()
	<-startedB
	<-leases // drain B's lease so the FIFO order stays aligned with C's
	leaseA() // the reclaimed generation fires again: idempotent, and it must not touch B
	closeB()
	<-bDone
	if bRecorder.Code != http.StatusOK || bRecorder.Body.String() != `{"ok":true}` {
		t.Fatalf("the reclaimed generation must not cancel the subsequent lease: B got %d %q", bRecorder.Code, bRecorder.Body.String())
	}

	// C proves every admission carries its own working abort: C's own reclaim
	// cancels C, so the aborts are per generation, not one shared handle.
	cDone := make(chan struct{})
	go func() {
		server.ServeHTTP(httptest.NewRecorder(), httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`)))
		close(cDone)
	}()
	<-startedC
	leaseC := <-leases
	leaseC()
	select {
	case <-cancelledC:
	case <-time.After(10 * time.Second):
		t.Fatal("the subsequent lease must carry its own working abort: its reclaim must cancel it")
	}
	<-cDone
}

func TestNoSlotTtlIsScheduledWhenTheGateStatesNone(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(`{}`))
	}))
	defer upstream.Close()

	server := serverWith(t, upstream, enforcing(gates.Limits{MaxConcurrent: ptr(1)}), nil)
	server.afterTTL = func(d time.Duration, release func()) func() {
		t.Fatalf("a gate without slotTtlSecs must not arm a TTL timer, got %s", d)
		return func() {}
	}
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`)))
	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d", recorder.Code)
	}
}

// ---------------------------------------------------------------------------
// Upstream error passthrough: the envelope and its code are never rewritten.

func TestUpstreamErrorEnvelopesPassThroughUnrewritten(t *testing.T) {
	cases := []struct {
		name   string
		status int
		body   string
	}{
		{"429 rate limit", http.StatusTooManyRequests, `{"error":{"message":"rate limit exceeded","type":"rate_limit_error","code":"rate_limit_exceeded"}}`},
		{"402 insufficient balance", http.StatusPaymentRequired, `{"error":{"message":"insufficient balance","type":"invalid_request_error","code":"insufficient_balance"}}`},
		{"402 monthly cap", http.StatusPaymentRequired, `{"error":{"message":"monthly cap reached","type":"invalid_request_error","code":"monthly_cap_reached"}}`},
		{"404 model not found", http.StatusNotFound, `{"error":{"message":"model not found","type":"invalid_request_error","code":"model_not_found"}}`},
		{"5xx server error", http.StatusBadGateway, `{"error":{"message":"upstream","type":"server_error","code":"internal_error"}}`},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				w.WriteHeader(tc.status)
				_, _ = w.Write([]byte(tc.body))
			}))
			defer upstream.Close()

			server := serverWith(t, upstream, enforcing(gates.Limits{}), nil)
			recorder := httptest.NewRecorder()
			server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`)))

			if recorder.Code != tc.status {
				t.Fatalf("status must pass through, got %d", recorder.Code)
			}
			if recorder.Body.String() != tc.body {
				t.Fatalf("the upstream envelope must not be rewritten:\n got %s\nwant %s", recorder.Body.String(), tc.body)
			}
		})
	}
}

// ---------------------------------------------------------------------------
// The upstream counter contract: a transport failure and an error response
// are two different facts, counted by two different counters, and neither
// counter may stand in for the other.

func TestUpstream500CountsAnErrorResponseAndNoTransportFailure(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusInternalServerError)
		_, _ = w.Write([]byte(`{"error":{"message":"upstream","type":"server_error","code":"internal_error"}}`))
	}))
	defer upstream.Close()

	server := serverWith(t, upstream, enforcing(gates.Limits{}), nil)
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`)))

	if recorder.Code != http.StatusInternalServerError {
		t.Fatalf("status must pass through, got %d", recorder.Code)
	}
	if got := server.Metrics.UpstreamErrorResponses.Load(); got != 1 {
		t.Fatalf("error responses counted = %d, want 1", got)
	}
	if got := server.Metrics.UpstreamTransportFailures.Load(); got != 0 {
		t.Fatalf("an answered 500 is not a transport failure, counted = %d, want 0", got)
	}
}

func TestUpstream429CountsAnErrorResponseAndNoTransportFailure(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusTooManyRequests)
		_, _ = w.Write([]byte(`{"error":{"message":"rate limit exceeded","type":"rate_limit_error","code":"rate_limit_exceeded"}}`))
	}))
	defer upstream.Close()

	server := serverWith(t, upstream, enforcing(gates.Limits{}), nil)
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`)))

	if recorder.Code != http.StatusTooManyRequests {
		t.Fatalf("status must pass through, got %d", recorder.Code)
	}
	if got := server.Metrics.UpstreamErrorResponses.Load(); got != 1 {
		t.Fatalf("error responses counted = %d, want 1", got)
	}
	if got := server.Metrics.UpstreamTransportFailures.Load(); got != 0 {
		t.Fatalf("an answered 429 is not a transport failure, counted = %d, want 0", got)
	}
}

func TestTerminalStatusesCountNeitherUpstreamCounter(t *testing.T) {
	// 402 and 404 are terminal by design: the provider has given a final
	// answer, so neither counter may fire for them.
	cases := []struct {
		name   string
		status int
	}{
		{"402 insufficient balance", http.StatusPaymentRequired},
		{"404 model not found", http.StatusNotFound},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				w.WriteHeader(tc.status)
				_, _ = w.Write([]byte(`{"error":{"message":"terminal","type":"invalid_request_error","code":"terminal"}}`))
			}))
			defer upstream.Close()

			server := serverWith(t, upstream, enforcing(gates.Limits{}), nil)
			recorder := httptest.NewRecorder()
			server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`)))

			if recorder.Code != tc.status {
				t.Fatalf("status must pass through, got %d", recorder.Code)
			}
			if got := server.Metrics.UpstreamErrorResponses.Load(); got != 0 {
				t.Fatalf("%s must not count as an error response, counted = %d", tc.name, got)
			}
			if got := server.Metrics.UpstreamTransportFailures.Load(); got != 0 {
				t.Fatalf("%s must not count as a transport failure, counted = %d", tc.name, got)
			}
		})
	}
}

func TestUnreachableUpstreamCountsATransportFailureOnly(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {}))
	target, _ := url.Parse(upstream.URL)
	upstream.Close() // nothing is listening now

	server, err := New(Config{Gate: enforcing(gates.Limits{}), Upstream: target, Budget: testGuard(t)})
	if err != nil {
		t.Fatalf("build relay: %v", err)
	}
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`)))

	if recorder.Code != http.StatusBadGateway {
		t.Fatalf("a dead upstream must surface as 502, got %d", recorder.Code)
	}
	if got := server.Metrics.UpstreamTransportFailures.Load(); got != 1 {
		t.Fatalf("transport failures counted = %d, want 1", got)
	}
	if got := server.Metrics.UpstreamErrorResponses.Load(); got != 0 {
		t.Fatalf("a transport failure produced no upstream response, error responses counted = %d, want 0", got)
	}
}

func TestRetriesCountEveryErrorResponseAttempt(t *testing.T) {
	// The response counter counts responses, not client requests: with one
	// retry and an upstream that answers 500 twice, two error responses
	// arrived and both are counted.
	var calls atomic.Int64
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		w.WriteHeader(http.StatusInternalServerError)
		_, _ = w.Write([]byte(`{"error":{"message":"upstream","type":"server_error","code":"internal_error"}}`))
	}))
	defer upstream.Close()

	server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Retry = Retry{MaxRetries: 1}
	})
	recorder := httptest.NewRecorder()
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
	request.Header.Set("Idempotency-Key", testIdempotencyKey)
	server.ServeHTTP(recorder, request)

	// The retry budget is spent: the relay answers with its own classified
	// error, never the raw upstream body (S6).
	if recorder.Code != http.StatusBadGateway {
		t.Fatalf("an exhausted retry must be answered with the relay's own 502, got %d", recorder.Code)
	}
	if got := calls.Load(); got != 2 {
		t.Fatalf("the upstream was contacted %d times, want exactly 2", got)
	}
	if got := server.Metrics.UpstreamErrorResponses.Load(); got != 2 {
		t.Fatalf("error responses counted = %d, want 2 (one per attempt)", got)
	}
	if got := server.Metrics.UpstreamTransportFailures.Load(); got != 0 {
		t.Fatalf("an answered 500 is not a transport failure, counted = %d, want 0", got)
	}
}
