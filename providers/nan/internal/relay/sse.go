package relay

// The negotiated SSE answer on the chat completions path carries its terminal
// completion signal in the stream itself: a `data: [DONE]` payload, or a JSON
// chunk whose finish_reason is non-null. A stream that reaches a clean EOF
// without ever carrying one is an interrupted stream — the caller saw a
// partial answer the upstream never closed off — so the relay observes the
// stream's lines for that signal without ever buffering or delaying it, and
// bounds its per-line memory: a line longer than sseLineBoundBytes is opaque.
//
// This file also carries the idle bound NAN_PROXY_STREAM_IDLE_TIMEOUT sets: a
// watchdog that cancels the derived per-request context when a negotiated
// stream produces no byte for longer than the bound, so a stalled upstream
// releases its slot within a bounded wait and the abort is classified exactly
// like a truncation.

import (
	"bytes"
	"context"
	"io"
	"net/http"
	"regexp"
	"strings"
	"time"
)

// sseLineBoundBytes bounds the per-line memory of the terminal detector: the
// line buffer never grows past this bound. A line longer than the bound is
// treated as opaque — dropped from inspection, never grown without limit — and
// the scan continues with the next line, so one oversized line can neither
// exhaust memory nor blind the detector.
const sseLineBoundBytes = 64 * 1024

// sseFinishReasonPattern reads a JSON chunk's finish_reason as non-null: the
// opening quote of a string value ("stop", "length", "tool_calls",
// "content_filter") is the signal; `"finish_reason": null` carries no opening
// quote and never matches. The pattern is a bounded scan over the line, the
// same shape the telemetry patterns carry — never a parse of the stream a
// megabyte at a time.
var sseFinishReasonPattern = regexp.MustCompile(`"finish_reason"\s*:\s*"`)

// sseDonePayload is the terminal sentinel an OpenAI-compatible stream ends
// with: the `data: [DONE]` payload.
var sseDonePayload = []byte("[DONE]")

// isNegotiatedSSE reports whether the response is the negotiated SSE answer
// the truncation detector and the idle bound apply to: a 2xx answer on the
// chat completions path whose upstream Content-Type is text/event-stream.
// Every other body — and every non-2xx answer — behaves exactly as before.
func isNegotiatedSSE(path string, response *http.Response) bool {
	return path == "/v1/chat/completions" &&
		response.StatusCode >= 200 && response.StatusCode < 300 &&
		strings.Contains(response.Header.Get("Content-Type"), "text/event-stream")
}

// sseTerminalWatch observes one negotiated SSE stream for its terminal
// completion signal. It tees: Read forwards every byte unchanged from its
// source and scans the completed lines, so the stream is never buffered or
// delayed — the bytes travel as they arrive.
type sseTerminalWatch struct {
	source io.Reader
	// line is the bounded buffer of the line being scanned: the bytes since
	// the last newline, never longer than sseLineBoundBytes.
	line []byte
	// done reports the terminal signal was seen on the read side: a `data: [DONE]`
	// payload or a JSON chunk whose finish_reason is non-null.
	done bool
	// delivered reports the terminal signal reached the caller: seen on the
	// read side and written successfully (advisory R3-001). The departure
	// decision reads this, never terminal(): a signal marked while reading but
	// whose write failed never reached the caller, so the caller that failed
	// that write left before the terminal signal was delivered — a real
	// departure.
	delivered bool
	// progress, when set, receives a signal after every read that produced a
	// byte: the idle watchdog resets its bound on each signal, so the bound is
	// a per-idle-gap bound and never a per-stream one. Buffered 1 and never
	// blocking: a signal that finds the slot full is a byte that is flowing,
	// and the next byte resets the bound anyway.
	progress chan struct{}
}

// Read forwards the source's bytes unchanged and scans what completed.
func (w *sseTerminalWatch) Read(p []byte) (int, error) {
	n, err := w.source.Read(p)
	if n > 0 {
		if w.progress != nil {
			select {
			case w.progress <- struct{}{}:
			default:
			}
		}
		if !w.done {
			w.scan(p[:n])
		}
	}
	return n, err
}

// scan walks the bytes of the chunk line by line: a newline ends a line, and
// a line that outgrows the bound is dropped as opaque before it can grow
// without limit. Once the terminal signal is seen the scan stops: nothing
// after it can change the answer, and the buffer stays flat.
func (w *sseTerminalWatch) scan(chunk []byte) {
	for _, b := range chunk {
		if b == '\n' {
			w.inspectLine(w.line)
			w.line = w.line[:0]
			continue
		}
		w.line = append(w.line, b)
		if len(w.line) > sseLineBoundBytes {
			// An oversized line is opaque: drop it and keep scanning.
			w.line = w.line[:0]
		}
	}
}

// inspectLine reads one complete SSE line for the terminal completion signal.
// Only a `data:` payload can carry it: `data: [DONE]`, or a JSON chunk whose
// finish_reason is non-null. Every other line — event:, id:, a comment, a
// partial chunk — is not a terminal.
func (w *sseTerminalWatch) inspectLine(line []byte) {
	if w.done {
		return
	}
	trimmed := bytes.TrimSpace(bytes.TrimRight(line, "\r"))
	if !bytes.HasPrefix(trimmed, []byte("data:")) {
		return
	}
	payload := bytes.TrimSpace(trimmed[len("data:"):])
	if bytes.Equal(payload, sseDonePayload) {
		w.done = true
		return
	}
	if sseFinishReasonPattern.Match(payload) {
		w.done = true
	}
}

// terminal reports whether the read side has seen the terminal completion
// signal. It says nothing about delivery: the departure decision reads
// terminalDelivered, never this.
func (w *sseTerminalWatch) terminal() bool { return w.done }

// terminalDelivered reports the terminal completion signal was actually
// delivered to the caller: marked on the read side and written successfully.
func (w *sseTerminalWatch) terminalDelivered() bool { return w.delivered }

// markWritten confirms the bytes just read — the chunk the read side scanned —
// reached the caller: the write of them landed. A terminal signal seen on the
// read side is delivered from here on; a failed write never calls this, so a
// signal whose write failed stays undelivered and the caller that failed it is
// a real departure.
func (w *sseTerminalWatch) markWritten() {
	if w.done {
		w.delivered = true
	}
}

// armIdleWatchdog runs the idle bound against the stream: a timer that resets
// on every byte the read path signals and cancels the derived per-request
// context when the stream produces no byte for longer than idle. The blocked
// body read then fails and the abort is classified exactly like a truncation.
// The watchdog exits when the request ends: the derived context is cancelled
// by the request's own cleanup.
func (w *sseTerminalWatch) armIdleWatchdog(ctx context.Context, cancel context.CancelFunc, idle time.Duration) {
	if w.progress == nil {
		w.progress = make(chan struct{}, 1)
	}
	go func() {
		timer := time.NewTimer(idle)
		defer timer.Stop()
		for {
			select {
			case <-ctx.Done():
				return
			case <-timer.C:
				// No byte for longer than the bound: abort the upstream call.
				cancel()
				return
			case <-w.progress:
				// A byte arrived: the bound is a per-idle-gap bound.
				if !timer.Stop() {
					select {
					case <-timer.C:
					default:
					}
				}
				timer.Reset(idle)
			}
		}
	}()
}
