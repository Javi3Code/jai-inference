package relay

import (
	"bytes"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"

	"github.com/Javi3Code/nan-proxy/internal/gates"
	"github.com/Javi3Code/nan-proxy/internal/telemetry"
)

// readLog returns the records the proxy appended, or nil when nothing was
// written because telemetry is off.
func readLog(t *testing.T, path string) []telemetry.Record {
	t.Helper()
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("usage log is unreadable: %v", err)
	}
	var records []telemetry.Record
	for _, line := range strings.Split(strings.TrimSpace(string(raw)), "\n") {
		if line == "" {
			continue
		}
		var record telemetry.Record
		if err := json.Unmarshal([]byte(line), &record); err != nil {
			t.Fatalf("usage log line is not JSON: %v", err)
		}
		records = append(records, record)
	}
	return records
}

// TestForwardedRequestIsRecordedOnceWithItsModelAndUsage is the whole point of
// the telemetry: one line per request, carrying what the bytes carried.
func TestForwardedRequestIsRecordedOnceWithItsModelAndUsage(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		w.WriteHeader(http.StatusOK)
		_, _ = io.WriteString(w, "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n")
		_, _ = io.WriteString(w, "data: {\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":64}}\n\n")
		_, _ = io.WriteString(w, "data: [DONE]\n\n")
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

	body := []byte(`{"model":"glm5.3","stream":true,"messages":[{"role":"user","content":"hola"}]}`)
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", bytes.NewReader(body))
	response := httptest.NewRecorder()
	server.ServeHTTP(response, request)

	if response.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200", response.Code)
	}
	if !strings.Contains(response.Body.String(), "[DONE]") {
		t.Fatalf("the stream did not reach the caller: %q", response.Body.String())
	}

	records := readLog(t, path)
	if len(records) != 1 {
		t.Fatalf("got %d records, want exactly 1", len(records))
	}
	record := records[0]
	if record.Path != "/v1/chat/completions" || answeredStatus(t, record) != http.StatusOK {
		t.Fatalf("record lost its path or status: %+v", record)
	}
	if record.Model != "glm5.3" {
		t.Fatalf("model = %q, want glm5.3", record.Model)
	}
	if record.PromptTokens == nil || *record.PromptTokens != 120 {
		t.Fatalf("prompt tokens = %v, want 120", record.PromptTokens)
	}
	if record.CompletionTokens == nil || *record.CompletionTokens != 64 {
		t.Fatalf("completion tokens = %v, want 64", record.CompletionTokens)
	}
	if !record.UsageSeen {
		t.Fatal("usage chunk was not marked as seen")
	}
	if record.DurationMillis < 0 {
		t.Fatalf("duration = %d, want a non-negative measurement", record.DurationMillis)
	}
}

// serverWithLog builds a relay that records into a temporary log and returns
// the log's path. It is never a real path: a test that wrote the operator's
// usage log would be a bug.
func serverWithLog(t *testing.T, upstream *httptest.Server) (*Server, string) {
	t.Helper()
	path := filepath.Join(t.TempDir(), "usage.jsonl")
	logger, err := telemetry.Open(path, telemetry.DefaultMaxBytes)
	if err != nil {
		t.Fatalf("open failed: %v", err)
	}
	t.Cleanup(func() { _ = logger.Close() })

	target, err := url.Parse(upstream.URL)
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	server, err := New(Config{Gate: enforcing(gates.Limits{}), Upstream: target, Transport: upstream.Client().Transport, Usage: logger, Budget: testGuard(t)})
	if err != nil {
		t.Fatalf("relay refused a valid configuration: %v", err)
	}
	return server, path
}

