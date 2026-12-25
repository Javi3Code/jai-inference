package relay

import (
	"context"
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

// These tests pin the usage record of a request whose caller left before the
// relay answered anything: the three client-exit paths in forward() return
// without ever calling WriteHeader, so the record must not masquerade as an
// answered 200. usage/v1 defines `status` as "the HTTP status the proxy
// answered" (provider-contract §5); when the relay answered no status at all
// the record carries none — absent means absent, never an invented 200. The
// assertions read the raw JSONL line, so an absent key is an absent key.

// roundTripperFunc adapts a function to http.RoundTripper for one test's stand-in transport.
type roundTripperFunc func(*http.Request) (*http.Response, error)

func (f roundTripperFunc) RoundTrip(r *http.Request) (*http.Response, error) { return f(r) }

// blockedRequest is a request the test's upstream handler holds: it names a
// model so its admission counts like any other, and carries the X-Test-Block
// marker the handler switches on.
func blockedRequest(block string) *http.Request {
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
	request.Header.Set("X-Test-Block", block)
	return request
}

// waitForQueued waits until the relay's own queue reports the stated number of
// waiters, so a test's arrival order is observed rather than assumed. The
// bound keeps a genuine failure from hanging the suite.
func waitForQueued(t *testing.T, server *Server, want int) {
	t.Helper()
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		if server.queuedWaiters() == want {
			return
		}
		time.Sleep(2 * time.Millisecond)
	}
	t.Fatalf("timed out waiting for %d queued waiters, saw %d", want, server.queuedWaiters())
}

