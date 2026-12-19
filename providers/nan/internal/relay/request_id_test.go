package relay

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"regexp"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/Javi3Code/nan-proxy/internal/gates"
)

// S7 (odd/tasks/proxy-scope-observability-bench.md): the three additive
// usage-record fields — request_id on every record, queue_wait_ms on records
// of requests that waited, and model on refusal records when the admission
// path read one — plus the X-Request-Id response header on every answer the
// relay gives. Every existing field, refusal status, refusal body, Retry-After
// and slot accounting stays unchanged.
//
// The assertions read the raw usage-log keys and the recorder headers: the
// omission rules (queue_wait_ms and model absent when never read) are
// observable only as key absence, never as a zero value.

// generatedRequestIDPattern is the shape of a relay-generated id: 16 lowercase
// hex characters.
var generatedRequestIDPattern = regexp.MustCompile(`^[0-9a-f]{16}$`)

// headerCapturingUpstream is an httptest upstream that keeps the request
// headers it received, so a test can pin what — and what never — travels
// upstream.
type headerCapturingUpstream struct {
	server *httptest.Server

	mu      sync.Mutex
	headers http.Header
}

func newHeaderCapturingUpstream(t *testing.T) *headerCapturingUpstream {
	t.Helper()
	upstream := &headerCapturingUpstream{}
	upstream.server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		upstream.mu.Lock()
		upstream.headers = r.Header.Clone()
		upstream.mu.Unlock()
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	t.Cleanup(upstream.server.Close)
	return upstream
}

// seen returns a clone of the headers the upstream received.
func (u *headerCapturingUpstream) seen() http.Header {
	u.mu.Lock()
	defer u.mu.Unlock()
	return u.headers.Clone()
}

// rawRecords returns the usage log's lines as raw key maps: the omission
// rules are pinable only as key absence.
func rawRecords(t *testing.T, path string) []map[string]any {
	t.Helper()
	rawBytes, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("usage log is unreadable: %v", err)
	}
	var records []map[string]any
	for _, line := range strings.Split(strings.TrimSpace(string(rawBytes)), "\n") {
		if line == "" {
			continue
		}
		var record map[string]any
		if err := json.Unmarshal([]byte(line), &record); err != nil {
			t.Fatalf("usage log line is not JSON: %v", err)
		}
		records = append(records, record)
	}
	return records
}

// lastRawRecord returns the record the given request produced.
func lastRawRecord(t *testing.T, path string) map[string]any {
	t.Helper()
	records := rawRecords(t, path)
	if len(records) == 0 {
		t.Fatal("the usage log holds no record")
	}
	return records[len(records)-1]
}

// positiveMillis reports whether a raw record carries a positive
// queue_wait_ms.
func positiveMillis(record map[string]any) (bool, float64) {
	value, present := record["queue_wait_ms"]
	if !present {
		return false, 0
	}
	number, ok := value.(float64)
	if !ok {
		return false, 0
	}
	return number > 0, number
}

// assertErrorShape pins the exact OpenAI-shaped error body a refusal or relay
// error carries: status, code, type and message.
func assertErrorShape(t *testing.T, recorder *httptest.ResponseRecorder, status int, code, errorType, message string) {
	t.Helper()
	if recorder.Code != status {
		t.Fatalf("status must be %d, got %d: %s", status, recorder.Code, recorder.Body.String())
	}
	var payload struct {
		Error struct {
			Message string `json:"message"`
			Type    string `json:"type"`
			Code    string `json:"code"`
		} `json:"error"`
	}
	if err := json.Unmarshal(recorder.Body.Bytes(), &payload); err != nil {
		t.Fatalf("the error body is not JSON: %v: %s", err, recorder.Body.String())
	}
	if payload.Error.Code != code {
		t.Fatalf("error code must be %q, got %q", code, payload.Error.Code)
	}
	if payload.Error.Type != errorType {
		t.Fatalf("error type must be %q, got %q", errorType, payload.Error.Type)
	}
	if payload.Error.Message != message {
		t.Fatalf("error message must be %q, got %q", message, payload.Error.Message)
	}
}

