package telemetry

import (
	"bytes"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"testing/iotest"
)

// TestCaptureKeepsRequestBodyByteForByte pins the contract that matters most:
// observing a request must not change what the upstream receives.
func TestCaptureKeepsRequestBodyByteForByte(t *testing.T) {
	body := []byte(`{"model":"glm5.3","messages":[{"role":"user","content":"hola"}]}`)
	capture := NewCapture(64)

	observed := io.ReadAll
	reader := capture.RequestBody(bytes.NewReader(body))
	forwarded, err := observed(reader)
	if err != nil {
		t.Fatalf("reading through the capture failed: %v", err)
	}
	if !bytes.Equal(forwarded, body) {
		t.Fatalf("the upstream body changed: got %q", forwarded)
	}
	if model := capture.Model(); model != "glm5.3" {
		t.Fatalf("model = %q, want glm5.3", model)
	}
}

// TestModelIsAbsentWhenTheRequestNamesNone keeps a missing field missing.
func TestModelIsAbsentWhenTheRequestNamesNone(t *testing.T) {
	capture := NewCapture(0)
	reader := capture.RequestBody(strings.NewReader(`{"messages":[]}`))
	if _, err := io.ReadAll(reader); err != nil {
		t.Fatalf("read failed: %v", err)
	}
	if model := capture.Model(); model != "" {
		t.Fatalf("model = %q, want empty", model)
	}
}

// TestUsageComesFromTheFinalStreamChunk is the streaming case: the last usage
// object in the tail is the authoritative one.
func TestUsageComesFromTheFinalStreamChunk(t *testing.T) {
	capture := NewCapture(0)
	stream := strings.Join([]string{
		`data: {"usage":{"prompt_tokens":10,"completion_tokens":1}}`,
		`data: {"usage":{"prompt_tokens":11,"completion_tokens":2048}}`,
		`data: [DONE]`,
	}, "\n\n")
	reader := capture.ResponseBody(strings.NewReader(stream))
	if _, err := io.ReadAll(reader); err != nil {
		t.Fatalf("read failed: %v", err)
	}

	prompt, completion, seen := capture.Usage()
	if !seen {
		t.Fatal("usage was present but not seen")
	}
	if prompt == nil || *prompt != 11 {
		t.Fatalf("prompt tokens = %v, want 11", prompt)
	}
	if completion == nil || *completion != 2048 {
		t.Fatalf("completion tokens = %v, want 2048", completion)
	}
}

// TestAbsentUsageStaysNil is Hard Rule 5 at the telemetry boundary: no counts
// means no counts, never zero.
func TestAbsentUsageStaysNil(t *testing.T) {
	capture := NewCapture(0)
	reader := capture.ResponseBody(strings.NewReader(`data: {"choices":[]}` + "\n\ndata: [DONE]\n\n"))
	if _, err := io.ReadAll(reader); err != nil {
		t.Fatalf("read failed: %v", err)
	}
	prompt, completion, seen := capture.Usage()
	if seen || prompt != nil || completion != nil {
		t.Fatalf("absent usage reported as seen=%v prompt=%v completion=%v", seen, prompt, completion)
	}
}

// TestTailStaysBoundedAndStillFindsTheFinalUsage proves the memory bound is
// real while the last chunk is still observed.
func TestTailStaysBoundedAndStillFindsTheFinalUsage(t *testing.T) {
	capture := NewCapture(128)
	noise := strings.Repeat("x", 8*1024)
	stream := noise + `{"usage":{"prompt_tokens":7,"completion_tokens":9}}`
	reader := capture.ResponseBody(strings.NewReader(stream))
	if _, err := io.ReadAll(reader); err != nil {
		t.Fatalf("read failed: %v", err)
	}
	if len(capture.tail) > 128 {
		t.Fatalf("tail grew to %d bytes, bound was 128", len(capture.tail))
	}
	_, completion, seen := capture.Usage()
	if !seen || completion == nil || *completion != 9 {
		t.Fatalf("final usage lost from the bounded tail: seen=%v completion=%v", seen, completion)
	}
}

// TestLoggerAppendsOneJSONLinePerRecord covers the machine-readable surface.
func TestLoggerAppendsOneJSONLinePerRecord(t *testing.T) {
	path := filepath.Join(t.TempDir(), "usage.jsonl")
	logger, err := Open(path, DefaultMaxBytes)
	if err != nil {
		t.Fatalf("open failed: %v", err)
	}
	tokens := 12
	records := []Record{
		{Path: "/v1/chat/completions", Status: 200, DurationMillis: 40, Model: "glm5.3", PromptTokens: &tokens, CompletionTokens: &tokens, UsageSeen: true},
		{Path: "/v1/embeddings", Status: 429, DurationMillis: 1},
	}
	for _, record := range records {
		if err := logger.Write(record); err != nil {
			t.Fatalf("write failed: %v", err)
		}
	}
	if err := logger.Close(); err != nil {
		t.Fatalf("close failed: %v", err)
	}

	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read failed: %v", err)
	}
	lines := strings.Split(strings.TrimSpace(string(raw)), "\n")
	if len(lines) != 2 {
		t.Fatalf("got %d lines, want 2", len(lines))
	}

	var first Record
	if err := json.Unmarshal([]byte(lines[0]), &first); err != nil {
		t.Fatalf("first line is not JSON: %v", err)
	}
	if first.Model != "glm5.3" || first.Status != 200 || !first.UsageSeen {
		t.Fatalf("round-trip lost a field: %+v", first)
	}

	var second Record
	if err := json.Unmarshal([]byte(lines[1]), &second); err != nil {
		t.Fatalf("second line is not JSON: %v", err)
	}
	if second.PromptTokens != nil || second.CompletionTokens != nil {
		t.Fatalf("absent counts became a number: %+v", second)
	}
}

