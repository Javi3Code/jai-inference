// Package telemetry records one line per proxied request so a separate local
// tool can compute throughput (tokens per second) and failure rates per model.
//
// It only observes bytes that already travel: it never rewrites a body, never
// buffers a whole response, and stays completely off unless a log path is
// configured. What the bytes do not carry is recorded as absent, never as zero
// — a stream without a usage chunk has no token counts, and saying otherwise
// would be a fabricated number.
package telemetry

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"os"
	"regexp"
	"strconv"
	"sync"
	"sync/atomic"
	"time"
)

// Record is one proxied request.
type Record struct {
	Timestamp time.Time `json:"ts"`
	Path      string    `json:"path"`
	// RequestID is the request's correlation id, present on every record the
	// relay writes (forwarded, refused and upstream-failed alike): an inbound
	// X-Request-Id of 1..128 [A-Za-z0-9._-] characters reused as received, or
	// 16 lowercase hex characters the relay generated from crypto/rand. It is
	// never a credential, never part of the caller's metering key, and a
	// generated id never travels upstream.
	RequestID string `json:"request_id"`
	// Status is the HTTP status the proxy answered with. Present on every
	// record the proxy answered; absent on the records it never answered — a
	// caller that left before the proxy wrote any status. Absent means
	// absent: the usage/v1 null rule omits a required key whose value is
	// genuinely unknown and never invents one (provider-contract §5), so a
	// departure record carries no status instead of a phantom 200.
	Status *int `json:"status,omitempty"`
	// QueueWaitMillis is how many milliseconds the request spent in the
	// admission queue before admission or before a wait-expiry refusal.
	// Positive when present; omitted when the request never waited (instant
	// admission or instant refusal), never zero.
	QueueWaitMillis  int    `json:"queue_wait_ms,omitempty"`
	DurationMillis   int64  `json:"duration_ms"`
	Model            string `json:"model,omitempty"`
	PromptTokens     *int   `json:"prompt_tokens,omitempty"`
	CompletionTokens *int   `json:"completion_tokens,omitempty"`
	// CachedTokens is how many of PromptTokens the upstream reported as served
	// from its own prompt cache (OpenAI's prompt_tokens_details.cached_tokens,
	// which pi-ai exposes as cacheRead). It is a subset of PromptTokens, never
	// an extra count on top: 64 cached of 120 prompt tokens still accounts 120
	// prompt tokens, so a hit rate is cached/prompt and a sum would double-count.
	// Absent when the response did not say, never zero-invented.
	CachedTokens *int `json:"cached_tokens,omitempty"`
	// ReasoningTokens is how many of CompletionTokens the upstream reported as
	// spent on reasoning (OpenAI's completion_tokens_details.reasoning_tokens).
	// Like CachedTokens it is a subset of its parent count, never an extra count
	// on top. Absent when the response did not say, never zero-invented.
	ReasoningTokens *int `json:"reasoning_tokens,omitempty"`
	// Images is how many images an images response declared. Absent when the
	// response carried none, never zero-invented.
	Images    int    `json:"images,omitempty"`
	Rejected  string `json:"rejected,omitempty"`
	UsageSeen bool   `json:"usage_seen"`
	// UpstreamError marks the record's origin: every response status the
	// upstream answered with and the relay forwarded at >= 400 carries it, as
	// do the dead-upstream transport, spent retry budget and interrupted stream
	// cases. A local refusal never carries it — it never reached the upstream
	// and says its own `rejected` — and 2xx records stay unmarked.
	UpstreamError bool `json:"upstream_error,omitempty"`
	// Retries is how many retries the relay fired for this request while the
	// retry path was in force (0 when none): the attempts beyond the first. An
	// exhausted request carries it together with the relay's own classified
	// status and upstream_error true, so a log consumer can tell an exhausted
	// request from a retried-and-succeeded one.
	Retries int `json:"retries,omitempty"`
	// Caller is the metering key the request was charged to: a short
	// non-reversible fingerprint of the caller's credential, or the caller's
	// address when no credential travelled. It is never the credential itself.
	Caller string `json:"caller,omitempty"`
	// StreamInterrupted marks a response whose upstream read failed after the
	// status headers were already sent: the caller received a truncated stream.
	// A negotiated SSE stream that reached a clean EOF without its terminal
	// completion signal carries it too — the same fact, observed at the end of
	// the stream instead of at a read failure.
	StreamInterrupted bool `json:"stream_interrupted,omitempty"`
	// ResponseInvalidUTF8 marks a forwarded response whose body carried
	// invalid UTF-8: present as true only when the relay's streaming
	// well-formedness check observed an invalid sequence in the response body
	// it forwarded, absent on every other record — never invented, the same
	// rule as every other mark. A valid multi-byte character split across
	// reads never counts: the check carries the partial rune tail across
	// reads, never buffers the body and never rewrites a byte.
	ResponseInvalidUTF8 bool `json:"response_invalid_utf8,omitempty"`
	// UpstreamFailure classifies the transport-level cause of a failed
	// upstream call, on the records the relay answers with its own 502
	// upstream_unavailable because the upstream never answered: one of
	// timeout (the relay's own response-header deadline reads as timeout),
	// connect, reset, eof, other. An operator can tell a header deadline from
	// a connection that died. Absent on every other record — never invented,
	// the same rule as every other count.
	UpstreamFailure string `json:"upstream_failure,omitempty"`
}