// TestClientDepartureBeforeAnyAnswerRecordsNoStatus covers the first
// client-exit path: the outbound call fails because the caller's context is
// gone, and forward returns without answering. The record must carry no
// status at all — never the phantom 200 the initialized recorder produced —
// while staying honest elsewhere: no usage seen, no upstream fault marked
// (the caller's departure is not an upstream failure).
func TestClientDepartureBeforeAnyAnswerRecordsNoStatus(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	defer upstream.Close()

	logger, path := logIn(t)
	server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Usage = logger
	})

	// A context already gone when the relay starts: the outbound call fails
	// before the upstream is ever reached, and the handler returns unwritten.
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`)).WithContext(ctx)

	done := make(chan struct{})
	go func() {
		server.ServeHTTP(httptest.NewRecorder(), request)
		close(done)
	}()
	<-done // the record defer ran before ServeHTTP returned

	records := rawRecords(t, path)
	if len(records) != 1 {
		t.Fatalf("got %d records, want exactly 1", len(records))
	}
	record := records[0]
	if _, present := record["status"]; present {
		t.Fatalf("a departure before any answer must not carry an answered status, got %v: %+v", record["status"], record)
	}
	if record["usage_seen"] != false {
		t.Fatalf("usage_seen must stay false (no upstream answer was read), got %v", record["usage_seen"])
	}
	if _, present := record["upstream_error"]; present {
		t.Fatalf("a caller departure is not an upstream fault and must not mark upstream_error: %+v", record)
	}
	if _, present := record["upstream_failure"]; present {
		t.Fatalf("a caller departure carries no transport classification: %+v", record)
	}
	if record["path"] != "/v1/chat/completions" {
		t.Fatalf("the record lost its path: %+v", record)
	}
}

// TestClientDepartureDuringRetryWaitRecordsNoStatus covers the second
// client-exit path: a transport failure opens the retry path, and the caller
// leaves during the retry wait or the re-admission under the gates. The
// departure must be recorded without an answered status, exactly like the
// path before any answer — and the clean 200 the blocker produced beside it
// still records its 200.
//
// The re-admission is made to queue deterministically: blocker B1 holds the
// only slot while A and B2 queue behind it in arrival order; releasing B1
// admits A (first waiter), A's dead first attempt releases the slot which
// synchronously admits B2 (wake runs under the release), so A's re-admission
// always finds the bound full and queues — where the cancellation lands
// inside the wait, never racing a near-zero backoff.
func TestClientDepartureDuringRetryWaitRecordsNoStatus(t *testing.T) {
	held1 := make(chan struct{})
	release1 := make(chan struct{})
	release2 := make(chan struct{})
	var release1Once, release2Once sync.Once
	releaseBlocker1 := func() { release1Once.Do(func() { close(release1) }) }
	releaseBlocker2 := func() { release2Once.Do(func() { close(release2) }) }

	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.Header.Get("X-Test-Block") {
		case "1":
			close(held1)
			<-release1
		case "2":
			<-release2
		}
	}))
	// The blocker releases are registered after upstream.Close so LIFO runs
	// them first: the blocked handlers leave before Close waits the connections.
	defer upstream.Close()
	defer releaseBlocker1()
	defer releaseBlocker2()

	var aAttempts atomic.Int64
	aAttempt1Done := make(chan struct{})
	// A's outbound transport dies at the dial level on the first attempt — the
	// body is never read, so the capture keeps no model prefix — while the
	// blockers travel through the real transport to the upstream handler.
	router := roundTripperFunc(func(req *http.Request) (*http.Response, error) {
		if req.Header.Get("X-Test-Block") != "" {
			return upstream.Client().Transport.RoundTrip(req)
		}
		if aAttempts.Add(1) == 1 {
			close(aAttempt1Done)
			return nil, &net.OpError{Op: "dial", Net: "tcp", Err: syscall.ECONNREFUSED}
		}
		return &http.Response{
			StatusCode: http.StatusOK,
			Header:     http.Header{"Content-Type": []string{"application/json"}},
			Body:       io.NopCloser(strings.NewReader(`{"ok":true}`)),
			Request:    req,
		}, nil
	})

	logger, path := logIn(t)
	server := serverWith(t, upstream, enforcing(gates.Limits{MaxConcurrent: ptr(1), QueueWaitMs: ptr(5000)}), func(cfg *Config) {
		cfg.Transport = router
		cfg.Retry = Retry{MaxRetries: 1}
		cfg.Usage = logger
	})

	ctxA, cancelA := context.WithCancel(context.Background())
	defer cancelA()
	doneB1 := make(chan struct{})
	doneB2 := make(chan struct{})
	doneA := make(chan struct{})
	go func() {
		server.ServeHTTP(httptest.NewRecorder(), blockedRequest("1"))
		close(doneB1)
	}()
	<-held1 // B1 holds the only slot

	go func() {
		request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
		request.Header.Set("Idempotency-Key", testIdempotencyKey)
		server.ServeHTTP(httptest.NewRecorder(), request.WithContext(ctxA))
		close(doneA)
	}()
	waitForQueued(t, server, 1) // A queues behind B1
	go func() {
		server.ServeHTTP(httptest.NewRecorder(), blockedRequest("2"))
		close(doneB2)
	}()
	waitForQueued(t, server, 2) // B2 queues behind A — arrival order observed

	releaseBlocker1()
	<-doneB1 // B1's record is written and its release admitted A
	<-aAttempt1Done
	cancelA() // the caller leaves during the retry wait or the re-admission
	<-doneA   // A's record defer ran before ServeHTTP returned

	if got := aAttempts.Load(); got != 1 {
		t.Fatalf("the departed request must not retry again, the transport saw %d attempts", got)
	}

	records := rawRecords(t, path)
	if len(records) != 2 {
		t.Fatalf("got %d records, want the blocker's clean 200 and the departure", len(records))
	}
	// The sibling path: the blocker was answered 200 and its record keeps 200.
	if records[0]["status"] != float64(http.StatusOK) {
		t.Fatalf("the answered blocker must still record its 200, got %v: %+v", records[0]["status"], records[0])
	}
	departure := records[1]
	if _, present := departure["status"]; present {
		t.Fatalf("a departure during the retry wait must not carry an answered status, got %v: %+v", departure["status"], departure)
	}
	if departure["usage_seen"] != false {
		t.Fatalf("usage_seen must stay false, got %v", departure["usage_seen"])
	}
	if _, present := departure["upstream_error"]; present {
		t.Fatalf("a caller departure is not an upstream fault and must not mark upstream_error: %+v", departure)
	}
	if _, present := departure["upstream_failure"]; present {
		t.Fatalf("a caller departure carries no transport classification: %+v", departure)
	}

	releaseBlocker2()
	<-doneB2
}

// TestClientDepartureDuringStatusRetryWaitRecordsNoStatus covers the third
// client-exit path: the first attempt answers a retryable status, the retry
// path opens, and the caller leaves during the wait. The upstream states a
// one-second Retry-After, so the cancellation lands inside a known wait
// window — no contention, no race. The record carries no answered status.
func TestClientDepartureDuringStatusRetryWaitRecordsNoStatus(t *testing.T) {
	var calls atomic.Int64
	attempt1Done := make(chan struct{})
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if calls.Add(1) == 1 {
			close(attempt1Done)
			w.Header().Set("Retry-After", "1")
			w.WriteHeader(http.StatusServiceUnavailable)
			return
		}
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	defer upstream.Close()

	logger, path := logIn(t)
	server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Retry = Retry{MaxRetries: 1}
		cfg.Usage = logger
	})

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`)).WithContext(ctx)
	request.Header.Set("Idempotency-Key", testIdempotencyKey)

	done := make(chan struct{})
	go func() {
		server.ServeHTTP(httptest.NewRecorder(), request)
		close(done)
	}()
	<-attempt1Done
	cancel() // the caller leaves during the one-second retry wait
	<-done   // the record defer ran before ServeHTTP returned

	if got := calls.Load(); got != 1 {
		t.Fatalf("the departed request must not retry again, the upstream was contacted %d times", got)
	}

	records := rawRecords(t, path)
	if len(records) != 1 {
		t.Fatalf("got %d records, want exactly 1", len(records))
	}
	record := records[0]
	if _, present := record["status"]; present {
		t.Fatalf("a departure during the status retry wait must not carry an answered status, got %v: %+v", record["status"], record)
	}
	if record["usage_seen"] != false {
		t.Fatalf("usage_seen must stay false, got %v", record["usage_seen"])
	}
	if _, present := record["upstream_error"]; present {
		t.Fatalf("a caller departure is not an upstream fault and must not mark upstream_error: %+v", record)
	}
	if _, present := record["upstream_failure"]; present {
		t.Fatalf("a caller departure carries no transport classification: %+v", record)
	}
}

