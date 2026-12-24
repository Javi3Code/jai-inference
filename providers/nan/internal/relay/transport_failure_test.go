package relay

import (
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"testing"
	"time"

	"github.com/Javi3Code/nan-proxy/internal/gates"
)

// flakyTransport stands in for a connection that dies before the upstream
// answers: the first attempt (or every attempt) fails at the transport level,
// and a later attempt answers. The error is a dial failure the classifier
// reads as connect, never the relay's own header deadline.
type flakyTransport struct {
	calls       atomic.Int64
	failForever bool
}

func (t *flakyTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	if t.calls.Add(1) == 1 && !t.failForever {
		return nil, &net.OpError{Op: "dial", Net: "tcp", Err: syscall.ECONNREFUSED}
	}
	if t.failForever {
		return nil, &net.OpError{Op: "dial", Net: "tcp", Err: syscall.ECONNREFUSED}
	}
	return &http.Response{
		StatusCode: http.StatusOK,
		Header:     http.Header{"Content-Type": []string{"application/json"}},
		Body:       io.NopCloser(strings.NewReader(`{"ok":true}`)),
		Request:    req,
	}, nil
}

// TestTransportFailureIsRetriedThenSucceeds: a connection that dies before
// the upstream answers is retried inside the retry budget exactly like a
// retryable status — the second attempt succeeds, the record carries the
// retries fired and NO upstream_error, and the transport failure of the dead
// attempt is counted once.
func TestTransportFailureIsRetriedThenSucceeds(t *testing.T) {
	logger, path := logIn(t)
	transport := &flakyTransport{}
	server := serverWith(t, nil, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Transport = transport
		cfg.Retry = Retry{MaxRetries: 2}
		cfg.Usage = logger
	})

	recorder := httptest.NewRecorder()
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
	request.Header.Set("Idempotency-Key", testIdempotencyKey)
	server.ServeHTTP(recorder, request)

	if recorder.Code != http.StatusOK {
		t.Fatalf("the re-acquired attempt must succeed, got %d: %s", recorder.Code, recorder.Body.String())
	}
	if recorder.Body.String() != `{"ok":true}` {
		t.Fatalf("the successful answer must arrive unchanged, got %q", recorder.Body.String())
	}
	if got := transport.calls.Load(); got != 2 {
		t.Fatalf("the upstream was contacted %d times, want exactly 2: a dead attempt is retried once", got)
	}
	if got := server.Metrics.UpstreamRetries.Load(); got != 1 {
		t.Fatalf("retries counted = %d, want 1", got)
	}
	if got := server.Metrics.UpstreamTransportFailures.Load(); got != 1 {
		t.Fatalf("transport failures counted = %d, want 1 (the dead attempt)", got)
	}
	record := lastRawRecord(t, path)
	if record["upstream_error"] == true {
		t.Fatalf("a retried-and-succeeded request must not mark upstream_error, got %v", record)
	}
	if got := record["retries"]; got != float64(1) {
		t.Fatalf("record retries = %v, want 1", got)
	}
	if _, present := record["upstream_failure"]; present {
		t.Fatalf("a retried-and-succeeded request is not a transport-failure record: upstream_failure must stay absent, got %v", record["upstream_failure"])
	}
}