// Logger appends records as JSON lines. A nil *Logger records nothing, which
// is how telemetry stays off by default.
type Logger struct {
	mu       sync.Mutex
	file     logFile
	path     string
	maxBytes int64
	size     int64
	// rotationFailures counts the rotations the logger could not complete —
	// a rename that failed or an open that failed (S1). A rotation that
	// completed is never counted, even when the retired descriptor's Close
	// fails: that is not a failed rotation (S13b). A failed rotation does not
	// silence the log — the existing file stays open and keeps receiving
	// records — so the counter is how the failure reaches an observer instead
	// of being swallowed.
	rotationFailures atomic.Int64
}

// logFile is the file surface the Logger drives. It is an interface so the
// tests can stand in for a file whose Close fails: the retired descriptor's
// Close outcome is not a rotation outcome (S13b), and only an injected
// failure can pin that.
type logFile interface {
	Write([]byte) (int, error)
	Close() error
}

// DefaultMaxBytes bounds the log when the caller asks for no bound of its own:
// an unbounded file is an incident waiting for a quiet month.
const DefaultMaxBytes int64 = 64 << 20

// Open appends to path with a bounded size. When the next record would push the
// file past maxBytes, the file is rotated to path+".1" (replacing any previous
// rotation) and a fresh file starts, so a long-running proxy cannot fill the
// disk and no record is ever split across the two. A non-positive maxBytes uses
// DefaultMaxBytes.
func Open(path string, maxBytes int64) (*Logger, error) {
	if maxBytes <= 0 {
		maxBytes = DefaultMaxBytes
	}
	file, err := os.OpenFile(path, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o600)
	if err != nil {
		return nil, err
	}
	logger := &Logger{file: file, path: path, maxBytes: maxBytes}
	if info, err := file.Stat(); err == nil {
		logger.size = info.Size()
	}
	return logger, nil
}

// Write appends one line. A nil receiver is a no-op so callers never branch.
func (l *Logger) Write(record Record) error {
	if l == nil {
		return nil
	}
	line, err := json.Marshal(record)
	if err != nil {
		return err
	}
	line = append(line, '\n')
	l.mu.Lock()
	defer l.mu.Unlock()
	if l.size > 0 && l.size+int64(len(line)) > l.maxBytes {
		if err := l.rotateLocked(); err != nil {
			// A rotation the logger cannot complete must not silence the log:
			// the existing file stays open and the record lands through it,
			// and the failure is counted so it is observable (S1).
			l.rotationFailures.Add(1)
		}
	}
	written, err := l.file.Write(line)
	l.size += int64(written)
	return err
}

// RotationFailures counts the rotations the logger could not complete — a
// rename that failed or an open that failed. A failed rotation keeps the log
// writable through the existing file, so this is the observable trace of a
// rotation the logger absorbed (S1). A rotation that completed is never
// counted, even when the retired descriptor's Close fails (S13b).
func (l *Logger) RotationFailures() int64 {
	if l == nil {
		return 0
	}
	return l.rotationFailures.Load()
}

