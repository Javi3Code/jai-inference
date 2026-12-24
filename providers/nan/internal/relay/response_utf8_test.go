package relay

// The response encoding validity contract (ODD nan-failure-observability T2,
// spec S1): every forwarded response body is checked for UTF-8
// well-formedness as it is relayed — incrementally and streaming-safe. A
// multi-byte character split across two reads/chunks never counts (at most the
// partial rune tail carries across reads); the body is never buffered, never
// delayed, and the bytes on the wire are unchanged.
//
// A forwarded body that carries invalid UTF-8 moves nan_proxy_response_invalid_
// utf8_total exactly once per response — however many invalid sequences the
// body held — marks the usage record with the optional
// response_invalid_utf8: true field and emits exactly one warn line through
// T1's correlated failure-line shape carrying request_id, model, caller,
// path, status, the invalid byte count and duration_ms. A valid response —
// including one whose multi-byte characters straddle chunk boundaries — never
// moves the counter, never marks the record and never warns. No line ever
// carries a body byte.

import (
	"bytes"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"strings"
	"testing"

	"github.com/Javi3Code/nan-proxy/internal/gates"
)

// responseInvalidUTF8Marker is the planted body marker: no warn line and no
// usage log line may ever repeat a response body byte.
const responseInvalidUTF8Marker = "TOPSECRET-RESPONSE-BODY-MARKER"

// utf8SplitSource is the valid multi-byte source: a 2-byte rune (é, C3 A9), a
// 3-byte rune (→, E2 86 92) and a 4-byte rune (🌍, F0 9F 8C 8D), each split
// across a chunk boundary in turn.
var utf8SplitSource = []byte("héllo→\U0001F30D ok")

// chunkedReader hands its chunks out one Read at a time, so a test pins the
// exact read boundaries the validator must survive.
type chunkedReader struct {
	chunks [][]byte
}

func (r *chunkedReader) Read(p []byte) (int, error) {
	for len(r.chunks) > 0 && len(r.chunks[0]) == 0 {
		r.chunks = r.chunks[1:]
	}
	if len(r.chunks) == 0 {
		return 0, io.EOF
	}
	n := copy(p, r.chunks[0])
	r.chunks[0] = r.chunks[0][n:]
	return n, nil
}

// forwardAll drives a validator the way the stream drives it: every chunk the
// validator forwards is confirmed once it reaches the caller, and a clean end
// finishes the validator — the tail of a truncated rune counted there. It
// returns the bytes the validator forwarded, for the byte-identity check.
func forwardAll(validator *utf8Validator) ([]byte, error) {
	var got []byte
	buffer := make([]byte, 64)
	for {
		n, err := validator.Read(buffer)
		if n > 0 {
			validator.confirm(buffer[:n])
			got = append(got, buffer[:n]...)
		}
		if err != nil {
			if errors.Is(err, io.EOF) {
				validator.finish()
				return got, nil
			}
			return got, err
		}
	}
}

// TestUTF8ValidatorCarriesASplitRuneWithoutCounting: a valid multi-byte
// character split across chunk boundaries never counts. Every split position of
// the valid source — and every single-byte read — passes the bytes through
// unchanged and moves no invalid count.
func TestUTF8ValidatorCarriesASplitRuneWithoutCounting(t *testing.T) {
	// Every two-chunk split position, including every boundary inside a rune.
	for split := 1; split < len(utf8SplitSource); split++ {
		validator := newUTF8Validator(&chunkedReader{chunks: [][]byte{
			utf8SplitSource[:split], utf8SplitSource[split:],
		}})
		got, err := forwardAll(validator)
		if err != nil {
			t.Fatalf("split %d: the validator must forward every byte: %v", split, err)
		}
		if !bytes.Equal(got, utf8SplitSource) {
			t.Fatalf("split %d: the forwarded bytes changed: got %q", split, got)
		}
		if got := validator.InvalidBytes(); got != 0 {
			t.Fatalf("split %d: a valid split rune must never count, got %d invalid bytes", split, got)
		}
	}
	// Every single-byte read: the tail carries across every boundary.
	validator := newUTF8Validator(&chunkedReader{chunks: bytesSplit(utf8SplitSource, 1)})
	got, err := forwardAll(validator)
	if err != nil {
		t.Fatalf("single-byte reads: %v", err)
	}
	if !bytes.Equal(got, utf8SplitSource) || validator.InvalidBytes() != 0 {
		t.Fatalf("single-byte reads must stay clean and byte-identical, got %q (%d invalid)", got, validator.InvalidBytes())
	}
}