// TestNilLoggerRecordsNothing keeps telemetry off by default.
func TestNilLoggerRecordsNothing(t *testing.T) {
	var logger *Logger
	if err := logger.Write(Record{Status: 200}); err != nil {
		t.Fatalf("a nil logger must be a no-op, got %v", err)
	}
	if err := logger.Close(); err != nil {
		t.Fatalf("a nil logger must close cleanly, got %v", err)
	}
}

type flushingRecorder struct {
	http.ResponseWriter
	flushes atomic.Int64
}

func (f *flushingRecorder) Flush() { f.flushes.Add(1) }

// TestStatusRecorderKeepsTheResponseFlushable guards the streaming contract:
// wrapping the writer must not swallow flushes.
func TestStatusRecorderKeepsTheResponseFlushable(t *testing.T) {
	inner := &flushingRecorder{ResponseWriter: httptest.NewRecorder()}
	recorder := &StatusRecorder{ResponseWriter: inner, Status: http.StatusOK}

	recorder.WriteHeader(http.StatusAccepted)
	recorder.Flush()

	if recorder.Status != http.StatusAccepted {
		t.Fatalf("status = %d, want 202", recorder.Status)
	}
	if inner.flushes.Load() != 1 {
		t.Fatalf("flushes = %d, want 1", inner.flushes.Load())
	}
}

// TestImageCountCountsEveryImageAcrossChunkBoundaries counts what the response
// declared without buffering it: read one byte at a time, so every key straddles
// a chunk boundary, which is where a naive scanner loses a count.
func TestImageCountCountsEveryImageAcrossChunkBoundaries(t *testing.T) {
	body := `{"created":1700000000,"data":[{"b64_json":"QUJD"},{"url":"https://example.invalid/b.png"},{"b64_json":"REVG"}]}`
	count := NewImageCount()

	forwarded, err := io.ReadAll(count.Observe(iotest.OneByteReader(strings.NewReader(body))))
	if err != nil {
		t.Fatalf("read through the counter failed: %v", err)
	}
	if string(forwarded) != body {
		t.Fatalf("observing the response changed it: got %q", forwarded)
	}
	if got := count.Count(); got != 3 {
		t.Fatalf("images = %d, want 3", got)
	}
}

// TestImageCountIsZeroWhenTheResponseCarriesNoImages keeps a missing count
// missing instead of inventing one.
func TestImageCountIsZeroWhenTheResponseCarriesNoImages(t *testing.T) {
	count := NewImageCount()
	body := `{"error":{"message":"no image"}}`
	if _, err := io.ReadAll(count.Observe(strings.NewReader(body))); err != nil {
		t.Fatalf("read failed: %v", err)
	}
	if got := count.Count(); got != 0 {
		t.Fatalf("images = %d, want 0", got)
	}
}

// TestMultipartModelIsDerivedFromTheFormField is the edits case: the model
// travels as a form field, not as JSON, and telemetry must still name it.
func TestMultipartModelIsDerivedFromTheFormField(t *testing.T) {
	body := "--b\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nflux-1\r\n--b\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\na cat\r\n--b--\r\n"
	capture := NewCapture(0)
	if _, err := io.ReadAll(capture.RequestBody(strings.NewReader(body))); err != nil {
		t.Fatalf("read failed: %v", err)
	}
	if model := capture.Model(); model != "flux-1" {
		t.Fatalf("model = %q, want flux-1", model)
	}
}

// TestLogRotatesInsteadOfGrowingForever pins the operational bound: the active
// file never exceeds the cap, the previous one moves aside, and no record is
// split across the rotation.
func TestLogRotatesInsteadOfGrowingForever(t *testing.T) {
	path := filepath.Join(t.TempDir(), "usage.jsonl")
	logger, err := Open(path, 512)
	if err != nil {
		t.Fatalf("open failed: %v", err)
	}
	for index := 0; index < 40; index++ {
		if err := logger.Write(Record{Path: "/v1/chat/completions", Status: 200, DurationMillis: int64(index)}); err != nil {
			t.Fatalf("write %d failed: %v", index, err)
		}
	}
	if err := logger.Close(); err != nil {
		t.Fatalf("close failed: %v", err)
	}

	active, err := os.Stat(path)
	if err != nil {
		t.Fatalf("active log is missing: %v", err)
	}
	if active.Size() > 512 {
		t.Fatalf("active log grew to %d bytes, cap was 512", active.Size())
	}

	rotated, err := os.Stat(path + ".1")
	if err != nil {
		t.Fatalf("nothing was rotated aside: %v", err)
	}
	if rotated.Size() == 0 {
		t.Fatal("the rotated log is empty")
	}

	// Every line in both files must be complete JSON: a split record would
	// break the reader that consumes this log.
	for _, candidate := range []string{path + ".1", path} {
		raw, err := os.ReadFile(candidate)
		if err != nil {
			t.Fatalf("read %s failed: %v", candidate, err)
		}
		for _, line := range strings.Split(strings.TrimSpace(string(raw)), "\n") {
			if line == "" {
				continue
			}
			var record Record
			if err := json.Unmarshal([]byte(line), &record); err != nil {
				t.Fatalf("%s has a split or broken line: %v", candidate, err)
			}
		}
	}
}