// TestUpstreamTransportFailureRecordKeepsTheAdmissionModel pins the model
// honesty of a dead-upstream record: the outbound call died at the dial, so
// the capture never read the request body — but the relay already knew the
// model from the admission-time peek that chose the model's slot. The record
// carries that model, and keeps the 502 it answered.
func TestUpstreamTransportFailureRecordKeepsTheAdmissionModel(t *testing.T) {
	logger, path := logIn(t)
	// Port 1 on the loopback never answers: the transport fails with a real
	// connection refusal before the request body is ever read.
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
	if recorder.Code != http.StatusBadGateway {
		t.Fatalf("the dead upstream must be answered with the relay's own 502, got %d", recorder.Code)
	}

	record := lastRawRecord(t, path)
	if record["model"] != "glm5.3" {
		t.Fatalf("the record lost the admission-time model the relay already knew, got %v: %+v", record["model"], record)
	}
	if record["status"] != float64(http.StatusBadGateway) {
		t.Fatalf("an answered record keeps the status it answered, got %v", record["status"])
	}
	if record["upstream_error"] != true {
		t.Fatalf("the dead-upstream record must stay marked, got %v", record["upstream_error"])
	}
}

// TestUpstreamFailureWithoutAnyModelOmitsModel keeps the fallback's limit:
// when neither the capture nor the admission peek ever named a model, the
// record omits the key — a dead upstream never turns an unnamed request into
// a named one.
func TestUpstreamFailureWithoutAnyModelOmitsModel(t *testing.T) {
	logger, path := logIn(t)
	dead, err := url.Parse("http://127.0.0.1:1/v1")
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	server, err := New(Config{Gate: enforcing(gates.Limits{}), Upstream: dead, Budget: testGuard(t), Usage: logger})
	if err != nil {
		t.Fatalf("relay refused a valid configuration: %v", err)
	}

	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`)))

	record := lastRawRecord(t, path)
	if _, present := record["model"]; present {
		t.Fatalf("a request that named no model must not gain one from the dead-upstream record: %+v", record)
	}
	if record["status"] != float64(http.StatusBadGateway) {
		t.Fatalf("the record must still carry the answered 502, got %v", record["status"])
	}
}

// TestRetriedAndSucceededRecordKeepsModelAndStatus pins the sibling path of
// the model fallback: when a retry succeeds, the capture read the body on the
// successful attempt and the record carries the model it read, with the 200
// it answered — the admission fallback never overrides what the capture saw.
func TestRetriedAndSucceededRecordKeepsModelAndStatus(t *testing.T) {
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
		t.Fatalf("the re-acquired attempt must succeed, got %d", recorder.Code)
	}
	record := lastRawRecord(t, path)
	if record["model"] != "glm5.3" {
		t.Fatalf("the retried-and-succeeded record must carry the model, got %v: %+v", record["model"], record)
	}
	if record["status"] != float64(http.StatusOK) {
		t.Fatalf("the successful record must carry the 200 it answered, got %v", record["status"])
	}
	if _, present := record["upstream_error"]; present {
		t.Fatalf("a retried-and-succeeded request must not mark upstream_error: %+v", record)
	}
}
