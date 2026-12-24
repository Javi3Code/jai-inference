package relay

// The correlated failure-log contract (ODD nan-failure-observability T1):
// every failure warn line the relay emits carries the correlation fields that
// apply — request_id, model, caller, path, status, cause, attempts,
// duration_ms — in the structured key=value shape providers/nan/README.md
// documents. Three failure facts log a line:
//
//   - a relay-authored upstream failure: a transport failure (including the
//     response-header deadline, which stays single-attempt) and a
//     retry-exhausted upstream status, once per request, with the classified
//     cause (timeout/connect/reset/eof/other, or the exhausted upstream
//     status) and the attempt count;
//   - a stream interrupted after headers were sent, classified from its own
//     wire fact (the dead connection, the missing terminal signal, the idle
//     bound);
//   - a client departure before any terminal completion signal — paired with
//     nan_proxy_stream_client_left_total, which a client closing after the
//     terminal signal never moves.
//
// A line never carries a request or response body, a header or a credential:
// caller is the fingerprint/ip form the usage record already carries. These
// tests plant a credential and a body marker in the request and pin that no
// planted byte ever travels a line.

import (
	"bufio"
	"context"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"strconv"
	"strings"
	"sync/atomic"
	"syscall"
	"testing"
	"time"

	"github.com/Javi3Code/nan-proxy/internal/gates"
)

// failureLogCredential and failureLogBodyMarker are the planted secrets: a
// credential-shaped Authorization value and a body marker no warn line may
// ever repeat.
const (
	failureLogCredential = "Bearer SUPERSECRET-CREDENTIAL-DO-NOT-LOG"
	failureLogBodyMarker = "TOPSECRET-BODY-MARKER"
)

// warnLineFields parses one relay failure warn line into its event and its
// structured key=value fields: the event is everything between the
// "nan-proxy: " prefix and the first key=value field, and every field after
// it is a correlation field of the line. A repeated field is a defect.
func warnLineFields(t *testing.T, line string) (string, map[string]string) {
	t.Helper()
	if !strings.HasPrefix(line, "nan-proxy: ") {
		t.Fatalf("a failure line must start with the relay prefix, got %q", line)
	}
	rest := strings.TrimPrefix(line, "nan-proxy: ")
	event := make([]string, 0, 8)
	fields := map[string]string{}
	for _, token := range strings.Fields(rest) {
		key, value, found := strings.Cut(token, "=")
		if !found {
			event = append(event, token)
			continue
		}
		if _, duplicate := fields[key]; duplicate {
			t.Fatalf("the line repeats the field %s: %q", key, line)
		}
		fields[key] = value
	}
	if len(event) == 0 {
		t.Fatalf("the line carries no event, got %q", line)
	}
	return strings.Join(event, " "), fields
}

// requireMillis asserts duration_ms is present and a non-negative integer.
func requireMillis(t *testing.T, fields map[string]string) {
	t.Helper()
	raw, present := fields["duration_ms"]
	if !present {
		t.Fatalf("the line carries no duration_ms: %v", fields)
	}
	millis, err := strconv.Atoi(raw)
	if err != nil || millis < 0 {
		t.Fatalf("duration_ms = %q, want a non-negative integer", raw)
	}
}

// requireNoPlantedSecrets asserts the line leaks none of the planted
// credential, body marker or header name.
func requireNoPlantedSecrets(t *testing.T, line string) {
	t.Helper()
	for _, secret := range []string{"SUPERSECRET-CREDENTIAL-DO-NOT-LOG", failureLogBodyMarker, "Authorization", "Bearer "} {
		if strings.Contains(line, secret) {
			t.Fatalf("the warn line leaks a planted secret (%q): %q", secret, line)
		}
	}
}

// deadDialTransport fails every attempt at the dial level: the classifier
// reads it as connect, and the upstream is never reached.
type deadDialTransport struct{}

