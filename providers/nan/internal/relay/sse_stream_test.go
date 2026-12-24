package relay

import (
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/Javi3Code/nan-proxy/internal/gates"
)

// sseUpstream answers the chat completions path with a negotiated SSE stream
// whose body is the given frames, then closes cleanly: what the caller sees on
// the wire is exactly what a stream that ends without a terminal completion
// signal looks like.
func sseUpstream(t *testing.T, frames string) *httptest.Server {
	t.Helper()
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		w.WriteHeader(http.StatusOK)
		if flusher, ok := w.(http.Flusher); ok {
			flusher.Flush()
		}
		_, _ = io.WriteString(w, frames)
	}))
	t.Cleanup(upstream.Close)
	return upstream
}

// TestSSEStreamEndingWithFinishReasonIsACleanEnd: a negotiated SSE stream that
// ends after a terminal completion signal — a chunk whose finish_reason is
// non-null — behaves exactly as today: nothing is flagged, counted or logged.
func TestSSEStreamEndingWithFinishReasonIsACleanEnd(t *testing.T) {
	logger, path := logIn(t)
	warns := &warnCollector{}
	upstream := sseUpstream(t, strings.Join([]string{
		`data: {"choices":[{"delta":{"content":"hola"}}]}`,
		``,
		`data: {"choices":[{"delta":{},"finish_reason":"stop"}]}`,
		``,
		`data: [DONE]`,
		``,
	}, "\n"))

	server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Usage = logger
		cfg.Warn = warns.warn
	})
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3","stream":true}`)))

	if recorder.Code != http.StatusOK {
		t.Fatalf("a clean stream must be answered 200, got %d", recorder.Code)
	}
	if got := server.Metrics.StreamInterrupted.Load(); got != 0 {
		t.Fatalf("a stream that ends after its terminal signal is clean: interrupts counted = %d, want 0", got)
	}
	if got := warns.count(); got != 0 {
		t.Fatalf("a clean end must not log, got %d lines", got)
	}
	records := readLog(t, path)
	if len(records) != 1 || records[0].StreamInterrupted || records[0].UpstreamError {
		t.Fatalf("a clean end must not mark the record, got %+v", records)
	}
}

// TestSSEStreamEndingWithDoneOnlyIsACleanEnd: `data: [DONE]` alone is a
// terminal completion signal: the stream ends clean even without a
// finish_reason chunk.
func TestSSEStreamEndingWithDoneOnlyIsACleanEnd(t *testing.T) {
	logger, path := logIn(t)
	upstream := sseUpstream(t, strings.Join([]string{
		`data: {"choices":[{"delta":{"content":"hola"}}]}`,
		``,
		`data: [DONE]`,
		``,
	}, "\n"))

	server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Usage = logger
	})
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3","stream":true}`)))

	if recorder.Code != http.StatusOK {
		t.Fatalf("a clean stream must be answered 200, got %d", recorder.Code)
	}
	if got := server.Metrics.StreamInterrupted.Load(); got != 0 {
		t.Fatalf("a stream that ends after [DONE] is clean: interrupts counted = %d, want 0", got)
	}
	records := readLog(t, path)
	if len(records) != 1 || records[0].StreamInterrupted || records[0].UpstreamError {
		t.Fatalf("a clean end must not mark the record, got %+v", records)
	}
}

// TestSSECleanEOFWithoutTerminalIsAnInterruptedStream: the S9 case — a
// negotiated SSE stream that reaches a clean EOF without any terminal
// completion signal (no [DONE], and the only finish_reason is null) is an
// interrupted stream: the same observable effects as a read failure today
// (stream_interrupted on the record, the counter, the warn line), with the
// bytes forwarded unchanged.
func TestSSECleanEOFWithoutTerminalIsAnInterruptedStream(t *testing.T) {
	logger, path := logIn(t)
	warns := &warnCollector{}
	frames := strings.Join([]string{
		`data: {"choices":[{"delta":{"content":"hola"}}]}`,
		``,
		`data: {"choices":[{"delta":{},"finish_reason":null}]}`,
		``,
	}, "\n")
	upstream := sseUpstream(t, frames)

	server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Usage = logger
		cfg.Warn = warns.warn
	})
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3","stream":true}`)))

	if recorder.Code != http.StatusOK {
		t.Fatalf("the headers were already committed as 200, got %d", recorder.Code)
	}
	if recorder.Body.String() != frames {
		t.Fatalf("the caller must receive the stream unchanged, got %q", recorder.Body.String())
	}
	if got := server.Metrics.StreamInterrupted.Load(); got != 1 {
		t.Fatalf("a clean EOF without a terminal signal must count as interrupted, got %d", got)
	}
	if got := warns.count(); got != 1 {
		t.Fatalf("the truncation must be logged exactly once, got %d lines", got)
	}
	records := readLog(t, path)
	if len(records) != 1 || !records[0].StreamInterrupted || !records[0].UpstreamError {
		t.Fatalf("the record must mark the interruption exactly once, got %+v", records)
	}
	if got := answeredStatus(t, records[0]); got != http.StatusOK {
		t.Fatalf("the record keeps the status the wire already carried, got %d", got)
	}
}

// TestNonSSEAndNonChatPathsAreUntouched: the truncation detector is scoped to
// the negotiated SSE answer on the chat completions path. A non-SSE body, an
// SSE body on another path and a non-2xx answer all behave exactly as today:
// a clean end is never flagged.
func TestNonSSEAndNonChatPathsAreUntouched(t *testing.T) {
	cases := []struct {
		name        string
		path        string
		contentType string
		status      int
		body        string
	}{
		{
			name:        "non-SSE JSON body on the chat path",
			path:        "/v1/chat/completions",
			contentType: "application/json",
			status:      http.StatusOK,
			body:        `{"choices":[{"message":{"content":"hola"}}]}`,
		},
		{
			name:        "SSE body on another path",
			path:        "/v1/embeddings",
			contentType: "text/event-stream",
			status:      http.StatusOK,
			body:        "data: {\"choices\":[]}\n\n",
		},
		{
			name:        "non-2xx SSE answer",
			path:        "/v1/chat/completions",
			contentType: "text/event-stream",
			status:      http.StatusTooManyRequests,
			body:        "data: {\"error\":true}\n\n",
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			logger, path := logIn(t)
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("Content-Type", tc.contentType)
				w.WriteHeader(tc.status)
				_, _ = io.WriteString(w, tc.body)
			}))
			defer upstream.Close()

			server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
				cfg.Usage = logger
			})
			recorder := httptest.NewRecorder()
			server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, tc.path, strings.NewReader(`{"model":"glm5.3"}`)))

			if recorder.Code != tc.status {
				t.Fatalf("status must pass through, got %d", recorder.Code)
			}
			if got := server.Metrics.StreamInterrupted.Load(); got != 0 {
				t.Fatalf("%s must never be flagged as interrupted, got %d", tc.name, got)
			}
			records := readLog(t, path)
			if len(records) != 1 || records[0].StreamInterrupted {
				t.Fatalf("%s must leave the record unmarked, got %+v", tc.name, records)
			}
		})
	}
}