// S7 case 1: a forwarded request with no inbound id carries a generated
// request_id on its record and answers the X-Request-Id header with the same
// value.
func TestForwardedRecordCarriesAGeneratedRequestIdOnTheWire(t *testing.T) {
	upstream := newHeaderCapturingUpstream(t)
	logger, path := logIn(t)
	server := serverWith(t, upstream.server, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Usage = logger
	})

	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"gemma4"}`)))

	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200: %s", recorder.Code, recorder.Body.String())
	}
	header := recorder.Header().Get("X-Request-Id")
	if !generatedRequestIDPattern.MatchString(header) {
		t.Fatalf("the answer must carry a generated 16-lowercase-hex X-Request-Id, got %q", header)
	}
	record := lastRawRecord(t, path)
	if got, present := record["request_id"]; !present || got != header {
		t.Fatalf("the record must carry the same request_id (%v, present=%v), want %q", got, present, header)
	}
}

// S7 case 2: an inbound X-Request-Id of 1..128 [A-Za-z0-9._-] characters is
// reused as received on the record and on the answer.
func TestInboundValidRequestIdIsReused(t *testing.T) {
	upstream := newHeaderCapturingUpstream(t)
	logger, path := logIn(t)
	server := serverWith(t, upstream.server, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Usage = logger
	})

	recorder := httptest.NewRecorder()
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"gemma4"}`))
	request.Header.Set("X-Request-Id", "req-abc_123.456-XYZ")
	server.ServeHTTP(recorder, request)

	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200: %s", recorder.Code, recorder.Body.String())
	}
	if got := recorder.Header().Get("X-Request-Id"); got != "req-abc_123.456-XYZ" {
		t.Fatalf("the answer must reuse the inbound id, got %q", got)
	}
	record := lastRawRecord(t, path)
	if got := record["request_id"]; got != "req-abc_123.456-XYZ" {
		t.Fatalf("the record must reuse the inbound id, got %v", got)
	}
}