func (deadDialTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	return nil, &net.OpError{Op: "dial", Net: "tcp", Err: syscall.ECONNREFUSED}
}

// TestTransportFailureWarnLineCarriesCorrelationFields: a relay-authored
// upstream failure — the upstream never answered — logs exactly one warn line
// per request carrying the correlation fields that apply: request_id, model,
// caller (the fingerprint form the usage record already carries), path, the
// status the relay answered with, the classified cause, the attempt count and
// the duration. The line never carries the credential or a body byte.
func TestTransportFailureWarnLineCarriesCorrelationFields(t *testing.T) {
	logger, _ := logIn(t)
	warns := &warnCollector{}
	server := serverWith(t, nil, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Transport = deadDialTransport{}
		cfg.Usage = logger
		cfg.Warn = warns.warn
	})

	recorder := httptest.NewRecorder()
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions",
		strings.NewReader(`{"model":"glm5.3","messages":[{"role":"user","content":"`+failureLogBodyMarker+`"}]}`))
	request.Header.Set("Authorization", failureLogCredential)
	server.ServeHTTP(recorder, request)

	if recorder.Code != http.StatusBadGateway {
		t.Fatalf("a dead upstream must be answered with the relay's own 502, got %d", recorder.Code)
	}
	lines := warns.collected()
	if len(lines) != 1 {
		t.Fatalf("a relay-authored upstream failure must log exactly one line, got %d: %v", len(lines), lines)
	}
	line := lines[0]
	requireNoPlantedSecrets(t, line)
	event, fields := warnLineFields(t, line)
	if event != "upstream failure" {
		t.Fatalf("the event must name the relay-authored upstream failure, got %q", event)
	}
	if got := recorder.Header().Get("X-Request-Id"); got == "" {
		t.Fatal("the answered response must carry the request's correlation id")
	}
	if fields["request_id"] != recorder.Header().Get("X-Request-Id") {
		t.Fatalf("request_id = %q, want the request's correlation id %q", fields["request_id"], recorder.Header().Get("X-Request-Id"))
	}
	if fields["model"] != "glm5.3" {
		t.Fatalf("model = %q, want the admission model glm5.3", fields["model"])
	}
	if want := "cred:" + fingerprint(failureLogCredential); fields["caller"] != want {
		t.Fatalf("caller = %q, want the fingerprint form %q the usage record already carries", fields["caller"], want)
	}
	if fields["path"] != "/v1/chat/completions" {
		t.Fatalf("path = %q, want the served path", fields["path"])
	}
	if fields["status"] != "502" {
		t.Fatalf("status = %q, want the status the relay answered with", fields["status"])
	}
	if fields["cause"] != "connect" {
		t.Fatalf("cause = %q, want the classified connect", fields["cause"])
	}
	if fields["attempts"] != "1" {
		t.Fatalf("attempts = %q, want 1 for a single dead attempt", fields["attempts"])
	}
	requireMillis(t, fields)
}