// rotateLocked moves the active file aside and starts a fresh one. The caller
// holds the mutex. The old descriptor stays open until the replacement exists,
// so a failed rename or a failed open leaves the logger writing through the
// existing file instead of closing it forever: when the rename fails the file
// is still at its path and the open descriptor keeps pointing at it, and when
// the open fails after a successful rename the rotated file is moved back so
// the descriptor still points at the log's own path. The next write retries,
// so a later rotation completes once the condition clears. The rotation's
// outcome is the rename and the fresh open alone: the retired descriptor's
// Close failure is not a failed rotation (S13b) and is not returned as one.
func (l *Logger) rotateLocked() error {
	renamed := false
	if err := os.Rename(l.path, l.path+".1"); err != nil {
		if !os.IsNotExist(err) {
			// The file could not be moved aside: keep the open descriptor and
			// let the caller count the failure.
			return err
		}
		// The log file is gone: start a fresh one, as before.
	} else {
		renamed = true
	}
	file, err := os.OpenFile(l.path, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o600)
	if err != nil {
		if renamed {
			// Put the old file back so the open descriptor keeps pointing at
			// the log's own path.
			if backErr := os.Rename(l.path+".1", l.path); backErr != nil {
				err = fmt.Errorf("open new usage log: %w (restoring the rotated file also failed: %v)", err, backErr)
			}
		}
		return err
	}
	old := l.file
	l.file = file
	l.size = 0
	// The rotation is complete once the new file is open: the retired
	// descriptor's Close outcome is not a rotation outcome (S13b, R2-A/R3-A)
	// — the records are already in the kernel's hands and the new file takes
	// over. Let it pass: the counter must count only rotations the logger
	// could not complete.
	_ = old.Close()
	return nil
}

// Close closes the log file. A nil receiver is a no-op.
func (l *Logger) Close() error {
	if l == nil {
		return nil
	}
	l.mu.Lock()
	defer l.mu.Unlock()
	return l.file.Close()
}

var (
	modelPattern = regexp.MustCompile(`"model"\s*:\s*"([^"]{1,200})"`)
	// multipartModelPattern is the same field on the image-edit surface: there
	// the model travels as a form field, so the JSON pattern never matches it.
	multipartModelPattern = regexp.MustCompile(`name="model"[^\r\n]*(?:\r\n[^\r\n]+)*\r\n\r\n([^\r\n]{1,200})`)
	promptPattern         = regexp.MustCompile(`"prompt_tokens"\s*:\s*(\d{1,18})`)
	completionPattern     = regexp.MustCompile(`"completion_tokens"\s*:\s*(\d{1,18})`)
	usagePattern          = regexp.MustCompile(`"usage"\s*:`)
	// cachedTokensPattern is the only shape counted as a cache read:
	// "prompt_tokens_details":{"cached_tokens":N}. It is anchored on the parent
	// key and its span may not cross a brace, so it is narrow in two directions
	// that matter here: a bare "cached_tokens" is refused, because a /v1/usage
	// document carries it at the top level of a row and that number describes a
	// past debit rather than this generation; and a cached count belonging to a
	// sibling object is never borrowed. The {0,256} bound keeps the span to a
	// details object's own members; a provider that nests another object there
	// before the count records the count as absent, which is the honest reading.
	cachedTokensPattern = regexp.MustCompile(`"prompt_tokens_details"\s*:\s*\{[^{}]{0,256}"cached_tokens"\s*:\s*(\d{1,18})`)
	// The decisions patterns (ODD local-inference-decisions T2, S4) are read on
	// the decisions surface ONLY — a capture built with NewDecisionsCapture —
	// and never on any other route: the chat, responses and usage surfaces keep
	// reading exactly the patterns above, so a /v1/usage metering row or a
	// responses answer carrying an input_tokens or output_tokens field is never
	// accounted as a generation count. The decisions answer's usage object is
	// top-level, so the same authoritative-usage region the chat shape reads
	// carries it; the patterns are anchored on their own keys with the same
	// narrowness: "input_tokens_details" carries an underscore where the closing
	// quote must land, so the input pattern never matches the details key, and
	// a quoted "max_input_tokens" never matches the input pattern either.
	decisionsInputPattern  = regexp.MustCompile(`"input_tokens"\s*:\s*(\d{1,18})`)
	decisionsOutputPattern = regexp.MustCompile(`"output_tokens"\s*:\s*(\d{1,18})`)
	// decisionsCachedPattern is the input-side mirror of cachedTokensPattern:
	// "input_tokens_details":{"cached_tokens":N} — the cache read of the
	// decisions input count, a subset of it, read on the decisions surface only.
	decisionsCachedPattern = regexp.MustCompile(`"input_tokens_details"\s*:\s*\{[^{}]{0,256}"cached_tokens"\s*:\s*(\d{1,18})`)
	// reasoningTokensPattern is the completion-side mirror of
	// cachedTokensPattern: "completion_tokens_details":{"reasoning_tokens":N}.
	// The same two-directional narrowness applies: a bare "reasoning_tokens" is
	// refused, because a metering row or a sibling object can carry it at another
	// level, and a count belonging to a sibling object is never borrowed. The
	// {0,256} bound keeps the span to the details object's own members; a
	// provider that nests another object there before the count records the count
	// as absent, which is the honest reading.
	reasoningTokensPattern = regexp.MustCompile(`"completion_tokens_details"\s*:\s*\{[^{}]{0,256}"reasoning_tokens"\s*:\s*(\d{1,18})`)
)

