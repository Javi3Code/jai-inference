// Package relay puts the limits a gate declares in front of one upstream.
//
// What it does: it accepts the same OpenAI-compatible paths the provider
// accepts, forwards the request body byte for byte with the caller's own
// headers, streams the response back as it arrives, and refuses a request that
// would exceed the gate's concurrency or per-minute budget.
//
// What it never does: hold a credential, invent a limit, or summarize the body.
// The caller's Authorization header is the only authentication the upstream
// ever sees, and an empty limit means that dimension is not metered.
package relay

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"mime"
	"net"
	"net/http"
	"net/url"
	"regexp"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/Javi3Code/nan-proxy/internal/budget"
	"github.com/Javi3Code/nan-proxy/internal/gates"
	"github.com/Javi3Code/nan-proxy/internal/ratelimit"
	"github.com/Javi3Code/nan-proxy/internal/telemetry"
)

// imagePaths are the routes that spend the image budget. They are a proper
// subset of Paths, and the relay refuses to exist without a guard for them: no
// configuration forwards an image call unmetered.
var imagePaths = []string{"/v1/images/generations", "/v1/images/edits"}

// Paths are the OpenAI-compatible routes this relay serves. Anything else is a
// 404: it proxies a known surface, not an arbitrary tunnel.
var Paths = append([]string{"/v1/models", "/v1/chat/completions", "/v1/embeddings"}, imagePaths...)

// Config is what the service wires in. Gate must be an enforcing gate; New
// rejects anything else rather than serving unmetered traffic.
type Config struct {
	Gate     gates.Gate
	Upstream *url.URL
	// Transport is optional (tests pass one to reach an httptest server); the
	// default disables buffering so a streamed response is not collected.
	Transport http.RoundTripper
	// Usage is optional: when set, one line per proxied request is appended so
	// a separate local tool can compute tokens per second and failure rates.
	// Nil (the default) records nothing and changes no behaviour.
	Usage *telemetry.Logger
	// Budget is required: it is the only thing standing between a caller and an
	// image bill nobody has measured. A relay built without one would have to
	// forward image routes blind, so it is not built at all.
	Budget *budget.Guard
}

// Metrics are the counters a /metrics endpoint exposes.
type Metrics struct {
	Requests       atomic.Int64
	RejectedBusy   atomic.Int64
	RejectedRate   atomic.Int64
	RejectedBudget atomic.Int64
	UpstreamFails  atomic.Int64
}

// Server proxies one upstream under one gate's limits.
type Server struct {
	gate      gates.Gate
	upstream  *url.URL
	client    *http.Client
	slots     chan struct{}
	slotsMax  int
	slotTTL   time.Duration
	perCaller *ratelimit.Limiter
	usage     *telemetry.Logger
	budget    *budget.Guard
	Metrics   Metrics
}

// New validates the configuration. A gate that is not enforcing is an error:
// this process exists only to enforce.
func New(cfg Config) (*Server, error) {
	switch {
	case cfg.Upstream == nil:
		return nil, fmt.Errorf("relay needs an upstream")
	case !cfg.Gate.Enforcing():
		return nil, fmt.Errorf("gate %s is declared but not enforcing; this relay will not serve unmetered traffic", cfg.Gate.ID)
	case cfg.Gate.Upstream == "":
		return nil, fmt.Errorf("gate %s names no upstream", cfg.Gate.ID)
	case cfg.Budget == nil:
		return nil, fmt.Errorf("relay needs a budget guard: %s cannot be served without an image budget", strings.Join(imagePaths, " and "))
	}

	transport := cfg.Transport
	if transport == nil {
		transport = &http.Transport{
			Proxy:               nil,
			MaxIdleConnsPerHost: 8,
			// Streaming must not be held back by a client-side timeout; the
			// gate's slot TTL is what bounds a hung upstream.
			ResponseHeaderTimeout: 0,
			DisableCompression:    true,
		}
	}

	server := &Server{
		gate:      cfg.Gate,
		upstream:  cfg.Upstream,
		client:    &http.Client{Transport: transport},
		slotsMax:  limitOrZero(cfg.Gate.Limits.MaxConcurrent),
		slotTTL:   slotTTL(cfg.Gate.Limits.SlotTTLSecs),
		perCaller: ratelimit.New(limitOrZero(cfg.Gate.Limits.RequestsPerMinute)),
	}
	if server.slotsMax > 0 {
		server.slots = make(chan struct{}, server.slotsMax)
	}
	server.usage = cfg.Usage
	server.budget = cfg.Budget
	return server, nil
}