// TestUpstreamFailureWarnOmitsAnUnnamedModel: a request that named no model
// stays unnamed on the failure line — the field is omitted, never a phantom.
func TestUpstreamFailureWarnOmitsAnUnnamedModel(t *testing.T) {
	logger, _ := logIn(t)
	warns := &warnCollector{}
	server := serverWith(t, nil, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Transport = deadDialTransport{}
		cfg.Usage = logger
		cfg.Warn = warns.warn
	})

	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{}`)))
	if recorder.Code != http.StatusBadGateway {
		t.Fatalf("want the relay's own 502, got %d", recorder.Code)
	}
	lines := warns.collected()
	if len(lines) != 1 {
		t.Fatalf("want exactly one line, got %d: %v", len(lines), lines)
	}
	_, fields := warnLineFields(t, lines[0])
	if _, present := fields["model"]; present {
		t.Fatalf("a request that named no model must not gain one on the line: %v", fields)
	}
	if fields["cause"] != "connect" {
		t.Fatalf("cause = %q, want connect", fields["cause"])
	}
}

// TestResponseHeaderDeadlineWarnsSingleAttemptWithTimeoutCause: the
// response-header deadline is a transport failure the retry path never
// retries — single attempt even with retries configured and a valid
// idempotency key — and its warn line classifies the cause as timeout and
// names the single attempt.
func TestResponseHeaderDeadlineWarnsSingleAttemptWithTimeoutCause(t *testing.T) {
	logger, _ := logIn(t)
	warns := &warnCollector{}
	var calls atomic.Int64
	transport := roundTripperFunc(func(req *http.Request) (*http.Response, error) {
		calls.Add(1)
		return nil, fmt.Errorf("timeout awaiting response headers: %w", context.DeadlineExceeded)
	})
	server := serverWith(t, nil, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Transport = transport
		cfg.Retry = Retry{MaxRetries: 2}
		cfg.Usage = logger
		cfg.Warn = warns.warn
	})

	recorder := httptest.NewRecorder()
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
	request.Header.Set("Idempotency-Key", testIdempotencyKey)
	server.ServeHTTP(recorder, request)

	if recorder.Code != http.StatusBadGateway {
		t.Fatalf("want the relay's own 502, got %d", recorder.Code)
	}
	if got := calls.Load(); got != 1 {
		t.Fatalf("the header deadline must stay single-attempt even with retries configured, the transport saw %d attempts", got)
	}
	lines := warns.collected()
	if len(lines) != 1 {
		t.Fatalf("want exactly one line, got %d: %v", len(lines), lines)
	}
	event, fields := warnLineFields(t, lines[0])
	if event != "upstream failure" {
		t.Fatalf("event = %q, want the relay-authored upstream failure event", event)
	}
	if fields["cause"] != "timeout" {
		t.Fatalf("cause = %q, want the header deadline to classify as timeout", fields["cause"])
	}
	if fields["attempts"] != "1" {
		t.Fatalf("attempts = %q, want 1 for the single attempt", fields["attempts"])
	}
	if fields["status"] != "502" {
		t.Fatalf("status = %q, want the answered 502", fields["status"])
	}
	requireMillis(t, fields)
}

// TestRetryExhaustedStatusWarnsClassifiedCauseAndAttempts: a retryable
// upstream status that exhausts the retry budget logs one warn line carrying
// the exhausted upstream status as the cause and the attempt count that ended
// the request. A 429 cause keeps the rate-limit answer shape; any other
// retryable cause is a 502.
func TestRetryExhaustedStatusWarnsClassifiedCauseAndAttempts(t *testing.T) {
	cases := []struct {
		name           string
		upstreamStatus int
		wantAnswered   int
	}{
		{"a 503 cause is answered with the relay's 502", http.StatusServiceUnavailable, http.StatusBadGateway},
		{"a 429 cause is answered with the relay's 429", http.StatusTooManyRequests, http.StatusTooManyRequests},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var calls atomic.Int64
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				calls.Add(1)
				w.WriteHeader(tc.upstreamStatus)
			}))
			defer upstream.Close()

			logger, _ := logIn(t)
			warns := &warnCollector{}
			server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
				cfg.Retry = Retry{MaxRetries: 1}
				cfg.Usage = logger
				cfg.Warn = warns.warn
			})

			recorder := httptest.NewRecorder()
			request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3"}`))
			request.Header.Set("Idempotency-Key", testIdempotencyKey)
			server.ServeHTTP(recorder, request)

			if recorder.Code != tc.wantAnswered {
				t.Fatalf("the exhausted retry must be answered with the relay's classified error, got %d, want %d", recorder.Code, tc.wantAnswered)
			}
			if got := calls.Load(); got != 2 {
				t.Fatalf("the retry budget (one retry) must be spent exactly, the upstream was contacted %d times", got)
			}
			lines := warns.collected()
			if len(lines) != 1 {
				t.Fatalf("an exhausted retry must log exactly one line, got %d: %v", len(lines), lines)
			}
			line := lines[0]
			requireNoPlantedSecrets(t, line)
			event, fields := warnLineFields(t, line)
			if event != "upstream failure" {
				t.Fatalf("event = %q, want the relay-authored upstream failure event", event)
			}
			if fields["cause"] != strconv.Itoa(tc.upstreamStatus) {
				t.Fatalf("cause = %q, want the exhausted upstream status %d", fields["cause"], tc.upstreamStatus)
			}
			if fields["attempts"] != "2" {
				t.Fatalf("attempts = %q, want the 2 attempts that ended the request", fields["attempts"])
			}
			if fields["status"] != strconv.Itoa(tc.wantAnswered) {
				t.Fatalf("status = %q, want the status the relay answered with (%d)", fields["status"], tc.wantAnswered)
			}
			if fields["request_id"] != recorder.Header().Get("X-Request-Id") {
				t.Fatalf("request_id = %q, want the request's correlation id", fields["request_id"])
			}
			requireMillis(t, fields)
		})
	}
}