// TestCacheReadIsRecordedFromTheFinalStreamChunk is the streaming case end to
// end: the record carries the upstream's prompt-cache count, and the last usage
// chunk is the authoritative one.
func TestCacheReadIsRecordedFromTheFinalStreamChunk(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		w.WriteHeader(http.StatusOK)
		_, _ = io.WriteString(w, "data: {\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":8,\"prompt_tokens_details\":{\"cached_tokens\":96}}}\n\n")
		_, _ = io.WriteString(w, "data: {\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":64,\"prompt_tokens_details\":{\"cached_tokens\":64}}}\n\n")
		_, _ = io.WriteString(w, "data: [DONE]\n\n")
	}))
	defer upstream.Close()

	server, path := serverWithLog(t, upstream)
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3","stream":true}`))
	response := httptest.NewRecorder()
	server.ServeHTTP(response, request)
	if response.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200", response.Code)
	}

	records := readLog(t, path)
	if len(records) != 1 {
		t.Fatalf("got %d records, want exactly 1", len(records))
	}
	record := records[0]
	if record.CachedTokens == nil || *record.CachedTokens != 64 {
		t.Fatalf("cached tokens = %v, want the final chunk's 64", record.CachedTokens)
	}
	if record.PromptTokens == nil || *record.PromptTokens != 120 {
		t.Fatalf("prompt tokens = %v, want the unchanged 120", record.PromptTokens)
	}
	if record.CompletionTokens == nil || *record.CompletionTokens != 64 {
		t.Fatalf("completion tokens = %v, want 64", record.CompletionTokens)
	}
}

// TestCacheReadStaysAbsentWhenTheAnswerCarriesNoDetails keeps two different
// numbers apart at the record boundary: an answer with no
// prompt_tokens_details still reports its usage, and a bare top-level
// cached_tokens is never attributed to this generation.
func TestCacheReadStaysAbsentWhenTheAnswerCarriesNoDetails(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusOK)
		_, _ = io.WriteString(w, `{"id":"c1","choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2},"cached_tokens":7}`)
	}))
	defer upstream.Close()

	server, path := serverWithLog(t, upstream)
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
	response := httptest.NewRecorder()
	server.ServeHTTP(response, request)
	if response.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200", response.Code)
	}

	records := readLog(t, path)
	if len(records) != 1 {
		t.Fatalf("got %d records, want exactly 1", len(records))
	}
	record := records[0]
	if record.CachedTokens != nil {
		t.Fatalf("a top-level cached_tokens became a generation cache read: %v", *record.CachedTokens)
	}
	if record.PromptTokens == nil || *record.PromptTokens != 10 {
		t.Fatalf("prompt tokens = %v, want 10", record.PromptTokens)
	}
	if !record.UsageSeen {
		t.Fatal("usage was present but not seen")
	}
}

// TestReasoningReadIsRecordedFromTheFinalStreamChunk is the completion-side
// mirror of the cache-read end-to-end test: the record carries the upstream's
// reasoning count from the authoritative final usage chunk, and a count an
// earlier chunk stated but the final one omits is never borrowed.
func TestReasoningReadIsRecordedFromTheFinalStreamChunk(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		w.WriteHeader(http.StatusOK)
		_, _ = io.WriteString(w, "data: {\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":8,\"completion_tokens_details\":{\"reasoning_tokens\":9999}}}\n\n")
		_, _ = io.WriteString(w, "data: {\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":64,\"completion_tokens_details\":{\"reasoning_tokens\":48}}}\n\n")
		_, _ = io.WriteString(w, "data: [DONE]\n\n")
	}))
	defer upstream.Close()

	server, path := serverWithLog(t, upstream)
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3","stream":true}`))
	response := httptest.NewRecorder()
	server.ServeHTTP(response, request)
	if response.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200", response.Code)
	}

	records := readLog(t, path)
	if len(records) != 1 {
		t.Fatalf("got %d records, want exactly 1", len(records))
	}
	record := records[0]
	if record.ReasoningTokens == nil || *record.ReasoningTokens != 48 {
		t.Fatalf("reasoning tokens = %v, want the final chunk's 48", record.ReasoningTokens)
	}
	if record.CompletionTokens == nil || *record.CompletionTokens != 64 {
		t.Fatalf("completion tokens = %v, want 64", record.CompletionTokens)
	}
	if record.ReasoningTokens != nil && *record.ReasoningTokens > *record.CompletionTokens {
		t.Fatalf("reasoning %d exceeds completion %d, breaking the documented subset relation", *record.ReasoningTokens, *record.CompletionTokens)
	}
}