// ServeHTTP routes only the known paths and meters every one of them.
func (s *Server) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	started := time.Now()

	if !isServed(r.URL.Path) {
		writeOpenAIError(w, http.StatusNotFound, "unknown_path", fmt.Sprintf("%s is not proxied by this relay", r.URL.Path))
		return
	}

	s.Metrics.Requests.Add(1)

	caller := callerKey(r)
	if !s.perCaller.Allow(caller) {
		s.Metrics.RejectedRate.Add(1)
		if wait := s.perCaller.RetryAfter(caller); wait > 0 {
			w.Header().Set("Retry-After", strconv.Itoa(int((wait+time.Second-1)/time.Second)))
		}
		s.recordRefusal(r, started, "rate_limit", http.StatusTooManyRequests)
		writeOpenAIError(w, http.StatusTooManyRequests, "rate_limit_exceeded", "per-minute budget for this caller is spent")
		return
	}

	release, ok := s.acquireSlot()
	if !ok {
		s.Metrics.RejectedBusy.Add(1)
		s.recordRefusal(r, started, "concurrency", http.StatusTooManyRequests)
		writeOpenAIError(w, http.StatusTooManyRequests, "concurrency_limit", fmt.Sprintf("up to %d requests may run at once", s.slotsMax))
		return
	}
	defer release()

	// The budget is decided last and before the forward: after the cheap
	// refusals, but never after the provider has been called.
	if isImagePath(r.URL.Path) {
		body, images := peekImageRequest(r)
		r.Body = body
		decision, err := s.budget.Admit(images)
		if err != nil {
			// An unwritable counter would let the ceiling drift, so nothing is
			// forwarded: a broken budget is a refusal, not a blind request.
			s.Metrics.RejectedBudget.Add(1)
			s.recordRefusal(r, started, "budget_state", http.StatusServiceUnavailable)
			writeOpenAIError(w, http.StatusServiceUnavailable, "budget_state_unavailable", fmt.Sprintf("the image budget cannot be recorded, so nothing was forwarded: %v", err))
			return
		}
		if !decision.Allowed {
			s.Metrics.RejectedBudget.Add(1)
			s.recordRefusal(r, started, decision.Kind, http.StatusTooManyRequests)
			writeOpenAIError(w, http.StatusTooManyRequests, refusalCode(decision.Kind), decision.Message)
			return
		}
	}

	s.forward(w, r)
}

// recordRefusal logs a request the relay refused before it reached the
// upstream. A refusal is a failure with no tokens: leaving it out of the log
// would understate the failure rate and hide the relay's own load.
func (s *Server) recordRefusal(r *http.Request, started time.Time, reason string, status int) {
	if s.usage == nil {
		return
	}
	_ = s.usage.Write(telemetry.Record{
		Timestamp:      started.UTC(),
		Path:           r.URL.Path,
		Status:         status,
		DurationMillis: time.Since(started).Milliseconds(),
		Rejected:       reason,
	})
}

// acquireSlot takes a concurrency slot. The TTL guarantees a slot comes back
// even if the upstream never finishes, so a hung provider cannot shrink
// capacity permanently.
func (s *Server) acquireSlot() (func(), bool) {
	if s.slots == nil {
		return func() {}, true
	}
	select {
	case s.slots <- struct{}{}:
	default:
		return nil, false
	}

	var once sync.Once
	release := func() { once.Do(func() { <-s.slots }) }
	if s.slotTTL > 0 {
		timer := time.AfterFunc(s.slotTTL, release)
		return func() { timer.Stop(); release() }, true
	}
	return release, true
}

