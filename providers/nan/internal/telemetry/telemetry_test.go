package telemetry

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"math"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"testing/iotest"
	"time"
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

// TestCacheReadComesFromThePromptTokenDetails is the non-streamed shape: the
// answer repeats the prompt count and says how much of it the upstream served
// from its own prompt cache. The cache read is part of the prompt count, so it
// is recorded beside it, not added to it.
func TestCacheReadComesFromThePromptTokenDetails(t *testing.T) {
	bodies := map[string]string{
		"compact": `{"id":"c1","choices":[{"message":{"role":"assistant","content":"hola"}}],` +
			`"usage":{"prompt_tokens":120,"completion_tokens":64,"total_tokens":184,` +
			`"prompt_tokens_details":{"cached_tokens":64,"audio_tokens":0}}}`,
		"spaced": `{"usage": {"prompt_tokens": 120, "completion_tokens": 64, ` +
			`"prompt_tokens_details": {"cached_tokens": 32}}}`,
	}
	for name, body := range bodies {
		t.Run(name, func(t *testing.T) {
			capture := NewCapture(0)
			reader := capture.ResponseBody(strings.NewReader(body))
			if _, err := io.ReadAll(reader); err != nil {
				t.Fatalf("read failed: %v", err)
			}

			prompt, completion, seen := capture.Usage()
			if !seen {
				t.Fatal("usage was present but not seen")
			}
			if prompt == nil || *prompt != 120 {
				t.Fatalf("prompt tokens = %v, want 120", prompt)
			}
			if completion == nil || *completion != 64 {
				t.Fatalf("completion tokens = %v, want 64", completion)
			}
			want := 64
			if name == "spaced" {
				want = 32
			}
			cached := capture.CachedTokens()
			if cached == nil || *cached != want {
				t.Fatalf("cached tokens = %v, want %d (a subset of the 120 prompt tokens)", cached, want)
			}
		})
	}
}

// TestCacheReadTakesTheFinalStreamChunk is the streaming mirror of the same
// rule lastInt follows: a stream repeats its usage in the final chunk, and the
// final chunk is the authoritative one.
func TestCacheReadTakesTheFinalStreamChunk(t *testing.T) {
	capture := NewCapture(0)
	stream := strings.Join([]string{
		`data: {"usage":{"prompt_tokens":10,"completion_tokens":1,"prompt_tokens_details":{"cached_tokens":0}}}`,
		`data: {"usage":{"prompt_tokens":11,"completion_tokens":2048,"prompt_tokens_details":{"cached_tokens":2048}}}`,
		`data: [DONE]`,
	}, "\n\n")
	reader := capture.ResponseBody(strings.NewReader(stream))
	if _, err := io.ReadAll(reader); err != nil {
		t.Fatalf("read failed: %v", err)
	}

	prompt, completion, seen := capture.Usage()
	if !seen || prompt == nil || *prompt != 11 || completion == nil || *completion != 2048 {
		t.Fatalf("final usage lost: seen=%v prompt=%v completion=%v", seen, prompt, completion)
	}
	cached := capture.CachedTokens()
	if cached == nil || *cached != 2048 {
		t.Fatalf("cached tokens = %v, want the final chunk's 2048", cached)
	}
}

// TestCacheReadIsAbsentWhenTheFinalUsageChunkOmitsIt pins the boundary that a
// cached count belongs to the usage object that stated it. A stream may repeat
// its usage with the details only on an earlier chunk; the final chunk is the
// authoritative one, so a cached count that chunk never stated must stay absent
// rather than being borrowed from a chunk its counts superseded. Borrowing it
// would let one record claim more cached tokens (9999) than prompt tokens (20),
// contradicting the subset relation the same record documents.
func TestCacheReadIsAbsentWhenTheFinalUsageChunkOmitsIt(t *testing.T) {
	capture := NewCapture(0)
	stream := strings.Join([]string{
		`data: {"usage":{"prompt_tokens":10,"completion_tokens":1,"prompt_tokens_details":{"cached_tokens":9999}}}`,
		`data: {"usage":{"prompt_tokens":20,"completion_tokens":5}}`,
		`data: [DONE]`,
	}, "\n\n")
	reader := capture.ResponseBody(strings.NewReader(stream))
	if _, err := io.ReadAll(reader); err != nil {
		t.Fatalf("read failed: %v", err)
	}

	prompt, completion, seen := capture.Usage()
	if !seen || prompt == nil || *prompt != 20 || completion == nil || *completion != 5 {
		t.Fatalf("final usage lost: seen=%v prompt=%v completion=%v", seen, prompt, completion)
	}
	if cached := capture.CachedTokens(); cached != nil {
		t.Fatalf("cached tokens = %d came from the superseded chunk, want absent", *cached)
	}
}

// TestEveryCountComesFromTheSameUsageChunk pins the rule from the recording
// side: whatever the final chunk states is what the record states, and nothing
// it omits is borrowed from a chunk its own counts superseded.
func TestEveryCountComesFromTheSameUsageChunk(t *testing.T) {
	cases := []struct {
		name           string
		finalChunk     string
		wantPrompt     int
		wantCompletion *int
		wantCached     *int
	}{
		{
			name:           "final chunk states all three",
			finalChunk:     `data: {"usage":{"prompt_tokens":20,"completion_tokens":5,"prompt_tokens_details":{"cached_tokens":7}}}`,
			wantPrompt:     20,
			wantCompletion: intPtr(5),
			wantCached:     intPtr(7),
		},
		{
			name:       "final chunk states only the prompt count",
			finalChunk: `data: {"usage":{"prompt_tokens":20}}`,
			wantPrompt: 20,
		},
	}
	for _, testCase := range cases {
		t.Run(testCase.name, func(t *testing.T) {
			capture := NewCapture(0)
			stream := strings.Join([]string{
				`data: {"usage":{"prompt_tokens":10,"completion_tokens":1,"prompt_tokens_details":{"cached_tokens":9999}}}`,
				testCase.finalChunk,
				`data: [DONE]`,
			}, "\n\n")
			reader := capture.ResponseBody(strings.NewReader(stream))
			if _, err := io.ReadAll(reader); err != nil {
				t.Fatalf("read failed: %v", err)
			}

			prompt, completion, seen := capture.Usage()
			if !seen || prompt == nil || *prompt != testCase.wantPrompt {
				t.Fatalf("prompt tokens = %v (seen=%v), want the final chunk's %d", prompt, seen, testCase.wantPrompt)
			}
			if !sameCount(completion, testCase.wantCompletion) {
				t.Fatalf("completion tokens = %v, want %v from the same chunk", completion, testCase.wantCompletion)
			}
			cached := capture.CachedTokens()
			if !sameCount(cached, testCase.wantCached) {
				t.Fatalf("cached tokens = %v, want %v from the same chunk", cached, testCase.wantCached)
			}
			if cached != nil && *cached > *prompt {
				t.Fatalf("cached %d exceeds prompt %d, breaking the documented subset relation", *cached, *prompt)
			}
		})
	}
}