// TestReasoningReadStaysAbsentWhenTheAnswerCarriesNoDetails keeps the record
// boundary honest end to end: an answer whose usage never mentioned reasoning
// reports its usage and leaves the reasoning key absent, never zero.
func TestReasoningReadStaysAbsentWhenTheAnswerCarriesNoDetails(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusOK)
		_, _ = io.WriteString(w, `{"id":"c1","choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2},"reasoning_tokens":7}`)
	}))
	defer upstream.Close()

	server, path := serverWithLog(t, upstream)
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
	response := httptest.NewRecorder()
	server.ServeHTTP(response, request)
	if response.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200", response.Code)
	}

	records := readLog(t, path)
	if len(records) != 1 {
		t.Fatalf("got %d records, want exactly 1", len(records))
	}
	record := records[0]
	if record.ReasoningTokens != nil {
		t.Fatalf("a top-level reasoning_tokens became a generation reasoning read: %v", *record.ReasoningTokens)
	}
	if record.PromptTokens == nil || *record.PromptTokens != 10 {
		t.Fatalf("prompt tokens = %v, want 10", record.PromptTokens)
	}
	if !record.UsageSeen {
		t.Fatal("usage was present but not seen")
	}
}

// TestUpstreamFailureIsRecordedAsAFailure keeps the failure rate honest: a 502
// the relay synthesized is a failure, not a successful request.
func TestUpstreamFailureIsRecordedAsAFailure(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {}))
	deadURL := upstream.URL
	upstream.Close() // nothing listens here any more

	target, err := url.Parse(deadURL)
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	path := filepath.Join(t.TempDir(), "usage.jsonl")
	logger, err := telemetry.Open(path, telemetry.DefaultMaxBytes)
	if err != nil {
		t.Fatalf("open failed: %v", err)
	}
	defer logger.Close()

	server, err := New(Config{Gate: enforcing(gates.Limits{}), Upstream: target, Usage: logger, Budget: testGuard(t)})
	if err != nil {
		t.Fatalf("relay refused a valid configuration: %v", err)
	}
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
	server.ServeHTTP(httptest.NewRecorder(), request)

	records := readLog(t, path)
	if len(records) != 1 {
		t.Fatalf("got %d records, want exactly 1", len(records))
	}
	if !records[0].UpstreamError || answeredStatus(t, records[0]) != http.StatusBadGateway {
		t.Fatalf("a dead upstream was not recorded as a failure: %+v", records[0])
	}
	if records[0].PromptTokens != nil || records[0].CompletionTokens != nil {
		t.Fatalf("a failed request invented token counts: %+v", records[0])
	}
}

// TestNoLoggerWritesNothing keeps the default behaviour byte for byte: with no
// logger configured the relay records nothing at all.
func TestNoLoggerWritesNothing(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = io.WriteString(w, `{"ok":true}`)
	}))
	defer upstream.Close()

	server := mustServer(t, upstream, enforcing(gates.Limits{}))
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
	response := httptest.NewRecorder()
	server.ServeHTTP(response, request)

	if response.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200", response.Code)
	}
	if server.usage != nil {
		t.Fatal("a relay built without a logger must not hold one")
	}
}