func (s *Server) forward(w http.ResponseWriter, r *http.Request) {
	started := time.Now()
	recorder := &telemetry.StatusRecorder{ResponseWriter: w, Status: http.StatusOK}

	var capture *telemetry.Capture
	if s.usage != nil {
		capture = telemetry.NewCapture(0)
	}
	// An images answer carries its images inline, so the count comes from a
	// bounded scan of the stream instead of from the tail kept for tokens.
	var images *telemetry.ImageCount
	if capture != nil && isImagePath(r.URL.Path) {
		images = telemetry.NewImageCount()
	}
	upstreamFailed := false
	defer func() {
		if capture == nil {
			return
		}
		prompt, completion, seen := capture.Usage()
		record := telemetry.Record{
			Timestamp:        started.UTC(),
			Path:             r.URL.Path,
			Status:           recorder.Status,
			DurationMillis:   time.Since(started).Milliseconds(),
			Model:            capture.Model(),
			PromptTokens:     prompt,
			CompletionTokens: completion,
			UsageSeen:        seen,
			UpstreamError:    upstreamFailed,
		}
		if images != nil {
			record.Images = images.Count()
		}
		_ = s.usage.Write(record)
	}()

	target := *s.upstream
	target.Path = joinPath(s.upstream.Path, r.URL.Path)
	target.RawQuery = r.URL.RawQuery

	var body io.Reader = r.Body
	if capture != nil {
		body = capture.RequestBody(r.Body)
	}

	outbound, err := http.NewRequestWithContext(r.Context(), r.Method, target.String(), body)
	if err != nil {
		writeOpenAIError(recorder, http.StatusBadRequest, "invalid_request", "the request could not be rebuilt for the upstream")
		return
	}
	// Only the caller's own headers travel: the relay adds nothing that would
	// identify itself to the provider, and never injects a credential.
	for name, values := range r.Header {
		for _, value := range values {
			outbound.Header.Add(name, value)
		}
	}
	outbound.ContentLength = r.ContentLength

	response, err := s.client.Do(outbound)
	if err != nil {
		if r.Context().Err() != nil {
			return // the caller left; the slot is already released by defer
		}
		s.Metrics.UpstreamFails.Add(1)
		upstreamFailed = true
		writeOpenAIError(recorder, http.StatusBadGateway, "upstream_unavailable", "the upstream provider did not answer")
		return
	}
	defer response.Body.Close()

	for name, values := range response.Header {
		for _, value := range values {
			recorder.Header().Add(name, value)
		}
	}
	recorder.WriteHeader(response.StatusCode)

	var responseBody io.Reader = response.Body
	if capture != nil {
		responseBody = capture.ResponseBody(response.Body)
	}
	if images != nil {
		responseBody = images.Observe(responseBody)
	}

	stream(recorder, responseBody)
}

// stream copies the body out as it arrives. A buffered copy would turn
// server-sent events into one late lump, which is the difference between a
// streaming answer and a stalled one.
func stream(w http.ResponseWriter, body io.Reader) {
	flusher, _ := w.(http.Flusher)
	buffer := make([]byte, 8*1024)
	for {
		read, readErr := body.Read(buffer)
		if read > 0 {
			if _, writeErr := w.Write(buffer[:read]); writeErr != nil {
				return
			}
			if flusher != nil {
				flusher.Flush()
			}
		}
		if readErr != nil {
			return
		}
	}
}

// Sweep evicts idle caller buckets, bounding the relay's own memory.
func (s *Server) Sweep(maxIdle time.Duration) { s.perCaller.Sweep(maxIdle) }

// Callers reports how many caller buckets are held, for metrics.
func (s *Server) Callers() int { return s.perCaller.Keys() }

// joinPath appends the caller's path to the upstream's base path without
// doubling a prefix they share. A provider whose base URL already ends in /v1
// must receive /v1/chat/completions, not /v1/v1/chat/completions.
func joinPath(base, request string) string {
	trimmed := strings.TrimSuffix(base, "/")
	switch {
	case trimmed == "":
		return request
	case strings.HasPrefix(request, trimmed+"/"), request == trimmed:
		return request
	default:
		return trimmed + request
	}
}

func isServed(path string) bool {
	for _, served := range Paths {
		if path == served {
			return true
		}
	}
	return false
}