// bytesSplit cuts src into chunks of exactly size bytes.
func bytesSplit(src []byte, size int) [][]byte {
	var chunks [][]byte
	for len(src) > 0 {
		n := min(size, len(src))
		chunks = append(chunks, src[:n])
		src = src[n:]
	}
	return chunks
}

// TestUTF8ValidatorCountsInvalidSequences: an invalid sequence counts its own
// bytes — a lone 0xFF, a truncated rune at EOF, a bad continuation, a surrogate
// or an overlong lead — while the forwarded bytes stay byte-identical.
func TestUTF8ValidatorCountsInvalidSequences(t *testing.T) {
	cases := []struct {
		name  string
		input []byte
		want  int
	}{
		{"a valid body stays clean", []byte(`{"ok":true}`), 0},
		{"a lone 0xFF counts one byte", []byte("a\xFFb"), 1},
		{"a truncated rune at EOF counts its tail", []byte("a\xE4\xB8"), 2},
		{"a truncated 4-byte rune at EOF counts its tail", []byte("\xF0\x9F\x8C"), 3},
		{"a bad continuation counts the failed sequence", []byte("\xE4\x41"), 1},
		{"a surrogate sequence counts every byte", []byte("\xED\xA0\x80"), 3},
		{"an overlong lead and its stray continuation count", []byte("\xC0\x80"), 2},
		{"two invalid sequences count every invalid byte", []byte("\xFF\xC0\x80"), 3},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			validator := newUTF8Validator(bytes.NewReader(tc.input))
			got, err := forwardAll(validator)
			if err != nil {
				t.Fatalf("the validator must forward every byte: %v", err)
			}
			if !bytes.Equal(got, tc.input) {
				t.Fatalf("the forwarded bytes changed: got %q, want %q", got, tc.input)
			}
			if got := validator.InvalidBytes(); got != tc.want {
				t.Fatalf("invalid bytes = %d, want %d", got, tc.want)
			}
		})
	}
}

// TestInvalidUTF8ResponseBodyCountsMarksAndWarnsOnce: a forwarded body carrying
// invalid UTF-8 — here two invalid sequences — moves nan_proxy_response_invalid_
// utf8_total exactly once, marks the record response_invalid_utf8: true and
// emits exactly one correlated warn line carrying the invalid byte count. The
// bytes on the wire are unchanged, and no line ever carries a body byte.
func TestInvalidUTF8ResponseBodyCountsMarksAndWarnsOnce(t *testing.T) {
	body := append([]byte(`{"text":"`+responseInvalidUTF8Marker), []byte("\xFF\xC0\x80")...)
	body = append(body, []byte(`"}`)...)

	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write(body)
	}))
	defer upstream.Close()

	logger, path := logIn(t)
	warns := &warnCollector{}
	server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Usage = logger
		cfg.Warn = warns.warn
	})

	recorder := httptest.NewRecorder()
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions",
		strings.NewReader(`{"model":"glm5.3","messages":[{"role":"user","content":"hi"}]}`))
	request.Header.Set("Authorization", failureLogCredential)
	server.ServeHTTP(recorder, request)

	if recorder.Code != http.StatusOK {
		t.Fatalf("the upstream answered 200, got %d", recorder.Code)
	}
	if !bytes.Equal(recorder.Body.Bytes(), body) {
		t.Fatalf("the bytes on the wire must be unchanged, got %q", recorder.Body.Bytes())
	}
	if got := server.Metrics.ResponseInvalidUTF8.Load(); got != 1 {
		t.Fatalf("invalid UTF-8 responses counted = %d, want exactly 1: one per response however many invalid sequences it holds", got)
	}
	if got := server.Metrics.StreamInterrupted.Load(); got != 0 {
		t.Fatalf("invalid UTF-8 is not an interruption, got %d", got)
	}
	lines := warns.collected()
	if len(lines) != 1 {
		t.Fatalf("exactly one warn line per invalid response, got %d: %v", len(lines), lines)
	}
	line := lines[0]
	if strings.Contains(line, responseInvalidUTF8Marker) || strings.Contains(line, "\xFF") {
		t.Fatalf("the warn line must never carry a body byte: %q", line)
	}
	event, fields := warnLineFields(t, line)
	if event != "response body carried invalid UTF-8" {
		t.Fatalf("event = %q, want the response encoding event", event)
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
		t.Fatalf("status = %q, want the status the wire carried", fields["status"])
	}
	if fields["invalid_bytes"] != "3" {
		t.Fatalf("invalid_bytes = %q, want 3 (the two invalid sequences' bytes)", fields["invalid_bytes"])
	}
	requireMillis(t, fields)

	records := readLog(t, path)
	if len(records) != 1 {
		t.Fatalf("want exactly one record, got %d", len(records))
	}
	if !records[0].ResponseInvalidUTF8 {
		t.Fatalf("the record must carry response_invalid_utf8: true, got %+v", records[0])
	}
	if records[0].UpstreamError || records[0].StreamInterrupted {
		t.Fatalf("invalid UTF-8 is its own fact, not upstream distress: %+v", records[0])
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read the usage log: %v", err)
	}
	if strings.Contains(string(raw), responseInvalidUTF8Marker) {
		t.Fatal("the usage log must never carry a response body byte")
	}
}