// TestRateLimitRefusalIsRecorded pins the gap a failure rate would otherwise
// hide: a request the relay refuses never reaches the forward path, so it must
// be logged by the refusal path itself.
func TestRateLimitRefusalIsRecorded(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(`{}`))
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
	one := 1
	server, err := New(Config{Gate: enforcing(gates.Limits{RequestsPerMinute: &one, QueueWaitMs: ptr(0)}), Upstream: target, Transport: upstream.Client().Transport, Usage: logger, Budget: testGuard(t)})
	if err != nil {
		t.Fatalf("relay refused a valid configuration: %v", err)
	}

	call := func() int {
		recorder := httptest.NewRecorder()
		server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`)))
		return recorder.Code
	}
	if code := call(); code != http.StatusOK {
		t.Fatalf("the first request is inside the budget, got %d", code)
	}
	if code := call(); code != http.StatusTooManyRequests {
		t.Fatalf("the second request must be refused, got %d", code)
	}

	records := readLog(t, path)
	if len(records) != 2 {
		t.Fatalf("got %d records, want the served request and the refusal", len(records))
	}
	refusal := records[1]
	if refusal.Rejected != "rate_limit" || answeredStatus(t, refusal) != http.StatusTooManyRequests {
		t.Fatalf("the refusal was not recorded as a rate-limit refusal: %+v", refusal)
	}
	if refusal.PromptTokens != nil || refusal.CompletionTokens != nil {
		t.Fatalf("a refused request invented token counts: %+v", refusal)
	}
}

// TestConcurrencyRefusalIsRecorded is the same duty for the busy-slot branch.
func TestConcurrencyRefusalIsRecorded(t *testing.T) {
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
	oneSlot := 1
	server, err := New(Config{Gate: enforcing(gates.Limits{MaxConcurrent: &oneSlot, QueueWaitMs: ptr(0)}), Upstream: target, Transport: upstream.Client().Transport, Usage: logger, Budget: testGuard(t)})
	if err != nil {
		t.Fatalf("relay refused a valid configuration: %v", err)
	}

	go server.ServeHTTP(httptest.NewRecorder(), httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`)))
	started.Wait()

	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`)))
	if recorder.Code != http.StatusTooManyRequests {
		t.Fatalf("the second request must be refused while the slot is held, got %d", recorder.Code)
	}

	records := readLog(t, path)
	var busy []telemetry.Record
	for _, record := range records {
		if record.Rejected == "concurrency" {
			busy = append(busy, record)
		}
	}
	if len(busy) != 1 {
		t.Fatalf("got %d concurrency refusals recorded, want exactly 1 (all: %+v)", len(busy), records)
	}
	if got := answeredStatus(t, busy[0]); got != http.StatusTooManyRequests {
		t.Fatalf("the busy refusal carries status %d, want 429", got)
	}
}

// ---------------------------------------------------------------------------
// T15/S14: every error status' origin is determinable in the usage log: a
// forwarded status >= 400 — a 520 the diagnosis could not classify, a
// permanent-defect 5xx, a client error — marks the record upstream_error,
// exactly like the exhausted and stream-interrupted paths already did. Local
// refusals keep their own `rejected` field and never gain it, and successful
// records stay unmarked.

// TestForwardedUpstreamErrorStatusesMarkTheRecord: a forwarded 520 with the
// retry path off — the live log's undeterminable case, the status passing
// through as it did there — and, with the retry path in force, the two
// forwarded non-502 error shapes the retry set never rewrites (501, a
// permanent defect; 404, a client error), all mark the record.
func TestForwardedUpstreamErrorStatusesMarkTheRecord(t *testing.T) {
	// The live-log case: retries off, the 520 passes through untouched.
	upstream520 := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(520)
		_, _ = w.Write([]byte(`{"error":"origin unknown"}`))
	}))
	defer upstream520.Close()
	server, path := serverWithLog(t, upstream520)
	if recorder := probe(server, `{"model":"glm5.3"}`); recorder.Code != 520 {
		t.Fatalf("the 520 must pass through with the retry path off, got %d", recorder.Code)
	}
	records := readLog(t, path)
	if len(records) != 1 {
		t.Fatalf("got %d records, want exactly 1", len(records))
	}
	if got := answeredStatus(t, records[0]); got != 520 {
		t.Fatalf("the record carries status %d, want the upstream's 520", got)
	}
	if !records[0].UpstreamError {
		t.Fatalf("a forwarded 520 must mark the record upstream_error, got %+v", records[0])
	}

	// With the retry path in force, the forwarded non-502 error statuses the
	// retry set never rewrites mark the record too: 501 (a permanent defect)
	// and 404 (a client error) propagate verbatim.
	for _, status := range []int{http.StatusNotImplemented, http.StatusNotFound} {
		upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			w.WriteHeader(status)
			_, _ = w.Write([]byte(`{"error":{"message":"forwarded","type":"server_error","code":"forwarded"}}`))
		}))
		defer upstream.Close()
		logger, logPath := logIn(t)
		server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
			cfg.Retry = Retry{MaxRetries: 2}
			cfg.Usage = logger
		})
		if recorder := probe(server, `{"model":"glm5.3"}`); recorder.Code != status {
			t.Fatalf("status %d must propagate verbatim with the retry path in force, got %d", status, recorder.Code)
		}
		records := readLog(t, logPath)
		if len(records) != 1 {
			t.Fatalf("status %d: got %d records, want exactly 1", status, len(records))
		}
		if got := answeredStatus(t, records[0]); got != status {
			t.Fatalf("status %d: the record carries %d, want the upstream's", status, got)
		}
		if !records[0].UpstreamError {
			t.Fatalf("status %d: a forwarded error must mark the record upstream_error, got %+v", status, records[0])
		}
	}
}

// TestLocalGateRefusalNeverGainsUpstreamError: a refusal the relay itself
// makes never reached the upstream — it carries its own `rejected` field and
// must stay unmarked upstream_error, exactly as before — while the served
// request beside it stays a clean 200 record.
func TestLocalGateRefusalNeverGainsUpstreamError(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(`{}`))
	}))
	defer upstream.Close()

	logger, path := logIn(t)
	one := 1
	server := serverWith(t, upstream, enforcing(gates.Limits{RequestsPerMinute: &one, QueueWaitMs: ptr(0)}), func(cfg *Config) {
		cfg.Usage = logger
	})

	served := probe(server, `{"model":"glm5.3"}`)
	refused := probe(server, `{"model":"glm5.3"}`)
	if served.Code != http.StatusOK || refused.Code != http.StatusTooManyRequests {
		t.Fatalf("the budget must serve the first and refuse the second, got %d and %d", served.Code, refused.Code)
	}

	records := readLog(t, path)
	if len(records) != 2 {
		t.Fatalf("got %d records, want the served request and the refusal", len(records))
	}
	if records[0].UpstreamError {
		t.Fatalf("a served 200 record must stay unmarked upstream_error: %+v", records[0])
	}
	refusal := records[1]
	if refusal.Rejected != "rate_limit" || answeredStatus(t, refusal) != http.StatusTooManyRequests {
		t.Fatalf("the refusal was not recorded as a rate-limit refusal: %+v", refusal)
	}
	if refusal.UpstreamError {
		t.Fatalf("a local gate refusal never reached the upstream and must never gain upstream_error: %+v", refusal)
	}
}

// TestSuccessfulRecordStaysUnmarked keeps the success case explicit: a 2xx
// answer records no origin fault — upstream_error stays absent exactly as
// before (omitempty).
func TestSuccessfulRecordStaysUnmarked(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	defer upstream.Close()

	server, path := serverWithLog(t, upstream)
	if recorder := probe(server, `{"model":"glm5.3"}`); recorder.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200", recorder.Code)
	}
	records := readLog(t, path)
	if len(records) != 1 {
		t.Fatalf("got %d records, want exactly 1", len(records))
	}
	if records[0].UpstreamError {
		t.Fatalf("a successful record must not mark upstream_error: %+v", records[0])
	}
}