// TestHeaderDeadlineFailureIsNotRetried: the relay's own response-header
// deadline stays single-attempt even with the retry budget in force — another
// attempt would triple the caller's wait on an upstream that only needs time.
// The answer keeps today's exact single-attempt wording and the record
// classifies the cause as a timeout.
func TestHeaderDeadlineFailureIsNotRetried(t *testing.T) {
	logger, path := logIn(t)
	release := make(chan struct{})
	var calls atomic.Int64
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		select {
		case <-release:
		case <-r.Context().Done():
		}
	}))
	defer upstream.Close()
	defer close(release)

	// Built without a caller transport: the relay's own default transport is
	// the one that carries the bounded header wait, and a caller-supplied
	// Transport would own its timeout instead.
	target, err := url.Parse(upstream.URL + "/v1")
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	server, err := New(Config{
		Gate:                  enforcing(gates.Limits{}),
		Upstream:              target,
		Budget:                testGuard(t),
		Retry:                 Retry{MaxRetries: 2},
		ResponseHeaderTimeout: 100 * time.Millisecond,
		Usage:                 logger,
	})
	if err != nil {
		t.Fatalf("relay refused a valid configuration: %v", err)
	}

	recorder := httptest.NewRecorder()
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
	request.Header.Set("Idempotency-Key", testIdempotencyKey)
	server.ServeHTTP(recorder, request)

	if got := calls.Load(); got != 1 {
		t.Fatalf("a header-deadline failure must stay single-attempt, the upstream was contacted %d times", got)
	}
	if recorder.Code != http.StatusBadGateway {
		t.Fatalf("the header-deadline failure must be answered with the relay's own 502, got %d", recorder.Code)
	}
	body := recorder.Body.String()
	if !strings.Contains(body, "upstream_unavailable") {
		t.Fatalf("the answer must name the failed upstream, got %q", body)
	}
	if message := errorField(t, recorder.Body.Bytes(), "message"); message != "the upstream provider did not answer" {
		t.Fatalf("a single-attempt failure keeps today's exact message, got %q", message)
	}
	if got := server.Metrics.UpstreamRetries.Load(); got != 0 {
		t.Fatalf("a header deadline is never retried, retries counted = %d, want 0", got)
	}
	if got := server.Metrics.RetryExhausted.Load(); got != 0 {
		t.Fatalf("a header deadline is not a spent budget, exhausted counted = %d, want 0", got)
	}
	record := lastRawRecord(t, path)
	if record["upstream_error"] != true {
		t.Fatalf("the header-deadline record must mark the upstream failure, got %v", record)
	}
	if record["upstream_failure"] != "timeout" {
		t.Fatalf("the header deadline must classify as timeout, got %v", record["upstream_failure"])
	}
	if _, present := record["retries"]; present {
		t.Fatalf("a single-attempt record carries no retries, got %v", record["retries"])
	}
}

// TestTransportBudgetExhaustionNamesTheAttemptCount: with the retry path in
// force and every attempt dead at the transport level, the relay answers its
// own 502 upstream_unavailable naming the attempt count, the record marks the
// upstream failure, carries the retries fired and the classified cause.
func TestTransportBudgetExhaustionNamesTheAttemptCount(t *testing.T) {
	logger, path := logIn(t)
	transport := &flakyTransport{failForever: true}
	server := serverWith(t, nil, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Transport = transport
		cfg.Retry = Retry{MaxRetries: 2}
		cfg.Usage = logger
	})

	recorder := httptest.NewRecorder()
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
	request.Header.Set("Idempotency-Key", testIdempotencyKey)
	server.ServeHTTP(recorder, request)

	if got := transport.calls.Load(); got != 3 {
		t.Fatalf("the upstream was contacted %d times, want exactly 3: two retries per client request", got)
	}
	if recorder.Code != http.StatusBadGateway {
		t.Fatalf("an exhausted transport budget must be answered with the relay's own 502, got %d", recorder.Code)
	}
	if got := errorField(t, recorder.Body.Bytes(), "code"); got != "upstream_unavailable" {
		t.Fatalf("the exhaustion error must keep the upstream_unavailable code, got %q", got)
	}
	message := errorField(t, recorder.Body.Bytes(), "message")
	if !strings.Contains(message, "the upstream provider did not answer after 3 attempts") {
		t.Fatalf("the exhaustion message must name the attempt count, got %q", message)
	}
	if got := server.Metrics.UpstreamRetries.Load(); got != 2 {
		t.Fatalf("retries counted = %d, want 2", got)
	}
	if got := server.Metrics.UpstreamTransportFailures.Load(); got != 3 {
		t.Fatalf("transport failures counted = %d, want 3 (one per attempt)", got)
	}
	if got := server.Metrics.RetryExhausted.Load(); got != 1 {
		t.Fatalf("exhausted counted = %d, want 1", got)
	}
	record := lastRawRecord(t, path)
	if record["upstream_error"] != true {
		t.Fatalf("an exhausted request must mark the upstream failure, got %v", record)
	}
	if got := record["retries"]; got != float64(2) {
		t.Fatalf("record retries = %v, want 2", got)
	}
	if record["upstream_failure"] != "connect" {
		t.Fatalf("a refused dial must classify as connect, got %v", record["upstream_failure"])
	}
}