// TestNestedDetailsObjectLeavesCacheReadAbsent pins the brace boundary the
// prompt_tokens_details pattern documents: its span may not cross a brace, so a
// details object that nests another object before the count records the count
// as absent. Without a test feeding that shape, a future loosening of the
// pattern would start reading a sibling or nested number unnoticed.
func TestNestedDetailsObjectLeavesCacheReadAbsent(t *testing.T) {
	bodies := map[string]string{
		"nested object carrying its own cached count": `{"usage":{"prompt_tokens":30,"completion_tokens":6,` +
			`"prompt_tokens_details":{"audio_tokens_detail":{"cached_tokens":99},"cached_tokens":7}}}`,
		"nested object without one": `{"usage":{"prompt_tokens":30,"completion_tokens":6,` +
			`"prompt_tokens_details":{"audio_tokens_detail":{"total":1},"cached_tokens":7}}}`,
	}
	for name, body := range bodies {
		t.Run(name, func(t *testing.T) {
			capture := NewCapture(0)
			reader := capture.ResponseBody(strings.NewReader(body))
			if _, err := io.ReadAll(reader); err != nil {
				t.Fatalf("read failed: %v", err)
			}

			prompt, completion, seen := capture.Usage()
			if !seen || prompt == nil || *prompt != 30 || completion == nil || *completion != 6 {
				t.Fatalf("usage lost: seen=%v prompt=%v completion=%v", seen, prompt, completion)
			}
			if cached := capture.CachedTokens(); cached != nil {
				t.Fatalf("cached tokens = %v crossed the brace boundary, want absent", *cached)
			}
		})
	}
}

// TestCompactAndSpacedUsageChunksAgree keeps whitespace from changing what the
// record states: the same final usage chunk, compact and spaced, must yield the
// same three counts.
func TestCompactAndSpacedUsageChunksAgree(t *testing.T) {
	bodies := map[string]string{
		"compact": `{"usage":{"prompt_tokens":20,"completion_tokens":5,"prompt_tokens_details":{"cached_tokens":7}}}`,
		"spaced":  `{"usage": {"prompt_tokens": 20, "completion_tokens": 5, "prompt_tokens_details": {"cached_tokens": 7}}}`,
	}
	for name, body := range bodies {
		t.Run(name, func(t *testing.T) {
			capture := NewCapture(0)
			reader := capture.ResponseBody(strings.NewReader(body))
			if _, err := io.ReadAll(reader); err != nil {
				t.Fatalf("read failed: %v", err)
			}

			prompt, completion, seen := capture.Usage()
			if !seen || prompt == nil || *prompt != 20 {
				t.Fatalf("prompt tokens = %v (seen=%v), want 20", prompt, seen)
			}
			if completion == nil || *completion != 5 {
				t.Fatalf("completion tokens = %v, want 5", completion)
			}
			cached := capture.CachedTokens()
			if cached == nil || *cached != 7 {
				t.Fatalf("cached tokens = %v, want 7", cached)
			}
		})
	}
}

// TestAMeteringDocumentRecordsNoGenerationCounts pins the consequence of
// reading every count from the usage object: a /v1/usage row carries its own
// prompt_tokens for a past debit and no usage object, so there is nothing this
// generation stated. The record stays seen=false with no counts instead of
// half-populating itself from a document that describes another request.
func TestAMeteringDocumentRecordsNoGenerationCounts(t *testing.T) {
	capture := NewCapture(0)
	body := `{"object":"usage","data":[{"date":"2026-01-01","model":"glm5.3",` +
		`"prompt_tokens":12,"completion_tokens":3,"cached_tokens":9}]}`
	reader := capture.ResponseBody(strings.NewReader(body))
	if _, err := io.ReadAll(reader); err != nil {
		t.Fatalf("read failed: %v", err)
	}

	prompt, completion, seen := capture.Usage()
	if seen || prompt != nil || completion != nil {
		t.Fatalf("a metering row became this generation's usage: seen=%v prompt=%v completion=%v", seen, prompt, completion)
	}
	if cached := capture.CachedTokens(); cached != nil {
		t.Fatalf("cached tokens = %v, want absent", *cached)
	}
}

// TestUsageWithoutDetailsLeavesCacheReadAbsent keeps a usage object that never
// mentioned the cache from being reported as a cache miss: absent is not zero,
// and a zero here would claim the upstream cache was consulted and missed.
func TestUsageWithoutDetailsLeavesCacheReadAbsent(t *testing.T) {
	capture := NewCapture(0)
	reader := capture.ResponseBody(strings.NewReader(`{"usage":{"prompt_tokens":12,"completion_tokens":3}}`))
	if _, err := io.ReadAll(reader); err != nil {
		t.Fatalf("read failed: %v", err)
	}

	prompt, _, seen := capture.Usage()
	if !seen || prompt == nil || *prompt != 12 {
		t.Fatalf("usage lost: seen=%v prompt=%v", seen, prompt)
	}
	if cached := capture.CachedTokens(); cached != nil {
		t.Fatalf("cached tokens = %v, want absent", *cached)
	}
}

