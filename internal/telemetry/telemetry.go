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
	Rejected      string `json:"rejected,omitempty"`
	UsageSeen        bool      `json:"usage_seen"`
	UpstreamError    bool      `json:"upstream_error,omitempty"`
}

// Logger appends records as JSON lines. A nil *Logger records nothing, which
// is how telemetry stays off by default.
type Logger struct {
	mu   sync.Mutex
	file *os.File
}

// Open appends to path, creating the file when it is absent.
func Open(path string) (*Logger, error) {
	file, err := os.OpenFile(path, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o600)
	if err != nil {
		return nil, err
	}
	return &Logger{file: file}, nil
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
	_, err = l.file.Write(line)
	return err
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
	modelPattern      = regexp.MustCompile(`"model"\s*:\s*"([^"]{1,200})"`)
	promptPattern     = regexp.MustCompile(`"prompt_tokens"\s*:\s*(\d{1,18})`)
	completionPattern = regexp.MustCompile(`"completion_tokens"\s*:\s*(\d{1,18})`)
	usagePattern      = regexp.MustCompile(`"usage"\s*:`)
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

// Model reports the model the request named, or "" when it named none.
func (c *Capture) Model() string {
	match := modelPattern.FindSubmatch(c.prefix)
	if match == nil {
		return ""
	}
	return string(match[1])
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