// S7 case 3: an inbound id that is not 1..128 characters of
// [A-Za-z0-9._-] is replaced by a generated one — on the answer and on the
// record — and two generated ids differ.
func TestInvalidRequestIdIsReplacedByAGeneratedOne(t *testing.T) {
	cases := []struct {
		name  string
		value string
	}{
		{"an id with other characters", "req id!"},
		{"an id of 129 characters", strings.Repeat("a", 129)},
		{"an empty id", ""},
		{"no id at all", "\x00absent"}, // sentinel: the header is never set
	}
	for _, testCase := range cases {
		t.Run(testCase.name, func(t *testing.T) {
			upstream := newHeaderCapturingUpstream(t)
			logger, path := logIn(t)
			server := serverWith(t, upstream.server, enforcing(gates.Limits{}), func(cfg *Config) {
				cfg.Usage = logger
			})

			recorder := httptest.NewRecorder()
			request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"gemma4"}`))
			if testCase.value != "\x00absent" {
				request.Header.Set("X-Request-Id", testCase.value)
			}
			server.ServeHTTP(recorder, request)

			header := recorder.Header().Get("X-Request-Id")
			if !generatedRequestIDPattern.MatchString(header) {
				t.Fatalf("the answer must carry a generated id, got %q", header)
			}
			record := lastRawRecord(t, path)
			if got := record["request_id"]; got != header {
				t.Fatalf("the record must carry the generated id, got %v, want %q", got, header)
			}
		})
	}

	// Two generated ids differ: the generator is not a constant.
	first := httptest.NewRecorder()
	second := httptest.NewRecorder()
	server := serverWith(t, newHeaderCapturingUpstream(t).server, enforcing(gates.Limits{}), nil)
	server.ServeHTTP(first, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"gemma4"}`)))
	server.ServeHTTP(second, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"gemma4"}`)))
	if got := first.Header().Get("X-Request-Id"); !generatedRequestIDPattern.MatchString(got) {
		t.Fatalf("first id = %q, want a generated one", got)
	}
	if first.Header().Get("X-Request-Id") == second.Header().Get("X-Request-Id") {
		t.Fatal("two generated ids must differ")
	}
}

// S7 case 4: a GENERATED id never travels upstream — the outbound request
// keeps carrying only the caller's own headers — while a caller-supplied valid
// id does travel, because it already arrives in the caller's headers.
func TestGeneratedRequestIdNeverTravelsUpstream(t *testing.T) {
	upstream := newHeaderCapturingUpstream(t)
	server := serverWith(t, upstream.server, enforcing(gates.Limits{}), nil)

	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"gemma4"}`)))
	generated := recorder.Header().Get("X-Request-Id")
	if !generatedRequestIDPattern.MatchString(generated) {
		t.Fatalf("the answer must carry a generated id, got %q", generated)
	}
	for name, values := range upstream.seen() {
		for _, value := range values {
			if value == generated || strings.Contains(value, generated) {
				t.Fatalf("the generated id %q traveled upstream in header %s", generated, name)
			}
		}
	}
	if got := upstream.seen().Get("X-Request-Id"); got != "" {
		t.Fatalf("the upstream must see no X-Request-Id the relay invented, got %q", got)
	}

	// A valid inbound id travels: it is the caller's own header, copied as today.
	recorder = httptest.NewRecorder()
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"gemma4"}`))
	request.Header.Set("X-Request-Id", "caller-id_1")
	server.ServeHTTP(recorder, request)
	if got := upstream.seen().Get("X-Request-Id"); got != "caller-id_1" {
		t.Fatalf("the caller's own valid id must travel upstream as the caller sent it, got %q", got)
	}
}

// S7 case 5: queue_wait_ms is present and positive on a queued admission and
// absent on an instant one.
func TestQueuedAdmissionRecordsQueueWaitMillis(t *testing.T) {
	barrier := newSlotBarrier(t)
	one := 1
	gate := enforcing(gates.Limits{MaxConcurrent: &one})
	logger, path := logIn(t)
	server := serverWith(t, barrier.server, gate, func(cfg *Config) {
		cfg.Usage = logger
	})

	holdSlot(t, server, barrier, `{"model":"gemma4"}`)
	waiterCh, waiterDone := startRequest(server, context.Background(), `{"model":"gemma4"}`)
	waitUntil(t, "the request to queue", 3*time.Second, func() bool {
		return server.queuedWaiters() == 1
	})

	barrier.unblock()
	recorder := receiveRecorder(t, waiterCh, "the queued request to be admitted")
	if recorder.Code != http.StatusOK {
		t.Fatalf("the queued request must be admitted, got %d: %s", recorder.Code, recorder.Body.String())
	}
	<-waiterDone
	record := lastRawRecord(t, path)
	present, millis := positiveMillis(record)
	if !present {
		t.Fatalf("a queued admission must record queue_wait_ms, keys: %v", record)
	}
	if record["request_id"] != recorder.Header().Get("X-Request-Id") {
		t.Fatalf("the record's request_id (%v) must match the answer's header (%q)", record["request_id"], recorder.Header().Get("X-Request-Id"))
	}
	_ = millis

	// An instant admission never waited: the key is absent, never zero.
	instantUpstream := newHeaderCapturingUpstream(t)
	instantLogger, instantPath := logIn(t)
	instantServer := serverWith(t, instantUpstream.server, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Usage = instantLogger
	})
	instantRecorder := httptest.NewRecorder()
	instantServer.ServeHTTP(instantRecorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"gemma4"}`)))
	if instantRecorder.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200", instantRecorder.Code)
	}
	instantRecord := lastRawRecord(t, instantPath)
	if _, present := instantRecord["queue_wait_ms"]; present {
		t.Fatalf("an instant admission must omit queue_wait_ms, got %v", instantRecord["queue_wait_ms"])
	}
}