// TestTopLevelCachedTokensAreNotAGenerationCacheRead is the boundary that keeps
// two different numbers apart. A /v1/usage document and an OpenAI-style answer
// can both carry a bare "cached_tokens", but neither describes this generation
// unless it sits inside "prompt_tokens_details".
func TestTopLevelCachedTokensAreNotAGenerationCacheRead(t *testing.T) {
	bodies := map[string]string{
		"top-level beside usage": `{"usage":{"prompt_tokens":12,"completion_tokens":3},"cached_tokens":9}`,
		"usage document row":     `{"object":"usage","data":[{"date":"2026-01-01","model":"glm5.3","prompt_tokens":12,"cached_tokens":9}]}`,
	}
	for name, body := range bodies {
		t.Run(name, func(t *testing.T) {
			capture := NewCapture(0)
			reader := capture.ResponseBody(strings.NewReader(body))
			if _, err := io.ReadAll(reader); err != nil {
				t.Fatalf("read failed: %v", err)
			}
			if cached := capture.CachedTokens(); cached != nil {
				t.Fatalf("a top-level cached_tokens became a generation cache read: %v", *cached)
			}
		})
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

// intPtr is a local helper for table-driven expectations that need a *int.
func intPtr(value int) *int { return &value }

// sameCount reports whether a count matches its expectation, with nil meaning
// absent on both sides.
func sameCount(got, want *int) bool {
	if got == nil || want == nil {
		return got == nil && want == nil
	}
	return *got == *want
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
		{Path: "/v1/chat/completions", Status: intPtr(200), DurationMillis: 40, Model: "glm5.3", PromptTokens: &tokens, CompletionTokens: &tokens, UsageSeen: true},
		{Path: "/v1/embeddings", Status: intPtr(429), DurationMillis: 1},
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
	if first.Model != "glm5.3" || first.Status == nil || *first.Status != 200 || !first.UsageSeen {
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

// TestRecordWithoutAnAnsweredStatusOmitsTheStatusKey pins the departure shape
// at the record boundary: a record whose proxy never answered a status — the
// caller left before any status was written — carries no status key at all.
// Absent means absent, never an invented 200 (the usage/v1 null rule, the same
// rule that keeps token counts absent rather than zero). The answered shape is
// the sibling this test keeps apart: an answered record still carries its status.
func TestRecordWithoutAnAnsweredStatusOmitsTheStatusKey(t *testing.T) {
	path := filepath.Join(t.TempDir(), "usage.jsonl")
	logger, err := Open(path, DefaultMaxBytes)
	if err != nil {
		t.Fatalf("open failed: %v", err)
	}
	if err := logger.Write(Record{Path: "/v1/chat/completions", DurationMillis: 3, UsageSeen: false}); err != nil {
		t.Fatalf("write failed: %v", err)
	}
	if err := logger.Close(); err != nil {
		t.Fatalf("close failed: %v", err)
	}

	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read failed: %v", err)
	}
	var row map[string]any
	if err := json.Unmarshal([]byte(strings.TrimSpace(string(raw))), &row); err != nil {
		t.Fatalf("line is not JSON: %v", err)
	}
	if _, present := row["status"]; present {
		t.Fatalf("a record with no answered status must not carry a status key, got %v", row["status"])
	}
	if _, present := row["ts"]; !present {
		t.Fatal("the record lost its timestamp")
	}
	if row["usage_seen"] != false {
		t.Fatalf("usage_seen must stay present and false, got %v", row["usage_seen"])
	}
}

// TestCacheReadIsLoggedUnderItsOwnName pins the wire name a consumer reads and
// the absence shape: a record that carried no cache read must not grow the key.
func TestCacheReadIsLoggedUnderItsOwnName(t *testing.T) {
	path := filepath.Join(t.TempDir(), "usage.jsonl")
	logger, err := Open(path, DefaultMaxBytes)
	if err != nil {
		t.Fatalf("open failed: %v", err)
	}
	prompt, cached := 120, 64
	records := []Record{
		{Path: "/v1/chat/completions", Status: intPtr(200), PromptTokens: &prompt, CachedTokens: &cached, UsageSeen: true},
		{Path: "/v1/chat/completions", Status: intPtr(200), PromptTokens: &prompt, UsageSeen: true},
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

	var withCache map[string]any
	if err := json.Unmarshal([]byte(lines[0]), &withCache); err != nil {
		t.Fatalf("first line is not JSON: %v", err)
	}
	if got, ok := withCache["cached_tokens"]; !ok || got != float64(64) {
		t.Fatalf("cached_tokens = %v (present=%v), want 64", got, ok)
	}
	if got := withCache["prompt_tokens"]; got != float64(120) {
		t.Fatalf("prompt_tokens = %v, want the unchanged 120", got)
	}

	var withoutCache map[string]any
	if err := json.Unmarshal([]byte(lines[1]), &withoutCache); err != nil {
		t.Fatalf("second line is not JSON: %v", err)
	}
	if got, ok := withoutCache["cached_tokens"]; ok {
		t.Fatalf("an absent cache read was logged as %v, want no key at all", got)
	}
}

// TestReasoningReadComesFromTheCompletionTokenDetails is the completion-side
// mirror of the cache read: the answer says how many of its completion tokens
// the upstream spent on reasoning. The count is part of the completion count,
// so it is recorded beside it, not added to it.
func TestReasoningReadComesFromTheCompletionTokenDetails(t *testing.T) {
	bodies := map[string]string{
		"compact": `{"id":"c1","choices":[{"message":{"role":"assistant","content":"hola"}}],` +
			`"usage":{"prompt_tokens":120,"completion_tokens":64,"total_tokens":184,` +
			`"completion_tokens_details":{"reasoning_tokens":48,"audio_tokens":0}}}`,
		"spaced": `{"usage": {"prompt_tokens": 120, "completion_tokens": 64, ` +
			`"completion_tokens_details": {"reasoning_tokens": 32}}}`,
	}
	for name, body := range bodies {
		t.Run(name, func(t *testing.T) {
			capture := NewCapture(0)
			reader := capture.ResponseBody(strings.NewReader(body))
			if _, err := io.ReadAll(reader); err != nil {
				t.Fatalf("read failed: %v", err)
			}

			prompt, completion, seen := capture.Usage()
			if !seen || prompt == nil || *prompt != 120 || completion == nil || *completion != 64 {
				t.Fatalf("usage lost: seen=%v prompt=%v completion=%v", seen, prompt, completion)
			}
			want := 48
			if name == "spaced" {
				want = 32
			}
			reasoning := capture.ReasoningTokens()
			if reasoning == nil || *reasoning != want {
				t.Fatalf("reasoning tokens = %v, want %d (a subset of the 64 completion tokens)", reasoning, want)
			}
		})
	}
}

// TestReasoningReadTakesTheFinalStreamChunk is the streaming mirror: the final
// usage chunk is authoritative, so a reasoning count an earlier chunk stated
// but the final one does not must stay absent rather than be borrowed.
func TestReasoningReadTakesTheFinalStreamChunk(t *testing.T) {
	capture := NewCapture(0)
	stream := strings.Join([]string{
		`data: {"usage":{"prompt_tokens":10,"completion_tokens":1,"completion_tokens_details":{"reasoning_tokens":9999}}}`,
		`data: {"usage":{"prompt_tokens":11,"completion_tokens":2048,"completion_tokens_details":{"reasoning_tokens":512}}}`,
		`data: [DONE]`,
	}, "\n\n")
	reader := capture.ResponseBody(strings.NewReader(stream))
	if _, err := io.ReadAll(reader); err != nil {
		t.Fatalf("read failed: %v", err)
	}

	reasoning := capture.ReasoningTokens()
	if reasoning == nil || *reasoning != 512 {
		t.Fatalf("reasoning tokens = %v, want the final chunk's 512", reasoning)
	}
}

// TestReasoningReadIsAbsentWhenTheFinalUsageChunkOmitsIt pins the boundary a
// superseded chunk's count must not cross: the final chunk is the authoritative
// one, so a reasoning count it never stated stays absent rather than being
// borrowed from a chunk its own counts superseded.
func TestReasoningReadIsAbsentWhenTheFinalUsageChunkOmitsIt(t *testing.T) {
	capture := NewCapture(0)
	stream := strings.Join([]string{
		`data: {"usage":{"prompt_tokens":10,"completion_tokens":1,"completion_tokens_details":{"reasoning_tokens":9999}}}`,
		`data: {"usage":{"prompt_tokens":20,"completion_tokens":5}}`,
		`data: [DONE]`,
	}, "\n\n")
	reader := capture.ResponseBody(strings.NewReader(stream))
	if _, err := io.ReadAll(reader); err != nil {
		t.Fatalf("read failed: %v", err)
	}

	if reasoning := capture.ReasoningTokens(); reasoning != nil {
		t.Fatalf("reasoning tokens = %d came from the superseded chunk, want absent", *reasoning)
	}
}

// TestUsageWithoutCompletionDetailsLeavesReasoningReadAbsent keeps a usage
// object that never mentioned reasoning from being reported as a zero reasoning
// read: absent is not zero, and a zero here would claim the upstream reasoned
// and produced nothing.
func TestUsageWithoutCompletionDetailsLeavesReasoningReadAbsent(t *testing.T) {
	capture := NewCapture(0)
	reader := capture.ResponseBody(strings.NewReader(`{"usage":{"prompt_tokens":12,"completion_tokens":3}}`))
	if _, err := io.ReadAll(reader); err != nil {
		t.Fatalf("read failed: %v", err)
	}

	if reasoning := capture.ReasoningTokens(); reasoning != nil {
		t.Fatalf("reasoning tokens = %v, want absent", *reasoning)
	}
}

// TestTopLevelReasoningTokensAreNotAGenerationReasoningRead is the boundary
// that keeps two different numbers apart: a bare "reasoning_tokens" outside
// "completion_tokens_details" describes something else (a metering row, a
// sibling object) and is never attributed to this generation.
func TestTopLevelReasoningTokensAreNotAGenerationReasoningRead(t *testing.T) {
	bodies := map[string]string{
		"top-level beside usage": `{"usage":{"prompt_tokens":12,"completion_tokens":3},"reasoning_tokens":9}`,
		"sibling details object": `{"usage":{"prompt_tokens":12,"completion_tokens":3,"completion_tokens_details":{"audio_tokens":5},"reasoning_tokens":9}}`,
	}
	for name, body := range bodies {
		t.Run(name, func(t *testing.T) {
			capture := NewCapture(0)
			reader := capture.ResponseBody(strings.NewReader(body))
			if _, err := io.ReadAll(reader); err != nil {
				t.Fatalf("read failed: %v", err)
			}
			if reasoning := capture.ReasoningTokens(); reasoning != nil {
				t.Fatalf("a top-level reasoning_tokens became a generation reasoning read: %v", *reasoning)
			}
		})
	}
}

// TestReasoningTokensIsLoggedUnderItsOwnName pins the wire name a consumer
// reads and the absence shape: a record that carried no reasoning read must not
// grow the key, and a record that carried one must not grow a zero.
func TestReasoningTokensIsLoggedUnderItsOwnName(t *testing.T) {
	path := filepath.Join(t.TempDir(), "usage.jsonl")
	logger, err := Open(path, DefaultMaxBytes)
	if err != nil {
		t.Fatalf("open failed: %v", err)
	}
	completion, reasoning := 64, 48
	records := []Record{
		{Path: "/v1/chat/completions", Status: intPtr(200), CompletionTokens: &completion, ReasoningTokens: &reasoning, UsageSeen: true},
		{Path: "/v1/chat/completions", Status: intPtr(200), CompletionTokens: &completion, UsageSeen: true},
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

	var withReasoning map[string]any
	if err := json.Unmarshal([]byte(lines[0]), &withReasoning); err != nil {
		t.Fatalf("first line is not JSON: %v", err)
	}
	if got, ok := withReasoning["reasoning_tokens"]; !ok || got != float64(48) {
		t.Fatalf("reasoning_tokens = %v (present=%v), want 48", got, ok)
	}
	if got := withReasoning["completion_tokens"]; got != float64(64) {
		t.Fatalf("completion_tokens = %v, want the unchanged 64", got)
	}

	var withoutReasoning map[string]any
	if err := json.Unmarshal([]byte(lines[1]), &withoutReasoning); err != nil {
		t.Fatalf("second line is not JSON: %v", err)
	}
	if got, ok := withoutReasoning["reasoning_tokens"]; ok {
		t.Fatalf("an absent reasoning read was logged as %v, want no key at all", got)
	}
}

// TestRequestIdIsAlwaysEmittedAndQueueWaitOnlyWhenPositive pins S7's wire
// shape at the telemetry boundary: request_id is part of every record's
// vocabulary (the relay always fills it, and the key never drops out), and
// queue_wait_ms grows the key only when the request actually waited — absent
// when it never did, never zero.
func TestRequestIdIsAlwaysEmittedAndQueueWaitOnlyWhenPositive(t *testing.T) {
	path := filepath.Join(t.TempDir(), "usage.jsonl")
	logger, err := Open(path, DefaultMaxBytes)
	if err != nil {
		t.Fatalf("open failed: %v", err)
	}
	records := []Record{
		{Path: "/v1/chat/completions", Status: intPtr(200)},
		{Path: "/v1/embeddings", Status: intPtr(429), Rejected: "concurrency"},
		{Path: "/v1/chat/completions", Status: intPtr(200), RequestID: "req-abc_123", QueueWaitMillis: 12},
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
	if len(lines) != 3 {
		t.Fatalf("got %d lines, want 3", len(lines))
	}
	for index, line := range lines {
		var row map[string]any
		if err := json.Unmarshal([]byte(line), &row); err != nil {
			t.Fatalf("line %d is not JSON: %v", index, err)
		}
		if _, present := row["request_id"]; !present {
			t.Fatalf("line %d: request_id is part of every record's vocabulary, keys: %v", index, row)
		}
		if index < 2 {
			if _, present := row["queue_wait_ms"]; present {
				t.Fatalf("line %d: a request that never waited must omit queue_wait_ms, got %v", index, row["queue_wait_ms"])
			}
		}
	}
	// The waited record carries its own id and a positive queue_wait_ms.
	var waited map[string]any
	if err := json.Unmarshal([]byte(lines[2]), &waited); err != nil {
		t.Fatalf("line 2 is not JSON: %v", err)
	}
	if waited["request_id"] != "req-abc_123" {
		t.Fatalf("request_id = %v, want req-abc_123", waited["request_id"])
	}
	if millis, ok := waited["queue_wait_ms"].(float64); !ok || millis != 12 {
		t.Fatalf("queue_wait_ms = %v (ok=%v), want 12", waited["queue_wait_ms"], ok)
	}
}

// TestNilLoggerRecordsNothing keeps telemetry off by default.
func TestNilLoggerRecordsNothing(t *testing.T) {
	var logger *Logger
	if err := logger.Write(Record{Status: intPtr(200)}); err != nil {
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

// TestFailedRotationKeepsTheLogWritable pins S1: a rotation that cannot
// complete must not silence the usage log. The rename target is blocked with a
// non-empty directory — a rename a regular file cannot replace, deterministically
// for every uid — so rotateLocked cannot complete while the block stands.
// The logger must keep its existing file open and write through it (the old fd
// is kept, not re-opened: the rename never happened, so the file is still at
// its path), later writes must land again once the condition clears, and the
// healthy rotation that follows must behave exactly as today.
func TestFailedRotationKeepsTheLogWritable(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "usage.jsonl")
	logger, err := Open(path, 256)
	if err != nil {
		t.Fatalf("open failed: %v", err)
	}
	t.Cleanup(func() { logger.Close() })

	probe := Record{Path: "/v1/chat/completions", Status: intPtr(200)}
	line, err := json.Marshal(probe)
	if err != nil {
		t.Fatalf("marshal failed: %v", err)
	}
	line = append(line, '\n')

	// Fill until the next write is the one that would rotate.
	for logger.size+int64(len(line)) <= logger.maxBytes {
		if err := logger.Write(probe); err != nil {
			t.Fatalf("fill write failed: %v", err)
		}
	}
	linesBefore := countLines(t, path)

	// Block the rotation target.
	block := path + ".1"
	if err := os.Mkdir(block, 0o755); err != nil {
		t.Fatalf("blocking directory failed: %v", err)
	}
	if err := os.WriteFile(filepath.Join(block, "blocker"), []byte("x"), 0o600); err != nil {
		t.Fatalf("blocker file failed: %v", err)
	}

	// The write that triggers the failed rotation must still land: the logger
	// keeps the existing file open and writes through it — no permanent silence.
	if err := logger.Write(probe); err != nil {
		t.Fatalf("write through a failed rotation must succeed, got %v", err)
	}
	if after := countLines(t, path); after != linesBefore+1 {
		t.Fatalf("the record was lost by the failed rotation: %d lines before, %d after", linesBefore, after)
	}
	if got := logger.RotationFailures(); got != 1 {
		t.Fatalf("rotation failures = %d, want 1: the failure the logger absorbed must be counted", got)
	}

	// The failure is not a one-shot silence: while the block stands, the next
	// write retries the rotation, fails again, and still lands.
	if err := logger.Write(probe); err != nil {
		t.Fatalf("the second write through the failed rotation must succeed, got %v", err)
	}
	if after := countLines(t, path); after != linesBefore+2 {
		t.Fatalf("the second record was lost: %d lines, want %d", after, linesBefore+2)
	}
	if got := logger.RotationFailures(); got != 2 {
		t.Fatalf("rotation failures = %d, want 2: each failed rotation attempt is counted", got)
	}

	// Once the condition clears, a later rotation completes: the accumulated
	// file moves aside, a fresh one starts, and no stuck state remains.
	if err := os.RemoveAll(block); err != nil {
		t.Fatalf("removing the block failed: %v", err)
	}
	if err := logger.Write(probe); err != nil {
		t.Fatalf("write after the block cleared failed: %v", err)
	}

	rotated, err := os.Stat(block)
	if err != nil {
		t.Fatalf("the rotation never completed after the block cleared: %v", err)
	}
	if rotated.Size() == 0 {
		t.Fatal("the rotated log is empty: the pre-rotation records were lost")
	}
	active, err := os.Stat(path)
	if err != nil {
		t.Fatalf("the active log is missing after recovery: %v", err)
	}
	if active.Size() > 256 {
		t.Fatalf("the recovered active log grew to %d bytes, cap was 256", active.Size())
	}
	if got := logger.RotationFailures(); got != 2 {
		t.Fatalf("the recovered rotation counted as a failure: %d, want 2", got)
	}

	// Every line in both files must still be complete JSON: recovery must not
	// split a record.
	for _, candidate := range []string{block, path} {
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

// countLines counts the non-empty lines of a file, 0 when it does not exist.
func countLines(t *testing.T, path string) int {
	t.Helper()
	raw, err := os.ReadFile(path)
	if err != nil {
		if os.IsNotExist(err) {
			return 0
		}
		t.Fatalf("read %s failed: %v", path, err)
	}
	count := 0
	for _, line := range strings.Split(strings.TrimSpace(string(raw)), "\n") {
		if line != "" {
			count++
		}
	}
	return count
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
		if err := logger.Write(Record{Path: "/v1/chat/completions", Status: intPtr(200), DurationMillis: int64(index)}); err != nil {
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

// TestCompletedRotationIsNotCountedAsAFailure pins S13b (R2-A/R3-A): the
// rotation counter counts only rotations the logger could not complete — a
// rename that failed or an open that failed. A rotation that completed (the
// old file moved aside, a fresh one open) is never counted, even when the
// retired descriptor's Close fails: that is not a failed rotation. The retired
// descriptor is stood in for by a file whose Close fails, so the outcome the
// rotation actually reached — complete — is what the counter must report, and
// the triggering record lands in the fresh file.
func TestCompletedRotationIsNotCountedAsAFailure(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "usage.jsonl")
	logger, err := Open(path, 256)
	if err != nil {
		t.Fatalf("open failed: %v", err)
	}
	t.Cleanup(func() { logger.Close() })

	probe := Record{Path: "/v1/chat/completions", Status: intPtr(200)}
	line, err := json.Marshal(probe)
	if err != nil {
		t.Fatalf("marshal failed: %v", err)
	}
	line = append(line, '\n')

	// Fill until the next write is the one that would rotate.
	for logger.size+int64(len(line)) <= logger.maxBytes {
		if err := logger.Write(probe); err != nil {
			t.Fatalf("fill write failed: %v", err)
		}
	}

	// Stand in for the retired descriptor: the same open file, but its Close
	// fails. The rotation on disk still completes — the rename and the fresh
	// open do not involve the retired descriptor.
	logger.file = failingCloseFile{inner: logger.file.(*os.File)}

	if err := logger.Write(probe); err != nil {
		t.Fatalf("write triggering the rotation failed: %v", err)
	}
	if got := logger.RotationFailures(); got != 0 {
		t.Fatalf("rotation failures = %d, want 0: a completed rotation is not a failure even when the retired descriptor's Close fails", got)
	}
	// The rotation completed on disk and the triggering record landed in the
	// fresh file: nothing was lost and nothing was miscounted.
	if _, err := os.Stat(path + ".1"); err != nil {
		t.Fatalf("the rotation did not complete: %v", err)
	}
	active, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read of the fresh file failed: %v", err)
	}
	if string(active) != string(line) {
		t.Fatalf("the fresh file holds %q, want the triggering record %q", active, line)
	}
}

// failingCloseFile wraps an open file and fails its Close — the stand-in for
// a retired descriptor whose close fails (S13b).
type failingCloseFile struct {
	inner *os.File
}

func (f failingCloseFile) Write(p []byte) (int, error) { return f.inner.Write(p) }
func (f failingCloseFile) Close() error                { return fmt.Errorf("close failed") }

// TestSetCaptureLimitOverridesTheDefaultBound: the capture bound the relay
// gets without stating one (NewCapture(0)) follows the process-wide
// override NAN_PROXY_CAPTURE_LIMIT sets at startup; an explicitly stated
// bound always wins. A non-positive value clears the override, back to the
// package default.
func TestSetCaptureLimitOverridesTheDefaultBound(t *testing.T) {
	// The default bound is the historical literal: 16 KiB.
	capture := NewCapture(0)
	if capture.limit != 16*1024 {
		t.Fatalf("the default bound must be 16 KiB, got %d", capture.limit)
	}

	SetCaptureLimit(8)
	t.Cleanup(func() { SetCaptureLimit(0) })
	capture = NewCapture(0)
	if capture.limit != 8 {
		t.Fatalf("the override must bound NewCapture(0), got %d", capture.limit)
	}
	// An explicitly stated bound ignores the override.
	capture = NewCapture(64)
	if capture.limit != 64 {
		t.Fatalf("a stated bound must win over the override, got %d", capture.limit)
	}

	// A non-positive value clears the override: back to the default.
	SetCaptureLimit(0)
	capture = NewCapture(0)
	if capture.limit != 16*1024 {
		t.Fatalf("clearing the override must restore the default, got %d", capture.limit)
	}
}

// TestEmittedRecordsValidateAgainstTheSharedUsageSchema pins the contract
// artifact: every line the telemetry log writes is a `usage/v1` record, and
// contracts/usage-v1.schema.json is its machine-checkable form
// (provider-contract §5). Validation uses encoding/json only — no schema
// library. The fixture lives four levels up from the package directory
// (providers/nan/internal/telemetry -> contracts/), located deterministically
// relative to the test's cwd.
func TestEmittedRecordsValidateAgainstTheSharedUsageSchema(t *testing.T) {
	schemaPath := filepath.Join("..", "..", "..", "..", "contracts", "usage-v1.schema.json")
	rawSchema, err := os.ReadFile(schemaPath)
	if err != nil {
		t.Fatalf("reading the shared usage/v1 schema failed: %v", err)
	}
	var schema map[string]any
	if err := json.Unmarshal(rawSchema, &schema); err != nil {
		t.Fatalf("the shared usage/v1 schema is not valid JSON: %v", err)
	}

	// Real records the logger writes: one whose upstream usage block parsed
	// (usage_seen=true, full breakdowns), one that carried none
	// (usage_seen=false, token keys absent — never zero-invented), and the
	// no-model shape: an empty Model omitempty-drops the key (telemetry.go:30),
	// so the schema must accept a record with no model at all.
	prompt, completion, cached, reasoning := 120, 64, 64, 48
	promptOnly, completionOnly := 14, 8
	path := filepath.Join(t.TempDir(), "usage.jsonl")
	logger, err := Open(path, DefaultMaxBytes)
	if err != nil {
		t.Fatalf("open failed: %v", err)
	}
	records := []Record{
		{Timestamp: time.Now().UTC(), Path: "/v1/chat/completions", Status: intPtr(200), DurationMillis: 40, Model: "glm5.3", PromptTokens: &prompt, CompletionTokens: &completion, CachedTokens: &cached, ReasoningTokens: &reasoning, UsageSeen: true},
		{Timestamp: time.Now().UTC(), Path: "/v1/embeddings", Status: intPtr(429), DurationMillis: 1, Model: "glm5.3"},
		{Timestamp: time.Now().UTC(), Path: "/v1/chat/completions", Status: intPtr(200), DurationMillis: 33, PromptTokens: &promptOnly, CompletionTokens: &completionOnly, UsageSeen: true},
		{Timestamp: time.Now().UTC(), Path: "/v1/embeddings", Status: intPtr(502), DurationMillis: 2},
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
	for _, line := range strings.Split(strings.TrimSpace(string(raw)), "\n") {
		var row map[string]any
		if err := json.Unmarshal([]byte(line), &row); err != nil {
			t.Fatalf("emitted line is not JSON: %v", err)
		}
		validateUsageV1Row(t, row, schema)
	}
}

// validateUsageV1Row checks one emitted record against the shared schema:
// every `required` key is present, and every declared property the record
// carries has the declared type. An unknown declared type fails loudly — the
// schema and the checker must not drift apart silently.
func validateUsageV1Row(t *testing.T, row map[string]any, schema map[string]any) {
	t.Helper()
	required, ok := schema["required"].([]any)
	if !ok {
		t.Fatal("the schema declares no required list")
	}
	for _, key := range required {
		name, ok := key.(string)
		if !ok {
			t.Fatal("required entries must be key names")
		}
		if _, present := row[name]; !present {
			t.Fatalf("record is missing required key %s", name)
		}
	}
	properties, ok := schema["properties"].(map[string]any)
	if !ok {
		t.Fatal("the schema declares no properties")
	}
	for name, decl := range properties {
		value, present := row[name]
		if !present {
			continue
		}
		declMap, ok := decl.(map[string]any)
		if !ok {
			t.Fatalf("property %s is not an object", name)
		}
		declared, ok := declMap["type"].(string)
		if !ok {
			t.Fatalf("property %s declares no type", name)
		}
		switch declared {
		case "string":
			if _, ok := value.(string); !ok {
				t.Fatalf("key %s: value %v does not match declared type %s", name, value, declared)
			}
		case "integer":
			number, ok := value.(float64)
			if !ok || number != math.Trunc(number) {
				t.Fatalf("key %s: value %v does not match declared type %s", name, value, declared)
			}
		case "boolean":
			if _, ok := value.(bool); !ok {
				t.Fatalf("key %s: value %v does not match declared type %s", name, value, declared)
			}
		default:
			t.Fatalf("unsupported declared type %s in the schema", declared)
		}
	}
}

// TestResponseInvalidUTF8MarkIsAnOptionalAdditiveSchemaProperty pins the
// response encoding validity contract (ODD nan-failure-observability T2, spec
// S1) at the telemetry boundary: the shared usage/v1 schema stays valid JSON,
// declares response_invalid_utf8 as an optional boolean property (never in the
// required list — the additive rule is unchanged), the logger emits the mark
// only when a record carries it (a clean record omits the key entirely, never
// carries false), and both shapes validate against the schema.
func TestResponseInvalidUTF8MarkIsAnOptionalAdditiveSchemaProperty(t *testing.T) {
	schemaPath := filepath.Join("..", "..", "..", "..", "contracts", "usage-v1.schema.json")
	rawSchema, err := os.ReadFile(schemaPath)
	if err != nil {
		t.Fatalf("reading the shared usage/v1 schema failed: %v", err)
	}
	var schema map[string]any
	if err := json.Unmarshal(rawSchema, &schema); err != nil {
		t.Fatalf("the shared usage/v1 schema is not valid JSON: %v", err)
	}

	properties, ok := schema["properties"].(map[string]any)
	if !ok {
		t.Fatal("the schema declares no properties")
	}
	decl, ok := properties["response_invalid_utf8"].(map[string]any)
	if !ok {
		t.Fatal("the schema must declare response_invalid_utf8 as an optional property")
	}
	if declared, _ := decl["type"].(string); declared != "boolean" {
		t.Fatalf("response_invalid_utf8 must declare type boolean, got %v", decl["type"])
	}
	required, _ := schema["required"].([]any)
	for _, key := range required {
		if name, _ := key.(string); name == "response_invalid_utf8" {
			t.Fatal("response_invalid_utf8 must stay optional: never in the required list")
		}
	}

	path := filepath.Join(t.TempDir(), "usage.jsonl")
	logger, err := Open(path, DefaultMaxBytes)
	if err != nil {
		t.Fatalf("open failed: %v", err)
	}
	marked := Record{Timestamp: time.Now().UTC(), Path: "/v1/chat/completions", Status: intPtr(200), DurationMillis: 9, Model: "glm5.3", UsageSeen: false, ResponseInvalidUTF8: true}
	clean := Record{Timestamp: time.Now().UTC(), Path: "/v1/chat/completions", Status: intPtr(200), DurationMillis: 4, Model: "glm5.3", UsageSeen: false}
	if err := logger.Write(marked); err != nil {
		t.Fatalf("write failed: %v", err)
	}
	if err := logger.Write(clean); err != nil {
		t.Fatalf("write failed: %v", err)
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
		t.Fatalf("want two emitted lines, got %d", len(lines))
	}

	var markedRow, cleanRow map[string]any
	if err := json.Unmarshal([]byte(lines[0]), &markedRow); err != nil {
		t.Fatalf("marked line is not JSON: %v", err)
	}
	if err := json.Unmarshal([]byte(lines[1]), &cleanRow); err != nil {
		t.Fatalf("clean line is not JSON: %v", err)
	}
	value, present := markedRow["response_invalid_utf8"]
	if !present || value != true {
		t.Fatalf("the marked record must emit response_invalid_utf8: true, got %v (present %v)", value, present)
	}
	if _, present := cleanRow["response_invalid_utf8"]; present {
		t.Fatal("a clean record must omit response_invalid_utf8 entirely, never carry false")
	}
	validateUsageV1Row(t, markedRow, schema)
	validateUsageV1Row(t, cleanRow, schema)
}

// TestDecisionsUsageReadsInputAndOutputTokens is the decisions surface
// (ODD local-inference-decisions T2, S4): the official API answers
// POST /v1/decisions with a usage object that names its counts input_tokens
// and output_tokens — and output_tokens is 0 by contract, so a zero must be
// recorded, never read as absent. The cached read travels in
// input_tokens_details.cached_tokens, the input-side mirror of the chat shape's
// prompt_tokens_details, and it stays a subset of the input count. The shape
// is read on the decisions surface only: the capture is built with
// NewDecisionsCapture, exactly the capture the relay builds for that route.
func TestDecisionsUsageReadsInputAndOutputTokens(t *testing.T) {
	bodies := map[string]string{
		"compact": `{"answers":[{"choice":"yes","score":0.97}],` +
			`"usage":{"input_tokens":120,"output_tokens":0,"input_tokens_details":{"cached_tokens":64}}}`,
		"spaced": `{"answers": [], "usage": {"input_tokens": 120, "output_tokens": 0, ` +
			`"input_tokens_details": {"cached_tokens": 32}}}`,
	}
	for name, body := range bodies {
		t.Run(name, func(t *testing.T) {
			capture := NewDecisionsCapture(0)
			reader := capture.ResponseBody(strings.NewReader(body))
			if _, err := io.ReadAll(reader); err != nil {
				t.Fatalf("read failed: %v", err)
			}

			prompt, completion, seen := capture.Usage()
			if !seen {
				t.Fatal("usage was present but not seen")
			}
			if prompt == nil || *prompt != 120 {
				t.Fatalf("prompt tokens = %v, want 120 (the decisions input_tokens count)", prompt)
			}
			if completion == nil || *completion != 0 {
				t.Fatalf("completion tokens = %v, want 0 recorded, never absent (the decisions output_tokens contract)", completion)
			}
			want := 64
			if name == "spaced" {
				want = 32
			}
			cached := capture.CachedTokens()
			if cached == nil || *cached != want {
				t.Fatalf("cached tokens = %v, want %d (input_tokens_details.cached_tokens, a subset of the 120 input tokens)", cached, want)
			}
		})
	}
}

// TestDecisionsCachedTokensStayAbsentWithoutDetails keeps the absence rule on
// the decisions shape: a usage object without input_tokens_details records the
// cache read as absent, never zero-invented — while the counts it does carry
// are still read, including the contracted zero output count.
func TestDecisionsCachedTokensStayAbsentWithoutDetails(t *testing.T) {
	capture := NewDecisionsCapture(0)
	reader := capture.ResponseBody(strings.NewReader(`{"answers":[],"usage":{"input_tokens":10,"output_tokens":0}}`))
	if _, err := io.ReadAll(reader); err != nil {
		t.Fatalf("read failed: %v", err)
	}
	prompt, completion, seen := capture.Usage()
	if !seen || prompt == nil || *prompt != 10 {
		t.Fatalf("usage = seen %v prompt %v, want seen true prompt 10", seen, prompt)
	}
	if completion == nil || *completion != 0 {
		t.Fatalf("completion tokens = %v, want 0 recorded", completion)
	}
	if cached := capture.CachedTokens(); cached != nil {
		t.Fatalf("cached tokens = %v, want absent when the answer did not report them", *cached)
	}
}

// TestZeroCompletionTokensIsEmittedNotOmitted pins the record side of the
// decisions zero contract: a completion count of 0 travels as
// "completion_tokens":0 on the emitted row — present, never omitted — because
// the decisions API states output_tokens 0 as a fact, while an absent usage
// still omits the key entirely (the nil rule above).
func TestZeroCompletionTokensIsEmittedNotOmitted(t *testing.T) {
	zero := 0
	line, err := json.Marshal(Record{Timestamp: time.Now().UTC(), CompletionTokens: &zero, UsageSeen: true})
	if err != nil {
		t.Fatalf("marshal failed: %v", err)
	}
	if !strings.Contains(string(line), `"completion_tokens":0`) {
		t.Fatalf("a zero completion count must be emitted, got %s", line)
	}
}

// TestLegacySurfacesNeverReadTheDecisionsUsageShape is the sibling pin: a
// capture built for any other surface — chat, responses, usage — keeps its
// chat-shape accounting exactly as before the decisions surface existed. A
// document carrying the decisions keys (a /v1/usage metering row, a responses
// answer, a stray field) is never accounted as a generation count: the usage
// object is seen, but the counts stay absent, because the decisions patterns
// are read on the decisions surface alone.
func TestLegacySurfacesNeverReadTheDecisionsUsageShape(t *testing.T) {
	bodies := map[string]string{
		"metering-row": `{"data":[{"input_tokens":999,"output_tokens":0,"cached_tokens":7}],"usage":{"input_tokens":5,"output_tokens":0,"input_tokens_details":{"cached_tokens":9}}}`,
		"stray-fields": `{"choices":[],"max_input_tokens":128,"max_output_tokens":64,"usage":{"input_tokens":5}}`,
		"chat-shape":   `{"usage":{"prompt_tokens":120,"completion_tokens":64,"prompt_tokens_details":{"cached_tokens":64}}}`,
	}
	for name, body := range bodies {
		t.Run(name, func(t *testing.T) {
			capture := NewCapture(0)
			reader := capture.ResponseBody(strings.NewReader(body))
			if _, err := io.ReadAll(reader); err != nil {
				t.Fatalf("read failed: %v", err)
			}
			prompt, completion, seen := capture.Usage()
			if name == "chat-shape" {
				// The control: the chat shape still reads on a legacy capture.
				if !seen || prompt == nil || *prompt != 120 || completion == nil || *completion != 64 {
					t.Fatalf("chat shape must still read on a legacy capture: seen=%v prompt=%v completion=%v", seen, prompt, completion)
				}
				if cached := capture.CachedTokens(); cached == nil || *cached != 64 {
					t.Fatalf("chat cached read = %v, want 64", cached)
				}
				return
			}
			if !seen {
				t.Fatal("the usage object is present and must be seen")
			}
			if prompt != nil || completion != nil {
				t.Fatalf("decisions keys must never account on a legacy surface: prompt=%v completion=%v", prompt, completion)
			}
			if cached := capture.CachedTokens(); cached != nil {
				t.Fatalf("decisions cached read must never account on a legacy surface: %v", *cached)
			}
		})
	}
}

// TestDecisionsSurfaceIgnoresTheChatUsageShape is the mirror pin: a
// decisions-surface capture reads the decisions shape alone — a chat-shaped
// usage object on that surface records no counts rather than borrowing the
// legacy keys, so one capture reads exactly one surface's accounting.
func TestDecisionsSurfaceIgnoresTheChatUsageShape(t *testing.T) {
	capture := NewDecisionsCapture(0)
	reader := capture.ResponseBody(strings.NewReader(`{"usage":{"prompt_tokens":120,"completion_tokens":64,"prompt_tokens_details":{"cached_tokens":64}}}`))
	if _, err := io.ReadAll(reader); err != nil {
		t.Fatalf("read failed: %v", err)
	}
	prompt, completion, seen := capture.Usage()
	if !seen {
		t.Fatal("the usage object is present and must be seen")
	}
	if prompt != nil || completion != nil {
		t.Fatalf("chat keys must never account on the decisions surface: prompt=%v completion=%v", prompt, completion)
	}
	if cached := capture.CachedTokens(); cached != nil {
		t.Fatalf("chat cached read must never account on the decisions surface: %v", *cached)
	}
}