// TestStreamInterruptedWarnLineCarriesCorrelationFields: the
// stream-interrupted line gains the correlation fields that apply —
// request_id, model, caller, path, status, the classified cause and the
// duration — and keeps the event naming it already carried. A stream that
// never retried carries no attempt count, and the line never carries the
// credential or a body byte.
func TestStreamInterruptedWarnLineCarriesCorrelationFields(t *testing.T) {
	logger, _ := logIn(t)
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
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions",
		strings.NewReader(`{"model":"glm5.3","stream":true,"messages":[{"role":"user","content":"`+failureLogBodyMarker+`"}]}`))
	request.Header.Set("Authorization", failureLogCredential)
	server.ServeHTTP(recorder, request)

	lines := warns.collected()
	if len(lines) != 1 {
		t.Fatalf("the truncation must log exactly once, got %d: %v", len(lines), lines)
	}
	line := lines[0]
	requireNoPlantedSecrets(t, line)
	event, fields := warnLineFields(t, line)
	if event != "upstream stream interrupted after headers were sent" {
		t.Fatalf("the line keeps the event it already carried, got %q", event)
	}
	if fields["request_id"] != recorder.Header().Get("X-Request-Id") {
		t.Fatalf("request_id = %q, want the request's correlation id", fields["request_id"])
	}
	if fields["model"] != "glm5.3" {
		t.Fatalf("model = %q, want glm5.3", fields["model"])
	}
	if want := "cred:" + fingerprint(failureLogCredential); fields["caller"] != want {
		t.Fatalf("caller = %q, want the fingerprint form %q", fields["caller"], want)
	}
	if fields["path"] != "/v1/chat/completions" {
		t.Fatalf("path = %q, want the served path", fields["path"])
	}
	if fields["status"] != "200" {
		t.Fatalf("status = %q, want the status the wire already carried", fields["status"])
	}
	if fields["cause"] != "eof" {
		t.Fatalf("cause = %q, want eof for a clean end without the terminal signal", fields["cause"])
	}
	if _, present := fields["attempts"]; present {
		t.Fatalf("a stream never retried and must carry no attempt count: %v", fields)
	}
	requireMillis(t, fields)
}