// Capture observes one request: a bounded prefix of the request body and a
// bounded tail of the response, which is where a streamed answer carries its
// usage chunk. Memory stays bounded whatever the answer's size.
type Capture struct {
	limit  int
	prefix []byte
	tail   []byte
	// decisions marks a capture built for the decisions surface
	// (NewDecisionsCapture): its usage counts are read from the decisions
	// shape (input_tokens/output_tokens/input_tokens_details) instead of the
	// chat shape. It is set at construction and never changes, so one capture
	// reads exactly one surface's accounting.
	decisions bool
}

// NewCapture builds a capture with the given bound; a non-positive limit picks
// the process-wide override set by SetCaptureLimit (NAN_PROXY_CAPTURE_LIMIT,
// S4/T4 config drift), else the default 16 KiB.
func NewCapture(limit int) *Capture {
	if limit <= 0 {
		limit = effectiveCaptureLimit()
	}
	return &Capture{limit: limit}
}

// NewDecisionsCapture builds a capture for the decisions surface
// (ODD local-inference-decisions T2, S4): the usage counts are read from the
// decisions shape — input_tokens, output_tokens (0 by contract, recorded as
// 0) and input_tokens_details.cached_tokens — from the answer's top-level
// usage object. Every other surface keeps NewCapture and its chat-shape
// accounting untouched.
func NewDecisionsCapture(limit int) *Capture {
	capture := NewCapture(limit)
	capture.decisions = true
	return capture
}

// defaultCaptureLimit is the historical capture bound: the tail kept for the
// usage extraction and the request prefix kept for the model field.
const defaultCaptureLimit = 16 * 1024

// captureLimitOverride is the process-wide bound NAN_PROXY_CAPTURE_LIMIT sets
// at startup. Zero (the default) means no override: NewCapture(0) picks
// defaultCaptureLimit. Atomic because the relay reads it per request while a
// test may set and clear it.
var captureLimitOverride atomic.Int64

// SetCaptureLimit sets the process-wide capture bound NewCapture(0) picks when
// the caller states no limit of its own (the relay forwards to
// telemetry.NewCapture(0); the bound is a startup configuration, not a
// per-request one). A non-positive value clears the override, back to the
// package default. Call it once at startup, before serving.
func SetCaptureLimit(limit int) {
	if limit > 0 {
		captureLimitOverride.Store(int64(limit))
		return
	}
	captureLimitOverride.Store(0)
}

// effectiveCaptureLimit resolves the bound a non-positive request picks: the
// override when set, else the package default.
func effectiveCaptureLimit() int {
	if override := captureLimitOverride.Load(); override > 0 {
		return int(override)
	}
	return defaultCaptureLimit
}