// TestTransportFailureWithRetriesDisabledKeepsTodayMessage: NAN_PROXY_RETRIES=0
// (the relay's zero-value retry configuration) keeps today's exact behaviour:
// one attempt, the unchanged single-attempt message, no retry counters and no
// exhaustion count. The record still classifies the cause.
func TestTransportFailureWithRetriesDisabledKeepsTodayMessage(t *testing.T) {
	logger, path := logIn(t)
	// Port 1 on the loopback never answers: the transport fails with a real
	// connection refusal.
	dead, err := url.Parse("http://127.0.0.1:1/v1")
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	server, err := New(Config{Gate: enforcing(gates.Limits{}), Upstream: dead, Budget: testGuard(t), Usage: logger})
	if err != nil {
		t.Fatalf("relay refused a valid configuration: %v", err)
	}

	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`)))

	assertErrorShape(t, recorder, http.StatusBadGateway, "upstream_unavailable", "server_error", "the upstream provider did not answer")
	if got := server.Metrics.UpstreamRetries.Load(); got != 0 {
		t.Fatalf("retries counted = %d, want 0 with the retry path disabled", got)
	}
	if got := server.Metrics.RetryExhausted.Load(); got != 0 {
		t.Fatalf("exhausted counted = %d, want 0: no retry budget was in force", got)
	}
	record := lastRawRecord(t, path)
	if record["upstream_error"] != true {
		t.Fatalf("the dead-upstream record must stay marked, got %v", record)
	}
	if record["upstream_failure"] != "connect" {
		t.Fatalf("a real connection refusal must classify as connect, got %v", record["upstream_failure"])
	}
	if _, present := record["retries"]; present {
		t.Fatalf("a disabled retry path carries no retries key, got %v", record["retries"])
	}
}

// TestForwardedErrorRecordCarriesNoUpstreamFailure pins the closed shape of
// upstream_failure: it belongs to transport-failure records only. A forwarded
// error status is upstream distress the record already classifies through
// upstream_error, and the transport cause key stays absent.
func TestForwardedErrorRecordCarriesNoUpstreamFailure(t *testing.T) {
	logger, path := logIn(t)
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusInternalServerError)
		_, _ = w.Write([]byte(`{"error":{"message":"upstream","type":"server_error","code":"internal_error"}}`))
	}))
	defer upstream.Close()

	server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Usage = logger
	})
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`)))

	if recorder.Code != http.StatusInternalServerError {
		t.Fatalf("status must pass through, got %d", recorder.Code)
	}
	record := lastRawRecord(t, path)
	if record["upstream_error"] != true {
		t.Fatalf("a forwarded 500 must mark the upstream failure, got %v", record)
	}
	if _, present := record["upstream_failure"]; present {
		t.Fatalf("a forwarded error status is not a transport failure: upstream_failure must stay absent, got %v", record["upstream_failure"])
	}
}