// TestStreamInterruptedFromADeadConnectionClassifiesTheCause: a stream that
// dies mid-flight on a live request context is classified from the wire error
// — a connection reset reads as reset on the line.
func TestStreamInterruptedFromADeadConnectionClassifiesTheCause(t *testing.T) {
	logger, _ := logIn(t)
	warns := &warnCollector{}
	transport := roundTripperFunc(func(req *http.Request) (*http.Response, error) {
		return &http.Response{
			StatusCode: http.StatusOK,
			Header:     http.Header{"Content-Type": []string{"text/event-stream"}},
			Body: io.NopCloser(&interruptingBody{
				data: []byte("data: first\n\n"),
				err:  &net.OpError{Op: "read", Net: "tcp", Err: syscall.ECONNRESET},
			}),
			Request: req,
		}, nil
	})
	server := serverWith(t, nil, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Transport = transport
		cfg.Usage = logger
		cfg.Warn = warns.warn
	})

	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3","stream":true}`)))

	if recorder.Code != http.StatusOK {
		t.Fatalf("the headers were already committed as 200, got %d", recorder.Code)
	}
	lines := warns.collected()
	if len(lines) != 1 {
		t.Fatalf("the truncation must log exactly once, got %d: %v", len(lines), lines)
	}
	_, fields := warnLineFields(t, lines[0])
	if fields["cause"] != "reset" {
		t.Fatalf("cause = %q, want the dead connection to classify as reset", fields["cause"])
	}
	if fields["status"] != "200" {
		t.Fatalf("status = %q, want the answered 200", fields["status"])
	}
	requireMillis(t, fields)
}

// TestIdleAbortWarnsTheTimeoutCause: a negotiated stream the idle bound
// aborts classifies the interruption as timeout on the line — the bound is
// the relay's own, not a wire fault — and the abort still counts as exactly
// one interruption.
func TestIdleAbortWarnsTheTimeoutCause(t *testing.T) {
	logger, _ := logIn(t)
	warns := &warnCollector{}
	release := make(chan struct{})
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		w.WriteHeader(http.StatusOK)
		_, _ = io.WriteString(w, "data: first\n\n")
		if flusher, ok := w.(http.Flusher); ok {
			flusher.Flush()
		}
		// Hold the stream open with no further byte: the relay's idle bound
		// is the only thing that can end it.
		select {
		case <-release:
		case <-r.Context().Done():
		}
	}))
	defer upstream.Close()
	defer close(release)

	server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.StreamIdleTimeout = 150 * time.Millisecond
		cfg.Usage = logger
		cfg.Warn = warns.warn
	})

	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3","stream":true}`)))

	if recorder.Code != http.StatusOK {
		t.Fatalf("the headers were already committed as 200, got %d", recorder.Code)
	}
	if got := server.Metrics.StreamInterrupted.Load(); got != 1 {
		t.Fatalf("the idle abort must count as an interruption, got %d", got)
	}
	lines := warns.collected()
	if len(lines) != 1 {
		t.Fatalf("the abort must be logged exactly once, got %d: %v", len(lines), lines)
	}
	_, fields := warnLineFields(t, lines[0])
	if fields["cause"] != "timeout" {
		t.Fatalf("cause = %q, want the idle bound to classify as timeout", fields["cause"])
	}
	requireMillis(t, fields)
}