// RequestBody tees the first limit bytes of the request. The upstream still
// receives the body byte for byte.
func (c *Capture) RequestBody(body io.Reader) io.Reader {
	return &observer{source: body, sink: func(chunk []byte) {
		room := c.limit - len(c.prefix)
		if room <= 0 {
			return
		}
		if len(chunk) > room {
			chunk = chunk[:room]
		}
		c.prefix = append(c.prefix, chunk...)
	}}
}

// ResponseBody keeps the last limit bytes of the response.
func (c *Capture) ResponseBody(body io.Reader) io.Reader {
	return &observer{source: body, sink: func(chunk []byte) {
		c.tail = append(c.tail, chunk...)
		if len(c.tail) > c.limit {
			c.tail = c.tail[len(c.tail)-c.limit:]
		}
	}}
}

// Model reports the model the request named, or "" when it named none. A JSON
// request names it as a field; an image edit names it as a form field.
func (c *Capture) Model() string {
	return ModelFromPrefix(c.prefix)
}

// ModelFromPrefix extracts the model name a request body prefix declares. It
// is the one place the model field is read, so the relay's per-model slot
// selection and the usage record always agree on what the request named.
func ModelFromPrefix(prefix []byte) string {
	if match := modelPattern.FindSubmatch(prefix); match != nil {
		return string(match[1])
	}
	if match := multipartModelPattern.FindSubmatch(prefix); match != nil {
		return string(match[1])
	}
	return ""
}

// Usage reports the token counts the response carried. Both are nil when the
// bytes did not carry them, and Seen reports whether a usage object appeared
// at all — a caller that streamed without one is distinguishable from a caller
// whose counts were lost. Both counts are read from the authoritative usage
// object (see authoritativeUsage), never from different chunks of the stream.
// A decisions-surface capture reads the decisions shape from that same
// top-level usage object; every other capture reads the chat shape and is
// untouched by the decisions patterns.
func (c *Capture) Usage() (prompt, completion *int, seen bool) {
	usage := c.authoritativeUsage()
	if usage == nil {
		return nil, nil, false
	}
	if c.decisions {
		return lastInt(decisionsInputPattern, usage), lastInt(decisionsOutputPattern, usage), true
	}
	return lastInt(promptPattern, usage), lastInt(completionPattern, usage), true
}

// CachedTokens reports how many of the prompt tokens the upstream said it
// served from its own prompt cache. It is nil when the bytes did not carry the
// nested prompt_tokens_details.cached_tokens count, and it is a separate method
// rather than a fourth return value so every caller of Usage keeps its shape.
// It reads the same authoritative usage object as Usage, so a cached count can
// never be borrowed from a chunk whose prompt count was superseded: a final
// chunk that omits the details records the cache read as absent, so the
// documented subset relation holds of every single record: the cache read is
// part of the prompt count, never more than it. A decisions-surface capture
// reads the input-side mirror, input_tokens_details.cached_tokens, from the
// same authoritative usage object; every other capture keeps the chat shape.
func (c *Capture) CachedTokens() *int {
	usage := c.authoritativeUsage()
	if usage == nil {
		return nil
	}
	if c.decisions {
		return lastInt(decisionsCachedPattern, usage)
	}
	return lastInt(cachedTokensPattern, usage)
}

// ReasoningTokens reports how many of the completion tokens the upstream said
// it spent on reasoning. It is nil when the bytes did not carry the nested
// completion_tokens_details.reasoning_tokens count, and it is a separate method
// rather than another return value so every caller of Usage keeps its shape.
// It reads the same authoritative usage object as Usage, so a reasoning count
// can never be borrowed from a chunk whose completion count was superseded: a
// final chunk that omits the details records the reasoning read as absent, so
// the documented subset relation holds of every single record: the reasoning
// read is part of the completion count, never more than it.
func (c *Capture) ReasoningTokens() *int {
	usage := c.authoritativeUsage()
	if usage == nil {
		return nil
	}
	return lastInt(reasoningTokensPattern, usage)
}