// S7 case 6: a wait-expiry refusal records queue_wait_ms and keeps the exact
// refusal contract — status, body code, type, message, Retry-After and slot
// accounting — while an instant refusal omits the field.
func TestWaitExpiryRefusalRecordsQueueWaitMillisAndKeepsTheRefusalContract(t *testing.T) {
	barrier := newSlotBarrier(t)
	one := 1
	waitMs := 200
	gate := enforcing(gates.Limits{MaxConcurrent: &one, QueueWaitMs: &waitMs})
	logger, path := logIn(t)
	server := serverWith(t, barrier.server, gate, func(cfg *Config) {
		cfg.Usage = logger
	})

	heldDone := holdSlot(t, server, barrier, `{"model":"gemma4"}`)
	waiterCh, waiterDone := startRequest(server, context.Background(), `{"model":"gemma4"}`)
	waitUntil(t, "the request to queue", 3*time.Second, func() bool {
		return server.queuedWaiters() == 1
	})
	select {
	case <-waiterDone:
	case <-time.After(5 * time.Second):
		t.Fatal("the stated wait window must expire")
	}
	recorder := receiveRecorder(t, waiterCh, "the expired wait to be answered")
	assertErrorShape(t, recorder, http.StatusTooManyRequests, "concurrency_limit", "rate_limit_error", "up to 1 requests may run at once")
	if header := recorder.Header().Get("Retry-After"); header == "" {
		t.Fatal("the refusal must keep its Retry-After")
	}
	// Slot accounting unchanged: the holder still holds the only token.
	if got := server.globalInFlight(); got != 1 {
		t.Fatalf("the expired waiter spent a slot: %d held, want 1", got)
	}
	record := lastRawRecord(t, path)
	present, _ := positiveMillis(record)
	if !present {
		t.Fatalf("a wait-expiry refusal must record queue_wait_ms, keys: %v", record)
	}
	if record["rejected"] != "concurrency" {
		t.Fatalf("rejected = %v, want concurrency", record["rejected"])
	}
	barrier.unblock()
	<-heldDone

	// An instant refusal (stated 0) omits the field and keeps the same shape.
	instantBarrier := newSlotBarrier(t)
	zero := 0
	instantGate := enforcing(gates.Limits{MaxConcurrent: &one, QueueWaitMs: &zero})
	instantLogger, instantPath := logIn(t)
	instantServer := serverWith(t, instantBarrier.server, instantGate, func(cfg *Config) {
		cfg.Usage = instantLogger
	})
	heldInstant := holdSlot(t, instantServer, instantBarrier, `{"model":"gemma4"}`)
	refusedCh, refusedDone := startRequest(instantServer, context.Background(), `{"model":"gemma4"}`)
	select {
	case <-refusedDone:
	case <-time.After(5 * time.Second):
		t.Fatal("queueWaitMs 0 must refuse at once")
	}
	instantRecorder := receiveRecorder(t, refusedCh, "the instant refusal to be answered")
	assertErrorShape(t, instantRecorder, http.StatusTooManyRequests, "concurrency_limit", "rate_limit_error", "up to 1 requests may run at once")
	instantRecord := lastRawRecord(t, instantPath)
	if _, present := instantRecord["queue_wait_ms"]; present {
		t.Fatalf("an instant refusal must omit queue_wait_ms, got %v", instantRecord["queue_wait_ms"])
	}
	instantBarrier.unblock()
	<-heldInstant
}