// TestClientDepartureBeforeTheTerminalSignalCountsAndWarns: a client that
// leaves while the stream has not yet carried its terminal completion signal
// is a departure: nan_proxy_stream_client_left_total moves and exactly one
// warn line logs the departure with the correlation fields that apply — and
// never the credential or a body byte. The interruption counter stays at 0: a
// departure is not upstream distress.
func TestClientDepartureBeforeTheTerminalSignalCountsAndWarns(t *testing.T) {
	logger, path := logIn(t)
	warns := &warnCollector{}

	released := make(chan struct{})
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		w.WriteHeader(http.StatusOK)
		_, _ = io.WriteString(w, "data: first\n\n")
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

	// A real listener, because a departure only exists on a real connection.
	done := make(chan struct{})
	relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		server.ServeHTTP(w, r)
		close(done)
	}))
	defer relaySrv.Close()

	reqCtx, cancel := context.WithCancel(context.Background())
	defer cancel()
	request, err := http.NewRequestWithContext(reqCtx, http.MethodPost, relaySrv.URL+"/v1/chat/completions",
		strings.NewReader(`{"model":"glm5.3","stream":true,"messages":[{"role":"user","content":"`+failureLogBodyMarker+`"}]}`))
	if err != nil {
		t.Fatalf("build the client request: %v", err)
	}
	request.Header.Set("Authorization", failureLogCredential)
	resp, err := http.DefaultClient.Do(request)
	if err != nil {
		t.Fatalf("the relay must answer the streaming request: %v", err)
	}
	defer resp.Body.Close()

	wireLine, err := bufio.NewReader(resp.Body).ReadBytes('\n')
	if err != nil || string(wireLine) != "data: first\n" {
		t.Fatalf("the client must receive the first chunk before leaving, got %q (err %v)", wireLine, err)
	}
	// The client leaves before any terminal completion signal.
	cancel()

	select {
	case <-done:
	case <-time.After(15 * time.Second):
		t.Fatal("the relay never finished the request after the client left")
	}

	if got := server.Metrics.StreamClientLeft.Load(); got != 1 {
		t.Fatalf("a departure before the terminal signal must move the client-left counter, got %d", got)
	}
	if got := server.Metrics.StreamInterrupted.Load(); got != 0 {
		t.Fatalf("a departure is not an interruption, got %d", got)
	}
	lines := warns.collected()
	if len(lines) != 1 {
		t.Fatalf("the departure must log exactly one line, got %d: %v", len(lines), lines)
	}
	line := lines[0]
	requireNoPlantedSecrets(t, line)
	event, fields := warnLineFields(t, line)
	if event != "client departure before the terminal completion signal" {
		t.Fatalf("event = %q, want the departure event", event)
	}
	if fields["request_id"] != resp.Header.Get("X-Request-Id") {
		t.Fatalf("request_id = %q, want the request's correlation id %q", fields["request_id"], resp.Header.Get("X-Request-Id"))
	}
	if fields["model"] != "glm5.3" {
		t.Fatalf("model = %q, want glm5.3", fields["model"])
	}
	if want := "cred:" + fingerprint(failureLogCredential); fields["caller"] != want {
		t.Fatalf("caller = %q, want the fingerprint form %q", fields["caller"], want)
	}
	if fields["path"] != "/v1/chat/completions" {
		t.Fatalf("path = %q, want the served path", fields["path"])
	}
	if fields["status"] != "200" {
		t.Fatalf("status = %q, want the status the wire already carried", fields["status"])
	}
	if _, present := fields["cause"]; present {
		t.Fatalf("a departure is not an upstream fault and carries no cause: %v", fields)
	}
	if _, present := fields["attempts"]; present {
		t.Fatalf("a departure carries no attempt count: %v", fields)
	}
	requireMillis(t, fields)
	records := readLog(t, path)
	if len(records) != 1 || records[0].StreamInterrupted || records[0].UpstreamError {
		t.Fatalf("a departing client must not mark the record as an upstream failure, got %+v", records)
	}
}

