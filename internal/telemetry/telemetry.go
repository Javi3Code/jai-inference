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
	"io"
	"net/http"
	"os"
	"regexp"
	"strconv"
	"sync"
	"time"
)

// Record is one proxied request.
type Record struct {
	Timestamp        time.Time `json:"ts"`
	Path             string    `json:"path"`
	Status           int       `json:"status"`
	DurationMillis   int64     `json:"duration_ms"`
	Model            string    `json:"model,omitempty"`
	PromptTokens     *int      `json:"prompt_tokens,omitempty"`
	CompletionTokens *int      `json:"completion_tokens,omitempty"`
	// Images is how many images an images response declared. Absent when the
	// response carried none, never zero-invented.
	Images        int    `json:"images,omitempty"`
	Rejected      string `json:"rejected,omitempty"`
	UsageSeen     bool   `json:"usage_seen"`
	UpstreamError bool   `json:"upstream_error,omitempty"`
}

// Logger appends records as JSON lines. A nil *Logger records nothing, which
// is how telemetry stays off by default.
type Logger struct {
	mu       sync.Mutex
	file     *os.File
	path     string
	maxBytes int64
	size     int64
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
			return err
		}
	}
	written, err := l.file.Write(line)
	l.size += int64(written)
	return err
}

// rotateLocked closes the active file, moves it aside and starts a fresh one.
// The caller holds the mutex.
func (l *Logger) rotateLocked() error {
	if err := l.file.Close(); err != nil {
		return err
	}
	if err := os.Rename(l.path, l.path+".1"); err != nil && !os.IsNotExist(err) {
		return err
	}
	file, err := os.OpenFile(l.path, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o600)
	if err != nil {
		return err
	}
	l.file = file
	l.size = 0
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
)

// Capture observes one request: a bounded prefix of the request body and a
// bounded tail of the response, which is where a streamed answer carries its
// usage chunk. Memory stays bounded whatever the answer's size.
type Capture struct {
	limit  int
	prefix []byte
	tail   []byte
}

// NewCapture builds a capture with the given bound; a non-positive limit picks
// the default 16 KiB.
func NewCapture(limit int) *Capture {
	if limit <= 0 {
		limit = 16 * 1024
	}
	return &Capture{limit: limit}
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
	if match := modelPattern.FindSubmatch(c.prefix); match != nil {
		return string(match[1])
	}
	if match := multipartModelPattern.FindSubmatch(c.prefix); match != nil {
		return string(match[1])
	}
	return ""
}

// Usage reports the token counts the response carried. Both are nil when the
// bytes did not carry them, and Seen reports whether a usage object appeared
// at all — a caller that streamed without one is distinguishable from a caller
// whose counts were lost.
func (c *Capture) Usage() (prompt, completion *int, seen bool) {
	return lastInt(promptPattern, c.tail), lastInt(completionPattern, c.tail), usagePattern.Match(c.tail)
}

// lastInt returns the last match in the buffer: a streamed answer repeats its
// usage in the final chunk, and the final chunk is the authoritative one.
func lastInt(pattern *regexp.Regexp, haystack []byte) *int {
	matches := pattern.FindAllSubmatch(haystack, -1)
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
// one late lump.
type StatusRecorder struct {
	http.ResponseWriter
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