// authoritativeUsage returns the region of the tail that starts at the last
// usage object, or nil when the bytes carried no usage object. A streamed
// answer repeats its usage in the final chunk, so that chunk is authoritative
// and every count the record states is read from this one region. Scanning the
// whole tail once per count would let a record combine the final chunk's prompt
// count with a superseded chunk's cached count, contradicting the subset
// relation the same record documents.
func (c *Capture) authoritativeUsage() []byte {
	matches := usagePattern.FindAllIndex(c.tail, -1)
	if len(matches) == 0 {
		return nil
	}
	return c.tail[matches[len(matches)-1][0]:]
}

// lastInt returns the last match in the given region: a streamed answer may
// repeat a count inside the usage object it is read from, and the last one is
// the authoritative one.
func lastInt(pattern *regexp.Regexp, region []byte) *int {
	matches := pattern.FindAllSubmatch(region, -1)
	if len(matches) == 0 {
		return nil
	}
	value, err := strconv.Atoi(string(matches[len(matches)-1][1]))
	if err != nil {
		return nil
	}
	return &value
}

type observer struct {
	source io.Reader
	sink   func([]byte)
}

func (o *observer) Read(p []byte) (int, error) {
	read, err := o.source.Read(p)
	if read > 0 {
		o.sink(p[:read])
	}
	return read, err
}

// imageKeys are the two mutually exclusive keys an images response entry
// carries: bytes inline, or a link. Counting them counts the images without
// parsing megabytes of base64.
var imageKeys = [][]byte{[]byte(`"b64_json"`), []byte(`"url"`)}

// imageKeyOverlap is one byte less than the longest key: enough to complete a
// key split across two reads, too short to be mistaken for a new one.
const imageKeyOverlap = len(`"b64_json"`) - 1

// ImageCount derives how many images a response declared. Each entry is
// megabytes of base64, so holding the body would break the bounded-memory
// promise; a sliding window over the stream sees every key and costs a handful
// of bytes.
//
// A response that carries no image key answers zero, which is the honest
// reading: no image was delivered.
type ImageCount struct {
	leftover []byte
	count    int
}

// NewImageCount builds a counter.
func NewImageCount() *ImageCount { return &ImageCount{} }

// Observe tees the response through the counter. The caller reads the returned
// reader as usual and the body is unchanged.
func (c *ImageCount) Observe(body io.Reader) io.Reader {
	return &observer{source: body, sink: c.scan}
}

// Count reports the images seen so far.
func (c *ImageCount) Count() int { return c.count }

func (c *ImageCount) scan(chunk []byte) {
	window := make([]byte, 0, len(c.leftover)+len(chunk))
	window = append(window, c.leftover...)
	window = append(window, chunk...)

	// Only a key that reaches into this read is new: one that ends inside the
	// carried-over prefix was counted when it arrived.
	carried := len(c.leftover)
	for _, key := range imageKeys {
		for offset := 0; offset < len(window); {
			found := bytes.Index(window[offset:], key)
			if found < 0 {
				break
			}
			begin := offset + found
			if begin+len(key) > carried {
				c.count++
			}
			offset = begin + 1
		}
	}

	keep := imageKeyOverlap
	if len(window) < keep {
		keep = len(window)
	}
	c.leftover = append(c.leftover[:0], window[len(window)-keep:]...)
}

// StatusRecorder remembers the status code written to the caller and keeps the
// response flushable: wrapping a streaming writer must not turn a stream into
// one late lump. Status stays 0 while nothing has been written: a handler that
// returns unwritten — a caller that left before any answer — leaves it at 0,
// and the usage record reads that as "answered no status" rather than inventing
// an answered one.
type StatusRecorder struct {
	http.ResponseWriter
	// Status is the status written to the caller, 0 when nothing has been
	// written yet.
	Status int
}

// WriteHeader records the status before writing it.
func (r *StatusRecorder) WriteHeader(status int) {
	r.Status = status
	r.ResponseWriter.WriteHeader(status)
}

// Flush forwards to the wrapped writer when it can flush.
func (r *StatusRecorder) Flush() {
	if flusher, ok := r.ResponseWriter.(http.Flusher); ok {
		flusher.Flush()
	}
}