// TestClientCloseAfterTheTerminalSignalIsNotADeparture: a client that closes
// after the stream already carried its terminal completion signal is a clean
// end, not a departure: nan_proxy_stream_client_left_total does not move and
// nothing is logged — the narrowing that splits the counter.
func TestClientCloseAfterTheTerminalSignalIsNotADeparture(t *testing.T) {
	logger, path := logIn(t)
	warns := &warnCollector{}

	released := make(chan struct{})
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		w.WriteHeader(http.StatusOK)
		_, _ = io.WriteString(w, strings.Join([]string{
			`data: {"choices":[{"delta":{"content":"hola"}}]}`,
			``,
			`data: {"choices":[{"delta":{},"finish_reason":"stop"}]}`,
			``,
			`data: [DONE]`,
			``,
		}, "\n"))
		if flusher, ok := w.(http.Flusher); ok {
			flusher.Flush()
		}
		// Hold the stream open after the terminal signal until the client
		// leaves or the test releases it.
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

	// A real listener, because a client close only exists on a real connection.
	done := make(chan struct{})
	relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		server.ServeHTTP(w, r)
		close(done)
	}))
	defer relaySrv.Close()

	reqCtx, cancel := context.WithCancel(context.Background())
	defer cancel()
	request, err := http.NewRequestWithContext(reqCtx, http.MethodPost, relaySrv.URL+"/v1/chat/completions",
		strings.NewReader(`{"model":"glm5.3","stream":true}`))
	if err != nil {
		t.Fatalf("build the client request: %v", err)
	}
	resp, err := http.DefaultClient.Do(request)
	if err != nil {
		t.Fatalf("the relay must answer the streaming request: %v", err)
	}
	defer resp.Body.Close()

	// Read until the terminal completion signal arrives, then close: the
	// stream already carried it, so the close is not a departure.
	reader := bufio.NewReader(resp.Body)
	for {
		line, err := reader.ReadBytes('\n')
		if err != nil {
			t.Fatalf("the stream must carry its terminal signal before the client closes: %v", err)
		}
		if strings.TrimSpace(string(line)) == "data: [DONE]" {
			break
		}
	}
	cancel()

	select {
	case <-done:
	case <-time.After(15 * time.Second):
		t.Fatal("the relay never finished the request after the client left")
	}

	if got := server.Metrics.StreamClientLeft.Load(); got != 0 {
		t.Fatalf("a post-terminal close is not a departure: client-left counted = %d, want 0", got)
	}
	if got := server.Metrics.StreamInterrupted.Load(); got != 0 {
		t.Fatalf("a post-terminal close is not an interruption either, got %d", got)
	}
	if got := warns.count(); got != 0 {
		t.Fatalf("a post-terminal close must log nothing, got %d lines", got)
	}
	records := readLog(t, path)
	if len(records) != 1 || records[0].StreamInterrupted || records[0].UpstreamError {
		t.Fatalf("the record stays clean after a post-terminal close, got %+v", records)
	}
	if got := answeredStatus(t, records[0]); got != http.StatusOK {
		t.Fatalf("the record keeps the answered 200, got %d", got)
	}
}

// failureInjectionModel is the client-controlled model a forged request names:
// a raw space, a newline that tries to forge a second model field, a carriage
// return, a tab, an ESC and a C1 control byte. The relay is byte-transparent,
// so the body carries these bytes raw and the model the relay reads from it
// carries them raw too — the failure line must render them without letting any
// byte split the line, forge a token or color a terminal.
const failureInjectionModel = "evil model\nmodel=spoofed\r\t\x1b\x85"

// failureInjectionModelEscaped is the only form the injected bytes may travel:
// every byte outside the failure token set, percent-encoded.
const failureInjectionModelEscaped = "evil%20model%0Amodel%3Dspoofed%0D%09%1B%85"

// requireSingleTokenLine asserts the line is exactly one line — every byte a
// printable ASCII character, so no newline, carriage return, tab, ESC, DEL or
// C1 byte ever splits or colors it — and parses it into its event and fields
// with no repeated field.
func requireSingleTokenLine(t *testing.T, line string) map[string]string {
	t.Helper()
	for i := 0; i < len(line); i++ {
		if b := line[i]; b < 0x20 || b > 0x7E {
			t.Fatalf("the warn line carries the raw control byte %#02x at offset %d: %q", b, i, line)
		}
	}
	_, fields := warnLineFields(t, line)
	return fields
}

