package relay

import (
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/Javi3Code/nan-proxy/internal/gates"
)

// TestStreamIdleTimeoutAbortsAStalledStreamAndFreesTheSlot: a negotiated SSE
// stream that produces no byte for longer than the bound is aborted — the
// derived per-request context is cancelled and the read fails — and the abort
// is classified exactly like a truncation: stream_interrupted on the record,
// the counter, the warn line, and the slot released on return.
func TestStreamIdleTimeoutAbortsAStalledStreamAndFreesTheSlot(t *testing.T) {
	logger, path := logIn(t)
	warns := &warnCollector{}
	release := make(chan struct{})
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		w.WriteHeader(http.StatusOK)
		_, _ = io.WriteString(w, "data: first\n\n")
		if flusher, ok := w.(http.Flusher); ok {
			flusher.Flush()
		}
		// Hold the stream open with no further byte: the relay's idle bound is
		// the only thing that can end it.
		select {
		case <-release:
		case <-r.Context().Done():
		}
	}))
	defer upstream.Close()
	defer close(release)

	server := serverWith(t, upstream, enforcing(gates.Limits{MaxConcurrent: ptr(1), QueueWaitMs: ptr(0)}), func(cfg *Config) {
		cfg.StreamIdleTimeout = 200 * time.Millisecond
		cfg.Usage = logger
		cfg.Warn = warns.warn
	})

	result := make(chan *httptest.ResponseRecorder, 1)
	go func() {
		recorder := httptest.NewRecorder()
		server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3","stream":true}`)))
		result <- recorder
	}()

	var recorder *httptest.ResponseRecorder
	select {
	case recorder = <-result:
	case <-time.After(15 * time.Second):
		t.Fatal("the idle bound never aborted the stalled stream")
	}
	if recorder.Code != http.StatusOK {
		t.Fatalf("the headers were already committed as 200, got %d", recorder.Code)
	}
	if recorder.Body.String() != "data: first\n\n" {
		t.Fatalf("the caller must receive exactly what arrived before the stall, got %q", recorder.Body.String())
	}
	if got := server.Metrics.StreamInterrupted.Load(); got != 1 {
		t.Fatalf("the idle abort must count as an interruption, got %d", got)
	}
	if got := warns.count(); got != 1 {
		t.Fatalf("the abort must be logged exactly once, got %d lines", got)
	}
	records := readLog(t, path)
	if len(records) != 1 || !records[0].StreamInterrupted || !records[0].UpstreamError {
		t.Fatalf("the record must mark the interruption exactly once, got %+v", records)
	}
	if got := server.globalInFlight(); got != 0 {
		t.Fatalf("the aborted stream must release its slot, %d still held", got)
	}
	if got := server.Metrics.RejectedBusy.Load(); got != 0 {
		t.Fatalf("no request must be refused once the slot returned, got %d", got)
	}
}

// TestStreamIdleTimeoutResetsOnEveryByte: the bound is per idle gap, not per
// stream — a stream that keeps producing bytes inside the bound runs to its
// end however long it takes, even when its total runtime exceeds the bound.
func TestStreamIdleTimeoutResetsOnEveryByte(t *testing.T) {
	logger, path := logIn(t)
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		w.WriteHeader(http.StatusOK)
		if flusher, ok := w.(http.Flusher); ok {
			flusher.Flush()
		}
		for i := range 5 {
			time.Sleep(60 * time.Millisecond)
			_, _ = io.WriteString(w, "data: chunk\n\n")
			if flusher, ok := w.(http.Flusher); ok {
				flusher.Flush()
			}
			_ = i
		}
		_, _ = io.WriteString(w, "data: [DONE]\n\n")
	}))
	defer upstream.Close()

	server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
		cfg.StreamIdleTimeout = 150 * time.Millisecond
		cfg.Usage = logger
	})
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3","stream":true}`)))

	if recorder.Code != http.StatusOK {
		t.Fatalf("a stream that keeps producing bytes must not be cut off, got %d", recorder.Code)
	}
	if got := server.Metrics.StreamInterrupted.Load(); got != 0 {
		t.Fatalf("per-byte progress must reset the bound: interrupts counted = %d, want 0", got)
	}
	records := readLog(t, path)
	if len(records) != 1 || records[0].StreamInterrupted {
		t.Fatalf("a stream that ends after [DONE] is clean, got %+v", records)
	}
}