// TestSplitMultiByteAcrossChunksEndToEndStaysClean: a valid multi-byte
// character split across two reads of the forwarded body — the relay's read
// boundary cutting a rune in half — never counts, never marks and never warns.
func TestSplitMultiByteAcrossChunksEndToEndStaysClean(t *testing.T) {
	full := []byte(`{"text":"ok\U0001F30D done"}`)
	// Split inside the 4-byte rune: the first chunk ends mid-sequence.
	cut := bytes.IndexByte(full, 0xF0) + 2
	body := &chunkedReader{chunks: [][]byte{full[:cut], full[cut:]}}

	transport := roundTripperFunc(func(req *http.Request) (*http.Response, error) {
		return &http.Response{
			StatusCode: http.StatusOK,
			Header:     http.Header{"Content-Type": []string{"application/json"}},
			Body:       io.NopCloser(body),
			Request:    req,
		}, nil
	})

	logger, path := logIn(t)
	warns := &warnCollector{}
	server := serverWith(t, nil, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Transport = transport
		cfg.Usage = logger
		cfg.Warn = warns.warn
	})

	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions",
		strings.NewReader(`{"model":"glm5.3"}`)))

	if !bytes.Equal(recorder.Body.Bytes(), full) {
		t.Fatalf("the bytes on the wire must be unchanged, got %q", recorder.Body.Bytes())
	}
	if got := server.Metrics.ResponseInvalidUTF8.Load(); got != 0 {
		t.Fatalf("a split valid rune must never count, got %d", got)
	}
	if got := warns.count(); got != 0 {
		t.Fatalf("a split valid rune must never warn, got %d lines", got)
	}
	records := readLog(t, path)
	if len(records) != 1 || records[0].ResponseInvalidUTF8 {
		t.Fatalf("a split valid rune must never mark the record, got %+v", records)
	}
}