// S7 case 7: a refusal record carries the model the admission path read from
// the body — the same value a forwarded record records — and omits the key
// when the admission path read no body model.
func TestRefusalRecordCarriesTheRequestedModel(t *testing.T) {
	barrier := newSlotBarrier(t)
	one := 1
	waitMs := 200
	// A per-model map is in force, so the admission path peeks the body: the
	// refusal record must carry the model it read.
	gate := enforcing(gates.Limits{
		MaxConcurrent:         &one,
		QueueWaitMs:           &waitMs,
		MaxConcurrentPerModel: map[string]int{"gemma4": 1},
	})
	logger, path := logIn(t)
	server := serverWith(t, barrier.server, gate, func(cfg *Config) {
		cfg.Usage = logger
	})

	heldDone := holdSlot(t, server, barrier, `{"model":"gemma4"}`)
	waiterCh, waiterDone := startRequest(server, context.Background(), `{"model":"gemma4"}`)
	waitUntil(t, "the request to queue", 3*time.Second, func() bool {
		return server.queuedWaiters() == 1
	})
	select {
	case <-waiterDone:
	case <-time.After(5 * time.Second):
		t.Fatal("the stated wait window must expire")
	}
	receiveRecorder(t, waiterCh, "the expired wait to be answered")
	record := lastRawRecord(t, path)
	if record["model"] != "gemma4" {
		t.Fatalf("the refusal record must carry the requested model, got %v", record["model"])
	}
	if record["rejected"] != "concurrency:gemma4" {
		t.Fatalf("rejected = %v, want concurrency:gemma4", record["rejected"])
	}
	barrier.unblock()
	<-heldDone

	// The rate refusal happens before any body is read, so its record carries
	// no model even when the body named one: the key stays absent.
	rateUpstream := newHeaderCapturingUpstream(t)
	rateLogger, ratePath := logIn(t)
	rateOne := 1
	rateServer := serverWith(t, rateUpstream.server, enforcing(gates.Limits{RequestsPerMinute: &rateOne}), func(cfg *Config) {
		cfg.Usage = rateLogger
	})
	admitted := httptest.NewRecorder()
	rateServer.ServeHTTP(admitted, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"gemma4"}`)))
	if admitted.Code != http.StatusOK {
		t.Fatalf("the first call must be inside the budget, got %d", admitted.Code)
	}
	refused := httptest.NewRecorder()
	rateServer.ServeHTTP(refused, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"gemma4"}`)))
	assertErrorShape(t, refused, http.StatusTooManyRequests, "rate_limit_exceeded", "rate_limit_error", "per-minute budget for this caller is spent")
	rateRecord := lastRawRecord(t, ratePath)
	if _, present := rateRecord["model"]; present {
		t.Fatalf("a refusal whose admission path read no body model must omit model, got %v", rateRecord["model"])
	}
}

// S7 case 8: an upstream-failed request — the dead-upstream transport case —
// carries the request_id on its record, and the relay's own 502 answer carries
// the X-Request-Id header.
func TestUpstreamFailureCarriesTheRequestIdOnTheRecordAndTheWire(t *testing.T) {
	logger, path := logIn(t)
	// Port 1 on the loopback never answers: the transport fails.
	dead, err := url.Parse("http://127.0.0.1:1/v1")
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	server, err := New(Config{Gate: enforcing(gates.Limits{}), Upstream: dead, Budget: testGuard(t), Usage: logger})
	if err != nil {
		t.Fatalf("relay refused a valid configuration: %v", err)
	}

	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"gemma4"}`)))
	assertErrorShape(t, recorder, http.StatusBadGateway, "upstream_unavailable", "server_error", "the upstream provider did not answer")
	header := recorder.Header().Get("X-Request-Id")
	if !generatedRequestIDPattern.MatchString(header) {
		t.Fatalf("the relay-authored 502 must carry a generated X-Request-Id, got %q", header)
	}
	record := lastRawRecord(t, path)
	if record["request_id"] != header {
		t.Fatalf("the record must carry the same request_id, got %v, want %q", record["request_id"], header)
	}
	if record["upstream_error"] != true {
		t.Fatalf("the upstream-failed record must stay marked, got %v", record["upstream_error"])
	}
}