// TestRetryReAcquireWaitExpiryRecordsTheWholeQueueWait pins the queue-wait
// contract on the retry path: when a retry's re-admission waits and expires,
// the record carries the WHOLE queue wait — the initial admission wait plus
// the re-admission wait — on its upstream-failed record, instead of dropping
// the slice the exhausted re-admission endured.
func TestRetryReAcquireWaitExpiryRecordsTheWholeQueueWait(t *testing.T) {
	logger, path := logIn(t)
	var calls atomic.Int64
	firstDone := make(chan struct{})
	var heldOnce sync.Once
	held := make(chan struct{})
	held2 := make(chan struct{})
	// The blockers release through once-guarded closers: the test body releases
	// B early, and the defers release both whatever the outcome, so a failure
	// partway never leaves a handler blocked behind server.Close().
	var onceB, onceB2 sync.Once
	releaseB := make(chan struct{})
	releaseB2 := make(chan struct{})
	releaseBNow := func() { onceB.Do(func() { close(releaseB) }) }
	releaseB2Now := func() { onceB2.Do(func() { close(releaseB2) }) }
	defer releaseBNow()
	defer releaseB2Now()
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		// A blocking request holds the slot until the test releases it, so the
		// retried request's re-admission finds the bound full. The two blockers
		// wait on their own release channels: a shared one closed early would
		// hand the second blocker an instant exit.
		switch r.Header.Get("X-Test-Block") {
		case "1":
			heldOnce.Do(func() { close(held) })
			<-releaseB
			return
		case "2":
			close(held2)
			<-releaseB2
			return
		}
		if calls.Add(1) == 1 {
			close(firstDone)
			w.Header().Set("Retry-After", "1")
			w.WriteHeader(http.StatusServiceUnavailable)
			return
		}
		t.Errorf("the retry must not bypass the full bound, but a second attempt ran")
	}))
	defer upstream.Close()
	// The release defers are registered after upstream.Close(): LIFO runs them
	// first, so the blockers leave before Close waits for outstanding requests.
	defer releaseBNow()
	defer releaseB2Now()

	server := serverWith(t, upstream, enforcing(gates.Limits{MaxConcurrent: ptr(1), QueueWaitMs: ptr(300)}), func(cfg *Config) {
		cfg.Retry = Retry{MaxRetries: 1}
		cfg.Usage = logger
	})

	// B holds the slot while A queues for its initial admission.
	go func() {
		request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
		request.Header.Set("X-Test-Block", "1")
		server.ServeHTTP(httptest.NewRecorder(), request)
	}()
	<-held

	// A arrives and waits in the queue; a moment later B leaves and A is
	// admitted, so the record's initial wait is small but positive.
	result := make(chan *httptest.ResponseRecorder, 1)
	go func() {
		recorder := httptest.NewRecorder()
		request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
		request.Header.Set("Idempotency-Key", testIdempotencyKey)
		server.ServeHTTP(recorder, request)
		result <- recorder
	}()
	time.Sleep(20 * time.Millisecond)
	releaseBNow()

	// A's first attempt answers 503 with a one-second Retry-After and releases
	// its slot; B2 then holds the bound through A's whole retry window, so A's
	// re-admission waits and expires.
	<-firstDone
	go func() {
		request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
		request.Header.Set("X-Test-Block", "2")
		server.ServeHTTP(httptest.NewRecorder(), request)
	}()
	<-held2

	var recorder *httptest.ResponseRecorder
	select {
	case recorder = <-result:
	case <-time.After(15 * time.Second):
		t.Fatal("the relay never answered the exhausted retry")
	}
	if recorder.Code != http.StatusBadGateway {
		t.Fatalf("the exhausted retry must be answered with the relay's own 502, got %d: %s", recorder.Code, recorder.Body.String())
	}
	message := errorField(t, recorder.Body.Bytes(), "message")
	if !strings.Contains(message, "1 attempt") || !strings.Contains(message, "could not be re-acquired") {
		t.Fatalf("the refused retry must name the attempt count and the admission failure, got %q", message)
	}
	if got := calls.Load(); got != 1 {
		t.Fatalf("the retry must not bypass the full bound, the upstream was contacted %d times", got)
	}
	record := lastRawRecord(t, path)
	if record["upstream_error"] != true {
		t.Fatalf("the exhausted retry must mark the upstream failure, got %v", record)
	}
	if got := record["retries"]; got != float64(1) {
		t.Fatalf("record retries = %v, want 1", got)
	}
	// The whole wait: the initial admission wait (small) plus the re-admission
	// wait (the stated 300 ms window). Before the fix the re-admission slice
	// was dropped and the record carried only the initial wait.
	positive, millis := positiveMillis(record)
	if !positive || millis < 250 {
		t.Fatalf("queue_wait_ms = %v (positive=%v), want at least the re-admission window (250): the record must carry the whole queue wait", millis, positive)
	}
	if got := server.Metrics.RetryExhausted.Load(); got != 1 {
		t.Fatalf("exhausted counted = %d, want 1", got)
	}
	if got := server.globalInFlight(); got != 1 {
		t.Fatalf("the blocking request must still hold the slot, %d held", got)
	}
}

// warnCollector gathers the relay's warn lines so a test can pin that the
// truncation warning fired exactly once. The formatted line is stored, not the
// bare format string, so a test can pin the line's content and keys.
type warnCollector struct {
	mu    sync.Mutex
	lines []string
}

func (c *warnCollector) warn(format string, args ...any) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.lines = append(c.lines, fmt.Sprintf(format, args...))
}

func (c *warnCollector) count() int {
	c.mu.Lock()
	defer c.mu.Unlock()
	return len(c.lines)
}

// collected returns a copy of the gathered lines.
func (c *warnCollector) collected() []string {
	c.mu.Lock()
	defer c.mu.Unlock()
	return append([]string(nil), c.lines...)
}