// TestInvalidUTF8BytesThatNeverReachTheCallerNeverCount pins R3-002: the
// invalid-UTF-8 signal reflects only bytes actually forwarded. Here the body's
// invalid sequence lands in the chunk whose write fails — those bytes never
// reach the caller — so the counter does not move, the record stays unmarked
// and no encoding line logs. The failed write is a departure like any other:
// it counts and warns on its own, never as an encoding fact.
func TestInvalidUTF8BytesThatNeverReachTheCallerNeverCount(t *testing.T) {
	logger, path := logIn(t)
	warns := &warnCollector{}

	// The body's chunks, one per read: the invalid sequence lands in the
	// chunk whose write fails.
	body := &chunkedReader{chunks: [][]byte{
		[]byte(`{"text":"`),
		[]byte("\xFF\xC0\x80"),
		[]byte(`"}`),
	}}
	transport := roundTripperFunc(func(req *http.Request) (*http.Response, error) {
		return &http.Response{
			StatusCode: http.StatusOK,
			Header:     http.Header{"Content-Type": []string{"application/json"}},
			Body:       io.NopCloser(body),
			Request:    req,
		}, nil
	})

	server := serverWith(t, nil, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Transport = transport
		cfg.Usage = logger
		cfg.Warn = warns.warn
	})

	writer := &markerFailingWriter{inner: httptest.NewRecorder(), marker: []byte{0xFF}}
	server.ServeHTTP(writer, httptest.NewRequest(http.MethodPost, "/v1/chat/completions",
		strings.NewReader(`{"model":"glm5.3"}`)))

	if got := server.Metrics.ResponseInvalidUTF8.Load(); got != 0 {
		t.Fatalf("invalid bytes that never reached the caller must never count: invalid UTF-8 responses counted = %d, want 0", got)
	}
	// The failed write is a departure: it moves the client-left counter and
	// logs exactly the departure line — no encoding line beside it.
	if got := server.Metrics.StreamClientLeft.Load(); got != 1 {
		t.Fatalf("the failed write is a departure: client-left counted = %d, want 1", got)
	}
	lines := warns.collected()
	if len(lines) != 1 {
		t.Fatalf("only the departure may log, got %d lines: %v", len(lines), lines)
	}
	event, _ := warnLineFields(t, lines[0])
	if event != "client departure before the terminal completion signal" {
		t.Fatalf("event = %q, want the departure event and no encoding line", event)
	}
	records := readLog(t, path)
	if len(records) != 1 {
		t.Fatalf("want exactly one record, got %d", len(records))
	}
	if records[0].ResponseInvalidUTF8 {
		t.Fatalf("the record must stay unmarked for bytes the caller never saw: %+v", records[0])
	}
	if records[0].StreamInterrupted || records[0].UpstreamError {
		t.Fatalf("a departure is not upstream distress: %+v", records[0])
	}
}

// TestSSEBodyWithASplitEmojiAcrossChunksStaysClean: the negotiated SSE stream
// carries a split emoji across chunks and its terminal completion signal — the
// stream stays clean: no encoding count, no warn line, no record mark, and the
// stream is not interrupted either.
func TestSSEBodyWithASplitEmojiAcrossChunksStaysClean(t *testing.T) {
	frame := []byte("data: {\"choices\":[{\"delta\":{\"content\":\"ok\U0001F30D\"}}]}\n\n" +
		"data: [DONE]\n\n")
	cut := bytes.IndexByte(frame, 0xF0) + 2
	body := &chunkedReader{chunks: [][]byte{frame[:cut], frame[cut:]}}

	transport := roundTripperFunc(func(req *http.Request) (*http.Response, error) {
		return &http.Response{
			StatusCode: http.StatusOK,
			Header:     http.Header{"Content-Type": []string{"text/event-stream"}},
			Body:       io.NopCloser(body),
			Request:    req,
		}, nil
	})

	logger, path := logIn(t)
	warns := &warnCollector{}
	server := serverWith(t, nil, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.Transport = transport
		cfg.Usage = logger
		cfg.Warn = warns.warn
	})

	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions",
		strings.NewReader(`{"model":"glm5.3","stream":true}`)))

	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200", recorder.Code)
	}
	if !bytes.Equal(recorder.Body.Bytes(), frame) {
		t.Fatalf("the SSE bytes on the wire must be unchanged, got %q", recorder.Body.Bytes())
	}
	if got := server.Metrics.ResponseInvalidUTF8.Load(); got != 0 {
		t.Fatalf("a split valid emoji must never count, got %d", got)
	}
	if got := server.Metrics.StreamInterrupted.Load(); got != 0 {
		t.Fatalf("the stream carried its terminal signal, got %d interruptions", got)
	}
	if got := warns.count(); got != 0 {
		t.Fatalf("a clean split-emoji stream must never warn, got %d lines", got)
	}
	records := readLog(t, path)
	if len(records) != 1 || records[0].ResponseInvalidUTF8 || records[0].StreamInterrupted {
		t.Fatalf("a clean split-emoji stream must leave the record unmarked, got %+v", records)
	}
}
