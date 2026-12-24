package relay

import (
	"bytes"
	"errors"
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

// markerFailingWriter is a ResponseWriter that fails the write of any buffer
// carrying the marker: every other chunk reaches the caller unchanged, and the
// chunk carrying it fails. It pins a caller departure at a chosen point of
// the stream — the terminal-signal chunk for the terminal watch, an invalid
// byte chunk for the encoding validator — through the relay's own public path.
type markerFailingWriter struct {
	inner  *httptest.ResponseRecorder
	marker []byte
}

func (w *markerFailingWriter) Header() http.Header    { return w.inner.Header() }
func (w *markerFailingWriter) WriteHeader(status int) { w.inner.WriteHeader(status) }
func (w *markerFailingWriter) Write(p []byte) (int, error) {
	if bytes.Contains(p, w.marker) {
		return 0, errors.New("client went away")
	}
	return w.inner.Write(p)
}
func (w *markerFailingWriter) Flush() { w.inner.Flush() }

// TestWriteFailureBeforeTheTerminalSignalIsDeliveredCountsADeparture pins
// R3-001: the terminal-signal guard suppresses a departure only when the
// terminal signal was actually delivered to the caller. Here the stream's
// second chunk carries the terminal completion signal — it is marked while
// reading, before the relay writes it — and the write of that chunk fails: the
// signal never reached the caller, so the failed write is a real departure.
// nan_proxy_stream_client_left_total moves and exactly one departure line
// logs, even though the read side had already seen the terminal signal.
func TestWriteFailureBeforeTheTerminalSignalIsDeliveredCountsADeparture(t *testing.T) {
	logger, path := logIn(t)
	warns := &warnCollector{}

	// The stream's chunks, one per read: a plain data chunk first, then the
	// terminal completion signal — the chunk whose write fails.
	body := &chunkedReader{chunks: [][]byte{
		[]byte("data: {\"choices\":[{\"delta\":{\"content\":\"hola\"}}]}\n\n"),
		[]byte("data: [DONE]\n\n"),
	}}
	transport := roundTripperFunc(func(req *http.Request) (*http.Response, error) {
		return &http.Response{
			StatusCode: http.StatusOK,
			Header:     http.Header{"Content-Type": []string{"text/event-stream"}},
			Body:       io.NopCloser(body),
			Request:    req,
		}, nil
	})

	server := serverWith(t, nil, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Transport = transport
		cfg.Usage = logger
		cfg.Warn = warns.warn
	})

	writer := &markerFailingWriter{inner: httptest.NewRecorder(), marker: []byte("[DONE]")}
	server.ServeHTTP(writer, httptest.NewRequest(http.MethodPost, "/v1/chat/completions",
		strings.NewReader(`{"model":"glm5.3","stream":true}`)))

	if got := server.Metrics.StreamClientLeft.Load(); got != 1 {
		t.Fatalf("a terminal signal marked while reading but never delivered must not suppress the departure: client-left counted = %d, want 1", got)
	}
	if got := server.Metrics.StreamInterrupted.Load(); got != 0 {
		t.Fatalf("a departure is not an interruption, got %d", got)
	}
	lines := warns.collected()
	if len(lines) != 1 {
		t.Fatalf("the departure must log exactly one line, got %d: %v", len(lines), lines)
	}
	event, fields := warnLineFields(t, lines[0])
	if event != "client departure before the terminal completion signal" {
		t.Fatalf("event = %q, want the departure event", event)
	}
	if fields["request_id"] != writer.Header().Get("X-Request-Id") {
		t.Fatalf("request_id = %q, want the request's correlation id", fields["request_id"])
	}
	if fields["model"] != "glm5.3" {
		t.Fatalf("model = %q, want glm5.3", fields["model"])
	}
	if fields["path"] != "/v1/chat/completions" {
		t.Fatalf("path = %q, want the served path", fields["path"])
	}
	if fields["status"] != "200" {
		t.Fatalf("status = %q, want the status the wire already carried", fields["status"])
	}
	requireMillis(t, fields)
	records := readLog(t, path)
	if len(records) != 1 {
		t.Fatalf("want exactly one record, got %d", len(records))
	}
	if records[0].StreamInterrupted || records[0].UpstreamError {
		t.Fatalf("a departure is not upstream distress and must not mark the record: %+v", records[0])
	}
	if got := answeredStatus(t, records[0]); got != http.StatusOK {
		t.Fatalf("the record keeps the answered 200, got %d", got)
	}
}