// TestStreamIdleTimeoutDisabledVersusEnabled pins the knob itself: with the
// bound disabled (0) a stream that stalls and then completes cleanly is never
// aborted; with the bound in force the same stream is aborted and classified
// as an interruption.
func TestStreamIdleTimeoutDisabledVersusEnabled(t *testing.T) {
	frames := func(w http.ResponseWriter) {
		w.Header().Set("Content-Type", "text/event-stream")
		w.WriteHeader(http.StatusOK)
		_, _ = io.WriteString(w, "data: first\n\n")
		if flusher, ok := w.(http.Flusher); ok {
			flusher.Flush()
		}
		time.Sleep(400 * time.Millisecond)
		_, _ = io.WriteString(w, "data: [DONE]\n\n")
	}

	t.Run("disabled keeps the stalled stream open", func(t *testing.T) {
		logger, path := logIn(t)
		upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) { frames(w) }))
		defer upstream.Close()
		server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
			cfg.StreamIdleTimeout = 0
			cfg.Usage = logger
		})
		recorder := httptest.NewRecorder()
		server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3","stream":true}`)))

		if recorder.Code != http.StatusOK {
			t.Fatalf("a disabled bound must not abort the stream, got %d", recorder.Code)
		}
		if !strings.HasSuffix(recorder.Body.String(), "data: [DONE]\n\n") {
			t.Fatalf("the whole stream must arrive, got %q", recorder.Body.String())
		}
		if got := server.Metrics.StreamInterrupted.Load(); got != 0 {
			t.Fatalf("a disabled bound must never abort, interrupts counted = %d, want 0", got)
		}
		records := readLog(t, path)
		if len(records) != 1 || records[0].StreamInterrupted {
			t.Fatalf("a clean end must not mark the record, got %+v", records)
		}
	})

	t.Run("enabled aborts the same stream", func(t *testing.T) {
		logger, path := logIn(t)
		upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) { frames(w) }))
		defer upstream.Close()
		server := serverWith(t, upstream, enforcing(gates.Limits{}), func(cfg *Config) {
			cfg.StreamIdleTimeout = 100 * time.Millisecond
			cfg.Usage = logger
		})
		recorder := httptest.NewRecorder()
		server.ServeHTTP(recorder, httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(`{"model":"glm5.3","stream":true}`)))

		if got := server.Metrics.StreamInterrupted.Load(); got != 1 {
			t.Fatalf("the stall must be aborted and counted, got %d", got)
		}
		if recorder.Body.String() != "data: first\n\n" {
			t.Fatalf("the caller must receive exactly what arrived before the stall, got %q", recorder.Body.String())
		}
		records := readLog(t, path)
		if len(records) != 1 || !records[0].StreamInterrupted || !records[0].UpstreamError {
			t.Fatalf("the record must mark the interruption, got %+v", records)
		}
	})
}

// TestSSETerminalWatchDetectsTerminalsAcrossChunkBoundaries: the terminal
// detector sees every signal whether it lands in one read or straddles many —
// the stream is read one byte at a time, so every line boundary is crossed.
func TestSSETerminalWatchDetectsTerminalsAcrossChunkBoundaries(t *testing.T) {
	cases := []struct {
		name         string
		body         string
		wantTerminal bool
	}{
		{"done payload", "data: [DONE]\n\n", true},
		{"done payload without the space", "data:[DONE]\n\n", true},
		{"finish reason non-null", `data: {"choices":[{"finish_reason":"stop"}]}` + "\n\n", true},
		{"finish reason null is not terminal", `data: {"choices":[{"finish_reason":null}]}` + "\n\n", false},
		{"finish reason null beside a delta is not terminal", `data: {"choices":[{"delta":{"content":"h"},"finish_reason":null}]}` + "\n\n", false},
		{"event line is not a payload", "event: done\n\n", false},
		{"comment is not a payload", ": ping\n\n", false},
		{"plain chunk without a finish reason", `data: {"choices":[{"delta":{"content":"h"}}]}` + "\n\n", false},
		{"done after plain chunks", `data: {"choices":[{"delta":{"content":"h"}}]}` + "\n\ndata: [DONE]\n\n", true},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			watch := &sseTerminalWatch{source: strings.NewReader(tc.body)}
			readOneByteAtATime(t, watch)
			if watch.terminal() != tc.wantTerminal {
				t.Fatalf("terminal = %v, want %v", watch.terminal(), tc.wantTerminal)
			}
		})
	}
}

// TestSSETerminalWatchBoundsItsLineMemory: a line longer than the bound is
// treated as opaque — dropped from inspection, never grown without limit — and
// the scan continues: a terminal signal after the long line is still seen.
func TestSSETerminalWatchBoundsItsLineMemory(t *testing.T) {
	watch := &sseTerminalWatch{source: strings.NewReader(strings.Repeat("x", sseLineBoundBytes+4096) + "\n" + "data: [DONE]\n\n")}

	buffer := make([]byte, 1)
	for {
		_, err := watch.Read(buffer)
		if len(watch.line) > sseLineBoundBytes {
			t.Fatalf("the line buffer grew to %d bytes, bound was %d", len(watch.line), sseLineBoundBytes)
		}
		if err != nil {
			break
		}
	}
	if !watch.terminal() {
		t.Fatal("the opaque line must not blind the detector: [DONE] after it must still be seen")
	}
	if len(watch.line) > sseLineBoundBytes {
		t.Fatalf("the line buffer ended at %d bytes, bound was %d", len(watch.line), sseLineBoundBytes)
	}
}

// readOneByteAtATime drives the watch with single-byte reads, so every line
// boundary straddles a read call — the shape a naive scanner loses.
func readOneByteAtATime(t *testing.T, watch *sseTerminalWatch) {
	t.Helper()
	buffer := make([]byte, 1)
	for {
		_, err := watch.Read(buffer)
		if err != nil {
			return
		}
	}
}