// TestFailureWarnLineEscapesAClientControlledModel: a forged request names a
// model whose raw bytes try to split the failure line and forge a second model
// field. The failure stays exactly one line: the injected bytes travel only in
// percent-encoded form, no token is forged, the benign fields keep their shape,
// and no body or credential byte appears.
func TestFailureWarnLineEscapesAClientControlledModel(t *testing.T) {
	logger, _ := logIn(t)
	warns := &warnCollector{}
	server := serverWith(t, nil, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Transport = deadDialTransport{}
		cfg.Usage = logger
		cfg.Warn = warns.warn
	})

	recorder := httptest.NewRecorder()
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions",
		strings.NewReader(`{"model":"`+failureInjectionModel+`","messages":[{"role":"user","content":"`+failureLogBodyMarker+`"}]}`))
	request.Header.Set("Authorization", failureLogCredential)
	server.ServeHTTP(recorder, request)

	if recorder.Code != http.StatusBadGateway {
		t.Fatalf("a dead upstream must be answered with the relay's own 502, got %d", recorder.Code)
	}
	lines := warns.collected()
	if len(lines) != 1 {
		t.Fatalf("one failure must log exactly one line, got %d: %q", len(lines), lines)
	}
	line := lines[0]
	requireNoPlantedSecrets(t, line)
	fields := requireSingleTokenLine(t, line)
	if fields["model"] != failureInjectionModelEscaped {
		t.Fatalf("model = %q, want the injected bytes in percent-encoded form only", fields["model"])
	}
	if strings.Contains(line, "model=spoofed") {
		t.Fatalf("the injected newline forged a model token: %q", line)
	}
	if fields["path"] != "/v1/chat/completions" || fields["cause"] != "connect" || fields["status"] != "502" {
		t.Fatalf("the benign fields must keep their shape, got %v", fields)
	}
}

// TestFailureWarnLineKeepsBenignValuesAndEscapesUnsafeOnes: the serializer
// contract itself — a benign value travels byte-identical to the shape
// providers/nan/README.md documents, while every unsafe byte of any field,
// including the request path, travels only percent-encoded, so one failure
// stays exactly one structured key=value line.
func TestFailureWarnLineKeepsBenignValuesAndEscapesUnsafeOnes(t *testing.T) {
	warns := &warnCollector{}
	server := serverWith(t, nil, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Transport = deadDialTransport{}
		cfg.Warn = warns.warn
	})

	server.warnFailure("upstream failure",
		failureField{"request_id", "a1b2c3d4"},
		failureField{"model", "deepseek-v4-flash"},
		failureField{"caller", "cred:0123abcd4567ef89/ip:192.168.1.10:5555"},
		failureField{"path", "/v1/chat/completions"},
		failureField{"status", "502"},
		failureField{"cause", "connect"},
		failureField{"attempts", "1"},
		failureField{"duration_ms", "12"},
	)
	server.warnFailure("upstream failure",
		failureField{"request_id", "a1b2c3d4"},
		failureField{"model", failureInjectionModel},
		failureField{"caller", "cred:0123abcd4567ef89/ip:192.168.1.10:5555"},
		failureField{"path", "/v1/chat/ evil\nmodel=spoofed\x1b\x9b"},
		failureField{"status", "502"},
		failureField{"cause", "connect"},
	)
	lines := warns.collected()
	if len(lines) != 2 {
		t.Fatalf("want the two lines the serializer emitted, got %d: %q", len(lines), lines)
	}
	wantBenign := "nan-proxy: upstream failure request_id=a1b2c3d4 model=deepseek-v4-flash caller=cred:0123abcd4567ef89/ip:192.168.1.10:5555 path=/v1/chat/completions status=502 cause=connect attempts=1 duration_ms=12"
	if lines[0] != wantBenign {
		t.Fatalf("a benign value must travel byte-identical to the documented shape:\n got %q\nwant %q", lines[0], wantBenign)
	}
	fields := requireSingleTokenLine(t, lines[1])
	if fields["model"] != failureInjectionModelEscaped {
		t.Fatalf("model = %q, want the injected bytes in percent-encoded form only", fields["model"])
	}
	if wantPath := "/v1/chat/%20evil%0Amodel%3Dspoofed%1B%9B"; fields["path"] != wantPath {
		t.Fatalf("path = %q, want the injected path bytes encoded only", fields["path"])
	}
	if strings.Contains(lines[1], "model=spoofed") {
		t.Fatalf("the injected newline forged a model token: %q", lines[1])
	}
}