func isImagePath(path string) bool {
	for _, served := range imagePaths {
		if path == served {
			return true
		}
	}
	return false
}

// countPeekBytes bounds how much of an image request the relay reads before it
// decides. The count it debits is the `n` the body declares; a body that keeps
// the field beyond this window is metered as one image.
const countPeekBytes = 64 << 10

// peekImageRequest reads at most countPeekBytes of the body, derives how many
// images the request declares, and returns a reader that still yields every
// byte: the provider receives the body unchanged, as the forwarding contract
// requires. The peek is what lets the guard run before the upstream is
// contacted without ever rebuilding a multipart stream.
func peekImageRequest(r *http.Request) (io.ReadCloser, int) {
	if r.Body == nil {
		return nil, 1
	}
	limit := int64(countPeekBytes)
	if r.ContentLength >= 0 && r.ContentLength < limit {
		limit = r.ContentLength
	}
	prefix := make([]byte, limit)
	read, _ := io.ReadFull(r.Body, prefix)
	prefix = prefix[:read]
	return &readerCloser{Reader: io.MultiReader(bytes.NewReader(prefix), r.Body), Closer: r.Body}, imageCount(r.Header.Get("Content-Type"), prefix)
}

// readerCloser keeps the caller's body closable after the peek has replaced the
// reader: the server must still close what it opened.
type readerCloser struct {
	io.Reader
	io.Closer
}

var (
	// A generation request declares its count as a JSON field.
	jsonImageCountPattern = regexp.MustCompile(`"n"\s*:\s*(\d{1,9})`)
	// An edit declares it as a form field, whose value follows the part's
	// header block.
	formImageCountPattern = regexp.MustCompile(`name="n"[^\r\n]*(?:\r\n[^\r\n]+)*\r\n\r\n(\d{1,9})`)
)

// imageCount is how many images a request declares, which is what the budget
// debits. The shape of the count follows the media type, because only that media
// type can legitimately carry it: a multipart prompt is free text, and reading a
// literal `"n":3` out of the caller's words would over-debit the month.
//
// A request that declares nothing costs one image, and so does a count that
// cannot be read as a positive number: the debit is never zero.
func imageCount(contentType string, body []byte) int {
	pattern := countPattern(contentType)
	if pattern == nil {
		return 1
	}
	match := pattern.FindSubmatch(body)
	if match == nil {
		return 1
	}
	count, err := strconv.Atoi(string(match[1]))
	if err != nil || count < 1 {
		return 1
	}
	return count
}

// countPattern picks the one pattern the body's media type declares its count
// with, and nil when the media type declares none: an unknown body is metered as
// one image, never guessed at.
func countPattern(contentType string) *regexp.Regexp {
	mediaType, _, err := mime.ParseMediaType(contentType)
	if err != nil {
		return nil
	}
	switch mediaType {
	case "application/json":
		return jsonImageCountPattern
	case "multipart/form-data":
		return formImageCountPattern
	default:
		return nil
	}
}

// refusalCode names the budget limit in the error code an OpenAI client parses.
func refusalCode(kind string) string {
	if kind == budget.KindCreditBudget {
		return "credit_budget_exhausted"
	}
	return "image_budget_exhausted"
}

// callerKey identifies a caller for metering without persisting anything.
func callerKey(r *http.Request) string {
	host, _, err := net.SplitHostPort(r.RemoteAddr)
	if err != nil {
		return r.RemoteAddr
	}
	return host
}

func limitOrZero(value *int) int {
	if value == nil {
		return 0
	}
	return *value
}

// slotTTL is the slot's hard ceiling. Unset means a slot is only released by
// its request, which is the manifest saying it trusts the upstream to finish.
func slotTTL(seconds *int) time.Duration {
	if seconds == nil || *seconds < 1 {
		return 0
	}
	return time.Duration(*seconds) * time.Second
}

// writeOpenAIError answers in the shape an OpenAI client already parses, so a
// throttled caller sees a first-class error instead of a bare status.
func writeOpenAIError(w http.ResponseWriter, status int, code, message string) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(map[string]any{
		"error": map[string]any{"message": message, "type": "rate_limit_error", "code": code},
	})
}
